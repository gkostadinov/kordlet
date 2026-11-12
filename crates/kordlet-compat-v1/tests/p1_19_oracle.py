"""Differential oracle of work package P1-19: runs v1's live-feed functions on JSON input.

Usage: python3 -I p1_19_oracle.py <repository root>, with one JSON request on standard input. The request names
the functions to call and the states to build:

    {"progress": [text, ...], "entries": [entry, ...], "commands": [text, ...], "findings": [text, ...],
     "durations": [seconds, ...], "links": [[job, session_id, remote_url], ...],
     "states": [{"now": float, "config": {...}, "runs": [...], "jobs": [...], "cards": [...], "workers": [...],
                 "nodes": [...], "messages": [...], "settings": {...}, "transcript": [{"job_id", "run_id", "entry"}],
                 "queries": [{"op": ..., ...}]}]}

The answer is one JSON object with the same keys. `swarmhub` is imported unmodified from the repository, the clock is
fixed at each state's `now`, and the process runs in UTC so the markdown export's local times are UTC times.
"""
from __future__ import annotations

import json
from pathlib import Path
import sys
import tempfile
import time

sys.path.insert(0, sys.argv[1])

from swarmhub import board, controller, live  # noqa: E402


def build(state, directory):
    config = {"data_dir": directory, "projects": {}, **state.get("config", {})}
    c = controller.Controller(config, router=object())
    board.get_board(c)
    with c.lock, c.store.transaction():
        for table, key in (("runs", "runs"), ("jobs", "jobs"), ("workers", "workers"), ("nodes", "nodes"), ("messages", "messages")):
            for row in state.get(key, []):
                c.store.put(table, row)
        for card in state.get("cards", []):
            c.store.db.execute("INSERT INTO board_cards(id,project,data) VALUES(?,?,?)",
                               (card["id"], card.get("project", ""), json.dumps(card)))
        for name, value in state.get("settings", {}).items():
            c.store.set_setting(name, value)
        for item in state.get("transcript", []):
            c.store.upsert_transcript(item["job_id"], item["run_id"], [item["entry"]])
    return c


def query(c, q):
    op = q["op"]
    if op == "live":
        payload = live.live(c)
        payload.pop("server_time", None)
        return payload
    if op == "job_view":
        return live.job_view(c, c.store.get("jobs", q["job_id"]))
    if op == "run_status":
        return live.run_status_text(c, c.store.get("runs", q["run_id"]))
    if op == "workspace_status":
        return live.workspace_status_text(c, q.get("project"))
    if op == "workspace_facts":
        return live.workspace_facts(c, q["project"])
    if op == "live_activity":
        return live.live_activity(c, c.store.get("jobs", q["job_id"]), q.get("limit", 8))
    if op == "markdown_job":
        return live.transcript_markdown(c, job_id=q["job_id"])
    if op == "markdown_run":
        return live.transcript_markdown(c, run_id=q["run_id"])
    if op == "job_transcript":
        result = live.job_transcript(c, q["job_id"], q.get("after", 0), q.get("limit", 500))
        return result
    if op == "run_transcript":
        return live.run_transcript(c, q["run_id"], q.get("after", 0), q.get("limit", 500))
    if op == "steer_block":
        return live.steer_block_reason(c, c.store.get("jobs", q["job_id"]))
    raise ValueError(op)


def run_state(state):
    real_time = time.time
    fixed = float(state["now"])
    with tempfile.TemporaryDirectory() as directory:
        c = build(state, directory)
        try:
            time.time = lambda: fixed
            answers = []
            for q in state.get("queries", []):
                try:
                    answers.append({"value": query(c, q)})
                except Exception as error:  # the class is part of the decision
                    answers.append({"raises": type(error).__name__})
            return answers
        finally:
            time.time = real_time
            c.store.close()


def main():
    request = json.load(sys.stdin)
    out = {
        "progress": [live.is_progress_question(t) for t in request.get("progress", [])],
        "describe": [live.describe(e) for e in request.get("entries", [])],
        "short_command": [live.short_command(t) for t in request.get("commands", [])],
        "finding": [live._finding(t) for t in request.get("findings", [])],
        "duration": [live._duration(s) for s in request.get("durations", [])],
        "links": [live.session_links(*args) for args in request.get("links", [])],
        "states": [run_state(s) for s in request.get("states", [])],
    }
    json.dump(out, sys.stdout, sort_keys=True, ensure_ascii=False, allow_nan=False)


if __name__ == "__main__":
    main()
