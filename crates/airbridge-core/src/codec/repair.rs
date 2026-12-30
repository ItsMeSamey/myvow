use crate::evidence_time::{Stamp, Time};
use super::{PrimaryFormat, MAX_PACKET};
use std::time::{Duration, Instant};

pub(super) const MAX_HISTORY: usize = 4;
const VALID_MASK: u8 = (1 << MAX_HISTORY) - 1;
const PROFILE_CHANGE: u8 = 0x80;

/// A mask selects equal-width predecessors. At a 10 ms profile transition
/// the preceding unit has its own format and occupies the remainder.
#[derive(Clone, Copy)]
pub(super) struct FrameParts<'a> {
    mask: u8,
    previous_format: Option<PrimaryFormat>,
    width: usize,
    frames: &'a [u8],
}

impl<'a> FrameParts<'a> {
    pub(super) fn primary(self) -> &'a [u8] {
        &self.frames[..self.width]
    }

    pub(super) fn slots(self, format: PrimaryFormat) -> Option<u8> {
        let slots = format.slots(self.primary())?;
        if let Some(earlier) = self.previous_format {
            if !format.is_lc3()
                || slots != 1
                || (format == earlier && self.frames.len() - self.width == self.width)
            {
                return None;
            }
        }
        Some(slots)
    }

    pub(super) fn earlier_format(self, current: PrimaryFormat) -> PrimaryFormat {
        self.previous_format.unwrap_or(current)
    }

    pub(super) fn repair(self, age: usize) -> Option<&'a [u8]> {
        if self.previous_format.is_some() {
            return (age == 1).then(|| &self.frames[self.width..]);
        }
        if !(1..=MAX_HISTORY).contains(&age) {
            return None;
        }
        let bit = 1_u8 << (age - 1);
        if self.mask & bit == 0 {
            return None;
        }
        let index = 1 + (self.mask & (bit - 1)).count_ones() as usize;
        Some(&self.frames[index * self.width..(index + 1) * self.width])
    }
}

pub(super) fn split(payload: &[u8], protected: bool) -> Option<FrameParts<'_>> {
    let linear = !protected && payload.len() <= super::linear::MAX_SOURCE;
    if payload.is_empty() || (payload.len() > MAX_PACKET && !linear) {
        return None;
    }
    let (mask, frames) = if protected {
        let (&mask, frames) = payload.split_first()?;
        if mask & PROFILE_CHANGE != 0 {
            let earlier = match mask ^ PROFILE_CHANGE {
                code if code == PrimaryFormat::Lc3Stereo10 as u8 => PrimaryFormat::Lc3Stereo10,
                code if code == PrimaryFormat::Lc3Mono10 as u8 => PrimaryFormat::Lc3Mono10,
                _ => return None,
            };
            let (&current_len, frames) = frames.split_first()?;
            let width = usize::from(current_len);
            if width == 0 || earlier.slots(frames.get(width..)?) != Some(1) {
                return None;
            }
            return Some(FrameParts {
                mask: 0,
                previous_format: Some(earlier),
                width,
                frames,
            });
        }
        if mask == 0 || mask & !VALID_MASK != 0 {
            return None;
        }
        (mask, frames)
    } else {
        (0, payload)
    };
    let count = 1 + mask.count_ones() as usize;
    if frames.is_empty() || !frames.len().is_multiple_of(count) {
        return None;
    }
    Some(FrameParts {
        mask,
        previous_format: None,
        width: frames.len() / count,
        frames,
    })
}

#[derive(Clone, Copy)]
pub(crate) struct FrameIdentity {
    pub(crate) sequence: u64,
    pub(crate) slots: u8,
    pub(crate) format: PrimaryFormat,
    pub(crate) source: u64,
}

#[derive(Clone, Copy)]
struct LastFrame {
    id: FrameIdentity,
    emitted: Instant,
    width: usize,
}

pub(crate) struct RepairHistory {
    previous: Option<LastFrame>,
    data: [[u8; MAX_PACKET]; MAX_HISTORY],
    next: usize,
    count: usize,
}

impl Default for RepairHistory {
    fn default() -> Self {
        Self {
            previous: None,
            data: [[0; MAX_PACKET]; MAX_HISTORY],
            next: 0,
            count: 0,
        }
    }
}

impl RepairHistory {
    pub(crate) fn clear(&mut self) {
        self.previous = None;
        self.next = 0;
        self.count = 0;
    }

    fn preceding(&self, id: FrameIdentity, now: Instant) -> Option<LastFrame> {
        self.previous.filter(|last| {
            id.slots == last.id.slots
                && id.source == last.id.source
                && last.id.sequence.checked_add(u64::from(last.id.slots)) == Some(id.sequence)
                && now
                    .checked_duration_since(last.emitted)
                    .is_some_and(|elapsed| {
                        elapsed <= Duration::from_millis(u64::from(id.slots) * 30)
                    })
        })
    }

    fn continuous(&self, id: FrameIdentity, now: Instant, width: usize) -> bool {
        self.preceding(id, now)
            .is_some_and(|last| id.format == last.id.format && width == last.width)
    }

    /// Write only when complete affordable predecessor copies are admitted.
    /// A zero result leaves scratch untouched; the consumer borrows the primary.
    pub(crate) fn write_protected(
        &self,
        id: FrameIdentity,
        now: Instant,
        primary: &[u8],
        output: &mut [u8],
        mut can_spend: impl FnMut(usize, usize) -> bool,
    ) -> usize {
        if !id.format.is_lc3() {
            return 0;
        }
        let limit = output.len().min(MAX_PACKET);
        if self.continuous(id, now, primary.len()) {
            for copies in (1..=self.count).rev() {
                let extra = 1 + copies * primary.len();
                if primary.len() + extra > limit || !can_spend(extra, copies) {
                    continue;
                }
                output[0] = (1_u8 << copies) - 1;
                output[1..1 + primary.len()].copy_from_slice(primary);
                for age in 1..=copies {
                    let offset = 1 + age * primary.len();
                    let index = (self.next + MAX_HISTORY - age) % MAX_HISTORY;
                    output[offset..offset + primary.len()]
                        .copy_from_slice(&self.data[index][..primary.len()]);
                }
                return extra;
            }
        } else if let Some(last) = self.preceding(id, now) {
            let extra = 2 + last.width;
            let index = (self.next + MAX_HISTORY - 1) % MAX_HISTORY;
            let previous = &self.data[index][..last.width];
            if id.slots == 1
                && id.format.is_lc3()
                && id.format.slots(primary) == Some(1)
                && last.id.format.is_lc3()
                && last.id.format.slots(previous) == Some(1)
                && primary.len() + extra <= limit
                && can_spend(extra, 1)
            {
                output[0] = PROFILE_CHANGE | last.id.format as u8;
                output[1] = primary.len() as u8;
                output[2..2 + primary.len()].copy_from_slice(primary);
                output[2 + primary.len()..primary.len() + extra].copy_from_slice(previous);
                return extra;
            }
        }
        0
    }

    #[cfg(test)]
    fn write_legacy(
        &self,
        id: FrameIdentity,
        now: Instant,
        primary: &[u8],
        output: &mut [u8],
        mut can_spend: impl FnMut(usize, usize) -> bool,
    ) -> usize {
        let limit = output.len().min(MAX_PACKET);
        if id.format.is_lc3() && self.continuous(id, now, primary.len()) {
            for copies in (1..=self.count).rev() {
                let extra = 1 + copies * primary.len();
                if primary.len() + extra > limit || !can_spend(extra, copies) {
                    continue;
                }
                output[0] = (1_u8 << copies) - 1;
                output[1..1 + primary.len()].copy_from_slice(primary);
                for age in 1..=copies {
                    let offset = 1 + age * primary.len();
                    let index = (self.next + MAX_HISTORY - age) % MAX_HISTORY;
                    output[offset..offset + primary.len()]
                        .copy_from_slice(&self.data[index][..primary.len()]);
                }
                return extra;
            }
        } else if let Some(last) = self.preceding(id, now) {
            let extra = 2 + last.width;
            let index = (self.next + MAX_HISTORY - 1) % MAX_HISTORY;
            let previous = &self.data[index][..last.width];
            if id.slots == 1
                && id.format.is_lc3()
                && id.format.slots(primary) == Some(1)
                && last.id.format.is_lc3()
                && last.id.format.slots(previous) == Some(1)
                && primary.len() + extra <= limit
                && can_spend(extra, 1)
            {
                output[0] = PROFILE_CHANGE | last.id.format as u8;
                output[1] = primary.len() as u8;
                output[2..2 + primary.len()].copy_from_slice(primary);
                output[2 + primary.len()..primary.len() + extra].copy_from_slice(previous);
                return extra;
            }
        }
        output[..primary.len()].copy_from_slice(primary);
        0
    }

    pub(crate) fn remember(&mut self, id: FrameIdentity, now: Instant, primary: &[u8]) {
        if !self.continuous(id, now, primary.len()) {
            self.clear();
        }
        self.data[self.next][..primary.len()].copy_from_slice(primary);
        self.next = (self.next + 1) % MAX_HISTORY;
        self.count = (self.count + 1).min(MAX_HISTORY);
        self.previous = Some(LastFrame {
            id,
            emitted: now,
            width: primary.len(),
        });
    }
}

/// At strongest protection preserve the existing one-eighth repair reserve.
/// Latency priority retains half that reserve. Only actual encoded savings
/// fund repair; nominal wire allowance and admission policy remain unchanged.
pub(crate) fn primary_bitrate(target: i32, protection: u8) -> i32 {
    let reserve = target / 8;
    let retained = i64::from(reserve) * (100 + i64::from(protection.min(100))) / 200;
    target - retained as i32
}

#[derive(Default)]
pub(crate) struct AudioRepair {
    history: RepairHistory,
    budget: super::repair_budget::RepairBudget,
    source: Option<u64>,
    pending: super::repair_repeat::PendingRepeat,
    prefer_history: bool,
}

pub(crate) struct Carrier {
    pub(crate) id: FrameIdentity,
    pub(crate) now: Time,
    pub(crate) signal: bool,
    pub(crate) current_source: bool,
    pub(crate) overhead: usize,
    pub(crate) nominal_codec_bytes: usize,
}

impl AudioRepair {
    pub(crate) fn reset(&mut self) {
        self.clear_source_content();
        self.budget = super::repair_budget::RepairBudget::default();
    }

    // Changing or losing a capture source cannot relieve pressure on this link.
    pub(crate) fn discard_source(&mut self, now: impl Into<Time>) {
        let now = now.into();
        self.clear_source_content();
        self.budget.discard_source(now);
    }

    fn clear_source_content(&mut self) {
        self.history.clear();
        self.source = None;
        self.pending.clear();
        self.prefer_history = false;
    }

    pub(crate) fn feedback(&mut self, now: impl Into<Time>, loss: u16, rtt: Option<Duration>) {
        let now = now.into();
        self.budget.feedback(now, loss, rtt);
    }

    pub(crate) fn feedback_received(&mut self, now: impl Into<Time>, received_at: impl Into<Stamp>, loss: u16, rtt: Option<Duration>) -> bool {
        let now = now.into();
        self.budget.feedback_received(now, received_at, loss, rtt)
    }

    pub(crate) fn wants_repeat(&self, now: impl Into<Time>, wire_bytes: usize) -> bool {
        let now = now.into();
        self.budget.can_repeat(now, wire_bytes)
    }

    pub(crate) fn arm_repeat(
        &mut self,
        scope: super::repair_repeat::Scope,
        sent: impl Into<Time>,
        kind: crate::wire::Kind,
        body: &[u8],
        wire_bytes: usize,
    ) {
        self.pending
            .arm(scope, sent, kind, body, wire_bytes, &self.budget);
    }

    pub(crate) fn arm_opus_repeat(
        &mut self, permit: super::repair_repeat::OpusPermit, started: impl Into<Time>, sent: impl Into<Time>,
        kind: crate::wire::Kind, body: &[u8], wire_bytes: usize,
    ) {
        self.pending.arm_opus(permit, started, sent, kind, body, wire_bytes, &self.budget);
    }

    pub(crate) fn repeat_due_with_permit(
        &mut self, now: impl Into<Time>, scope: super::repair_repeat::Scope,
        fresh_ready: bool, clock: impl FnOnce() -> Instant,
        send: impl FnOnce(crate::wire::Kind, &[u8], Option<super::repair_repeat::OpusRepeatCheck>) -> bool,
    ) -> bool {
        let sent = self.pending.send_due_with_permit(now, scope, fresh_ready, &mut self.budget, clock, send);
        if sent { self.prefer_history = true; }
        sent
    }

    pub(crate) fn repeat_wait(&self, now: impl Into<Time>) -> Duration {
        let now = now.into();
        self.pending.wait_time(now.active)
    }

    pub(crate) fn take_repeat_deadline_expired(&mut self) -> u64 {
        self.pending.take_deadline_expired()
    }

    #[cfg(test)]
    pub(crate) fn repeat_due(
        &mut self,
        now: impl Into<Time>,
        scope: super::repair_repeat::Scope,
        fresh_ready: bool,
        send: impl FnOnce(crate::wire::Kind, &[u8]) -> bool,
    ) -> bool {
        let now = now.into();
        self.repeat_due_with_clock(now, scope, fresh_ready, Instant::now, send)
    }

    #[cfg(test)]
    pub(crate) fn repeat_due_with_clock(
        &mut self,
        now: impl Into<Time>,
        scope: super::repair_repeat::Scope,
        fresh_ready: bool,
        clock: impl FnOnce() -> Instant,
        send: impl FnOnce(crate::wire::Kind, &[u8]) -> bool,
    ) -> bool {
        let now = now.into();
        let sent = self
            .pending
            .send_due_with_clock(now, scope, fresh_ready, &mut self.budget, clock, send);
        if sent {
            self.prefer_history = true;
        }
        sent
    }

    pub(crate) fn send(
        &mut self,
        carrier: Carrier,
        primary: &[u8],
        send: impl FnOnce(bool, &[u8]) -> bool,
    ) -> bool {
        if carrier.id.format.is_linear() || primary.len() > MAX_PACKET {
            return send(false, primary);
        }
        let Carrier {
            id,
            now,
            signal,
            current_source,
            overhead,
            nominal_codec_bytes,
        } = carrier;
        // Only unprotected digital silence can use the reversible short form.
        // Offer the preceding audible unit to the repair budget before packing.
        let send = |protected: bool, payload: &[u8]| {
            if !signal && !protected {
                let mut packed = [0; MAX_PACKET];
                send(false, super::plain_payload(id.format, signal, payload, &mut packed))
            } else {
                send(protected, payload)
            }
        };
        if !current_source {
            self.discard_source(now);
            return send(false, primary);
        }
        if self.source != Some(id.source) {
            self.discard_source(now);
            self.source = Some(id.source);
        }
        let primary_wire = overhead + primary.len();
        // Only the first silent frame may use the remaining credit to carry
        // the last note. A silent source never banks credit or becomes history.
        let baseline_wire = if signal {
            overhead + nominal_codec_bytes
        } else {
            primary_wire
        };
        let mut output = [0; MAX_PACKET];
        let extra = self
            .history
            .write_protected(id, now.active, primary, &mut output, |cost, copies| {
                // Let current and earlier units share scarce protection credit.
                // Measured headroom can pay for both on a single source period.
                let reserve = if signal && !self.prefer_history {
                    primary_wire
                } else {
                    0
                };
                (signal || copies == 1)
                    && self
                        .budget
                        .admit(now, id.slots, primary_wire, cost + reserve, baseline_wire)
            });
        let payload = if extra == 0 { primary } else { &output[..primary.len() + extra] };
        let accepted = send(extra > 0, payload);
        if !accepted {
            self.discard_source(now);
            return false;
        }
        if !signal {
            self.pending.clear();
            self.history.clear();
            self.prefer_history = false;
            self.budget.pause_source(now);
            return true;
        }
        self.budget
            .sent(now, id.slots, primary_wire, extra, baseline_wire);
        if extra > 0 {
            self.prefer_history = false;
        }
        // Opus never carries embedded history; its repeat uses PendingRepeat.
        // Clear instead of copying an encoded frame no future carrier may use.
        if id.format.is_lc3() {
            self.history.remember(id, now.active, primary);
        } else {
            self.history.clear();
        }
        true
    }

    #[cfg(test)]
    fn send_legacy(
        &mut self,
        carrier: Carrier,
        primary: &[u8],
        send: impl FnOnce(bool, &[u8]) -> bool,
    ) -> bool {
        if carrier.id.format.is_linear() || primary.len() > MAX_PACKET {
            return send(false, primary);
        }
        let Carrier {
            id,
            now,
            signal,
            current_source,
            overhead,
            nominal_codec_bytes,
        } = carrier;
        // Only unprotected digital silence can use the reversible short form.
        // Offer the preceding audible unit to the repair budget before packing.
        let send = |protected: bool, payload: &[u8]| {
            if !signal && !protected {
                let mut packed = [0; MAX_PACKET];
                let len = super::write_plain(id.format, signal, payload, &mut packed);
                send(false, &packed[..len])
            } else {
                send(protected, payload)
            }
        };
        if !current_source {
            self.discard_source(now);
            return send(false, primary);
        }
        if self.source != Some(id.source) {
            self.discard_source(now);
            self.source = Some(id.source);
        }
        let primary_wire = overhead + primary.len();
        // Only the first silent frame may use the remaining credit to carry
        // the last note. A silent source never banks credit or becomes history.
        let baseline_wire = if signal {
            overhead + nominal_codec_bytes
        } else {
            primary_wire
        };
        let mut output = [0; MAX_PACKET];
        let extra = self
            .history
            .write_legacy(id, now.active, primary, &mut output, |cost, copies| {
                // Let current and earlier units share scarce protection credit.
                // Measured headroom can pay for both on a single source period.
                let reserve = if signal && !self.prefer_history {
                    primary_wire
                } else {
                    0
                };
                (signal || copies == 1)
                    && self
                        .budget
                        .admit(now, id.slots, primary_wire, cost + reserve, baseline_wire)
            });
        let accepted = send(extra > 0, &output[..primary.len() + extra]);
        if !accepted {
            self.discard_source(now);
            return false;
        }
        if !signal {
            self.pending.clear();
            self.history.clear();
            self.prefer_history = false;
            self.budget.pause_source(now);
            return true;
        }
        self.budget
            .sent(now, id.slots, primary_wire, extra, baseline_wire);
        if extra > 0 {
            self.prefer_history = false;
        }
        self.history.remember(id, now.active, primary);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_carrier(id: FrameIdentity, now: Instant, signal: bool, current_source: bool, nominal: usize) -> Carrier {
        Carrier {
            id, now: Time::model(now), signal, current_source,
            overhead: crate::wire::OVERHEAD + super::super::HEADER,
            nominal_codec_bytes: nominal,
        }
    }

    #[test]
    fn plain_repair_paths_borrow_original_and_leave_canary_scratch() {
        let now = Instant::now();
        let id = FrameIdentity {
            sequence: 1, slots: 1, format: PrimaryFormat::Lc3Stereo10, source: 1,
        };
        // Stereo compact records require identical channel units. Different
        // 20-byte halves force the plain path, unlike a repeated literal unit.
        let mut primary = [0x37; 40];
        primary[20..].fill(0x38);
        let mut scratch = [0xa5; MAX_PACKET];
        let history = RepairHistory::default();
        assert_eq!(history.write_protected(id, now, &primary, &mut scratch, |_, _| true), 0);
        assert_eq!(scratch, [0xa5; MAX_PACKET]);
        let mut history = history;
        history.remember(FrameIdentity { sequence: 0, ..id }, now - Duration::from_millis(10), &primary);
        assert_eq!(history.write_protected(id, now, &primary, &mut scratch, |_, _| false), 0);
        assert_eq!(scratch, [0xa5; MAX_PACKET]);
        let payload = super::super::plain_payload(id.format, false, &primary, &mut scratch);
        assert!(std::ptr::eq(payload.as_ptr(), primary.as_ptr()));
        assert_eq!(scratch, [0xa5; MAX_PACKET]);

        for (format, signal, current_source) in [
            (PrimaryFormat::Lc3Stereo10, true, true),
            (PrimaryFormat::Lc3Stereo10, false, true),
            (PrimaryFormat::Lc3Stereo10, false, false),
            (PrimaryFormat::Opus, true, true),
            (PrimaryFormat::Opus, false, true),
            (PrimaryFormat::Flac, true, true),
        ] {
            let mut repair = AudioRepair::default();
            repair.history.data = [[0xa5; MAX_PACKET]; MAX_HISTORY];
            let id = FrameIdentity { format, ..id };
            assert!(repair.send(fixture_carrier(id, now, signal, current_source, primary.len()), &primary, |protected, payload| {
                assert!(!protected);
                assert_eq!(payload, primary);
                assert!(std::ptr::eq(payload.as_ptr(), primary.as_ptr()));
                true
            }));
            if format == PrimaryFormat::Opus {
                assert_eq!(repair.history.count, 0);
                assert!(repair.history.previous.is_none());
                assert_eq!(repair.history.data, [[0xa5; MAX_PACKET]; MAX_HISTORY]);
            }
        }
        // The reversible compact form still writes only its actual record, never borrows
        // the uncompressed encoding. Exact codec-native expansion is covered separately.
        let silent = [0; 40];
        let record = super::super::plain_payload(id.format, false, &silent, &mut scratch);
        assert!(record.len() < silent.len());
        assert!(!std::ptr::eq(record.as_ptr(), silent.as_ptr()));
        let width = record.len();
        assert!(scratch[width..].iter().all(|b| *b == 0xa5));
    }

    #[test]
    fn repair_ciphertext_credit_and_codec_switch_match_copy_baseline() {
        use crate::wire::{Kind, Wire, MAX_FRAME};
        let key = crate::PairingKey::generate().unwrap();
        let mut old_wire = Wire::new(&key, true).unwrap();
        let mut new_wire = Wire::new(&key, true).unwrap();
        // Same test-local key/epoch/counter for an exact ciphertext A/B, never live.
        old_wire.epoch = [61; 16];
        new_wire.epoch = old_wire.epoch;
        let reader = Wire::new(&key, false).unwrap();
        let mut old = AudioRepair::default();
        let mut new = AudioRepair::default();
        let start = Instant::now();
        let mut sequence = 0;
        let mut protected_frames = 0;
        let mut compact_frames = 0;
        let mut total_packets = 0;
        let mut previous_format = PrimaryFormat::Lc3Stereo10;
        let mut elapsed = Duration::ZERO;

        for step in 0..90 {
            let (format, slots, width) = match step {
                0..=25 => (PrimaryFormat::Lc3Stereo10, 1, 40),
                26..=34 => (PrimaryFormat::Lc3Mono10, 1, 24),
                35..=47 => (PrimaryFormat::Opus, 1, 70),
                48..=64 => (PrimaryFormat::Lc3Stereo10, 1, 48),
                65..=79 => (PrimaryFormat::Lc3Stereo20, 2, 80),
                80..=84 => (PrimaryFormat::Flac, 1, MAX_PACKET + 20),
                _ => (PrimaryFormat::Lc3Stereo10, 1, 40),
            };
            let now = start + elapsed;
            let signal = !matches!(step, 14 | 15 | 40 | 55);
            let current_source = step != 19;
            let accepted = step != 22;
            let source = if step < 17 { 1 } else { 2 };
            let nominal = width + 150;
            let id = FrameIdentity { sequence, slots, format, source };
            let mut primary = vec![step as u8 + 1; width];
            if step == 15 { primary.fill(0); }
            // Mimic the sender's codec reset, but also exercise a direct Opus -> LC3
            // transition without it (embedded history cannot cross that boundary).
            if format.is_lc3() != previous_format.is_lc3() && step != 48 {
                old.discard_source(now);
                new.discard_source(now);
            }
            if step % 10 == 0 {
                let report = if step >= 50 { 800 } else { 0 };
                old.feedback(now, report, Some(Duration::from_millis(8)));
                new.feedback(now, report, Some(Duration::from_millis(8)));
            }
            let mut old_frames = Vec::new();
            let mut new_frames = Vec::new();
            let mut old_protected = false;
            let mut new_protected = false;
            let capture = |wire: &Wire, frames: &mut Vec<Vec<u8>>, marked: &mut bool, protected: bool, payload: &[u8]| {
                *marked = protected;
                for (part, chunk) in payload.chunks(super::super::linear::CHUNK).enumerate() {
                    let mut body = [0; super::super::HEADER + super::super::linear::CHUNK];
                    let header = super::super::typed_header(id.sequence, signal, if part == 0 { slots } else { 2 }, format, protected);
                    body[..super::super::HEADER].copy_from_slice(&header);
                    body[super::super::HEADER..super::super::HEADER + chunk.len()].copy_from_slice(chunk);
                    let mut packet = [0; MAX_FRAME];
                    frames.push(wire.seal(Kind::Lc3Audio, &body[..super::super::HEADER + chunk.len()], &mut packet).unwrap().to_vec());
                }
                accepted
            };
            assert_eq!(
                old.send_legacy(fixture_carrier(id, now, signal, current_source, nominal), &primary, |p, payload| capture(&old_wire, &mut old_frames, &mut old_protected, p, payload)),
                new.send(fixture_carrier(id, now, signal, current_source, nominal), &primary, |p, payload| capture(&new_wire, &mut new_frames, &mut new_protected, p, payload)),
            );
            assert_eq!(old_frames, new_frames, "ciphertext step {step}");
            assert_eq!(old_protected, new_protected);
            protected_frames += usize::from(new_protected);
            for mut bytes in new_frames {
                let frame = reader.open(&mut bytes).unwrap();
                assert_eq!(frame.kind, Kind::Lc3Audio);
                assert_eq!(frame.nonce_sequence, total_packets);
                total_packets += 1;
                if step == 15 && !new_protected {
                    let payload = &frame.payload[super::super::HEADER..];
                    assert!(payload.len() < primary.len());
                    compact_frames += 1;
                }
            }
            assert_eq!(old.source, new.source);
            assert_eq!(old.prefer_history, new.prefer_history);
            assert_eq!(old.repeat_wait(now), new.repeat_wait(now));
            for cost in 1..=MAX_PACKET {
                assert_eq!(old.wants_repeat(now, cost), new.wants_repeat(now, cost));
                let next = now + Duration::from_millis(10 * slots as u64);
                assert_eq!(old.budget.admit(next, slots, width + 52, cost, nominal + 52),
                    new.budget.admit(next, slots, width + 52, cost, nominal + 52));
            }
            sequence += u64::from(slots);
            elapsed += Duration::from_millis(10 * slots as u64);
            previous_format = format;
        }
        assert!(protected_frames > 0);
        assert!(compact_frames > 0);
        println!("repair exact encrypted parity: {total_packets} packets, {protected_frames} protected carriers, {compact_frames} compact silent carriers");
    }

    #[test]
    fn repair_repeat_owner_credit_matches_copy_baseline() {
        use super::super::repair_repeat::Scope;
        use crate::wire::Kind;
        let start = Instant::now();
        let mut old = AudioRepair::default();
        let mut new = AudioRepair::default();
        let mut submitted = 0;
        let mut canceled = 0;
        for tick in 0..=35 {
            let now = start + Duration::from_millis(tick * 10);
            let id = FrameIdentity { sequence: tick, slots: 1, format: PrimaryFormat::Lc3Stereo10, source: 9 };
            let primary = [tick as u8; 40];
            assert!(old.send_legacy(fixture_carrier(id, now, true, true, 220), &primary, |_, _| true));
            assert!(new.send(fixture_carrier(id, now, true, true, 220), &primary, |_, _| true));
            let scope = Scope { peer: crate::Peer { addr: "127.0.0.1:49760".parse().unwrap(), epoch: [1; 16] }, generation: 4, source: 9 };
            let cost = primary.len() + crate::wire::OVERHEAD + super::super::HEADER;
            let eligible = old.wants_repeat(now, cost);
            assert_eq!(eligible, new.wants_repeat(now, cost));
            if !eligible { continue; }
            let mut body = [0; super::super::HEADER + 40];
            body[..super::super::HEADER].copy_from_slice(&super::super::typed_header(id.sequence, true, 1, id.format, false));
            body[super::super::HEADER..].copy_from_slice(&primary);
            old.arm_repeat(scope, now, Kind::Lc3Audio, &body, cost);
            new.arm_repeat(scope, now, Kind::Lc3Audio, &body, cost);
            let at = now + Duration::from_millis(3);
            let current = if tick % 2 == 0 { scope } else { Scope { generation: scope.generation + 1, ..scope } };
            let mut before = None;
            let mut after = None;
            let old_sent = old.repeat_due_with_clock(at, current, false, || at, |kind, body| { before = Some((kind, body.to_vec())); true });
            let new_sent = new.repeat_due_with_clock(at, current, false, || at, |kind, body| { after = Some((kind, body.to_vec())); true });
            assert_eq!(old_sent, new_sent);
            assert_eq!(before, after);
            assert_eq!(old.prefer_history, new.prefer_history);
            if tick % 2 == 1 {
                assert!(!new_sent);
                canceled += 1;
            } else if new_sent {
                submitted += 1;
            }
        }
        assert!(submitted > 0 && canceled > 0);
        println!("repair owner parity: {submitted} accepted repeats, {canceled} obsolete-owner cancellations");
    }

    #[test]
    fn repair_1000_frames_copy_pruning_and_timing() {
        use std::hint::black_box;
        const COUNT: u64 = 1000;
        const WIDTH: usize = 70;
        for format in [PrimaryFormat::Lc3Stereo10, PrimaryFormat::Opus] {
            let run = |legacy| {
                let start = Instant::now();
                let mut repair = AudioRepair::default();
                let mut borrowed = 0;
                let clock = Instant::now();
                for sequence in 0..COUNT {
                    let now = start + Duration::from_millis(sequence * 10);
                    let primary = [sequence as u8; WIDTH];
                    let id = FrameIdentity { sequence, slots: 1, format, source: 1 };
                    let send = |protected: bool, payload: &[u8]| {
                        assert!(!protected);
                        assert_eq!(black_box(payload), &primary);
                        borrowed += usize::from(std::ptr::eq(payload.as_ptr(), primary.as_ptr()));
                        true
                    };
                    let carrier = fixture_carrier(id, now, true, true, WIDTH);
                    assert!(if legacy {
                        repair.send_legacy(carrier, black_box(&primary), send)
                    } else {
                        repair.send(carrier, black_box(&primary), send)
                    });
                }
                black_box(&repair.history.data);
                (borrowed, clock.elapsed().as_nanos())
            };
            let (old_borrowed, old_ns) = run(true);
            let (new_borrowed, new_ns) = run(false);
            assert_eq!(old_borrowed, 0);
            assert_eq!(new_borrowed, COUNT as usize);
            // The pointer/canary checks establish removed logical payload copies,
            // not hardware memory traffic; retained LC3 history is unchanged.
            let removed = COUNT as usize * WIDTH * if format.is_lc3() { 1 } else { 2 };
            println!("repair {format:?} {COUNT} frames: removed_logical_copy_bytes={removed}, old_ns={old_ns} new_ns={new_ns}");
        }
    }

    #[test]
    fn mask_separates_prior_ages_and_keeps_the_primary_intact() {
        let data = [0b1010, 11, 12, 21, 22, 41, 42];
        let parts = split(&data, true).unwrap();
        assert_eq!(parts.primary(), [11, 12]);
        assert_eq!(parts.repair(2).unwrap(), [21, 22]);
        assert_eq!(parts.repair(4).unwrap(), [41, 42]);
        for age in [0, 1, 3, 5, usize::MAX] {
            assert!(parts.repair(age).is_none());
        }
        for bad in [&[][..], &[0], &[16, 1, 2], &[1], &[1, 1, 2, 3]] {
            assert!(split(bad, true).is_none());
        }
        assert!(split(&[1; MAX_PACKET + 1], true).is_none());
        assert!(split(&[1; super::super::linear::MAX_SOURCE + 1], false).is_none());
        assert_eq!(split(&data, false).unwrap().primary(), data);
    }

    #[test]
    fn predecessor_copies_respect_budget_source_age_and_layout() {
        let start = Instant::now();
        let id = |sequence| FrameIdentity {
            sequence,
            slots: 1,
            format: PrimaryFormat::Lc3Stereo10,
            source: 1,
        };
        let time = |sequence| start + Duration::from_millis(sequence * 10);
        let mut history = RepairHistory::default();
        for sequence in 0..6 {
            history.remember(id(sequence), time(sequence), &[sequence as u8; 40]);
        }
        let fresh = [99; 40];
        let mut out = [0; MAX_PACKET];
        for (budget, count) in [(0, 0), (40, 0), (41, 1), (81, 2), (121, 3), (161, 4)] {
            let extra = history.write_protected(id(6), time(6), &fresh, &mut out, |size, _| size <= budget);
            let payload = if extra == 0 { &fresh[..] } else { &out[..fresh.len() + extra] };
            let parts = split(payload, extra > 0).unwrap();
            assert_eq!(parts.primary(), fresh);
            for age in 1..=MAX_HISTORY {
                if age <= count {
                    assert_eq!(parts.repair(age).unwrap(), [(6 - age) as u8; 40]);
                } else {
                    assert!(parts.repair(age).is_none());
                }
            }
        }
        for (id, now, width) in [
            (id(7), time(6), 40),
            (FrameIdentity { source: 2, ..id(6) }, time(6), 40),
            (
                FrameIdentity {
                    format: PrimaryFormat::Lc3Mono20,
                    slots: 2,
                    ..id(6)
                },
                time(6),
                40,
            ),
            (id(6), time(6), 39),
            (id(6), time(10), 40),
        ] {
            assert_eq!(
                history.write_protected(id, now, &fresh[..width], &mut out, |_, _| true),
                0
            );
        }
        history.clear();
        assert_eq!(
            history.write_protected(id(6), time(6), &fresh, &mut out, |_, _| true),
            0
        );
    }

    #[test]
    fn equal_width_opus_is_plain_even_when_history_could_be_funded() {
        let start = Instant::now();
        let prior = FrameIdentity {
            sequence: 0,
            slots: 1,
            format: PrimaryFormat::Opus,
            source: 1,
        };
        let mut history = RepairHistory::default();
        history.remember(prior, start, &[3; 70]);

        let primary = [7; 70];
        let current = FrameIdentity { sequence: 1, ..prior };
        let mut output = [0xa5; MAX_PACKET];
        let extra = history.write_protected(
            current,
            start + Duration::from_millis(10),
            &primary,
            &mut output,
            |_, _| panic!("Opus must not request embedded-history credit"),
        );
        assert_eq!(extra, 0);
        assert_eq!(output, [0xa5; MAX_PACKET]);
    }

    #[test]
    fn profile_transition_spends_for_one_complete_prior_or_sends_only_primary() {
        let start = Instant::now();
        let prior_id = FrameIdentity {
            sequence: 5,
            slots: 1,
            format: PrimaryFormat::Lc3Stereo10,
            source: 2,
        };
        let prior = [4; 48];
        let history = {
            let mut history = RepairHistory::default();
            history.remember(prior_id, start, &prior);
            history
        };
        let now = start + Duration::from_millis(10);
        for (format, width) in [
            (PrimaryFormat::Lc3Mono10, 24usize),
            (PrimaryFormat::Lc3Mono10, 48usize),
            (PrimaryFormat::Lc3Stereo10, 54usize),
        ] {
            let current = vec![5; width];
            let id = FrameIdentity {
                sequence: 6,
                format,
                ..prior_id
            };
            let needed = prior.len() + 2;
            for (budget, capacity, should_repair) in [
                (0, MAX_PACKET, false),
                (needed - 1, MAX_PACKET, false),
                (needed, width + needed - 1, false),
                (needed, width + needed, true),
            ] {
                let mut out = [0; MAX_PACKET];
                let extra = history.write_protected(id, now, &current, &mut out[..capacity], |cost, _| {
                    cost <= budget
                });
                assert_eq!(extra, if should_repair { needed } else { 0 });
                let payload = if extra == 0 { &current[..] } else { &out[..width + extra] };
                let parts = split(payload, should_repair).unwrap();
                assert_eq!(parts.primary(), current);
                assert_eq!(parts.slots(format), Some(1));
                if should_repair {
                    assert_eq!(parts.earlier_format(format), prior_id.format);
                    assert_eq!(parts.repair(1), Some(&prior[..]));
                    assert_eq!(parts.repair(2), None);
                }
            }
        }
        // Reject a different source, a gap, a cadence change, and stale history.
        for (id, now) in [
            (
                FrameIdentity {
                    sequence: 6,
                    source: 3,
                    format: PrimaryFormat::Lc3Mono10,
                    ..prior_id
                },
                now,
            ),
            (
                FrameIdentity {
                    sequence: 7,
                    format: PrimaryFormat::Lc3Mono10,
                    ..prior_id
                },
                now,
            ),
            (
                FrameIdentity {
                    sequence: 6,
                    format: PrimaryFormat::Lc3Mono20,
                    slots: 2,
                    ..prior_id
                },
                now,
            ),
            (
                FrameIdentity {
                    sequence: 6,
                    format: PrimaryFormat::Lc3Mono10,
                    ..prior_id
                },
                start + Duration::from_millis(31),
            ),
        ] {
            assert_eq!(
                history.write_protected(id, now, &[5; 48], &mut [0; MAX_PACKET], |_, _| true),
                0
            );
        }
    }

    #[test]
    fn profile_transition_rejects_unknown_modes_bad_boundaries_and_invalid_units() {
        let mut payload = [0; 2 + 32 + 40];
        payload[1] = 32;
        for invalid in [0x80, 0x82, 0x84, 0x87, 0x91, 0xff] {
            payload[0] = invalid;
            assert!(split(&payload, true).is_none());
        }
        payload[0] = PROFILE_CHANGE | PrimaryFormat::Lc3Stereo10 as u8;
        for bad in [0, 31, 33, 34, 72, 255] {
            payload[1] = bad;
            assert!(split(&payload, true).is_none());
        }
        payload[1] = 32;
        let parts = split(&payload, true).unwrap();
        assert_eq!(parts.slots(PrimaryFormat::Lc3Stereo10), None);
        assert_eq!(parts.slots(PrimaryFormat::Lc3Mono20), None);
        assert_eq!(parts.slots(PrimaryFormat::Lc3Mono10), Some(1));
        // An unchanged profile uses the compact uniform form.
        payload[0] = PROFILE_CHANGE | PrimaryFormat::Lc3Mono10 as u8;
        payload[1] = 36;
        assert_eq!(
            split(&payload, true)
                .unwrap()
                .slots(PrimaryFormat::Lc3Mono10),
            None
        );
    }

    #[test]
    fn a_silent_carrier_can_finish_only_the_same_active_source() {
        let start = Instant::now();
        for (change_source, silent_width, nominal_codec_bytes, can_finish_note) in [
            (false, 40, 120, true),
            (true, 40, 120, false),
            (false, 44, 120, true),
            (true, 44, 120, false),
            (false, 40, 64, true),
            // Every 40- or 42-byte primary consumes this entire allocation.
            (false, 40, 40, false),
        ] {
            let mut tx = AudioRepair::default();
            let mut remaining = 0isize;
            let mut active_source = None;
            let mut carrier = |sequence, signal, source, width| {
                let id = FrameIdentity {
                    sequence,
                    slots: 1,
                    format: PrimaryFormat::Lc3Stereo10,
                    source,
                };
                let mut recovered = None;
                if active_source != Some(source) {
                    remaining = 0;
                } else if signal {
                    remaining += nominal_codec_bytes as isize - width as isize;
                }
                assert!(tx.send(
                    Carrier {
                        id,
                        now: (start + Duration::from_millis(sequence * 10)).into(),
                        signal,
                        current_source: true,
                        overhead: 80,
                        nominal_codec_bytes,
                    },
                    &vec![sequence as u8; width],
                    |protected, payload| {
                        if protected {
                            let charged = (payload.len() - width) as isize;
                            assert!(charged <= remaining, "unfunded final-note protection");
                            remaining -= charged;
                            recovered = split(payload, true)
                                .unwrap()
                                .repair(1)
                                .map(|bytes| bytes[0]);
                        }
                        true
                    }
                ));
                active_source = signal.then_some(source);
                recovered
            };
            for index in 0..8 {
                carrier(index, true, 1, if index % 2 == 0 { 42 } else { 40 });
            }
            let source = if change_source { 2 } else { 1 };
            assert_eq!(
                carrier(8, false, source, silent_width),
                can_finish_note.then_some(7)
            );
            assert_eq!(carrier(9, false, source, 40), None);
            assert_eq!(carrier(10, true, source, 40), None);
        }
    }

    #[test]
    fn talkspurt_revalidates_only_its_own_recent_measured_rate() {
        let start = Instant::now();
        let time = |slot| start + Duration::from_millis(slot * 10);
        let rtt = Some(Duration::from_millis(8));
        for (source, silent_send_ok, expect_credit) in
            [(1, true, true), (2, true, false), (1, false, false)]
        {
            let mut tx = AudioRepair::default();
            let send = |tx: &mut AudioRepair, sequence, source, signal, size, accepted| {
                let carrier = Carrier {
                    id: FrameIdentity {
                        sequence,
                        source,
                        slots: 1,
                        format: PrimaryFormat::Lc3Stereo10,
                    },
                    now: time(sequence).into(),
                    signal,
                    current_source: true,
                    overhead: 80,
                    // The nominal and actual primary sizes match, so no baseline savings.
                    nominal_codec_bytes: size,
                };
                assert_eq!(
                    tx.send(carrier, &[42; 200][..size], |_, _| accepted),
                    accepted
                );
            };
            for slot in 0..=50 {
                send(&mut tx, slot, 1, true, 200, true);
                if slot % 25 == 0 {
                    tx.feedback(time(slot), 0, rtt);
                }
            }
            for slot in 51..=59 {
                send(&mut tx, slot, 1, false, 200, slot != 59 || silent_send_ok);
                assert!(!tx.wants_repeat(time(slot), 1));
            }
            for slot in 60..=65 {
                send(&mut tx, slot, source, true, 60, true);
                assert!(!tx.wants_repeat(time(slot), 1));
            }
            tx.feedback(time(65), 750, rtt);
            assert!(!tx.wants_repeat(time(65), 1));
            send(&mut tx, 66, source, true, 60, true);
            // Previously established ceiling: 252 B per slot less 140 B actual.
            assert_eq!(tx.wants_repeat(time(66), 112), expect_credit);
            assert!(!tx.wants_repeat(time(66), 113));
        }
    }

    #[test]
    fn same_link_source_breaks_cannot_lift_a_recent_delay_veto() {
        let start = Instant::now();
        let time = |slot| start + Duration::from_millis(slot * 10);
        let send = |tx: &mut AudioRepair, sequence, source, signal, accepted| {
            let carrier = Carrier {
                id: FrameIdentity {
                    sequence,
                    source,
                    slots: 1,
                    format: PrimaryFormat::Lc3Stereo10,
                },
                now: time(sequence).into(),
                signal,
                current_source: true,
                overhead: 80,
                nominal_codec_bytes: 80,
            };
            tx.send(carrier, &[42; 60], |_, _| accepted)
        };
        for (silent, success, source) in [(true, true, 1), (false, false, 1), (false, true, 2)] {
            let mut tx = AudioRepair::default();
            send(&mut tx, 0, 1, true, true);
            tx.feedback(time(0), 300, Some(Duration::from_millis(8)));
            tx.feedback(time(1), 750, Some(Duration::from_millis(25)));
            assert_eq!(send(&mut tx, 2, source, !silent, success), success);
            for slot in 3..76 {
                assert!(send(&mut tx, slot, source, true, true));
                assert!(
                    !tx.wants_repeat(time(slot), 140),
                    "premature emission at {slot}"
                );
            }
            // Fresh active audio can earn a whole source-budgeted copy after the veto expires.
            for slot in 76..=82 {
                assert!(send(&mut tx, slot, source, true, true));
            }
            assert!(tx.wants_repeat(time(82), 140));
        }
    }
}
