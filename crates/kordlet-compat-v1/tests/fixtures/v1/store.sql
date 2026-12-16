-- The DDL v1's Store runs when it opens a data directory (swarmhub/store.py), in its order.
-- Recorded from v1 before its removal; it cannot be regenerated.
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
