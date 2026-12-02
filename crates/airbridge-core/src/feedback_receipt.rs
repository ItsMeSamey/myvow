//! Latest authenticated feedback, with local userspace ingress age preserved.
//! The receive worker is the only publisher. Rebinding changes the independently
//! sampled link generation; old mailbox contents are never current in a new link.
use std::sync::atomic::{fence, AtomicU64, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Receipt {
    pub(crate) report: u64,
    // Suspend-inclusive local BOOTTIME coordinate; MAX means unavailable.
    pub(crate) received_ns: u64,
}

#[derive(Default)]
pub(crate) struct FeedbackReceipt {
    sequence: AtomicU64,
    generation: AtomicU64,
    report: AtomicU64,
    received_ns: AtomicU64,
}
impl FeedbackReceipt {
    pub(crate) fn publish(&self, generation: u64, report: u64, received_ns: u64) {
        self.sequence.fetch_add(1, Ordering::Relaxed);
        fence(Ordering::Release);
        self.generation.store(generation, Ordering::Relaxed);
        self.report.store(report, Ordering::Relaxed);
        self.received_ns.store(received_ns, Ordering::Relaxed);
        self.sequence.fetch_add(1, Ordering::Release);
    }
    pub(crate) fn snapshot(&self, generation: u64) -> Option<Receipt> {
        let sequence = self.sequence.load(Ordering::Acquire);
        if sequence == 0 || !sequence.is_multiple_of(2) {
            return None;
        }
        let scope = self.generation.load(Ordering::Relaxed);
        let receipt = Receipt {
            report: self.report.load(Ordering::Relaxed),
            received_ns: self.received_ns.load(Ordering::Relaxed),
        };
        fence(Ordering::Acquire);
        (self.sequence.load(Ordering::Relaxed) == sequence && scope == generation)
            .then_some(receipt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn concurrent_reports_never_mix_receipt_age_loss_revision_or_link() {
        use std::sync::{Arc, Barrier};
        let mailbox = Arc::new(FeedbackReceipt::default());
        let writer = Arc::clone(&mailbox);
        let started = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let writer_started = Arc::clone(&started);
        let writer_release = Arc::clone(&release);
        let task = std::thread::spawn(move || {
            writer.publish(2, (1 << 16) | 1, 1000);
            writer_started.wait();
            writer_release.wait();
            for revision in 2..=10_000u64 {
                writer.publish(
                    revision % 2 + 1,
                    (revision << 16) | (revision % 1001),
                    revision * 1000,
                );
            }
        });
        started.wait();
        let first = mailbox.snapshot(2);
        release.wait();
        assert_eq!(
            first,
            Some(Receipt {
                report: (1 << 16) | 1,
                received_ns: 1000
            })
        );
        let mut observed = usize::from(first.is_some());
        for index in 0..10_000 {
            let generation = index % 2 + 1;
            if let Some(receipt) = mailbox.snapshot(generation) {
                observed += 1;
                let revision = receipt.report >> 16;
                assert_eq!(revision % 2 + 1, generation);
                assert_eq!(receipt.report & 0xffff, revision % 1001);
                assert_eq!(receipt.received_ns, revision * 1000);
            }
        }
        task.join().unwrap();
        assert!(
            observed > 0,
            "at least one coherent publication must be observed"
        );
        assert_eq!(mailbox.snapshot(1).unwrap().received_ns, 10_000_000);
    }

    #[test]
    fn repeated_loss_keeps_revision_and_age_together_and_old_scope_is_rejected() {
        let mailbox = FeedbackReceipt::default();
        assert_eq!(mailbox.snapshot(1), None);
        mailbox.publish(1, (1 << 16) | 300, 10);
        mailbox.publish(1, (2 << 16) | 300, 20);
        assert_eq!(
            mailbox.snapshot(1),
            Some(Receipt {
                report: (2 << 16) | 300,
                received_ns: 20
            })
        );
        assert_eq!(mailbox.snapshot(2), None);
        mailbox.publish(2, (1 << 16) | 400, 30);
        assert_eq!(mailbox.snapshot(1), None);
        assert_eq!(mailbox.snapshot(2).unwrap().received_ns, 30);
        mailbox.sequence.fetch_add(1, Ordering::Relaxed);
        assert_eq!(mailbox.snapshot(2), None);
    }
}
