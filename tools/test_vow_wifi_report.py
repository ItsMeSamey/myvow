import hashlib
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from vow_wifi_report import diagnostic_summary, generate_report


class ReportTest(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.directory = Path(scratch.name)
        self.plan = self.directory / "plan.json"

    def run_record(self, run_id, order, split="development", **changes):
        return {
            "id": run_id, "group": f"session-{order}", "order": order, "split": split,
            "pair": ["CM", "DC"], "direction": ["DC", "CM"], "condition": "ordinary",
            "medium": "wifi", "arm": "baseline", "sender_sha256": "1" * 64,
            "receiver_sha256": "2" * 64, "source_sha256": "3" * 64, "scorer_sha256": "4" * 64,
            "source_seed": order, "capture": f"{run_id}.json", **changes,
        }

    def write_plan(self, *runs):
        self.plan.write_text(json.dumps({"schema": 1, "runs": runs}), encoding="utf-8")
        return hashlib.sha256(self.plan.read_bytes()).hexdigest()

    def write_capture(self, run, **changes):
        capture = {
            "schema": 1, "outcome": "complete",
            **{name: run[name] for name in (
                "id", "sender_sha256", "receiver_sha256", "source_sha256", "scorer_sha256",
                "source_seed",
            )},
            **changes,
        }
        (self.directory / run["capture"]).write_text(json.dumps(capture), encoding="utf-8")

    def test_other_splits_are_unopened_and_test_requires_plan_receipt(self):
        development = self.run_record("development", 1)
        validation = self.run_record("validation", 2, "validation")
        blind = self.run_record("test", 3, "test", capture="held-out")
        expected = self.write_plan(development, validation, blind)
        self.write_capture(development)
        self.write_capture(validation)
        blind_path = self.directory / blind["capture"]
        blind_path.mkdir()
        read_bytes = Path.read_bytes

        def verify_read(path):
            self.assertNotEqual(path, blind_path)
            return read_bytes(path)

        with patch.object(Path, "read_bytes", verify_read):
            self.assertEqual([run["id"] for run in generate_report(self.plan, "development")["runs"]],
                             ["development"])
            self.assertEqual([run["id"] for run in generate_report(self.plan, "validation")["runs"]],
                             ["validation"])
        with self.assertRaisesRegex(ValueError, "recorded"):
            generate_report(self.plan, "test")
        with self.assertRaisesRegex(ValueError, "recorded"):
            generate_report(self.plan, "test", "0" * 64)
        self.assertEqual(generate_report(self.plan, "test", expected)["runs"][0]["outcome"], "invalid")

    def test_rejects_split_in_same_group_and_reordered_new_sessions(self):
        one = self.run_record("one", 4)
        self.write_plan(one, self.run_record("two", 4, "test", direction=["CM", "DC"]))
        with self.assertRaisesRegex(ValueError, "session group"):
            generate_report(self.plan, "development")
        self.write_plan(one, self.run_record("three", 1, "validation"))
        with self.assertRaisesRegex(ValueError, "chronological"):
            generate_report(self.plan, "development")

    def test_sparse_rtt_never_generates_audible_gap_or_latency(self):
        run = self.run_record("one", 1, diagnostics={"CM": "cm.log"})
        self.write_plan(run)
        self.write_capture(run, receiver={"missing_packets": 9, "underruns": 0})
        (self.directory / "cm.log").write_text(
            "VOWAudio event=audio_sample rtt_ms=8.0 rx_lost=0\n"
            "I/VOWAudio( 31): event=audio_spike rtt_ms=-1 rx_lost=5\n"
            "VOWAudio: event=audio_degraded rtt_ms=20.0 rx_lost=1\n",
            encoding="utf-8",
        )
        report = generate_report(self.plan, "development")
        result = report["runs"][0]
        self.assertEqual(result["receiver"]["missing_packets"], 9)
        self.assertIsNone(result["receiver"]["concealment_frames"])
        self.assertNotIn("latency", result)
        self.assertNotIn("continuity", result)
        self.assertEqual(result["latency_p99_99"]["reasons"], ["aligned_marker_timing_unavailable"])
        self.assertIsNone(result["latency_p99_99"]["observed_max_ms"])
        diagnostic = result["diagnostics"]["CM"]
        self.assertEqual(diagnostic["sampled_rtt_ms"]["p99"], 20.0)
        self.assertEqual(diagnostic["rtt_sample_count"], 2)
        self.assertEqual(diagnostic["rtt_p99_99"]["reasons"], ["selected_diagnostic_windows"])
        self.assertEqual(diagnostic["rtt_p99_99"]["observed_max_ms"], 20.0)
        self.assertEqual(diagnostic["rtt_p99_99"]["observed_count"], 2)
        self.assertIsNone(diagnostic["rtt_p99_99"]["estimate_ms"])
        self.assertEqual(result["receiver_app_timeline"]["status"], "missing")
        self.assertEqual(diagnostic["cumulative"]["same_session_intervals"], [])
        self.assertIsNone(report["strata"][0]["zero_gap_run_upper95_if_independent_groups"])

    def test_sparse_windows_and_cumulative_render_intervals_stay_separate(self):
        run = self.run_record("one", 1, diagnostics={"CM": "cm.log"})
        self.write_plan(run)
        self.write_capture(run)
        (self.directory / "cm.log").write_text(
            "VOWAudio event=link_connected session_ms=100 window_ms=0 rx_packets=0 "
            "rx_packets_total=0 render_pcm_frames_total=0 render_priming_frames_total=0 "
            "rx_original_frames_total=0 rx_repaired_frames_total=0 rx_plc_frames_total=0 "
            "render_starved_frames_total=0 playback_open=true\n"
            "VOWAudio event=audio_sample session_ms=10100 window_ms=250 rx_packets=12 "
            "rx_packets_total=480 render_pcm_frames_total=380160 render_priming_frames_total=480 "
            "rx_original_frames_total=375840 rx_repaired_frames_total=2880 rx_plc_frames_total=1440 "
            "render_starved_frames_total=960 playback_open=true\n",
            encoding="utf-8",
        )
        result = generate_report(self.plan, "development")["runs"][0]
        diag = result["diagnostics"]["CM"]
        self.assertEqual(diag["selected_windows"][1]["window_ms"], 250)
        self.assertEqual(diag["selected_windows"][1]["counter_deltas"], {"rx_packets": 12})
        interval, = diag["cumulative"]["same_session_intervals"]
        self.assertEqual((interval["from_session_ms"], interval["to_session_ms"]), (100, 10_100))
        self.assertEqual(interval["counter_deltas"]["rx_packets_total"], 480)
        self.assertEqual(interval["counter_deltas"]["rx_original_frames_total"], 375840)
        self.assertEqual(interval["counter_deltas"]["rx_repaired_frames_total"], 2880)
        self.assertEqual(interval["counter_deltas"]["rx_plc_frames_total"], 1440)
        self.assertEqual(interval["counter_deltas"]["render_starved_frames_total"], 960)
        self.assertTrue(diag["cumulative"]["snapshots"][1]["playback_open"])
        self.assertEqual(result["receiver_app_timeline"], {
            "status": "snapshot_intervals_only", "render_intervals": 1,
        })
        self.assertNotIn("continuity", result)
        self.assertNotIn("receiver", result)

    def test_uses_same_packet_schedule_from_native_and_complete_phone_rows(self):
        fields = (
            "event=audio_recovered session_ms=500 link_sample_error_permille=0 "
            "rx_packet_to_decode_wait_us=85715 rx_decode_deadline_from_intake_us=82528 "
            "rx_decode_worker_offset_us=3187 rx_decode_applied_hold_us=15000 "
            "rx_decode_buffered_packets=5 rx_decode_sample_age_ms=337"
        )
        journal = "version=1 process_start_unix_ms=31 process_start_monotonic_ns=43 "
        journal += "monotonic_ms=500 audio_session=1 "
        early = fields.replace("85715", "20").replace("82528", "25").replace("3187", "-5")
        report = diagnostic_summary("\n".join((
            f"VOWAudio: {fields}", f"{journal}{early} complete=1", f"{journal}{fields}",
            f"{journal}{fields} complete=1 complete=1",
        )))
        first, second = report["decode_schedule"]["samples"]
        self.assertEqual(first["rx_decode_deadline_from_intake_us"], 82_528)
        self.assertEqual(first["reported_link_error_permille"], 0)
        self.assertEqual(second["rx_decode_worker_offset_us"], -5)
        self.assertEqual(report["decode_schedule"]["rejected_rows"], 1)
        self.assertEqual(report["events"], {"audio_recovered": 1})

    def test_transition_ages_survive_native_and_android_journals(self):
        ages = ("tx_audio_submit_age_ms=0 rx_authenticated_audio_age_ms=1351 "
                "rx_liveness_control_age_ms=-1 rx_worker_iteration_gap_ms=4")
        transition = f"event=link_lost reason=transport_interrupted session_ms=4000 {ages} peer=private"
        journal = ("version=1 process_start_unix_ms=31 process_start_monotonic_ns=43 "
                   "monotonic_ms=4050 audio_session=2 ")
        result = diagnostic_summary("\n".join((
            f"Nov 27 12:00:00 dc vow[32]: VOWAudio {transition}",
            f"{journal}{transition} complete=1",
            f"{journal}{transition}",
            f"{journal}{transition} complete=1 complete=1",
            "VOWAudio event=link_lost session_ms=5",
            f"VOWAudio event=audio_sample {ages}",
            f"VOWAudio {transition} tx_audio_submit_age_ms=40",
            f"VOWAudio {transition.replace('=1351', '=-2')}",
        )))
        values = {"event": "link_lost", "reason": "transport_interrupted", "session_ms": 4000,
                  "tx_audio_submit_age_ms": 0, "rx_authenticated_audio_age_ms": 1351,
                  "rx_liveness_control_age_ms": -1, "rx_worker_iteration_gap_ms": 4}
        self.assertEqual(result["link_transition_ages"], [
            values, {**values, "process_start_monotonic_ns": 43, "monotonic_ms": 4050, "audio_session": 2},
        ])
        self.assertNotIn("link_transition_ages", diagnostic_summary("VOWAudio event=link_connected session_ms=0"))

    def test_rejects_partial_stale_duplicate_and_inconsistent_schedule_split(self):
        fields = (
            "VOWAudio event=audio_spike rx_packet_to_decode_wait_us=30 "
            "rx_decode_deadline_from_intake_us=-10 rx_decode_worker_offset_us=39 "
            "rx_decode_applied_hold_us=15000 rx_decode_buffered_packets=3 rx_decode_sample_age_ms=1500"
        )
        report = diagnostic_summary("\n".join((
            fields, fields.replace("_age_ms=1500", "_age_ms=1501"),
            fields.replace("offset_us=39", "offset_us=34"),
            fields.replace("_buffered_packets=3 ", ""), fields + " rx_decode_worker_offset_us=39",
        )))
        sample, = report["decode_schedule"]["samples"]
        self.assertEqual(sample["rx_decode_deadline_from_intake_us"], -10)
        self.assertEqual(report["decode_schedule"]["rejected_rows"], 4)
        self.assertNotIn("decode_schedule", diagnostic_summary(
            "VOWAudio event=audio_sample rx_packet_to_decode_wait_us=50"
        ))

    def test_worker_stall_intervals_require_process_continuity_since_connection(self):
        run = self.run_record("one", 1, diagnostics={"CM": "cm.log"})
        self.write_plan(run)
        self.write_capture(run)
        existing = "I/VOWAudio( 031):"
        replacement = "Nov 27 12:00:00 dc vow[32]: VOWAudio"
        rows = [
            (existing, "link_connected", 100, 12_000),
            ("11-27 12:00:00.000 31 50 I VOWAudio:", "audio_spike", 350, 33_125),
            (replacement, "audio_sample", 600, 61_000),
            (replacement, "audio_sample", 850, 61_000),
            (replacement, "link_connected", 950, 61_000),
            (replacement, "audio_sample", 1_200, 76_000),
            ("VOWAudio", "audio_sample", 1_450, 90_000),
            (replacement, "audio_sample", 1_700, 110_000),
        ]
        (self.directory / "cm.log").write_text("".join(
            f"{prefix} event={event} session_ms={time} window_ms=250 rx_packets_total={time} "
            f"rx_worker_stall_us_total={total} rx_worker_stall_us_delta=12000\n"
            for prefix, event, time, total in rows
        ), encoding="utf-8")

        diagnostic = generate_report(self.plan, "development")["runs"][0]["diagnostics"]["CM"]
        self.assertEqual(diagnostic["selected_windows"][1]["counter_deltas"]["rx_worker_stall_us_delta"],
                         12_000)
        self.assertEqual(diagnostic["cumulative"]["snapshots"][-1]["totals"]["rx_worker_stall_us_total"],
                         110_000)
        self.assertEqual([
            (interval["from_session_ms"], interval["to_session_ms"],
             interval["counter_deltas"].get("rx_worker_stall_us_total"),
             interval.get("receive_worker_stall_ms"))
            for interval in diagnostic["cumulative"]["same_session_intervals"]
        ], [
            (100, 350, 21_125, 21.125), (350, 600, None, None), (600, 850, None, None),
            (950, 1_200, 15_000, 15.0), (1_200, 1_450, None, None), (1_450, 1_700, None, None),
        ])

    def test_unpaired_totals_and_reset_boundaries_are_retained(self):
        run = self.run_record("one", 1, diagnostics={"CM": "cm.log"})
        self.write_plan(run)
        # Missing capture JSON keeps this a bounded incomplete app-only observation.
        rows = [
            ("audio_sample", 600, 10), ("audio_sample", 1_200, 20),
            ("link_connected", 1_500, 20), ("audio_sample", 1_900, 30),
            ("audio_sample", 2_100, 25), ("audio_sample", 2_500, 27),
            ("link_connected", 3_000, 0), ("audio_sample", 3_100, 10),
            ("audio_sample", 3_050, 12), ("link_lost", 3_200, 14),
            ("audio_sample", 5_000, 24),
        ]
        (self.directory / "cm.log").write_text("".join(
            f"VOWAudio event={event} session_ms={time} rx_packets_total={count}\n"
            for event, time, count in rows
        ), encoding="utf-8")
        result = generate_report(self.plan, "development")["runs"][0]
        self.assertEqual(result["outcome"], "incomplete")
        cumulative = result["diagnostics"]["CM"]["cumulative"]
        self.assertEqual(len(cumulative["snapshots"]), len(rows))
        self.assertIsNone(cumulative["snapshots"][0]["segment"])
        self.assertIsNone(cumulative["snapshots"][-1]["segment"])
        intervals = cumulative["same_session_intervals"]
        self.assertEqual([(i["from_session_ms"], i["to_session_ms"]) for i in intervals],
                         [(1_500, 1_900), (3_000, 3_100)])
        self.assertEqual(cumulative["breaks"], {"counter_regression": 1, "nonincreasing_session_time": 1})
        self.assertEqual(result["receiver_app_timeline"]["status"], "missing")

    def test_marker_coverage_latency_and_gaps_are_independent(self):
        run = self.run_record("one", 1)
        self.write_plan(run)
        self.write_capture(
            run,
            receiver={"missing_packets": 17, "concealment_frames": 480, "underruns": 1},
            continuity={"evidence": "generated_waveform", "duration_ms": 1000, "unscored_ms": 10,
                        "gaps_ms": [[200, 12], [800, 8]]},
            latency={"reference": "bounded_capture_to_render", "uncertainty_ms": 1.5,
                     "expected_markers": 3, "matched": [[0, 100, 130], [2, 800, 854]]},
        )
        report = generate_report(self.plan, "development")
        result = report["runs"][0]
        self.assertEqual(result["receiver"]["concealment_frames"], 480)
        self.assertEqual(result["continuity"]["gap_count"], 2)
        self.assertEqual(result["continuity"]["gap_ms"], 20)
        self.assertEqual(result["continuity"]["longest_gap_ms"], 12)
        self.assertAlmostEqual(result["latency"]["matched_fraction"], 2 / 3)
        self.assertEqual(result["latency"]["matched_latency_ms"]["p50"], 42)
        self.assertEqual(result["latency"]["lower_ms"]["p99"], 52.5)
        self.assertEqual(result["latency"]["upper_ms"]["p99"], 55.5)
        stratum = report["strata"][0]
        self.assertEqual(stratum["fully_observed_generated_waveform_runs"], 0)
        self.assertEqual(stratum["waveform_observed_ms"], 990)
        self.assertEqual(stratum["waveform_gap_events"], 2)
        self.assertIsNone(stratum["zero_gap_run_upper95_if_independent_groups"])
        tail = stratum["latency_by_reference"]["bounded_capture_to_render"]["latency_p99_99"]
        self.assertEqual(tail["observed_max_ms"], 54)
        self.assertEqual(tail["observed_count"], 2)
        self.assertIn("incomplete_marker_coverage", tail["reasons"])
        self.assertEqual(tail, result["latency_p99_99"])

    def test_many_correlated_markers_do_not_qualify_for_p99_99(self):
        run = self.run_record("one", 1)
        self.write_plan(run)
        observed = 30_000
        markers = [[i, i * 100, i * 100 + (120 if i == 10 else 40)] for i in range(observed)]
        self.write_capture(
            run, latency={"reference": "common_observer_output", "uncertainty_ms": 0.5,
                          "expected_markers": observed, "matched": markers},
        )
        report = generate_report(self.plan, "development")
        result = report["runs"][0]
        self.assertEqual(result["latency"]["matched_latency_ms"]["p99"], 40)
        self.assertEqual(result["latency"]["matched_latency_ms"]["max"], 120)
        tail = result["latency_p99_99"]
        self.assertIsNone(tail["estimate_ms"])
        self.assertEqual(tail["status"], "insufficient_exposure")
        self.assertEqual(tail["observed_count"], observed)
        self.assertEqual(tail["observed_max_ms"], 120)
        self.assertEqual(tail["observed_session_groups"], 1)
        self.assertEqual(tail["min_independent_trials_for_95pct_tail_exposure"], 29_956)
        self.assertEqual(tail["reasons"], ["independent_trials_unverified", "too_few_session_groups"])

    def test_zero_gap_bound_uses_session_groups_and_retains_failure(self):
        wave = {"evidence": "generated_waveform", "duration_ms": 1000, "unscored_ms": 0, "gaps_ms": []}
        one = self.run_record("one", 1)
        repeat = self.run_record("repeat", 1)
        two = self.run_record("two", 2)
        self.write_plan(one, repeat, two)
        for run in (one, repeat, two):
            self.write_capture(run, continuity=wave)
        stratum = generate_report(self.plan, "development")["strata"][0]
        self.assertEqual(stratum["planned_groups"], 2)
        self.assertAlmostEqual(stratum["zero_gap_run_upper95_if_independent_groups"], 1 - .05**.5)
        self.write_capture(two, outcome="failed", reason="route_failed")
        report = generate_report(self.plan, "development")
        self.assertEqual(report["runs"][-1]["reason"], "route_failed")
        self.assertEqual(report["strata"][0]["outcomes"], {"complete": 2, "failed": 1})
        self.assertIsNone(report["strata"][0]["zero_gap_run_upper95_if_independent_groups"])
        (self.directory / two["capture"]).unlink()
        self.assertEqual(generate_report(self.plan, "development")["runs"][-1]["reason"], "capture_missing")

    def test_rejects_invalid_bounds_and_reused_marker(self):
        run = self.run_record("one", 1)
        self.write_plan(run)
        for matched, reason in (
            ([[0, 5, 0]], "precedes source"),
            ([[0, 1, 1], [0, 1, 2]], "repeated matched marker"),
            ([[2, 0, 1]], "unknown or repeated matched marker"),
        ):
            self.write_capture(run, latency={"reference": "common_observer_output",
                                             "uncertainty_ms": 0.5, "expected_markers": 1,
                                             "matched": matched})
            result = generate_report(self.plan, "development")["runs"][0]
            self.assertEqual(result["outcome"], "invalid")
            self.assertIn(reason, result["reason"])

    def test_full_unsigned_seed_and_null_clock_output(self):
        run = self.run_record("one", 1, source_seed=2**64 - 1)
        self.write_plan(run)
        self.write_capture(run, outcome="incomplete", reason="clock_unavailable", latency=None)
        report = generate_report(self.plan, "development")
        self.assertEqual(report["runs"][0]["outcome"], "incomplete")
        self.assertEqual(report["runs"][0]["source_seed"], 2**64 - 1)
        self.assertNotIn("latency", report["runs"][0])
        self.write_capture(run, latency={})
        self.assertEqual(generate_report(self.plan, "development")["runs"][0]["outcome"], "invalid")
        self.write_plan(self.run_record("one", 1, source_seed=2**64))
        with self.assertRaisesRegex(ValueError, "invalid source seed"):
            generate_report(self.plan, "development")

    def test_extreme_tail_retains_partial_run_max_within_timing_reference(self):
        observer = self.run_record("observer", 1)
        callback = self.run_record("callback", 2)
        self.write_plan(observer, callback)
        self.write_capture(
            observer, outcome="incomplete", reason="route_changed",
            latency={"reference": "common_observer_output", "uncertainty_ms": 0,
                     "expected_markers": 2, "matched": [[0, 100, 370]]},
        )
        self.write_capture(
            callback, latency={"reference": "bounded_capture_to_render", "uncertainty_ms": 5,
                               "expected_markers": 1, "matched": [[0, 100, 135]]},
        )
        summaries = generate_report(self.plan, "development")["strata"][0]["latency_by_reference"]
        self.assertIsNone(summaries["common_observer_output"]["median_of_full_marker_run_quantiles_ms"])
        physical = summaries["common_observer_output"]["latency_p99_99"]
        self.assertEqual(physical["observed_max_ms"], 270)
        self.assertIn("incomplete_run_coverage", physical["reasons"])
        self.assertEqual(summaries["bounded_capture_to_render"]["latency_p99_99"]["observed_max_ms"], 35)


if __name__ == "__main__":
    unittest.main()
