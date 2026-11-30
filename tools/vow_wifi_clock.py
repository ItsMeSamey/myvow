#!/usr/bin/env python3
"""Align generated-audio markers using four-stamp VOW clock bounds."""

import argparse
import json
from pathlib import Path
import sys


NS_PER_MS = 1_000_000
PPM_SCALE = 1_000_000


def nonnegative(value, name):
    if type(value) is not int or value < 0:
        raise ValueError(f"{name} must be a nonnegative integer")
    return value


def marker_times(entries, name):
    times = {}
    previous = -1
    for ordinal, time_ns in entries:
        nonnegative(ordinal, f"{name} marker ordinal")
        nonnegative(time_ns, f"{name} marker time")
        if ordinal in times or time_ns <= previous:
            raise ValueError(f"duplicate or nonmonotonic {name} marker")
        times[ordinal] = time_ns
        previous = time_ns
    return times


def read_exchanges(entries):
    result = []
    sent = set()
    for entry in entries:
        a1, b2, b3, a4 = (nonnegative(value, "exchange timestamp") for value in entry)
        if a1 in sent or a1 >= a4 or b2 > b3:
            raise ValueError("duplicate or invalid clock exchange")
        sent.add(a1)
        result.append((a1, b2, b3, a4))
    return result


def align_markers(data):
    """Return a reporter-compatible latency record and auditable exclusions.

    All times are integer nanoseconds on the corresponding local monotonic
    clock. Exchange rows are [A send, B receive, B send, A receive], joined
    before invoking this tool, within one run and clock epoch.

    relative_drift_ppm bounds offset movement per unit of receiver clock time.
    exchange_stamp_error_ns bounds each exchange stamp's absolute error.
    marker_pair_error_ns bounds the combined source and receiver marker timing
    error. Verify these bounds independently before scoring a physical run.
    """
    if data["schema"] != 1:
        raise ValueError("expected clock capture schema 1")
    drift_ppm = nonnegative(data["relative_drift_ppm"], "relative drift")
    stamp_error = nonnegative(data["exchange_stamp_error_ns"], "exchange stamp error")
    marker_error = nonnegative(data["marker_pair_error_ns"], "marker pair error")
    max_age = nonnegative(data["max_exchange_age_ns"], "maximum exchange age")
    if max_age == 0:
        raise ValueError("maximum exchange age must be positive")
    source = marker_times(data["source_markers"], "source")
    receiver = marker_times(data["receiver_markers"], "receiver")
    if not source or list(source) != list(range(len(source))):
        raise ValueError("source must enumerate all expected markers in ordinal order")
    if list(receiver) != sorted(receiver) or receiver.keys() - source.keys():
        raise ValueError("unexpected or out-of-order receiver marker")

    exchanges = read_exchanges(data["exchanges"])
    receiver_event_error = stamp_error + marker_error
    aligned = []
    excluded = {}
    for ordinal, source_ns in source.items():
        if ordinal not in receiver:
            excluded[str(ordinal)] = "marker_missing"
            continue
        receiver_ns = receiver[ordinal]
        bounds = []
        before = after = False
        for a1, b2, b3, a4 in exchanges:
            age_ns = max(abs(receiver_ns - b2), abs(receiver_ns - b3))
            if age_ns > max_age:
                continue
            drift_margin = (
                (age_ns + receiver_event_error) * drift_ppm + PPM_SCALE - 1
            ) // PPM_SCALE
            margin = 2 * stamp_error + drift_margin
            bounds.append((b3 - a4 - margin, b2 - a1 + margin))
            before |= b3 + receiver_event_error < receiver_ns
            after |= b2 - receiver_event_error > receiver_ns
        if not (before and after):
            excluded[str(ordinal)] = "no_local_clock_bracket"
            continue
        lower = max(low for low, _ in bounds)
        upper = min(high for _, high in bounds)
        if lower > upper:
            excluded[str(ordinal)] = "inconsistent_clock_bounds"
            continue
        offset_mid = (lower + upper) // 2
        half_width = max(offset_mid - lower, upper - offset_mid)
        uncertainty = half_width + marker_error + 1
        aligned_output_ns = receiver_ns - offset_mid
        if aligned_output_ns + uncertainty < source_ns:
            excluded[str(ordinal)] = "output_precedes_source"
            continue
        aligned.append((ordinal, source_ns, aligned_output_ns, uncertainty))

    latency = None
    if aligned:
        start = min(source[0], min(output_ns for _, _, output_ns, _ in aligned))
        latency = {
            "reference": "bounded_capture_to_render",
            "uncertainty_ms": max(width for _, _, _, width in aligned) / NS_PER_MS,
            "expected_markers": len(source),
            "matched": [
                [ordinal, (source_ns - start) / NS_PER_MS, (output_ns - start) / NS_PER_MS]
                for ordinal, source_ns, output_ns, _ in aligned
            ],
        }
    return {
        "schema": 1,
        "latency": latency,
        "clock": {"exchanges": len(exchanges), "expected_markers": len(source), "excluded": excluded},
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("capture", type=Path)
    args = parser.parse_args()
    try:
        result = align_markers(json.loads(args.capture.read_text(encoding="utf-8")))
    except (OSError, ValueError, KeyError, TypeError) as error:
        print(error, file=sys.stderr)
        return 2
    print(json.dumps(result, indent=2))
    return 0 if result["latency"] is not None else 1


if __name__ == "__main__":
    raise SystemExit(main())
