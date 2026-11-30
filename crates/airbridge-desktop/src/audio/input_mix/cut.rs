use super::{CaptureTiming, CAPTURE_STORAGE_TIME};

#[derive(Clone, Copy)]
pub(super) struct Cut {
    after_ns: u64,
    renew_ns: u64,
}

impl Cut {
    pub(super) fn new(now_ns: u64) -> Self {
        Self {
            // All raw audio has already been admitted by this instant, including
            // fragments whose server timing observation was stale or missing.
            after_ns: now_ns,
            renew_ns: now_ns.saturating_add(CAPTURE_STORAGE_TIME.as_nanos() as u64),
        }
    }
}

#[derive(Default)]
pub(super) struct RecordingGuard {
    cut: Option<Cut>,
    opened_after_window: bool,
}

impl RecordingGuard {
    pub(super) fn arm(&mut self, cut: Cut) {
        self.cut = Some(cut);
        self.opened_after_window = false;
    }

    // Called only when starting a distinct native recording generation. A
    // stalled queue on an existing recording can stay old for any wall time.
    pub(super) fn opened(&mut self, now_ns: u64) {
        self.opened_after_window = self.cut.is_some_and(|cut| now_ns >= cut.renew_ns);
    }

    pub(super) fn awaiting_clock(&self) -> bool {
        self.cut.is_some() && !self.opened_after_window
    }

    pub(super) fn needs_renewal(&self, now_ns: u64) -> bool {
        self.cut.is_some_and(|cut| now_ns >= cut.renew_ns) && !self.opened_after_window
    }

    pub(super) fn admit(
        &mut self,
        stamp: Option<CaptureTiming>,
        now_ns: impl FnOnce() -> u64,
    ) -> bool {
        let Some(cut) = self.cut else { return true };
        // Use the native first-frame observation for the entire peek slice.
        // Projecting a lower bound forward would underestimate its uncertainty.
        let Some(s) = stamp else {
            return self.opened_after_window;
        };
        let current = {
            s.time_ns <= now_ns()
                && s.time_ns
                    .checked_sub(s.uncertainty_ns)
                    .is_some_and(|lower| lower >= cut.after_ns)
        };
        if current {
            self.cut = None;
        }
        current
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp(ns: u64, error: u64) -> Option<CaptureTiming> {
        Some(CaptureTiming {
            time_ns: ns,
            uncertainty_ns: error,
        })
    }

    #[test]
    fn one_confirmed_generation_cannot_release_another_programs_queue() {
        let cut = Cut::new(1_000_000_000);
        let mut a = RecordingGuard::default();
        let mut b = RecordingGuard::default();
        for g in [&mut a, &mut b] {
            g.arm(cut);
            g.opened(cut.after_ns + 1);
        }
        assert!(a.admit(stamp(cut.after_ns + 3, 2), || cut.after_ns + 4));
        assert!(a.admit(None, || cut.after_ns + 5));
        assert!(!b.admit(stamp(cut.after_ns + 5, 6), || cut.after_ns + 7));
        assert!(!b.admit(None, || cut.renew_ns + 1));
        assert!(b.needs_renewal(cut.renew_ns));
        assert!(!a.needs_renewal(cut.renew_ns));
    }

    #[test]
    fn only_a_new_post_window_recording_can_publish_untimed_audio() {
        let cut = Cut::new(1_000_000_000);
        let mut guard = RecordingGuard::default();
        guard.arm(cut);
        guard.opened(cut.renew_ns - 1);
        assert!(!guard.admit(None, || cut.renew_ns + 1));
        assert!(guard.needs_renewal(cut.renew_ns + 1));
        guard.opened(cut.renew_ns + 2);
        assert!(!guard.needs_renewal(cut.renew_ns + 2));
        assert!(!guard.admit(stamp(cut.after_ns, 1), || cut.renew_ns + 3));
        assert!(!guard.admit(stamp(cut.renew_ns + 9, 0), || cut.renew_ns + 5));
        assert!(guard.admit(None, || cut.renew_ns + 6));
        assert!(!guard.admit(stamp(cut.after_ns - 2, 1), || cut.renew_ns + 7));
    }
}
