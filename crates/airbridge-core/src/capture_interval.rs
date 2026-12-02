//! Capture coordinates count admitted PCM. Codec coordinates also include
//! elapsed silence inserted at a verified end of input.
use super::{
    capture_queue::{CaptureQueue, CaptureRange}, codec, CaptureMixFrame, CapturePacket, CHANNELS, SAMPLE_RATE,
};
use std::collections::VecDeque;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

#[derive(Debug, PartialEq, Eq)]
pub(super) struct PaddedCapture {
    pub captured: usize,
    pub measured_silence: bool,
    // Match only the end whose padded native unit actually reached transport.
    pub terminal_padding: Option<(u64, usize)>,
    // (genuine scalars before this gap, zero scalars in the gap)
    gaps: Vec<(usize, usize)>,
}

impl PaddedCapture {
    #[cfg(feature = "audio-latency")]
    pub fn codec_offset(&self, captured_offset: usize) -> usize {
        captured_offset
            + self
                .gaps
                .iter()
                .take_while(|(at, _)| *at <= captured_offset)
                .map(|(_, size)| size)
                .sum::<usize>()
    }
}

#[derive(Clone, Copy)]
enum Resume {
    Splice(usize),
    Restart,
}

// Allow one requested Linux program fragment to deliver a newly uncorked
// stream's first frame stamp before committing irreversible codec padding.
const RESUME_OBSERVATION: Duration = Duration::from_millis(5);

pub(super) struct CaptureEnd {
    position: u64,
    confirmed: Instant,
    latest_capture_end_ns: Option<u64>,
    mix_end: Option<CaptureMixFrame>,
    // Published before the first accepted successor becomes visible.
    resumed_frames: OnceLock<u64>,
}

impl CaptureEnd {
    #[cfg(feature = "audio-latency")]
    pub fn new(
        position: u64,
        confirmed: Instant,
        latest_capture_end_ns: Option<u64>,
        mix_end: Option<CaptureMixFrame>,
    ) -> Self {
        Self {
            position,
            confirmed,
            latest_capture_end_ns,
            mix_end,
            resumed_frames: OnceLock::new(),
        }
    }

    pub fn resume(&self, earliest_start_ns: Option<u64>, mix_start: Option<CaptureMixFrame>) {
        let frames = match (self.mix_end, mix_start) {
            // The mixer already assigned these samples their position on its
            // shared sink clock. Keep skipped mix frames separate from latency
            // uncertainty and from the FIFO's genuine PCM cursor.
            (Some(end), Some(start)) if start.clock == end.clock => {
                start.frame.saturating_sub(end.frame)
            }
            // Changing or leaving a mix cannot establish an elapsed interval
            // on the old clock. The source owner retires actual route changes.
            (Some(_), _) | (_, Some(_)) => 0,
            (None, None) => {
                earliest_start_ns
                    .zip(self.latest_capture_end_ns)
                    .map_or(0, |(start, end)| {
                        // Only the gap outside both timestamp error bars is known.
                        let ns = start.saturating_sub(end).saturating_add(1);
                        (u128::from(ns) * u128::from(SAMPLE_RATE) / 1_000_000_000) as u64
                    })
            }
        };
        let _ = self.resumed_frames.set(frames);
    }
}

fn samples_elapsed(elapsed: Duration) -> usize {
    let frames = elapsed.as_nanos() * u128::from(SAMPLE_RATE) / 1_000_000_000;
    usize::try_from(frames * CHANNELS as u128).unwrap_or(usize::MAX & !1)
}

fn samples_duration(samples: usize) -> Duration {
    let frames = (samples / CHANNELS) as u64;
    Duration::from_nanos((frames * 1_000_000_000).div_ceil(u64::from(SAMPLE_RATE)))
}

struct Boundary {
    end: Arc<CaptureEnd>,
    inserted: usize,
    submitted: usize,
    resume: OnceLock<Resume>,
}

impl Boundary {
    fn resumed(&self) -> Option<Resume> {
        let frames = *self.end.resumed_frames.get()?;
        Some(*self.resume.get_or_init(|| {
            // Only the sender can count which native slots reached transport.
            // A new callback can arrive during the preceding terminal send.
            let represented = (self.submitted / CHANNELS) as u64;
            let conceal = u64::from(codec::MAX_CONCEAL) * (codec::FRAME_SAMPLES / CHANNELS) as u64;
            if frames.saturating_sub(represented) > conceal {
                Resume::Restart
            } else {
                Resume::Splice(frames as usize * CHANNELS)
            }
        }))
    }
}

#[derive(Default)]
pub(super) struct CaptureReader {
    ends: VecDeque<Boundary>,
    provenance: Vec<CaptureRange>,
}

impl CaptureReader {
    #[cfg(feature = "audio-latency")]
    pub fn finish(&mut self, queue: &CaptureQueue, end: Arc<CaptureEnd>) {
        // With pending boundaries, each following interval must occupy at
        // least one physical stereo frame. This bounds boundary storage by
        // the existing FIFO, including arbitrarily many rapid toggles.
        queue.set_interval_pending(true);
        self.ends.push_back(Boundary {
            end,
            inserted: 0,
            submitted: 0,
            resume: OnceLock::new(),
        });
    }

    pub fn submitted(&mut self, position: u64, through: usize) {
        if let Some(front) = self
            .ends
            .front_mut()
            .filter(|edge| edge.end.position == position)
        {
            front.submitted = through;
        }
    }

    pub fn clear(&mut self, queue: &CaptureQueue) {
        self.ends.clear();
        self.provenance.clear();
        queue.set_interval_pending(false);
    }

    /// Coverage belongs only to the last completed input unit. Its offsets are
    /// codec-input stereo scalars, including explicitly generated padding.
    pub fn take_provenance(&mut self) -> Vec<CaptureRange> {
        std::mem::take(&mut self.provenance)
    }

    pub fn provenance(&self) -> &[CaptureRange] {
        &self.provenance
    }

    pub fn clear_provenance(&mut self) {
        self.provenance.clear();
    }

    fn pop_captured(&mut self, queue: &CaptureQueue, pcm: &mut [i16], output_offset: usize) {
        let count = queue.pop_with_provenance(pcm, &mut self.provenance, output_offset);
        debug_assert_eq!(count, pcm.len());
    }

    pub fn available(&self, queue: &CaptureQueue) -> usize {
        self.ends.front().map_or_else(
            || queue.len(),
            |edge| edge.end.position.wrapping_sub(queue.read_position()) as usize,
        )
    }

    pub fn read(
        &mut self,
        queue: &CaptureQueue,
        packet: &mut [i16],
        needs_overlap: bool,
        last_primary: Option<Instant>,
        now: impl FnOnce() -> Instant,
    ) -> CapturePacket {
        self.provenance.clear();
        if self.ends.is_empty() {
            return if queue.len() >= packet.len() {
                self.pop_captured(queue, packet, 0);
                CapturePacket::Ready
            } else {
                CapturePacket::Pending
            };
        }

        // Plan a complete codec unit before moving either the FIFO cursor or
        // a boundary. A short live callback can still be followed by any PCM.
        let now = now();
        let head = queue.read_position();
        let available = queue.len();
        let mut captured = 0;
        let mut length = 0;
        let mut gaps = Vec::new();
        let mut measured = true;
        let mut finished = 0;
        let mut inserted = None;
        for boundary in &self.ends {
            let end = &boundary.end;
            let until = end
                .position
                .wrapping_sub(head.wrapping_add(captured as u64)) as usize;
            let count = until.min(packet.len() - length);
            captured += count;
            length += count;
            if length == packet.len() {
                break;
            }
            let resumed = boundary.resumed();
            let drain_start = end.confirmed + RESUME_OBSERVATION;
            let allowed = match resumed {
                Some(Resume::Splice(count)) => count,
                Some(Resume::Restart) if !needs_overlap && captured == 0 => {
                    finished += 1;
                    continue;
                }
                Some(Resume::Restart) => 3 * codec::FRAME_SAMPLES,
                None if !needs_overlap && captured == 0 => {
                    let next = boundary.inserted + packet.len() - length;
                    let limit = usize::from(codec::MAX_CONCEAL) * codec::FRAME_SAMPLES;
                    if (end.latest_capture_end_ns.is_none() && end.mix_end.is_none())
                        || next > limit
                    {
                        return CapturePacket::Pending;
                    }
                    // A delayed native overlap can arrive while the receiver
                    // is still consuming the live timeline. Pace the remaining
                    // optional slots from the last actual transport handoff.
                    let due = drain_start + samples_duration(next);
                    let due = last_primary
                        .map_or(due, |last| due.max(last + samples_duration(packet.len())));
                    let horizon = drain_start + samples_duration(limit) + RESUME_OBSERVATION;
                    if due > horizon || now > horizon {
                        return CapturePacket::Pending;
                    }
                    if now < due {
                        return CapturePacket::Waiting(due);
                    }
                    samples_elapsed(now.saturating_duration_since(drain_start))
                }
                None => samples_elapsed(now.saturating_duration_since(drain_start)),
            };
            let gap = allowed
                .saturating_sub(boundary.inserted)
                .min(packet.len() - length);
            if gap != 0 {
                measured &= matches!(resumed, Some(Resume::Splice(_)));
                gaps.push((captured, gap));
                length += gap;
            }
            let total = boundary.inserted + gap;
            if matches!(resumed, Some(Resume::Splice(_))) && total >= allowed {
                finished += 1;
            } else {
                if length < packet.len() {
                    return CapturePacket::Waiting(
                        drain_start + samples_duration(total + packet.len() - length),
                    );
                }
                inserted = Some(total);
                break;
            }
            if length == packet.len() {
                break;
            }
        }

        let needed = packet.len() - length;
        if available - captured < needed {
            return CapturePacket::Pending;
        }
        self.ends.drain(..finished);
        if self.ends.is_empty() {
            queue.set_interval_pending(false);
        }
        let terminal_padding = inserted.map(|total| {
            let boundary = self.ends.front_mut().unwrap();
            boundary.inserted = total;
            (boundary.end.position, total)
        });
        let mut input = 0;
        let mut output = 0;
        for &(at, count) in &gaps {
            let next = output + at - input;
            self.pop_captured(queue, &mut packet[output..next], output);
            packet[next..next + count].fill(0);
            self.provenance.push(CaptureRange::Generated { scalars: next..next + count });
            output = next + count;
            input = at;
        }
        self.pop_captured(queue, &mut packet[output..], output);
        if gaps.is_empty() {
            CapturePacket::Ready
        } else {
            CapturePacket::Padded(PaddedCapture {
                captured: captured + needed,
                measured_silence: measured && captured + needed == 0,
                terminal_padding,
                gaps,
            })
        }
    }
}

#[cfg(all(test, feature = "audio-latency"))]
mod provenance_tests {
    use super::*;
    use crate::capture_grant::fixture_provenance;

    #[test]
    fn real_capture_and_generated_padding_keep_separate_codec_offsets() {
        let queue = CaptureQueue::new(8);
        let origin = fixture_provenance(2);
        assert_eq!(queue.push_interleaved_with_provenance::<2>(
            &[11, 22, 33, 44], Some(&origin), |_, _| {}), 4);
        let start = Instant::now();
        let mut reader = CaptureReader::default();
        reader.finish(&queue, Arc::new(CaptureEnd::new(4, start, None, None)));
        let mut pcm = [1; 8];
        let result = reader.read(&queue, &mut pcm, true, None,
            || start + RESUME_OBSERVATION + Duration::from_millis(1));
        let CapturePacket::Padded(layout) = result else { panic!("expected terminal padding"); };
        assert_eq!(layout.captured, 4);
        assert_eq!(layout.codec_offset(4), 8);
        assert_eq!(pcm, [11, 22, 33, 44, 0, 0, 0, 0]);
        match reader.provenance() {
            [CaptureRange::Captured { scalars, provenance: Some(saved) },
             CaptureRange::Generated { scalars: generated }] => {
                assert_eq!(scalars, &(0..4));
                assert_eq!(saved, &origin);
                assert_eq!(generated, &(4..8));
            }
            _ => panic!("capture and generated ranges were conflated"),
        }
    }

    #[test]
    fn a_zero_capture_flush_has_no_acquired_provenance() {
        let queue = CaptureQueue::new(8);
        let start = Instant::now();
        let mut reader = CaptureReader::default();
        reader.finish(&queue, Arc::new(CaptureEnd::new(0, start, None, None)));
        let mut pcm = [1; 8];
        let result = reader.read(&queue, &mut pcm, true, None,
            || start + RESUME_OBSERVATION + Duration::from_millis(1));
        let CapturePacket::Padded(layout) = result else { panic!("expected codec drain"); };
        assert_eq!(layout.captured, 0);
        assert_eq!(pcm, [0; 8]);
        assert!(matches!(reader.provenance(),
            [CaptureRange::Generated { scalars }] if scalars == &(0..8)));
    }

    #[test]
    fn ordinary_reads_reuse_the_callers_coverage_allocation() {
        let queue = CaptureQueue::new(8);
        let mut reader = CaptureReader::default();
        let mut pcm = [0; 4];
        assert_eq!(queue.push_interleaved_with_provenance::<2>(
            &[1, 2, 3, 4], Some(&fixture_provenance(2)), |_, _| {}), 4);
        assert!(matches!(reader.read(&queue, &mut pcm, false, None, Instant::now), CapturePacket::Ready));
        let allocation = reader.provenance.as_ptr();
        let capacity = reader.provenance.capacity();
        assert_eq!(queue.push_interleaved_with_provenance::<2>(
            &[5, 6, 7, 8], Some(&fixture_provenance(2)), |_, _| {}), 4);
        assert!(matches!(reader.read(&queue, &mut pcm, false, None, Instant::now), CapturePacket::Ready));
        assert_eq!(pcm, [5, 6, 7, 8]);
        assert_eq!(reader.provenance.as_ptr(), allocation);
        assert_eq!(reader.provenance.capacity(), capacity);
    }
}
