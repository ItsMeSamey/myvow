#!/usr/bin/env python3
"""Generate and score VOW's synthetic 48 kHz stereo Wi-Fi reference (NumPy)."""

import argparse
import hashlib
import json
import math
from pathlib import Path
import wave

import numpy as np


RATE = 48_000
FRAMES_PER_MS = 48
GUARD = RATE // 2
MARKER = RATE // 50
MARKER_INTERVAL = RATE // 10
BIN = RATE // 200
MAX_ANCHOR_SPAN = MARKER_INTERVAL * 3
QUIET_FLOOR = 0.003
QUIET_RATIO = 0.10


def write_wav(path, samples):
    pcm = np.clip(np.rint(samples * 32_768), -32_768, 32_767).astype("<i2")
    with wave.open(str(path), "wb") as output:
        output.setparams((2, 2, RATE, 0, "NONE", "not compressed"))
        output.writeframes(pcm.tobytes())


def read_stereo(path):
    with wave.open(str(path), "rb") as source:
        if (source.getnchannels(), source.getsampwidth(), source.getframerate()) != (2, 2, RATE):
            raise ValueError(f"{path}: expected 48 kHz stereo PCM16 WAV")
        pcm = np.frombuffer(source.readframes(source.getnframes()), dtype="<i2")
    return pcm.reshape(-1, 2).astype(np.float32) / 32_768


def read_mono(path):
    return read_stereo(path).mean(axis=1)


def sha256(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def generate(path, *, seconds, seed):
    if not 2 <= seconds <= 600 or not 0 <= seed < 2**64:
        raise ValueError("fixture requires 2–600 s and an unsigned 64-bit seed")
    frames = round(seconds * RATE)
    begin, end = GUARD, frames - GUARD
    signal = np.zeros((frames, 2), dtype=np.float32)
    rng = np.random.default_rng(seed)

    # Distinct center and side signals keep a reference through mono fallback.
    taps = np.arange(-48, 49, dtype=np.float32)
    upper, lower = 2 * 3_200 / RATE, 2 * 260 / RATE
    band = np.hamming(len(taps)) * (upper * np.sinc(upper * taps) - lower * np.sinc(lower * taps))
    band = (band / np.linalg.norm(band)).astype(np.float32)
    center = np.convolve(rng.standard_normal(end - begin, dtype=np.float32), band, mode="same")
    side = np.convolve(rng.standard_normal(end - begin, dtype=np.float32), band, mode="same")
    signal[begin:end, 0] = 0.055 * center + 0.025 * side
    signal[begin:end, 1] = 0.055 * center - 0.025 * side
    del center, side

    positions = list(range(begin, end - MARKER + 1, MARKER_INTERVAL))
    if positions[-1] != end - MARKER:
        positions.append(end - MARKER)
    time = np.arange(MARKER) / RATE
    envelope = np.hanning(MARKER)
    for frame in positions:
        # Channel-specific seeded chirps identify markers even on repeated plays.
        for channel in range(2):
            first, last = rng.uniform(500, 2_700, size=2)
            phase = 2 * np.pi * (first * time + (last - first) * time**2 / (2 * time[-1]))
            signal[frame:frame + MARKER, channel] += 0.045 * envelope * np.sin(phase)
    write_wav(path, signal)
    return {
        "schema": 1,
        "source_sha256": sha256(path),
        "seed": seed,
        "format": "stereo-pcm16",
        "sample_rate": RATE,
        "frames": frames,
        "active_source_frames": [[begin, end]],
        "markers": [{"ordinal": ordinal, "source_frame": frame, "length_frames": MARKER}
                    for ordinal, frame in enumerate(positions)],
    }


def correlations(block, reference):
    template = reference - reference.mean()
    count = len(template)
    if len(block) < count:
        return np.empty(0)
    block_sums = np.concatenate(([0], np.cumsum(block, dtype=np.float64)))
    squares = np.concatenate(([0], np.cumsum(block**2, dtype=np.float64)))
    variance = squares[count:] - squares[:-count] - (block_sums[count:] - block_sums[:-count])**2 / count
    scale = np.sqrt(np.maximum(variance, 0) * np.dot(template, template))
    match = np.correlate(block, template)
    return np.divide(match, scale, where=scale > 1e-8, out=np.zeros_like(scale))


def find_marker(source, output, frame, length, expected_offset, radius):
    begin = max(0, frame + expected_offset - radius)
    end = min(len(output), frame + expected_offset + radius + length)
    step = 4
    reference = source[frame:frame + length]
    coarse = correlations(output[begin:end:step], reference[::step])
    if len(coarse) == 0:
        return None
    best = int(np.argmax(coarse))
    peak_neighbors = FRAMES_PER_MS // step
    alternatives = np.concatenate((coarse[:max(0, best - peak_neighbors)], coarse[best + peak_neighbors + 1:]))
    other = alternatives.max(initial=0)
    if coarse[best] < 0.50 or coarse[best] - other < 0.10:
        return None
    estimated = begin + best * step
    first = max(begin, estimated - step + 1)
    last = min(end, estimated + step - 1 + length)
    fine = correlations(output[first:last], reference)
    if len(fine) == 0:
        return None
    peak = int(np.argmax(fine))
    return (first + peak, float(fine[peak])) if fine[peak] >= 0.60 else None


def marker_matches(source, output, markers, offset, radius):
    matches = []
    for marker in markers:
        frame = marker["source_frame"]
        match = find_marker(source, output, frame, marker["length_frames"], offset, radius)
        if match is not None and (not matches or match[0] > matches[-1][2]):
            matches.append((marker["ordinal"], frame, *match))
    return matches


def collect_spans(bins):
    spans = []
    for begin, end in bins:
        if spans and spans[-1][1] == begin:
            spans[-1][1] = end
        else:
            spans.append([begin, end])
    return [[begin / FRAMES_PER_MS, (end - begin) / FRAMES_PER_MS] for begin, end in spans]


def channel_status(reference, observed):
    reference_rms = np.sqrt(np.mean(reference**2, axis=0))
    observed_rms = np.sqrt(np.mean(observed**2, axis=0))
    if np.min(reference_rms) <= QUIET_FLOOR:
        return None
    left_quiet, right_quiet = observed_rms < np.maximum(QUIET_FLOOR, reference_rms * QUIET_RATIO)
    if left_quiet != right_quiet:
        return "left_only_quiet_ms" if left_quiet else "right_only_quiet_ms"
    if not left_quiet:
        reference_difference = np.sqrt(np.mean((reference[:, 0] - reference[:, 1])**2))
        observed_difference = np.sqrt(np.mean((observed[:, 0] - observed[:, 1])**2))
        distinct_reference = reference_difference > max(0.006, 0.15 * np.max(reference_rms))
        equal_output = observed_difference <= max(0.002, 0.06 * np.max(observed_rms))
        if distinct_reference and equal_output:
            return "equal_channel_mono_ms"
    return None


def score(source, output, manifest, *, offset=0, radius=RATE // 5):
    if len(source) != manifest["frames"] or manifest["sample_rate"] != RATE:
        raise ValueError("source dimensions do not match the generated fixture")
    channels = None
    if source.ndim == 2 and output.ndim == 2 and source.shape[1] == output.shape[1] == 2:
        channels = (source, output)
        source, output = source.mean(axis=1), output.mean(axis=1)
    elif source.ndim != 1 or output.ndim != 1:
        raise ValueError("expected matching mono or stereo arrays")
    begin, end = manifest["active_source_frames"][0]
    matches = marker_matches(source, output, manifest["markers"], offset, radius)
    # Only a final matched marker establishes the rest of its own template.
    anchors = [(src, dst) for _, src, dst, _ in matches]
    if anchors and anchors[-1][0] == end - MARKER:
        anchors.append((end, anchors[-1][1] + MARKER))
    spans = {"quiet": [], "mismatch": [], "unscored": [], "gaps": []}
    channel_spans = {kind: [] for kind in ("left_only_quiet_ms", "right_only_quiet_ms", "equal_channel_mono_ms")}
    anchor = 0
    for first in range(begin, end, BIN):
        last = min(first + BIN, end)
        window = (first - begin, last - begin)
        while anchor + 1 < len(anchors) and anchors[anchor + 1][0] <= first:
            anchor += 1
        if anchor + 1 >= len(anchors) or first < anchors[anchor][0]:
            spans["unscored"].append(window)
            continue
        a, b = anchors[anchor:anchor + 2]
        ratio = (b[1] - a[1]) / (b[0] - a[0])
        out_first = round(a[1] + (first - a[0]) * ratio)
        out_last = round(a[1] + (last - a[0]) * ratio)
        anchored = b[0] - a[0] <= MAX_ANCHOR_SPAN and 0.95 <= ratio <= 1.05
        if not anchored or not 0 <= out_first < out_last <= len(output):
            spans["unscored"].append(window)
            continue
        reference = source[first:last]
        observed = output[out_first:out_last]
        if channels is not None:
            status = channel_status(channels[0][first:last], channels[1][out_first:out_last])
            if status is not None:
                channel_spans[status].append(window)
        ref_rms = np.sqrt(np.mean(reference**2))
        out_rms = np.sqrt(np.mean(observed**2))
        if out_rms < max(QUIET_FLOOR, ref_rms * QUIET_RATIO):
            kind = "quiet"
        else:
            # A narrow residual-phase allowance tolerates fractional resampling.
            residual = FRAMES_PER_MS // 2
            nearby = output[max(0, out_first - residual):min(len(output), out_last + residual)]
            if correlations(nearby, reference).max(initial=0) >= 0.65:
                continue
            kind = "mismatch"
        spans[kind].append(window)
        spans["gaps"].append(window)
    spans = {kind: collect_spans(windows) for kind, windows in spans.items()}
    duration_ms = (end - begin) / FRAMES_PER_MS
    unscored_ms = sum(duration for _, duration in spans["unscored"])
    result = {
        "continuity": {
            "evidence": "generated_waveform",
            "duration_ms": duration_ms,
            "unscored_ms": unscored_ms,
            "gaps_ms": spans["gaps"],
        },
        "waveform_details": {
            "resolution_ms": BIN / FRAMES_PER_MS,
            "quiet_ms": spans["quiet"],
            "source_mismatch_ms": spans["mismatch"],
            "unscored_ms": spans["unscored"],
            "markers_expected": len(manifest["markers"]),
            "marker_matches_frames": matches,
        },
    }
    if channels is not None:
        result["channel_details"] = {
            "resolution_ms": BIN / FRAMES_PER_MS,
            "scored_ms": duration_ms - unscored_ms,
            **{kind: collect_spans(windows) for kind, windows in channel_spans.items()},
        }
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_subparsers(dest="mode", required=True)
    make = modes.add_parser("generate", help="make a generated-only WAV and manifest")
    make.add_argument("wav", type=Path)
    make.add_argument("manifest", type=Path)
    make.add_argument("--seconds", type=float, default=180)
    make.add_argument("--seed", type=int, required=True)
    measure = modes.add_parser("score", help="score a receiver fixture locally; output only markers and aggregates")
    measure.add_argument("wav", type=Path)
    measure.add_argument("manifest", type=Path)
    measure.add_argument("--generated-only-output", type=Path, required=True,
                         help="WAV from a controlled run containing only this generated stimulus")
    measure.add_argument("--offset-ms", type=float, default=0)
    measure.add_argument("--search-ms", type=float, default=200)
    args = parser.parse_args()
    try:
        if args.mode == "generate":
            manifest = generate(args.wav, seconds=args.seconds, seed=args.seed)
            args.manifest.write_text(json.dumps(manifest, indent=2) + "\n")
        else:
            manifest = json.loads(args.manifest.read_text())
            if manifest["schema"] != 1 or manifest["source_sha256"] != sha256(args.wav):
                raise ValueError("generated reference does not match its manifest")
            if not math.isfinite(args.offset_ms) or not 0 <= args.search_ms <= 2_000:
                raise ValueError("offset must be finite and search radius must be between 0 and 2000 ms")
            scored = score(read_stereo(args.wav), read_stereo(args.generated_only_output), manifest,
                           offset=round(args.offset_ms * FRAMES_PER_MS), radius=round(args.search_ms * FRAMES_PER_MS))
            print(json.dumps(scored, indent=2))
    except (KeyError, OSError, ValueError, wave.Error) as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
