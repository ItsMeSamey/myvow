use airbridge_core::CaptureTiming;

// Use the same short horizon as the handoff capture histories' clock checks.
const MAX_CLOCK_AGE_NS: u64 = 250_000_000;
const MAX_CLOCK_UNCERTAINTY_NS: u64 = 250_000_000;

/// Freshness of a single native recording FIFO. Arm before admitting PCM from
/// a changed route or reopened recording. Its proof cannot certify another tap.
#[derive(Default)]
pub(super) enum Gate {
    #[default]
    Unarmed,
    Awaiting(u64),
    Qualified(u64),
}

impl Gate {
    pub(super) fn arm(&mut self, cutoff_ns: u64) {
        *self = Self::Awaiting(cutoff_ns);
    }

    pub(super) fn ready(&self) -> bool {
        !matches!(self, Self::Awaiting(_))
    }

    /// `stamp` is the native observation for this chunk's first frame.
    pub(super) fn qualify(&mut self, stamp: Option<CaptureTiming>, now_ns: u64) -> bool {
        let cutoff = match *self {
            Self::Unarmed => return true,
            Self::Awaiting(cutoff) | Self::Qualified(cutoff) => cutoff,
        };
        let Some((lower, upper)) = stamp.and_then(|s| native_bounds(s, now_ns)) else {
            // Without timing, ordered PCM can follow an already qualified frame.
            return self.ready();
        };
        if lower > cutoff {
            *self = Self::Qualified(cutoff);
        } else if upper <= cutoff {
            // A new native timing observation can correct the source/sink
            // latency model even when the stream's byte index is continuous.
            *self = Self::Awaiting(cutoff);
        }
        self.ready()
    }
}

fn native_bounds(stamp: CaptureTiming, now_ns: u64) -> Option<(u64, u64)> {
    if stamp.time_ns == 0
        || stamp.time_ns > now_ns
        || stamp.uncertainty_ns > MAX_CLOCK_UNCERTAINTY_NS
        || now_ns - stamp.time_ns > MAX_CLOCK_AGE_NS
    {
        return None;
    }
    // Receipt supplies a physical upper bound even when the observation's
    // uncertainty extends past the present.
    Some((
        stamp.time_ns.saturating_sub(stamp.uncertainty_ns),
        stamp.time_ns.checked_add(stamp.uncertainty_ns)?.min(now_ns),
    ))
}
#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 5_000_000_000;
    const CUT: u64 = NOW - 20_000_000;

    fn stamp(time_ns: u64, uncertainty_ns: u64) -> Option<CaptureTiming> {
        Some(CaptureTiming {
            time_ns,
            uncertainty_ns,
        })
    }

    #[test]
    fn a_corrected_capture_clock_revokes_only_a_definite_contradiction() {
        // At 48 kHz the read index advanced 120 frames while the write index
        // advanced 960 in 20 ms. Increasing source-minus-sink latency by
        // 15 ms shifts the estimated first-frame center back by 12.5 ms.
        const MS: u64 = 1_000_000;
        let mut gate = Gate::default();
        let cutoff = 990 * MS;
        let now = 1021 * MS;
        let radius = 2_621_834;
        gate.arm(cutoff);
        assert!(gate.qualify(stamp(995_100_000, radius), now));
        assert!(gate.qualify(None, now));
        // A modest correction whose interval still includes fresh samples
        // neither invalidates the FIFO nor starts dropping unstamped reads.
        assert!(gate.qualify(stamp(cutoff - 1, radius), now));
        assert!(!gate.qualify(stamp(982_600_000, radius), now));
        assert!(!gate.ready());
        assert!(!gate.qualify(None, now));
        assert!(gate.qualify(stamp(cutoff + radius + 1, radius), now));
        // Touching the exclusive cutoff at the upper end is also stale.
        assert!(!gate.qualify(stamp(cutoff - radius, radius), now));
        assert!(!gate.qualify(None, now));
    }
    #[test]
    fn one_streams_proof_covers_its_unstamped_fifo_but_never_the_other() {
        let mut a = Gate::default();
        let mut b = Gate::default();
        assert!(a.qualify(None, NOW));
        a.arm(CUT);
        b.arm(CUT);
        assert!(!a.ready());
        assert!(!b.ready());
        // The lower bound is strictly later, the upper bound exactly "now".
        assert!(a.qualify(stamp(NOW - 5_000_000, 5_000_000), NOW));
        assert!(a.ready());
        assert!(a.qualify(None, NOW));
        assert!(!b.qualify(None, NOW));
        assert!(!b.qualify(stamp(CUT + 3, 3), NOW));
        assert!(b.qualify(stamp(CUT + 3, 2), NOW));
        assert!(b.qualify(None, NOW));
    }

    #[test]
    fn reopening_or_rearming_a_stream_requires_a_new_proof() {
        let mut gate = Gate::default();
        gate.arm(CUT);
        assert!(gate.qualify(stamp(CUT + 10, 2), NOW));
        let next = CUT + 30;
        gate.arm(next);
        assert!(!gate.ready());
        assert!(!gate.qualify(None, NOW));
        assert!(!gate.qualify(stamp(CUT + 10, 2), NOW));
        assert!(gate.qualify(stamp(next + 3, 2), NOW));
        assert!(gate.qualify(None, NOW + 1));
    }

    #[test]
    fn a_native_wake_can_have_uncertainty_extending_past_receipt() {
        let mut gate = Gate::default();
        gate.arm(NOW - 1_000_000_000);
        assert!(!gate.qualify(stamp(NOW + 1, 5_000_000), NOW));
        assert!(gate.qualify(stamp(NOW - 500_000, 5_000_000), NOW));
        assert!(gate.qualify(None, NOW));
    }

    #[test]
    fn invalid_or_ambiguous_native_clocks_leave_the_gate_armed() {
        for (cut, candidate, now) in [
            (CUT, None, NOW),
            (0, stamp(0, 0), NOW),
            (CUT, stamp(CUT, 0), NOW),
            (CUT, stamp(CUT + 1, 1), NOW),
            (CUT, stamp(NOW + 1, 0), NOW),
            (1, stamp(NOW - 400_000_000, 250_000_001), NOW),
            (1, stamp(NOW - 250_000_001, 0), NOW),
            (0, stamp(3, 10), 20),
            (1, stamp(u64::MAX - 1, 2), u64::MAX),
        ] {
            let mut gate = Gate::default();
            gate.arm(cut);
            assert!(
                !gate.qualify(candidate, now),
                "{cut:?} {candidate:?} {now:?}"
            );
            assert!(!gate.ready());
        }
    }
}
