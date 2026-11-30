use std::time::{Duration, Instant};

pub(super) const MAX_READY_PACKETS: usize = 8;
pub(super) const READY_BUDGET: Duration = Duration::from_micros(500);

pub(super) fn schedule<T, R>(
    state: &mut T,
    wake: Option<Instant>,
    started: Instant,
    mut take_ready: impl FnMut(&mut T) -> bool,
    mut now: impl FnMut() -> Instant,
    decode: impl FnOnce(&mut T, Instant) -> R,
) -> R {
    if wake.is_none_or(|wake| wake > started) {
        return decode(state, started);
    }
    // A delayed receive worker can have several originals ready at once. Admit
    // that bounded prefix before concealment makes their slots irreversible.
    let cutoff = started + READY_BUDGET;
    for _ in 0..MAX_READY_PACKETS {
        if now() >= cutoff || !take_ready(state) {
            break;
        }
    }
    decode(state, now())
}

#[cfg(test)]
#[path = "ready_audio_tests.rs"]
mod tests;
