pub(crate) const UNAVAILABLE: u16 = u16::MAX;
pub(crate) const UNCHANGED: u16 = u16::MAX - 1;
// Bound staleness if the unavailable report does not arrive.
const REPORT_TTL_MS: u64 = 750;

// Zero represents no measurement; storing rate + 1 preserves a measured clean link.
pub(crate) fn pack_report(now_ms: u64, rate: Option<u16>) -> u64 {
    rate.filter(|rate| *rate <= 1000)
        .map_or(0, |rate| (now_ms << 16) | u64::from(rate + 1))
}

pub(crate) fn read_report(now_ms: u64, report: u64) -> Option<u16> {
    if now_ms.saturating_sub(report >> 16) >= REPORT_TTL_MS {
        return None;
    }
    (report as u16).checked_sub(1)
}

pub(crate) fn apply_report(now_ms: u64, previous: u64, encoded: u16) -> u64 {
    if encoded == UNCHANGED {
        previous
    } else {
        pack_report(now_ms, Some(encoded))
    }
}

#[derive(Default)]
pub(crate) struct QualitySample {
    pub(crate) value: Option<u16>,
}

impl QualitySample {
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    /// Pending classification leaves the previous report's timestamp intact.
    /// Idle clears it once; freshness still bounds an unchanged reading.
    pub(crate) fn sample(&mut self, value: Option<u16>, pending: bool) -> bool {
        if value.is_none() && pending {
            return false;
        }
        let previous = self.value;
        self.value = value;
        self.value.is_some() || previous.is_some()
    }

    pub(crate) fn encoded(&self, updated: bool) -> u16 {
        if updated {
            self.value.unwrap_or(UNAVAILABLE)
        } else {
            UNCHANGED
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_slice_replaces_previous_errors_and_quiet_expires_it() {
        let mut quality = QualitySample::default();
        quality.reset();
        assert!(!quality.sample(None, false));
        assert!(quality.sample(Some(200), false));
        assert_eq!(quality.value, Some(200));
        assert!(quality.sample(Some(0), false));
        assert_eq!(quality.value, Some(0));
        assert!(!quality.sample(None, true));
        assert_eq!(quality.value, Some(0));
        assert!(quality.sample(None, false));
        assert_eq!(quality.value, None);
        assert!(!quality.sample(None, false));
        assert!(quality.sample(Some(1000), false));
        assert_eq!(quality.value, Some(1000));
        quality.reset();
        assert!(!quality.sample(None, false));
        assert_eq!(quality.value, None);
    }

    #[test]
    fn only_fresh_measured_reports_have_a_value() {
        let clean = pack_report(50, Some(0));
        assert_eq!(read_report(50 + REPORT_TTL_MS - 1, clean), Some(0));
        assert_eq!(read_report(50 + REPORT_TTL_MS, clean), None);
        assert_eq!(read_report(50, pack_report(50, None)), None);
        assert_eq!(read_report(50, pack_report(50, Some(1001))), None);
    }

    #[test]
    fn unchanged_reports_never_renew_evidence_and_unavailable_clears_it() {
        let first = apply_report(10, 0, 0);
        let kept = apply_report(500, first, UNCHANGED);
        assert_eq!(kept, first);
        assert_eq!(read_report(759, kept), Some(0));
        assert_eq!(read_report(760, kept), None);
        assert_eq!(apply_report(900, kept, UNCHANGED), first);
        let fresh = apply_report(900, kept, 250);
        assert_eq!(read_report(900, fresh), Some(250));
        assert_eq!(read_report(1_650, fresh), None);
        assert_eq!(apply_report(901, fresh, UNAVAILABLE), 0);
        assert_eq!(apply_report(902, 0, UNCHANGED), 0);
    }

    #[test]
    fn pending_cohort_preserves_both_endpoint_timestamps_until_a_fresh_result() {
        use std::time::{Duration, Instant};
        let start = Instant::now();
        let mut source = SourceQuality::default();
        let mut publisher = QualitySample::default();
        let mut local = 0;
        let mut peer = 0;
        let mut publish = |source: &mut SourceQuality, ms| {
            let value = source.sample(start + Duration::from_millis(ms));
            let updated = publisher.sample(value, source.pending());
            if updated {
                local = pack_report(ms, publisher.value);
            }
            let error = publisher.encoded(updated).to_le_bytes();
            // The adaptation field can travel while quality remains pending.
            let payload = [37_u8, 0, error[0], error[1]];
            assert_eq!(u16::from_le_bytes([payload[0], payload[1]]), 37);
            peer = apply_report(ms, peer, u16::from_le_bytes([payload[2], payload[3]]));
            (local, peer)
        };
        for seq in 0..3 {
            source.observe(seq, 1, 1, Outcome::Received, start);
        }
        let clean = publish(&mut source, 250);
        assert_eq!(clean.0, clean.1);
        for seq in [3, 5, 6] {
            source.observe(
                seq,
                1,
                1,
                Outcome::Received,
                start + Duration::from_millis(260),
            );
        }
        assert_eq!(publish(&mut source, 500), clean);
        source.resolve(4, Outcome::Error);
        let measured = publish(&mut source, 750);
        assert_eq!(measured.0, measured.1);
        assert_eq!(read_report(750, measured.0), Some(250));
        assert_eq!(publish(&mut source, 1000), (0, 0));
    }
}
mod cohort;
pub(crate) use cohort::{Outcome, SourceQuality};

#[cfg(test)]
mod cohort_tests;
