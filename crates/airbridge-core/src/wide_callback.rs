//! Playback demand from two consecutive genuine, complete wide device
//! callbacks, on the same route/generation. No periodic wake or extra PCM.
use std::{sync::atomic::{AtomicU64,AtomicUsize,Ordering},time::{Duration,Instant}};

#[derive(Default)]
pub(crate) struct Clock {
    // Zero means no evidence. The timestamp publication also seals all fields.
    last: AtomicU64,
    previous: AtomicU64,
    route: AtomicU64,
    device: AtomicU64,
    frames: AtomicUsize,
    #[cfg(test)]
    test_time: AtomicU64,
    #[cfg(test)]
    test_disabled: std::sync::atomic::AtomicBool,
}
impl Clock {
    fn stamp(start:Instant, at:Instant)->Option<u64> {
        u64::try_from(at.checked_duration_since(start)?.as_nanos()).ok()?.checked_add(1)
    }
    pub(crate) fn capture(&self,start:Instant)->Option<u64> {
        #[cfg(test)] {
            if self.test_disabled.load(Ordering::Relaxed) { return None; }
            let injected=self.test_time.swap(0,Ordering::Relaxed);
            if injected!=0 {return Some(injected);}
        }
        Self::stamp(start,Instant::now())
    }
    #[cfg(test)]
    pub(crate) fn set_test_time(&self,start:Instant,at:Instant) {
        self.test_time.store(Self::stamp(start,at).unwrap(),Ordering::Relaxed);
    }
    #[cfg(test)]
    pub(crate) fn set_test_enabled(&self,enabled:bool) {
        self.test_disabled.store(!enabled,Ordering::Relaxed);
        self.clear();
    }
    pub(crate) fn clear(&self) {self.last.store(0,Ordering::SeqCst);}
    // Single writer: the existing physical callback guard. A reader either
    // observes one consistent timestamp generation or declines this hint.
    pub(crate) fn publish(&self,at:u64,route:u64,device:u64,frames:usize,confirmed:bool) {
        let last=self.last.swap(0,Ordering::SeqCst);
        let previous=if confirmed && last!=0 && last<at
            && self.route.load(Ordering::SeqCst)==route
            && self.device.load(Ordering::SeqCst)==device
            && self.frames.load(Ordering::SeqCst)==frames {last}else{0};
        self.route.store(route,Ordering::SeqCst);
        self.device.store(device,Ordering::SeqCst);
        self.frames.store(frames,Ordering::SeqCst);
        self.previous.store(previous,Ordering::SeqCst);
        self.last.store(at,Ordering::SeqCst);
    }
    pub(crate) fn next(&self,start:Instant,now:Instant,route:u64,device:u64,frames:usize)->Option<Instant> {
        #[cfg(test)]
        if self.test_disabled.load(Ordering::Relaxed) {return None;}
        if frames<=crate::codec::FRAME_SAMPLES/crate::CHANNELS || frames>crate::playout::BUFFER_SAMPLES/crate::CHANNELS {return None;}
        let last=self.last.load(Ordering::SeqCst);
        if last==0 || self.route.load(Ordering::SeqCst)!=route
            || self.device.load(Ordering::SeqCst)!=device || self.frames.load(Ordering::SeqCst)!=frames {return None;}
        let previous=self.previous.load(Ordering::SeqCst);
        if previous==0 || previous>=last || self.last.load(Ordering::SeqCst)!=last {return None;}
        let nominal=(frames as u64).checked_mul(1_000_000_000)?/u64::from(crate::SAMPLE_RATE);
        let observed=last-previous;
        let tolerance=crate::ACTIVE_RECEIVE_WAIT;
        // Only a plausible recent same-size cadence, not a stalled device.
        if Duration::from_nanos(observed.abs_diff(nominal))>tolerance {return None;}
        let last_time=start.checked_add(Duration::from_nanos(last-1))?;
        // Do not predict a request earlier than the most recently
        // observed same-size interval, even if nominal is shorter.
        let predicted=last_time.checked_add(Duration::from_nanos(nominal.max(observed)))?;
        if now<last_time || now>predicted {return None;}
        Some(predicted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wide_callback_hint_requires_two_full_same_scope_recent_observations() {
        let c=Clock::default();let start=Instant::now();let ms=|n|start+Duration::from_millis(n);
        let stamp=|n|Clock::stamp(start,ms(n)).unwrap();
        c.publish(stamp(10),7,8,960,false);
        assert_eq!(c.next(start,ms(11),7,8,960),None);
        c.publish(stamp(30),7,8,960,true);
        assert_eq!(c.next(start,ms(42),7,8,960),Some(ms(50)));
        for (route,device,frames) in [(9,8,960),(7,10,960),(7,8,480),(7,8,961)] {
            assert_eq!(c.next(start,ms(42),route,device,frames),None);
        }
        assert_eq!(c.next(start,ms(51),7,8,960),None);
        assert_eq!(c.next(start,ms(55),7,8,960),None);
        c.publish(stamp(60),7,8,960,true); // non-plausible interval
        assert_eq!(c.next(start,ms(62),7,8,960),None);
        c.publish(stamp(80),7,10,960,false); // replacement device
        assert_eq!(c.next(start,ms(82),7,10,960),None);
        c.publish(stamp(100),7,10,960,true);
        assert_eq!(c.next(start,ms(101),7,10,960),Some(ms(120)));
        c.publish(stamp(122),7,10,960,true);
        assert_eq!(c.next(start,ms(123),7,10,960),Some(ms(144)));
        c.clear();
        assert_eq!(c.next(start,ms(124),7,10,960),None);
    }
}
