# VOW Wi-Fi measurement

`vow_wifi_report.py` reads a plan and metric-only captures. It uses Python 3.9 or newer and the standard library. Use generated audio routed only to VOW. Verify the device roles, Wi-Fi path, output route, and build hashes at collection.

Start with a JSON object containing `schema: 1` and a `runs` array. Each row has these fields.

| Fields | Value |
| --- | --- |
| `id`, `group`, `order` | Unique run ID, session ID shared by all its repeats, directions, and arms, and integer chronology shared by that session |
| `split` | `development`, `validation`, or `test`, in acquisition order |
| `pair`, `direction` | Two endpoint labels, with the sender first in `direction`, for example `["DC", "CM"]` |
| `medium`, `condition`, `arm` | `wifi` for real runs or `replay` for offline replay, a condition label, and an implementation label |
| `sender_sha256`, `receiver_sha256` | SHA-256 of the exact installed artifacts |
| `source_sha256`, `source_seed`, `scorer_sha256` | Stimulus digest, seed, and scoring implementation and settings digest |
| `capture` | Unique capture JSON path relative to the plan |
| `diagnostics` | Optional map from endpoint label to its unique app-only `VOWAudio` log path |

Tune on development captures and choose among predefined variants on validation captures. Reserve independent groups for final testing. Record the exact final plan's SHA-256 before test collection, after freezing builds and measurement settings. Keep test captures with an independent operator. The reporter opens only the selected split's capture paths.

## Stimulus and timing

```sh
python3 tools/vow_wifi_fixture.py generate reference.wav reference.json --seed 721 --seconds 180
python3 tools/vow_wifi_fixture.py score reference.wav reference.json --generated-only-output receiver.wav > waveform.json
python3 tools/vow_wifi_clock.py timestamps.json > aligned.json
```

The waveform tool needs NumPy. It generates stereo PCM16 at 48 kHz and binds the manifest to the exact reference bytes. Its 5 ms source-aligned checks cover silence and source mismatch, and report unmatched spans as unscored. Keep its marker ordinals and frame positions for later timing reference. An aligned waveform alone gives no physical time origin across endpoints.

Stereo scoring also reports `channel_details` for left-only silence, right-only silence, and equal-channel mono spans. Keep those intervals alongside the combined waveform metrics. Codec or route evidence is required to determine why a mono span occurred.

The clock tool takes paired local monotonic timestamps from a single run. Verify independent bounds on clock drift and event timing. Pass the resulting `latency` field through to the capture. A null result reflects missing timing evidence. Use the app-clock method only for source-to-render timing.

The installed VOW diagnostic feed currently provides sparse counters and RTT samples. Bounded app timing still requires an on-device feed of the four exchange timestamps and tagged source and render markers. For physical latency, use a common observer of the source and output.

## Capture

Repeat `schema: 1`, `id`, all four digests, and `source_seed`. Set `outcome` to `complete`, `failed`, or `incomplete`. For the last two include a short `reason` token such as `route_failed` or `audio_reference_unavailable`.

- Optional `sender` and `receiver` contain aggregate deltas over one uninterrupted interval. Use the reporter's `SENDER_COUNTERS` and `RECEIVER_COUNTERS` names. Unknown counters appear as null. Sparse event log windows cannot supply complete deltas.
- Optional `continuity` includes `evidence` (`generated_waveform` or `render_slots`), `duration_ms`, `unscored_ms`, and ordered `gaps_ms` rows `[start_ms, length_ms]`. Exclude warmup, teardown, and deliberate source silence when choosing the scoring interval. Unscored intervals lack dropout evidence.
- Optional `latency` includes `reference`, `uncertainty_ms`, `expected_markers`, and `matched` rows `[ordinal, aligned_source_ms, aligned_output_ms]` on one elapsed time axis. Use `common_observer_output` for aligned sender and physical receiver output, or `bounded_capture_to_render` for aligned app callback timings. Include timing uncertainty as a conservative half-width.

## Relative speaker delay with one microphone

`vow_relative_speaker_delay.py` uses a single microphone to estimate how much
later a generated marker reaches the listener from the receiving speaker. A
negative value means the receiving speaker was heard first. Absolute latency
from application capture to speaker output requires a separate source reference.

Use a phone or PC microphone that can hear both speakers. Play the same test
file three times, keeping the devices, speaker levels and recording settings fixed.

1. Play the reference through the source speaker alone.
2. Play it through the receiving speaker alone.
3. Play it once on the source with VOW forwarding to the receiving speaker, so
   both speakers reproduce the same event.

Keep about half a second of quiet at each end of each play. Use only the
generated sound and keep each speaker's signal path the same as in the combined
take. The analyzer locates the onset within each roughly labelled segment.
You can record each play separately and join the PCM samples in the same order.
Keep the combined take uninterrupted so both arrivals share one clock. Preserve
the original sample spacing and turn the microphone off between takes.

Export a 48 kHz PCM16 WAV. For multichannel input, select one microphone with
`"channel": 0` (or the appropriate index). Put `capture.json` next to the
recording. The example assumes that each five-second play fits within one of
three eight-second intervals. Adjust the ranges to match your recording.

```json
{
  "schema": 1,
  "generated_only": true,
  "recording": "observer.wav",
  "source_only": {"start_seconds": 0, "end_seconds": 8},
  "receiver_only": {"start_seconds": 8, "end_seconds": 16},
  "both": {"start_seconds": 16, "end_seconds": 24}
}
```

```sh
python3 tools/vow_relative_speaker_delay.py reference.wav reference.json capture.json > relative-delay.json
python3 -B -m unittest discover -s tools -p 'test_vow_relative_speaker_delay.py'
```

The analyzer compares the signature of each solo speaker with the combined take.
It also tests whether one speaker plus an echo explains the observation. It
reports a signed delay only for distinguishable arrivals 2–375 ms apart. Exit
status zero means at least one marker matched. Check the coverage, unmatched
marker IDs and rejection reasons alongside the delay.

The estimate includes differences in speaker playback delay and distance to the
microphone. A calibration can lock onto a room reflection. Moving a device,
changing gain or echo cancellation, or clipping the recording can change the
result. A new reflection that closely resembles the other speaker can yield a
false delay. Keep such a result provisional until corroborated independently.
The roughly 820 ms fitting window measures identifiable markers. Assess gaps
between markers separately with the waveform continuity scorer.

## Interpreting app logs

Within one uninterrupted native session, subtract adjacent `*_total` counters for cumulative changes. Packet delta fields refer to `window_ms` and may skip activity between printed rows. `rx_finalized_missing_packets_total` counts undecodable packets and estimates missing packets that did not arrive within the late-classification grace period. `rx_late_packets_total` counts arrivals classified as late within that grace period. Neither measures radio packet loss.

Use a continuous app-only log from one endpoint per file. The reporter keeps `selected_windows` separate from `cumulative` snapshots and same-session intervals. It pairs cumulative counters after a recorded link connection, with strictly increasing session time and nondecreasing common counters. A disconnect, missing counter row, or regression ends pairing until a fresh connection. Unpaired totals remain visible. The intervals contain raw differences and their native session times.

`rx_worker_stall_us_total` sums receiver-worker intervals of at least 12 ms after an iteration with an active decoder and the 4 ms receive wait set. It counts each qualifying interval's full duration. `rx_worker_stall_us_delta` covers only the diagnostic's selected sampling window. Both counters are in microseconds. The report also expresses paired cumulative changes as `receive_worker_stall_ms`. Preserve process IDs in the log prefix with Android logcat `brief` or `threadtime`, or desktop journal `short`. Worker stall pairing requires a recorded link and a consistent process ID. Worker timing can include delayed wakeups and local processing. It cannot attribute loss to Wi-Fi or establish audible dropout.

On `link_lost`, `tx_audio_submit_age_ms` measures the time from the last successful local audio submission to the transition cutoff. `rx_authenticated_audio_age_ms` and `rx_liveness_control_age_ms` use the time the receive worker handled the corresponding authenticated input. `rx_worker_iteration_gap_ms` is the longer of the latest start-to-start iteration interval and the time spent in the current iteration. It includes application work and OS waits. New authentication clears prior observations. A value of `-1` means the age was unavailable at the cutoff. For example, an audio submission that completes after the cutoff can replace the previous timestamp before the snapshot is read, even if the earlier submission succeeded. A value of `0` is a measured age under one millisecond.

`decode_schedule` shows sampled packet waits from native `VOWAudio` rows or complete Android journal records. For each packet, the signed scheduled wait plus worker offset must match the measured wait within 1 µs. The hold, encoded queue depth and age come from the same sample. Recent link error describes the surrounding diagnostic window. Multiple rows can carry the same packet sample. The split measures time before decode.

The app and peer quality report associates original packet outcomes by source sequence. Each 250 ms reporting boundary freezes a cohort, including proven intervening holes. A delayed loss retains that cohort's received denominator. Unresolved or invalid evidence never becomes an invented zero or total-loss value. Cohorts expire 750 ms after their first observation, and publishing a newer cohort retires older unresolved cohorts. A delayed report is not an instantaneous source-time measurement. Both 10 ms and 20 ms packets count once each; duplicates and exact recovery do not add originals. This primary-delivery fraction excludes invalid codec content and cannot measure audible gaps.

The four-byte audio feedback retains separate decoded-slot adaptation and primary-delivery report fields. The latter carries a fresh value (0–1000), unchanged (65534), or unavailable (65535). Unchanged preserves the existing value and its original timestamp at both endpoints; it never renews the 750 ms report freshness. Idle and resets clear evidence. Both endpoints must use this report definition. This field supplies displayed error and media snapshot pacing, including the existing 30-per-mille threshold. Audio bitrate and repair credit/severity continue to use the separate decoded-slot feedback with its ten-outcome minimum.

`rx_cohort_error_permille` and `rx_cohort_age_ms` are one atomic local cohort observation and its age from the first observed source in that cohort, not from publication. They retain the existing diagnostic stage's 1500 ms age limit. A newly published cohort is always younger than 750 ms; peer receipt time cannot encode that source age in the existing report format. `rx_error_permille` remains raw receive/late/finalized-counter window arithmetic and can split delayed outcomes from earlier received counts. Do not substitute that diagnostic ratio for the corrected cohort rate or infer a unique source history from it. All cumulative receive and decode evidence remains unchanged.

`rx_original_frames_total`, `rx_repaired_frames_total`, and `rx_plc_frames_total` count 48 kHz PCM frames before retiming. They describe valid original source, valid repaired source, and concealment at the actual decode decision. The worker can decode after the scheduled deadline. `rx_repeat_frames_total` and `rx_history_frames_total` separate exact source recovered from a standalone repeat and from a later carrier's embedded history. `rx_repair_after_deadline_frames_total` is the subset of those repairs whose carrier arrived after the scheduled source deadline. A timely carrier does not prove timely output. Missing-original counters can increase even when exact repair succeeds; these overlapping totals must not be added as distinct source outcomes or subtracted to claim timely-output success.

`tx_primary_wire_bytes_total` counts successful primary-carrier submissions, including embedded history, fixed IP/UDP headers, encrypted framing, codec headers and any timing tag. `tx_repeat_wire_bytes_total` and `tx_repeat_packets_total` count successful standalone repeat submissions. These bytes exclude link-layer overhead and control traffic; successful submission does not prove delivery. `tx_history_payload_bytes_total` is the history-format prefix and copied payload already included in primary-carrier bytes. Total audio bytes are primary-carrier bytes plus repeat bytes. `tx_repeat_deadline_expired_total` counts pending repeats retired by an explicit live-source scheduler deadline check; new-audio and source-change cancellations do not count, including those that replace a copy before its deadline is checked.

These cumulative fields belong to the native session and survive peer reauthentication. Compare only observations from the same process and native session; reset a delta segment on counter regression, preserve missing values as unavailable, and retain the source revision. Individual atomic totals can be observed across an update boundary. Their subset relationships describe completed events, not an atomic per-source outcome snapshot.

`rx_reorder_discarded_slots_total` counts accepted 10 ms source slots discarded through reanchor or the direct receipt-expiry gate. `rx_direct_expiry_discarded_slots_total` is the subset retired by that gate. Reanchor can also discard old accepted blocks, so the difference does not by itself establish capacity pressure. `render_pcm_frames_total` counts frames obtained from the app queue for output. `render_priming_frames_total` and `render_starved_frames_total` count app zero-fill frames before the route's receive buffer first fills and afterward. These frame totals exclude closed-route drains on desktop. Zero fill can occur during an ordinary sender pause. `playback_open` reports the application's output stream or worker route, and the app counters cannot establish an OS mixer underrun or what was heard.

`receiver_app_timeline` reports whether usable render-counter snapshot intervals were captured on the receiving endpoint. A missing timeline leaves receive timing unknown. Snapshot intervals measure app-side counter progress only. Use independent generated-waveform or marker evidence for dropout and latency scoring.

## Report

```sh
python3 tools/vow_wifi_report.py plan.json --split development > development.json
python3 tools/vow_wifi_report.py plan.json --split validation > validation.json
python3 tools/vow_wifi_report.py plan.json --split test --frozen-plan-sha256 RECORDED_SHA256 > test.json
python3 -B -m unittest discover -s tools -p 'test_vow_wifi_*.py'
```

Every report retains failed, invalid, and missing runs and returns a nonzero status for them. Sampled round-trip estimates stay separate from marker latency. Compare dropout and coverage first, then compare latency across like conditions and references. The zero-event bound assumes independent groups and requires full waveform coverage and zero observed gaps in every planned run in that stratum.

The P99.99 fields report the observed maximum and count alongside an `insufficient_exposure` status. Failed or incomplete trials can contribute confirmed timings to that maximum. The input describes acquisition groups and matched markers, so it cannot establish independent samples or full timing coverage for this tail. With independent observations from a stable distribution, 29,956 trials give about a 95% chance of observing at least one value beyond the true P99.99. Estimating it precisely takes stronger exposure. Selected diagnostic RTT windows and correlated markers cannot establish this result.
