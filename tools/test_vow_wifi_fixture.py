from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
import wave

import numpy as np

from vow_wifi_fixture import FRAMES_PER_MS, generate, read_mono, read_stereo, score


class FixtureCalibration(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.temp = TemporaryDirectory()
        cls.addClassCleanup(cls.temp.cleanup)
        cls.source_path = Path(cls.temp.name, "source.wav")
        cls.manifest = generate(cls.source_path, seconds=3, seed=721)
        cls.source = read_mono(cls.source_path)
        cls.begin, _ = cls.manifest["active_source_frames"][0]

    def receive(self, program=None, delay=3053.38):
        program = self.source if program is None else program
        observed_frames = np.arange(len(program) + round(delay)) - delay
        # Fractional hardware phase is synthetic here. It is not a clock estimate.
        return np.interp(observed_frames, np.arange(len(program)), program, left=0, right=0).astype(np.float32)

    def test_same_seed_repeats_distinct_stereo_and_exact_marker_indices(self):
        other = Path(self.temp.name, "same-seed.wav")
        self.assertEqual(generate(other, seconds=3, seed=721), self.manifest)
        with wave.open(str(other), "rb") as wav:
            pcm = np.frombuffer(wav.readframes(wav.getnframes()), dtype="<i2").reshape(-1, 2)
        self.assertTrue(np.any(pcm[:, 0] != pcm[:, 1]))
        self.assertFalse(np.any(pcm[:self.begin]))
        for ordinal, marker in enumerate(self.manifest["markers"]):
            self.assertEqual(marker["ordinal"], ordinal)
            self.assertGreaterEqual(marker["source_frame"], self.begin)

    def test_fractional_delay_does_not_create_gaps(self):
        observed = score(self.source, self.receive(), self.manifest)
        self.assertEqual(observed["continuity"]["gaps_ms"], [])
        self.assertEqual(observed["continuity"]["unscored_ms"], 0)
        details = observed["waveform_details"]
        self.assertEqual(len(details["marker_matches_frames"]), details["markers_expected"])
        for _, source, rendered, _ in details["marker_matches_frames"]:
            self.assertLessEqual(abs(rendered - source - 3053.38), 0.7)

    def test_clock_drift_and_gain_change_preserve_continuity(self):
        delay, stretch = 3053.38, 1.00017
        observed_frames = (np.arange(round(len(self.source) * stretch + delay)) - delay) / stretch
        observed = np.interp(observed_frames, np.arange(len(self.source)), self.source, left=0, right=0)
        result = score(self.source, observed.astype(np.float32) * 0.63, self.manifest)
        self.assertEqual(result["continuity"]["gaps_ms"], [])
        self.assertEqual(result["continuity"]["unscored_ms"], 0)
        for _, source, rendered, _ in result["waveform_details"]["marker_matches_frames"]:
            self.assertLessEqual(abs(rendered - source * stretch - delay), 0.7)

    def test_5_10_and_20_ms_quiet_spans_stay_separate(self):
        program = self.source.copy()
        gaps = [[155, 5], [455, 10], [755, 20]]
        for start, duration in gaps:
            first = self.begin + start * FRAMES_PER_MS
            program[first:first + duration * FRAMES_PER_MS] = 0
        observation = score(self.source, self.receive(program), self.manifest)
        self.assertEqual(observation["continuity"]["gaps_ms"], gaps)
        self.assertEqual(observation["continuity"]["unscored_ms"], 0)
        self.assertEqual(observation["waveform_details"]["quiet_ms"], gaps)

    def test_copied_audio_is_source_mismatch_even_at_unchanged_energy(self):
        program = self.source.copy()
        first = self.begin + 455 * FRAMES_PER_MS
        end = first + 20 * FRAMES_PER_MS
        offset = 135 * FRAMES_PER_MS
        program[first:end] = self.source[first - offset:end - offset]
        observation = score(self.source, self.receive(program), self.manifest)
        self.assertEqual(observation["waveform_details"]["quiet_ms"], [])
        self.assertEqual(observation["waveform_details"]["source_mismatch_ms"], [[455, 20]])

    def test_missing_anchor_span_cannot_qualify_as_observed_continuity(self):
        program = self.source.copy()
        program[self.begin + 400 * FRAMES_PER_MS:self.begin + 850 * FRAMES_PER_MS] = 0
        observation = score(self.source, self.receive(program), self.manifest)
        self.assertGreaterEqual(observation["continuity"]["unscored_ms"], 450)
        self.assertGreater(len(observation["waveform_details"]["unscored_ms"]), 0)

    def test_independent_channel_mutes_do_not_become_combined_gaps(self):
        stereo = read_stereo(self.source_path)
        program = stereo.copy()
        left = self.begin + 455 * FRAMES_PER_MS
        right = self.begin + 755 * FRAMES_PER_MS
        program[left:left + 10 * FRAMES_PER_MS, 0] = 0
        program[right:right + 20 * FRAMES_PER_MS, 1] = 0
        rendered = np.column_stack([self.receive(channel) for channel in program.T])
        result = score(stereo, rendered, self.manifest)
        self.assertEqual(result["continuity"]["gaps_ms"], [])
        details = result["channel_details"]
        self.assertEqual(details["scored_ms"], 2000)
        self.assertEqual(details["left_only_quiet_ms"], [[455, 10]])
        self.assertEqual(details["right_only_quiet_ms"], [[755, 20]])
        self.assertEqual(details["equal_channel_mono_ms"], [])

    def test_intentional_mono_has_both_channels_and_no_mute(self):
        stereo = read_stereo(self.source_path)
        rendered = np.repeat(self.receive(stereo.mean(axis=1))[:, None], 2, axis=1)
        result = score(stereo, rendered, self.manifest)
        self.assertEqual(result["continuity"]["gaps_ms"], [])
        details = result["channel_details"]
        self.assertEqual(details["equal_channel_mono_ms"], [[0, 2000]])
        self.assertEqual(details["left_only_quiet_ms"], [])
        self.assertEqual(details["right_only_quiet_ms"], [])


if __name__ == "__main__":
    unittest.main()
