//! Local evidence for existing heartbeat echoes and repair feedback.
//! Admission to feedback retains the existing <=750 ms RTT gate. After admission,
//! repair's original report (500/750 ms) and capacity (5 s) receipts govern its
//! allowances; this does not add a second RTT expiry policy to each packet.
use crate::evidence_time::{Stamp, Time};
#[cfg(target_os = "linux")]
use std::num::NonZeroU32;
use std::sync::Mutex;
use std::time::Duration;

// Fixed observational storage. Reuse loses a sample, never authorizes an RTT.
// The sole production caller schedules every 350 ms and resets on rebind.
// A failed combined quiet Ping can fall back to one ordinary Ping in that call.
const SLOTS: usize = 16;
const MAX_BRACKET: Duration = Duration::from_millis(1);
#[derive(Clone, Copy)]
pub(crate) struct Sample {
    pub(crate) generation: u64,
    // Preserve the existing echoed active-time RTT (including handler delay).
    // The separately bracketed ingress interval establishes suspend eligibility.
    pub(crate) rtt_us: u64,
    pub(crate) received_at: Stamp,
    // Optional diagnostic from the same probe send stamp to the existing
    // userspace receive sample. Never used to qualify or control the link.
    #[cfg(target_os = "linux")]
    pub(crate) ingress_rtt_us: Option<NonZeroU32>,
}
#[derive(Clone,Copy,PartialEq,Eq)]
pub(crate) enum Echo { Basic, Timed(u64) }
impl Echo {
    pub(crate) fn expected(ping:&[u8])->Option<Self> {
        match ping.len(){
            8 | crate::silence_run::PING_SPAN_BYTES=>Some(Self::Basic),
            crate::silence_run::TIMED_PING_SPAN_BYTES=>Some(Self::Timed(u64::from_le_bytes(ping[crate::silence_run::PING_SPAN_BYTES..].try_into().ok()?))),
            _=>None,
        }
    }
    fn accepts(self, returned:Self)->bool {
        // A peer without the clock extension echoes only the opaque cookie
        // on every Ping. A returned clock extension must match the one sent.
        match returned { Self::Basic=>true, Self::Timed(_)=>self==returned }
    }
    pub(crate) fn observed(pong:&[u8],cookie:u64)->Option<Self>{
        let stamp=u64::from_le_bytes(pong.get(..8)?.try_into().ok()?);
        if stamp!=(cookie|crate::PING_CAPABILITIES) {return None;}
        match pong.len() {
            8=>Some(Self::Basic),
            32=>Some(Self::Timed(u64::from_le_bytes(pong[8..16].try_into().ok()?))),
            _=>None,
        }
    }
}
#[derive(Clone, Copy)]
struct Pong { at:Time,rtt_us:u64,echo:Option<Echo> }
#[derive(Clone, Copy)]
struct Probe {
    token:u64,generation:u64,cookie:u64,sent:Time,expected:Option<Echo>,
    accepted:bool,pong:Option<Pong>,consumed:bool,
}
#[derive(Default)]
struct State { probes: [Option<Probe>; SLOTS], next: u64, latest: Option<Sample>, latest_token: u64 }
#[derive(Default)]
pub(crate) struct Evidence(Mutex<State>);

fn qualify(probe: Probe, pong: Pong) -> Option<Sample> {
    let sent = probe.sent.age?;
    let received = pong.at.age?;
    let wall = received.elapsed(sent)?;
    let active = pong.at.active.checked_duration_since(probe.sent.active)?;
    if probe.sent.uncertainty > MAX_BRACKET || pong.at.uncertainty > MAX_BRACKET
        || wall < active.saturating_sub(pong.at.uncertainty)
        || wall > active.checked_add(probe.sent.uncertainty)?
        || wall >= Duration::from_secs(3) || pong.rtt_us == 0 || pong.rtt_us >= 3_000_000
    { return None; }
    #[cfg(target_os = "linux")]
    let ingress_rtt_us = u32::try_from(active.as_micros())
        .ok()
        .and_then(NonZeroU32::new)
        .filter(|ingress| u64::from(ingress.get()) <= pong.rtt_us);
    Some(Sample {
        generation: probe.generation,
        rtt_us: pong.rtt_us,
        received_at: received,
        #[cfg(target_os = "linux")]
        ingress_rtt_us,
    })
}
impl Evidence {
    // No lock is held over a send; contention loses an observation, never blocks audio.
    #[cfg(test)]
    pub(crate) fn begin(&self, generation: u64, cookie: u64, sent: Time) -> Option<u64> {
        self.begin_wire(generation, cookie, sent, Some(Echo::Basic))
    }
    pub(crate) fn begin_wire(&self, generation: u64, cookie: u64, sent: Time, expected:Option<Echo>) -> Option<u64> {
        let mut state = self.0.try_lock().ok()?;
        state.next = state.next.checked_add(1)?;
        let token = state.next;
        state.probes[token as usize % SLOTS] = Some(Probe {
            token, generation, cookie, sent, expected, accepted: false, pong: None, consumed: false,
        });
        Some(token)
    }
    pub(crate) fn complete(&self, token: Option<u64>, accepted: bool) {
        let Some(token) = token else { return; };
        let Ok(mut state) = self.0.try_lock() else { return; };
        let slot = token as usize % SLOTS;
        let Some(mut probe) = state.probes[slot].filter(|p| p.token == token) else { return; };
        if !accepted { state.probes[slot] = None; return; }
        probe.accepted = true;
        if let Some(pong) = probe.pong {
            probe.consumed = true;
            if let Some(sample) = qualify(probe, pong) { Self::publish(&mut state, probe.token, sample); }
        }
        state.probes[slot] = Some(probe);
    }
    #[cfg(test)]
    pub(crate) fn pong(&self, generation: u64, cookie: u64, at: Time, rtt_us: u64) {
        self.pong_with_echo(generation, cookie, at, rtt_us, Some(Echo::Basic));
    }
    pub(crate) fn pong_with_echo(&self, generation: u64, cookie: u64, at: Time, rtt_us: u64, echo:Option<Echo>) {
        let Ok(mut state) = self.0.try_lock() else { return; };
        let Some((slot, _)) = state.probes.iter().enumerate()
            .filter_map(|(index, p)| p.filter(|p| p.generation == generation
                && p.cookie == cookie && !p.consumed && p.pong.is_none()).map(|p| (index,p.token)))
            .max_by_key(|(_, token)| *token)
        else { return; };
        let mut probe = state.probes[slot].unwrap();
        let pong = Pong { at, rtt_us, echo };
        probe.pong = Some(pong);
        if probe.accepted {
            probe.consumed = true;
            if let Some(sample) = qualify(probe, pong) { Self::publish(&mut state, probe.token, sample); }
        }
        state.probes[slot] = Some(probe);
    }
    fn publish(state: &mut State, token: u64, sample: Sample) {
        // Sender reservations are ordered before handoff. An old completion
        // cannot displace a newer accepted probe, including after a rebind.
        if token > state.latest_token {
            state.latest_token = token;
            state.latest = Some(sample);
        }
    }
    pub(crate) fn fence(&self) -> Option<u64> {
        Some(self.0.try_lock().ok()?.next)
    }

    pub(crate) fn confirmed_after(
        &self,
        generation: u64,
        fence: u64,
        entered: Stamp,
        now: Time,
    ) -> Option<(Time, u64)> {
        let state = self.0.try_lock().ok()?;
        if state.latest_token<=fence {return None;}
        state.probes.iter().flatten().filter_map(|&probe|{
            let pong=probe.pong?;
            let expected=probe.expected?;
            if probe.token<=fence || probe.generation!=generation || !probe.accepted || !probe.consumed
                || !expected.accepts(pong.echo?) || probe.sent.age?<entered || now.active<pong.at.active
                || now.age_since(pong.at.age?)?>Duration::from_millis(750)
                || state.probes.iter().flatten().any(|p|p.token!=probe.token && p.generation==generation && p.cookie==probe.cookie)
            {return None;}
            qualify(probe,pong)?;
            Some((probe.token,pong))
        }).max_by_key(|(token,_)|*token).map(|(_,pong)|(pong.at,pong.rtt_us))
    }
    pub(crate) fn fresh(&self, generation: u64, now: Time) -> Option<Sample> {
        self.0.try_lock().ok()?.latest.filter(|sample|
            sample.generation == generation && now.age_since(sample.received_at).is_some_and(|age| age <= Duration::from_millis(750)))
    }
    #[cfg(test)]
    pub(crate) fn seed(&self, generation: u64, rtt_us: u64, now: Time) {
        self.0.lock().unwrap().latest = now.age.map(|received_at| Sample {
            generation,
            rtt_us,
            received_at,
            #[cfg(target_os = "linux")]
            ingress_rtt_us: None,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    fn point(base: Instant, active_ms: u64, age_ms: u64) -> Time {
        let age = Stamp::from_ns(age_ms * 1_000_000);
        Time { active: base + Duration::from_millis(active_ms),
            age, deadline_age: age, uncertainty: Duration::ZERO }
    }
    #[test]
    fn suspend_rejects_old_ping_but_fresh_post_resume_probe_recovers() {
        let base = Instant::now(); let evidence = Evidence::default();
        let token = evidence.begin(1, 10, point(base, 0, 0));
        evidence.complete(token, true);
        evidence.pong(1, 10, point(base, 10, 10_010), 10_000);
        assert!(evidence.fresh(1, point(base, 10, 10_010)).is_none());
        let token = evidence.begin(1, 20, point(base, 20, 10_020));
        evidence.complete(token, true);
        evidence.pong(1, 20, point(base, 30, 10_030), 10_000);
        assert_eq!(evidence.fresh(1, point(base, 30, 10_030)).unwrap().rtt_us, 10_000);
        assert!(evidence.fresh(2, point(base, 30, 10_030)).is_none());
        assert!(evidence.fresh(1, point(base, 31, 10_781)).is_none());
        assert!(evidence.fresh(1, point(base, 31, 10_029)).is_none());
    }
    #[test]
    fn immediate_pong_waits_for_full_handoff_and_duplicate_cannot_renew() {
        let base = Instant::now(); let evidence = Evidence::default();
        for success in [false, true] {
            let token = evidence.begin(1, 10, point(base, 0, 0));
            evidence.pong(1, 10, point(base, 1, 1), 1000);
            assert!(evidence.fresh(1, point(base, 1, 1)).is_none());
            evidence.complete(token, success);
            assert_eq!(evidence.fresh(1, point(base, 1, 1)).is_some(), success);
        }
        evidence.pong(1, 10, point(base, 700, 700), 700_000);
        assert!(evidence.fresh(1, point(base, 752, 752)).is_none());
    }
    #[test]
    fn old_generation_completion_preserves_new_probe_and_unknown_brackets_fail_closed() {
        let base = Instant::now(); let evidence = Evidence::default();
        let old = evidence.begin(1, 1, point(base,0,0));
        evidence.pong(1,1,point(base,1,1),1000);
        let new = evidence.begin(2,2,point(base,2,2));
        evidence.complete(new,true);
        evidence.pong(2,2,point(base,3,3),1000);
        evidence.complete(old,true);
        assert_eq!(evidence.fresh(2,point(base,3,3)).unwrap().generation,2);
        for uncertainty in [Duration::from_millis(2),Duration::MAX] {
            let mut sent = point(base,4,4); sent.uncertainty=uncertainty;
            let token=evidence.begin(3,3,sent); evidence.complete(token,true);
            evidence.pong(3,3,point(base,5,5),1000);
            assert!(evidence.fresh(3,point(base,5,5)).is_none());
        }
    }
    #[test]
    fn late_completion_cannot_commit_reused_slot_and_busy_is_unknown() {
        let base = Instant::now(); let evidence = Evidence::default();
        let old = evidence.begin(1, 1, point(base, 0, 0));
        for cookie in 2..=17 { evidence.begin(1, cookie, point(base, cookie, cookie)); }
        evidence.complete(old, true);
        evidence.pong(1, 17, point(base, 18, 18), 1000);
        assert!(evidence.fresh(1, point(base, 18, 18)).is_none());
        let held = evidence.0.lock().unwrap();
        assert!(evidence.fresh(1, point(base, 18, 18)).is_none());
        drop(held);
    }
}

#[cfg(test)]
#[test]
fn ordinary_quiet_echo_shapes_match_the_sent_cookie_and_any_returned_clock() {
    use crate::{PING_CAPABILITIES,PING_OPUS_REPEAT,silence_run};
    use std::time::Instant;
    let base=Instant::now();
    let sent=Time::model(base);
    let received=Time::model(base+Duration::from_millis(10));
    let mut ping=[0;silence_run::TIMED_PING_SPAN_BYTES];
    let cookie=123u64;
    ping[..8].copy_from_slice(&(cookie|PING_CAPABILITIES).to_le_bytes());
    ping[silence_run::PING_SPAN_BYTES..].copy_from_slice(&77u64.to_le_bytes());
    let mut pong=[0;32];
    pong[..8].copy_from_slice(&ping[..8]);
    pong[8..16].copy_from_slice(&77u64.to_le_bytes());
    let check=|ping:&[u8],pong:&[u8]|{
        let ledger=Evidence::default();
        let token=ledger.begin_wire(3,cookie,sent,Echo::expected(ping));
        ledger.complete(token,true);
        ledger.pong_with_echo(3,cookie,received,10000,Echo::observed(pong,cookie));
        ledger.confirmed_after(3,0,sent.age.unwrap(),received).is_some()
    };
    assert!(check(&ping[..8],&pong[..8]));
    let without_repeat = (cookie | (PING_CAPABILITIES & !PING_OPUS_REPEAT)).to_le_bytes();
    assert!(!check(&ping[..8], &without_repeat));
    assert!(check(&ping[..silence_run::PING_SPAN_BYTES],&pong[..8]));
    assert!(check(&ping,&pong));
    // A receiver without clock exchange support returns the exact basic echo.
    assert!(check(&ping,&pong[..8]));
    assert!(!check(&ping[..8],&pong));
    pong[8]^=1;
    assert!(!check(&ping,&pong));
    pong[7]^=0x80;
    assert!(!check(&ping,&pong[..8]));
}
