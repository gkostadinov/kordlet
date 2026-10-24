"""Owner-only, reversible card visibility and execution fences; never deletes source."""
from __future__ import annotations
import hashlib
import json

from .config import identifier
from .store import now


def get_tasks(c):
    manager = getattr(c, "_task_manager", None)
    if manager is None:
        manager = TaskManager(c)
        c._task_manager = manager
    return manager


def lifecycle(c, card_id):
    return c.store.setting("task_lifecycle:" + card_id, {})


def apply_lifecycle(c, card):
    state = lifecycle(c, card["id"])
    if state:
        card = {**card, "deleted_at": state.get("deleted_at"), "restored_at": state.get("restored_at"),
                "restore_paused": state.get("restore_paused", False)}
        pending = set(state.get("active_job_ids", []))
        for run_id in {job["run_id"] for job_id in pending if (job := c.store.get("jobs", job_id))}:
            for event in c.store.db.execute("SELECT data FROM events WHERE kind='job.cancel_acknowledged' AND run_id=?", (run_id,)):
                pending.discard(json.loads(event["data"]).get("job_id"))
        card["deletion"] = {"status": "cancellation_requested" if pending else "hidden" if state.get("deleted_at") else "restored",
                            "active_job_ids": sorted(pending)}
        if state.get("deleted_at") or state.get("restore_paused"):
            card["autopilot"] = False
    return card


def run_block_reason(c, run):
    """Shared controller gate. Historical deleted runs never become runnable again."""
    if run.get("task_deleted"):
        return "This task was deleted. Restore its card and explicitly restart to create new work."
    if run.get("task_dependency_blocked"):
        return "A prerequisite was deleted during this run. Explicitly restart its card after the prerequisite is restored and complete."
    root_id = run.get("ci_recovery_root_run_id")
    root_card = run.get("ci_recovery_root_card_id")
    if root_id or root_card:
        root = c.store.get("runs", root_id or "")
        if not root or root["id"] == run["id"] or root.get("project") != run.get("project") or root.get("card_id") != root_card:
            return "CI recovery task lineage requires owner reconciliation."
        state = lifecycle(c, root_card)
        if root.get("task_deleted") or state.get("deleted_at") or state.get("restore_paused"):
            return "The original CI task was deleted or restored paused. Explicitly restart its card before further work."
    card_id = run.get("card_id") or run.get("source_card_id")
    if not card_id:
        return None
    state = lifecycle(c, card_id)
    if state.get("deleted_at"):
        return "This task is in Trash. Restore it before requesting further work."
    if state.get("restore_paused"):
        return "This task was restored paused. Explicitly restart its card before requesting work."
    from .board import get_board
    try:
        card = get_board(c)._raw(card_id)
    except KeyError:
        return None
    for prerequisite in card.get("depends_on_cards", []):
        if lifecycle(c, prerequisite).get("deleted_at"):
            return "A prerequisite task is in Trash. Restore and complete it before continuing."
    return None


class TaskManager:
    def __init__(self, c):
        self.c = c

    @staticmethod
    def _request(action, card_id, body):
        if not isinstance(body, dict) or set(body) != {"idempotency_key"}:
            raise ValueError("Task lifecycle actions require only an idempotency_key")
        key = body["idempotency_key"]
        if not isinstance(key, str) or not 1 <= len(key) <= 160 or any(ord(char) < 32 for char in key):
            raise ValueError("Invalid task lifecycle idempotency key")
        return "task_request:" + hashlib.sha256(key.encode()).hexdigest(), {"action": action, "card_id": identifier(card_id, "card id")}

    def _runs(self, card):
        # Imported history stores its discussion separately and never exposes its
        # provider conversation as a mutable run or a source task.
        ids = {card.get("run_id"), (self.c.store.setting("history_followup:" + card["id"], {}) or {}).get("run_id")}
        runs = self.c.store.all("runs")
        roots = {run["id"] for run in runs if run.get("card_id") == card["id"] and run.get("project") == card["project"]}
        return [run for run in runs if run.get("project") == card["project"] and (run["id"] in ids or run.get("card_id") == card["id"]
            or run.get("source_card_id") == card["id"] or run.get("ci_recovery_root_card_id") == card["id"] and run.get("ci_recovery_root_run_id") in roots)]

    def delete(self, card_id, body):
        from .board import get_board
        from .controller import Conflict
        key, request = self._request("delete", card_id, body)
        board = get_board(self.c)
        with self.c.lock:
            previous = self.c.store.setting(key)
            if previous:
                if previous != request: raise Conflict("Lifecycle key was used for another action")
                return board.card(card_id)
            card = board._raw(card_id)
            self.c.project(card["project"])
            state = lifecycle(self.c, card_id)
            if state.get("deleted_at") and state.get("cancellation_done"):
                with self.c.store.transaction(): self.c.store.set_setting(key, request)
                return board.card(card_id)
            # Cancel transitive dependent work too, while retaining every card.
            rows = [json.loads(row["data"]) for row in self.c.store.db.execute("SELECT data FROM board_cards WHERE project=?", (card["project"],))]
            affected = {card_id}
            while True:
                found = {row["id"] for row in rows if set(row.get("depends_on_cards", [])) & affected}
                if found <= affected: break
                affected |= found
            running = list(state.get("active_job_ids", []))
            for run in self._runs(card):
                running.extend(job["id"] for job in self.c.store.all("jobs", run["id"]) if job["status"] == "running")
            # Persist the original active identities before cancellation. If the
            # controller stops mid-action, replay completes cancellation without
            # mistaking already-cancelled jobs for acknowledged process exits.
            with self.c.store.transaction():
                self.c.store.set_setting("task_lifecycle:" + card_id, {**state, "deleted_at": state.get("deleted_at") or now(),
                    "restore_paused": False, "active_job_ids": sorted(set(running)), "cancellation_done": False})
            for current in [card, *[row for row in rows if row["id"] in affected - {card_id}]]:
                for run in self._runs(current):
                    jobs = self.c.store.all("jobs", run["id"])
                    if current["id"] == card_id:
                        running.extend(job["id"] for job in jobs if job["status"] == "running")
                    self.c.cancel(run["id"])
                    with self.c.store.transaction():
                        run = self.c.store.get("runs", run["id"])
                        if current["id"] == card_id: run["task_deleted"] = True
                        else: run["task_dependency_blocked"] = True
                        run["autopilot"] = False
                        self.c.store.put("runs", run)
                        # Existing cancel leaves completed historical runs intact;
                        # their queued/running answer jobs still need fencing.
                        for job in jobs:
                            if job["status"] in {"queued", "running"}:
                                job["status"] = "cancelled"; self.c.store.put("jobs", job)
                if current["id"] != card_id:
                    with self.c.store.transaction():
                        raw = board._raw(current["id"]); raw["autopilot"] = False; board._put(raw)
            with self.c.store.transaction():
                state = lifecycle(self.c, card_id)
                self.c.store.set_setting("task_lifecycle:" + card_id, {**state, "cancellation_done": True})
                raw = board._raw(card_id); raw["autopilot"] = False; board._put(raw)
                self.c.store.set_setting(key, request)
                self.c.store.event("card.hidden" if card.get("managed_externally") else "card.deleted", {"card_id": card_id, "cancellation_requested": bool(running)}, card.get("run_id"))
            return board.card(card_id)

    def restore(self, card_id, body):
        from .board import get_board
        from .controller import Conflict
        key, request = self._request("restore", card_id, body)
        board = get_board(self.c)
        with self.c.lock, self.c.store.transaction():
            previous = self.c.store.setting(key)
            if previous and previous != request: raise Conflict("Lifecycle key was used for another action")
            card = board._raw(card_id); self.c.project(card["project"])
            state = lifecycle(self.c, card_id)
            if not previous and state.get("deleted_at"):
                state.update(deleted_at=None, restored_at=now(), restore_paused=not card.get("managed_externally", False))
                self.c.store.set_setting("task_lifecycle:" + card_id, state)
                if card.get("managed_externally"):
                    for run in self._runs(card):
                        if run.get("kind") == "session_history" and run.get("source_card_id") == card_id:
                            # Owner Restore permits a new explicit context-only
                            # question; cancelled jobs are never resurrected.
                            run.pop("task_deleted", None); self.c.store.put("runs", run)
                card["autopilot"] = False; board._put(card)
                self.c.store.event("card.restored", {"card_id": card_id, "paused": state["restore_paused"]}, card.get("run_id"))
            self.c.store.set_setting(key, request)
            return board._public(board._raw(card_id))

    def trash(self, project=None, allowed_projects=None):
        from .board import get_board
        if project: self.c.project(project)
        allowed = set(allowed_projects) if allowed_projects is not None else None
        board = get_board(self.c)
        with self.c.lock, self.c.store.transaction():
            rows = self.c.store.db.execute("SELECT data FROM board_cards ORDER BY rowid DESC")
            cards = []
            for row in rows:
                raw = json.loads(row["data"])
                if project and raw["project"] != project or allowed is not None and raw["project"] not in allowed: continue
                card = apply_lifecycle(self.c, raw)
                if card.get("deleted_at"): cards.append(board._public(card))
            return {"cards": cards, "total": len(cards)}
