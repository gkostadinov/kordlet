"""Differential shim: calls one of v1's pure policy functions on JSON input.

The shim imports `swarmhub` from this repository unmodified. It reads one JSON request per line on standard input
and writes one JSON answer per line on standard output:

    {"call": "recovery.classify_failure", "args": [<job>], "kwargs": {}}
        -> {"value": <the function's return value>}
        -> {"raises": "ValueError", "message": "..."}   (the exception class is the decision; the text is context)

Only the functions in CALLS can be called. Functions that v1 implements as controller methods are reached through
adapters that build a throwaway controller on a temporary directory from the request's `state` and fix the clock to
the request's `now`, so the answer depends on the input alone.
"""
from __future__ import annotations

import json
from pathlib import Path
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from swarmhub import ci_recovery, controller, publication, recovery  # noqa: E402


def _with_controller(request, action):
    """Builds a controller holding the request's state, runs `action(c, state)` with time fixed at `now`."""
    state = request.get("state", {})
    real_time = time.time
    with tempfile.TemporaryDirectory() as directory:
        config = {"data_dir": directory, **state.get("config", {})}
        c = controller.Controller(config, router=object())
        try:
            with c.store.transaction():
                for table in ("runs", "jobs", "workers", "nodes"):
                    for row in state.get(table, []):
                        c.store.put(table, row)
            fixed = float(request.get("now", real_time()))
            time.time = lambda: fixed
            try:
                with c.lock, c.store.transaction():
                    return action(c, state)
            finally:
                time.time = real_time
        finally:
            c.store.close()


def _eligible(request):
    def action(c, state):
        run = c.store.get("runs", request["run_id"])
        job = c.store.get("jobs", request["job_id"])
        workers = c.store.all("workers")
        jobs = c.store.all("jobs")
        return sorted(w["id"] for w in c._eligible(job, run, workers, jobs))
    return _with_controller(request, action)


def _validate_destination(request):
    def action(c, state):
        run = c.store.get("runs", request["run_id"])
        job = c.store.get("jobs", request["job_id"])
        ci_recovery.validate_destination(c, run, job, request["result"])
        return True
    return _with_controller(request, action)


def _caught_up_mechanically(request):
    return _with_controller(request, lambda c, state: ci_recovery.caught_up_mechanically(c, c.store.get("runs", request["run_id"])))


CALLS = {
    "recovery.classify_failure": recovery.classify_failure,
    "recovery.decide_recovery": recovery.decide_recovery,
    "recovery.billed_cost": recovery.billed_cost,
    "controller.validate_plan": controller.validate_plan,
    "controller.structured": controller.structured,
    "controller.single_step": controller.single_step,
    "publication.direct_push_allowed": publication.direct_push_allowed,
    "publication.merge_proof_verified": publication.merge_proof_verified,
    "ci_recovery.validate_failure": ci_recovery.validate_failure,
}

ADAPTERS = {
    "controller.eligible": _eligible,
    "ci_recovery.validate_destination": _validate_destination,
    "ci_recovery.caught_up_mechanically": _caught_up_mechanically,
}


def answer(request):
    name = request.get("call")
    try:
        if name in ADAPTERS:
            value = ADAPTERS[name](request)
        elif name in CALLS:
            value = CALLS[name](*request.get("args", []), **request.get("kwargs", {}))
        else:
            return {"unknown": name}
        json.dumps(value, allow_nan=False)
        return {"value": value}
    except Exception as error:  # the exception class is part of v1's decision
        return {"raises": type(error).__name__, "message": str(error)[:300]}


def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            reply = answer(json.loads(line))
        except ValueError as error:
            reply = {"invalid": str(error)[:300]}
        sys.stdout.write(json.dumps(reply, ensure_ascii=False, sort_keys=True) + "\n")
        sys.stdout.flush()


if __name__ == "__main__":
    main()
