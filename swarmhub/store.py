"""Local durable state. SQLite is intentionally never placed on network storage."""
from __future__ import annotations

from contextlib import contextmanager
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import sqlite3
import threading
import uuid


def now() -> str:
    return datetime.now(timezone.utc).isoformat()


def uid(prefix: str) -> str:
    return f"{prefix}-{uuid.uuid4().hex}"


class Store:
    def __init__(self, data_dir: str):
        root = Path(data_dir).expanduser().resolve()
        root.mkdir(parents=True, exist_ok=True, mode=0o700)
        self.path = root / "controller.sqlite3"
        self.lock = threading.RLock()
        # Live readers (the browser stream) wait here; writers notify after each change.
        self.changed = threading.Condition()
        self.db = sqlite3.connect(self.path, timeout=10, check_same_thread=False, isolation_level=None)
        os.chmod(self.path, 0o600)
        self.db.row_factory = sqlite3.Row
        self.db.execute("PRAGMA journal_mode=WAL")
        self.db.execute("PRAGMA synchronous=FULL")
        self.db.executescript("""
            CREATE TABLE IF NOT EXISTS runs(id TEXT PRIMARY KEY, status TEXT NOT NULL, data TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS jobs(id TEXT PRIMARY KEY, run_id TEXT NOT NULL, status TEXT NOT NULL, data TEXT NOT NULL);
            CREATE INDEX IF NOT EXISTS jobs_run ON jobs(run_id);
            CREATE TABLE IF NOT EXISTS workers(id TEXT PRIMARY KEY, data TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS nodes(id TEXT PRIMARY KEY, data TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS events(id INTEGER PRIMARY KEY AUTOINCREMENT, run_id TEXT, kind TEXT NOT NULL, data TEXT NOT NULL, created_at TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS messages(id TEXT PRIMARY KEY, run_id TEXT NOT NULL, data TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS settings(key TEXT PRIMARY KEY, data TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS submissions(key TEXT PRIMARY KEY, run_id TEXT NOT NULL, digest TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS transcript(job_id TEXT NOT NULL, entry_id TEXT NOT NULL, run_id TEXT NOT NULL, seq INTEGER NOT NULL,
                data TEXT NOT NULL, PRIMARY KEY(job_id, entry_id));
            CREATE INDEX IF NOT EXISTS transcript_seq ON transcript(seq);
            CREATE INDEX IF NOT EXISTS transcript_run ON transcript(run_id, seq);
        """)
        self._seq = self.db.execute("SELECT COALESCE(MAX(seq), 0) FROM transcript").fetchone()[0]

    @contextmanager
    def transaction(self):
        with self.lock:
            self.db.execute("BEGIN IMMEDIATE")
            try:
                yield self
                self.db.execute("COMMIT")
            except BaseException:
                self.db.execute("ROLLBACK")
                raise

    def put(self, table: str, data: dict):
        assert table in {"runs", "jobs", "workers", "messages", "nodes"}
        if table in {"jobs", "messages"}:
            names = ["id", "run_id"]
        else:
            names = ["id"]
        if table in {"runs", "jobs"}:
            names.append("status")
        values = [data[k] for k in names] + [json.dumps(data, allow_nan=False)]
        names.append("data")
        self.db.execute(f"INSERT INTO {table} ({','.join(names)}) VALUES ({','.join('?' for _ in names)}) "
                        f"ON CONFLICT(id) DO UPDATE SET {','.join(n+'=excluded.'+n for n in names[1:])}", values)

    def get(self, table: str, entity_id: str) -> dict | None:
        assert table in {"runs", "jobs", "workers", "messages", "nodes"}
        row = self.db.execute(f"SELECT data FROM {table} WHERE id=?", (entity_id,)).fetchone()
        return json.loads(row[0]) if row else None

    def all(self, table: str, run_id: str | None = None) -> list[dict]:
        assert table in {"runs", "jobs", "workers", "messages", "nodes"}
        sql = f"SELECT data FROM {table}"
        args = ()
        if run_id is not None:
            assert table in {"jobs", "messages"}
            sql += " WHERE run_id=?"
            args = (run_id,)
        return [json.loads(row[0]) for row in self.db.execute(sql, args)]

    def event(self, kind: str, data: dict, run_id: str | None = None) -> int:
        row = self.db.execute("INSERT INTO events(run_id,kind,data,created_at) VALUES(?,?,?,?)",
                              (run_id, kind, json.dumps(data, allow_nan=False), now())).lastrowid
        self.notify()
        return row

    def notify(self):
        with self.changed:
            self.changed.notify_all()

    def wait_change(self, timeout: float):
        with self.changed:
            self.changed.wait(timeout)

    def upsert_transcript(self, job_id: str, run_id: str, entries: list[dict]) -> list[dict]:
        """Insert or replace entries by (job_id, id); every write gets a new global seq."""
        stored = []
        for entry in entries:
            self._seq += 1
            value = {**entry, "seq": self._seq, "job_id": job_id, "run_id": run_id}
            self.db.execute("INSERT INTO transcript(job_id,entry_id,run_id,seq,data) VALUES(?,?,?,?,?) "
                            "ON CONFLICT(job_id,entry_id) DO UPDATE SET seq=excluded.seq,data=excluded.data",
                            (job_id, entry["id"], run_id, self._seq, json.dumps(value, allow_nan=False)))
            stored.append(value)
        if stored:
            self.notify()
        return stored

    def transcript_entry(self, job_id: str, entry_id: str) -> dict | None:
        row = self.db.execute("SELECT data FROM transcript WHERE job_id=? AND entry_id=?", (job_id, entry_id)).fetchone()
        return json.loads(row[0]) if row else None

    def transcript(self, *, after: int = 0, job_id: str | None = None, run_id: str | None = None, limit: int = 500) -> list[dict]:
        sql, args = "SELECT data FROM transcript WHERE seq>?", [after]
        if job_id:
            sql += " AND job_id=?"; args.append(job_id)
        if run_id:
            sql += " AND run_id=?"; args.append(run_id)
        sql += " ORDER BY seq LIMIT ?"; args.append(max(1, min(int(limit), 1000)))
        return [json.loads(row[0]) for row in self.db.execute(sql, args)]

    def transcript_running(self, job_id: str) -> list[dict]:
        rows = self.db.execute("SELECT data FROM transcript WHERE job_id=? AND json_extract(data,'$.status')='running'", (job_id,)).fetchall()
        return [json.loads(row[0]) for row in rows]

    def transcript_tail(self, job_id: str, limit: int = 40) -> list[dict]:
        rows = self.db.execute("SELECT data FROM transcript WHERE job_id=? ORDER BY seq DESC LIMIT ?", (job_id, limit)).fetchall()
        return [json.loads(row[0]) for row in reversed(rows)]

    def transcript_counts(self, job_id: str) -> dict:
        counts = {"messages": 0, "tools": 0, "edits": 0, "errors": 0}
        for kind, status, data in self.db.execute(
                "SELECT json_extract(data,'$.kind'), json_extract(data,'$.status'), json_extract(data,'$.tool.name') FROM transcript WHERE job_id=?", (job_id,)):
            if kind == "message": counts["messages"] += 1
            if kind == "tool":
                counts["tools"] += 1
                if str(data or "").lower() in {"edit", "write", "multiedit", "notebookedit", "apply_patch"}: counts["edits"] += 1
            if kind == "error" or kind == "tool" and status == "error": counts["errors"] += 1
        return counts

    def transcript_seq(self) -> int:
        return self._seq

    def events(self, after: int = 0, run_id: str | None = None, limit: int = 500) -> list[dict]:
        sql = "SELECT * FROM events WHERE id>?"
        args: list = [after]
        if run_id:
            sql += " AND run_id=?"
            args.append(run_id)
        sql += " ORDER BY id LIMIT ?"
        args.append(min(limit, 500))
        return [{**dict(r), "data": json.loads(r["data"])} for r in self.db.execute(sql, args)]

    def setting(self, key: str, default=None):
        row = self.db.execute("SELECT data FROM settings WHERE key=?", (key,)).fetchone()
        return json.loads(row[0]) if row else default

    def set_setting(self, key: str, value):
        self.db.execute("INSERT INTO settings(key,data) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET data=excluded.data",
                        (key, json.dumps(value)))

    def close(self):
        with self.lock:
            self.db.close()
