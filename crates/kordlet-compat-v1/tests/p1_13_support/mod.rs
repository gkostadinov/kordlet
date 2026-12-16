//! Helpers shared by the P1-13 integration tests: synthetic v1 data directories in the v1 data shape (written by the
//! test builder in `../v1_data` from a recorded v1 schema), journals in temporary directories, and a manual clock.
#![allow(dead_code)]

#[path = "../v1_data/mod.rs"]
pub mod v1_data;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use kordlet_compat_v1::manifest::ImportOpts;
use kordlet_compat_v1::tail::TailOpts;
use kordlet_journal::db::{self, Mode, Pragmas};
use kordlet_journal::{Journal, OpenOpts};
use kordlet_proc::FsKind;
use kordlet_types::{Clock, TsUs};
use rusqlite::Connection;
use serde_json::Value;

/// A clock the test moves by hand.
#[derive(Debug)]
pub struct ManualClock(AtomicI64);

impl ManualClock {
    pub fn at(us: i64) -> Arc<Self> {
        Arc::new(ManualClock(AtomicI64::new(us)))
    }
}

impl Clock for ManualClock {
    fn now(&self) -> TsUs {
        TsUs(self.0.load(Ordering::SeqCst))
    }
    fn monotonic_us(&self) -> u64 {
        self.0.load(Ordering::SeqCst) as u64
    }
    fn continuous_us(&self) -> u64 {
        self.0.load(Ordering::SeqCst) as u64
    }
}

pub const T0: i64 = 1_767_225_600_000_000; // 2026-01-01T00:00:00Z

/// The filesystem check of a local disk.
pub fn local(_: &Path) -> std::io::Result<FsKind> {
    Ok(FsKind::Local)
}

pub fn pragmas() -> Pragmas {
    Pragmas {
        fs_check: local,
        ..Pragmas::default()
    }
}

/// A journal in `dir` with the domain's indexes.
pub fn journal(dir: &Path) -> Journal {
    let mut o = OpenOpts::new(ManualClock::at(T0));
    o.pragmas = pragmas();
    o.reserve_bytes = 64 * 1024;
    o.indexes = kordlet_domain::indexes();
    Journal::open(dir, o).expect("open the journal")
}

pub fn import_opts() -> ImportOpts {
    ImportOpts {
        pragmas: pragmas(),
        now: Some(TsUs(T0)),
        ..ImportOpts::default()
    }
}

pub fn tail_opts(now: TsUs) -> TailOpts {
    TailOpts {
        pragmas: pragmas(),
        now,
        ..TailOpts::default()
    }
}

/// A `swarmhub.backup.v1` archive of a v1 data directory, as v1's `portable.backup` wrote it for a controller whose
/// configuration names only its data directory and token file: a manifest, the portable configuration, a snapshot of
/// the database taken with SQLite's backup, the controller token and the artifacts. Returns what v1 returned.
pub fn archive(data: &Path, out: &Path) -> Value {
    std::fs::create_dir_all(data).unwrap();
    // The controller token the archive carries (v1 reads it as a private secret file).
    let key = data.join("controller.key");
    std::fs::write(&key, "example-controller-token\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    assert!(!out.exists(), "Backup destination already exists");
    let database = data.join("controller.sqlite3");
    assert!(database.is_file(), "Controller database does not exist");
    // The writer lock excludes new claims while a separate reader takes the snapshot.
    let writer = db::open(&database, Mode::ReadWrite, pragmas()).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let running: i64 = writer
        .query_row("SELECT COUNT(*) FROM jobs WHERE status='running'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        running, 0,
        "Pause controller and wait for active jobs to finish before backup"
    );
    let temp = tempfile::tempdir().unwrap();
    let snapshot = temp.path().join("controller.sqlite3");
    {
        let reader = db::open(&database, Mode::ReadOnly, pragmas()).unwrap();
        let mut dest = db::open(&snapshot, Mode::ReadWrite, pragmas()).unwrap();
        // Every page in one step, as Python's `Connection.backup` does by default.
        let backup = rusqlite::backup::Backup::new(&reader, &mut dest).unwrap();
        assert!(matches!(backup.step(-1).unwrap(), rusqlite::backup::StepResult::Done));
    }
    let portable = r#"{
  "data_dir": "data",
  "token_file": "keys/controller.key",
  "worker_tokens": {},
  "brain_tokens": {},
  "projects": {},
  "router": {
    "endpoint_options": {}
  },
  "jev": {
    "endpoint_options": {}
  }
}"#;
    let token = std::fs::read_to_string(&key).unwrap();
    let mut members = vec![
        (
            "manifest.json".to_string(),
            br#"{"schema": "swarmhub.backup.v1", "version": "0.1.0"}"#.to_vec(),
        ),
        ("controller.json".to_string(), portable.as_bytes().to_vec()),
        ("data/controller.sqlite3".to_string(), std::fs::read(&snapshot).unwrap()),
        (
            "keys/controller.key".to_string(),
            format!("{}\n", token.trim()).into_bytes(),
        ),
    ];
    let mut artifacts: Vec<_> = std::fs::read_dir(data.join("artifacts"))
        .map(|dir| dir.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    artifacts.sort();
    for path in artifacts {
        let kept = ["json", "payload", "bundle", "png", "jpg", "jpeg", "webp", "txt"];
        let suffix = path.extension().and_then(|e| e.to_str()).unwrap_or_default();
        if path.is_file() && !path.is_symlink() && kept.contains(&suffix) {
            let name = path.file_name().unwrap().to_string_lossy();
            members.push((format!("data/artifacts/{name}"), std::fs::read(&path).unwrap()));
        }
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(out).unwrap();
    let mtime = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(file, flate2::Compression::best()));
    for (name, bytes) in &members {
        let mut header = tar::Header::new_ustar();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o600);
        header.set_mtime(mtime);
        header.set_uid(0);
        header.set_gid(0);
        header.set_entry_type(tar::EntryType::Regular);
        tar.append_data(&mut header, name, &bytes[..]).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap().flush().unwrap();
    writer.execute_batch("ROLLBACK").unwrap();
    let target = std::fs::canonicalize(out).unwrap();
    serde_json::json!({"ok": true, "archive": target.to_string_lossy()})
}

/// What v1's controller does next on a v1 data directory (see `v1_data::mutate`).
pub fn mutate(data: &Path) -> Value {
    v1_data::mutate(data).expect("the v1 controller's next writes")
}

/// A synthetic v1 data directory in the v1 data shape, written by the test builder.
pub struct V1Data {
    pub dir: tempfile::TempDir,
    pub info: Value,
}

impl V1Data {
    /// `extra` takes `--secret TEXT` (written into a result, a message and an event) and `--no-running`.
    pub fn build(extra: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let secret = extra.iter().position(|a| *a == "--secret").map(|i| extra[i + 1]);
        let running = !extra.contains(&"--no-running");
        let info = v1_data::build(&data, secret, running).expect("build the v1 data directory");
        V1Data { dir, info }
    }

    pub fn old() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let info = v1_data::old(&data).expect("build the older v1 data directory");
        V1Data { dir, info }
    }

    pub fn data(&self) -> PathBuf {
        self.dir.path().join("data")
    }

    pub fn db(&self) -> PathBuf {
        self.data().join("controller.sqlite3")
    }

    pub fn conn(&self) -> Connection {
        db::open(&self.db(), Mode::ReadOnly, pragmas()).expect("open the v1 database")
    }

    pub fn mutate(&self) -> Value {
        mutate(&self.data())
    }
}
