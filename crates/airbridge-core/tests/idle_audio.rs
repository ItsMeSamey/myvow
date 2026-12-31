use airbridge_core::{
    Config, MediaAction, MediaActionStatus, MediaControlResult, MediaPlayback, MediaPlayer, Mode,
    PairingKey, Session, CHANNELS, SAMPLE_RATE,
};
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::thread;
use std::time::{Duration, Instant};

// Fixed envelope and clock timestamp on an ordinary heartbeat.
const PLAIN_PING_BYTES: usize = 48 + 8;
const SILENCE_PROOF_BYTES: u64 = 18;
const SLOT: Duration = Duration::from_millis(10);
const SAMPLES: usize = (SAMPLE_RATE as usize / 100) * CHANNELS;
type Block = [i16; SAMPLES];

#[derive(Default)]
struct WireTraffic {
    packets: u64,
    bytes: u64,
    media_bytes: u64,
    combined_clock_replies: usize,
    // Encrypted Kind14 sample has 4 metric + 1 disposition + 8 generation
    // + 32 receipt bytes, with the same 48-byte authenticated envelope.
    presentation_samples: usize,
    by_kind: BTreeMap<u8, (u64, u64)>,
}

struct Pair {
    source: Session,
    sink: Session,
    relay: UdpSocket,
    traffic: WireTraffic,
    network_header: u64,
    // Hold a silence-only certificate until the first resumed audio datagram.
    exercise_reordering: bool,
    timestamp_capture: bool,
    impaired_ping_extensions: usize,
    held_span: Option<Vec<u8>>,
    impaired_spans: usize,
    released_after_resume: usize,
    drop_artwork: usize,
    dropped_artwork: usize,
}

impl Pair {
    fn new(bind: SocketAddr) -> Self {
        assert!(bind.ip().is_loopback());
        let relay = UdpSocket::bind(bind).unwrap();
        relay.set_nonblocking(true).unwrap();
        let key = PairingKey::generate().unwrap();
        let source = Session::start(Config {
            bind,
            mode: Mode::Host,
            key: key.clone(),
        })
        .unwrap();
        let sink = Session::start(Config {
            bind,
            mode: Mode::Join(relay.local_addr().unwrap()),
            key,
        })
        .unwrap();
        let mut pair = Self {
            source,
            sink,
            relay,
            traffic: WireTraffic::default(),
            network_header: if bind.is_ipv4() { 28 } else { 48 },
            exercise_reordering: false,
            timestamp_capture: true,
            impaired_ping_extensions: 0,
            held_span: None,
            impaired_spans: 0,
            released_after_resume: 0,
            drop_artwork: 0,
            dropped_artwork: 0,
        };
        let start = Instant::now();
        while !pair.source.has_authenticated_peer() || !pair.sink.has_authenticated_peer() {
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "local handshake timed out"
            );
            pair.pump();
            thread::sleep(Duration::from_micros(200));
        }
        pair
    }

    fn pump(&mut self) {
        let mut datagram = [0; 2048];
        loop {
            let (length, from) = match self.relay.recv_from(&mut datagram) {
                Ok(record) => record,
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) => panic!("reading local relay: {error}"),
            };
            let to = if from == self.source.local_addr() {
                self.sink.local_addr()
            } else {
                assert_eq!(from, self.sink.local_addr());
                self.source.local_addr()
            };
            let wire_bytes = self.network_header + length as u64;
            self.traffic.packets += 1;
            self.traffic.bytes += wire_bytes;
            let counter = self.traffic.by_kind.entry(datagram[5]).or_default();
            counter.0 += 1;
            counter.1 += wire_bytes;
            let kind = datagram[5];
            if kind == 31 && self.dropped_artwork < self.drop_artwork {
                self.dropped_artwork += 1;
                continue;
            }
            let ping_extension = kind == 6 && length > PLAIN_PING_BYTES;
            if kind == 7 && length == PLAIN_PING_BYTES + 24 {
                self.traffic.combined_clock_replies += 1;
            }
            if kind == 14 && length == 48 + 4 + 1 + 8 + 32 && from == self.sink.local_addr() {
                self.traffic.presentation_samples += 1;
            }
            if ping_extension {
                // The extended heartbeat may also carry an eight-byte clock timestamp.
                self.traffic.media_bytes += SILENCE_PROOF_BYTES;
            } else if matches!(kind, 22..=25 | 28..=30) {
                self.traffic.media_bytes += wire_bytes;
            }
            if self.exercise_reordering
                && from == self.source.local_addr()
                && (kind == 28 || ping_extension)
            {
                self.impaired_ping_extensions += usize::from(ping_extension);
                self.impaired_spans += 1;
                self.held_span = Some(datagram[..length].to_vec());
                continue;
            }
            assert_eq!(self.relay.send_to(&datagram[..length], to).unwrap(), length);
            if self.exercise_reordering && from == self.source.local_addr() && datagram[5] == 29 {
                if let Some(old_span) = self.held_span.take() {
                    // All earlier silence-only datagrams were dropped. The last
                    // one arrives twice after audio has already resumed.
                    self.relay.send_to(&old_span, to).unwrap();
                    self.relay.send_to(&old_span, to).unwrap();
                    self.released_after_resume += 1;
                }
            }
        }
    }

    fn slot(&mut self, block: &Block) -> Block {
        #[cfg(feature = "audio-latency")]
        let accepted = if self.timestamp_capture {
            self.source.push_capture_timed(
                block,
                airbridge_core::CaptureTiming {
                    time_ns: airbridge_core::monotonic_ns(),
                    uncertainty_ns: 50_000,
                },
            )
        } else {
            self.source.push_capture(block)
        };
        #[cfg(not(feature = "audio-latency"))]
        let accepted = self.source.push_capture(block);
        assert_eq!(accepted, SAMPLES);
        let end = Instant::now() + SLOT;
        while Instant::now() < end {
            self.pump();
            thread::sleep(Duration::from_micros(200));
        }
        let mut heard = [0; SAMPLES];
        #[cfg(feature = "audio-latency")]
        {
            let timing = self.sink.pull_playback_timed(&mut heard);
            if let Some(frame_offset) = timing.marker_frame() {
                let _ = self.sink.presentation_latency(
                    timing,
                    airbridge_core::DeviceFrameTime {
                        frame_offset,
                        time_ns: airbridge_core::monotonic_ns(),
                        before_ns: 100_000,
                        after_ns: 100_000,
                    },
                );
            }
        }
        #[cfg(not(feature = "audio-latency"))]
        self.sink.pull_playback(&mut heard);
        heard
    }
}

#[test]
fn artwork_survives_a_wire_loss_burst_during_generated_audio_and_controls() {
    exercise_artwork(0);
    exercise_artwork(5);
}

fn exercise_artwork(dropped: usize) {
    let mut pair = Pair::new("127.0.0.1:0".parse().unwrap());
    pair.drop_artwork = dropped;
    let track = MediaPlayer {
        id: 3,
        name: "Loopback fixture".into(),
        title: Some("Generated track".into()),
        artist: Some("Synthetic artist".into()),
        playback: MediaPlayback::Playing,
        can_play: true,
        can_pause: true,
        can_next: false,
        can_previous: false,
        can_seek_backward: false,
        can_seek_forward: false,
        can_rewind: false,
        can_fast_forward: false,
        position_ms: Some(0),
        duration_ms: Some(60_000),
        seek_token: Some(18),
    };
    let image = include_bytes!("../src/media/test-cover.jpg");
    pair.source.publish_media(vec![track.clone()]).unwrap();
    pair.source
        .publish_media_artwork(track.id, Some(image))
        .unwrap();
    let pcm = std::array::from_fn(|i| {
        let phase = (i / CHANNELS) as f32 * std::f32::consts::TAU / 48.0;
        (phase.sin() * 10_000.0) as i16
    });
    let stop = Instant::now() + Duration::from_secs(8);
    let mut requested = false;
    let mut applied_before_cover = false;
    let mut audible_blocks = 0;
    while Instant::now() < stop {
        let heard = pair.slot(&pcm);
        audible_blocks += usize::from(heard.iter().any(|s| s.unsigned_abs() > 1000));
        if !requested && pair.sink.remote_media().players.as_slice() == std::slice::from_ref(&track) {
            pair.sink
                .request_media_action(track.id, MediaAction::Pause)
                .unwrap();
            requested = true;
        }
        for control in pair.source.take_media_controls() {
            assert_eq!(control.action, MediaAction::Pause);
            pair.source
                .complete_media_control(control.request_id, MediaControlResult::Applied);
        }
        let artwork = pair.sink.remote_media_artwork(&track);
        let applied = pair.sink.media_action_status() == MediaActionStatus::Applied;
        applied_before_cover |= applied && artwork.is_none();
        if artwork.as_deref() == Some(image.as_slice()) && applied {
            assert!(requested);
            assert_eq!(pair.dropped_artwork, dropped);
            assert!(dropped == 0 || applied_before_cover);

            let sent_artwork = pair.traffic.by_kind[&31];
            assert_eq!(sent_artwork.0, 2 + dropped as u64);
            let mut track = track;
            for slot in 0..140 {
                if slot % 20 == 0 {
                    track.position_ms = Some(slot * 10);
                    track.playback = MediaPlayback::Paused;
                    pair.source.publish_media(vec![track.clone()]).unwrap();
                    pair.source
                        .publish_media_artwork(track.id, Some(image))
                        .unwrap();
                }
                let heard = pair.slot(&pcm);
                audible_blocks += usize::from(heard.iter().any(|s| s.unsigned_abs() > 1000));
            }
            assert!(audible_blocks > 100, "only {audible_blocks} audible blocks");
            assert_eq!(
                pair.sink.remote_media().players.as_slice(),
                std::slice::from_ref(&track)
            );
            assert_eq!(
                pair.sink.remote_media_artwork(&track).as_deref(),
                Some(image.as_slice())
            );
            assert_eq!(pair.traffic.by_kind[&31], sent_artwork);
            eprintln!(
                "dropped {dropped} artwork datagrams, observed {} artwork datagrams and {} IP bytes, {audible_blocks} audible PCM blocks",
                sent_artwork.0, sent_artwork.1
            );
            return;
        }
    }
    panic!(
        "cover transfer stalled after dropping {} artwork packets; wire traffic {:?}",
        pair.dropped_artwork, pair.traffic.by_kind
    );
}

// Charge the entire wire record in both directions, including clock probes,
// feedback, acknowledgements, AEAD and the IP/UDP headers on the tested family.
#[test]
fn exact_silence_uses_little_bandwidth_with_a_live_session() {
    let mut rates = Vec::new();
    for (bind, timestamp_capture) in [
        ("127.0.0.1:0", true),
        ("[::1]:0", true),
        ("127.0.0.1:0", false),
    ] {
        let mut pair = Pair::new(bind.parse().unwrap());
        pair.timestamp_capture = timestamp_capture;
        for _ in 0..45 {
            pair.slot(&[0; SAMPLES]);
        }
        pair.traffic = WireTraffic::default();
        let start = Instant::now();
        #[cfg(feature = "audio-latency")]
        let mut observed = std::collections::BTreeSet::new();
        #[cfg(feature = "audio-latency")]
        let initial = pair.source.latest_peer_presentation_snapshot().observation;
        for _ in 0..180 {
            pair.slot(&[0; SAMPLES]);
            #[cfg(feature = "audio-latency")]
            if timestamp_capture {
                let snapshot = pair.source.latest_peer_presentation_snapshot();
                if let Some(reading) = snapshot.observation {
                    assert!(reading.reading.bounds.lower_ns <= reading.reading.bounds.upper_ns);
                    if initial.is_none_or(|before| before.event.id != reading.event.id) {
                        observed.insert((snapshot.scope.epoch, reading.event.id, reading.event.source_time));
                    }
                }
            }
        }
        let elapsed = start.elapsed().as_secs_f64();
        let bps = pair.traffic.bytes as f64 * 8.0 / elapsed;
        let media_bps = pair.traffic.media_bytes as f64 * 8.0 / elapsed;
        eprintln!(
            "{bind}, timestamps={timestamp_capture}, incremental media {media_bps:.0} bit/s: {} datagrams, {} IP bytes, {:.3} s, {:.0} bit/s both directions, kinds={:?}",
            pair.traffic.packets, pair.traffic.bytes, elapsed, bps, pair.traffic.by_kind
        );
        #[cfg(feature = "audio-latency")]
        assert!(
            pair.traffic.combined_clock_replies > 1,
            "clock replies must continue through quiet traffic: {:?}",
            pair.traffic.by_kind
        );
        assert!(pair.source.has_authenticated_peer() && pair.sink.has_authenticated_peer());
        assert!(
            pair.traffic.packets > 0,
            "heartbeat traffic should be counted"
        );
        // The previous one-datagram-per-slot sender cost at least 64,800 bit/s
        // for IPv4 or 80,800 bit/s for IPv6, before tagging and control traffic.
        #[cfg(feature = "audio-latency")]
        if timestamp_capture {
            // Kind20 was retired when authenticated timing receipts moved into
            // Kind14. Require both the real wire sample shape and repeated new
            // timing observations actually authenticated by the sending peer.
            assert!(pair.traffic.presentation_samples >= 2,
                "no repeated presentation sample datagrams: {:?}", pair.traffic.by_kind);
            assert!(observed.len() >= 2,
                "sender did not qualify two new remote presentation events: {observed:?}");
        }
        rates.push(bps);
    }
    assert!(
        rates.iter().all(|&bps| bps < 36_000.0),
        "steady silence rates {rates:?}"
    );
}

#[test]
fn quietest_stereo_frames_and_resumed_audio_arrive_after_repeated_pauses() {
    check_repeated_pauses(false);
}

#[test]
fn late_duplicated_and_lost_silence_certificates_preserve_resumed_audio() {
    check_repeated_pauses(true);
}

fn check_repeated_pauses(reorder: bool) {
    let mut pair = Pair::new("127.0.0.1:0".parse().unwrap());
    pair.exercise_reordering = reorder;
    // Withhold capture timestamps so one long quiet run spans several heartbeats.
    pair.timestamp_capture = !reorder;
    let mut useful = 0;
    for (round, quiet_slots) in [1, 3, 9, 25, 125, 4, 1, 45].into_iter().enumerate() {
        for _ in 0..quiet_slots {
            pair.slot(&[0; SAMPLES]);
        }
        // The only nonzero sample in the completed capture block may be on
        // either lane, of either sign, exactly at the first or last stereo frame.
        let mut whisper = [0; SAMPLES];
        let lane = round % CHANNELS;
        let offset = if round % 4 < 2 { 0 } else { SAMPLES - CHANNELS };
        whisper[offset + lane] = if round < 4 { -1 } else { 1 };
        pair.slot(&whisper);
        let mut energy = [0_u64; CHANNELS];
        for i in 0..15 {
            let mut tone = [0; SAMPLES];
            if i < 3 {
                for (frame, stereo) in tone.chunks_exact_mut(CHANNELS).enumerate() {
                    let phase =
                        (i * (SAMPLES / CHANNELS) + frame) as f64 * 960.0 * std::f64::consts::TAU
                            / SAMPLE_RATE as f64;
                    stereo[lane] = (phase.sin() * 10000.0) as i16;
                }
            }
            for stereo in pair.slot(&tone).chunks_exact(CHANNELS) {
                for (index, sample) in stereo.iter().enumerate() {
                    energy[index] += u64::from(sample.unsigned_abs());
                }
            }
        }
        useful += 4;
        let tx = pair.source.stats();
        let rx = pair.sink.stats();
        assert_eq!(
            tx.sent_signal_packets, useful,
            "source slot lost in pause {round}"
        );
        assert_eq!(
            rx.received_signal_packets, useful,
            "receiver missed useful slot in pause {round}"
        );
        assert!(
            energy[lane] > 100_000,
            "no decoded audio on resumed channel: {energy:?}"
        );
        assert!(
            energy[lane] > energy[1 - lane] * 2,
            "wrong stereo channel in pause {round}: {energy:?}"
        );
    }
    if reorder {
        assert!(
            pair.impaired_ping_extensions > 0,
            "no piggybacked range was withheld"
        );
        assert!(
            pair.impaired_spans >= 2,
            "never exercised two independent silence records"
        );
        assert!(
            pair.released_after_resume >= 1,
            "no stale silence was delivered after audible media"
        );
    }
}

#[test]
fn simultaneous_quiet_directions_resume_on_their_own_stereo_lanes() {
    let mut pair = Pair::new("127.0.0.1:0".parse().unwrap());
    pair.timestamp_capture = false;
    let mut expected = [0; 2];
    for resumed in [[1, 0], [0, 1], [1, 1]] {
        let mut energy = [[0_u64; CHANNELS]; 2];
        for slot in 0..65 {
            let mut capture = [[0; SAMPLES]; 2];
            for (direction, block) in capture.iter_mut().enumerate() {
                if resumed[direction] == 0 {
                    continue;
                }
                if slot == 45 {
                    block[SAMPLES - CHANNELS + direction] = if direction == 0 { -1 } else { 1 };
                } else if (46..49).contains(&slot) {
                    for (frame, stereo) in block.chunks_exact_mut(CHANNELS).enumerate() {
                        let phase =
                            frame as f64 * 1000.0 * std::f64::consts::TAU / f64::from(SAMPLE_RATE);
                        stereo[direction] = (phase.sin() * 10_000.0) as i16;
                    }
                }
            }
            assert_eq!(pair.sink.push_capture(&capture[1]), SAMPLES);
            let forward = pair.slot(&capture[0]);
            let mut reverse = [0; SAMPLES];
            pair.source.pull_playback(&mut reverse);
            for (direction, output) in [forward, reverse].iter().enumerate() {
                for stereo in output.chunks_exact(CHANNELS) {
                    for (lane, sample) in stereo.iter().enumerate() {
                        energy[direction][lane] += u64::from(sample.unsigned_abs());
                    }
                }
            }
        }
        for (direction, (sender, receiver)) in
            [(&pair.source, &pair.sink), (&pair.sink, &pair.source)]
                .into_iter()
                .enumerate()
        {
            expected[direction] += 4 * resumed[direction];
            assert_eq!(sender.stats().sent_signal_packets, expected[direction]);
            assert_eq!(
                receiver.stats().received_signal_packets,
                expected[direction]
            );
            if resumed[direction] != 0 {
                let here = energy[direction];
                assert!(
                    here[direction] > 100_000 && here[direction] > 2 * here[1 - direction],
                    "direction {direction}: {here:?}"
                );
            }
        }
    }
}

#[test]
fn negotiated_opus_silence_and_low_level_return_cross_real_udp() {
    use airbridge_core::{OpusSignal, SendChannels, SendCodec, SendCodecPreference};
    for (signal, kbps) in [(OpusSignal::Music, 96), (OpusSignal::Voice, 32)] {
        let mut pair = Pair::new("127.0.0.1:0".parse().unwrap());
        pair.timestamp_capture = false;
        pair.source.set_send_codec_preference(SendCodecPreference {
            codec: SendCodec::Opus,
            opus_channels: SendChannels::Mono,
            opus_bitrate_kbps: kbps,
            opus_signal: signal,
            ..Default::default()
        }).unwrap();
        let silence = [0; SAMPLES];
        let start = Instant::now();
        while !matches!(pair.source.stats().tx_audio_encoding, Some((SendCodec::Opus, _))) {
            assert!(start.elapsed() < Duration::from_secs(3), "Opus negotiation");
            pair.slot(&silence);
        }
        for _ in 0..40 {
            pair.slot(&silence);
        }
        pair.traffic = WireTraffic::default();
        let started = Instant::now();
        for _ in 0..100 {
            pair.slot(&silence);
        }
        let elapsed = started.elapsed();
        let mut media_packets = 0;
        let mut media_udp_bytes = 0;
        for (&kind, &(packets, ip_bytes)) in &pair.traffic.by_kind {
            if matches!(kind, 22..=25 | 28..=30) {
                media_packets += packets;
                media_udp_bytes += ip_bytes - packets * pair.network_header;
            }
        }
        let total_udp_bytes = pair.traffic.bytes - pair.traffic.packets * pair.network_header;
        eprintln!("Opus {signal:?} {kbps} kb/s, {elapsed:?}, dedicated media {media_packets} datagrams {media_udp_bytes} UDP payload bytes, both directions {} datagrams {total_udp_bytes} UDP payload bytes, {} estimated IPv4 bytes, kinds with (datagrams, estimated IPv4 bytes) {:?}", pair.traffic.packets, pair.traffic.bytes, pair.traffic.by_kind);
        assert!((1..45).contains(&media_packets));
        assert!(pair.traffic.by_kind.contains_key(&28));
        let baseline = pair.sink.stats().received_signal_packets;
        let mut peak = 0.0_f64;
        for slot in 0..20 {
            let mut block = silence;
            if slot == 0 {
                block[SAMPLES - 1] = 1;
            } else if slot <= 8 {
                for (i, frame) in block.chunks_exact_mut(CHANNELS).enumerate() {
                    let phase = i as f64 * std::f64::consts::TAU / 48.0;
                    frame.fill((256.0 * phase.sin()) as i16);
                }
            }
            let mut cosine = 0.0;
            let mut sine = 0.0;
            for (i, frame) in pair.slot(&block).chunks_exact(CHANNELS).enumerate() {
                let phase = i as f64 * std::f64::consts::TAU / 48.0;
                cosine += f64::from(frame[0]) * phase.cos();
                sine += f64::from(frame[0]) * phase.sin();
            }
            peak = peak.max(2.0 * cosine.hypot(sine) / (SAMPLES / CHANNELS) as f64);
        }
        let admitted = pair.sink.stats().received_signal_packets - baseline;
        eprintln!("Opus {signal:?} return: {admitted} signal originals, 1 kHz decoded peak {peak:.2} LSB");
        assert_eq!(admitted, 9);
        assert!(peak > 40.0);
    }
}

#[test]
fn receiver_changes_only_remote_sender_over_authenticated_session() {
    use airbridge_core::{OpusSignal, SendCodecPreference};
    // The unset runtime policy intentionally prefers Auto; revision zero's
    // serialized value remains Music. Explicitly saved Music is different.
    exercise_remote_sender(None);
    exercise_remote_sender(Some(SendCodecPreference {
        opus_signal: OpusSignal::Music,
        ..Default::default()
    }));
}

fn exercise_remote_sender(initial: Option<airbridge_core::SendCodecPreference>) {
    use airbridge_core::{
        AudioPreferenceSnapshot, AudioPreferences, OpusSignal, SendCodec, SendCodecPreference,
    };

    fn persist(session: &Session, snapshot: AudioPreferenceSnapshot) {
        let ticket = session
            .mark_audio_preference_storage_unconfirmed(snapshot.context)
            .unwrap();
        session.commit_audio_preferences(snapshot, ticket).unwrap();
    }

    let mut pair = Pair::new("127.0.0.1:0".parse().unwrap());
    let source_id = "11".repeat(32);
    let sink_id = "22".repeat(32);
    let expected = initial.unwrap_or_else(SendCodecPreference::preferred_default);
    let initial_profiles = initial.map_or_else(AudioPreferences::default, |profile| {
        AudioPreferences::default().edited_codec_profile(0, profile, 0).unwrap()
            .edited_codec_profile(1, profile, 1).unwrap()
    });
    assert_eq!(expected.opus_signal, if initial.is_some() { OpusSignal::Music } else { OpusSignal::Auto });
    for (session, local, remote) in [
        (&pair.source, &source_id, &sink_id),
        (&pair.sink, &sink_id, &source_id),
    ] {
        session
            .configure_audio_preferences(local, remote, initial_profiles, true)
            .unwrap();
    }
    let start = Instant::now();
    while !pair.sink.peer_supports_codec_profiles() || !pair.source.peer_supports_codec_profiles() {
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "codec profile negotiation timed out"
        );
        pair.pump();
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(pair.source.send_codec_preference(), expected);
    assert_eq!(pair.sink.send_codec_preference(), expected);
    let target = SendCodecPreference {
        codec: SendCodec::Opus,
        opus_bitrate_kbps: 96,
        opus_signal: OpusSignal::Music,
        ..Default::default()
    };
    persist(
        &pair.sink,
        pair.sink.prepare_codec_profile_edit(0, target).unwrap(),
    );
    let start = Instant::now();
    let source_pending = loop {
        pair.pump();
        if let Some(snapshot) = pair.source.pending_audio_preferences() {
            break snapshot;
        }
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "incoming codec selection timed out"
        );
        thread::sleep(Duration::from_millis(1));
    };
    assert_eq!(
        pair.source.send_codec_preference(),
        expected
    );
    persist(&pair.source, source_pending);
    assert_eq!(pair.source.send_codec_preference(), target);
    let start = Instant::now();
    while pair.source.stats().tx_audio_encoding != Some((SendCodec::Opus, 96_000)) {
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "selected profile did not reach encoder"
        );
        pair.slot(&[128; SAMPLES]);
    }
    assert_eq!(
        pair.sink.send_codec_preference(),
        expected
    );
}
