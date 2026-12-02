use airbridge_core::{CaptureProvenance, CaptureTiming, CHANNELS, PACKET_FRAMES, SAMPLE_RATE};
use std::collections::{HashMap, VecDeque};

// Match the maximum graph burst accepted by ordinary Pulse recording.
const MAX_FRAMES: usize = super::super::CAPTURE_MAX_BYTES / super::super::FRAME_BYTES;
const GRACE_NS: u64 = PACKET_FRAMES as u64 * 1_000_000_000 / SAMPLE_RATE as u64;

fn frame_at(ns: u64) -> u64 {
    (u128::from(ns) * u128::from(SAMPLE_RATE) / 1_000_000_000) as u64
}
fn frame_duration(frames: u64) -> u64 {
    let ns = u128::from(frames) * 1_000_000_000 / u128::from(SAMPLE_RATE);
    ns.min(u128::from(u64::MAX)) as u64
}

struct Fragment {
    start: u64,
    cursor: u64,
    end: u64,
    timing: Option<CaptureTiming>,
    provenance: CaptureProvenance,
    positioned: bool,
}

#[derive(Default)]
struct Input {
    next: Option<u64>,
    position_expires: Option<u64>,
    observed: Option<(u64, CaptureTiming)>,
    last_delivery: u64,
    duration_ns: u64,
    batch: Option<(u64, usize, usize)>,
    suspended: bool,
    pcm: VecDeque<[i16; CHANNELS]>,
    fragments: VecDeque<Fragment>,
}

impl Input {
    fn next_frame(
        &self,
        initial: u64,
        floor: u64,
        stamp: Option<CaptureTiming>,
        now: u64,
        duration: u64,
    ) -> u64 {
        let Some(next) = self.next else {
            return initial;
        };
        let waited = now.saturating_sub(self.last_delivery);
        if let (Some((cursor, prior)), Some(current)) = (self.observed, stamp) {
            // Dispatch can stop for 100 ms while the program and sink continue
            // rendering. Two measurements with 5 ms uncertainty still distinguish
            // adjacent PCM fragments from that 100 ms hole.
            let expected = prior
                .time_ns
                .saturating_add(frame_duration(next.saturating_sub(cursor)));
            let advance = current.time_ns.saturating_sub(expected);
            let margin = prior
                .uncertainty_ns
                .saturating_add(current.uncertainty_ns)
                .saturating_add(GRACE_NS);
            if advance > margin {
                return next
                    .saturating_add(frame_at(advance))
                    .min(initial.max(next));
            }
            if current.time_ns.saturating_add(margin) >= expected
                && advance.saturating_add(margin) < waited
            {
                return next;
            }
        }
        // If another program already closed this untimed batch's entire old
        // interval, rejoin at its live delivery. Otherwise its cursor can
        // remain permanently behind every later mixed block.
        if initial >= floor
            && floor > next.saturating_add(PACKET_FRAMES as u64)
            && next.saturating_add(frame_at(duration)) <= floor
        {
            return initial;
        }
        if next > floor
            || initial <= next.saturating_add(PACKET_FRAMES as u64)
            || waited <= self.duration_ns.max(duration).saturating_mul(2) + GRACE_NS
        {
            return next;
        }
        // With no decisive source clock, retain this tap's sample count unless
        // another program already closed its interval or its native store could
        // no longer cover the absence.
        if floor > next.saturating_add(PACKET_FRAMES as u64)
            || waited > frame_duration(MAX_FRAMES as u64) + GRACE_NS
        {
            initial
        } else {
            next
        }
    }
    fn first(&self) -> Option<u64> {
        self.fragments.front().map(|frag| frag.cursor)
    }
    fn covers(&self, start: u64, end: u64) -> bool {
        let mut frame = start;
        for frag in &self.fragments {
            if frag.cursor != frame {
                break;
            }
            frame = frag.end;
            if frame >= end {
                return true;
            }
        }
        false
    }
    fn discard_before(&mut self, floor: u64) -> bool {
        let mut count = 0;
        while let Some(frag) = self.fragments.front_mut() {
            if frag.cursor >= floor {
                break;
            }
            let stop = floor.min(frag.end);
            count += (stop - frag.cursor) as usize;
            frag.cursor = stop;
            if stop < frag.end {
                break;
            }
            self.fragments.pop_front();
        }
        if count != 0 {
            self.pcm.drain(..count);
        }
        count != 0
    }
}

/// Bounds for the first frame delivered to the encoder. Every contributor's
/// timing is projected back to that frame, including taps joining mid-block.
#[derive(Default)]
struct BlockTiming {
    bounds: Option<(u64, u64)>,
    unknown: bool,
}
impl BlockTiming {
    fn include(&mut self, frag: &Fragment, frame: u64, elapsed_ns: u64) {
        if let Some(stamp) = frag.timing {
            let ns = stamp
                .time_ns
                .saturating_add(frame_duration(frame - frag.start));
            let lower = ns
                .saturating_sub(stamp.uncertainty_ns)
                .saturating_sub(elapsed_ns);
            let upper = ns
                .saturating_add(stamp.uncertainty_ns)
                .saturating_sub(elapsed_ns);
            self.bounds = Some(
                self.bounds
                    .map_or((lower, upper), |(lo, hi)| (lo.min(lower), hi.max(upper))),
            );
        } else {
            self.unknown = true;
        }
    }
    fn finish(self) -> Option<CaptureTiming> {
        let (lo, hi) = self.bounds.filter(|_| !self.unknown)?;
        let radius = (hi - lo).div_ceil(2);
        Some(CaptureTiming {
            time_ns: lo + radius,
            uncertainty_ns: radius,
        })
    }
}

/// Every per-input recording uses the same sink clock. Keep the taps separate
/// until delivery: removing a moved input must revoke its queued audio too.
#[derive(Default)]
pub(super) struct Mixer {
    inputs: HashMap<u32, Input>,
    emitted: Option<u64>,
    handoff_discontinuity: bool,
    // Unity stays on the integer path. Other values are linear amplitudes.
    output_gain: Option<[f64; CHANNELS]>,
}
impl Mixer {
    pub(super) fn clear_inputs(&mut self) {
        self.inputs.clear();
        self.emitted = None;
    }

    pub(super) fn take_handoff_discontinuity(&mut self) -> bool {
        std::mem::take(&mut self.handoff_discontinuity)
    }

    // While the ordinary monitor still owns output, a loss can leave both
    // sides of its boundary queued here. Start staging again at the next read.
    pub(super) fn discard_staged(&mut self) {
        self.emitted = None;
        self.handoff_discontinuity = false;
        for input in self.inputs.values_mut() {
            // Keep allocated queues and membership suspension. No cursor from
            // discarded audio may retime the first fresh native batch.
            input.pcm.clear();
            input.fragments.clear();
            input.next = None;
            input.position_expires = None;
            input.observed = None;
            input.batch = None;
            input.duration_ns = 0;
            input.last_delivery = 0;
        }
    }

    pub(super) fn set_gain(&mut self, linear: [f64; CHANNELS]) {
        let gain = linear.map(|v| if v.is_finite() && v > 0.0 { v } else { 0.0 });
        self.output_gain = (gain != [1.0; CHANNELS]).then_some(gain);
    }

    /// Keep samples queued during a mute silent when the output is restored.
    pub(super) fn silence_pending(&mut self, channels: [bool; CHANNELS]) {
        if !channels.contains(&true) {
            return;
        }
        for input in self.inputs.values_mut() {
            for frame in &mut input.pcm {
                for (sample, silence) in frame.iter_mut().zip(channels) {
                    if silence {
                        *sample = 0;
                    }
                }
            }
        }
    }

    pub(super) fn add(&mut self, id: u32) {
        self.inputs.entry(id).or_default();
    }
    pub(super) fn remove(&mut self, id: u32) {
        self.inputs.remove(&id);
    }
    pub(super) fn suspend(&mut self, id: u32) {
        if let Some(input) = self.inputs.get_mut(&id) {
            input.suspended = true;
        }
    }
    pub(super) fn resume(&mut self, id: u32) {
        if let Some(input) = self.inputs.get_mut(&id) {
            self.handoff_discontinuity |= input.discard_before(self.emitted.unwrap_or(0));
            input.suspended = false;
        }
    }
    pub(super) fn invalidate_position(&mut self, id: u32) {
        if let Some(input) = self.inputs.get_mut(&id) {
            input.position_expires = None;
        }
    }
    pub(super) fn begin_batch(&mut self, id: u32, ready_frames: usize, now: u64) {
        if let Some(input) = self.inputs.get_mut(&id) {
            input.batch = Some((now, ready_frames, 0));
        }
    }
    pub(super) fn push(
        &mut self,
        id: u32,
        samples: &[i16],
        timing: Option<CaptureTiming>,
        now: u64,
        provenance: &CaptureProvenance,
    ) {
        let Some(input) = self.inputs.get(&id) else {
            return;
        };
        let count = samples.len() / CHANNELS;
        if count == 0 || input.suspended {
            return;
        }
        // Pulse can split one graph period into many small peeks at the same
        // worker tick. Anchor the *oldest ready frame* on the shared sink clock.
        let (batch, offset) = input
            .batch
            .filter(|(poll, _, _)| *poll == now)
            .map_or((count, 0), |(_, ready, consumed)| (ready, consumed));
        let remaining = batch.saturating_sub(offset).max(count);
        let duration = frame_duration(batch.max(count).min(MAX_FRAMES) as u64);
        // A new tap's projected source time can predate the whole live mixing
        // window. Preserve that stamp for diagnostics, but use the readable
        // batch to align audio when the old sink frames are out of reach.
        let clock = timing.filter(|t| {
            t.time_ns <= now && now - t.time_ns <= frame_duration(MAX_FRAMES as u64) + GRACE_NS
        });
        let initial = clock.filter(|t| t.uncertainty_ns <= GRACE_NS).map_or_else(
            || frame_at(now).saturating_sub(remaining as u64),
            |t| frame_at(t.time_ns),
        );
        let floor = self.emitted.unwrap_or(0);
        // The end of a short subslice does not imply a new source epoch. In
        // particular, never append a late source's batch after another source.
        let start = input.next_frame(initial, floor, clock, now, duration);
        // A readable batch can be aligned by its dispatch time. Use that mix
        // position for inter-program spacing only when a native observation
        // agrees within one mixer granule. Allow the requested fragment period
        // and one granule of timing error for a new anchor. Later observations
        // can project farther along the same counted PCM.
        let retained = input.position_expires.filter(|&expires| {
            input.next == Some(start) && now <= expires
        });
        let position_expires = match (timing, clock) {
            (Some(stamp), _) if frame_at(stamp.time_ns).abs_diff(start) > PACKET_FRAMES as u64 => None,
            (_, Some(stamp)) if stamp.uncertainty_ns <= super::PROGRAM_FRAGMENT.as_nanos() as u64 + GRACE_NS => {
                Some(now.saturating_add(super::super::MAX_SNAPSHOT_AGE_NS))
            }
            // A later native read can lack a physical timestamp while its PCM
            // still advances the same recorder cursor by an exact frame count.
            _ => retained,
        };
        self.handoff_discontinuity |=
            self.inputs.len() == 1 && input.next.is_some_and(|next| start != next);
        let end = start.saturating_add(count as u64);
        // Never allocate for a timestamp gap or an arbitrarily large fragment.
        let oldest = floor.max(end.saturating_sub(MAX_FRAMES as u64));
        self.handoff_discontinuity |= start < oldest;
        for queued in self.inputs.values_mut() {
            self.handoff_discontinuity |= queued.discard_before(oldest);
        }
        let input = self.inputs.get_mut(&id).unwrap();
        if let Some((_, _, consumed)) = &mut input.batch {
            *consumed = consumed.saturating_add(count);
        }
        if let Some(clock) = clock {
            input.observed = Some((start, clock));
        } else if input.next != Some(start) {
            input.observed = None;
        }
        input.next = Some(end);
        input.position_expires = position_expires;
        input.last_delivery = now;
        input.duration_ns = duration;
        if end <= oldest {
            return;
        }
        let skip = oldest.saturating_sub(start) as usize;
        input.pcm.extend(
            samples
                .chunks_exact(CHANNELS)
                .skip(skip)
                .map(|pair| [pair[0], pair[1]]),
        );
        input.fragments.push_back(Fragment {
            start,
            cursor: start.max(oldest),
            end,
            timing,
            provenance: provenance.clone(),
            positioned: position_expires.is_some(),
        });
    }
    #[cfg(test)]
    pub(super) fn drain(&mut self, now: u64, out: &mut [i16]) -> (usize, Option<CaptureTiming>) {
        let (len, stamp, _, _) = self.drain_positioned(now, out);
        (len, stamp)
    }

    pub(super) fn drain_positioned(
        &mut self,
        now: u64,
        out: &mut [i16],
    ) -> (usize, Option<CaptureTiming>, Option<u64>, CaptureProvenance) {
        let Some(mut frame) = self
            .inputs
            .values()
            .filter(|i| !i.suspended)
            .filter_map(Input::first)
            .min()
        else {
            return (0, None, None, CaptureProvenance::mix(0, Vec::new()));
        };
        // Never wait for a tap which hasn't started or has gone idle. A late
        // live tap gets at most one capture packet to catch up with its peers.
        let tap_frontier = self
            .inputs
            .values()
            .filter(|i| {
                !i.suspended
                    && now.saturating_sub(i.last_delivery) < i.duration_ns.saturating_add(GRACE_NS)
            })
            .filter_map(|i| i.next)
            .filter(|end| *end >= frame)
            .min()
            .unwrap_or(u64::MAX);
        let wall = frame_at(now);
        let granule = (out.len() / CHANNELS).min(PACKET_FRAMES) as u64;
        let packet_end = frame.saturating_add(granule);
        // If a complete capture packet is already queued and only the wall
        // clock limits it, wait for that packet's end. A fast poller otherwise
        // pushes individual PCM frames into the encoder separately.
        if wall < packet_end
            && tap_frontier >= packet_end
            && self
                .inputs
                .values()
                .any(|i| !i.suspended && i.covers(frame, packet_end))
        {
            return (0, None, None, CaptureProvenance::mix(0, Vec::new()));
        }
        let ready_until = tap_frontier.min(wall);
        let start = frame;
        let possible_end = start
            .saturating_add((out.len() / CHANNELS) as u64)
            .min(ready_until);
        // Keep one dependency per contributing fragment. Prefix trimming and
        // deferred publication never replace the original acquisition, and a
        // zero-valued contribution still retains its original authority.
        let mut dependencies = Vec::new();
        for input in self.inputs.values().filter(|input| !input.suspended) {
            for fragment in input
                .fragments
                .iter()
                .take_while(|fragment| fragment.cursor < possible_end)
            {
                let first = fragment.cursor.max(start);
                let end = fragment.end.min(possible_end);
                if first < end {
                    dependencies.push((
                        (first - start) as usize,
                        (first - fragment.start) as usize,
                        (end - first) as usize,
                        fragment.provenance.clone(),
                    ));
                }
            }
        }
        let mut timing = BlockTiming::default();
        let mut positioned = true;
        let mut count = 0;
        for pair in out.chunks_exact_mut(CHANNELS) {
            if frame >= ready_until
                || !self
                    .inputs
                    .values()
                    .any(|i| !i.suspended && i.first() == Some(frame))
            {
                break;
            }
            let mut sum = [0i64; CHANNELS];
            let elapsed_ns = frame_duration((count / CHANNELS) as u64);
            for input in self
                .inputs
                .values_mut()
                .filter(|i| !i.suspended && i.first() == Some(frame))
            {
                let fragment = input.fragments.front_mut().unwrap();
                positioned &= fragment.positioned;
                timing.include(fragment, frame, elapsed_ns);
                fragment.cursor = frame + 1;
                if fragment.cursor == fragment.end {
                    input.fragments.pop_front();
                }
                for (dst, sample) in sum.iter_mut().zip(input.pcm.pop_front().unwrap()) {
                    *dst += i64::from(sample);
                }
            }
            if let Some(gain) = self.output_gain {
                // Retain mix headroom until the selected output's gain is applied.
                for ((dst, sample), gain) in pair.iter_mut().zip(sum).zip(gain) {
                    *dst = (sample as f64 * gain).round() as i16;
                }
            } else {
                for (dst, sample) in pair.iter_mut().zip(sum) {
                    *dst = sample.clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16;
                }
            }
            frame += 1;
            count += CHANNELS;
        }
        if count > 0 {
            self.handoff_discontinuity |= self.emitted.is_some_and(|end| start > end);
            self.emitted = Some(frame);
        }
        let produced_frames = count / CHANNELS;
        let dependencies = dependencies
            .into_iter()
            .filter_map(|(offset, source_offset, frames, provenance)| {
                let frames = frames.min(produced_frames.saturating_sub(offset));
                (frames != 0).then(|| {
                    let provenance = provenance
                        .slice_frames(source_offset, frames)
                        .unwrap_or_else(|| provenance.unqualified_frames(frames));
                    (offset, provenance)
                })
            })
            .collect();
        let provenance = CaptureProvenance::mix(produced_frames, dependencies);
        (
            count,
            timing.finish(),
            (count > 0 && positioned).then_some(start),
            provenance,
        )
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    // These DSP fixtures never publish to a Session. Their metadata deliberately
    // contains no send grant, while exercising the same provenance-bearing path.
    fn push_ungranted(
        mixer: &mut Mixer,
        id: u32,
        samples: &[i16],
        timing: Option<CaptureTiming>,
        now: u64,
    ) {
        let provenance = CaptureProvenance::mix(samples.len() / CHANNELS, Vec::new());
        mixer.push(id, samples, timing, now, &provenance);
    }

    fn positioned(
        mixer: &mut Mixer,
        now: u64,
        out: &mut [i16],
    ) -> (usize, Option<CaptureTiming>, Option<u64>) {
        let (len, timing, position, provenance) = mixer.drain_positioned(now, out);
        let frames = len / CHANNELS;
        if frames != 0 {
            assert!(provenance.slice_frames(0, frames).is_some());
        }
        assert!(provenance.slice_frames(frames, 1).is_none());
        (len, timing, position)
    }

    fn at(frame: usize) -> u64 {
        (frame as u64 * 1_000_000_000).div_ceil(u64::from(SAMPLE_RATE))
    }

    fn stamp(time_ns: u64) -> Option<CaptureTiming> {
        Some(CaptureTiming {
            time_ns,
            uncertainty_ns: 0,
        })
    }

    #[test]
    fn independently_timed_programs_keep_their_selected_mix_spacing_and_source_uncertainty() {
        let pcm = [17; 24 * CHANNELS];
        let mut out = pcm;
        for gap in [417, 508, 561] {
            let mut mixer = Mixer::default();
            for (id, start) in [(1, 10_000), (2, 10_048 + gap)] {
                mixer.add(id);
                for (offset, uncertainty_ns) in [(0, 5_100_000), (24, 13_000_000)] {
                    let frame = start + offset;
                    let timing = Some(CaptureTiming { time_ns: at(frame), uncertainty_ns });
                    push_ungranted(&mut mixer, id, &pcm, timing, at(frame + 24));
                    assert_eq!(
                        positioned(&mut mixer, at(frame + 24), &mut out),
                        (pcm.len(), timing, Some(frame as u64)),
                    );
                    assert_eq!(out, pcm);
                }
                mixer.remove(id);
            }
        }
    }

    #[test]
    fn a_mix_position_needs_a_corroborating_native_clock_from_every_contributor() {
        let pcm = [17; 24 * CHANNELS];
        let mut out = pcm;
        for (source, uncertainty) in [(0, 0), (9_600, 5_100_000), (10_000, 13_000_000)] {
            let mut mixer = Mixer::default();
            mixer.add(1);
            mixer.add(2);
            let now = at(10_024);
            push_ungranted(&mut mixer, 1, &pcm, stamp(at(10_000)), now);
            let other = (source > 0).then_some(CaptureTiming {
                time_ns: at(source),
                uncertainty_ns: uncertainty,
            });
            push_ungranted(&mut mixer, 2, &pcm, other, now);
            let (len, _, position) = positioned(&mut mixer, now, &mut out);
            assert_eq!((len, position), (pcm.len(), None));
            assert_eq!(out, [34; 24 * CHANNELS]);
        }
    }

    #[test]
    fn counted_suffix_keeps_its_mix_position_across_a_missing_stamp_until_the_native_cursor_breaks() {
        let mut mixer = Mixer::default();
        let pcm = [5; 24 * CHANNELS];
        let mut out = pcm;
        mixer.add(7);
        for (start, native, positioned) in [
            (10_000, Some(5_100_000), true),
            (10_024, None, true),
            (10_048, Some(13_000_000), true),
            (10_072, None, false),
            (10_096, Some(13_000_000), false),
        ] {
            if start == 10_072 {
                mixer.invalidate_position(7);
            }
            let stamp = native.map(|uncertainty_ns| CaptureTiming {
                time_ns: at(start),
                uncertainty_ns,
            });
            let now = at(start + 24);
            push_ungranted(&mut mixer, 7, &pcm, stamp, now);
            assert_eq!(
                positioned(&mut mixer, now, &mut out),
                (pcm.len(), stamp, positioned.then_some(start as u64)),
            );
        }
    }

    #[test]
    fn renewing_recordings_discards_queued_pcm_and_preserves_effective_gain() {
        let mut mixer = Mixer::default();
        mixer.set_gain([0.0, 0.5]);
        mixer.add(10);
        push_ungranted(&mut mixer, 10, &[500, 800], stamp(at(8)), at(9));
        mixer.clear_inputs();
        let mut out = [0; CHANNELS];
        assert_eq!(mixer.drain(at(12), &mut out).0, 0);
        mixer.add(10);
        push_ungranted(&mut mixer, 10, &[600, 400], stamp(at(12)), at(13));
        assert_eq!(mixer.drain(at(14), &mut out).0, CHANNELS);
        assert_eq!(out, [0, 200]);
    }

    #[test]
    fn handoff_reports_each_inferred_gap_on_push_and_at_the_actual_drain_boundary() {
        let mut mixer = Mixer::default();
        mixer.add(1);
        let pcm = [7; 4 * CHANNELS];
        let mut out = pcm;
        push_ungranted(&mut mixer, 1, &pcm, stamp(at(0)), at(8));
        push_ungranted(&mut mixer, 1, &pcm, stamp(at(4)), at(8));
        assert!(!mixer.take_handoff_discontinuity());
        assert_eq!(mixer.drain(at(8), &mut out).0, out.len());
        assert!(!mixer.take_handoff_discontinuity());
        push_ungranted(&mut mixer, 1, &pcm, stamp(at(2400)), at(2404));
        assert!(mixer.take_handoff_discontinuity());
        // One old fragment is still queued. Its normal drain is contiguous.
        assert_eq!(mixer.drain(at(2404), &mut out).0, out.len());
        assert!(!mixer.take_handoff_discontinuity());
        assert_eq!(mixer.drain(at(2404), &mut out).0, out.len());
        assert!(mixer.take_handoff_discontinuity());
        assert!(!mixer.take_handoff_discontinuity());
    }

    #[test]
    fn handoff_reports_discarded_new_and_previously_queued_audio() {
        let mut mixer = Mixer::default();
        mixer.add(1);
        let big = vec![9; (MAX_FRAMES + 1) * CHANNELS];
        push_ungranted(&mut mixer, 1, &big, None, at(MAX_FRAMES + 1));
        assert!(mixer.take_handoff_discontinuity());
        let pcm = [7; 4 * CHANNELS];
        push_ungranted(&mut mixer, 1, &pcm, None, at(MAX_FRAMES + 5));
        assert!(mixer.take_handoff_discontinuity());
        mixer.discard_staged();
        assert_eq!(mixer.drain(at(MAX_FRAMES + 5), &mut [0; 8]).0, 0);
        push_ungranted(&mut mixer, 1, &pcm, None, at(MAX_FRAMES + 9));
        assert_eq!(mixer.drain(at(MAX_FRAMES + 9), &mut [0; 8]).0, pcm.len());
        assert!(!mixer.take_handoff_discontinuity());
    }

    #[test]
    fn independent_taps_mix_once_before_clipping_and_keep_the_source_time() {
        for ids in [[1, 2, 3], [3, 2, 1]] {
            let mut mixer = Mixer::default();
            for id in ids {
                mixer.add(id);
                let value = if id == 3 { -30_000 } else { 30_000 };
                push_ungranted(&mut mixer, id, &[value, -value, value, -value], stamp(at(3)), at(5));
            }
            let mut out = [0; 4];
            let (n, observed) = mixer.drain(at(5), &mut out);
            assert_eq!(n, 4);
            assert_eq!(observed, stamp(at(3)));
            assert_eq!(out, [30_000, -30_000, 30_000, -30_000]);
            assert_eq!(mixer.drain(at(6), &mut out).0, 0);
        }
    }

    #[test]
    fn output_gain_applies_to_each_wide_channel_before_clipping() {
        let mut mixer = Mixer::default();
        for id in [1, 2] {
            mixer.add(id);
            push_ungranted(&mut mixer, id, &[24_000, -24_000, -24_000, 24_000], stamp(at(3)), at(5));
        }
        mixer.set_gain([0.125, 0.25]);
        let mut out = [0; 4];
        assert_eq!(mixer.drain(at(5), &mut out), (4, stamp(at(3))));
        assert_eq!(out, [6000, -12000, -6000, 12000]);
    }

    #[test]
    fn changing_output_gain_preserves_queued_frames_and_capture_time() {
        let mut mixer = Mixer::default();
        mixer.add(1);
        push_ungranted(&mut mixer,
            1,
            &[7, -7, 17, -17, -24000, 24000, 5, -5],
            stamp(at(9)),
            at(13),
        );
        let mut out = [0; 2];
        for (i, (gain, expected)) in [
            ([0.0, 0.0], [0, 0]),
            ([0.5, 0.5], [9, -9]),
            ([2.0, f64::MAX], [i16::MIN, i16::MAX]),
            ([1.0, 1.0], [5, -5]),
        ]
        .into_iter()
        .enumerate()
        {
            mixer.set_gain(gain);
            let (n, timing) = mixer.drain(at(13), &mut out);
            assert_eq!(n, 2);
            assert_eq!(out, expected);
            assert_eq!(timing.unwrap().time_ns, at(9) + frame_duration(i as u64));
        }
    }

    #[test]
    fn invalid_output_gain_silences_only_its_channel() {
        let mut mixer = Mixer::default();
        mixer.add(1);
        for (i, gain) in [f64::INFINITY, f64::NAN, -1.0].into_iter().enumerate() {
            let now = at(120 + i);
            push_ungranted(&mut mixer, 1, &[19, -19], None, now);
            mixer.set_gain([gain, 1.0]);
            let mut out = [0; 2];
            assert_eq!(mixer.drain(now, &mut out), (2, None));
            assert_eq!(out, [0, -19]);
        }
    }

    #[test]
    fn restoring_one_channel_silences_its_queued_samples_including_suspended_taps() {
        let mut mixer = Mixer::default();
        for (id, samples) in [(1, [9, -7]), (2, [11, 13])] {
            mixer.add(id);
            push_ungranted(&mut mixer, id, &samples, stamp(at(9)), at(10));
        }
        mixer.suspend(2);
        mixer.silence_pending([true, false]);
        mixer.resume(2);
        for (id, samples) in [(1, [5, 7]), (2, [11, -4])] {
            push_ungranted(&mut mixer, id, &samples, stamp(at(10)), at(11));
        }
        let mut out = [0; 2];
        assert_eq!(mixer.drain(at(11), &mut out), (2, stamp(at(9))));
        assert_eq!(out, [0, 6]);
        assert_eq!(mixer.drain(at(11), &mut out), (2, stamp(at(10))));
        assert_eq!(out, [16, 3]);
    }

    #[test]
    fn one_live_input_never_waits_for_an_unstarted_tap() {
        let mut mixer = Mixer::default();
        mixer.add(1);
        mixer.add(2);
        push_ungranted(&mut mixer, 1, &[19, -11], None, at(120));
        let mut out = [0; 2];
        assert_eq!(mixer.drain(at(120), &mut out), (2, None));
        assert_eq!(out, [19, -11]);
    }

    #[test]
    fn staggered_taps_mix_by_source_frame_and_omit_unknown_timing() {
        let mut mixer = Mixer::default();
        mixer.add(1);
        mixer.add(2);
        push_ungranted(&mut mixer, 1, &[3, 3, 3, 3, 3, 3], stamp(at(80)), at(90));
        push_ungranted(&mut mixer, 2, &[7, 7, 7, 7], None, at(83));
        let mut out = [0; 2];
        assert_eq!(mixer.drain(at(90), &mut out), (2, stamp(at(80))));
        assert_eq!(out, [3; 2]);
        assert_eq!(mixer.drain(at(90), &mut out), (2, None));
        assert_eq!(out, [10; 2]);
    }

    #[test]
    fn an_active_tap_can_arrive_late_then_a_dead_tap_cannot_hold_up_the_mix() {
        let mut mixer = Mixer::default();
        mixer.add(10);
        mixer.add(11);
        push_ungranted(&mut mixer, 10, &[1; 4], stamp(at(48)), at(52));
        push_ungranted(&mut mixer, 11, &[2; 4], stamp(at(48)), at(52));
        let mut out = [0; 4];
        assert_eq!(mixer.drain(at(52), &mut out).0, 4);
        push_ungranted(&mut mixer, 10, &[1; 4], stamp(at(50)), at(54));
        assert_eq!(mixer.drain(at(54), &mut out).0, 0);
        push_ungranted(&mut mixer, 11, &[2; 4], stamp(at(50)), at(55));
        assert_eq!(mixer.drain(at(55), &mut out).0, 4);
        assert_eq!(out, [3; 4]);
        push_ungranted(&mut mixer, 10, &[4; 4], stamp(at(52)), at(56));
        assert_eq!(mixer.drain(at(56), &mut out).0, 0);
        assert_eq!(mixer.drain(at(58) + GRACE_NS, &mut out).0, 4);
        assert_eq!(out, [4; 4]);
        // Unregistering a moved tap revokes even its already-recorded samples.
        mixer.remove(11);
        push_ungranted(&mut mixer, 10, &[5; 2], None, at(57) + GRACE_NS);
        mixer.remove(10);
        assert_eq!(mixer.drain(at(57) + GRACE_NS, &mut out).0, 0);
    }

    #[test]
    fn imprecise_capture_estimates_never_shift_a_continuous_input() {
        let mut mixer = Mixer::default();
        mixer.add(1);
        let mut out = [0; 6];
        let uncertain = Some(CaptureTiming {
            time_ns: at(100),
            uncertainty_ns: 100_000_000,
        });
        push_ungranted(&mut mixer, 1, &[7, 8], uncertain, at(5000));
        push_ungranted(&mut mixer, 1, &[9, 10, 11, 12], uncertain, at(5010));
        assert_eq!(mixer.drain(at(5010), &mut out).0, 6);
        assert_eq!(out, [7, 8, 9, 10, 11, 12]);
    }

    #[test]
    fn removed_tap_cannot_contribute_buffered_audio_after_its_route_changes() {
        let mut mixer = Mixer::default();
        mixer.add(1);
        mixer.add(2);
        push_ungranted(&mut mixer, 1, &[5; 8], stamp(at(10)), at(14));
        push_ungranted(&mut mixer, 2, &[9; 8], stamp(at(10)), at(14));
        let mut first = [0; 2];
        assert_eq!(mixer.drain(at(14), &mut first).0, 2);
        assert_eq!(first, [14; 2]);
        mixer.remove(2);
        let mut rest = [0; 6];
        assert_eq!(mixer.drain(at(14), &mut rest).0, 6);
        assert_eq!(rest, [5; 6]);
        push_ungranted(&mut mixer, 2, &[9; 8], stamp(at(14)), at(18));
        assert_eq!(mixer.drain(at(18), &mut rest).0, 0);
    }

    #[test]
    fn a_late_joining_tap_discards_only_its_already_mixed_prefix() {
        let mut mixer = Mixer::default();
        mixer.add(1);
        push_ungranted(&mut mixer, 1, &[1; 20], stamp(at(400)), at(410));
        let mut out = [0; 20];
        assert_eq!(mixer.drain(at(410), &mut out).0, 20);
        // The new tap offers two old frames and two that overlap current audio.
        mixer.add(2);
        push_ungranted(&mut mixer, 1, &[3; 4], stamp(at(410)), at(412));
        push_ungranted(&mut mixer, 2, &[90, 90, 91, 91, 6, 6, 7, 7], stamp(at(408)), at(412));
        assert_eq!(mixer.drain(at(412), &mut out).0, 4);
        assert_eq!(out[..4], [9, 9, 10, 10]);
        push_ungranted(&mut mixer, 1, &[3; 2], stamp(at(412)), at(413));
        push_ungranted(&mut mixer, 2, &[8, 8], stamp(at(412)), at(413));
        assert_eq!(mixer.drain(at(413), &mut out).0, 2);
        assert_eq!(out[..2], [11, 11]);
    }

    #[test]
    fn a_reopened_tap_is_audible_when_its_initial_clock_predates_capture_storage() {
        let mut mixer = Mixer::default();
        mixer.add(1);
        let n = PACKET_FRAMES * 2;
        let now = SAMPLE_RATE as usize;
        let input = vec![19; n * CHANNELS];
        let mut out = vec![0; input.len()];
        push_ungranted(&mut mixer, 1, &input, stamp(at(now - n)), at(now));
        assert_eq!(mixer.drain(at(now), &mut out).0, input.len());
        mixer.remove(1);
        mixer.add(1);
        mixer.begin_batch(1, n, at(now + n));
        let stale = at(now - (SAMPLE_RATE as usize / 4));
        push_ungranted(&mut mixer, 1, &input, stamp(stale), at(now + n));
        let (count, observed) = mixer.drain(at(now + n), &mut out);
        assert_eq!(count, input.len());
        assert_eq!(out, input);
        assert_eq!(observed, stamp(stale));
    }

    #[test]
    fn a_drained_tap_rejoins_the_current_sink_clock_after_a_pause() {
        let mut mixer = Mixer::default();
        mixer.add(1);
        push_ungranted(&mut mixer, 1, &[1, 1], stamp(at(1000)), at(1001));
        let mut out = [0; 2];
        assert_eq!(mixer.drain(at(1001), &mut out).0, 2);
        mixer.add(2);
        for n in 49000..49003 {
            push_ungranted(&mut mixer, 1, &[3, 3], stamp(at(n)), at(n + 1));
            push_ungranted(&mut mixer, 2, &[5, 5], stamp(at(n)), at(n + 1));
            assert_eq!(mixer.drain(at(n + 1), &mut out), (2, stamp(at(n))));
            assert_eq!(out, [8, 8]);
        }
    }

    #[test]
    fn timing_of_every_contributing_sample_is_bounded_or_marked_unknown() {
        for known in [false, true] {
            let mut mixer = Mixer::default();
            mixer.add(1);
            mixer.add(2);
            // A starts at frame 10. B joins it one source frame later and
            // carries broad timestamp uncertainty, assigned by arrival time.
            push_ungranted(&mut mixer, 1, &[3; 6], stamp(at(10)), at(13));
            let second = known.then_some(CaptureTiming {
                time_ns: at(11),
                uncertainty_ns: 4_000_000,
            });
            push_ungranted(&mut mixer, 2, &[5; 4], second, at(13));
            let mut out = [0; 6];
            let (count, timing) = mixer.drain(at(13), &mut out);
            assert_eq!(count, 6);
            assert_eq!(out, [3, 3, 8, 8, 8, 8]);
            if known {
                let t = timing.unwrap();
                assert_eq!(t.time_ns.saturating_sub(t.uncertainty_ns), 0);
                assert!(t.time_ns + t.uncertainty_ns >= at(10) + 4_000_000);
            } else {
                assert_eq!(timing, None);
            }
        }
    }

    #[test]
    fn provider_batches_from_two_taps_do_not_create_two_timelines() {
        for period in [128, 480, 1024, 2048] {
            let lag = period * 3 / 8 / 8 * 8;
            let mut mixer = Mixer::default();
            mixer.add(1);
            mixer.add(2);
            let mut generated = [0i16; PACKET_FRAMES * CHANNELS];
            let mut out = [0i16; PACKET_FRAMES * CHANNELS];
            let mut total = 0;
            let mut mixed = 0;
            for wall in (0..=period * 80).step_by(8) {
                let now = at(wall);
                for (id, phase) in [(1, 0), (2, lag)] {
                    if wall < period + phase || (wall - phase) % period != 0 {
                        continue;
                    }
                    mixer.begin_batch(id, period, now);
                    for pair in generated.chunks_exact_mut(CHANNELS) {
                        pair.copy_from_slice(if id == 1 { &[200, 0] } else { &[0, 37] });
                    }
                    for start in (0..period).step_by(PACKET_FRAMES) {
                        let n = (period - start).min(PACKET_FRAMES);
                        push_ungranted(&mut mixer, id, &generated[..n * CHANNELS], None, now);
                    }
                }
                loop {
                    let (n, _) = mixer.drain(now, &mut out);
                    if n == 0 {
                        break;
                    }
                    total += n / CHANNELS;
                    mixed += out[..n]
                        .chunks_exact(CHANNELS)
                        .filter(|pair| *pair == [200, 37])
                        .count();
                }
                assert!(
                    total <= wall,
                    "period {period}: {total} output frames by wall {wall}"
                );
            }
            assert!(
                total >= 78 * period,
                "period {period} generated only {total} frames"
            );
            assert!(
                mixed >= 77 * period,
                "period {period} mixed only {mixed} of {total}"
            );
        }
    }

    #[test]
    fn wall_limited_packets_finish_as_one_write_and_short_tails_still_drain() {
        let mut mixer = Mixer::default();
        mixer.add(1);
        let start = 1000;
        let packet = vec![7; PACKET_FRAMES * CHANNELS];
        let mut out = vec![0; packet.len()];
        push_ungranted(&mut mixer, 1, &packet, stamp(at(start)), at(start + 1));
        for offset in 1..PACKET_FRAMES {
            assert_eq!(mixer.drain(at(start + offset), &mut out).0, 0);
        }
        let end = start + PACKET_FRAMES;
        assert_eq!(mixer.drain(at(end), &mut out).0, packet.len());
        assert_eq!(out, packet);
        push_ungranted(&mut mixer, 1, &[1; 6], stamp(at(end)), at(end + 3));
        assert_eq!(mixer.drain(at(end + 3), &mut out).0, 6);
        assert_eq!(out[..6], [1; 6]);
    }

    #[test]
    fn late_dispatch_preserves_contiguous_source_frames_and_detects_real_program_gaps() {
        for (wall_gap, source_gap, skipped_ns) in [
            (103_700_000, 4_900_000, 0),
            (85_900_000, 5_000_000, 0),
            (71_800_000, 5_000_000, 0),
            (66_700_000, 5_100_000, 0),
            (53_400_000, 52_600_000, 47_600_000),
        ] {
            let now = 1_000_000_000;
            let stamp = |offset| {
                Some(CaptureTiming {
                    time_ns: now - 5_000_000 + offset,
                    uncertainty_ns: 5_100_000,
                })
            };
            let mut mixer = Mixer::default();
            mixer.add(1);
            let packet = [99; 240 * CHANNELS];
            let mut out = [0; 240 * CHANNELS];
            push_ungranted(&mut mixer, 1, &packet, stamp(0), now);
            assert_eq!(mixer.drain(now, &mut out).0, packet.len());
            push_ungranted(&mut mixer, 1, &packet, stamp(source_gap), now + wall_gap);
            assert_eq!(
                mixer.inputs[&1].first(),
                Some(frame_at(now) + frame_at(skipped_ns))
            );
            assert_eq!(mixer.drain(now + wall_gap, &mut out).0, packet.len());
            assert_eq!(out, packet);
        }
    }

    #[test]
    fn quarantined_program_does_not_block_or_replay_over_the_remaining_stream() {
        let mut mixer = Mixer::default();
        mixer.add(1);
        mixer.add(2);
        push_ungranted(&mut mixer, 1, &[4; 8], stamp(at(8)), at(12));
        push_ungranted(&mut mixer, 2, &[5; 8], stamp(at(8)), at(12));
        mixer.suspend(2);
        let mut first = [0; 4];
        assert_eq!(mixer.drain(at(12), &mut first).0, 4);
        assert_eq!(first, [4; 4]);
        push_ungranted(&mut mixer, 2, &[100; 4], stamp(at(12)), at(14));
        assert!(!mixer.take_handoff_discontinuity());
        mixer.resume(2);
        assert!(mixer.take_handoff_discontinuity());
        assert_eq!(mixer.drain(at(14), &mut first).0, 4);
        assert_eq!(first, [9; 4]);
        assert_eq!(mixer.drain(at(14), &mut first).0, 0);
    }

    #[test]
    fn coalesced_batch_keeps_its_proven_start_after_partial_capture_loss() {
        for first in [240, 1200] {
            let mut m = Mixer::default();
            m.add(1);
            let mut block = [2; 240 * CHANNELS];
            push_ungranted(&mut m, 1, &block, stamp(0), at(240));
            assert_eq!(m.drain(at(240), &mut block).0, block.len());
            m.begin_batch(1, 5040 - first, at(5040));
            for offset in (first..5040).step_by(PACKET_FRAMES) {
                push_ungranted(&mut m,
                    1,
                    &block[..PACKET_FRAMES * CHANNELS],
                    stamp(at(offset)),
                    at(5040),
                );
            }
            assert_eq!(m.inputs[&1].first(), Some(first as u64));
        }
    }

    #[test]
    fn undrained_tail_and_new_epoch_mix_at_their_original_positions() {
        let mut m = Mixer::default();
        m.add(1);
        push_ungranted(&mut m, 1, &[1; 240 * CHANNELS], stamp(0), at(240));
        let mut initial = [0; 120 * CHANNELS];
        assert_eq!(m.drain(at(240), &mut initial).0, initial.len());
        push_ungranted(&mut m, 1, &[7; 240 * CHANNELS], stamp(at(4800)), at(5040));
        assert_eq!(m.inputs[&1].pcm.len(), 360);
        assert!(m.inputs[&1].pcm.capacity() < 960);
        m.add(2);
        let mut out = vec![3; (5040 - 120) * CHANNELS];
        push_ungranted(&mut m, 2, &out, stamp(at(120)), at(5040));
        let mut n = 0;
        while n < out.len() {
            let produced = m.drain(at(8000), &mut out[n..]).0;
            assert!(produced > 0, "mix stalled at frame {}", 120 + n / CHANNELS);
            n += produced;
        }
        for (i, pair) in out.chunks_exact(CHANNELS).enumerate() {
            let frame = 120 + i;
            let expected = if frame < 240 {
                4
            } else if frame >= 4800 {
                10
            } else {
                3
            };
            assert_eq!(
                pair, [expected; CHANNELS],
                "wrong contributor at frame {frame}"
            );
        }
    }

    #[test]
    fn long_lived_tap_projects_timing_across_five_untimed_days() {
        let five_days = 5 * 24 * 60 * 60;
        let next = five_days * u64::from(SAMPLE_RATE);
        let end_ns = five_days * 1_000_000_000;
        let now = end_ns + 100_000_000;
        let actual = now - 5_000_000;
        let input = Input {
            next: Some(next),
            observed: Some((0, stamp(0).unwrap())),
            last_delivery: end_ns,
            duration_ns: 5_000_000,
            ..Input::default()
        };
        assert_eq!(
            input.next_frame(frame_at(actual), next, stamp(actual), now, 5_000_000),
            frame_at(actual)
        );
    }

    #[test]
    fn two_discontinuous_fragments_delivered_in_one_poll_keep_their_source_times() {
        let mut m = Mixer::default();
        m.add(1);
        let samples = [9; PACKET_FRAMES * CHANNELS];
        m.begin_batch(1, 2 * PACKET_FRAMES, at(4800));
        push_ungranted(&mut m, 1, &samples, stamp(0), at(4800));
        push_ungranted(&mut m, 1, &samples, stamp(at(2400)), at(4800));
        let mut out = [0; 2 * PACKET_FRAMES * CHANNELS];
        assert_eq!(m.drain(at(4800), &mut out).0, samples.len());
        assert_eq!(m.inputs[&1].first(), Some(2400));
        assert_eq!(m.drain(at(4800), &mut out).0, samples.len());
    }

    #[test]
    fn a_short_due_tail_is_not_held_for_a_noncontiguous_future_packet() {
        let mut m = Mixer::default();
        m.add(1);
        let broad = Some(CaptureTiming {
            time_ns: 0,
            uncertainty_ns: 3_000_000,
        });
        push_ungranted(&mut m, 1, &[4; CHANNELS], broad, at(501));
        let mut out = [9; PACKET_FRAMES * CHANNELS];
        push_ungranted(&mut m, 1, &out, stamp(at(600)), at(610));
        assert_eq!(m.drain(at(610), &mut out).0, CHANNELS);
        assert_eq!(out[..CHANNELS], [4; CHANNELS]);
        assert_eq!(m.inputs[&1].first(), Some(600));
    }

    #[test]
    fn an_outdated_tap_cannot_hold_up_current_audio_from_a_healthy_program() {
        let mut m = Mixer::default();
        m.add(1);
        m.add(2);
        let small = [4; 240 * CHANNELS];
        push_ungranted(&mut m, 1, &small, stamp(0), at(240));
        push_ungranted(&mut m, 2, &small, stamp(0), at(240));
        let mut out = vec![0; 4560 * CHANNELS];
        assert_eq!(m.drain(at(240), &mut out).0, small.len());
        push_ungranted(&mut m, 1, &out, stamp(at(240)), at(4800));
        assert_eq!(m.drain(at(4800), &mut out).0, out.len());
        push_ungranted(&mut m, 1, &small, stamp(at(4800)), at(5040));
        push_ungranted(&mut m, 2, &small, stamp(at(240)), at(5040));
        assert_eq!(m.drain(at(5040), &mut out).0, small.len());
        assert_eq!(out[..small.len()], small);
    }

    #[test]
    fn an_untimed_tap_rejoins_after_a_larger_previous_provider_period() {
        let mut mixer = Mixer::default();
        mixer.add(1);
        mixer.add(2);
        let mut initial = vec![2; 3840 * CHANNELS];
        push_ungranted(&mut mixer, 1, &initial, None, at(3840));
        push_ungranted(&mut mixer, 2, &initial, None, at(3840));
        assert_eq!(mixer.drain(at(3840), &mut initial).0, initial.len());
        let mut advanced = vec![3; (8400 - 3840) * CHANNELS];
        push_ungranted(&mut mixer, 1, &advanced, None, at(8400));
        assert_eq!(mixer.drain(at(8400), &mut advanced).0, advanced.len());
        let mut block = [2; 240 * CHANNELS];
        push_ungranted(&mut mixer, 1, &block, None, at(8640));
        push_ungranted(&mut mixer, 2, &block, None, at(8640));
        assert_eq!(mixer.drain(at(8640), &mut block).0, block.len());
        assert_eq!(block, [4; 240 * CHANNELS]);
    }

    #[test]
    fn oversized_burst_retains_new_pcm_without_allocating_for_past_gaps() {
        let mut mixer = Mixer::default();
        mixer.add(1);
        let mut big = vec![0; (MAX_FRAMES + 10) * CHANNELS];
        big[20] = 22;
        push_ungranted(&mut mixer, 1, &big, None, at(50000));
        assert_eq!(mixer.inputs[&1].pcm.len(), MAX_FRAMES);
        let mut out = [0; 2];
        assert_eq!(mixer.drain(at(50000), &mut out).0, 2);
        assert_eq!(out, [22, 0]);
        mixer.remove(1);
        mixer.add(2);
        push_ungranted(&mut mixer, 2, &[1, 2], None, at(500000));
        assert_eq!(mixer.inputs[&2].pcm.len(), 1);
        assert_eq!(mixer.drain(at(500000), &mut out).0, 2);
        assert_eq!(out, [1, 2]);
    }
}
