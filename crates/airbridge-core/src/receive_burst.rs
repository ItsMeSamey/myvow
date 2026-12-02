//! Optional numeric tracing on the receive worker. Buffers move through a bounded mailbox.
#[cfg(feature = "audio-latency")]
mod tag_window;
#[cfg(feature = "audio-latency")]
pub use tag_window::ReceiveTimingWindow;
use crate::render_probe::{self, Frozen, PollObservation, PollScalars, Probe, RenderEvidence};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Mutex,
};
use std::time::{Duration, Instant};

const CAPACITY: usize = 512;
const POLL_CAPACITY: usize = 128;
const PRE_US: u64 = 400_000;
const POST_US: u64 = 400_000;
const INCIDENT_US: u64 = 1_000_000;
const COOLDOWN_US: u64 = 30_000_000;
const NONE: u64 = u64::MAX;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Poll,
    Accept,
    Late,
    Ignore,
    Original,
    Fec,
    PartialFec,
    Conceal,
    Invalid,
    Gap,
    OutputShortfall,
}

#[derive(Clone, Copy)]
pub(crate) enum ConcealCause {
    NoMatchingSuccessor,
    NoLbrr,
    AttemptedWithoutRepair,
}

#[derive(Clone, Copy)]
struct Entry {
    at: u64,
    slot: u64,
    deadline: u64,
    kind: Kind,
    slots: u8,
    next_slots: u8,
    conceal_cause: Option<ConcealCause>,
    signal: bool,
}

impl Entry {
    const EMPTY: Self = Self {
        at: 0,
        slot: NONE,
        deadline: NONE,
        kind: Kind::Poll,
        slots: 0,
        next_slots: 0,
        conceal_cause: None,
        signal: false,
    };

    fn pack(self, origin: u64, source: u64) -> Option<u64> {
        let at = self.at.checked_sub(origin)?;
        let slot = if self.slot == NONE {
            1023
        } else {
            let relative = self.slot.checked_sub(source)?;
            if relative > 512 {
                return None;
            }
            relative
        };
        let due = if self.deadline == NONE {
            2_097_151
        } else {
            let signed = i128::from(self.deadline) - i128::from(origin);
            if !(-1_000_000..=1_000_000).contains(&signed) {
                return None;
            }
            (signed + 1_000_000) as u64
        };
        if at > INCIDENT_US {
            return None;
        }
        Some(
            at | (self.kind as u64) << 20
                | slot << 24
                | u64::from(self.slots) << 34
                | u64::from(self.next_slots) << 36
                | due << 38,
        )
    }
}

#[derive(Clone)]
struct Buffer {
    events: [Entry; CAPACITY],
    count: u64,
    overwritten_at: Option<u64>,
    started: u64,
    trigger: Option<(u64, u64)>,
    previous: u64,
    polls: [Option<(u64, PollScalars)>; POLL_CAPACITY],
    poll_count: usize,
}

impl Buffer {
    fn new() -> Box<Self> {
        Box::new(Self {
            events: [Entry::EMPTY; CAPACITY],
            count: 0,
            overwritten_at: None,
            started: 0,
            trigger: None,
            previous: 0,
            polls: [None; POLL_CAPACITY],
            poll_count: 0,
        })
    }

    fn reset(&mut self, started: u64) {
        self.count = 0;
        self.overwritten_at = None;
        self.started = started;
        self.trigger = None;
        self.previous = started;
        self.poll_count = 0;
    }

    fn push(&mut self, entry: Entry, can_trigger: bool) -> bool {
        if entry.at < self.previous {
            self.reset(entry.at);
            return false;
        }
        self.previous = entry.at;
        let index = self.count as usize % CAPACITY;
        if self.count >= CAPACITY as u64 {
            self.overwritten_at = Some(self.events[index].at);
        }
        self.events[index] = entry;
        let triggered = can_trigger
            && self.trigger.is_none()
            && entry.at - self.started >= PRE_US
            && matches!(entry.kind, Kind::Late | Kind::Gap);
        if triggered {
            self.trigger = Some((entry.at, self.count));
        }
        self.count += 1;
        triggered
    }

    fn entries(&self) -> impl Iterator<Item = (u64, Entry)> + Clone + '_ {
        (self.count.saturating_sub(CAPACITY as u64)..self.count)
            .map(|ordinal| (ordinal, self.events[ordinal as usize % CAPACITY]))
    }

    // Bracket the callback with contiguous decoded signal. Silent packets,
    // end-of-source, repair and discontinuities cannot certify this window.
    fn continuous_source_at(&self, at: u64) -> bool {
        let mut previous = None;
        for (_, entry) in self.entries().filter(|(_, entry)| {
            matches!(
                entry.kind,
                Kind::Original | Kind::Fec | Kind::PartialFec | Kind::Conceal | Kind::Invalid
            )
        }) {
            if entry.at < at {
                previous = Some(entry);
                continue;
            }
            let Some(before) = previous else { return false };
            return entry.at > at
                && before.kind == Kind::Original
                && before.signal
                && entry.kind == Kind::Original
                && entry.signal
                && before.slot.checked_add(u64::from(before.slots)) == Some(entry.slot)
                && at - before.at <= render_probe::POST_US
                && entry.at - at <= render_probe::POST_US;
        }
        false
    }

    fn polls(&self) -> impl Iterator<Item = (u64, PollScalars)> + '_ {
        (self.poll_count.saturating_sub(POLL_CAPACITY)..self.poll_count)
            .filter_map(|index| self.polls[index % POLL_CAPACITY])
    }
}

/// Exact native playback cohort for one private recording authorization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReceiveBurstScope {
    pub route: u64,
    pub link_generation: u64,
    pub authorization_generation: u64,
}

/// Local process and session witnesses for an explicitly authorized playback cohort.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReceiveBurstAuthorization {
    pub process_start_ms: u64,
    pub process_start_ns: u64,
    pub audio_session: u64,
    pub expires_monotonic_ns: u64,
    pub scope: ReceiveBurstScope,
}

#[derive(Clone, Copy)]
struct Arm {
    authorization: ReceiveBurstAuthorization,
    until: Instant,
}

struct Ready {
    buffer: Box<Buffer>,
    generation: u64,
    route: u64,
    epoch: Instant,
    serial: u64,
    authorization: ReceiveBurstAuthorization,
    render: Option<Frozen>,
    output: Option<OutputTrigger>,
}

/// Decoder decisions within the exact retained parent archive window.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct ReceiveRepairSummary {
    pub no_matching_successor: u16,
    pub no_lbrr: u16,
    pub attempted_without_repair: u16,
    pub unknown: u16,
    pub partial: u16,
    pub full: u16,
}

impl ReceiveRepairSummary {
    fn observe(&mut self, entry: Entry) {
        match entry.kind {
            Kind::Fec => self.full += 1,
            Kind::PartialFec => self.partial += 1,
            Kind::Conceal => match entry.conceal_cause {
                Some(ConcealCause::NoMatchingSuccessor) => self.no_matching_successor += 1,
                Some(ConcealCause::NoLbrr) => self.no_lbrr += 1,
                Some(ConcealCause::AttemptedWithoutRepair) => self.attempted_without_repair += 1,
                None => self.unknown += 1,
            },
            _ => (),
        }
    }
}

/// Numeric archive input. Contains only trace-relative packet timing and local anchors.
pub struct ReceiveBurst {
    pub authorization: ReceiveBurstAuthorization,
    pub generation: u64,
    pub route: u64,
    pub serial: u64,
    pub trigger: Instant,
    pub trigger_index: usize,
    pub window_us: u64,
    pub words: Vec<u64>,
    pub repair: ReceiveRepairSummary,
    pub render: Option<RenderEvidence>,
}

#[derive(Clone, Copy)]
struct OutputTrigger {
    at: u64,
    ordinal: u64,
}

impl Ready {
    fn snapshot(&self, probe: &Probe) -> Option<ReceiveBurst> {
        let trigger = match self.output {
            Some(output) => output.at,
            None => self.buffer.trigger?.0,
        };
        let origin = trigger.checked_sub(PRE_US)?;
        if self.buffer.overwritten_at.is_some_and(|at| at >= origin) {
            return None;
        }
        let window_us = self.buffer.previous.checked_sub(origin)?;
        if window_us > INCIDENT_US {
            return None;
        }
        let selected = self
            .buffer
            .entries()
            .filter(|(_, entry)| entry.at >= origin);
        let first = selected.clone().next()?.0;
        let source = selected
            .clone()
            .filter_map(|(_, entry)| (entry.slot != NONE).then_some(entry.slot))
            .min()?;
        // Verify intake shape on the diagnostics worker before opening an archive.
        let mut widths = [(0, 0); 513];
        let mut words = Vec::with_capacity(CAPACITY);
        let mut repair = ReceiveRepairSummary::default();
        let mut render = self
            .render
            .and_then(|frozen| probe.snapshot_with_source(frozen, trigger, Some(source)));
        let mut polls = self.buffer.polls().peekable();
        let render_window = trigger.saturating_sub(render_probe::PRE_US)
            ..=trigger.saturating_add(render_probe::POST_US);
        for (id, entry) in selected {
            words.push(entry.pack(origin, source)?);
            repair.observe(entry);
            if let Some(render) = render.as_mut() {
                if entry.kind == Kind::Poll && render_window.contains(&entry.at) {
                    while polls.peek().is_some_and(|&(ordinal, _)| ordinal < id) {
                        polls.next();
                    }
                    match polls.next_if(|&(ordinal, _)| ordinal == id) {
                        Some((_, scalars)) if render.polls.len() < render_probe::MAX_ROWS => {
                            render.polls.push(PollObservation {
                                at_us: entry.at,
                                scalars,
                            })
                        }
                        Some(_) => render.poll_truncated += 1,
                        None => render.poll_missing += 1,
                    }
                }
            }
            if matches!(entry.kind, Kind::Accept | Kind::Late | Kind::Ignore) {
                let old = widths.get_mut(usize::try_from(entry.slot.checked_sub(source)?).ok()?)?;
                let current = (entry.slots, entry.next_slots);
                if *old != (0, 0) && *old != current {
                    return None;
                }
                *old = current;
            }
        }
        let mut end = 0;
        for (slot, (width, _)) in widths
            .into_iter()
            .enumerate()
            .filter(|(_, (width, _))| *width > 0)
        {
            if slot < end {
                return None;
            }
            end = slot + usize::from(width);
        }
        // Keep at most two distinct joins with unambiguous retained worker decisions.
        if let Some(evidence) = render.as_mut() {
            let mut accepted = [None; 2];
            for row in &mut evidence.rows {
                let Some(claim) = row.scalars.claim.take() else { continue };
                if accepted.contains(&Some(claim.slot)) || accepted[1].is_some()
                    || u64::from(claim.output_frame) >= row.scalars.delivered_frames { continue; }
                let Some(slot) = source.checked_add(u64::from(claim.slot)) else { continue };
                let mut decisions = self.buffer.entries().map(|(_, e)| e).filter(|e|
                    e.at >= origin && e.slot == slot && matches!(e.kind,
                        Kind::Original | Kind::Fec | Kind::PartialFec | Kind::Conceal | Kind::Invalid));
                let Some(decision) = decisions.next() else { continue };
                let wanted = match (claim.arrival, claim.decision) {
                    (1, 1) => Kind::Original, (2, 2) => Kind::Fec,
                    (4, 3) => Kind::Conceal, _ => continue,
                };
                if decision.kind != wanted || decisions.next().is_some() || decision.slots != 1
                    || decision.at > row.completed_us { continue; }
                if claim.arrival != 4 && !self.buffer.entries().any(|(_, e)|
                    e.slot == slot && e.slots == 1 && (origin..=decision.at).contains(&e.at)
                    && e.kind == Kind::Accept) { continue; }
                if let Some(next) = accepted.iter_mut().find(|item| item.is_none()) {
                    *next = Some(claim.slot);
                    row.scalars.claim = Some(claim);
                }
            }
        }
        let trigger_index = if let Some(output) = self.output {
            // This ring remains live for higher-priority network incidents.
            // An overwritten or truncated witness must never become a report.
            let witnessed = render.as_ref()?.rows.iter().any(|row| {
                row.ordinal == output.ordinal
                    && row.entered_us == output.at
                    && !row.scalars.initial_prime
                    && row.scalars.delivered_frames < row.requested_frames
            });
            if !witnessed || words.len() >= CAPACITY || self.buffer.started > origin
                || window_us < PRE_US + POST_US
            {
                return None;
            }
            let time_mask = (1_u64 << 20) - 1;
            let index = words.partition_point(|word| (word & time_mask) <= trigger - origin);
            let marker = Entry { at: trigger, kind: Kind::OutputShortfall, ..Entry::EMPTY };
            words.insert(index, marker.pack(origin, source)?);
            index
        } else {
            self.buffer.trigger?.1.checked_sub(first)? as usize
        };
        Some(ReceiveBurst {
            authorization: self.authorization,
            generation: self.generation,
            route: self.route,
            serial: self.serial,
            trigger: self.epoch.checked_add(Duration::from_micros(trigger))?,
            trigger_index,
            window_us,
            words,
            repair,
            render,
        })
    }
}

#[derive(Default)]
struct Mailbox {
    #[cfg(feature = "audio-latency")]
    tag_window: Option<tag_window::TagWindow>,
    route: u64,
    arm_id: u64,
    arm: Option<Arm>,
    free: [Option<Box<Buffer>>; 2],
    ready: Option<Ready>,
    serial: u64,
}

impl Mailbox {
    fn recycle(&mut self, buffer: Box<Buffer>) {
        if let Some(slot) = self.free.iter_mut().find(|slot| slot.is_none()) {
            *slot = Some(buffer);
        }
    }

    fn buffer(&mut self) -> Option<Box<Buffer>> {
        self.free.iter_mut().find_map(Option::take)
    }
}

pub(crate) struct Control {
    #[cfg(feature = "audio-latency")]
    tag_generation: AtomicU64,
    #[cfg(feature = "audio-latency")]
    tag_deadline_ns: AtomicU64,
    #[cfg(feature = "audio-latency")]
    tag_authorization_generation: AtomicU64,
    generation: AtomicU64,
    authorization_generation: AtomicU64,
    mailbox: Mutex<Mailbox>,
    omissions: AtomicU64,
    pub(crate) render: Probe,
}

impl Control {
    pub(crate) fn new(epoch: Instant) -> Self {
        Self {
            generation: AtomicU64::new(0),
            authorization_generation: AtomicU64::new(0),
            mailbox: Mutex::default(),
            #[cfg(feature = "audio-latency")]
            tag_generation: AtomicU64::new(0),
            #[cfg(feature = "audio-latency")]
            tag_deadline_ns: AtomicU64::new(0),
            #[cfg(feature = "audio-latency")]
            tag_authorization_generation: AtomicU64::new(0),
            omissions: AtomicU64::new(0),
            render: Probe::new(epoch),
        }
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub(crate) fn invalidate_scope(&self) {
        #[cfg(feature = "audio-latency")]
        self.tag_generation.store(0, Ordering::Release);
        self.authorization_generation.fetch_add(1, Ordering::AcqRel);
        let previous = self.generation.fetch_add(1, Ordering::AcqRel);
        self.render.retire(previous);
    }

    pub(crate) fn route(&self, route: u64, retire: bool) {
        let Ok(mut mailbox) = self.mailbox.lock() else {
            return;
        };
        if retire && mailbox.route != route {
            return;
        }
        let route = if retire { 0 } else { route };
        if mailbox.route != route {
            self.invalidate_scope();
            mailbox.route = route;
        }
    }

    pub(crate) fn scope(&self, link_generation: u64) -> Option<ReceiveBurstScope> {
        let mailbox = self.mailbox.try_lock().ok()?;
        (mailbox.route != 0 && link_generation != 0).then(|| ReceiveBurstScope {
            route: mailbox.route,
            link_generation,
            authorization_generation: self.authorization_generation.load(Ordering::Acquire),
        })
    }

    pub(crate) fn arm(
        &self,
        authorization: ReceiveBurstAuthorization,
        until: Option<Instant>,
    ) -> bool {
        self.arm_with_timing(authorization, until, false)
    }

    pub(crate) fn arm_with_timing(
        &self,
        authorization: ReceiveBurstAuthorization,
        until: Option<Instant>,
        owner_timing: bool,
    ) -> bool {
        #[cfg(not(feature = "audio-latency"))]
        let _ = owner_timing;
        let Ok(mut mailbox) = self.mailbox.lock() else {
            return false;
        };
        let Some(until) = until else {
            if mailbox
                .arm
                .is_some_and(|arm| arm.authorization == authorization)
            {
                mailbox.arm = None;
                #[cfg(feature = "audio-latency")]
                {
                    mailbox.tag_window = None;
                }
                // Clearing a retired cohort must preserve an unrelated fresh receipt.
                if authorization.scope.authorization_generation
                    == self.authorization_generation.load(Ordering::Acquire)
                {
                    self.invalidate_scope();
                }
            }
            return false;
        };
        if until <= Instant::now() {
            return false;
        }
        let current = self.authorization_generation.load(Ordering::Acquire);
        if authorization.scope.authorization_generation != current
            || mailbox.route == 0
            || authorization.scope.route != mailbox.route
        {
            return false;
        }
        if let Some(arm) = mailbox
            .arm
            .filter(|arm| arm.authorization.scope.authorization_generation == current)
        {
            return arm.authorization == authorization && Instant::now() < arm.until;
        }
        // Allocate only on the diagnostics worker after checking the explicit scope.
        if mailbox.arm_id == 0 {
            mailbox.free = [Some(Buffer::new()), Some(Buffer::new())];
        }
        if let Some(ready) = mailbox.ready.take() {
            mailbox.recycle(ready.buffer);
            self.omit();
        }
        mailbox.arm_id += 1;
        mailbox.arm = Some(Arm {
            authorization,
            until,
        });
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        #[cfg(feature = "audio-latency")]
        {
            // Ownership is fixed on creation. Repeated polls of a marker-only
            // arm returned above; even an equal tuple cannot upgrade that arm.
            self.tag_authorization_generation
                .store(current, Ordering::Release);
            mailbox.tag_window = owner_timing.then(tag_window::TagWindow::new);
            self.tag_deadline_ns
                .store(authorization.expires_monotonic_ns, Ordering::Release);
            self.tag_generation
                .store(if owner_timing { generation } else { 0 }, Ordering::Release);
        }
        self.render.arm(generation, mailbox.route, until);
        true
    }

    /// Return the new authorization generation only if this request retired the live arm.
    /// Capture and link invalidations may advance authorization without taking the mailbox.
    pub(crate) fn retire(
        &self,
        authorization: ReceiveBurstAuthorization,
        generation: u64,
    ) -> Option<u64> {
        let mut mailbox = self.mailbox.lock().ok()?;
        let arm = mailbox.arm?;
        if arm.authorization != authorization
            || !self.current_at(&mailbox, generation, Instant::now())
        {
            return None;
        }
        let expected = authorization.scope.authorization_generation;
        let next = expected.checked_add(1)?;
        self.authorization_generation
            .compare_exchange(expected, next, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        mailbox.arm = None;
        #[cfg(feature = "audio-latency")]
        {
            self.tag_generation.store(0, Ordering::Release);
            mailbox.tag_window = None;
        }
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.render.retire(generation);
        (Instant::now() < arm.until).then_some(next)
    }

    fn current_at(&self, mailbox: &Mailbox, generation: u64, now: Instant) -> bool {
        generation == self.generation.load(Ordering::Acquire)
            && mailbox.arm.is_some_and(|arm| {
                arm.authorization.scope.authorization_generation
                    == self.authorization_generation.load(Ordering::Acquire)
                    && arm.authorization.scope.route == mailbox.route
                    && now < arm.until
            })
    }

    pub(crate) fn current(&self, generation: u64) -> bool {
        self.mailbox
            .try_lock()
            .is_ok_and(|mailbox| self.current_at(&mailbox, generation, Instant::now()))
    }

    pub(crate) fn take(&self) -> Option<ReceiveBurst> {
        let ready = {
            let mut mailbox = self.mailbox.try_lock().ok()?;
            let ready = mailbox.ready.take()?;
            if !self.current_at(&mailbox, ready.generation, Instant::now()) {
                self.omit();
                mailbox.recycle(ready.buffer);
                return None;
            }
            ready
        };
        let burst = ready.snapshot(&self.render);
        self.mailbox.lock().ok()?.recycle(ready.buffer);
        let burst = burst.filter(|burst| self.current(burst.generation));
        if burst.is_none() {
            self.omit();
        }
        burst
    }

    fn omit(&self) {
        self.omissions.fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
impl Default for Control {
    fn default() -> Self {
        Self::new(Instant::now())
    }
}

/// An observer captures this scope before decoding. Publication must still
/// belong to that authorization when the decoded block becomes readable.
#[derive(Clone, Copy)]
pub(crate) struct PublicationScope {
    generation: u64,
    route: u64,
    authorization_generation: u64,
    until: Instant,
}

impl PublicationScope {
    pub(crate) fn live(&self, control: &Control, now: Instant) -> bool {
        now < self.until
            && control.generation() == self.generation
            && control.authorization_generation.load(Ordering::Acquire)
                == self.authorization_generation
            && control.render.is_sampling(self.generation, self.route)
    }

    pub(crate) fn identity(&self) -> (u64, u64) {
        (self.generation, self.route)
    }
}

#[derive(Default)]
pub(crate) struct Observer {
    generation: Option<u64>,
    authorization_generation: u64,
    arm_id: u64,
    output_trigger: Option<OutputTrigger>,
    output_attempted: bool,
    attempts: u8,
    next_attempt: u64,
    route: u64,
    epoch: Option<Instant>,
    until: Option<Instant>,
    buffer: Option<Box<Buffer>>,
    collecting: bool,
}

impl Observer {
    pub(crate) fn publication_scope(
        &self,
        control: &Control,
        now: Instant,
    ) -> Option<PublicationScope> {
        if !self.collecting {
            return None;
        }
        let scope = PublicationScope {
            generation: self.generation?,
            route: self.route,
            authorization_generation: self.authorization_generation,
            until: self.until?,
        };
        scope.live(control, now).then_some(scope)
    }

    fn offset(&self, now: Instant) -> Option<u64> {
        Some(
            now.checked_duration_since(self.epoch?)?
                .as_micros()
                .try_into()
                .ok()?,
        )
    }

    pub(crate) fn begin(
        &mut self,
        control: &Control,
        epoch: Instant,
        now: Instant,
        active: bool,
    ) -> Option<u64> {
        self.collecting = false;
        let requested = control.generation();
        if self.generation != Some(requested) {
            self.output_trigger = None;
            if let Some(buffer) = &mut self.buffer {
                if buffer.trigger.is_some() {
                    control.omit();
                }
                buffer.reset(0);
            }
            let Ok(mut mailbox) = control.mailbox.try_lock() else {
                return None;
            };
            let generation = control.generation.load(Ordering::Acquire);
            self.generation = Some(generation);
            self.route = mailbox.route;
            self.epoch = Some(epoch);
            let arm = mailbox
                .arm
                .filter(|_| control.current_at(&mailbox, generation, now));
            self.authorization_generation =
                arm.map_or(0, |arm| arm.authorization.scope.authorization_generation);
            self.until = arm.map(|arm| arm.until);
            if self.arm_id != mailbox.arm_id {
                self.arm_id = mailbox.arm_id;
                self.attempts = 0;
                self.output_attempted = false;
                self.next_attempt = 0;
            }
            if self.until.is_some() && self.buffer.is_none() {
                self.buffer = mailbox.buffer();
            }
            if let Some(buffer) = &mut self.buffer {
                buffer.reset(now.saturating_duration_since(epoch).as_micros() as u64);
            }
        }
        if !self.until.is_some_and(|until| now < until)
            || self.buffer.is_none()
            || control.authorization_generation.load(Ordering::Acquire)
                != self.authorization_generation
        {
            return None;
        }
        let pending = self.output_trigger.is_some()
            || self.buffer.as_ref().is_some_and(|buffer| buffer.trigger.is_some());
        if !pending
            && (self.attempts >= 6
                || self
                    .offset(now)
                    .is_some_and(|at| at.saturating_add(PRE_US) < self.next_attempt))
        {
            return None;
        }
        self.collecting = true;
        if !active && !pending {
            return None;
        }
        let ordinal = self.buffer.as_ref()?.count;
        self.marker(now, Kind::Poll);
        self.buffer
            .as_ref()
            .filter(|buffer| buffer.count > ordinal)
            .map(|_| ordinal)
    }

    pub(crate) fn before_intake(&mut self, control: &Control) {
        if self.collecting
            && control.authorization_generation.load(Ordering::Acquire)
                != self.authorization_generation
        {
            self.collecting = false;
        }
    }

    pub(crate) fn observe_poll(
        &mut self,
        control: &Control,
        now: Instant,
        ordinal: u64,
        read: impl FnOnce() -> PollScalars,
    ) {
        let Some(generation) = self.generation else {
            return;
        };
        if !self.collecting || !control.render.is_sampling(generation, self.route) {
            return;
        }
        let Some(until_us) = self.until.and_then(|until| self.offset(until)) else {
            return;
        };
        let Some(at) = self.offset(now) else {
            return;
        };
        let Some(buffer) = self.buffer.as_mut() else {
            return;
        };
        if buffer
            .trigger
            .is_some_and(|(trigger, _)| at > trigger.saturating_add(render_probe::POST_US))
        {
            return;
        }
        let entry = buffer.events[ordinal as usize % CAPACITY];
        if entry.kind != Kind::Poll || entry.at != at {
            return;
        }
        let scalars = read();
        if scalars.observed_us >= until_us || !control.render.is_sampling(generation, self.route) {
            return;
        }
        buffer.polls[buffer.poll_count % POLL_CAPACITY] = Some((ordinal, scalars));
        buffer.poll_count += 1;
    }

    fn push(&mut self, now: Instant, entry: Entry) {
        self.push_with_cause(now, entry, || None);
    }

    fn push_with_cause(
        &mut self,
        now: Instant,
        mut entry: Entry,
        cause: impl FnOnce() -> Option<ConcealCause>,
    ) {
        if !self.collecting || !self.until.is_some_and(|until| now < until) {
            return;
        }
        let Some(at) = self.offset(now) else {
            return;
        };
        let Some(buffer) = &mut self.buffer else {
            return;
        };
        entry.at = at;
        if entry.kind == Kind::Conceal {
            entry.conceal_cause = cause();
        }
        if buffer.push(entry, self.attempts < 6 && at >= self.next_attempt) {
            self.attempts += 1;
            self.next_attempt = at.saturating_add(COOLDOWN_US);
        }
    }

    fn marker(&mut self, now: Instant, kind: Kind) {
        self.push(
            now,
            Entry {
                kind,
                ..Entry::EMPTY
            },
        );
    }

    pub(crate) fn arrival(
        &mut self,
        now: Instant,
        slot: u64,
        slots: u8,
        next_slots: u8,
        kind: Kind,
        gap: bool,
    ) {
        self.push(
            now,
            Entry {
                slot,
                slots,
                next_slots,
                kind,
                ..Entry::EMPTY
            },
        );
        if gap {
            self.marker(now, Kind::Gap);
        }
    }

    pub(crate) fn decision(
        &mut self,
        now: Instant,
        deadline: Instant,
        slot: u64,
        widths: (u8, u8),
        kind: Kind,
        signal: bool,
        cause: impl FnOnce() -> Option<ConcealCause>,
    ) {
        if !self.collecting {
            return;
        }
        let Some(deadline) = self.offset(deadline) else {
            return;
        };
        self.push_with_cause(
            now,
            Entry {
                slot,
                deadline,
                kind,
                signal,
                slots: widths.0,
                next_slots: widths.1,
                ..Entry::EMPTY
            },
            cause,
        );
    }

    pub(crate) fn finish(&mut self, now: Instant, gap: bool, control: &Control) {
        if !self.collecting {
            return;
        }
        if gap {
            self.marker(now, Kind::Gap);
        }
        let Some(at) = self.offset(now) else {
            return;
        };
        let Some(buffer) = &self.buffer else { return };
        if buffer.trigger.is_some() {
            self.output_trigger = None;
        } else if self.output_trigger.is_none() && !self.output_attempted && self.attempts < 6 {
            let Some(generation) = self.generation else { return };
            if let Some(row) = control.render.take_shortfall(generation, self.route).filter(|row| {
                row.entered_us >= buffer.started.saturating_add(PRE_US)
                    && row.entered_us >= self.next_attempt
            }) {
                self.output_trigger = Some(OutputTrigger { at: row.entered_us, ordinal: row.ordinal });
            }
        }
        let output = self.output_trigger;
        let Some(trigger) = buffer.trigger.map(|(at, _)| at).or_else(|| output.map(|o| o.at)) else {
            return;
        };
        if at.saturating_sub(trigger) < POST_US {
            return;
        }
        if output.is_some() {
            self.output_trigger = None;
            if !buffer.continuous_source_at(trigger) {
                return;
            }
            // At most one supplemental attempt, within the six-attempt cap.
            // Do not start the network cooldown for a local output observation.
            self.output_attempted = true;
            self.attempts += 1;
        }
        // The receiver never waits for a buffer or for the diagnostic worker.
        let published = control.mailbox.try_lock().is_ok_and(|mut mailbox| {
            let (Some(generation), Some(epoch)) = (self.generation, self.epoch) else {
                return false;
            };
            if !control.current_at(&mailbox, generation, now)
                || mailbox.route != self.route
            {
                return false;
            }
            let Some(Arm { authorization, .. }) = mailbox.arm else {
                return false;
            };
            if mailbox.ready.is_some() {
                // A network incident supersedes an uncollected output-only report.
                let Some(old) = mailbox.ready.take_if(|r| output.is_none() && r.output.is_some()) else {
                    return false;
                };
                mailbox.recycle(old.buffer);
                control.omit();
            }
            let Some(mut spare) = mailbox.buffer() else { return false };
            let (buffer, render) = if output.is_some() {
                // Keep the rolling history for an immediately following network
                // incident. Both buffers were allocated on the opt-in thread.
                spare.as_mut().clone_from(self.buffer.as_deref().unwrap());
                (spare, Some(control.render.bookmark(generation)))
            } else {
                spare.reset(at);
                (self.buffer.replace(spare).unwrap(), control.render.freeze(generation))
            };
            mailbox.serial += 1;
            mailbox.ready = Some(Ready {
                buffer,
                generation,
                route: self.route,
                epoch,
                serial: mailbox.serial,
                authorization,
                render,
                output,
            });
            true
        });
        if !published {
            control.omit();
            if let Some(buffer) = self.buffer.as_mut().filter(|_| output.is_none()) {
                buffer.reset(at);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn authorization(control: &Control, link: u64) -> ReceiveBurstAuthorization {
        ReceiveBurstAuthorization {
            process_start_ms: 12,
            process_start_ns: 10_000_000,
            audio_session: 3,
            expires_monotonic_ns: 300_000_000_000,
            scope: control.scope(link).unwrap(),
        }
    }

    fn until() -> Option<Instant> {
        Some(Instant::now() + Duration::from_secs(600))
    }

    fn observe(control: &Control, observer: &mut Observer, start: Instant, at: u64, gap: bool) {
        let now = start + Duration::from_micros(at);
        observer.begin(control, start, now, true);
        observer.finish(now, gap, control);
    }

    fn incident(control: &Control, observer: &mut Observer, start: Instant, at: u64) {
        observe(control, observer, start, at, false);
        let now = start + Duration::from_micros(at + 9_000);
        observer.arrival(now, 80, 2, 2, Kind::Late, false);
        observe(control, observer, start, at + 409_000, false);
    }

    #[cfg(feature = "audio-latency")]
    #[test]
    fn timing_grant_requires_original_owner_and_its_exact_scope() {
        let control = Control::default();
        control.route(17, false);
        let active = |control: &Control| {
            let mut auth = authorization(control, 1);
            auth.expires_monotonic_ns = crate::latency::monotonic_ns() + 60_000_000_000;
            auth
        };
        let auth = active(&control);
        assert!(control.arm(auth, until()));
        assert!(control.arm_with_timing(auth, until(), true));
        assert!(control.tag_window_generation().is_none());
        assert!(control.timing_window(auth, (0, 0, (0, 0)), false).is_none());
        control.arm(auth, None);

        let owner = active(&control);
        assert!(control.arm_with_timing(owner, until(), true));
        let id = control.tag_window_generation().unwrap();
        let scope = (5, 18, (3, 7));
        let status = control.timing_window(owner, scope, false).unwrap();
        assert_eq!((status.generation, status.joined_count), (id, 0));
        assert!(control.timing_window(auth, scope, false).is_none());
        assert!(control.timing_window(owner, scope, true).is_none());
        control.route(19, false);
        assert!(control.tag_window_generation().is_none());
        assert!(control.timing_window(owner, scope, false).is_none());
        assert!(control.retire(owner, id).is_none());
        let next = active(&control);
        assert!(control.arm_with_timing(next, until(), true));
        let new_id = control.tag_window_generation().unwrap();
        assert_ne!(new_id, id);
        control.arm(owner, None);
        assert_eq!(control.tag_window_generation(), Some(new_id));
        assert!(control.retire(next, new_id).is_some());
        assert!(control.tag_window_generation().is_none());

        let concurrent = active(&control);
        assert!(control.arm_with_timing(concurrent, until(), true));
        assert!(control.tag_window_generation().is_some());
        // An invalidation may advance authorization before receiver generation,
        // while an arm is still publishing its token on another worker.
        control
            .authorization_generation
            .fetch_add(1, Ordering::AcqRel);
        assert!(control.tag_window_generation().is_none());
        assert!(control.timing_window(concurrent, scope, false).is_none());
    }

    #[cfg(feature = "audio-latency")]
    #[test]
    fn ready_incident_wins_over_manual_healthy_window_and_expiry_revokes_it() {
        use crate::latency::{CaptureTiming, LocatedTag, LatencyBounds};
        let start = Instant::now();
        let control = Control::default();
        control.route(14, false);
        let mut auth = authorization(&control, 1);
        auth.expires_monotonic_ns = crate::latency::monotonic_ns() + 60_000_000_000;
        assert!(control.arm_with_timing(auth, until(), true));
        let generation = control.tag_window_generation().unwrap();
        for i in 1..=2 {
            let stamp = crate::latency::monotonic_ns() - (3 - i) * 1_000_000;
            let tag = LocatedTag {
                cursor: 2 * i as usize,
                commitment: Some(crate::latency::PresentationCommitment::for_test()),
                epoch: 0,
                route_epoch: 3,
                timing: CaptureTiming {
                    time_ns: i * 1_000_000,
                    uncertainty_ns: 10,
                },
            };
            control.tag_enqueued(generation, tag, stamp, stamp + 10, 9);
            control.record_qualified_stage(
                generation,
                tag,
                stamp + 50_000,
                20,
                LatencyBounds {
                    lower_ns: 65_000,
                    upper_ns: 75_000,
                },
                (4, 9),
            );
        }
        let scope = (0, 3, (4, 9));
        assert_eq!(
            control.timing_window(auth, scope, true).unwrap().rows.len(),
            2
        );
        let mut observer = Observer::default();
        observe(&control, &mut observer, start, 0, false);
        incident(&control, &mut observer, start, 1_000_000);
        assert!(control.mailbox.lock().unwrap().ready.is_some());
        assert!(control.timing_window(auth, scope, true).is_none());
        assert!(control.take().is_some());
        control.mailbox.lock().unwrap().arm.as_mut().unwrap().until = Instant::now();
        assert!(control.timing_window(auth, scope, false).is_none());
        assert!(control.retire(auth, generation).is_none());
    }

    #[test]
    fn decoder_publication_scope_expires_and_cannot_cross_consent_or_route() {
        let now = Instant::now();
        let expiry = now + Duration::from_secs(30);
        let control = Control::new(now);
        let mut observer = Observer::default();
        control.route(10, false);
        observer.begin(&control, now, now, true);
        assert!(observer.publication_scope(&control, now).is_none());
        assert!(control.arm(authorization(&control, 1), Some(expiry)));
        observer.begin(&control, now, now, true);
        let first = observer.publication_scope(&control, now).unwrap();
        assert!(first.live(&control, now));
        assert!(!first.live(&control, expiry));
        control.invalidate_scope();
        assert!(!first.live(&control, now));
        assert!(control.arm(authorization(&control, 1), Some(expiry)));
        assert!(observer.publication_scope(&control, now).is_none());
        observer.begin(&control, now, now, true);
        let second = observer.publication_scope(&control, now).unwrap();
        assert!(second.live(&control, now));
        assert_ne!(second.identity(), first.identity());
        control.route(11, false);
        assert!(!second.live(&control, now));
    }

    #[test]
    fn disarmed_or_unrouted_does_not_record() {
        let control = Control::default();
        let start = Instant::now();
        let mut observe_audio = Observer::default();
        observe(&control, &mut observe_audio, start, 0, false);
        assert!(observe_audio.buffer.is_none());
        assert!(control.scope(1).is_none());
        observe(&control, &mut observe_audio, start, 500_000, false);
        assert!(observe_audio.buffer.is_none());
        control.route(5, false);
        observe(&control, &mut observe_audio, start, 800_000, false);
        assert!(observe_audio.buffer.is_none());
        assert!(control.arm(authorization(&control, 1), until()));
        observe(&control, &mut observe_audio, start, 900_000, false);
        assert!(observe_audio.buffer.is_some());
    }

    #[test]
    fn transfers_once_and_drops_raw_source_origin() {
        let control = Control::default();
        control.route(10, false);
        assert!(control.arm(authorization(&control, 1), until()));
        let start = Instant::now();
        let mut observer = Observer::default();
        observe(&control, &mut observer, start, 0, false);
        incident(&control, &mut observer, start, 500_000);
        let burst = control.take().unwrap();
        assert_eq!(burst.route, 10);
        assert!(control.current(burst.generation));
        assert_eq!(burst.words.len(), 3);
        assert_eq!(burst.trigger_index, 1);
        assert_eq!((burst.words[1] >> 24) & 1023, 0);
        assert_eq!((burst.words[1] >> 20) & 15, Kind::Late as u64);
        assert_eq!(burst.window_us, 800_000);
        assert!(control.take().is_none());
    }

    #[test]
    fn repair_summary_covers_only_retained_decisions_and_skips_inactive_work() {
        let start = Instant::now();
        let expiry = start + Duration::from_secs(2);
        let control = Control::new(start);
        let mut observer = Observer::default();
        observer.decision(start, start, 0, (1, 1), Kind::Conceal, false, || {
            panic!("unarmed decision classified repair")
        });
        control.route(10, false);
        assert!(control.arm(authorization(&control, 1), Some(expiry)));
        observe(&control, &mut observer, start, 0, false);
        observer.decision(start, start, 70, (1, 1), Kind::Conceal, false, || None);
        let trigger = start + Duration::from_micros(500_000);
        observer.arrival(trigger, 80, 1, 1, Kind::Late, false);
        for (index, cause) in [
            Some(ConcealCause::NoMatchingSuccessor),
            Some(ConcealCause::NoLbrr),
            Some(ConcealCause::AttemptedWithoutRepair),
            None,
        ]
        .into_iter()
        .enumerate()
        {
            observer.decision(
                trigger,
                trigger,
                81 + index as u64,
                (1, 1),
                Kind::Conceal,
                false,
                || cause,
            );
        }
        for (slot, kind) in [(85, Kind::Fec), (86, Kind::PartialFec)] {
            observer.decision(trigger, trigger, slot, (1, 1), kind, false, || {
                panic!("non-concealment reason queried")
            });
        }
        observe(&control, &mut observer, start, 900_000, false);
        let burst = control.take().unwrap();
        assert_eq!(
            burst.repair,
            ReceiveRepairSummary {
                no_matching_successor: 1,
                no_lbrr: 1,
                attempted_without_repair: 1,
                unknown: 1,
                partial: 1,
                full: 1,
            }
        );
        assert!(burst.words.iter().all(|word| word >> 59 == 0));
        observer.decision(expiry, expiry, 87, (1, 1), Kind::Conceal, false, || {
            panic!("expired decision classified repair")
        });
    }

    #[test]
    fn poll_companion_preserves_ties_and_accounts_for_omitted_coverage() {
        let epoch = Instant::now();
        let control = Control::new(epoch);
        control.route(10, false);
        assert!(control.arm(
            authorization(&control, 1),
            Some(epoch + Duration::from_secs(2))
        ));
        let mut observer = Observer::default();
        let trigger = epoch + Duration::from_micros(500_000);
        assert!(observer.begin(&control, epoch, epoch, false).is_none());
        assert!(observer.begin(&control, epoch, trigger, false).is_none());
        let record = |observer: &mut Observer, at: u64, read_after: u64| {
            let now = epoch + Duration::from_micros(at);
            let ordinal = observer.begin(&control, epoch, now, true).unwrap();
            observer.observe_poll(&control, now, ordinal, || PollScalars {
                observed_us: at + 1,
                read_before: read_after,
                write: 10_000,
                read_after,
                floor: 0,
                consuming: false,
                recovery_frames: 0,
            });
        };
        record(&mut observer, 500_000, 100);
        record(&mut observer, 500_000, 200);
        observer.arrival(trigger, 80, 2, 2, Kind::Late, false);
        let omitted = epoch + Duration::from_micros(510_000);
        assert!(observer.begin(&control, epoch, omitted, true).is_some());
        record(&mut observer, 560_001, 300);
        observe(&control, &mut observer, epoch, 900_000, false);
        let burst = control.take().unwrap();
        let report = burst.render.unwrap();
        assert_eq!(report.poll_missing, 1);
        assert_eq!(report.poll_truncated, 0);
        assert_eq!(report.polls.len(), 2);
        assert_eq!(report.polls[0].at_us, report.polls[1].at_us);
        assert_eq!(report.polls[0].scalars.read_after, 100);
        assert_eq!(report.polls[1].scalars.read_after, 200);
    }

    #[test]
    fn route_reset_invalidates_old_archive_and_in_flight_incident() {
        let control = Control::default();
        control.route(10, false);
        assert!(control.arm(authorization(&control, 1), until()));
        let start = Instant::now();
        let mut observer = Observer::default();
        observe(&control, &mut observer, start, 0, false);
        incident(&control, &mut observer, start, 500_000);
        let generation = observer.generation.unwrap();
        control.route(11, false);
        control.route(10, true); // Stale worker closure cannot retire the replacement.
        assert!(!control.current(generation));
        assert!(control.take().is_none());
        assert_eq!(control.mailbox.lock().unwrap().route, 11);
        observe(&control, &mut observer, start, 1_000_000, false);
        observe(&control, &mut observer, start, 1_500_000, true);
        assert!(observer.buffer.as_ref().unwrap().trigger.is_none());
    }

    #[test]
    fn scope_change_disarms_even_with_same_route_and_link() {
        let control = Control::default();
        control.route(10, false);
        let old = authorization(&control, 4);
        assert!(control.arm(old, until()));
        let start = Instant::now();
        let mut observer = Observer::default();
        observe(&control, &mut observer, start, 0, false);
        incident(&control, &mut observer, start, 500_000);
        control.invalidate_scope(); // Same route and peer can toggle local capture.
        control.invalidate_scope();
        assert!(!control.arm(old, until()));
        assert!(control.take().is_none());
        incident(&control, &mut observer, start, 31_000_000);
        assert!(control.take().is_none());

        let renewed = authorization(&control, 4);
        assert_ne!(old, renewed);
        assert!(control.arm(renewed, until()));
        // A queued disarm of the old window does not revoke the newly authorized one.
        control.arm(old, None);
        observe(&control, &mut observer, start, 32_000_000, false);
        incident(&control, &mut observer, start, 32_500_000);
        assert_eq!(control.take().unwrap().authorization, renewed);
    }

    #[test]
    fn completed_receive_diagnostic_can_be_retired_only_by_its_owner() {
        let control = Control::default();
        control.route(10, false);
        let own = authorization(&control, 1);
        assert!(control.arm(own, until()));
        let generation = control.generation();
        // A completed incident may already have stopped render-probe sampling.
        assert!(control.render.freeze(generation).is_some());
        let other = ReceiveBurstAuthorization {
            audio_session: own.audio_session + 1,
            ..own
        };
        assert_eq!(control.retire(other, generation), None);
        assert_eq!(control.retire(own, generation + 1), None);
        let next = own.scope.authorization_generation + 1;
        assert_eq!(control.retire(own, generation), Some(next));
        assert_eq!(control.scope(1).unwrap().authorization_generation, next);
        assert!(!control.current(generation));
        assert_eq!(control.retire(own, generation), None);
    }

    #[test]
    fn diagnostic_stop_rejects_expiry_prior_revocation_and_replacement() {
        let control = Control::default();
        control.route(8, false);
        let expired = authorization(&control, 1);
        assert!(control.arm(expired, until()));
        let generation = control.generation();
        control.mailbox.lock().unwrap().arm.as_mut().unwrap().until = Instant::now();
        assert_eq!(control.retire(expired, generation), None);
        control.arm(expired, None);

        let old = authorization(&control, 1);
        assert!(control.arm(old, until()));
        let old_generation = control.generation();
        control.invalidate_scope();
        assert_eq!(control.retire(old, old_generation), None);
        let intermediate = authorization(&control, 1);
        assert!(control.arm(intermediate, until()));
        let intermediate_generation = control.generation();
        control.route(9, false);
        let fresh = authorization(&control, 1);
        assert!(control.arm(fresh, until()));
        let fresh_generation = control.generation();
        assert_eq!(control.retire(intermediate, intermediate_generation), None);
        assert!(control.current(fresh_generation));
        control.arm(fresh, None);
        assert_eq!(control.retire(fresh, fresh_generation), None);
    }

    #[test]
    fn racing_diagnostic_stops_attest_exactly_one_winner() {
        let control = Control::default();
        control.route(11, false);
        let auth = authorization(&control, 1);
        assert!(control.arm(auth, until()));
        let generation = control.generation();
        let gate = std::sync::Barrier::new(2);
        let stop = || {
            gate.wait();
            control.retire(auth, generation)
        };
        let (first, second) = std::thread::scope(|threads| {
            let worker = threads.spawn(stop);
            (stop(), worker.join().unwrap())
        });
        let next = auth.scope.authorization_generation + 1;
        assert_eq!(
            first.into_iter().chain(second).collect::<Vec<_>>(),
            vec![next]
        );
        assert_eq!(control.scope(1).unwrap().authorization_generation, next);

        let next_arm = authorization(&control, 1);
        assert!(control.arm(next_arm, until()));
        let generation = control.generation();
        let receipt = std::thread::scope(|threads| {
            threads.spawn(|| {
                gate.wait();
                control.invalidate_scope();
            });
            gate.wait();
            control.retire(next_arm, generation)
        });
        let final_generation = control.scope(1).unwrap().authorization_generation;
        if let Some(value) = receipt {
            assert_eq!(value, next + 1);
            assert_eq!(final_generation, value + 1);
        } else {
            assert_eq!(final_generation, next + 1);
        }
    }

    #[test]
    fn different_process_and_session_cannot_extend_or_retire_arm() {
        let control = Control::default();
        control.route(10, false);
        let original = authorization(&control, 1);
        assert!(control.arm(original, until()));
        let other = ReceiveBurstAuthorization {
            process_start_ns: original.process_start_ns + 1,
            audio_session: original.audio_session + 1,
            ..original
        };
        assert!(!control.arm(other, until()));
        control.arm(other, None);
        assert!(control.arm(original, until()));
        control.mailbox.lock().unwrap().arm.as_mut().unwrap().until = Instant::now();
        assert!(!control.arm(original, until()));
        control.arm(original, None);
        assert!(!control.arm(original, until()));
        assert!(control.arm(authorization(&control, 1), until()));
    }

    #[test]
    fn late_admission_cannot_extend_expiry_and_in_flight_intake_cannot_append_past_it() {
        let control = Control::default();
        control.route(9, false);
        let auth = authorization(&control, 2);
        let start = Instant::now();
        assert!(!control.arm(auth, Some(start - Duration::from_millis(1))));
        assert!(control
            .mailbox
            .lock()
            .unwrap()
            .free
            .iter()
            .all(Option::is_none));
        let deadline = start + Duration::from_secs(1);
        assert!(control.arm(auth, Some(deadline)));
        assert!(control.arm(auth, until()));
        assert_eq!(control.mailbox.lock().unwrap().arm.unwrap().until, deadline);

        let mut observer = Observer::default();
        observe(&control, &mut observer, start, 0, false);
        let count = observer.buffer.as_ref().unwrap().count;
        observer.arrival(deadline, 100, 2, 2, Kind::Late, false);
        assert_eq!(observer.buffer.as_ref().unwrap().count, count);
        control.invalidate_scope();
        observer.before_intake(&control);
        observer.arrival(
            start + Duration::from_millis(600),
            100,
            2,
            2,
            Kind::Late,
            false,
        );
        assert_eq!(observer.buffer.as_ref().unwrap().count, count);
    }

    #[test]
    fn incident_rate_limit_ends_after_six_attempts() {
        let control = Control::default();
        control.route(1, false);
        assert!(control.arm(authorization(&control, 1), until()));
        let start = Instant::now();
        let mut observer = Observer::default();
        observe(&control, &mut observer, start, 0, false);
        for index in 0..6 {
            let at = 500_000 + index * COOLDOWN_US;
            incident(&control, &mut observer, start, at);
            assert!(control.take().is_some());
            incident(&control, &mut observer, start, at + 600_000);
            assert!(control.take().is_none());
        }
        incident(&control, &mut observer, start, 500_000 + 6 * COOLDOWN_US);
        assert!(control.take().is_none());
        assert_eq!(observer.attempts, 6);
    }
}
