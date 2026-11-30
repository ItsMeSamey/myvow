use super::*;

#[test]
#[ignore = "requires a private PulseAudio server with a vow_test null sink"]
fn pending_monitor_ownership_allows_other_speaker_writes() {
    let output = discover()
        .unwrap()
        .outputs
        .into_iter()
        .find(|device| device.is_default && device.name == "vow_test")
        .expect("requires the isolated vow_test default output");
    let _virtual_output = crate::virtual_audio::VirtualOutput::start();
    let until = Instant::now() + OPEN_TIMEOUT;
    let monitor = loop {
        let devices = discover().unwrap();
        if devices.vow_monitor_available {
            break devices
                .captures
                .into_iter()
                .find(|device| device.name == crate::virtual_audio::MONITOR_NAME)
                .unwrap();
        }
        assert!(
            Instant::now() < until,
            "private managed monitor unavailable"
        );
        thread::sleep(Duration::from_millis(10));
    };

    let mut pulse = Pulse::connect(&|| false).unwrap();
    let mut playback = Endpoint::new(Some(output));
    let until = Instant::now() + OPEN_TIMEOUT;
    while playback.status != EndpointStatus::Running {
        playback.drive(&mut pulse, false, &|| false, &|| false, |_| Ok(()));
        assert!(Instant::now() < until, "private speaker did not open");
        pulse.pump(2_000).unwrap();
    }

    // Queue a reply before the capture lookup. Its callback witnesses any
    // hidden dispatch inside capture.drive, independently of wall-clock speed.
    let dispatched = Rc::new(Cell::new(false));
    let observed = Rc::clone(&dispatched);
    let _reply = pulse
        .context
        .introspect()
        .get_server_info(move |_| observed.set(true));
    let mut capture = Endpoint::new(Some(monitor.clone()));
    let mut writes = 0;
    let writable = playback
        .stream
        .as_ref()
        .unwrap()
        .stream
        .writable_size()
        .unwrap();
    let frames_per_turn = (writable / (3 * FRAME_BYTES)).min(PACKET_FRAMES);
    assert!(frames_per_turn > 0);
    for amplitude in [1_000i16, 2_000, 3_000] {
        capture.drive(&mut pulse, true, &|| false, &|| false, |_| {
            panic!("capture ran before the ownership reply")
        });
        assert!(!dispatched.get(), "capture waited for a native event");
        assert!(capture.stream.is_none(), "unverified capture was opened");
        playback.drive(&mut pulse, false, &|| false, &|| false, |speaker| {
            let [l0, l1] = amplitude.to_le_bytes();
            let [r0, r1] = (-amplitude).to_le_bytes();
            let stereo = [l0, l1, r0, r1].repeat(frames_per_turn);
            speaker
                .stream
                .write_copy(&stereo, 0, SeekMode::Relative)
                .unwrap();
            writes += 1;
            Ok(())
        });
    }
    assert_eq!(writes, 3);

    // Retire the selection before either reply is dispatched. A later selection
    // of the same name must still wait for its own ownership check.
    assert!(capture.select(None, &mut pulse.retiring));
    let barrier = Rc::new(Cell::new(false));
    let completed = Rc::clone(&barrier);
    let _barrier = pulse
        .context
        .introspect()
        .get_server_info(move |_| completed.set(true));
    let until = Instant::now() + OPEN_TIMEOUT;
    while !barrier.get() {
        pulse.pump(2_000).unwrap();
        capture.drive(&mut pulse, true, &|| false, &|| false, |_| {
            panic!("deselected monitor received a capture callback")
        });
        assert!(Instant::now() < until);
    }
    assert!(dispatched.get());
    assert!(capture.select(Some(monitor), &mut pulse.retiring));
    capture.drive(&mut pulse, true, &|| false, &|| false, |_| {
        panic!("capture reused the deselected monitor's ownership result")
    });
    assert!(capture.stream.is_none());

    let until = Instant::now() + OPEN_TIMEOUT;
    while capture.status != EndpointStatus::Running {
        pulse.pump(2_000).unwrap();
        capture.drive(&mut pulse, true, &|| false, &|| false, |source| {
            assert!(source.stream.get_device_index().is_some());
            assert_eq!(
                source.stream.get_device_name().as_deref(),
                Some("vow.monitor")
            );
            Ok(())
        });
        assert!(Instant::now() < until, "verified capture did not start");
    }

    // Keep the real stream and name intact, but present an authorization for
    // a different native source index, as after same-name sink replacement.
    let source = capture.stream.as_mut().unwrap();
    let bound = source.stream.get_device_index().unwrap();
    assert_eq!(source.monitor_index, Some(bound));
    source.monitor_index = Some(bound.wrapping_add(1));
    capture.drive(&mut pulse, true, &|| false, &|| false, |_| {
        panic!("capture ran with stale source ownership")
    });
    assert!(matches!(capture.status, EndpointStatus::Failed(_)));
    assert!(capture.stream.is_none());
    assert!(playback.status == EndpointStatus::Running);
}
