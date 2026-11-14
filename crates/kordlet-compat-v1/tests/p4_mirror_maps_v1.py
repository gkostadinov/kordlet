"""Runs v1's own controller code on mirrored rows, for the mirror map tests of P4-02, P4-09, P4-12, P5-02, P6-02 and
P8-04. Example data.

Reads one JSON request on standard input and prints one JSON answer:

    {"config": {...}, "rows": {"runs": [...], "jobs": [...], "workers": [...], "board_cards": [...]}, "now": <seconds>,
     "ops": [<op>, ...]}
        -> {"results": [<result>, ...]}

A run, job or worker row is its document; a board card row is the card's document, stored as v1's board stores it.

Ops, each answered in order with the clock fixed at the current `now`:

    {"op": "advance", "to": <seconds>}                       moves the clock
    {"op": "heartbeat", "worker": w, "job": j, "token": t}   Controller.heartbeat with that job's lease token
    {"op": "eligible", "job": j}                             the workers v1's _eligible offers the job to
    {"op": "claim", "worker": w}                             Controller.claim; the workspace is not prepared
    {"op": "finish", "job": j}                               the job ends as succeeded (its worker reported)
    {"op": "job", "job": j}                                  the stored job
    {"op": "recovery", "run": r, "job": j}                   recovery.decide_recovery on the stored rows
    {"op": "run", "run": r}                                  the stored run
    {"op": "card", "card": c}                                the board's public card: lane, status, autopilot,
                                                             queued_for_auto, available_transitions

A raised exception is answered as {"raises": "<class>", "message": "..."}.
"""
from __future__ import annotations

import json
from pathlib import Path
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[3]))

from swarmhub import controller, recovery  # noqa: E402
from swarmhub.board import get_board  # noqa: E402


def _op(c, op):
    kind = op["op"]
    if kind == "heartbeat":
        return c.heartbeat(op["worker"], {"job_id": op["job"], "lease_token": op["token"]})
    if kind == "eligible":
        with c.lock, c.store.transaction():
            job = c.store.get("jobs", op["job"])
            run = c.store.get("runs", job["run_id"])
            return sorted(w["id"] for w in c._eligible(job, run, c.store.all("workers"), c.store.all("jobs")))
    if kind == "claim":
        claimed = c.claim(op["worker"]).get("job")
        return claimed and claimed.get("id")
    if kind == "finish":
        with c.lock, c.store.transaction():
            job = c.store.get("jobs", op["job"])
            job.update(status="succeeded", lease_token=None, lease_until=None)
            c.store.put("jobs", job)
        return True
    if kind == "job":
        return c.store.get("jobs", op["job"])
    if kind == "recovery":
        run = c.store.get("runs", op["run"])
        job = c.store.get("jobs", op["job"])
        decision = recovery.decide_recovery(run, job, now=time.time())
        return {"action": decision.get("action"), "reason": decision.get("reason")}
    if kind == "run":
        return c.store.get("runs", op["run"])
    if kind == "card":
        card = get_board(c).card(op["card"])
        return {key: card.get(key) for key in ("lane", "status", "autopilot", "queued_for_auto", "available_transitions")}
    raise ValueError("unknown op " + kind)


def main():
    request = json.load(sys.stdin)
    real_time = time.time
    clock = [float(request["now"])]
    results = []
    with tempfile.TemporaryDirectory() as directory:
        c = controller.Controller({"data_dir": directory, **request.get("config", {})}, router=object())
        # The workspace is the worker machine's business; these tests look only at what v1 dispatches.
        c._workspace = lambda job, run: {}
        try:
            with c.store.transaction():
                for table in ("runs", "jobs", "workers"):
                    for row in request["rows"].get(table, []):
                        c.store.put(table, row)
                board = get_board(c)
                for card in request["rows"].get("board_cards", []):
                    board._put(card)
            time.time = lambda: clock[0]
            for op in request["ops"]:
                if op["op"] == "advance":
                    clock[0] = float(op["to"])
                    results.append(True)
                    continue
                try:
                    results.append(_op(c, op))
                except Exception as error:  # the class is the answer
                    results.append({"raises": type(error).__name__, "message": str(error)[:300]})
        finally:
            time.time = real_time
            c.store.close()
    print(json.dumps({"results": results}, default=str))


if __name__ == "__main__":
    main()
