import unittest

from vow_wifi_clock import NS_PER_MS, align_markers
from vow_wifi_report import latency_summary


def capture(exchanges, *, source=100, receiver=170, age_ms=900, drift_ppm=0):
    return {
        "schema": 1,
        "relative_drift_ppm": drift_ppm,
        "exchange_stamp_error_ns": 0,
        "marker_pair_error_ns": 0,
        "max_exchange_age_ns": age_ms * NS_PER_MS,
        "source_markers": [[0, source * NS_PER_MS], [1, (source + 10) * NS_PER_MS]],
        "receiver_markers": [[0, receiver * NS_PER_MS]],
        "exchanges": [[value * NS_PER_MS for value in row] for row in exchanges],
    }


class ClockAlignmentTests(unittest.TestCase):
    def test_opposing_asymmetries_identify_offset_with_narrow_bounds(self):
        # Both trips have 15 ms elapsed, but request/return asymmetry reverses.
        # A true +50 ms offset lies in [37, 51] and [49, 63].
        result = align_markers(capture([[20, 71, 72, 35], [200, 263, 264, 215]]))
        latency = result["latency"]
        self.assertEqual(latency["matched"], [[0, 0.0, 20.0]])
        self.assertAlmostEqual(latency["uncertainty_ms"], 1.000001)
        self.assertEqual(result["clock"]["excluded"], {"1": "marker_missing"})
        summary = latency_summary(latency)
        self.assertEqual(summary["matched_fraction"], 0.5)
        self.assertAlmostEqual(summary["upper_ms"]["p99"], 21.000001)

    def test_consistently_asymmetric_link_keeps_clock_uncertainty(self):
        result = align_markers(capture([[20, 71, 72, 35], [200, 251, 252, 215]]))
        latency = result["latency"]
        self.assertEqual(latency["matched"], [[0, 0.0, 26.0]])
        self.assertAlmostEqual(latency["uncertainty_ms"], 7.000001)
        self.assertLessEqual(26 - latency["uncertainty_ms"], 20)
        self.assertGreaterEqual(26 + latency["uncertainty_ms"], 20)

    def test_timing_error_and_drift_widen_bounds(self):
        data = capture([[20, 71, 72, 35], [200, 263, 264, 215]], drift_ppm=1_000)
        data["exchange_stamp_error_ns"] = 100_000
        data["marker_pair_error_ns"] = 250_000
        result = align_markers(data)
        self.assertAlmostEqual(result["latency"]["uncertainty_ms"], 1.546851)

    def test_brackets_cover_known_moving_clock(self):
        def receiver_clock(sender_time_ns):
            return sender_time_ns + 50 * NS_PER_MS + sender_time_ns // 2_000

        data = capture([], age_ms=3_000, drift_ppm=500)
        for sent_ms, forward_ms, backward_ms in [(100, 1, 13), (3_000, 13, 1)]:
            handled = (sent_ms + forward_ms) * NS_PER_MS
            data["exchanges"].append([
                sent_ms * NS_PER_MS, receiver_clock(handled),
                receiver_clock(handled + NS_PER_MS),
                handled + (1 + backward_ms) * NS_PER_MS,
            ])
        data["source_markers"] = [[0, 1_500 * NS_PER_MS]]
        data["receiver_markers"] = [[0, receiver_clock(1_550 * NS_PER_MS)]]
        summary = latency_summary(align_markers(data)["latency"])
        self.assertLessEqual(summary["lower_ms"]["p50"], 50)
        self.assertGreaterEqual(summary["upper_ms"]["p50"], 50)

    def test_returns_missing_bracket_instead_of_imputing_from_stale_probes(self):
        data = capture([[20, 71, 72, 35], [200, 263, 264, 215]], age_ms=96)
        result = align_markers(data)
        self.assertIsNone(result["latency"])
        self.assertEqual(result["clock"]["excluded"], {
            "0": "no_local_clock_bracket", "1": "marker_missing",
        })

    def test_conflicting_probes_do_not_produce_latency(self):
        data = capture([[20, 71, 72, 35], [200, 283, 284, 215]])
        result = align_markers(data)
        self.assertIsNone(result["latency"])
        self.assertEqual(result["clock"]["excluded"]["0"], "inconsistent_clock_bounds")

    def test_unexplainable_early_receiver_marker_is_excluded(self):
        data = capture([[20, 71, 72, 35], [200, 263, 264, 215]], source=160)
        result = align_markers(data)
        self.assertIsNone(result["latency"])
        self.assertEqual(result["clock"]["excluded"]["0"], "output_precedes_source")

    def test_early_midpoint_within_uncertainty_rebases_both_clocks(self):
        data = capture([[20, 71, 72, 35], [200, 251, 252, 215]], source=130)
        latency = align_markers(data)["latency"]
        self.assertEqual(latency["matched"], [[0, 4.0, 0.0]])
        self.assertAlmostEqual(latency_summary(latency)["upper_ms"]["p99"], 3.000001)


if __name__ == "__main__":
    unittest.main()
