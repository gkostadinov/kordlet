"""Local durable state. SQLite is intentionally never placed on the NAS."""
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
        """)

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
        return self.db.execute("INSERT INTO events(run_id,kind,data,created_at) VALUES(?,?,?,?)",
                               (run_id, kind, json.dumps(data, allow_nan=False), now())).lastrowid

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
