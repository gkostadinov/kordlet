"""Live agent feed, steering and instant progress replies (docs/live.md)."""
from __future__ import annotations

from datetime import datetime
import hashlib
import json
import re
import time

from .adapters import redact
from .store import now, uid

KINDS = {"message", "reasoning", "tool", "todo", "command", "user", "system", "result", "error"}
STEERABLE = {"implement", "plan", "review", "answer"}
MAX_STEERS = 10
RECENT_S = 30 * 60
LIMITS = {"text": 16000, "output": 8000}


_EXTRA_SECRETS = (
    (re.compile(r"(?i)(\b(?:token|auth|credential|private[_-]?key)[\w-]*[\"']?\s*[:=]\s*[\"']?)[^\s\"',}]{6,}"), r"\1[redacted]"),
    (re.compile(r"\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|AKIA[0-9A-Z]{16}|xox[abpors]-[A-Za-z0-9-]{10,}|glpat-[A-Za-z0-9_-]{20,})\b"), "[redacted]"),
    (re.compile(r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?(-----END [A-Z ]*PRIVATE KEY-----|$)"), "[redacted private key]"),
)


def scrub(value) -> str:
    """Credential patterns never enter the stored feed; everything else is kept for the owner."""
    text = redact(str(value))
    for pattern, replacement in _EXTRA_SECRETS:
        text = pattern.sub(replacement, text)
    return text


def _clip(value, limit):
    return scrub(value)[:limit] if value is not None else None


def _ts(value):
    try:
        return datetime.fromisoformat(value).timestamp() if value else None
    except (TypeError, ValueError):
        return None


def clean_entries(entries, worker_id=None) -> list[dict]:
    """Bound and redact worker-supplied entries; unknown fields are dropped."""
    if not isinstance(entries, list) or len(entries) > 200:
        raise ValueError("Transcript batches contain at most 200 entries")
    cleaned = {}
    for raw in entries:
        if not isinstance(raw, dict):
            raise ValueError("Transcript entries must be objects")
        entry_id, kind = raw.get("id"), raw.get("kind")
        if not isinstance(entry_id, str) or not re.fullmatch(r"[A-Za-z0-9_.:-]{1,120}", entry_id) or kind not in KINDS:
            raise ValueError("Transcript entry requires a valid id and kind")
        ts = raw.get("ts")
        entry = {"id": entry_id, "kind": kind,
                 "ts": float(ts) if isinstance(ts, (int, float)) and not isinstance(ts, bool) else time.time(),
                 "updated_at": now()}
        if worker_id:
            entry["worker_id"] = worker_id
        for key, limit in LIMITS.items():
            if raw.get(key) is not None:
                entry[key] = _clip(raw[key], limit)
        if isinstance(raw.get("turn"), int) and not isinstance(raw["turn"], bool):
            entry["turn"] = max(0, min(raw["turn"], 99))
        if raw.get("status") in {"running", "ok", "error", "pending", "applied", "rejected"}:
            entry["status"] = raw["status"]
        if isinstance(raw.get("exit_code"), int) and not isinstance(raw["exit_code"], bool):
            entry["exit_code"] = raw["exit_code"]
        if isinstance(raw.get("tool"), dict):
            tool = raw["tool"]
            entry["tool"] = {k: _clip(tool.get(k), n) for k, n in (("name", 120), ("title", 400), ("input", 4000)) if tool.get(k) is not None}
        if isinstance(raw.get("files"), list):
            entry["files"] = [{"path": _clip(f.get("path"), 400), "change": str(f.get("change", "update"))[:16]}
                              for f in raw["files"][:50] if isinstance(f, dict) and f.get("path")]
        if isinstance(raw.get("items"), list):
            entry["items"] = [{"text": _clip(i.get("text"), 400), "done": bool(i.get("done"))}
                              for i in raw["items"][:50] if isinstance(i, dict)]
        if isinstance(raw.get("usage"), dict):
            entry["usage"] = {k: v for k, v in list(raw["usage"].items())[:20]
                              if isinstance(k, str) and isinstance(v, (int, float)) and not isinstance(v, bool)}
        if isinstance(raw.get("steer_id"), str):
            entry["steer_id"] = raw["steer_id"][:120]
        if isinstance(raw.get("mode"), str):
            entry["mode"] = raw["mode"][:16]
        if isinstance(raw.get("session_id"), str) and re.fullmatch(r"[A-Za-z0-9_.:-]{1,160}", raw["session_id"]):
            entry["session_id"] = raw["session_id"]
        if isinstance(raw.get("url"), str) and re.fullmatch(r"https://[A-Za-z0-9.-]+(/[A-Za-z0-9._~:/?#\[\]@!$&'()*+,;=%-]*)?", raw["url"][:500]):
            entry["url"] = raw["url"][:500]
        cleaned[entry_id] = entry
    return list(cleaned.values())


def _steers(job, *statuses):
    return [s for s in job.get("steering", []) if s.get("status") in statuses]


def _public_steer(item):
    return {key: item[key] for key in ("id", "text", "mode", "status", "created_at", "applied_at", "reason") if key in item}


def pending_steer(job) -> list[dict]:
    return [{key: s[key] for key in ("id", "text", "mode", "created_at")} for s in _steers(job, "pending")] if job.get("status") == "running" else []


def record(c, worker_id: str, body: dict) -> dict:
    """Store a worker's transcript batch and hand back steering still waiting for it."""
    with c.lock, c.store.transaction():
        job = c._lease(worker_id, body, allow_cancelled=True)
        entries = clean_entries(body.get("entries", []), worker_id)
        by_id = {s["id"]: s for s in job.get("steering", [])}
        changed = False
        for entry in entries:
            item = by_id.get(entry.get("steer_id"))
            if not item:
                continue
            if entry["kind"] == "user" and item["status"] == "pending":
                item.update(status="applied", applied_at=now())
                entry.update(status="applied", text=entry.get("text") or item["text"], mode=item["mode"])
                changed = True
            elif entry.get("status") == "error" and item["status"] == "pending":
                item.update(status="rejected", reason=(entry.get("text") or "Steering unavailable")[:400])
                # Keep the owner's bubble and show why it was not delivered.
                entry.update(kind="user", text=item["text"], status="rejected", reason=item["reason"], mode=item["mode"])
                entry.pop("output", None)
                changed = True
            elif item["status"] == "rejected":
                entry.update(kind="user", text=item["text"], reason=item.get("reason"))
            entry["id"] = "steer-" + item["id"]
            entry.update(status=item["status"], mode=item["mode"])
        c.store.upsert_transcript(job["id"], job["run_id"], entries)
        if changed:
            c.store.put("jobs", job)
            c.store.event("job.steer_updated", {"job_id": job["id"], "steering": [_public_steer(s) for s in job["steering"]]}, job["run_id"])
        return {"ok": True, "cancelled": job["status"] == "cancelled", "steer": pending_steer(job)}


def settle_steering(job):
    """Steering that never reached the agent before its job finished is marked undelivered."""
    for item in job.get("steering", []):
        if item.get("status") == "pending":
            item.update(status="rejected", reason="The agent finished before this message was delivered")


def settle_transcript(c, job):
    """Tool calls still marked running when their job ended were cut off; show them as stopped."""
    stale = c.store.transcript_running(job["id"])
    if stale:
        keep = ("seq", "job_id", "run_id")
        c.store.upsert_transcript(job["id"], job["run_id"], [{**{k: v for k, v in entry.items() if k not in keep}, "status": "stopped"} for entry in stale])


def steer_block_reason(c, job) -> str | None:
    if job.get("status") != "running":
        return "The agent is not running"
    if job.get("stage") not in STEERABLE or not job.get("harness"):
        return "Trusted command stages cannot be steered"
    if job.get("evidence_only"):
        return "Context-only answers cannot be steered"
    if len(_steers(job, "pending", "applied")) >= MAX_STEERS:
        return "This agent already received the maximum of 10 steering messages"
    if not c.store.transcript_tail(job["id"], 1):
        return "This worker has not reported a live session yet"
    return None


def steer(c, job_id: str, body: dict) -> dict:
    text, mode, key = body.get("text"), body.get("mode", "queue"), body.get("idempotency_key")
    if not isinstance(text, str) or not 1 <= len(text.strip()) <= 8000:
        raise ValueError("Steering text must contain 1–8000 characters")
    if mode not in {"queue", "interrupt"}:
        raise ValueError("Steering mode must be queue or interrupt")
    if key is not None and (not isinstance(key, str) or not 1 <= len(key) <= 160):
        raise ValueError("Invalid idempotency_key")
    from .controller import Conflict
    with c.lock, c.store.transaction():
        job = c.store.get("jobs", job_id)
        if not job:
            raise KeyError("Unknown job")
        prior = next((s for s in job.get("steering", []) if key and s.get("key") == key), None)
        if prior:
            return {"steer": _public_steer(prior), "job": job_view(c, job)}
        reason = steer_block_reason(c, job)
        if reason:
            raise Conflict(reason)
        item = {"id": uid("steer"), "text": text.strip(), "mode": mode, "status": "pending", "created_at": now(), "key": key}
        job.setdefault("steering", []).append(item)
        c.store.put("jobs", job)
        c.store.put("messages", {"id": uid("msg"), "run_id": job["run_id"], "role": "user", "text": item["text"], "created_at": item["created_at"],
                                 "kind": "steer", "job_id": job_id, "steer_id": item["id"], "mode": mode})
        c.store.upsert_transcript(job_id, job["run_id"], [{"id": "steer-" + item["id"], "kind": "user", "ts": time.time(), "text": item["text"],
                                                           "steer_id": item["id"], "status": "pending", "mode": mode, "updated_at": now()}])
        c.store.event("job.steer", {"job_id": job_id, "steer_id": item["id"], "mode": mode}, job["run_id"])
        return {"steer": _public_steer(item), "job": job_view(c, job)}


def _card(c, card_id):
    if not card_id:
        return None
    try:
        row = c.store.db.execute("SELECT data FROM board_cards WHERE id=?", (card_id,)).fetchone()
    except Exception:
        return None
    return json.loads(row[0]) if row else None


def _headline(run, card, limit=160):
    title = (card or {}).get("title") or (run or {}).get("title") or (run or {}).get("idea") or ""
    title = str(title).strip().splitlines()[0] if str(title).strip() else "Untitled task"
    return title if len(title) <= limit else title[:limit - 1].rstrip() + "…"


def short_command(text, limit=120) -> str:
    """Readable command line: absolute executable/script paths shrink to their file names."""
    words = [re.split(r"[\\/]", word)[-1] if re.match(r"^([A-Za-z]:)?[\\/]", word) and len(word) > 24 else word for word in str(text).split()]
    line = " ".join(words).replace("`", "'")
    return line if len(line) <= limit else line[:limit - 1] + "…"


def describe(entry) -> str:
    """One readable line for an entry, used by tiles and instant replies."""
    if not entry:
        return ""
    kind, tool = entry.get("kind"), entry.get("tool") or {}
    if kind == "tool":
        name, title = tool.get("name", "tool"), tool.get("title") or ""
        verb = {"bash": "running", "shell": "running", "edit": "editing", "write": "writing", "multiedit": "editing", "read": "reading",
                "grep": "searching", "glob": "finding files", "webfetch": "fetching", "web_search": "searching the web",
                "websearch": "searching the web", "task": "delegating", "agent": "delegating", "todowrite": "updating its plan"}.get(name.lower(), "using " + name)
        if entry.get("files") and not title:
            title = ", ".join(f["path"] for f in entry["files"][:3])
        return (verb + (" `" + title[:120].replace("`", "'") + "`" if title else "")).strip()
    if kind == "command":
        return ("running" if entry.get("status") == "running" else "ran") + " `" + short_command((tool or {}).get("title") or entry.get("text") or "a check") + "`"
    if kind == "todo":
        items = entry.get("items", [])
        return f"plan: {sum(i.get('done') for i in items)} of {len(items)} steps done" if items else "updating its plan"
    if kind == "reasoning":
        return "thinking"
    if kind in {"message", "result", "error", "user", "system"}:
        text = re.sub(r"\s+", " ", str(entry.get("text") or "")).strip()
        sentence = re.split(r"(?<=[.!?])\s", text, maxsplit=1)[0]
        label = {"error": "error: ", "user": "you: ", "system": ""}.get(kind, "")
        return label + (sentence[:180] + ("…" if len(sentence) > 180 else ""))
    return kind or ""


def _finding(summary, limit=240) -> str:
    """The informative part of a test/review summary, without its "Reviewed <sha>." preamble."""
    text = re.sub(r"\s+", " ", str(summary or "")).strip()
    text = re.sub(r"^Reviewed (exact )?tested head [0-9a-f]{7,64}\.\s*", "", text)
    return text if len(text) <= limit else text[:limit - 1].rstrip() + "…"


def _latest(tail):
    """The agent's own latest action; the owner's steering messages are not agent activity."""
    for entry in reversed(tail):
        if entry.get("kind") in {"message", "tool", "command", "todo", "error", "result"}:
            return entry
    return next((entry for entry in reversed(tail) if entry.get("kind") != "user"), None)


def job_view(c, job, *, run=None, card=None, workers=None, counts=True) -> dict:
    run = run or c.store.get("runs", job["run_id"]) or {}
    card = card if card is not None else _card(c, run.get("card_id"))
    worker = (workers or {}).get(job.get("worker_id")) or (c.store.get("workers", job["worker_id"]) if job.get("worker_id") else None) or {}
    started, finished = _ts(job.get("started_at")), _ts(job.get("completed_at") or job.get("finished_at"))
    tail = c.store.transcript_tail(job["id"], 30)
    view = {"id": job["id"], "run_id": job["run_id"], "card_id": run.get("card_id"), "project": run.get("project") or job.get("project"),
            "task_title": _headline(run, card), "title": job.get("title") or job.get("stage", "").title(), "stage": job.get("stage"),
            "status": job.get("status"), "harness": job.get("harness"), "worker_id": job.get("worker_id"),
            "machine": job.get("machine") or worker.get("machine"), "attempt": job.get("attempt", 0),
            "started_at": job.get("started_at"), "finished_at": job.get("completed_at") or job.get("finished_at"),
            "elapsed_s": round((finished or time.time()) - started) if started else None,
            "session_id": (job.get("result") or {}).get("session_id") or job.get("session_id"),
            "steerable": job.get("status") == "running" and steer_block_reason(c, job) is None,
            "pending_steer": len(_steers(job, "pending")), "steering": [_public_steer(s) for s in job.get("steering", [])],
            "last": _latest(tail), "activity": describe(_latest(tail)),
            "evidence_only": bool(job.get("evidence_only"))}
    if not view["session_id"]:
        view["session_id"] = next((e.get("session_id") for e in reversed(tail) if e.get("session_id")), None)
    view["links"] = session_links(job, view["session_id"], next((e["url"] for e in reversed(tail) if e.get("url")), None))
    if counts:
        view["counts"] = c.store.transcript_counts(job["id"])
    return view


def session_links(job, session_id, remote_url=None) -> dict:
    """Ways to open a worker's provider session outside the hub (apps resolve sessions on the worker's own machine)."""
    links = {"machine": job.get("machine")}
    if remote_url:
        links["remote_url"] = remote_url  # Claude Remote Control: claude.ai/code and the Claude apps on any device
    if not session_id or job.get("evidence_only") or not re.fullmatch(r"[A-Za-z0-9_.:-]{1,160}", session_id):
        return links
    if job.get("harness") == "claude":
        links.update(app_url="claude://resume?session=" + session_id, resume_command="claude --resume " + session_id)
    elif job.get("harness") == "codex":
        links.update(app_url="codex://threads/" + session_id, resume_command="codex resume " + session_id)
    return links


def live(c) -> dict:
    with c.lock, c.store.transaction():
        from .controller import FRESH_SECONDS
        workers = {w["id"]: w for w in c.store.all("workers")}
        nodes = {n["id"]: n for n in c.store.all("nodes")}
        jobs = c.store.all("jobs")
        runs, cards = {}, {}
        def context(job):
            run = runs.setdefault(job["run_id"], c.store.get("runs", job["run_id"]) or {})
            card = cards.setdefault(run.get("card_id"), _card(c, run.get("card_id")))
            return run, card
        active = []
        for job in sorted((j for j in jobs if j["status"] == "running"), key=lambda j: j.get("started_at") or ""):
            run, card = context(job)
            active.append(job_view(c, job, run=run, card=card, workers=workers))
        horizon = time.time() - RECENT_S
        finished = [j for j in jobs if j["status"] in {"succeeded", "failed", "blocked", "cancelled", "lost"}
                    and (_ts(j.get("completed_at")) or 0) >= horizon and j.get("worker_id")]
        recent = []
        for job in sorted(finished, key=lambda j: j.get("completed_at") or "", reverse=True)[:12]:
            run, card = context(job)
            recent.append(job_view(c, job, run=run, card=card, workers=workers, counts=False))
        rows = []
        for worker in sorted(workers.values(), key=lambda w: w["id"]):
            node = nodes.get(worker["id"], {})
            age = time.time() - worker.get("last_seen", 0)
            rows.append({"id": worker["id"], "machine": worker.get("machine"), "online": age < FRESH_SECONDS, "last_seen_s": round(age),
                         "capacity": worker.get("capacity", 1), "harnesses": worker.get("harnesses", []),
                         "enabled": node.get("enabled", True) and not node.get("revoked", False),
                         "interactive_lane": bool(worker.get("interactive_lane")),
                         "version": worker.get("version"), "update": worker.get("update"),
                         "jobs": [view for view in active if view["worker_id"] == worker["id"]]})
        from .release import version as release_version
        return {"server_time": now(), "release": release_version(), "workers": rows, "active": active, "recent": recent,
                "queue": {s: sum(j["status"] == s for j in jobs) for s in ("queued", "running", "blocked")},
                "paused": bool(c.store.setting("paused", False))}


def job_transcript(c, job_id, after=0, limit=500) -> dict:
    with c.lock, c.store.transaction():
        job = c.store.get("jobs", job_id)
        if not job:
            raise KeyError("Unknown job")
        entries = c.store.transcript(after=after, job_id=job_id, limit=limit)
        return {"job": job_view(c, job), "entries": entries, "next_after": entries[-1]["seq"] if entries else after}


def run_transcript(c, run_id, after=0, limit=500) -> dict:
    with c.lock, c.store.transaction():
        if not c.store.get("runs", run_id):
            raise KeyError("Unknown run")
        entries = c.store.transcript(after=after, run_id=run_id, limit=limit)
        return {"entries": entries, "next_after": entries[-1]["seq"] if entries else after}


# --- instant replies -------------------------------------------------------

_PROGRESS = re.compile(r"""^\s*(
    (hi|hey|so|ok|okay)[,!.\s]+.*|
    how('?s|\s+is|\s+are)?\s+(it|things|everything|we|you|this|that|the\s+\w+)\s+(going|doing|progressing|coming(\s+along)?)|
    how('?s|\s+is)\s+(it|progress)|
    any\s+(updates?|progress|news)|
    (status|progress)(\s+update|\s+report|\s+check)?|
    updates?|
    where\s+are\s+(we|you|things)(\s+at)?|
    what('?s|\s+is)\s+(happening|going\s+on|the\s+status|the\s+progress|left|next)|
    what\s+are\s+(you|they|the\s+agents?|the\s+workers?)\s+(doing|working\s+on)|
    eta|when\s+will\s+(it|this|you)\s+be\s+(done|ready|finished)|how\s+(far|long)\b.*|
    (are\s+you|is\s+it|is\s+this|are\s+they)\s+(done|finished|stuck|working|still\s+\w+).*|
    still\s+(working|running|going).*
)\s*[?!.]*\s*$""", re.I | re.X)


def is_progress_question(text: str) -> bool:
    text = text.strip()
    if len(text) > 120:
        return False
    if re.match(r"^\s*(hi|hey|so|ok|okay)[,!.\s]+", text, re.I):
        text = re.sub(r"^\s*(hi|hey|so|ok|okay)[,!.\s]+", "", text, flags=re.I)
    return bool(_PROGRESS.match(text)) and not re.search(r"\b(why|explain|implement|change|fix|add|remove|merge|deploy)\b", text, re.I)


def _duration(seconds):
    if seconds is None:
        return ""
    seconds = int(max(0, seconds))
    if seconds < 60:
        return f"{seconds}s"
    if seconds < 3600:
        return f"{seconds // 60}m"
    return f"{seconds // 3600}h {seconds % 3600 // 60}m"


def _age(entry):
    return " (" + _duration(time.time() - entry["ts"]) + " ago)" if entry and isinstance(entry.get("ts"), (int, float)) else ""


STAGE_ORDER = ["plan", "implement", "test", "review", "merge", "deploy"]
RUN_LABEL = {"planning": "Planning", "implementing": "Implementing", "running": "Working", "testing": "Testing", "reviewing": "In review",
             "merging": "Merging", "deploying": "Deploying", "completed": "Done", "failed": "Failed", "blocked": "Needs your attention",
             "cancelled": "Cancelled", "queued": "Queued"}


def _harness(name):
    return {"codex": "Codex", "claude": "Claude"}.get(name, name or "agent")


def run_status_text(c, run) -> str:
    jobs = [j for j in c.store.all("jobs", run["id"]) if j.get("cycle", 0) == run.get("cycle", 0) or j["status"] == "running"]
    work = [j for j in jobs if j["stage"] != "answer"]
    running = [j for j in work if j["status"] == "running"]
    current = max((STAGE_ORDER.index(j["stage"]) for j in work if j["stage"] in STAGE_ORDER and j["status"] != "cancelled"), default=0)
    stage = STAGE_ORDER[current] if work else "plan"
    label = RUN_LABEL.get(run["status"], run["status"].replace("_", " ").title())
    started = _ts(run.get("created_at"))
    lines = [f"**{label}**" + (f" · {stage}" if run["status"] not in {"completed", "failed", "blocked", "cancelled"} and stage not in label.lower() else "")
             + (f" · started {_duration(time.time() - started)} ago" if started else "")]
    if running:
        lines.append("")
        lines.append("Working right now:")
        for job in running:
            tail = c.store.transcript_tail(job["id"], 30)
            latest = _latest(tail)
            elapsed = _duration(time.time() - (_ts(job.get("started_at")) or time.time()))
            where = _harness(job.get("harness")) + (" on " + job["machine"] if job.get("machine") else "") if job.get("harness") else (job.get("machine") or "worker")
            doing = describe(latest)
            lines.append(f"- **{job.get('title') or job['stage'].title()}** — {where}, {elapsed}" + (f": {doing}{_age(latest)}" if doing else ""))
    every = [j for j in c.store.all("jobs", run["id"]) if j["stage"] != "answer"]
    planned = [j for j in every if j["stage"] == "implement" and j.get("cycle", 0) == 0 and j["status"] != "cancelled"]
    if planned:
        done = sum(j["status"] == "succeeded" for j in planned)
        failed = sum(j["status"] == "failed" for j in planned)
        lines.append("")
        lines.append(f"Plan: {done} of {len(planned)} tasks implemented" + (f", {failed} failed" if failed else "") + ".")
    if run.get("cycle", 0) > 0:
        # A failed test or review in the previous cycle sent the work back for repair.
        prior = [j for j in every if j.get("cycle", 0) == run["cycle"] - 1 and j["stage"] in {"test", "review"} and j["status"] == "failed"]
        why = _finding((prior[-1].get("result") or {}).get("summary", "")) if prior else ""
        lines.append(f"Repair round {run['cycle']}: " + ((prior[-1]["stage"] + " asked for changes" + (f" ({why})" if why else "")) if prior else "fixing earlier findings") + ".")
    queued = [j for j in work if j["status"] == "queued"]
    if queued:
        by_id = {j["id"]: j for j in jobs}
        waiting = [j for j in queued if any(by_id.get(d, {}).get("status") != "succeeded" for d in j.get("depends_on", []))]
        ready = len(queued) - len(waiting)
        bits = []
        if ready:
            bits.append(f"{ready} ready and waiting for a free worker" + (" (dispatch is paused)" if c.store.setting("paused", False) else ""))
        if waiting:
            bits.append(f"{len(waiting)} waiting on earlier steps")
        lines.append("Queued: " + "; ".join(bits) + ".")
    if run["status"] in {"blocked", "failed"}:
        lines.append("")
        lines.append("Needs attention: " + str(run.get("summary") or "no summary recorded")[:400])
    elif run.get("recovery", {}).get("status") in {"waiting"}:
        lines.append("Recovery: " + str(run["recovery"].get("summary") or run.get("summary") or "waiting")[:300])
    elif run["status"] == "completed":
        lines.append("")
        lines.append(str(run.get("summary") or "Finished.")[:600])
    nxt = {"plan": "Next: implementation starts as soon as the plan is validated.",
           "implement": "Next: trusted tests run on the combined result once every task finishes, then an independent review.",
           "test": "Next: an independent review of the exact tested commit.",
           "review": "Next: the project's completion step (verify, merge or deploy) once the review approves."}.get(stage)
    if nxt and run["status"] not in {"completed", "failed", "blocked", "cancelled"}:
        lines.append(nxt)
    return "\n".join(lines)


def workspace_status_text(c, project=None) -> str:
    from .controller import TERMINAL
    from .projects import archived_projects
    hidden = archived_projects(c)
    runs = [r for r in c.store.all("runs") if r.get("kind") not in {"session_history", "brainstorm", "workspace"}
            and (not project or r.get("project") == project) and r.get("project") not in hidden]
    jobs = c.store.all("jobs")
    running = [j for j in jobs if j["status"] == "running" and j["stage"] != "answer" and (not project or j.get("project") == project)]
    active_runs = [r for r in runs if r["status"] not in TERMINAL]
    day = time.time() - 86400
    attention = [r for r in runs if r["status"] in {"blocked", "failed"} and (_ts(r.get("updated_at")) or 0) >= day]
    finished = [r for r in runs if r["status"] == "completed" and (_ts(r.get("updated_at")) or 0) >= day]
    workers = c.store.all("workers")
    from .controller import FRESH_SECONDS
    online = [w for w in workers if time.time() - w.get("last_seen", 0) < FRESH_SECONDS]
    lines = [f"**{len(active_runs)} task{'s' if len(active_runs) != 1 else ''} in flight**, {len(running)} agent{'s' if len(running) != 1 else ''} working, "
             f"{len(online)} of {len(workers)} machines online" + (" · dispatch paused" if c.store.setting("paused", False) else "") + "."]
    if running:
        lines += ["", "Working right now:"]
        for job in running:
            run = c.store.get("runs", job["run_id"]) or {}
            latest = _latest(c.store.transcript_tail(job["id"], 30))
            doing = describe(latest)
            lines.append(f"- **{_headline(run, _card(c, run.get('card_id')), 80)}** · {job['stage']} ({job.get('title') or ''}) — "
                         f"{_harness(job.get('harness')) if job.get('harness') else 'trusted checks'} on {job.get('machine') or job.get('worker_id')}, "
                         f"{_duration(time.time() - (_ts(job.get('started_at')) or time.time()))}" + (f": {doing}{_age(latest)}" if doing else ""))
    if attention:
        lines += ["", "Needs you:"]
        for run in sorted(attention, key=lambda r: r.get("updated_at") or "", reverse=True)[:6]:
            lines.append(f"- **{_headline(run, _card(c, run.get('card_id')), 80)}** — {describe({'kind': 'message', 'text': run.get('summary') or run['status']})}")
    if finished:
        lines += ["", f"Finished in the last 24h: {len(finished)}."]
    return "\n".join(lines)


def workspace_run(c, project):
    """One durable conversation per project for questions that are not about a single task."""
    run_id = "run-workspace-" + hashlib.sha256(project.encode()).hexdigest()[:20]
    run = c.store.get("runs", run_id)
    if not run:
        settings = c.project(project)
        run = {"id": run_id, "project": project, "idea": "Workspace conversation", "summary": "", "status": "completed", "kind": "workspace",
               "source": "workspace", "created_at": now(), "updated_at": now(), "cycle": 0,
               "brain_harness": settings.get("planner_harness", "codex")}
        c.store.put("runs", run)
    return run


def workspace_facts(c, project) -> dict:
    agents = []
    for job in c.store.all("jobs"):
        if job["status"] != "running" or job["stage"] == "answer" or job.get("project") != project:
            continue
        run = c.store.get("runs", job["run_id"]) or {}
        agents.append({"task": _headline(run, _card(c, run.get("card_id"))), "run_id": job["run_id"], "stage": job["stage"], "job": job.get("title"),
                       "harness": job.get("harness"), "machine": job.get("machine"), "recent_activity": live_activity(c, job, 6)})
    facts = {"project": project, "workspace_status": workspace_status_text(c, project)[:4000], "active_agents": agents}
    while len(json.dumps(facts, ensure_ascii=False)) > 7500 and facts["active_agents"]:
        facts["active_agents"].pop()
        facts["omitted_agents"] = facts.get("omitted_agents", 0) + 1
    return facts


def _default_project(c):
    projects = list(c.config.get("projects", {}))
    preferred = c.config.get("project_management", {}).get("default_project")
    return preferred if preferred in projects else (projects[0] if projects else None)


def ask(c, body) -> dict:
    """Workspace-wide question: progress is answered at once; anything else goes to a context-only brain."""
    text = body.get("text")
    if not isinstance(text, str) or not 1 <= len(text.strip()) <= 4000:
        raise ValueError("Question must contain 1–4000 characters")
    project = body.get("project") if isinstance(body.get("project"), str) else None
    with c.lock, c.store.transaction():
        status = workspace_status_text(c, project)
        if is_progress_question(text) or not (project or _default_project(c)):
            return {"answer": status, "source": "controller_live", "created_at": now(), "progress_question": True}
        run = workspace_run(c, project or _default_project(c))
    result = c.message(run["id"], {"text": text, **({"idempotency_key": body["idempotency_key"]} if isinstance(body.get("idempotency_key"), str) else {})})
    return {"answer": None, "status_answer": status, "source": "agent_pending", "created_at": now(), "progress_question": False,
            "run_id": run["id"], "message": result.get("message"), "job": result.get("job")}


def live_activity(c, job, limit=8) -> list[str]:
    """Short recent activity lines for answer-agent evidence."""
    lines = []
    for entry in c.store.transcript_tail(job["id"], 60):
        if entry.get("kind") in {"reasoning", "system"}:
            continue
        line = describe(entry)
        if line and (not lines or lines[-1] != line):
            lines.append(line[:240])
    return lines[-limit:]


def _fence(text) -> list[str]:
    return ["", "~~~~", str(text).replace("~~~~", "~~~"), "~~~~"]


def _entry_markdown(entry) -> list[str]:
    kind, tool = entry.get("kind"), entry.get("tool") or {}
    when = datetime.fromtimestamp(entry["ts"]).strftime("%H:%M:%S") if isinstance(entry.get("ts"), (int, float)) else ""
    if kind == "tool":
        lines = [f"- `{when}` **{tool.get('name', 'tool')}** {tool.get('title') or ''} — {entry.get('status', '')}".rstrip(" —")]
        if tool.get("input"):
            lines += ["  <details><summary>input</summary>", *_fence(tool["input"]), "  </details>"]
        if entry.get("output"):
            lines += ["  <details><summary>output</summary>", *_fence(entry["output"]), "  </details>"]
        return lines
    if kind == "command":
        return [f"- `{when}` **command** `{tool.get('title') or entry.get('text') or ''}` — exit {entry.get('exit_code', '?')}", *_fence(entry.get("output", ""))]
    if kind == "todo":
        return [f"- `{when}` **plan**", *("  - [" + ("x" if item.get("done") else " ") + "] " + str(item.get("text")) for item in entry.get("items", []))]
    label = {"message": "Agent", "reasoning": "Thinking", "user": "You", "system": "System", "result": "Result", "error": "Error"}.get(kind, kind)
    return [f"**{label}** `{when}`" + (f" ({entry['status']})" if kind == "user" and entry.get("status") else ""), "", str(entry.get("text") or ""), ""]


def transcript_markdown(c, *, job_id=None, run_id=None) -> str:
    """A readable export of a job's or a whole task's transcript."""
    with c.lock, c.store.transaction():
        if job_id:
            job = c.store.get("jobs", job_id)
            if not job:
                raise KeyError("Unknown job")
            jobs, run = [job], c.store.get("runs", job["run_id"]) or {}
        else:
            run = c.store.get("runs", run_id)
            if not run:
                raise KeyError("Unknown run")
            jobs = sorted(c.store.all("jobs", run_id), key=lambda j: j.get("started_at") or j.get("created_at") or "")
        lines = ["# " + _headline(run, _card(c, run.get("card_id"))), "",
                 f"Run `{run.get('id')}` · project `{run.get('project')}` · status {run.get('status')}", ""]
        if not job_id:
            lines += ["## Conversation", ""]
            for msg in c.store.all("messages", run["id"]):
                lines += [f"**{'You' if msg['role'] == 'user' else 'Kordlet'}** `{msg.get('created_at', '')[:19]}`", "", msg.get("text", ""), ""]
        for job in jobs:
            entries = c.store.transcript(job_id=job["id"], limit=1000)
            if not entries and not job_id:
                continue
            where = " · ".join(x for x in (_harness(job.get("harness")) if job.get("harness") else "trusted commands", job.get("machine"), job.get("status")) if x)
            lines += [f"## {job.get('title') or job['stage'].title()} ({job['stage']})", "", where, ""]
            for entry in entries:
                lines += _entry_markdown(entry)
            lines.append("")
        return "\n".join(lines)


def fingerprint(value) -> str:
    return hashlib.sha256(json.dumps(value, sort_keys=True, default=str).encode()).hexdigest()
