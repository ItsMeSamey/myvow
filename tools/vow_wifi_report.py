#!/usr/bin/env python3
"""Score frozen VOW measurement runs without reading other splits' captures."""

import argparse
from collections import Counter, defaultdict
import hashlib
import json
import math
from pathlib import Path, PurePosixPath
import re
import statistics
import sys


SPLITS = ("development", "validation", "test")
SENDER_COUNTERS = ("sent_packets", "sent_signal_packets", "capture_drop_frames")
RECEIVER_COUNTERS = (
    "received_packets", "received_signal_packets", "missing_packets", "late_packets",
    "recovered_frames", "concealment_frames", "underruns", "playback_drop_frames",
)
DIAGNOSTIC_WINDOW_COUNTERS = (
    "tx_packets", "rx_packets", "rx_lost", "rx_late", "underruns", "capture_drop_frames",
    "playback_drop_frames", "playback_recovery_spliced_frames_delta", "rx_worker_stall_us_delta",
)
RENDER_TOTALS = ("render_pcm_frames_total", "render_starved_frames_total", "render_priming_frames_total")
RECEIVE_WORKER_STALL_TOTAL = "rx_worker_stall_us_total"
DIAGNOSTIC_TOTALS = (
    "tx_packets_total", "rx_packets_total", "tx_signal_packets_total", "rx_signal_packets_total",
    "rx_finalized_missing_packets_total", "rx_late_packets_total", "rx_original_frames_total",
    "rx_repaired_frames_total", "rx_plc_frames_total", *RENDER_TOTALS,
    "playback_underruns_total", "capture_drop_frames_total", "playback_drop_frames_total",
    RECEIVE_WORKER_STALL_TOTAL,
)
DIAGNOSTIC_EVENTS = (
    "link_connected", "link_lost", "audio_spike", "audio_degraded",
    "audio_recovered", "audio_sample", "audio_pitch_recovery",
)
SCHEDULE_FIELDS = {
    "rx_packet_to_decode_wait_us": (0, 2**32 - 1),
    "rx_decode_deadline_from_intake_us": (-2**31, 2**31 - 1),
    "rx_decode_worker_offset_us": (-2**31, 2**31 - 1),
    "rx_decode_applied_hold_us": (0, 0xFFFFFF),
    "rx_decode_buffered_packets": (1, 255),
    "rx_decode_sample_age_ms": (0, 1500),
}
JOURNAL_FIELDS = (
    "version", "process_start_unix_ms", "process_start_monotonic_ns", "monotonic_ms", "audio_session", "complete",
)
LINK_TRANSITION_AGES = (
    "tx_audio_submit_age_ms", "rx_authenticated_audio_age_ms", "rx_liveness_control_age_ms",
    "rx_worker_iteration_gap_ms",
)
RUN_METADATA = (
    "id", "group", "order", "pair", "direction", "condition", "arm", "medium", "sender_sha256",
    "receiver_sha256", "source_sha256", "source_seed", "scorer_sha256",
)
GAP_REFERENCES = ("generated_waveform", "render_slots")
LATENCY_REFERENCES = ("common_observer_output", "bounded_capture_to_render")
P99_99_MIN_INDEPENDENT = math.ceil(math.log(0.05) / math.log1p(-0.0001))
SHA256 = re.compile(r"[a-f0-9]{64}")
TOKEN = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.-]*")
DIAGNOSTIC = re.compile(r"\bVOWAudio(?:\s*\(\s*(?P<pid>\d+)\s*\))?\s*:?\s+(?=event=)")
LOG_THREAD_PID = re.compile(
    r"^(?:\d{4}-)?\d{2}-\d{2}\s+\d{2}:\d{2}:\d{2}\.\d+\s+(?P<pid>\d+)\s+\d+\s+[VDIWEFS]\s*$"
)
JOURNAL_PID = re.compile(r"\S+\[(?P<pid>\d+)\]:\s*$")


def require(condition, message):
    if not condition:
        raise ValueError(message)


def nonnegative(value, label, *, integer=False, maximum=2**63 - 1):
    expected = (int,) if integer else (int, float)
    require(type(value) in expected and 0 <= value <= maximum, f"invalid {label}")
    return value


def token(value, label):
    require(isinstance(value, str) and TOKEN.fullmatch(value), f"invalid {label}")
    return value


def digest(value, label):
    require(isinstance(value, str) and SHA256.fullmatch(value), f"invalid {label}")
    return value


def relative_file(value):
    require(isinstance(value, str) and "\\" not in value, "invalid capture path")
    path = PurePosixPath(value)
    require(path.parts and not path.is_absolute() and ".." not in path.parts, "invalid capture path")
    return str(path)


def endpoint_pair(values, label):
    require(isinstance(values, list) and len(values) == 2, f"invalid {label}")
    endpoints = tuple(token(value, label) for value in values)
    require(endpoints[0] != endpoints[1], f"duplicate endpoint in {label}")
    return endpoints


def read_plan(encoded):
    plan = json.loads(encoded)
    require(plan["schema"] == 1 and isinstance(plan["runs"], list), "expected plan schema 1")
    require(plan["runs"], "the plan must declare at least one run")
    run_ids, files, groups, orders = set(), set(), {}, {}
    for run in plan["runs"]:
        run_id = token(run["id"], "run id")
        require(run_id not in run_ids, f"duplicate run {run_id}")
        run_ids.add(run_id)
        group = token(run["group"], "session group")
        order = nonnegative(run["order"], "session order", integer=True)
        split = run["split"]
        require(split in SPLITS, f"invalid split for {run_id}")
        pair = tuple(sorted(endpoint_pair(run["pair"], "pair")))
        direction = endpoint_pair(run["direction"], "direction")
        require(set(pair) == set(direction), f"direction outside pair for {run_id}")
        require(groups.setdefault(group, (order, split, pair)) == (order, split, pair),
                f"session group split, order, or pair changed for {group}")
        require(orders.setdefault(order, group) == group, f"session order reused: {order}")
        require(run["medium"] in ("wifi", "replay"), f"invalid medium for {run_id}")
        for field in ("condition", "arm"):
            token(run[field], field)
        for field in ("sender_sha256", "receiver_sha256", "source_sha256", "scorer_sha256"):
            digest(run[field], field)
        nonnegative(run["source_seed"], "source seed", integer=True, maximum=2**64 - 1)
        logs = run.get("diagnostics", {})
        require(isinstance(logs, dict) and set(logs) <= set(pair), f"invalid diagnostics for {run_id}")
        for name in (run["capture"], *logs.values()):
            path = relative_file(name)
            require(path not in files, f"capture path reused: {path}")
            files.add(path)
    sequence = [SPLITS.index(groups[group][1]) for _, group in sorted(orders.items())]
    require(sequence == sorted(sequence), "session splits are not chronological")
    return plan["runs"]


def capture_path(directory, name):
    path = (directory / relative_file(name)).resolve()
    require(path.is_relative_to(directory), "capture path resolves outside the plan directory")
    return path


def quantiles(values):
    if not values:
        return None
    values = sorted(values)
    # Nearest rank preserves observed tail values and makes small samples explicit.
    def rank(percentile):
        return values[math.ceil(len(values) * percentile / 100) - 1]
    return {
        "p50": statistics.median(values),
        "p95": rank(95),
        "p99": rank(99),
        "max": values[-1],
    }


def p99_99_unavailable(count, observed_max_ms, reasons):
    return {
        "estimate_ms": None,
        "status": "insufficient_exposure",
        "reasons": reasons,
        "observed_count": count,
        "observed_max_ms": observed_max_ms,
        "min_independent_trials_for_95pct_tail_exposure": P99_99_MIN_INDEPENDENT,
    }


def marker_tail_status(runs, reference):
    timed_runs = [run for run in runs if "latency" in run and run["latency"]["reference"] == reference]
    measurements = [run["latency"] for run in timed_runs]
    if not measurements:
        return p99_99_unavailable(0, None, ["aligned_marker_timing_unavailable"])
    sampled = sum(measurement["matched"] for measurement in measurements)
    observed_max_ms = max((
        measurement["matched_latency_ms"]["max"]
        for measurement in measurements if measurement["matched_latency_ms"]
    ), default=None)
    reasons = ["independent_trials_unverified"]
    groups = {run["group"] for run in timed_runs if run["latency"]["matched"]}
    if len(groups) < P99_99_MIN_INDEPENDENT:
        reasons.append("too_few_session_groups")
    if len(measurements) != len(runs) or sampled < sum(m["expected"] for m in measurements):
        reasons.append("incomplete_marker_coverage")
    if any(run["outcome"] != "complete" for run in runs):
        reasons.append("incomplete_run_coverage")
    return p99_99_unavailable(sampled, observed_max_ms, reasons) | {"observed_session_groups": len(groups)}


def continuity_summary(continuity):
    evidence = continuity["evidence"]
    require(evidence in GAP_REFERENCES, "invalid continuity evidence")
    duration = nonnegative(continuity["duration_ms"], "scored interval duration")
    unscored = nonnegative(continuity["unscored_ms"], "unscored duration")
    require(duration > 0 and unscored <= duration, "invalid continuity coverage")
    gaps = []
    end = 0
    for start, length in continuity["gaps_ms"]:
        start = nonnegative(start, "gap start")
        length = nonnegative(length, "gap length")
        require(length > 0 and start >= end and start + length <= duration,
                "gaps overlap, are out of order, or extend beyond the scored interval")
        gaps.append(length)
        end = start + length
    gap_duration = math.fsum(gaps)
    require(gap_duration <= duration - unscored + 1e-9, "gap duration exceeds observed signal")
    return {
        "evidence": evidence,
        "observed_ms": duration - unscored,
        "unscored_ms": unscored,
        "gap_count": len(gaps),
        "gap_ms": gap_duration,
        "longest_gap_ms": max(gaps, default=0),
    }


def latency_summary(latency):
    reference = latency["reference"]
    require(reference in LATENCY_REFERENCES, "latency needs an aligned marker reference")
    uncertainty = nonnegative(latency["uncertainty_ms"], "total timing uncertainty")
    expected = nonnegative(latency["expected_markers"], "expected markers", integer=True)
    require(expected > 0, "latency needs at least one expected marker")
    seen, delays = set(), []
    for marker, source_ms, output_ms in latency["matched"]:
        marker = nonnegative(marker, "marker identifier", integer=True)
        require(marker < expected and marker not in seen, "unknown or repeated matched marker")
        seen.add(marker)
        source_ms = nonnegative(source_ms, "aligned source time")
        output_ms = nonnegative(output_ms, "aligned output time")
        delay = output_ms - source_ms
        require(delay >= -uncertainty, "output precedes source beyond timing uncertainty")
        delays.append(delay)
    return {
        "reference": reference,
        "uncertainty_ms": uncertainty,
        "matched": len(delays),
        "expected": expected,
        "matched_fraction": len(delays) / expected,
        "matched_latency_ms": quantiles([max(0, value) for value in delays]),
        "lower_ms": quantiles([max(0, value - uncertainty) for value in delays]),
        "upper_ms": quantiles([value + uncertainty for value in delays]),
    }


def log_count(sample, key):
    value = sample.get(key, "")
    if re.fullmatch(r"[0-9]{1,20}", value):
        count = int(value)
        if count < 2**64:
            return count
    return None


def selected_window(sample):
    return {
        "event": sample["event"],
        "session_ms": log_count(sample, "session_ms"),
        "window_ms": log_count(sample, "window_ms"),
        "counter_deltas": {
            key: value for key in DIAGNOSTIC_WINDOW_COUNTERS
            if (value := log_count(sample, key)) is not None
        },
    }


def cumulative_diagnostics(samples):
    snapshots, intervals, boundaries = [], [], Counter()
    segment, linked, previous = 0, False, None
    session_process = None
    for sample in samples:
        event = sample["event"]
        session_ms = log_count(sample, "session_ms")
        process = sample.get("_process_id")
        if event == "link_connected":
            segment += 1
            linked, previous = session_ms is not None, None
            session_process = process
        elif process != session_process:
            session_process = None
        totals = {
            key: value for key in DIAGNOSTIC_TOTALS
            if (value := log_count(sample, key)) is not None
        }
        if totals:
            if linked and session_ms is None:
                boundaries["session_time_missing"] += 1
                linked = False
            if linked and previous:
                common = previous["totals"].keys() & totals.keys()
                # Once process continuity is uncertain, only a new link can establish it.
                if session_process is None:
                    common.discard(RECEIVE_WORKER_STALL_TOTAL)
                if session_ms <= previous["session_ms"]:
                    boundaries["nonincreasing_session_time"] += 1
                    linked = False
                elif any(totals[key] < previous["totals"][key] for key in common):
                    boundaries["counter_regression"] += 1
                    linked = False
                elif common:
                    counter_deltas = {
                        key: totals[key] - previous["totals"][key]
                        for key in DIAGNOSTIC_TOTALS if key in common
                    }
                    interval = {
                        "segment": segment,
                        "from_session_ms": previous["session_ms"],
                        "to_session_ms": session_ms,
                        "counter_deltas": counter_deltas,
                    }
                    if RECEIVE_WORKER_STALL_TOTAL in counter_deltas:
                        interval["receive_worker_stall_ms"] = (
                            counter_deltas[RECEIVE_WORKER_STALL_TOTAL] / 1000
                        )
                    intervals.append(interval)
            snapshot = {
                "event": event,
                "segment": segment if linked else None,
                "session_ms": session_ms,
                "playback_open": {"true": True, "false": False}.get(sample.get("playback_open")),
                "totals": totals,
            }
            snapshots.append(snapshot)
            previous = snapshot if linked else None
        elif previous is not None:
            boundaries["totals_missing"] += 1
            linked, previous = False, None
        if event == "link_lost":
            linked, previous = False, None
    return {
        "snapshots": snapshots,
        "same_session_intervals": intervals,
        "breaks": dict(boundaries),
    }


def valid_journal_fields(counts, fields):
    return all(counts[key] == 1 and log_count(fields, key) is not None for key in JOURNAL_FIELDS)


def receive_schedule(counts, fields, journal_row):
    if counts["event"] != 1 or any(counts[key] != 1 for key in SCHEDULE_FIELDS):
        return None
    if journal_row and not valid_journal_fields(counts, fields):
        return None
    timing = {}
    for key, (low, high) in SCHEDULE_FIELDS.items():
        encoded = fields[key]
        if not re.fullmatch(r"-?[0-9]{1,10}", encoded):
            return None
        value = int(encoded)
        if not low <= value <= high:
            return None
        timing[key] = value
    wait = timing["rx_packet_to_decode_wait_us"]
    lead = timing["rx_decode_deadline_from_intake_us"]
    offset = timing["rx_decode_worker_offset_us"]
    if abs(wait - lead - offset) > 1:
        return None
    error = log_count(fields, "link_sample_error_permille") if counts["link_sample_error_permille"] == 1 else None
    return {
        "event": fields["event"],
        "session_ms": log_count(fields, "session_ms") if counts["session_ms"] == 1 else None,
        "reported_link_error_permille": error if error is not None and error <= 1000 else None,
        **timing,
    }


def link_transition_ages(counts, fields, journal_row):
    if counts["event"] != 1 or any(counts[key] != 1 for key in LINK_TRANSITION_AGES):
        return None
    if journal_row and not valid_journal_fields(counts, fields):
        return None
    ages = {key: -1 if fields[key] == "-1" else log_count(fields, key) for key in LINK_TRANSITION_AGES}
    if None in ages.values():
        return None
    sample = {
        "event": fields["event"],
        "session_ms": log_count(fields, "session_ms") if counts["session_ms"] == 1 else None,
        **ages,
    }
    if counts["reason"] == 1 and fields["reason"] in ("authenticated", "remote_disconnect", "transport_interrupted"):
        sample["reason"] = fields["reason"]
    if journal_row:
        for key in ("process_start_monotonic_ns", "monotonic_ms", "audio_session"):
            sample[key] = log_count(fields, key)
    return sample


def diagnostic_summary(content):
    samples, schedule_samples, transition_samples = [], [], []
    rejected_schedule_rows = 0
    for line in content.splitlines():
        match = DIAGNOSTIC.search(line)
        journal_row = line.startswith("version=1 process_start_unix_ms=") and line.endswith(" complete=1")
        if match is None and not journal_row:
            continue
        row = line[match.end():] if match else line
        parts = [item.partition("=") for item in row.split() if "=" in item]
        fields = {key: value for key, _, value in parts}
        if fields.get("event") not in DIAGNOSTIC_EVENTS:
            continue
        counts = Counter(key for key, _, _ in parts)
        if fields["event"] in ("link_connected", "link_lost") and any(key in fields for key in LINK_TRANSITION_AGES):
            ages = link_transition_ages(counts, fields, journal_row)
            if ages is not None:
                transition_samples.append(ages)
        if any(key in fields for key in SCHEDULE_FIELDS if key != "rx_packet_to_decode_wait_us"):
            timing = receive_schedule(counts, fields, journal_row)
            if timing is None:
                rejected_schedule_rows += 1
            else:
                schedule_samples.append(timing)
        if match:
            prefix = line[:match.start()]
            prefix_pid = LOG_THREAD_PID.search(prefix) or JOURNAL_PID.search(prefix)
            pid = match["pid"] or (prefix_pid["pid"] if prefix_pid else "")
            fields["_process_id"] = pid.lstrip("0") or None
            samples.append(fields)
    rtts = []
    for sample in samples:
        try:
            value = float(sample.get("rtt_ms", "-1"))
            if math.isfinite(value) and value >= 0:
                rtts.append(value)
        except ValueError:
            continue
    summary = {
        "evidence": "selected_log_windows",
        "events": dict(Counter(sample["event"] for sample in samples)),
        "selected_windows": [selected_window(sample) for sample in samples],
        "cumulative": cumulative_diagnostics(samples),
        "rtt_sample_count": len(rtts),
        "sampled_rtt_ms": quantiles(rtts),
        "rtt_p99_99": p99_99_unavailable(len(rtts), max(rtts, default=None), ["selected_diagnostic_windows"]),
    }
    if schedule_samples or rejected_schedule_rows:
        summary["decode_schedule"] = {"samples": schedule_samples, "rejected_rows": rejected_schedule_rows}
    if transition_samples:
        summary["link_transition_ages"] = transition_samples
    return summary


def receiver_app_timeline(diagnostics):
    if not diagnostics or "cumulative" not in diagnostics:
        return {"status": "missing", "reason": "receiver_diagnostics_unavailable"}
    intervals = diagnostics["cumulative"]["same_session_intervals"]
    render_intervals = sum(all(key in interval["counter_deltas"] for key in RENDER_TOTALS)
                           for interval in intervals)
    if not render_intervals:
        return {"status": "missing", "reason": "receiver_render_intervals_unavailable"}
    return {"status": "snapshot_intervals_only", "render_intervals": render_intervals}


def run_result(directory, run):
    result = {key: run[key] for key in RUN_METADATA}
    result["diagnostics"] = {}
    result["latency_p99_99"] = marker_tail_status([result], None)
    for endpoint, name in run.get("diagnostics", {}).items():
        try:
            content = capture_path(directory, name).read_text(encoding="utf-8")
            result["diagnostics"][endpoint] = diagnostic_summary(content)
        except OSError as error:
            result["diagnostics"][endpoint] = {"unavailable": type(error).__name__}
    result["receiver_app_timeline"] = receiver_app_timeline(result["diagnostics"].get(run["direction"][1]))
    path = capture_path(directory, run["capture"])
    try:
        encoded = path.read_bytes()
    except FileNotFoundError:
        return result | {"outcome": "incomplete", "reason": "capture_missing"}
    capture = json.loads(encoded)
    require(capture["schema"] == 1 and capture["id"] == run["id"], "capture does not match run id")
    nonnegative(capture["source_seed"], "capture seed", integer=True, maximum=2**64 - 1)
    for field in ("sender_sha256", "receiver_sha256", "source_sha256", "scorer_sha256", "source_seed"):
        require(capture[field] == run[field], f"capture does not match planned {field}")
    outcome = capture["outcome"]
    require(outcome in ("complete", "failed", "incomplete"), "invalid outcome")
    result["capture_sha256"] = hashlib.sha256(encoded).hexdigest()
    result["outcome"] = outcome
    if outcome != "complete":
        result["reason"] = token(capture["reason"], "outcome reason")
    for endpoint, names in (("sender", SENDER_COUNTERS), ("receiver", RECEIVER_COUNTERS)):
        counters = capture.get(endpoint)
        if counters is not None:
            result[endpoint] = {
                name: nonnegative(counters[name], name, integer=True) if counters.get(name) is not None else None
                for name in names
            }
    if "continuity" in capture:
        result["continuity"] = continuity_summary(capture["continuity"])
    if capture.get("latency") is not None:
        result["latency"] = latency_summary(capture["latency"])
        result["latency_p99_99"] = marker_tail_status([result], result["latency"]["reference"])
    return result


def compare_latencies(runs):
    result = {}
    for reference in LATENCY_REFERENCES:
        if not any(run.get("latency", {}).get("reference") == reference for run in runs):
            continue
        measurements = [
            run["latency"] for run in runs if run["outcome"] == "complete"
            and run.get("latency", {}).get("reference") == reference
        ]
        full_marker_runs = [measurement for measurement in measurements if measurement["matched_fraction"] == 1]
        result[reference] = {
            "reported_runs": len(measurements),
            "full_marker_runs": len(full_marker_runs),
            "matched_markers": sum(measurement["matched"] for measurement in measurements),
            "expected_markers": sum(measurement["expected"] for measurement in measurements),
            "median_of_full_marker_run_quantiles_ms": {
                percentile: statistics.median(
                    measurement["matched_latency_ms"][percentile] for measurement in full_marker_runs
                ) for percentile in ("p50", "p95", "p99")
            } if full_marker_runs else None,
            "latency_p99_99": marker_tail_status(runs, reference),
        }
    return result


def summarize_by_arm(results):
    strata = defaultdict(list)
    for result in results:
        key = (
            tuple(result["direction"]), result["medium"], result["condition"], result["arm"],
            result["sender_sha256"], result["receiver_sha256"], result["scorer_sha256"],
        )
        strata[key].append(result)
    summaries = []
    for key, runs in sorted(strata.items()):
        direction, medium, condition, arm, sender, receiver, scorer = key
        groups = {run["group"] for run in runs}
        waveform_runs = [
            run for run in runs if run.get("continuity", {}).get("evidence") == "generated_waveform"
        ]
        fully_observed = [
            run for run in waveform_runs if run["outcome"] == "complete" and run["continuity"]["unscored_ms"] == 0
        ]
        all_zero = len(fully_observed) == len(runs) and all(
            run["continuity"]["gap_count"] == 0 for run in fully_observed
        )
        # One trial is one declared acquisition group, not one sample, window or packet.
        upper = -math.expm1(math.log(0.05) / len(groups)) if all_zero and medium == "wifi" else None
        summaries.append({
            "direction": direction,
            "medium": medium,
            "condition": condition,
            "arm": arm,
            "sender_sha256": sender,
            "receiver_sha256": receiver,
            "scorer_sha256": scorer,
            "planned_groups": len(groups),
            "outcomes": dict(Counter(run["outcome"] for run in runs)),
            "fully_observed_generated_waveform_runs": len(fully_observed),
            "waveform_observed_ms": math.fsum(run["continuity"]["observed_ms"] for run in waveform_runs),
            "waveform_gap_events": sum(run["continuity"]["gap_count"] for run in waveform_runs),
            "zero_gap_run_upper95_if_independent_groups": upper,
            "latency_by_reference": compare_latencies(runs),
        })
    return summaries


def generate_report(plan_path, split, frozen_plan_sha256=None):
    encoded = plan_path.read_bytes()
    plan_hash = hashlib.sha256(encoded).hexdigest()
    if split == "test":
        require(frozen_plan_sha256 is not None and frozen_plan_sha256 == plan_hash,
                "test requires the recorded --frozen-plan-sha256")
    runs = read_plan(encoded)
    directory = plan_path.resolve().parent
    results = []
    for run in runs:
        if run["split"] != split:
            continue
        try:
            results.append(run_result(directory, run))
        except (ValueError, TypeError, KeyError, OSError) as error:
            results.append({
                **{key: run[key] for key in RUN_METADATA}, "outcome": "invalid", "reason": str(error),
                "latency_p99_99": p99_99_unavailable(0, None, ["invalid_capture"]),
                "receiver_app_timeline": {"status": "missing", "reason": "invalid_capture"},
            })
    require(results, f"no runs assigned to {split}")
    return {"plan_sha256": plan_hash, "split": split, "runs": results, "strata": summarize_by_arm(results)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("plan", type=Path)
    parser.add_argument("--split", choices=SPLITS, default="development")
    parser.add_argument("--frozen-plan-sha256")
    args = parser.parse_args()
    try:
        report = generate_report(args.plan, args.split, args.frozen_plan_sha256)
    except (OSError, ValueError, KeyError, TypeError) as error:
        parser.exit(2, f"vow_wifi_report: {error}\n")
    json.dump(report, sys.stdout, indent=2, allow_nan=False)
    print()
    return 1 if any(run["outcome"] != "complete" for run in report["runs"]) else 0


if __name__ == "__main__":
    sys.exit(main())
