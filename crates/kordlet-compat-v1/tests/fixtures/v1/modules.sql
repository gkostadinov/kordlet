-- The DDL v1's controller modules run at start (BoardManager, BrainstormManager, HubIntake, SessionHistory,
-- AuthManager), in their order. Recorded from v1 before its removal; it cannot be regenerated.
CREATE TABLE IF NOT EXISTS board_cards(id TEXT PRIMARY KEY,project TEXT NOT NULL,data TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS board_submissions(id TEXT PRIMARY KEY,card_id TEXT NOT NULL,digest TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS board_run_events ON events(run_id,kind,id);
CREATE TABLE IF NOT EXISTS brainstorm_drafts(id TEXT PRIMARY KEY,project TEXT NOT NULL,data TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS brainstorm_requests(id TEXT PRIMARY KEY,digest TEXT NOT NULL,data TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS hub_intake_origins(
                task_id TEXT PRIMARY KEY,card_id TEXT NOT NULL,project TEXT NOT NULL,
                source_updated_at TEXT NOT NULL,fingerprint TEXT NOT NULL,imported_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS session_history_imports(
                session_key TEXT PRIMARY KEY,project TEXT NOT NULL,card_id TEXT NOT NULL,
                run_id TEXT NOT NULL,updated_at TEXT NOT NULL,source_identity TEXT);
CREATE UNIQUE INDEX IF NOT EXISTS history_source_identity ON session_history_imports(source_identity) WHERE source_identity IS NOT NULL;
CREATE TABLE IF NOT EXISTS auth_credentials(id TEXT PRIMARY KEY,name TEXT NOT NULL,public_key BLOB NOT NULL,sign_count INTEGER NOT NULL,created_at TEXT NOT NULL,last_used_at TEXT);
CREATE TABLE IF NOT EXISTS auth_challenges(id TEXT PRIMARY KEY,purpose TEXT NOT NULL,challenge BLOB NOT NULL,expires REAL NOT NULL,name TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS auth_sessions(id TEXT PRIMARY KEY,token_hash TEXT UNIQUE NOT NULL,credential_id TEXT NOT NULL,created REAL NOT NULL,last_seen REAL NOT NULL,expires REAL NOT NULL,revoked INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS auth_meta(id TEXT PRIMARY KEY,value BLOB NOT NULL);
