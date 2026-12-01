use super::*;

#[test]
fn cadence_only_requires_live_exact_native_and_never_extends_ordinary_due() {
    for case in 0..18 {
        let now = Instant::now();
        let mut rx = Playback::new(PrimaryDecoder::new().unwrap(), now);
        let mut encoder = PrimaryEncoder::new().unwrap();
        let plan = PrimaryEncoding::new(64_000, 1);
        let pcm = std::array::from_fn::<_, FRAME_SAMPLES, _>(|i| ((i as f32 * 0.04).sin() * 6000.0) as i16);
        let mut coded = [0; MAX_PACKET];
        let len = encoder.encode(&pcm, plan, &mut coded).unwrap();
        let mut packet = typed_header(11, true, 1, plan.format, false).to_vec();
        packet.extend_from_slice(&coded[..len]);
        assert!(matches!(rx.ingest(&packet, now), Arrival::Accepted { .. }));
        assert_eq!(rx.measured_hold.target, 0);
        let reset = now + Duration::from_millis(36);
        let mut ordinary = now + FRAME_TIME;
        let mut published = Some(17);
        let mut playing = Some(17);
        let mut slots = 1;
        let mut retire = false;
        rx.blocks[0].expires = ordinary;
        match case {
            0 => (),
            1 => rx.blocks[0].sequence += 1,
            2 => rx.blocks[0].expires = ordinary - Duration::from_nanos(1),
            3 => published = None,
            4 => playing = None,
            5 => playing = Some(18),
            6 => slots = 2,
            7 => rx.expected_slots = 2,
            8 => rx.blocks[0].slots = 2,
            9 => rx.blocks[0].next_slots = 2,
            10 => rx.blocks[0].protected = true,
            11 => rx.blocks[0].delivery = Delivery::Repeat,
            12 => rx.blocks[0].format = PrimaryFormat::Opus,
            13 => rx.blocks[0].len = 1,
            14 => rx.blocks[0].received = now + Duration::from_nanos(1),
            15 => ordinary = now - Duration::from_nanos(1),
            16 => { ordinary = reset + Duration::from_nanos(1); rx.blocks[0].expires = ordinary; }
            17 => retire = true,
            _ => unreachable!(),
        }
        let capacity = Some(OutputCapacity { staging_advance: 0, writable_frames: OUTPUT_CEILING,
            route_frames: 480, playing_route: playing, callback_frames: 192, stable_callback: None });
        let chosen = rx.adjacent_native_conceal_due(now, ordinary, reset, 11, slots, retire, published, capacity);
        assert_eq!(chosen, if case == 0 { ordinary } else { reset }, "case {case}");
        if case == 0 {
            // Valid at ordinary due but expired before reset due: no lifetime extension.
            assert!(rx.blocks[0].expires < reset);
            rx.disable_adjacent_native_cadence_for_test();
            assert_eq!(rx.adjacent_native_conceal_due(now, ordinary, reset, 11, 1, false,
                published, capacity), reset);
        }
    }
}
