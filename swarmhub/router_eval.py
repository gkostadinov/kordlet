"""Compare labeled routing fixtures, offline by default; never launches agent work."""
from __future__ import annotations

import argparse
from collections import Counter
import json
import math
from pathlib import Path
import statistics

from .routing import make_router


def _mean(values):
    return round(statistics.mean(values), 6) if values else None


def _percentile(values, fraction):
    return round(sorted(values)[max(0, math.ceil(len(values) * fraction) - 1)], 3) if values else None


def compare(cases: list[dict], profiles: dict | None = None, *, live=False) -> dict:
    """Replay recorded provider responses, or explicitly query trusted profile endpoints.

    A labeled case has job, workers, expected_worker_id, optional expected_harness,
    and (offline) responses keyed by backend name. Each response entry carries
    response (raw System One JSON) and optional recorded latency_ms.
    """
    names = sorted(profiles) if profiles else sorted({name for case in cases for name in case.get("responses", {})})
    if live and not profiles:
        raise ValueError("Live evaluation requires explicit backend profiles")
    if not names:
        raise ValueError("No backend profiles or recorded responses")
    reports, decisions = {}, []
    for name in names:
        config = dict((profiles or {}).get(name, {}))
        config.update(name=name, enabled=True)
        router = make_router({"router": config})
        rows, selected_correct, model_correct, brier, latencies, tokens = [], [], [], [], [], []
        counts = Counter()
        for index, case in enumerate(cases):
            record = case.get("responses", {}).get(name)
            if not live and record is None:
                counts["missing_replay"] += 1
                continue
            if not live:
                def replay(_payload, record=record):
                    return record["response"]
                router._call = replay
            result = router.choose(case["job"], case["workers"])
            latency = result["latency_ms"] if live else record.get("latency_ms", result["latency_ms"])
            if isinstance(latency, bool) or not isinstance(latency, (int, float)) or not math.isfinite(latency) or latency < 0:
                raise ValueError("Fixture latency must be a nonnegative finite number")
            latencies.append(latency)
            tokens.append(result.get("usage", {}).get("input_tokens", 0))
            accepted = result["source"] != "deterministic"
            counts["accepted" if accepted else "fallback"] += 1
            if not accepted:
                counts[result["reason"]] += 1
            expected = case.get("expected_worker_id")
            expected_harness = case.get("expected_harness")
            correct = None
            if expected is not None:
                correct = result["worker_id"] == expected and (not expected_harness or result["harness"] == expected_harness)
                selected_correct.append(correct)
                if accepted:
                    model_correct.append(correct)
                distribution = result.get("distribution", {})
                candidates = result.get("candidates", {})
                gold = [key for key, route in candidates.items() if route["worker_id"] == expected
                        and (not expected_harness or route["harness"] == expected_harness)]
                if distribution and len(gold) == 1:
                    brier.append(sum((p - int(key == gold[0])) ** 2 for key, p in distribution.items()))
            row = {"case_id": str(case.get("id", index))[:160], "backend": name, "worker_id": result["worker_id"],
                   "harness": result["harness"], "accepted": accepted, "correct": correct,
                   "latency_ms": latency, "confidence": result["confidence"], "reason": result["reason"],
                   "requested_model": result.get("requested_model"), "returned_model": result.get("returned_model"),
                   "checkpoint": result.get("checkpoint"), "truncated": result.get("truncated")}
            rows.append(row)
        reports[name] = {"cases": len(rows), "labeled_cases": len(selected_correct),
                         "selected_accuracy": _mean(selected_correct), "accepted_accuracy": _mean(model_correct),
                         "coverage": counts["accepted"] / len(rows) if rows else 0,
                         "multiclass_brier": _mean(brier), "latency_mean_ms": _mean(latencies),
                         "latency_p50_ms": _percentile(latencies, .5), "latency_p95_ms": _percentile(latencies, .95),
                         "input_tokens_mean": _mean(tokens), "counts": dict(counts)}
        decisions.extend(rows)
    return {"mode": "live" if live else "offline_replay", "latency_source": "client_wall_clock" if live else "recorded_when_present",
            "backends": reports, "decisions": decisions}


def read_cases(path):
    path = Path(path)
    if path.stat().st_size > 16 * 1024 * 1024:
        raise ValueError("Fixture file exceeds 16 MiB")
    text = path.read_text(encoding="utf-8")
    value = json.loads(text) if text.lstrip().startswith("[") else [json.loads(line) for line in text.splitlines() if line.strip()]
    if not isinstance(value, list) or not 1 <= len(value) <= 10000 or any(not isinstance(row, dict) for row in value):
        raise ValueError("Expected 1–10000 fixture cases")
    return value


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fixtures", help="JSON array or JSONL with labeled job/worker cases")
    parser.add_argument("--profiles", help="Private JSON object mapping backend names to router settings")
    parser.add_argument("--live", action="store_true", help="Explicitly allow model API calls; may incur provider charges")
    parser.add_argument("--details", action="store_true", help="Include bounded per-case routing results")
    args = parser.parse_args(argv)
    profiles = json.loads(Path(args.profiles).read_text(encoding="utf-8")) if args.profiles else None
    result = compare(read_cases(args.fixtures), profiles, live=args.live)
    if not args.details:
        result.pop("decisions")
    print(json.dumps(result, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
