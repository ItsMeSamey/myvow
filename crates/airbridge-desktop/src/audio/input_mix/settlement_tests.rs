use super::*;

fn selected_mix() -> ProgramMix {
    ProgramMix {
        source: Some(Monitor { source: 9, sink: 4 }),
        gain_verified: true,
        inventory_current: true,
        ..ProgramMix::default()
    }
}

fn warm_program(mix: &mut ProgramMix, mainloop: &Mainloop, id: u32, now: Instant) {
    // The staged PCM and route gates are the inputs to warmed(). This client
    // is never connected; no daemon, sound device, or native stream is used.
    let client = Context::new(mainloop, "handoff settlement test").unwrap();
    mix.allowed.insert(id);
    mix.taps.insert(
        id,
        Tap {
            sound: None,
            client,
            unmute: UnmuteFrontier::default(),
            restoring: false,
            expires: now + OPEN_TIMEOUT,
            received_pcm: true,
            cut: RecordingGuard::default(),
            shadow: shadow_gate::Gate::default(),
        },
    );
}

#[test]
fn adopted_handoff_audio_cannot_arm_an_interval_for_the_current_program() {
    use airbridge_core::{Config, Mode, PairingKey};

    let bind = "127.0.0.1:0".parse().unwrap();
    let key = PairingKey::generate().unwrap();
    let sender = Session::start(Config { bind, mode: Mode::Host, key: key.clone() }).unwrap();
    let _peer = Session::start(Config { bind, mode: Mode::Join(sender.local_addr()), key }).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !sender.has_authenticated_peer() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }

    let mut mix = selected_mix();
    let now = Instant::now();
    let now_ns = airbridge_core::monotonic_ns();
    let signals = Signals::new(Route::default(), None);
    let id = 5;
    mix.allowed.insert(id);
    mix.program_nodes.insert(id, Program {
        input: id, channels: 2, native: None, eligible: true, sink: mix.source.unwrap().sink,
    });
    mix.route_confirmed = true;
    mix.applied_gain = Some([1.0; CHANNELS]);
    mix.refresh = now + REFRESH;

    let stamp = |age| Some(CaptureTiming { time_ns: now_ns - age, uncertainty_ns: 0 });
    let producer = airbridge_core::CaptureProducer::new();
    let mut history = capture_handoff::CaptureHandoff::default();
    let sent = sender.begin_capture(&producer).finish(1);
    history.record_sent(&[3; CHANNELS], stamp(10_000_000), &sent);
    let isolated = sender.begin_capture(&producer).finish(24);
    history.record_isolated(&[7; 24 * CHANNELS], stamp(5_000_000), &isolated);
    assert!(history.timed_suffix(now_ns, |_, _, _| 0));
    mix.adopt(history);
    mix.release(&sender, &signals, None, false, now, now_ns);
    assert!(mix.pending.is_none(), "the prior cohort's suffix was accepted");
    assert!(!mix.interval.armed());
    assert!(mix.mix_clock.is_none());

    mix.mixer.add(id);
    let mixed = sender.begin_capture(&producer).finish(24);
    mix.mixer.push(id, &[9; 24 * CHANNELS], stamp(1_000_000), now_ns, &mixed);
    mix.release(&sender, &signals, None, false, now, now_ns);
    assert!(mix.interval.armed());
    assert!(mix.mix_clock.is_some());
}

#[test]
fn graph_loss_during_a_warm_transfer_sets_a_cut_for_the_recovered_program() {
    let mainloop = Mainloop::new().unwrap();
    let now = Instant::now();
    let id = 21;
    let mut mix = selected_mix();
    warm_program(&mut mix, &mainloop, id, now);
    mix.graph_sink = Some(NativeObject {
        id: 90,
        serial: 900,
    });
    mix.route_confirmed = true;
    assert!(mix.warmed());
    let mut programs = Some(mix);
    let mut raw = ActiveCapture::default();
    let already_sent = [700, -700, 900, -900];
    let provenance = airbridge_core::CaptureProvenance::mix(already_sent.len() / CHANNELS, Vec::new());
    raw.observe(&already_sent, already_sent.len(), None, &provenance, false, now);
    let transfer = raw.transfer(&mut programs).expect("warmed handoff");
    assert_eq!(transfer.history.history_lengths().0, 2);

    let mix = programs.as_mut().unwrap();
    mix.begin_route_check();
    assert!(
        !mix.warmed(),
        "pending dispatch with unchanged program and PCM"
    );
    assert!(mix.discard_graph(now));
    assert!(mix.source.is_some() && !mix.failed && mix.query.is_none());
    assert!(mix.allowed.is_empty() && mix.taps.is_empty());
    assert!(
        !mix.quiet(),
        "registry failure is not confirmation of an empty monitor"
    );
    mix.begin_route_check();
    assert!(
        !mix.quiet(),
        "reconnect is still awaiting the registry checkpoint"
    );

    let cut_ns = 1_000_000_000;
    assert!(mix.finish_unaligned_transfer(cut_ns));
    let cut = mix
        .capture_cut
        .expect("unresolved ownership must guard later recordings");
    warm_program(mix, &mainloop, id, now);
    mix.confirm_membership(Some(&BTreeSet::from([id])), now);
    assert!(mix.warmed(), "the recovered generation can be confirmed");
    let guard = &mut mix.taps.get_mut(&id).unwrap().cut;
    guard.arm(cut);
    guard.opened(cut_ns + 1);
    let stamp = |time_ns| {
        Some(CaptureTiming {
            time_ns,
            uncertainty_ns: 0,
        })
    };
    assert!(!guard.admit(None, || cut_ns + 3));
    assert!(!guard.admit(stamp(cut_ns - 1), || cut_ns + 3));
    assert!(guard.admit(stamp(cut_ns + 2), || cut_ns + 3));
}

#[test]
fn a_verified_empty_generation_finishes_immediately_and_guards_future_recordings() {
    let now = Instant::now();
    let mut mix = selected_mix();
    assert!(!mix.quiet());
    mix.confirm_membership(Some(&BTreeSet::new()), now);
    assert!(mix.quiet());
    assert!(!mix.finish_unaligned_transfer(1_000_000_000));
    assert!(mix.capture_cut.is_some());
    mix.begin_route_check();
    assert!(
        !mix.quiet(),
        "the previous empty result cannot settle a pending query"
    );
    mix.confirm_membership(Some(&BTreeSet::new()), now);
    assert!(mix.quiet());
}

#[test]
fn incomplete_fallback_membership_cannot_settle_an_empty_local_cache() {
    let now = Instant::now();
    let mut mix = selected_mix();
    let old = 21;
    let new = 33;
    mix.allowed.insert(old);

    mix.confirm_membership(None, now);
    assert!(mix.allowed.is_empty());
    assert!(
        !mix.quiet(),
        "a failed or expired request has no membership evidence"
    );

    mix.begin_route_check();
    mix.confirm_membership(Some(&BTreeSet::from([new])), now);
    assert!(mix.allowed.is_empty());
    assert!(
        !mix.quiet(),
        "the next inventory still needs to admit the new input"
    );

    mix.allowed.insert(new);
    mix.inventory_current = true; // The replacement inventory admitted this ID.
    mix.confirm_membership(Some(&BTreeSet::from([new])), now);
    assert!(mix.route_confirmed);
    assert!(
        !mix.warmed(),
        "the confirmed program has not delivered recording data"
    );
    assert!(!mix.quiet());
}

#[test]
fn a_program_reported_on_the_selected_sink_needs_a_resolved_native_route() {
    let mut mix = selected_mix();
    let selected = mix.source.unwrap();
    let program = Program {
        eligible: true,
        input: 14,
        sink: selected.sink,
        native: None,
        channels: 2,
    };
    mix.program_nodes.insert(program.input, program);
    mix.confirm_graph_scope(selected, true);
    assert!(!mix.quiet());

    mix.allowed.insert(program.input);
    mix.confirm_graph_scope(selected, true);
    assert!(mix.route_confirmed);
    assert!(!mix.quiet());

    mix.allowed.clear();
    mix.program_nodes.get_mut(&program.input).unwrap().sink = selected.sink + 1;
    mix.confirm_graph_scope(selected, true);
    assert!(mix.quiet());
}

#[test]
fn tap_retry_cannot_hide_a_mirrored_program_from_the_handoff_cohort() {
    let mainloop = Mainloop::new().unwrap();
    let now = Instant::now();
    for other_playing in [false, true] {
        let mut mix = selected_mix();
        let selected = mix.source.unwrap();
        let mirrored = Program {
            input: 15,
            sink: selected.sink + 1, // Pulse reports only the other destination.
            native: Some(NativeObject {
                id: 95,
                serial: 195,
            }),
            channels: 2,
            eligible: true,
        };
        mix.program_nodes.insert(mirrored.input, mirrored);
        warm_program(&mut mix, &mainloop, mirrored.input, now);
        if other_playing {
            let other = Program {
                input: 16,
                sink: selected.sink,
                native: Some(NativeObject {
                    id: 96,
                    serial: 196,
                }),
                ..mirrored
            };
            mix.program_nodes.insert(other.input, other);
            warm_program(&mut mix, &mainloop, other.input, now);
        }
        mix.tap_failed(mirrored.input, now, true);
        assert!(mix.retry_after.contains_key(&mirrored.input));
        assert!(!mix.program_nodes[&mirrored.input].eligible);

        // The selected monitor and the remaining taps can recover their status
        // while the failed recorder still has its own creation backoff.
        mix.failed = false;
        for eligible in [false, true] {
            // Pulse can also refresh the failed app's eligibility before the
            // native retry deadline. Neither observation opened a new tap.
            mix.program_nodes.get_mut(&mirrored.input).unwrap().eligible = eligible;
            mix.route_confirmed =
                mix.graph_cohort_complete(selected, |p| p.native == mirrored.native);
            assert!(!mix.route_confirmed);
            assert!(
                !mix.quiet(),
                "the mirrored program still contributes to this sink"
            );
            assert!(
                !mix.warmed(),
                "a warmed second app cannot supply the first app's PCM"
            );

            // The same failed app becomes irrelevant if its selected render
            // links disappear and its only remaining output is elsewhere.
            mix.route_confirmed = mix.graph_cohort_complete(selected, |_| false);
            assert!(mix.route_confirmed);
            assert_eq!(mix.quiet(), !other_playing);
            assert_eq!(mix.warmed(), other_playing);
        }
        mix.retry_after.remove(&mirrored.input);
        warm_program(&mut mix, &mainloop, mirrored.input, now);
        mix.route_confirmed = mix.graph_cohort_complete(selected, |p| p.native == mirrored.native);
        assert!(mix.warmed());
        assert!(!mix.quiet());
    }
}

#[test]
fn an_off_primary_partial_render_link_blocks_the_cut_without_admitting_a_tap() {
    let mut mix = selected_mix();
    let selected = mix.source.unwrap();
    let program = Program {
        input: 28,
        eligible: true,
        sink: selected.sink + 1,
        native: Some(NativeObject {
            id: 221,
            serial: 442,
        }),
        channels: 2,
    };
    mix.program_nodes.insert(program.input, program);
    mix.route_confirmed = mix.graph_cohort_complete(selected, |p| p.native == program.native);
    assert!(!mix.quiet());
    assert!(!mix.warmed());
    assert!(mix.allowed.is_empty());
    mix.route_confirmed = mix.graph_cohort_complete(selected, |_| false);
    assert!(
        mix.quiet(),
        "no physical channel reaches the selected output"
    );
}

#[test]
fn an_opening_program_on_the_same_verified_monitor_preserves_291_admitted_frames() {
    use airbridge_core::{Config, Mode, PairingKey};

    let key = PairingKey::generate().unwrap();
    let bind = "127.0.0.1:0".parse().unwrap();
    let sender = Session::start(Config {
        bind,
        mode: Mode::Host,
        key: key.clone(),
    })
    .unwrap();
    let receiver = Session::start(Config {
        bind,
        mode: Mode::Join(sender.local_addr()),
        key,
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !sender.has_authenticated_peer() || !receiver.has_authenticated_peer() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }

    let mainloop = Mainloop::new().unwrap();
    let mut mix = selected_mix();
    let source = mix.source.unwrap();
    mix.refresh = Instant::now() + REFRESH;
    mix.applied_gain = Some([1.0; CHANNELS]);
    mix.route_confirmed = true;
    let earlier = Program {
        input: 3,
        sink: source.sink,
        native: None,
        channels: 2,
        eligible: true,
    };
    let earlier_inputs = BTreeSet::from([earlier.input]);
    let programs = BTreeMap::from([(earlier.input, earlier)]);
    warm_program(&mut mix, &mainloop, 4, Instant::now());
    mix.taps.get_mut(&4).unwrap().received_pcm = false;
    assert!(!mix.continuing_program_capture(Some(source.source)));

    let pcm = [2500; 291 * CHANNELS];
    for (round, sealed) in [false, true].into_iter().enumerate() {
        let now = Instant::now();
        let (accepted, receipt) = sender.push_capture_interval(&pcm, None);
        assert_eq!(accepted, pcm.len());
        mix.interval
            .admitted(receipt.unwrap(), now, &earlier_inputs, &programs);
        if sealed {
            assert!(!mix.interval.observe(&BTreeMap::new(), source, now));
            sender.finish_capture_interval(mix.interval.finish().unwrap());
        }

        assert!(!mix.continuing_program_capture(None));
        assert!(!mix.continuing_program_capture(Some(source.source + 1)));
        mix.route_confirmed = false;
        assert!(!mix.continuing_program_capture(Some(source.source)));
        mix.route_confirmed = true;
        mix.failed = true;
        assert!(!mix.continuing_program_capture(Some(source.source)));
        mix.failed = false;
        mix.refresh = Instant::now();
        assert!(!mix.continuing_program_capture(Some(source.source)));
        mix.refresh = Instant::now() + REFRESH;
        mix.applied_gain = Some([0.0; CHANNELS]);
        assert!(!mix.continuing_program_capture(Some(source.source)));
        mix.applied_gain = Some([1.0; CHANNELS]);

        // The next native client can reach Opening before its monitor and
        // sink reply to the gain refresh caused by that client's arrival.
        mix.gain_verified = false;
        mix.levels = Levels::default();
        mix.waiting_for_gain = Some(Instant::now());
        assert!(!mix.continuing_program_capture(Some(source.source)));
        mix.levels = Levels::confirmed_unity();
        mix.waiting_for_gain = Some(Instant::now() - LEVEL_WAIT);
        assert!(!mix.continuing_program_capture(Some(source.source)));
        mix.waiting_for_gain = Some(Instant::now());
        assert_eq!(mix.continuing_program_capture(Some(source.source)), sealed);
        if !sealed {
            mix.gain_verified = true;
        }

        if !mix.continuing_program_capture(Some(source.source)) {
            sender.retire_capture_source();
        }
        if !sealed {
            let rest = [0; (480 - 291) * CHANNELS];
            assert_eq!(sender.push_capture(&rest), rest.len());
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        while receiver.stats().received_signal_packets < round as u64 + 1 {
            assert!(
                Instant::now() < deadline,
                "the admitted short signal was retired"
            );
            thread::sleep(Duration::from_millis(1));
        }
        mix.interval.clear();
        mix.waiting_for_gain = None;
        mix.gain_verified = true;
        assert!(!mix.continuing_program_capture(Some(source.source)));
    }
}
