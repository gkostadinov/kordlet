//! Helpers shared by the P1-13 integration tests: synthetic v1 databases built by the Python oracle, journals in
//! temporary directories, and a manual clock.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;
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

fn script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("p1_13_v1_db.py")
}

/// Runs the v1 database builder and returns the JSON line it prints.
pub fn python(args: &[&str]) -> Value {
    let python = std::env::var("KORDLET_PYTHON").unwrap_or_else(|_| "python3".to_string());
    let out = Command::new(python)
        .arg(script())
        .args(args)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run python3");
    assert!(
        out.status.success(),
        "the v1 database builder failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(out.stdout.trim_ascii()).expect("the builder prints JSON")
}

/// A synthetic v1 data directory built by v1's own code.
pub struct V1Data {
    pub dir: tempfile::TempDir,
    pub info: Value,
}

impl V1Data {
    pub fn build(extra: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let mut args = vec!["build", data.to_str().unwrap()];
        args.extend_from_slice(extra);
        let info = python(&args);
        V1Data { dir, info }
    }

    pub fn old() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let info = python(&["old", data.to_str().unwrap()]);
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
        python(&["mutate", self.data().to_str().unwrap()])
    }
}
