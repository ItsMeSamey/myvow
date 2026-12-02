//! Run-length encoding of *observed* canonical 10 ms LC3 units.
use crate::codec::{self, PrimaryFormat};
use crate::wire::Kind;

pub(crate) const SPAN_BYTES: usize = 18;
pub(crate) const DOUBLE_SPAN_BYTES: usize = 2 * SPAN_BYTES;
pub(crate) const PING_SPAN_BYTES: usize = 8 + SPAN_BYTES;
pub(crate) const TIMED_PING_SPAN_BYTES: usize = PING_SPAN_BYTES + 8;
pub(crate) const WRAP_BYTES: usize = SPAN_BYTES + 1;
// Every Opus predictor step is replayed. Bound each certificate even if a
// peer sleeps through many checkpoints or supplies an invalid large range.
const MAX_OPUS_SPAN: u64 = 50;
const SUFFIX_SLOTS: u64 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SilenceSpan {
    pub(crate) first: u64,
    pub(crate) end: u64,
    pub(crate) format: PrimaryFormat,
    pub(crate) unit_bytes: u8,
}

impl SilenceSpan {
    pub(crate) fn bytes(self) -> [u8; SPAN_BYTES] {
        let mut bytes = [0; SPAN_BYTES];
        bytes[..8].copy_from_slice(&self.first.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.end.to_le_bytes());
        bytes[16] = self.format as u8;
        bytes[17] = self.unit_bytes;
        bytes
    }

    pub(crate) fn read(bytes: &[u8]) -> Option<Self> {
        let bytes: &[u8; SPAN_BYTES] = bytes.try_into().ok()?;
        let first = u64::from_le_bytes(bytes[..8].try_into().ok()?);
        let end = u64::from_le_bytes(bytes[8..16].try_into().ok()?);
        if bytes[16] == PrimaryFormat::Opus as u8 {
            let count = end.checked_sub(first)?;
            let profile = bytes[17];
            codec::opus_quiet_packet(profile)?;
            return (1..=MAX_OPUS_SPAN).contains(&count).then_some(Self {
                first, end, format: PrimaryFormat::Opus, unit_bytes: profile,
            });
        }
        let (format, channels) = match bytes[16] {
            n if n == PrimaryFormat::Lc3Mono10 as u8 => (PrimaryFormat::Lc3Mono10, 1),
            n if n == PrimaryFormat::Lc3Stereo10 as u8 => (PrimaryFormat::Lc3Stereo10, 2),
            _ => return None,
        };
        let unit_bytes = bytes[17];
        (first < end
            && (codec::MIN_LC3_UNIT_BYTES..=codec::MAX_PACKET / channels)
                .contains(&usize::from(unit_bytes)))
        .then_some(Self {
            first,
            end,
            format,
            unit_bytes,
        })
    }

    pub(crate) fn precedes(self, header: &[u8]) -> bool {
        let Ok(word) = <[u8; 4]>::try_from(header.get(..4).unwrap_or_default()) else {
            return false;
        };
        let distance =
            u32::from_le_bytes(word).wrapping_sub(self.end as u32) & codec::SEQUENCE_MASK;
        u64::from(distance) < SUFFIX_SLOTS
    }
}

pub(crate) struct FollowingAudio<'a> {
    pub(crate) span: Option<SilenceSpan>,
    #[cfg(feature = "audio-latency")]
    pub(crate) tag: Option<crate::latency::AudioTag>,
    #[cfg(not(feature = "audio-latency"))]
    pub(crate) tag: Option<codec::AudioTag>,
    pub(crate) audio: &'a [u8],
}

impl<'a> FollowingAudio<'a> {
    pub(crate) fn read(bytes: &'a [u8]) -> Option<Self> {
        let (prefix, body) = bytes.split_at_checked(WRAP_BYTES)?;
        let (kind, range) = prefix.split_last()?;
        let (tag, audio) = match Kind::decode(*kind, body.len())? {
            Kind::Lc3Audio => (None, body),
            #[cfg(feature = "audio-latency")]
            Kind::TaggedLc3 => {
                let (mark, audio) = body.split_at(crate::latency::TAG_BYTES);
                (crate::latency::AudioTag::decode(mark), audio)
            }
            _ => return None,
        };
        // Even an unusable certificate must not swallow a valid primary.
        let span = SilenceSpan::read(range).filter(|span| span.precedes(audio));
        Some(Self { span, tag, audio })
    }
}

pub(crate) type Profile = (PrimaryFormat, u8);

pub(crate) struct Entry {
    pub(crate) preceding: Option<SilenceSpan>,
    pub(crate) current: SilenceSpan,
}

impl Entry {
    pub(crate) fn write(self, body: &mut [u8; DOUBLE_SPAN_BYTES]) -> &[u8] {
        let offset = if let Some(earlier) = self.preceding {
            body[..SPAN_BYTES].copy_from_slice(&earlier.bytes());
            SPAN_BYTES
        } else {
            0
        };
        let end = offset + SPAN_BYTES;
        body[offset..end].copy_from_slice(&self.current.bytes());
        &body[..end]
    }
}

pub(crate) enum Transmission {
    Primary(Option<SilenceSpan>),
    Silent(Option<Entry>),
}

#[derive(Default)]
pub(crate) struct Sender {
    source: Option<u64>,
    previous: Option<(u64, Profile)>,
    current: Option<SilenceSpan>,
    closed: Option<SilenceSpan>,
    extended: bool,
}

impl Sender {
    // A discontinuity prohibits extending the certified interval. A live
    // peer may still need the last completed interval beside its next primary.
    pub(crate) fn break_source(&mut self) {
        self.previous = None;
        if let Some(span) = self.current.take() {
            self.closed = Some(span);
        }
        self.extended = false;
    }

    pub(crate) fn plan(
        &mut self,
        sequence: u64,
        source: u64,
        profile: Option<Profile>,
        tagged: bool,
    ) -> Transmission {
        if self.source != Some(source) {
            self.break_source();
            self.source = Some(source);
        }
        if let Some(profile) = profile.filter(|profile| {
            !tagged
                && !self.current.is_some_and(|span| span.format == PrimaryFormat::Opus
                    && span.end - span.first >= MAX_OPUS_SPAN)
                && sequence
                    .checked_sub(1)
                    .is_some_and(|n| self.previous == Some((n, *profile)))
        }) {
            let entering = self.current.is_none();
            let span = self.current.get_or_insert(SilenceSpan {
                first: sequence,
                end: sequence,
                format: profile.0,
                unit_bytes: profile.1,
            });
            span.end = sequence + 1;
            self.previous = Some((sequence, profile));
            self.extended = !entering;
            // A timing-bearing primary can close one range and immediately
            // lead into the next. Repeat its closure if that carrier was lost.
            let entry = entering.then(|| Entry {
                preceding: self.closed.filter(|closed| {
                    sequence
                        .checked_sub(closed.end)
                        .is_some_and(|distance| distance < SUFFIX_SLOTS)
                }),
                current: *span,
            });
            return Transmission::Silent(entry);
        }
        self.break_source();
        self.closed = self.closed.filter(|span| {
            sequence
                .checked_sub(span.end)
                .is_some_and(|offset| offset < SUFFIX_SLOTS)
        });
        Transmission::Primary(self.closed)
    }

    /// Extend the active range across observed zero PCM for which the encoder
    /// reached a verified, bit-identical fixed point at this profile.
    pub(crate) fn extend_fixed(&mut self, end: u64) {
        let span = self.current.as_mut().expect("only a live silence span can extend");
        debug_assert!(span.end < end);
        span.end = end;
        self.previous = Some((end - 1, (span.format, span.unit_bytes)));
        self.extended = true;
    }

    // An ordinary heartbeat carries exactly the extension observed since the
    // entry or last report. No additional timer or silence datagram is needed.
    pub(crate) fn take_checkpoint(&mut self) -> Option<SilenceSpan> {
        if std::mem::take(&mut self.extended) {
            self.current
        } else {
            None
        }
    }

    // Only a successfully handed off, plain canonical primary can cue the
    // receiver ahead of the first silence notice. Preserve terminal repair.
    pub(crate) fn submitted(&mut self, sequence: u64, profile: Option<Profile>, protected: bool) {
        self.previous = profile
            .filter(|_| !protected)
            .map(|profile| (sequence, profile));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const QUIET: Option<Profile> = Some((PrimaryFormat::Lc3Stereo10, 40));

    #[test]
    fn sender_certifies_only_contiguous_proven_quiet_and_transmits_each_onset() {
        let mut tx = Sender::default();
        let mut notices = 0;
        for seq in 0..=200 {
            match tx.plan(seq, 11, QUIET, false) {
                Transmission::Primary(None) if seq == 0 => tx.submitted(seq, QUIET, false),
                Transmission::Silent(notice) if seq > 0 => {
                    if let Some(notice) = notice {
                        assert!(notice.preceding.is_none());
                        assert_eq!((notice.current.first, notice.current.end), (1, seq + 1));
                        notices += 1;
                    }
                }
                _ => panic!("unexpected plan in unbroken silence at {seq}"),
            }
        }
        assert_eq!(notices, 1);
        let checkpoint = tx.take_checkpoint().unwrap();
        assert_eq!((checkpoint.first, checkpoint.end), (1, 201));
        assert!(tx.take_checkpoint().is_none());
        let Transmission::Primary(Some(closed)) = tx.plan(201, 11, None, false) else {
            panic!("missing immediate onset")
        };
        assert_eq!((closed.first, closed.end), (1, 201));
        // Even if this signal's send failed, a following zero cannot absorb it.
        assert!(matches!(tx.plan(202, 11, QUIET, false),
            Transmission::Primary(Some(span)) if span == closed));
        tx.submitted(202, QUIET, false);
        assert!(matches!(tx.plan(203, 11, QUIET, false),
            Transmission::Silent(Some(entry)) if (entry.current.first, entry.current.end) == (203, 204) && entry.preceding == Some(closed)));
        // A measured zero is a real, separately carried timing witness.
        assert!(matches!(tx.plan(204, 11, QUIET, true),
            Transmission::Primary(Some(span)) if (span.first, span.end) == (203, 204)));
        tx.submitted(204, QUIET, false);
        // Even when the encoded bytes match, a new source must establish a boundary.
        assert!(matches!(
            tx.plan(205, 12, QUIET, false),
            Transmission::Primary(_)
        ));
    }

    #[test]
    fn a_lost_timed_closure_is_reissued_without_certifying_its_sequence() {
        let mut tx = Sender::default();
        assert!(matches!(
            tx.plan(0, 1, QUIET, false),
            Transmission::Primary(None)
        ));
        tx.submitted(0, QUIET, false);
        for seq in 1..20 {
            assert!(matches!(
                tx.plan(seq, 1, QUIET, false),
                Transmission::Silent(_)
            ));
        }
        let Transmission::Primary(Some(lost)) = tx.plan(20, 1, QUIET, true) else {
            panic!()
        };
        tx.submitted(20, QUIET, false);
        let Transmission::Silent(Some(entry)) = tx.plan(21, 1, QUIET, false) else {
            panic!()
        };
        let mut body = [0; DOUBLE_SPAN_BYTES];
        let notices = entry.write(&mut body);
        let mut decoded = notices.chunks_exact(SPAN_BYTES).map(SilenceSpan::read);
        assert_eq!(decoded.next(), Some(Some(lost)));
        assert_eq!((lost.first, lost.end), (1, 20));
        let next = decoded.next().flatten().unwrap();
        assert_eq!((next.first, next.end), (21, 22));
        assert!(decoded.next().is_none());
        assert!(tx.take_checkpoint().is_none());
        assert!(matches!(
            tx.plan(22, 1, QUIET, false),
            Transmission::Silent(None)
        ));
        assert_eq!(tx.take_checkpoint().map(|span| span.end), Some(23));
        assert_eq!(
            Kind::decode(Kind::Ping as u8, PING_SPAN_BYTES),
            Some(Kind::Ping)
        );
        assert_eq!(Kind::decode(Kind::Pong as u8, PING_SPAN_BYTES), None);
    }

    #[test]
    fn a_protected_quiet_primary_gets_an_unprotected_successor_before_suppression() {
        let mut tx = Sender::default();
        assert!(matches!(
            tx.plan(8, 1, QUIET, false),
            Transmission::Primary(None)
        ));
        tx.submitted(8, QUIET, true);
        assert!(matches!(
            tx.plan(9, 1, QUIET, false),
            Transmission::Primary(None)
        ));
        tx.submitted(9, QUIET, false);
        let Transmission::Silent(Some(entry)) = tx.plan(10, 1, QUIET, false) else {
            panic!()
        };
        assert_eq!((entry.current.first, entry.current.end), (10, 11));
    }

    #[test]
    fn returned_audio_survives_unusable_certificate_and_crosses_sequence_wrap() {
        let end = u64::from(codec::SEQUENCE_MASK) + 1;
        let span = SilenceSpan {
            first: end - 10,
            end,
            format: PrimaryFormat::Lc3Stereo10,
            unit_bytes: 40,
        };
        assert_eq!(SilenceSpan::read(&span.bytes()), Some(span));
        for offset in 0..=SUFFIX_SLOTS {
            let mut wrapped = span.bytes().to_vec();
            wrapped.push(Kind::Lc3Audio as u8);
            let header = codec::typed_header(end + offset, true, 1, span.format, false);
            wrapped.extend_from_slice(&header);
            wrapped.extend_from_slice(&[19; 80]);
            let unpacked = FollowingAudio::read(&wrapped).unwrap();
            assert_eq!(unpacked.audio, &wrapped[WRAP_BYTES..]);
            assert_eq!(unpacked.span.is_some(), offset < SUFFIX_SLOTS);
            wrapped[17] = 0;
            let without_proof = FollowingAudio::read(&wrapped).unwrap();
            assert_eq!(without_proof.audio, &wrapped[WRAP_BYTES..]);
            assert!(without_proof.span.is_none());
            wrapped[SPAN_BYTES] = Kind::Ping as u8;
            assert!(FollowingAudio::read(&wrapped).is_none());
        }
    }

    #[test]
    fn codec_requires_canonical_bytes_and_sends_the_overlap_tail_normally() {
        let mut encoder = codec::PrimaryEncoder::new().unwrap();
        let plan = codec::PrimaryEncoding::new(64_000, 1);
        let mut pcm = [0i16; codec::FRAME_SAMPLES];
        let mut bytes = [0u8; codec::MAX_PACKET];
        let mut tx = Sender::default();
        for seq in 0..24 {
            pcm.fill(0);
            if seq == 8 {
                for (n, stereo) in pcm.chunks_exact_mut(2).enumerate() {
                    stereo[1] = ((n as f64 * 0.13).sin() * 15_000.0) as i16;
                }
            }
            if seq == 20 {
                pcm[77] = -1;
            }
            if seq == 22 {
                pcm[78] = 1;
            }
            let size = encoder.encode(&pcm, plan, &mut bytes).unwrap();
            let silent = pcm.iter().all(|&v| v == 0);
            let profile = silent
                .then(|| codec::canonical_unit(plan.format, &bytes[..size]))
                .flatten()
                .map(|unit| (plan.format, unit));
            let action = tx.plan(seq, 3, profile, false);
            if matches!(seq, 8 | 9 | 20 | 22) {
                assert!(matches!(action, Transmission::Primary(_)));
            }
            if matches!(action, Transmission::Primary(_)) {
                tx.submitted(seq, profile, false);
            }
        }
    }
}
