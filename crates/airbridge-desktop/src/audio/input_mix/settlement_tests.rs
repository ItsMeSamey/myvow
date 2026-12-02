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

fn committed_capture_grant(session: &Session) -> airbridge_core::SendGrant {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(grant) = session.capture_activation_grant() {
            return grant;
        }
        assert!(Instant::now() < deadline, "capture source authority was not committed");
        thread::sleep(Duration::from_millis(1));
    }
}

fn paired_sessions() -> (Session, Session, airbridge_core::SendGrant) {
    use airbridge_core::{Config, Mode, PairingKey};

    let bind = "127.0.0.1:0".parse().unwrap();
    let key = PairingKey::generate().unwrap();
    let sender = Session::start(Config { bind, mode: Mode::Host, key: key.clone() }).unwrap();
    let peer = Session::start(Config { bind, mode: Mode::Join(sender.local_addr()), key }).unwrap();
    // Connection publication precedes source-authority publication. These
    // fixtures need the committed grant, without sending a playback probe.
    let grant = committed_capture_grant(&sender);
    committed_capture_grant(&peer);
    (sender, peer, grant)
}

#[test]
fn adopted_handoff_audio_cannot_arm_an_interval_for_the_current_program() {
    let (sender, _peer, grant) = paired_sessions();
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
    let sent = sender.begin_capture_with_grant(&producer, grant).finish(1);
    history.record_sent(&[3; CHANNELS], stamp(10_000_000), &sent);
    let isolated = sender.begin_capture_with_grant(&producer, grant).finish(24);
    history.record_isolated(&[7; 24 * CHANNELS], stamp(5_000_000), &isolated);
    assert!(history.timed_suffix(now_ns, |_, _, _| 0));
    mix.adopt(history);
    mix.release(&sender, &signals, None, false, now, now_ns);
    assert!(mix.pending.is_none(), "the prior cohort's suffix was accepted");
    assert!(!mix.interval.armed());
    assert!(mix.mix_clock.is_none());

    mix.mixer.add(id);
    let mixed = sender.begin_capture_with_grant(&producer, grant).finish(24);
    mix.mixer.push(id, &[9; 24 * CHANNELS], stamp(1_000_000), now_ns, &mixed);
    mix.release(&sender, &signals, None, false, now, now_ns);
    assert!(mix.interval.armed());
    assert!(mix.mix_clock.is_some());
}

#[test]
fn mixed_capture_retains_silent_revoked_contributors_only_in_their_output_spans() {
    let (sender, _peer, old_grant) = paired_sessions();
    let old_producer = airbridge_core::CaptureProducer::new();
    let old = sender.begin_capture_with_grant(&old_producer, old_grant).finish(2);
    let old_summary = old.grant_summary();
    sender.retire_capture_source();
    let current_grant = committed_capture_grant(&sender);
    assert_ne!(current_grant, old_grant);
    let current_producer = airbridge_core::CaptureProducer::new();
    let current = sender.begin_capture_with_grant(&current_producer, current_grant).finish(8);
    let current_summary = current.grant_summary();
    assert_ne!(old_summary, current_summary);
    let at = |frame: u64| (frame * 1_000_000_000).div_ceil(u64::from(SAMPLE_RATE));
    let observed = |frame| Some(CaptureTiming { time_ns: at(frame), uncertainty_ns: 0 });
    let mut mixer = pcm::Mixer::default();
    for id in [1, 2, 3] {
        mixer.add(id);
    }
    mixer.push(1, &[0; 2 * CHANNELS], observed(1000), at(1008), &old);
    mixer.push(2, &[7; 8 * CHANNELS], observed(1000), at(1008), &current);
    mixer.push(
        3,
        &[0; CHANNELS],
        observed(1005),
        at(1008),
        &old.slice_frames(0, 1).unwrap(),
    );
    // At this synthetic dispatch time no exhausted input holds the frontier.
    // The second and fourth windows contain only the current source, despite
    // a retired dependency before or after each narrow slice.
    for allowed in [false, true, false, true] {
        let mut output = [0; 2 * CHANNELS];
        let (len, _, _, provenance) = mixer.drain_positioned(at(1500), &mut output);
        assert_eq!(len, output.len());
        assert_eq!(output, [7; 2 * CHANNELS]);
        assert!(provenance.slice_frames(0, 2).is_some());
        assert!(provenance.slice_frames(2, 1).is_none());
        if allowed {
            assert_eq!(provenance.grant_summary(), current_summary);
            assert_eq!(sender.push_capture_with_provenance(&output, &provenance), output.len());
        } else {
            assert_ne!(provenance.grant_summary(), current_summary);
            assert_ne!(provenance.grant_summary(), old_summary);
            assert_ne!(provenance.grant_summary(), airbridge_core::CaptureGrantSummary::default());
        }
    }
}

#[test]
fn pinned_capture_keeps_original_grants_across_smaller_and_growing_peeks() {
    let (sender, _peer, old_grant) = paired_sessions();
    let producer = airbridge_core::CaptureProducer::new();
    let mut pending = None;
    PinnedCapture::observe(&mut pending, 8, sender.begin_capture_with_grant(&producer, old_grant));
    let old_summary = pending.as_ref().unwrap().provenance.grant_summary();
    sender.retire_capture_source();
    let current_grant = committed_capture_grant(&sender);
    assert_ne!(current_grant, old_grant);
    let current_summary = sender
        .begin_capture_with_grant(&producer, current_grant)
        .finish(1)
        .grant_summary();
    for frames in [8, 4] {
        PinnedCapture::observe(&mut pending, frames, sender.begin_capture_with_grant(&producer, current_grant));
        let pinned = pending.as_ref().unwrap();
        assert_eq!(pinned.frames, 8);
        let prefix = pinned.provenance.slice_frames(0, 4).unwrap();
        assert_eq!(prefix.grant_summary(), old_summary);
    }
    PinnedCapture::observe(&mut pending, 12, sender.begin_capture_with_grant(&producer, current_grant));
    let pinned = pending.as_ref().unwrap();
    assert_eq!(pinned.frames, 12);
    let prefix = pinned.provenance.slice_frames(0, 8).unwrap();
    assert_eq!(prefix.grant_summary(), old_summary);
    let suffix = pinned.provenance.slice_frames(8, 4).unwrap();
    assert_eq!(suffix.grant_summary(), current_summary);
    assert_ne!(current_summary, old_summary);
    assert_eq!(sender.push_capture_with_provenance(&[9; 4 * CHANNELS], &suffix), 4 * CHANNELS);
    PinnedCapture::discarded(&mut pending, 8);
    let remainder = pending.as_ref().unwrap();
    assert_eq!(remainder.frames, 4);
    assert_eq!(remainder.provenance.grant_summary(), current_summary);
    assert_eq!(
        sender.push_capture_with_provenance(&[11; 4 * CHANNELS], &remainder.provenance),
        4 * CHANNELS,
    );
    PinnedCapture::discarded(&mut pending, 4);
    assert!(pending.is_none());

    // A provider cursor/epoch interruption loses positional precision without
    // discarding the original grant or adopting the next peek's acquisition.
    let mut interrupted = None;
    PinnedCapture::observe(&mut interrupted, 8, sender.begin_capture_with_grant(&producer, current_grant));
    let original = interrupted.as_ref().unwrap().provenance.clone();
    let unqualified = original.unqualified_frames(8);
    assert_ne!(original, unqualified);
    PinnedCapture::invalidate_position(&mut interrupted);
    assert_eq!(interrupted.as_ref().unwrap().provenance, unqualified);
    for frames in [8, 4] {
        PinnedCapture::observe(&mut interrupted, frames, sender.begin_capture_with_grant(&producer, current_grant));
        let pinned = interrupted.as_ref().unwrap();
        assert_eq!(pinned.frames, 8);
        assert_eq!(pinned.provenance, unqualified);
    }
    sender.retire_capture_source();
    let replacement_grant = committed_capture_grant(&sender);
    let replacement = sender.begin_capture_with_grant(&producer, replacement_grant).finish(8);
    assert_eq!(interrupted.as_ref().unwrap().provenance.grant_summary(), current_summary);
    assert_ne!(interrupted.as_ref().unwrap().provenance.grant_summary(), replacement.grant_summary());
}

#[test]
fn pinned_capture_shrink_and_growth_keep_grant_summary_after_detail_overflow() {
    let (sender, _peer, original_grant) = paired_sessions();
    let producer = airbridge_core::CaptureProducer::new();
    let mut pending = None;
    PinnedCapture::observe(&mut pending, 2, sender.begin_capture_with_grant(&producer, original_grant));
    let original_summary = pending.as_ref().unwrap().provenance.grant_summary();
    for _ in 0..32 {
        PinnedCapture::invalidate_position(&mut pending);
        PinnedCapture::discarded(&mut pending, 1);
        PinnedCapture::observe(&mut pending, 2, sender.begin_capture_with_grant(&producer, original_grant));
        let pinned = pending.as_ref().unwrap();
        assert_eq!(pinned.frames, 2);
        assert_eq!(pinned.provenance.grant_summary(), original_summary);
        assert!(pinned.provenance.snapshot_single_detail().is_none());
    }
    let original = pending.as_ref().unwrap().provenance.clone();
    let mut incompatible_summary = None;
    for _ in 0..3 {
        sender.retire_capture_source();
        let replacement_grant = committed_capture_grant(&sender);
        let replacement = sender.begin_capture_with_grant(&producer, replacement_grant).finish(2);
        assert_ne!(replacement.grant_summary(), original_summary);
        PinnedCapture::invalidate_position(&mut pending);
        PinnedCapture::discarded(&mut pending, 1);
        PinnedCapture::observe(&mut pending, 2, sender.begin_capture_with_grant(&producer, replacement_grant));
        let pinned = pending.as_ref().unwrap();
        assert_eq!(pinned.frames, 2);
        assert!(pinned.provenance.snapshot_single_detail().is_none());
        let summary = pinned.provenance.grant_summary();
        assert_ne!(summary, replacement.grant_summary());
        assert_ne!(summary, original_summary);
        assert_ne!(summary, airbridge_core::CaptureGrantSummary::default());
        assert_eq!(summary, *incompatible_summary.get_or_insert(summary));
        assert_eq!(original.grant_summary(), original_summary);
    }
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
    let (sender, receiver, grant) = paired_sessions();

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

    let producer = airbridge_core::CaptureProducer::new();
    for (round, sealed) in [false, true].into_iter().enumerate() {
        let acquisition = sender.begin_capture_with_grant(&producer, grant);
        let pcm = [2500; 291 * CHANNELS];
        let provenance = acquisition.finish(291);
        let now = Instant::now();
        let (accepted, receipt) = sender.push_capture_interval_with_provenance(&pcm, None, &provenance);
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
            let acquisition = sender.begin_capture_with_grant(&producer, grant);
            let rest = [0; (480 - 291) * CHANNELS];
            let provenance = acquisition.finish(480 - 291);
            assert_eq!(sender.push_capture_with_provenance(&rest, &provenance), rest.len());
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
