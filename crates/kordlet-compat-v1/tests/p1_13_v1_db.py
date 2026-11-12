"""Builds synthetic v1 controller databases with v1's own code, for the P1-13 import tests. Example data only.

Usage (prints one JSON line describing what it built):

    p1_13_v1_db.py build <data_dir> [--secret TEXT] [--no-running]
    p1_13_v1_db.py old <data_dir>            the shape an older v1 release wrote: no module tables, older columns
    p1_13_v1_db.py mutate <data_dir>         what the Python controller does next: a job finishes, a transcript
                                             entry is added, the owner pauses (a setting and an event that does not
                                             name it), and a setting changes without an event
    p1_13_v1_db.py archive <data_dir> <out>  a swarmhub.backup.v1 archive written by v1's own backup()

The tables are created by the v1 modules that own them (Controller, BoardManager, BrainstormManager, HubIntake,
SessionHistory, AuthManager); rows are written through v1's Store where v1 has a writer, and with the exact SQL of
the owning module otherwise.
"""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import secrets
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[3]))

from swarmhub import auth, board, brainstorm, controller, hub_intake, portable, session_history  # noqa: E402
from swarmhub.store import Store, now, uid  # noqa: E402


def _controller(data_dir):
    c = controller.Controller({"data_dir": data_dir}, router=object())
    board.BoardManager(c)
    brainstorm.BrainstormManager(c)
    hub_intake.HubIntake(c)
    session_history.SessionHistory(c)
    auth.AuthManager(c.store, {"auth": {}})
    return c


FAILURES = [
    ("test", "failed", {"ok": False, "error": "command_failed", "summary": "2 tests failed",
                        "data": {"commands": [{"returncode": 1}, {"returncode": 0}]}}),
    ("implement", "failed", {"ok": False, "error": "timeout", "summary": "Timed out", "data": {"duration_s": 3600.5}}),
    ("implement", "failed", {"ok": False, "error": "lease_expired", "summary": "Lease expired"}),
    ("implement", "failed", {"ok": False, "error": "agent_failed", "summary": "Stopped",
                             "data": {"failure": {"category": "quota", "reason": "quota",
                                                  "message": "You hit your limit, resets 5pm"}}}),
    ("plan", "failed", {"ok": False, "error": "agent_failed",
                        "data": {"failure": {"category": "authentication", "reason": "authentication",
                                             "message": "Not logged in"}}}),
    ("implement", "failed", {"ok": False, "error": "disk_full", "summary": "No space left on device",
                             "data": {"failure": {"reason": "disk_full", "category": "runtime"}}}),
    ("merge", "failed", {"ok": False, "error": "cancelled", "summary": "Interrupted: cancelled"}),
    ("implement", "cancelled", {"ok": False, "error": "cancelled", "summary": "Cancelled by the owner"}),
    ("test", "failed", {"ok": False, "error": "checksum_mismatch", "summary": "Bundle checksum differs"}),
    ("implement", "failed", {"ok": False, "error": "dependency_merge_conflict", "summary": "Dependency merge conflict"}),
    ("implement", "failed", {"ok": False, "error": "agent_failed",
                             "data": {"failure": {"category": "provider", "provider_code": "overloaded_error",
                                                  "message": "Overloaded"}}}),
    ("implement", "failed", {"ok": False, "error": "output_limit", "summary": "Too much output"}),
    ("implement", "failed", {"ok": False, "error": "agent_failed",
                             "data": {"failure": {"category": "network", "reason": "network",
                                                  "message": "stream disconnected"}}}),
    ("plan", "failed", {"ok": False, "error": "invalid_plan", "summary": "Planner returned 0 tasks"}),
    ("implement", "failed", {"ok": False, "error": "process_start_failed", "summary": "Could not start"}),
    ("merge", "failed", {"ok": False, "error": "destination_changed",
                         "summary": "Destination changed; integrate and retest"}),
    ("deploy", "failed", {"ok": False, "error": "command_failed", "summary": "Health check failed"}),
    ("answer", "failed", {"ok": False, "error": "answer_generation_failed", "summary": "No answer"}),
    ("implement", "failed", {"ok": False, "error": "incomplete_agent_stream", "summary": "Stream ended"}),
]


class _FirstRouter:
    def choose(self, job, workers):
        return {"worker_id": sorted(w["id"] for w in workers)[0], "harness": job["harness"], "source": "test",
                "reason": "fixture", "usage": {}}


def _oracle_review(ok, summary):
    """The (status, result) v1's own Controller.complete stores for a review the worker reported as (ok, summary).

    Drives a scratch controller through plan, implement, test and review, the way tests/test_attention.py does, so the
    stored review shapes (a rejection overwrites the summary and drops the verdict) come from v1, not from this file.
    """
    with tempfile.TemporaryDirectory() as scratch:
        c = controller.Controller({"data_dir": scratch, "projects": {"demo": {
            "authorization": "fixture", "allowed_harnesses": ["codex"], "planner_harness": "codex",
            "completion_action": "verify", "test_commands": [["true"]], "max_repairs": 0, "max_attempts": 1}}},
            router=_FirstRouter())
        try:
            c.register_worker({"id": "w", "machine": "host-a", "projects": ["demo"], "harnesses": ["codex"]}, "w")

            def report(job, ok, summary, **data):
                c.complete("w", {"job_id": job["id"], "lease_token": job["lease_token"], "result": {
                    "ok": ok, "summary": summary,
                    "data": {"git": {"base_commit": "a" * 40, "head": "a" * 40}, **data}}})

            board.get_board(c).create_card({"project": "demo", "description": "Add CSV export", "autopilot": True,
                                            "start_immediately": True})
            plan = c.claim("w")["job"]
            report(plan, True, json.dumps({"summary": "CSV", "tasks": [
                {"id": "a", "title": "CSV", "prompt": "Implement", "harness": "codex", "depends_on": []}]}))
            report(c.claim("w")["job"], True, "Implemented")
            report(c.claim("w")["job"], True, "passed", commands=[{"argv": ["true"], "returncode": 0}])
            review = c.claim("w")["job"]
            assert review["stage"] == "review", review["stage"]
            report(review, ok, summary)
            stored = c.store.get("jobs", review["id"])
            return ("review", stored["status"], stored["result"])
        finally:
            c.store.close()


def _oracle_reviews():
    """A rejection, an approval, an unreadable verdict and a worker's invalid evidence, as v1 stores them."""
    return [
        _oracle_review(True, json.dumps({"approved": False, "summary": "Handle the empty list"})),
        _oracle_review(True, json.dumps({"approved": True, "summary": "Looks right"})),
        _oracle_review(True, "I could not decide"),
        _oracle_review(False, "Invalid worker evidence: Expected a JSON object from the agent"),
    ]


def build(data_dir, secret=None, running=True):
    data = Path(data_dir)
    c = _controller(str(data))
    s = c.store
    stamp = time.time()
    info = {"jobs": 0, "events": 0}
    failures = FAILURES + _oracle_reviews()
    with s.transaction():
        run_id = uid("run")
        done_id = uid("run")
        s.put("runs", {"id": run_id, "project": "demo", "idea": "Add a feature", "source": "owner",
                       "status": "implementing", "summary": "", "cycle": 1, "brain_harness": "codex",
                       "ci_autofix": False, "terminal_permissions": {"merge": False, "deploy": False},
                       "created_at": now(), "updated_at": now(), "metrics": {"dispatch_latency_ms": 1250.5}})
        s.put("runs", {"id": done_id, "project": "acme/demo", "idea": "Fix a bug", "source": "owner",
                       "status": "completed", "summary": "Done", "cycle": 2, "created_at": now(),
                       "updated_at": now(), "observed_cost_usd": 0.1 + 0.2})
        s.event("run.created", {"project": "demo"}, run_id)
        s.event("run.created", {"project": "acme/demo"}, done_id)
        plan_id = uid("job")
        s.put("jobs", {"id": plan_id, "run_id": run_id, "project": "demo", "stage": "plan", "title": "Plan",
                       "prompt": "Plan it", "harness": "codex", "status": "succeeded", "depends_on": [],
                       "attempt": 1, "max_attempts": 3, "created_at": now(), "started_at": now(),
                       "completed_at": now(), "lease_token": secrets.token_urlsafe(32), "lease_until": stamp - 30.25,
                       "result": {"ok": True, "summary": "planned with " + secret if secret else "",
                                  "data": {"tasks": [{"id": "t1", "title": "Do it"}]}},
                       "attempt_history": [{"attempt": 1, "worker_id": "worker-1", "status": "succeeded"}]})
        s.event("job.queued", {"job_id": plan_id}, run_id)
        s.event("job.started", {"job_id": plan_id, "worker_id": "worker-1"}, run_id)
        s.event("job.succeeded", {"job_id": plan_id}, run_id)
        s.event("plan.accepted", {"tasks": 1}, run_id)
        info["jobs"] += 1
        if running:
            live_id = uid("job")
            s.put("jobs", {"id": live_id, "run_id": run_id, "project": "demo", "stage": "implement",
                           "title": "Do it", "prompt": "Write the code", "harness": "claude", "status": "running",
                           "depends_on": [plan_id], "attempt": 1, "max_attempts": 3, "worker_id": "worker-1",
                           "machine": "host-a", "lease_token": secrets.token_urlsafe(32),
                           "lease_until": stamp + 90.123456, "started_at": now(), "created_at": now(),
                           "limits": {"timeout_s": 3600}, "attempt_history": []})
            s.event("job.started", {"job_id": live_id, "worker_id": "worker-1"}, run_id)
            info["running_job"] = live_id
            info["jobs"] += 1
        for stage, status, result in failures:
            job_id = uid("job")
            s.put("jobs", {"id": job_id, "run_id": done_id, "project": "acme/demo", "stage": stage, "title": stage,
                           "prompt": "p", "harness": "codex", "status": status, "depends_on": [], "attempt": 1,
                           "max_attempts": 3, "created_at": now(), "completed_at": now(), "result": result,
                           "lease_token": None, "lease_until": stamp - 600})
            kind = {"failed": "job.failed", "succeeded": "job.succeeded", "cancelled": "job.cancel_acknowledged"}[status]
            s.event(kind, {"job_id": job_id}, done_id)
            info["jobs"] += 1
        s.put("jobs", {"id": uid("job"), "run_id": done_id, "project": "acme/demo", "stage": "review",
                       "title": "Queued", "prompt": "p", "harness": "codex", "status": "queued", "depends_on": [],
                       "attempt": 0, "max_attempts": 3, "created_at": now()})
        info["jobs"] += 1
        s.put("workers", {"id": "worker-1", "machine": "host-a", "harnesses": ["codex", "claude"],
                          "projects": ["demo", "acme/demo"], "capacity": 2, "capabilities": ["git"],
                          "version": "0.1.0", "last_seen": stamp, "registered_at": now()})
        s.put("workers", {"id": "worker-2", "machine": "host-b", "harnesses": ["codex"], "projects": ["demo"],
                          "capacity": 1, "last_seen": stamp - 3600.5, "registered_at": now()})
        s.put("nodes", {"id": "worker-1", "machine": "host-a", "projects": ["demo"], "enabled": True,
                        "revoked": False, "credential_hash": hashlib.sha256(secrets.token_bytes(16)).hexdigest(),
                        "created_at": now(), "created_by": "owner",
                        "execution_profiles": {"codex": {"permission_mode": "read_only"}}})
        for i in range(12):
            s.event("worker.registered", {"worker_id": "worker-1" if i % 3 else "worker-2", "machine": "host-a"})
        s.put("messages", {"id": uid("msg"), "run_id": run_id, "role": "user",
                           "text": "Please hurry" + (" " + secret if secret else ""),
                           "created_at": now(), "status": "answered", "source": "agent"})
        s.put("messages", {"id": uid("msg"), "run_id": run_id, "role": "assistant", "text": "On it",
                           "created_at": now(), "status": "answered", "source": "agent"})
        payload = {"job_id": plan_id, "note": "deploying"}
        if secret:
            payload["note"] = "deploying with " + secret
        info["secret_event_id"] = s.event("worker.progress", payload, run_id)
        s.set_setting("paused", False)
        s.set_setting("recovery:" + done_id, {"history": [], "waiting": {}})
        s.set_setting("execution_defaults", {"codex": {"permission_mode": "full_access"}})
        s.set_setting("accounts:worker-1", {"codex": {"observed_at": stamp}})
        s.set_setting("custom:thing", {"ratio": float("nan"), "ok": True})
        s.db.execute("INSERT INTO submissions(key,run_id,digest) VALUES(?,?,?)",
                     ("submit-key-1", run_id, hashlib.sha256(b"body").hexdigest()))
        card_id = uid("card")
        s.db.execute("INSERT INTO board_cards(id,project,data) VALUES(?,?,?)",
                     (card_id, "demo", json.dumps({"id": card_id, "project": "demo", "title": "Add a feature",
                                                   "lane": "doing", "revision": 3, "run_id": run_id,
                                                   "run_history": [{"run_id": run_id, "at": now()}],
                                                   "created_at": now(), "updated_at": now()})))
        s.db.execute("INSERT INTO board_submissions(id,card_id,digest) VALUES(?,?,?)",
                     ("card-key-1", card_id, hashlib.sha256(b"card").hexdigest()))
        draft_id = uid("draft")
        s.db.execute("INSERT INTO brainstorm_drafts(id,project,data) VALUES(?,?,?)",
                     (draft_id, "demo", json.dumps({"id": draft_id, "project": "demo", "title": "Ideas",
                                                    "status": "thinking", "revision": 1, "messages": [],
                                                    "created_at": now(), "updated_at": now()})))
        s.db.execute("INSERT INTO brainstorm_requests(id,digest,data) VALUES(?,?,?)",
                     ("bs-key-1", hashlib.sha256(b"bs").hexdigest(), json.dumps({"draft_id": draft_id})))
        s.db.execute("INSERT INTO hub_intake_origins(task_id,card_id,project,source_updated_at,fingerprint,imported_at)"
                     " VALUES(?,?,?,?,?,?)", ("task-1", card_id, "demo", now(), "f" * 64, now()))
        s.db.execute("INSERT INTO session_history_imports(session_key,project,card_id,run_id,updated_at,source_identity)"
                     " VALUES(?,?,?,?,?,?)", ("session-1", "demo", card_id, done_id, now(), "identity-1"))
        s.db.execute("INSERT INTO auth_credentials(id,name,public_key,sign_count,created_at,last_used_at)"
                     " VALUES(?,?,?,?,?,?)", ("cred-1", "laptop", bytes(range(77)), 4, now(), None))
        s.db.execute("INSERT INTO auth_sessions(id,token_hash,credential_id,created,last_seen,expires,revoked)"
                     " VALUES(?,?,?,?,?,?,?)", ("sess-1", "a" * 64, "cred-1", stamp, stamp + 1.5, stamp + 86400.25, 0))
        info["run_id"] = run_id
        info["plan_job"] = plan_id
    s.upsert_transcript(plan_id, run_id, [{"id": "e1", "kind": "message", "status": "done", "text": "Planning"},
                                          {"id": "e2", "kind": "tool", "status": "done", "tool": {"name": "Edit"}}])
    s.upsert_transcript(plan_id, run_id, [{"id": "e1", "kind": "message", "status": "done", "text": "Planned"}])
    artifacts = data / "artifacts"
    artifacts.mkdir(exist_ok=True)
    (artifacts / "artifact-1.bundle").write_bytes(b"example bundle bytes\n" * 10)
    (artifacts / "artifact-1.json").write_text(json.dumps({"id": "artifact-1", "kind": "bundle"}))
    info["events"] = s.db.execute("SELECT COUNT(*) FROM events").fetchone()[0]
    s.close()
    return info


def old(data_dir):
    """Only the core tables and an older module table; rows lack fields later releases added."""
    data = Path(data_dir)
    s = Store(str(data))
    with s.transaction():
        s.db.execute("""CREATE TABLE IF NOT EXISTS session_history_imports(
            session_key TEXT PRIMARY KEY,project TEXT NOT NULL,card_id TEXT NOT NULL,
            run_id TEXT NOT NULL,updated_at TEXT NOT NULL)""")
        run_id = uid("run")
        s.put("runs", {"id": run_id, "project": "demo", "idea": "Old run", "status": "completed",
                       "created_at": now()})
        s.put("jobs", {"id": uid("job"), "run_id": run_id, "stage": "implement", "status": "succeeded",
                       "result": {"ok": True}})
        s.put("workers", {"id": "worker-1", "machine": "host-a", "last_seen": time.time()})
        s.event("run.created", {}, run_id)
        s.event("worker.registered", {"worker_id": "worker-1", "machine": "host-a"})
        s.db.execute("INSERT INTO session_history_imports VALUES(?,?,?,?,?)", ("s-1", "demo", "card-1", run_id, now()))
    s.close()
    return {"run_id": run_id}


def mutate(data_dir):
    s = Store(str(Path(data_dir)))
    row = s.db.execute("SELECT data FROM jobs WHERE status='running'").fetchone()
    job = json.loads(row[0])
    with s.transaction():
        job.update(status="succeeded", completed_at=now(), result={"ok": True, "summary": "Done"})
        s.put("jobs", job)
        s.event("job.succeeded", {"job_id": job["id"]}, job["run_id"])
    with s.transaction():
        # Controller.control: the setting and an event that does not name it (swarmhub/controller.py:2538-2539).
        s.set_setting("paused", True)
        s.event("controller.paused", {})
    with s.transaction():
        # Management.save_accounts writes the setting without an event (swarmhub/management.py:211).
        s.set_setting("accounts:worker-1", {"codex": {"observed_at": 1.5}})
    s.upsert_transcript(job["id"], job["run_id"], [{"id": "e9", "kind": "result", "status": "done", "text": "Done"}])
    s.close()
    return {"job": job["id"]}


def archive(data_dir, out):
    data = Path(data_dir)
    key = data / "controller.key"
    key.write_text("example-controller-token\n")
    os.chmod(key, 0o600)
    return portable.backup({"data_dir": str(data), "token_file": str(key)}, out)


def main(argv):
    command, data_dir = argv[1], argv[2]
    Path(data_dir).mkdir(parents=True, exist_ok=True)
    if command == "build":
        secret = argv[argv.index("--secret") + 1] if "--secret" in argv else None
        result = build(data_dir, secret, running="--no-running" not in argv)
    elif command == "old":
        result = old(data_dir)
    elif command == "mutate":
        result = mutate(data_dir)
    elif command == "archive":
        result = archive(data_dir, argv[3])
    else:
        raise SystemExit("unknown command " + command)
    print(json.dumps(result))


if __name__ == "__main__":
    main(sys.argv)
