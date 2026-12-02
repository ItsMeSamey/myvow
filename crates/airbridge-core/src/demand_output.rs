use super::{Shared, codec};
#[cfg(feature = "audio-latency")]
use super::CHANNELS;
use std::sync::atomic::Ordering;
use std::time::Instant;

impl codec::DemandOutput for Shared {
    fn active_debt_route(&self) -> Option<u64> {
        if self.stopped.load(Ordering::Acquire) || !self.playback_live() {
            return None;
        }
        self.playout.active_debt_route()
    }

    fn park_at(
        &self,
        route: u64,
        condition: codec::DemandCondition,
        deadline: Instant,
        expires: Instant,
        pcm: &[i16],
        tag: Option<codec::AudioTag>,
    ) -> Option<usize> {
        let _publication = self.playback_publication.lock().unwrap();
        let registration_epoch = self.playback.demand_registration_epoch();
        let receipt = self.playout.demand_output_receipt()?;
        let eligible = self.playout.demand_route(condition, receipt.device);
        if let codec::DemandCondition::StableCallback { frames, .. } = condition {
            let ordinary = self.playback.nominal_len() / crate::CHANNELS;
            if !crate::playout::needs_stable_callback_source(ordinary, frames) {
                return None;
            }
        }
        if !self.playback_owner.publication_ready()
            || eligible != Some(route) || route != receipt.route || deadline > expires
            || self.stopped.load(Ordering::Acquire) || !self.playback_live()
        {
            return None;
        }
        self.playback.push_demand_timed_with(
            route, receipt.device, registration_epoch, condition, self.start, deadline, expires, pcm, |cursor, written| {
                #[cfg(feature = "audio-latency")]
                if let Some(tag) = tag.filter(|t| t.frame < written / CHANNELS
                    && self.latency.presentation_current(t.commitment)) {
                    // The parked range already owns these absolute cursors. If
                    // cancelled, the reader skips them without supplying a map.
                    self.latency.playback.store(super::latency::LocatedTag {
                        cursor: cursor.wrapping_add(tag.frame * CHANNELS),
                        timing: tag.timing,
                        epoch: self.latency.epoch.load(Ordering::Acquire),
                        route_epoch: route,
                        commitment: tag.commitment,
                    });
                }
                #[cfg(not(feature = "audio-latency"))]
                let _ = (tag, cursor, written);
            },
        )
    }

    fn promote(&self, route: u64, start: usize, state: codec::OutputState, recovery: usize) -> bool {
        let _publication = self.playback_publication.lock().unwrap();
        if !self.playout.accepts_demand_publication(route) || self.stopped.load(Ordering::Acquire)
            || !self.playback_live()
        {
            return false;
        }
        let verified_device = self.playout.demand_output_receipt()
            .filter(|receipt| receipt.route == route).map(|receipt| receipt.device);
        self.playback.publish_demand_with(route, verified_device, start, || {
            self.playout.set_buffered_source(route, state.buffered);
            if state.interrupts_clean_playback {
                self.playout.interrupt_buffered_qualification();
            }
            let (recovery, measured) = state.recovery_for_route(route, recovery);
            if recovery != 0 {
                self.playout.add_split_recovery_frames_for(route, recovery, measured);
            }
        })
    }

    fn cancel(&self, route: u64, start: usize) {
        let _publication = self.playback_publication.lock().unwrap();
        if self.playout.recovery_epoch() == route {
            let _ = self.playback.cancel_demand(route, start);
        }
    }
}

#[cfg(test)]
mod tests;
