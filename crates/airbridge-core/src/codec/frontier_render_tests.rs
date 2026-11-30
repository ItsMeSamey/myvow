use super::*;
use crate::playout::{Playout, BUFFER_SAMPLES};
use crate::ring::SampleRing;
use crate::PLAYOUT_TARGET_FRAMES;

const CALLBACK: usize = FRAME_SAMPLES / CHANNELS;

fn poll_with(rx: &mut Playback, at: Instant, capacity: OutputCapacity) -> Option<(Vec<i16>, bool)> {
    let mut publication = None;
    rx.drain_to_output(
        at,
        || ((), capacity),
        |_, _, _| 0,
        |(), pcm, concealed, _, _, _| {
            assert!(publication.replace((pcm.to_vec(), concealed)).is_none());
        },
    );
    publication
}

struct Device {
    playout: Playout,
    queue: SampleRing,
}

impl Device {
    fn running() -> Self {
        let device = Self {
            playout: Playout::new(),
            queue: SampleRing::new(BUFFER_SAMPLES),
        };
        let previous = vec![1800; 3 * FRAME_SAMPLES];
        assert_eq!(device.queue.push(&previous), previous.len());
        device.pull();
        assert_eq!(device.playout.device_callback_frames(), CALLBACK);
        assert_eq!(device.playout.playing_route(), Some(0));
        assert!(device.queue.len().abs_diff(2 * FRAME_SAMPLES) <= 2 * CHANNELS);
        device
    }

    fn capacity(&self) -> OutputCapacity {
        OutputCapacity {
            playing_route: self.playout.playing_route(),
            callback_frames: self.playout.device_callback_frames(),
            stable_callback: self.playout.stable_callback(),
            ..crate::output_capacity(&self.queue, 0)
        }
    }

    fn pull(&self) -> [i16; FRAME_SAMPLES] {
        let mut pcm = [0; FRAME_SAMPLES];
        let generation = self.playout.device_generation();
        let result = self
            .playout
            .render(&self.queue, &mut pcm, PLAYOUT_TARGET_FRAMES);
        self.playout
            .finish_device_buffer(&mut pcm, &result, generation);
        assert_eq!(result.samples, pcm.len());
        assert!(!result.underrun);
        pcm
    }
}

#[test]
fn original_arriving_before_the_next_device_callback_reaches_the_speaker_once() {
    let start = Instant::now();
    let units = encoded_units(1, 5);
    let mut actual = warm(start, &units, false, 20);
    let mut reference = warm(start, &units, false, 20);
    let device = Device::running();
    let ref_device = Device::running();
    let due = actual.deadline.unwrap();
    let arrival = due + Duration::from_micros(2758);
    let callback = due + Duration::from_micros(2800);
    let original = frame(2, 1, &units[2], None);
    assert!(poll_with(&mut actual, due, device.capacity()).is_none());
    let wake = actual.next_wake().unwrap();
    // An earlier wake commits concealment before the intact original can arrive.
    if wake < arrival {
        poll_with(&mut actual, wake, device.capacity());
    }
    for rx in [&mut actual, &mut reference] {
        assert_eq!(
            rx.ingest(&original, arrival),
            Arrival::Accepted { signal: true }
        );
    }
    // The reference receives the same packet before making its decision.
    let (pcm, concealed) = poll_with(&mut actual, arrival, device.capacity()).unwrap();
    let (expected, _) = poll_with(&mut reference, arrival, ref_device.capacity()).unwrap();
    assert!(!concealed);
    assert_eq!(pcm, expected);
    assert_eq!(device.queue.push(&pcm), pcm.len());
    assert_eq!(ref_device.queue.push(&expected), expected.len());
    assert!(poll_with(&mut actual, callback, device.capacity()).is_none());
    assert_eq!(actual.next, Some(3));
    assert_eq!(actual.deadline, reference.deadline);
    let next = actual.deadline.unwrap();
    assert!(next <= due + FRAME_TIME + DEADLINE_CORRECTION);
    assert_eq!(device.pull(), ref_device.pull());
    for (rx, speaker) in [(&mut actual, &device), (&mut reference, &ref_device)] {
        let successor = frame(3, 1, &units[3], None);
        rx.ingest(&successor, next - Duration::from_millis(1));
        let (pcm, concealed) = poll_with(rx, next, speaker.capacity()).unwrap();
        assert!(!concealed);
        assert_eq!(speaker.queue.push(&pcm), pcm.len());
    }
    for _ in 0..2 {
        assert_eq!(device.pull(), ref_device.pull());
    }
    assert!(device.queue.read_cursor() > 3 * FRAME_SAMPLES);
    let evidence = actual.take_decode_evidence();
    assert_eq!(
        (
            evidence.original_frames,
            evidence.fec_frames,
            evidence.plc_frames
        ),
        (2 * SOURCE_FRAMES, 0, 0)
    );
}

#[test]
fn absent_primary_has_a_fixed_cutoff_and_does_not_fund_another_hole() {
    let start = Instant::now();
    let units = encoded_units(1, 4);
    let device = Device::running();
    for strength in [0, 25, 100] {
        let mut rx = warm(start, &units, false, 20);
        rx.set_protection_preference(strength);
        let due = rx.deadline.unwrap();
        let mut publication = poll_with(&mut rx, due, device.capacity());
        if strength != 0 {
            assert!(publication.is_none());
            let cutoff = rx.next_wake().unwrap();
            assert!(cutoff > due && cutoff <= due + Duration::from_millis(3));
            if strength == 25 {
                assert!(cutoff < due + Duration::from_millis(1));
            }
            assert!(
                poll_with(&mut rx, cutoff - Duration::from_nanos(1), device.capacity()).is_none()
            );
            assert_eq!(rx.next_wake(), Some(cutoff));
            publication = poll_with(&mut rx, cutoff, device.capacity());
        }
        assert!(publication.unwrap().1);
        let next = rx.deadline.unwrap();
        assert!(next <= due + FRAME_TIME && next > due + Duration::from_millis(9));
        assert!(poll_with(&mut rx, next, device.capacity()).unwrap().1);
        assert_eq!(rx.take_decode_evidence().plc_frames, 2 * SOURCE_FRAMES);
    }
}

#[test]
fn a_route_change_or_an_unqualified_callback_cannot_spend_the_old_pcm() {
    let start = Instant::now();
    let units = encoded_units(1, 4);
    let device = Device::running();
    let mut inactive = device.capacity();
    inactive.playing_route = None;
    let mut replaced = device.capacity();
    replaced.playing_route = replaced.playing_route.map(|epoch| epoch + 1);
    let mut insufficient = device.capacity();
    insufficient.route_frames = CALLBACK;
    for cap in [inactive, replaced, insufficient] {
        let mut rx = warm(start, &units, false, 20);
        let due = rx.deadline.unwrap();
        assert!(poll_with(&mut rx, due, device.capacity()).is_none());
        assert!(
            poll_with(&mut rx, due + Duration::from_micros(500), cap)
                .unwrap()
                .1
        );
        assert_eq!(rx.next, Some(3));
    }
}

#[test]
fn only_a_published_native_program_on_the_current_route_funds_the_next_slot() {
    let start = Instant::now();
    // A wide native unit can arrive intact even though it cannot fit in a
    // carrier alongside another native unit. This excludes the history path.
    let mut encoder = crate::lc3::Encoder::new().unwrap();
    let wide: Vec<_> = (0..3)
        .map(|i| {
            let mut bytes = vec![0; 160];
            assert!(encoder.encode(CHANNELS, &source_pcm(i), &mut bytes));
            bytes
        })
        .collect();
    let device = Device::running();
    let packet = frame(1, 1, &wide[1], None);
    for (repeat, published_route, callback, extended) in [
        (false, Some(0), CALLBACK, true),
        (true, Some(0), CALLBACK, false),
        (false, None, CALLBACK, false),
        (false, Some(1), CALLBACK, false),
        (false, Some(0), 0, false),
    ] {
        let mut rx = warm(start, &wide, false, 20);
        let reset = rx.deadline.unwrap();
        // Reuse the exact previous source number after replacing the session.
        rx.reset(reset);
        assert_eq!(rx.next_wake(), None);
        if repeat {
            assert_eq!(rx.ingest_repeat(&packet, reset, None), Arrival::Repeat);
        } else {
            assert_eq!(
                rx.ingest(&packet, reset),
                Arrival::Accepted { signal: true }
            );
        }
        let due = rx.deadline.unwrap();
        let mut publications = 0;
        rx.drain_to_route(
            due,
            || ((), device.capacity()),
            |_, _, _| 0,
            |(), _, _, _, _, _| {
                publications += 1;
                published_route
            },
        );
        assert_eq!(publications, 1);
        let due = rx.deadline.unwrap();
        let mut capacity = device.capacity();
        capacity.callback_frames = callback;
        let committed = poll_with(&mut rx, due, capacity);
        assert_eq!(
            committed.is_none(),
            extended,
            "repeat={repeat}, route={published_route:?}, callback={callback}"
        );
        if extended {
            assert_eq!(rx.next_wake(), Some(due + Duration::from_millis(3)));
        } else {
            assert!(committed.unwrap().1);
        }
    }
}

#[test]
fn a_preference_change_can_shorten_an_armed_wait_and_new_history_commits_immediately() {
    let start = Instant::now();
    let units = encoded_units(1, 4);
    let device = Device::running();
    let mut rx = warm(start, &units, false, 20);
    let due = rx.deadline.unwrap();
    assert!(poll_with(&mut rx, due, device.capacity()).is_none());
    let original_cutoff = rx.next_wake().unwrap();
    rx.set_protection_preference(25);
    let revised = due + Duration::from_micros(200);
    assert!(poll_with(&mut rx, revised, device.capacity()).is_none());
    let reduced_cutoff = rx.next_wake().unwrap();
    assert!(reduced_cutoff > revised && reduced_cutoff < original_cutoff);
    rx.set_protection_preference(100);
    assert!(poll_with(&mut rx, revised, device.capacity()).is_none());
    assert_eq!(rx.next_wake(), Some(reduced_cutoff));
    let carrier = frame(3, 1, &units[3], Some(&units[2]));
    assert_eq!(
        rx.ingest(&carrier, revised),
        Arrival::Accepted { signal: true }
    );
    assert!(poll_with(&mut rx, revised, device.capacity()).is_some());
    let evidence = rx.take_decode_evidence();
    assert_eq!(
        (evidence.history_frames, evidence.plc_frames),
        (SOURCE_FRAMES, 0)
    );
    assert_eq!(rx.next, Some(3));
}

#[path = "frontier_reorder_tests.rs"]
mod frontier_reorder_tests;

#[path = "provisional_tests.rs"]
mod provisional_tests;
