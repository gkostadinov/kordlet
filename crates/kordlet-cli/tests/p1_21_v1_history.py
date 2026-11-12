"""Builds a small v1 controller database with v1's own tables, for the P1-21 sidecar tests. Example data only.

Usage (prints one JSON line):

    p1_21_v1_history.py build <data_dir>   a card in flight, three blocked runs (a quota stop, a blocked dispatch, a
                                           board block with no step) and a finished one, with events at explicit times
    p1_21_v1_history.py step <data_dir>    what the Python controller does next: the running step succeeds, the test
                                           step is queued and claimed (a claim grant), and one more run is blocked

The tables come from the v1 modules that own them; rows are written with their exact SQL.
"""
from __future__ import annotations

import json
from datetime import datetime, timezone
from pathlib import Path
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[3]))

from swarmhub import auth, board, brainstorm, controller, hub_intake, session_history  # noqa: E402
from swarmhub.store import Store  # noqa: E402


def _controller(data_dir):
    c = controller.Controller({"data_dir": data_dir}, router=object())
    board.BoardManager(c)
    brainstorm.BrainstormManager(c)
    hub_intake.HubIntake(c)
    session_history.SessionHistory(c)
    auth.AuthManager(c.store, {"auth": {}})
    return c


def iso(t):
    return datetime.fromtimestamp(t, timezone.utc).isoformat()


def event(s, t, kind, run_id, data):
    s.db.execute("INSERT INTO events(run_id,kind,data,created_at) VALUES(?,?,?,?)",
                 (run_id, kind, json.dumps(data), iso(t)))


def job(s, job_id, run_id, stage, status, t, **extra):
    row = {"id": job_id, "run_id": run_id, "project": "demo", "stage": stage, "title": stage.title(),
           "prompt": "p", "harness": None if stage == "test" else "claude", "status": status, "depends_on": [],
           "result": {}, "attempt": 0 if status == "queued" else 1, "max_attempts": 2, "created_at": iso(t),
           "cycle": 0, "limits": {"timeout_s": 1800}, "worker_id": None, "lease_token": None, "lease_until": None}
    row.update(extra)
    s.put("jobs", row)
    return row


def run(s, run_id, status, t, idea, **extra):
    row = {"id": run_id, "project": "demo", "idea": idea, "source": "owner", "status": status, "summary": "",
           "cycle": 0, "brain_harness": "codex", "created_at": iso(t), "updated_at": iso(t)}
    row.update(extra)
    s.put("runs", row)
    return row


def build(data_dir):
    c = _controller(data_dir)
    s = c.store
    base = time.time() - 7200
    with s.transaction():
        run(s, "run-1", "implementing", base + 100, "Add CSV export", card_id="card-1", updated_at=iso(base + 300))
        job(s, "job-plan", "run-1", "plan", "succeeded", base + 100, started_at=iso(base + 110),
            completed_at=iso(base + 200), worker_id="worker-1", machine="host-a", result={"ok": True})
        job(s, "job-impl", "run-1", "implement", "running", base + 201, started_at=iso(base + 300),
            worker_id="worker-1", machine="host-a", lease_until=time.time() + 60, depends_on=["job-plan"])
        job(s, "job-test", "run-1", "test", "queued", base + 201, depends_on=["job-impl"])
        for t, kind, data in [
            (base + 100, "run.created", {"project": "demo"}),
            (base + 100, "job.queued", {"job_id": "job-plan", "stage": "plan"}),
            (base + 110, "job.started", {"job_id": "job-plan", "worker_id": "worker-1", "machine": "host-a",
                                          "stage": "plan", "attempt": 1}),
            (base + 200, "job.succeeded", {"job_id": "job-plan", "stage": "plan"}),
            (base + 201, "job.queued", {"job_id": "job-impl", "stage": "implement"}),
            (base + 201, "job.queued", {"job_id": "job-test", "stage": "test"}),
            (base + 300, "job.started", {"job_id": "job-impl", "worker_id": "worker-1", "machine": "host-a",
                                          "stage": "implement", "attempt": 1}),
        ]:
            event(s, t, kind, "run-1", data)
        event(s, base, "card.created", None, {"card_id": "card-1", "project": "demo"})
        s.db.execute("INSERT INTO board_cards(id,project,data) VALUES(?,?,?)", (
            "card-1", "demo", json.dumps({"id": "card-1", "project": "demo", "title": "Add CSV export",
                                          "lane": "implement", "revision": 2, "run_id": "run-1", "run_history": [],
                                          "created_at": iso(base), "updated_at": iso(base + 300)})))

        # A quota stop: the step failed with a usage limit and nothing could take over.
        run(s, "run-2", "blocked", base + 400, "Fix the login page", summary="You hit your limit",
            updated_at=iso(base + 900))
        job(s, "job-q", "run-2", "implement", "failed", base + 400, started_at=iso(base + 410),
            completed_at=iso(base + 900), worker_id="worker-1", machine="host-a",
            result={"ok": False, "error": "agent_failed", "summary": "You hit your limit",
                    "data": {"failure": {"category": "quota", "reason": "quota", "message": "You hit your limit"}}})
        for t, kind, data in [
            (base + 400, "run.created", {"project": "demo"}),
            (base + 400, "job.queued", {"job_id": "job-q", "stage": "implement"}),
            (base + 410, "job.started", {"job_id": "job-q", "worker_id": "worker-1", "machine": "host-a",
                                          "stage": "implement", "attempt": 1}),
            (base + 900, "job.failed", {"job_id": "job-q", "stage": "implement"}),
            (base + 900, "run.blocked", {"summary": "You hit your limit"}),
        ]:
            event(s, t, kind, "run-2", data)

        # A dispatch the controller refused before any worker saw it.
        run(s, "run-3", "blocked", base + 500, "Update the docs",
            summary="Dispatch blocked before execution: workspace policy", updated_at=iso(base + 510))
        job(s, "job-d", "run-3", "implement", "blocked", base + 500, completed_at=iso(base + 510),
            dispatch_blocked=True, dispatch_reason="workspace_policy",
            result={"ok": False, "error": "dispatch_blocked", "summary": "Dispatch blocked before execution",
                    "data": {"failure": {"category": "configuration", "source": "dispatch", "message": "policy"}}})
        for t, kind, data in [
            (base + 500, "run.created", {"project": "demo"}),
            (base + 500, "job.queued", {"job_id": "job-d", "stage": "implement"}),
            (base + 510, "job.dispatch_blocked", {"job_id": "job-d", "stage": "implement",
                                                   "reason": "workspace_policy"}),
            (base + 510, "run.blocked", {"summary": "Dispatch blocked before execution"}),
        ]:
            event(s, t, kind, "run-3", data)

        # A block the board wrote with no failing step.
        run(s, "run-4", "blocked", base + 600, "Ship the release",
            summary="Source merged, but deployment cannot proceed: no environment", updated_at=iso(base + 650))
        event(s, base + 600, "run.created", "run-4", {"project": "demo"})
        event(s, base + 650, "run.blocked", "run-4", {"summary": "Source merged, but deployment cannot proceed"})

        run(s, "run-5", "completed", base + 700, "Update the README", summary="Done", updated_at=iso(base + 1000))
        event(s, base + 700, "run.created", "run-5", {"project": "demo"})
        event(s, base + 1000, "run.completed", "run-5", {"summary": "Done"})

        s.put("workers", {"id": "worker-1", "machine": "host-a", "harnesses": ["claude", "codex"],
                          "projects": ["demo"], "capacity": 2, "last_seen": time.time(), "registered_at": iso(base)})
        s.put("workers", {"id": "worker-2", "machine": "host-b", "harnesses": ["codex"], "projects": ["demo"],
                          "capacity": 1, "last_seen": time.time() - 3600, "registered_at": iso(base)})
        s.set_setting("paused", False)
    n = s.db.execute("SELECT COUNT(*) FROM events").fetchone()[0]
    s.close()
    return {"events": n, "blocked": ["run-2", "run-3", "run-4"], "card": "card-1"}


def step(data_dir):
    s = Store(str(Path(data_dir)))
    t = time.time()
    with s.transaction():
        row = json.loads(s.db.execute("SELECT data FROM jobs WHERE id='job-impl'").fetchone()[0])
        row.update(status="succeeded", completed_at=iso(t), result={"ok": True, "summary": "Implemented"})
        s.put("jobs", row)
        event(s, t, "job.succeeded", "run-1", {"job_id": "job-impl", "stage": "implement"})
        test = json.loads(s.db.execute("SELECT data FROM jobs WHERE id='job-test'").fetchone()[0])
        test.update(status="running", attempt=1, worker_id="worker-1", machine="host-a", started_at=iso(t + 1),
                    lease_until=t + 91)
        s.put("jobs", test)
        event(s, t + 1, "job.started", "run-1", {"job_id": "job-test", "worker_id": "worker-1", "machine": "host-a",
                                                  "stage": "test", "attempt": 1})
        run(s, "run-6", "blocked", t, "Tidy the logs", summary="You hit your limit", updated_at=iso(t))
        job(s, "job-q6", "run-6", "implement", "failed", t, completed_at=iso(t), worker_id="worker-1",
            result={"ok": False, "error": "agent_failed", "summary": "You hit your limit",
                    "data": {"failure": {"category": "quota", "reason": "quota", "message": "You hit your limit"}}})
        event(s, t, "run.created", "run-6", {"project": "demo"})
        event(s, t, "run.blocked", "run-6", {"summary": "You hit your limit"})
    s.close()
    return {"run": "run-6"}


def main(argv):
    command, data_dir = argv[1], argv[2]
    Path(data_dir).mkdir(parents=True, exist_ok=True)
    result = {"build": build, "step": step}[command](data_dir)
    print(json.dumps(result))


if __name__ == "__main__":
    main(sys.argv)
