#!/usr/bin/env python3
"""Offline relative speaker arrival timing from calibrated generated-only audio."""

import argparse
from collections import Counter
import json
from pathlib import Path
import wave

import numpy as np

from vow_wifi_fixture import RATE, MARKER, correlations, marker_matches, read_mono, sha256
from vow_wifi_report import quantiles

STEP = 8
PAD = RATE * 2 // 5
WINDOW = 2 * PAD + MARKER
MIN_SEPARATION = RATE // 500
MAX_SEPARATION = RATE * 3 // 8


def read_observer(path, channel=None):
    with wave.open(str(path), "rb") as wav:
        channels = wav.getnchannels()
        if wav.getsampwidth() != 2 or wav.getframerate() != RATE:
            raise ValueError("observer must be 48 kHz PCM16 WAV")
        if channels != 1 and channel is None:
            raise ValueError("select an observer channel explicitly for a multichannel WAV")
        channel = 0 if channel is None else channel
        if type(channel) is not int or not 0 <= channel < channels:
            raise ValueError("observer channel is out of range")
        pcm = np.frombuffer(wav.readframes(wav.getnframes()), dtype="<i2")
    return pcm.reshape(-1, channels)[:, channel].astype(np.float64) / 32768


def estimate_offset(reference, observed, manifest):
    """Find an approximate play origin; segment boundaries need not be precise."""
    start = manifest["active_source_frames"][0][0]
    template = reference[start:start + RATE * 2 // 5]
    scores = correlations(observed[::STEP], template[::STEP])
    if not len(scores) or float(np.max(scores)) < 0.35:
        return None
    return int(np.argmax(scores)) * STEP - start


def peaks(template, observed, expected, radius):
    first = max(0, expected - radius)
    last = min(len(observed), expected + radius + len(template))
    scores = correlations(observed[first:last:STEP], template[::STEP])
    found = []
    # The loudest copy is not necessarily local. Retain competing peaks.
    for _ in range(8):
        if not len(scores):
            break
        index = int(np.argmax(scores))
        if scores[index] < 0.06:
            break
        coarse = first + index * STEP
        left = max(first, coarse - STEP + 1)
        right = min(last, coarse + STEP + len(template))
        refined = correlations(observed[left:right], template)
        found.append(left + int(np.argmax(refined)))
        exclusion = RATE // 1000 // STEP
        scores[max(0, index - exclusion):index + exclusion + 1] = -1
    return found


def fit_pair(local, remote, mixed, first, second):
    begin, end = max(first, second), min(first + len(local), second + len(remote))
    if end - begin < MARKER or begin < 0 or end > len(mixed):
        return None
    a = local[begin - first:end - first:STEP]
    b = remote[begin - second:end - second:STEP]
    y = mixed[begin:end:STEP]
    design = np.column_stack((a, b, np.ones(len(a))))
    gains, _, _, _ = np.linalg.lstsq(design, y, rcond=None)
    energy = float(np.mean((y - y.mean()) ** 2))
    if energy < 1e-8 or gains[0] <= 0 or gains[1] <= 0:
        return None
    error = float(np.sqrt(np.mean((y - design @ gains) ** 2) / energy))
    contributions = [float(gains[i] * np.std(v) / np.sqrt(energy)) for i, v in enumerate((a, b))]
    return error, first, second, gains, contributions


def marker_error(local, remote, mixed, fit, path):
    _, first, second, gains, _ = fit
    start = (first, second)[path] + PAD
    stop = start + MARKER
    if start < max(first, second) or stop > min(first + len(local), second + len(remote)):
        return None
    own = (local, remote)[path][PAD:PAD + MARKER] * gains[path]
    other_start = start - (second, first)[path]
    other = (remote, local)[path][other_start:other_start + MARKER] * gains[1 - path]
    residual = mixed[start:stop] - other - gains[2] - own
    energy = float(np.mean(own ** 2))
    return float(np.sqrt(np.mean(residual ** 2) / energy)) if energy > 1e-8 else None


def competing_echo_error(local, remote, dry, mixed, best):
    """Either speaker might be absent, with a changed echo making a second peak."""
    _, first, second, _, _ = best
    errors = []
    for a, b in ((local, local), (local, dry), (remote, remote), (dry, remote)):
        fit = fit_pair(a, b, mixed, first, second)
        if fit is not None:
            errors.append(fit[0])
    return min(errors, default=float("inf"))


def analyze(reference, manifest, source_only, receiver_only, mixed, *, offsets=(0, 0, 0), radius=RATE // 2):
    """Offsets align repeated plays; only both arrivals share a timing epoch."""
    if len(offsets) != 3 or not 0 < radius <= RATE // 2:
        raise ValueError("three offsets and a search radius in (0, 500] ms are required")
    if len(reference) != manifest["frames"] or manifest["sample_rate"] != RATE:
        raise ValueError("reference dimensions do not match manifest")
    markers = manifest["markers"]
    calibration, calibration_ambiguous = [], []
    for signal, offset in zip((source_only, receiver_only), offsets):
        matches = marker_matches(reference, signal, markers, offset, radius) if offset is not None else []
        # A marker-specific echo must not change the calibrated arrival feature.
        center = round(float(np.median([dst - src for _, src, dst, _ in matches]))) if matches else 0
        calibration.append({ordinal: src + center for ordinal, src, dst, _ in matches
                            if abs(dst - src - center) <= RATE // 500})
        calibration_ambiguous.append({ordinal for ordinal, src, dst, _ in matches
                                     if abs(dst - src - center) > RATE // 500})
    results, delays = [], []
    for marker in markers:
        ordinal = marker["ordinal"]
        row = {"ordinal": ordinal}
        if ordinal not in calibration[0] or ordinal not in calibration[1]:
            row["status"] = ("calibration_arrival_ambiguous" if any(ordinal in values for values in calibration_ambiguous)
                             else "calibration_marker_missing")
            results.append(row)
            continue
        if offsets[2] is None:
            row["status"] = "mixed_reference_unavailable"
            results.append(row)
            continue
        templates = []
        for signal, positions in zip((source_only, receiver_only), calibration):
            start = positions[ordinal] - PAD
            templates.append(signal[start:start + WINDOW] if start >= 0 else np.empty(0))
        if any(len(template) != WINDOW for template in templates):
            row["status"] = "calibration_window_missing"
            results.append(row)
            continue
        local, remote = templates
        similarity = float(np.corrcoef(local[::STEP], remote[::STEP])[0, 1])
        if not np.isfinite(similarity) or abs(similarity) >= 0.97:
            row["status"] = "ambiguous_calibration_paths"
            results.append(row)
            continue
        expected = marker["source_frame"] + offsets[2] - PAD
        local_peaks = peaks(local, mixed, expected, radius)
        remote_peaks = peaks(remote, mixed, expected, radius)
        fits = []
        for first in local_peaks:
            for second in remote_peaks:
                fit = fit_pair(local, remote, mixed, first, second)
                if fit is not None:
                    fits.append(fit)
        fits.sort(key=lambda fit: fit[0])
        # A second speaker can pull an individual correlation peak by a sample.
        # Refine the pair together before comparing acoustic models.
        refined = []
        for candidate in fits[:3]:
            for delta_first in range(-2, 3):
                for delta_second in range(-2, 3):
                    fit = fit_pair(local, remote, mixed, candidate[1] + delta_first, candidate[2] + delta_second)
                    if fit is not None:
                        refined.append(fit)
        fits.extend(refined)
        fits.sort(key=lambda fit: fit[0])
        if not fits:
            row["status"] = "paths_missing_or_unresolved"
        else:
            best = fits[0]
            error, first, second, _, contribution = best
            row["fit_error_ratio"] = error
            alternatives = [fit for fit in fits[1:] if abs(fit[1] - first) >= MIN_SEPARATION or abs(fit[2] - second) >= MIN_SEPARATION]
            if abs(first - second) < MIN_SEPARATION:
                row["status"] = "merged_arrivals"
            elif abs(first - second) > MAX_SEPARATION:
                row["status"] = "outside_supported_separation"
            elif min(contribution) < 0.08:
                row["status"] = "path_missing_or_too_quiet"
            elif error > 0.15:
                row["status"] = "unknown_path_or_changed_acoustics"
            elif alternatives and alternatives[0][0] - error < 0.03:
                row["status"] = "ambiguous_path_assignment"
            else:
                source_start = marker["source_frame"] - PAD
                dry = reference[source_start:source_start + WINDOW]
                echo_error = competing_echo_error(local, remote, dry, mixed, best)
                row["competing_echo_error_ratio"] = echo_error if np.isfinite(echo_error) else None
                if echo_error <= error + 0.03:
                    row["status"] = "ambiguous_extra_echo_or_second_speaker"
                else:
                    errors = [marker_error(local, remote, mixed, best, path) for path in (0, 1)]
                    row["marker_error_ratios"] = errors
                    if any(value is None or value > 0.3 for value in errors):
                        row["status"] = "marker_missing_or_changed"
                    else:
                        delay = (second - first) * 1000 / RATE
                        row.update(status="matched", relative_arrival_delay_ms=delay)
                        delays.append(delay)
        results.append(row)
    return {
        "schema": 1,
        "status": "unavailable" if not delays else "complete" if len(delays) == len(markers) else "partial",
        "measurement": "receiver_minus_source_calibrated_acoustic_arrival_delay",
        "model": "two_unchanged_calibrated_acoustic_paths",
        "interpretation": "conditional_estimate_not_independent_proof_of_speaker_identity",
        "absolute_capture_to_speaker_latency": None,
        "expected_markers": len(markers),
        "calibration_matched_markers": {"source_only": len(calibration[0]), "receiver_only": len(calibration[1])},
        "eligible_markers": sum(row["status"] not in ("calibration_marker_missing", "calibration_arrival_ambiguous", "calibration_window_missing", "ambiguous_calibration_paths", "mixed_reference_unavailable") for row in results),
        "matched_markers": len(delays),
        "rejection_counts": dict(Counter(row["status"] for row in results if row["status"] != "matched")),
        "unmatched_markers": [row["ordinal"] for row in results if row["status"] != "matched"],
        "relative_delay_ms": quantiles(delays),
        "coarse_search_grid_ms": STEP * 1000 / RATE,
        "refined_sample_grid_ms": 1000 / RATE,
        "supported_absolute_separation_ms": [2, 375],
        "timing_uncertainty_ms": None,
        "markers": results,
        "limits": [
            "Relative acoustic arrival only; source-speaker playback delay and unequal microphone distances remain in the measurement.",
            "Search-grid spacing is not a calibrated timing-uncertainty bound.",
            "Arrivals follow the stable calibrated marker feature, not necessarily the first acoustic wavefront.",
            "Calibration labels and unchanged paths must be independently established. Wrong labels reverse the sign.",
            "Rejected or missing markers have no latency value. Matches do not prove uninterrupted audio between markers.",
            "Quantiles describe these matched, correlated markers only; they do not establish a latency-tail guarantee.",
            "A fit is conditional on the two calibrated path model; changed acoustics, echoes, gain or echo cancellation can invalidate it.",
            "Echo alternatives include delayed calibrated paths and the dry reference. A changed filtered echo that closely matches the other speaker signature within tolerance is not identifiable from this recording alone.",
        ],
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("manifest", type=Path)
    parser.add_argument("capture", type=Path, help="JSON recording path and labelled segment ranges")
    args = parser.parse_args()
    try:
        manifest = json.loads(args.manifest.read_text())
        if manifest["schema"] != 1 or manifest["source_sha256"] != sha256(args.reference):
            raise ValueError("generated reference does not match manifest")
        capture = json.loads(args.capture.read_text())
        if capture["schema"] != 1 or capture["generated_only"] is not True:
            raise ValueError("capture must declare schema 1 and generated_only true")
        observer_path = args.capture.parent / capture["recording"]
        observer = read_observer(observer_path, capture.get("channel"))
        reference = read_mono(args.reference)
        segments, offsets, previous_end = [], [], 0
        for name in ("source_only", "receiver_only", "both"):
            segment = capture[name]
            if "start_seconds" in segment:
                start = round(float(segment["start_seconds"]) * RATE)
                end = round(float(segment["end_seconds"]) * RATE)
            else:
                start, end = segment["start_frame"], segment["end_frame"]
            if type(start) is not int or type(end) is not int or not previous_end <= start < end <= len(observer):
                raise ValueError("segments must be nonoverlapping chronological integer frame ranges")
            previous_end = end
            segments.append(observer[start:end])
            offset = segment.get("reference_offset_frames")
            if offset is None:
                offset = estimate_offset(reference, segments[-1], manifest)
            if offset is not None and type(offset) is not int:
                raise ValueError("reference offsets must be integer frame counts")
            offsets.append(offset)
        result = analyze(reference, manifest, *segments, offsets=offsets)
        result["inputs"] = {"reference_sha256": sha256(args.reference), "recording_sha256": sha256(observer_path), "capture_sha256": sha256(args.capture)}
        result["detected_reference_offsets_frames"] = dict(zip(("source_only", "receiver_only", "both"), offsets))
        print(json.dumps(result, indent=2, allow_nan=False))
        return 0 if result["matched_markers"] else 1
    except (OSError, ValueError, KeyError, TypeError, OverflowError, wave.Error) as error:
        parser.error(str(error))


if __name__ == "__main__":
    raise SystemExit(main())
