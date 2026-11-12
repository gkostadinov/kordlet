//! The lease-token vault: plaintext tokens of v1-protocol leases (`ARCHITECTURE.md` 3.6, 10.2, 11.5).
//!
//! The journal holds only a lease token's hash. A v1 worker presents the plaintext on every heartbeat, and a v1
//! controller started on the mirror after a handback needs it in the job row, so the plaintext of every live
//! v1-protocol lease is kept here: `v1-mirror/lease-tokens.sqlite3`, mode 0600 in a 0700 directory, opened through
//! `kordlet_journal::db`, with `secure_delete` on so removed tokens are overwritten. The importer stores the token of
//! every running job, the v1 facade (P1-16) stores each new grant before it answers the worker, the mirror (P3-01)
//! reads them, and closing the compat window wipes the file.
//!
//! Nothing here logs or formats a token: `Debug` shows the path only.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use kordlet_journal::JournalError;
use kordlet_journal::db::{self, Mode, Pragmas};
use rusqlite::{Connection, OptionalExtension, params};

/// The vault's file, relative to the data directory.
pub const VAULT_FILE: &str = "v1-mirror/lease-tokens.sqlite3";

/// The plaintext lease tokens of v1-protocol leases.
pub struct TokenVault {
    path: PathBuf,
    conn: Mutex<Connection>,
}

impl std::fmt::Debug for TokenVault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenVault")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

/// The vault's schema version (`PRAGMA user_version`).
pub const VAULT_SCHEMA: i64 = 1;

fn sqlite(e: rusqlite::Error) -> JournalError {
    JournalError::from(e)
}

impl TokenVault {
    /// The vault of a data directory.
    pub fn default_path(data_dir: &Path) -> PathBuf {
        data_dir.join(VAULT_FILE)
    }

    /// Opens (and creates) the vault at `path`; its directory is made private.
    pub fn open(path: &Path, pragmas: Pragmas) -> Result<Self, JournalError> {
        if let Some(dir) = path.parent() {
            db::private_dir(dir)?;
        }
        let conn = db::open(path, Mode::ReadWrite, pragmas)?;
        conn.execute_batch("PRAGMA secure_delete=ON;").map_err(sqlite)?;
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(sqlite)?;
        if version > VAULT_SCHEMA {
            return Err(JournalError::TooNew {
                min_reader: version,
                ours: VAULT_SCHEMA,
            });
        }
        if version < VAULT_SCHEMA {
            // Numbered migrations (`ARCHITECTURE.md` 3.6); version 1 is the first schema.
            conn.execute_batch(
                "BEGIN IMMEDIATE;
                 CREATE TABLE IF NOT EXISTS lease_tokens (job TEXT NOT NULL, attempt INTEGER NOT NULL,
                                                          token TEXT NOT NULL, PRIMARY KEY (job, attempt)) STRICT;
                 PRAGMA user_version = 1;
                 COMMIT;",
            )
            .map_err(sqlite)?;
        }
        Ok(TokenVault {
            path: path.to_path_buf(),
            conn: Mutex::new(conn),
        })
    }

    /// The vault's file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn with<R>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<R>) -> Result<R, JournalError> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        f(&conn).map_err(sqlite)
    }

    /// Stores the token of one attempt (replacing any earlier one); durable when this returns.
    pub fn put(&self, job: &str, attempt: i64, token: &str) -> Result<(), JournalError> {
        self.with(|c| {
            c.execute(
                "INSERT INTO lease_tokens (job, attempt, token) VALUES (?1, ?2, ?3)
                 ON CONFLICT (job, attempt) DO UPDATE SET token = excluded.token",
                params![job, attempt, token],
            )
            .map(|_| ())
        })
    }

    /// The token of one attempt.
    pub fn get(&self, job: &str, attempt: i64) -> Result<Option<String>, JournalError> {
        self.with(|c| {
            c.query_row(
                "SELECT token FROM lease_tokens WHERE job = ?1 AND attempt = ?2",
                params![job, attempt],
                |r| r.get(0),
            )
            .optional()
        })
    }

    /// Removes the token of one attempt; whether there was one.
    #[allow(clippy::should_implement_trait)]
    pub fn drop(&self, job: &str, attempt: i64) -> Result<bool, JournalError> {
        self.with(|c| {
            c.execute(
                "DELETE FROM lease_tokens WHERE job = ?1 AND attempt = ?2",
                params![job, attempt],
            )
            .map(|n| n > 0)
        })
    }

    /// Removes every token of `job` except the one of `keep` (all of them when `keep` is `None`); returns how many
    /// were removed. The importer calls it when a lease ends or moves to a new attempt.
    pub fn retain(&self, job: &str, keep: Option<i64>) -> Result<usize, JournalError> {
        self.with(|c| match keep {
            Some(attempt) => c.execute(
                "DELETE FROM lease_tokens WHERE job = ?1 AND attempt <> ?2",
                params![job, attempt],
            ),
            None => c.execute("DELETE FROM lease_tokens WHERE job = ?1", params![job]),
        })
    }

    /// The number of stored tokens.
    pub fn len(&self) -> Result<usize, JournalError> {
        self.with(|c| c.query_row("SELECT COUNT(*) FROM lease_tokens", [], |r| r.get::<_, i64>(0)))
            .map(|n| usize::try_from(n).unwrap_or(0))
    }

    /// Whether the vault holds no token.
    pub fn is_empty(&self) -> Result<bool, JournalError> {
        self.len().map(|n| n == 0)
    }

    /// Removes every token and compacts the file, so no token survives in free pages; returns how many there were.
    pub fn wipe(&self) -> Result<usize, JournalError> {
        self.with(|c| {
            let n = c.execute("DELETE FROM lease_tokens", [])?;
            c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); VACUUM;")?;
            Ok(n)
        })
    }
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: starts this module's service, or returns `None` when it has nothing to run.
pub fn service(deps: &kordlet_controller::ServiceDeps) -> Option<kordlet_controller::ServiceHandle> {
    let _ = deps;
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local(_: &Path) -> std::io::Result<kordlet_proc::FsKind> {
        Ok(kordlet_proc::FsKind::Local)
    }

    fn vault(dir: &Path) -> TokenVault {
        let pragmas = Pragmas {
            fs_check: local,
            ..Pragmas::default()
        };
        TokenVault::open(&TokenVault::default_path(dir), pragmas).unwrap()
    }

    #[test]
    fn the_vault_is_versioned_and_refuses_a_newer_schema() {
        let dir = tempfile::tempdir().unwrap();
        let v = vault(dir.path());
        v.put("job-1", 1, "tok-a").unwrap();
        let version: i64 = v
            .with(|c| c.query_row("PRAGMA user_version", [], |r| r.get(0)))
            .unwrap();
        assert_eq!(version, VAULT_SCHEMA);
        drop(v);
        assert_eq!(vault(dir.path()).get("job-1", 1).unwrap().as_deref(), Some("tok-a"));
        let pragmas = Pragmas {
            fs_check: local,
            ..Pragmas::default()
        };
        let conn = db::open(&TokenVault::default_path(dir.path()), Mode::ReadWrite, pragmas.clone()).unwrap();
        conn.execute_batch("PRAGMA user_version = 99;").unwrap();
        drop(conn);
        assert!(matches!(
            TokenVault::open(&TokenVault::default_path(dir.path()), pragmas),
            Err(JournalError::TooNew { min_reader: 99, .. })
        ));
    }

    #[test]
    fn tokens_are_put_read_dropped_and_wiped() {
        let dir = tempfile::tempdir().unwrap();
        let v = vault(dir.path());
        assert!(v.is_empty().unwrap());
        v.put("job-1", 1, "tok-a").unwrap();
        v.put("job-1", 1, "tok-b").unwrap();
        v.put("job-2", 3, "tok-c").unwrap();
        assert_eq!(v.get("job-1", 1).unwrap().as_deref(), Some("tok-b"));
        assert_eq!(v.get("job-1", 2).unwrap(), None);
        assert_eq!(v.len().unwrap(), 2);
        assert!(v.drop("job-1", 1).unwrap());
        assert!(!v.drop("job-1", 1).unwrap());
        v.put("job-3", 1, "tok-d").unwrap();
        v.put("job-3", 2, "tok-e").unwrap();
        assert_eq!(v.retain("job-3", Some(2)).unwrap(), 1);
        assert_eq!(v.get("job-3", 2).unwrap().as_deref(), Some("tok-e"));
        assert_eq!(v.retain("job-3", None).unwrap(), 1);
        assert_eq!(v.get("job-3", 2).unwrap(), None);
        assert_eq!(v.wipe().unwrap(), 1);
        assert!(v.is_empty().unwrap());
        assert!(!format!("{v:?}").contains("tok-"));
        let reopened = vault(dir.path());
        assert!(reopened.is_empty().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn the_vault_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let v = vault(dir.path());
        v.put("job-1", 1, "tok").unwrap();
        let mode = std::fs::metadata(v.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dir_mode = std::fs::metadata(v.path().parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
    }

    #[test]
    fn wiped_tokens_leave_no_bytes_in_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let v = vault(dir.path());
        let token = "kordlet-canary-vault-token-0123456789";
        v.put("job-1", 1, token).unwrap();
        v.wipe().unwrap();
        drop(v);
        let mut bytes = std::fs::read(TokenVault::default_path(dir.path())).unwrap();
        let mut wal = TokenVault::default_path(dir.path()).into_os_string();
        wal.push("-wal");
        bytes.extend(std::fs::read(PathBuf::from(wal)).unwrap_or_default());
        assert!(!bytes.windows(token.len()).any(|w| w == token.as_bytes()));
    }
}
