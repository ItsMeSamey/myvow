from pathlib import Path
from tempfile import TemporaryDirectory
import json
import subprocess
import sys
import unittest
import wave
import numpy as np
from vow_wifi_fixture import RATE, MARKER, generate, read_mono
from vow_relative_speaker_delay import analyze


class MixedObserverCalibration(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.temp = TemporaryDirectory()
        cls.addClassCleanup(cls.temp.cleanup)
        path = Path(cls.temp.name, "generated.wav")
        cls.manifest = generate(path, seconds=2, seed=896)
        cls.reference = read_mono(path)
        cls.local = cls.shift(cls.reference, 0) + .35 * cls.shift(cls.reference, 15)
        cls.remote = cls.shift(cls.reference, 0) + .60 * cls.shift(cls.reference, 38)

    @classmethod
    def shift(cls, signal, ms):
        size = len(cls.reference) + RATE
        result = np.zeros(size)
        offset = round(ms * RATE / 1000)
        count = min(len(signal), size - offset)
        result[offset:offset + count] = signal[:count]
        return result

    def measure(self, mixed, remote=None):
        return analyze(self.reference, self.manifest, self.shift(self.local, 80),
                       self.shift(self.remote if remote is None else remote, 180), mixed)

    def test_signed_50_and_300_ms_with_levels_and_echoes(self):
        for delay in (50, -50, 300, -300):
            for local_gain, remote_gain in ((.25, 1), (1, .25)):
                with self.subTest(delay=delay, gains=(local_gain, remote_gain)):
                    local_ms = 50 if delay > 0 else 50 - delay
                    mixed = local_gain * self.shift(self.local, local_ms) + remote_gain * self.shift(self.remote, local_ms + delay)
                    result = self.measure(mixed)
                    self.assertGreaterEqual(result["matched_markers"], 8)
                    for row in result["markers"]:
                        if row["status"] == "matched":
                            self.assertAlmostEqual(row["relative_arrival_delay_ms"], delay, delta=.1)
                    self.assertIsNone(result["absolute_capture_to_speaker_latency"])
                    self.assertIsNone(result["timing_uncertainty_ms"])

    def test_equivalent_paths_are_not_labelled_by_peak_order(self):
        result = self.measure(self.shift(self.local, 50) + self.shift(self.local, 350), remote=self.local)
        self.assertEqual(result["matched_markers"], 0)
        self.assertTrue(all(row["status"] == "ambiguous_calibration_paths" for row in result["markers"]))

    def test_merged_arrivals_are_not_zero_latency(self):
        result = self.measure(self.shift(self.local + self.remote, 50))
        self.assertEqual(result["matched_markers"], 0)
        self.assertIn("merged_arrivals", {row["status"] for row in result["markers"]})

    def test_absent_receiver_and_unknown_third_path(self):
        self.assertEqual(self.measure(self.shift(self.local, 50))["matched_markers"], 0)
        mixed = self.shift(self.local, 50) + self.shift(self.remote, 100) + .8 * self.shift(self.reference, 230)
        self.assertEqual(self.measure(mixed)["matched_markers"], 0)

    def test_changed_echo_is_not_assigned_to_receiver(self):
        mixed = self.shift(self.local, 50) + .9 * self.shift(self.local, 100)
        self.assertEqual(self.measure(mixed)["matched_markers"], 0)

    def test_noisy_changed_echo_with_either_speaker_absent_is_ambiguous(self):
        for survivor in ("source", "receiver"):
            with self.subTest(survivor=survivor):
                local_echo, remote_echo = (.35, .20) if survivor == "source" else (.20, .35)
                local = self.shift(self.reference, 0) + local_echo * self.shift(self.reference, 15)
                remote = self.shift(self.reference, 0) + remote_echo * self.shift(self.reference, 38)
                surviving = local if survivor == "source" else remote
                noise = .001 * np.random.default_rng(350).normal(size=local.shape)
                mixed = self.shift(surviving, 50) + .30 * self.shift(self.reference, 350) + noise
                result = analyze(self.reference, self.manifest, self.shift(local, 80), self.shift(remote, 180), mixed)
                self.assertEqual(result["matched_markers"], 0)
                self.assertIn("ambiguous_extra_echo_or_second_speaker", result["rejection_counts"])

    def test_missing_marker_stays_in_denominator(self):
        remote = self.shift(self.remote, 100)
        ordinal = 4
        first = self.manifest["markers"][ordinal]["source_frame"] + RATE // 10
        remote[first:first + MARKER] = 0
        result = self.measure(self.shift(self.local, 50) + remote)
        self.assertEqual(result["expected_markers"], len(self.manifest["markers"]))
        self.assertIn(ordinal, result["unmatched_markers"])
        self.assertGreater(result["matched_markers"], 0)

    def test_one_recording_cli_finds_plays_with_rough_segment_times(self):
        # Each four-second segment has an unrelated, deliberately unaligned onset.
        def segment(signal, onset):
            out = np.zeros(4 * RATE)
            start = round(onset * RATE)
            count = min(len(signal), len(out) - start)
            out[start:start + count] = signal[:count]
            return out
        recording = np.concatenate((segment(self.local, .713), segment(self.remote, 1.117),
                                    segment(self.shift(self.local, 50) + self.shift(self.remote, 350), .921)))
        with TemporaryDirectory() as temp:
            directory = Path(temp)
            wav = directory / "one-microphone.wav"
            with wave.open(str(wav), "wb") as stream:
                stream.setparams((1, 2, RATE, 0, "NONE", "not compressed"))
                stream.writeframes(np.rint(recording * 32768).clip(-32768, 32767).astype("<i2").tobytes())
            manifest = directory / "reference.json"
            manifest.write_text(json.dumps(self.manifest))
            capture = directory / "capture.json"
            capture.write_text(json.dumps({"schema": 1, "generated_only": True, "recording": wav.name,
                                          **{name: {"start_seconds": n * 4, "end_seconds": (n + 1) * 4}
                                             for n, name in enumerate(("source_only", "receiver_only", "both"))}}))
            run = subprocess.run([sys.executable, "-B", str(Path(__file__).with_name("vow_relative_speaker_delay.py")),
                                  str(Path(self.temp.name, "generated.wav")), str(manifest), str(capture)],
                                 capture_output=True, text=True)
            self.assertEqual(run.returncode, 0, run.stderr)
            result = json.loads(run.stdout)
            self.assertGreaterEqual(result["matched_markers"], 8)
            self.assertAlmostEqual(result["relative_delay_ms"]["p50"], 300, delta=.1)


if __name__ == "__main__":
    unittest.main()
