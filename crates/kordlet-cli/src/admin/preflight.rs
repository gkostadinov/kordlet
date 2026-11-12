//! `kordlet admin preflight`: checks that the disk can hold what the sidecar and the flip need (`ARCHITECTURE.md`
//! 11.2).
//!
//! The need is computed from the actual sizes, never assumed, and the check refuses unless free space covers the
//! need plus a floor of 1.5 GiB. The sum, in bytes:
//!
//! ```text
//! v1          the v1 database and its WAL, when a v1 database is given
//! journal     the larger of the existing journal.db (with its WAL) and v1: an import is at most as big as its source
//! transcript  the existing transcript.db (with its WAL); when none exists yet, v1: it only holds a part of it
//! mirror      flip only: one more copy of the v1 database (the journal's size when no v1 database is given)
//! backup      flip only: the pre-flip backup, journal plus transcript
//! slots       two copies of this binary, one per launcher slot
//! wal         128 MiB: the live v1 WAL may grow to the tailer's 64 MiB pause limit, and the journal's own WAL as far
//! reserve     64 MiB: the file the journal releases when the disk is full
//! need        journal + transcript + mirror + backup + slots + wal + reserve
//! required    need + 1.5 GiB
//! ```
//!
//! The check passes when free space on the data directory's disk is at least `required`. `run` is the entry point the
//! sidecar calls before it starts; the command line prints the table, or JSON with `--json`, and exits 1 when the
//! disk is short.

use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};
use serde_json::{Value, json};

use crate::config::{self, Failure};

/// The floor of free space the disk keeps beyond the computed need: 1.5 GiB.
pub const FLOOR_BYTES: u64 = 1536 * 1024 * 1024;
/// The room for write-ahead logs: the tailer's 64 MiB pause limit on v1's WAL and as much for the journal's.
pub const WAL_HEADROOM_BYTES: u64 = 128 * 1024 * 1024;
/// The reserve file of the journal.
pub const RESERVE_BYTES: u64 = kordlet_journal::reserve::RESERVE_BYTES;
/// The binary slots of the launcher.
pub const BINARY_SLOTS: u64 = 2;

/// What the preflight found: every term of the sum, and the verdict's inputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreflightReport {
    /// Whether the flip's terms (the mirror and the pre-flip backup) were counted.
    pub flip: bool,
    pub v1: u64,
    pub journal: u64,
    pub transcript: u64,
    pub mirror: u64,
    pub backup: u64,
    pub slots: u64,
    pub wal_headroom: u64,
    pub reserve: u64,
    /// The sum of the terms.
    pub need: u64,
    /// The floor of free space kept beyond the need.
    pub floor: u64,
    /// `need + floor`.
    pub required: u64,
    /// Free bytes on the data directory's disk.
    pub free: u64,
}

impl PreflightReport {
    /// The report as JSON.
    pub fn to_json(&self) -> Value {
        json!({
            "ok": self.free >= self.required,
            "flip": self.flip,
            "free": self.free,
            "required": self.required,
            "need": self.need,
            "floor": self.floor,
            "terms": {
                "v1": self.v1, "journal": self.journal, "transcript": self.transcript, "mirror": self.mirror,
                "backup": self.backup, "slots": self.slots, "wal_headroom": self.wal_headroom,
                "reserve": self.reserve,
            },
        })
    }
}

/// Why the preflight failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreflightFailure {
    /// The disk has less free space than the need plus the floor.
    Short(PreflightReport),
    /// A size could not be measured.
    Unreadable { what: &'static str, reason: String },
}

impl std::fmt::Display for PreflightFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PreflightFailure::Short(r) => write!(
                f,
                "not enough free space: {} bytes free, {} required ({} needed plus the {} byte floor); short by {} bytes",
                r.free,
                r.required,
                r.need,
                r.floor,
                r.required - r.free
            ),
            PreflightFailure::Unreadable { what, reason } => write!(f, "cannot measure {what}: {reason}"),
        }
    }
}

impl std::error::Error for PreflightFailure {}

/// The measured inputs of the sum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Sizes {
    /// The v1 database with its WAL, when one is given.
    pub v1_db: Option<u64>,
    /// The existing `journal.db` with its WAL.
    pub journal: u64,
    /// The existing `transcript.db` with its WAL; zero when there is none.
    pub transcript: u64,
    /// This binary.
    pub binary: u64,
}

/// The sum of `ARCHITECTURE.md` 11.2 from measured sizes and the free space; pure.
pub fn compute(sizes: &Sizes, flip: bool, free: u64) -> PreflightReport {
    let v1 = sizes.v1_db.unwrap_or(0);
    let journal = sizes.journal.max(v1);
    let transcript = if sizes.transcript > 0 { sizes.transcript } else { v1 };
    let (mirror, backup) = if flip {
        (sizes.v1_db.unwrap_or(journal), journal + transcript)
    } else {
        (0, 0)
    };
    let slots = BINARY_SLOTS * sizes.binary;
    let need = journal + transcript + mirror + backup + slots + WAL_HEADROOM_BYTES + RESERVE_BYTES;
    PreflightReport {
        flip,
        v1,
        journal,
        transcript,
        mirror,
        backup,
        slots,
        wal_headroom: WAL_HEADROOM_BYTES,
        reserve: RESERVE_BYTES,
        need,
        floor: FLOOR_BYTES,
        required: need + FLOOR_BYTES,
        free,
    }
}

/// Answers the free bytes of the disk that holds a directory.
pub type FreeProbe = Box<dyn Fn(&Path) -> io::Result<u64>>;

/// What the preflight asks the machine.
pub struct Probe {
    /// Free bytes of the disk that holds a directory.
    pub free: FreeProbe,
    /// The size of this binary.
    pub binary: Box<dyn Fn() -> io::Result<u64>>,
}

impl Probe {
    /// The real machine.
    pub fn system() -> Probe {
        Probe {
            free: Box::new(kordlet_proc::sysfacts::free_disk),
            binary: Box::new(|| Ok(std::fs::metadata(std::env::current_exe()?)?.len())),
        }
    }
}

/// The size of a database file and of its `-wal` file; zero when the file does not exist.
fn database_bytes(path: &Path) -> io::Result<u64> {
    let size = |p: &Path| match std::fs::metadata(p) {
        Ok(meta) => Ok(meta.len()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e),
    };
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    Ok(size(path)? + size(Path::new(&wal))?)
}

/// The nearest ancestor of a path that exists, because free space is asked of a directory that is there.
fn existing_ancestor(path: &Path) -> PathBuf {
    let mut at = path;
    while !at.exists() {
        match at.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => at = parent,
            _ => return PathBuf::from("."),
        }
    }
    at.to_path_buf()
}

/// Measures, computes and judges, with the machine behind `probe`.
pub fn run_with(
    data_dir: &Path,
    v1_db: Option<&Path>,
    flip: bool,
    probe: &Probe,
) -> Result<PreflightReport, PreflightFailure> {
    let unreadable = |what: &'static str| {
        move |e: io::Error| PreflightFailure::Unreadable {
            what,
            reason: e.to_string(),
        }
    };
    let v1_size = match v1_db {
        Some(path) => {
            if !path.is_file() {
                return Err(PreflightFailure::Unreadable {
                    what: "the v1 database",
                    reason: "no such file".to_string(),
                });
            }
            Some(database_bytes(path).map_err(unreadable("the v1 database"))?)
        }
        None => None,
    };
    let sizes = Sizes {
        v1_db: v1_size,
        journal: database_bytes(&data_dir.join(kordlet_journal::db::JOURNAL_FILE))
            .map_err(unreadable("the journal"))?,
        transcript: database_bytes(&data_dir.join(kordlet_journal::transcript::TRANSCRIPT_FILE))
            .map_err(unreadable("the transcript database"))?,
        binary: (probe.binary)().map_err(unreadable("this binary"))?,
    };
    let free =
        (probe.free)(&existing_ancestor(data_dir)).map_err(unreadable("the free space of the data directory"))?;
    let report = compute(&sizes, flip, free);
    if report.free >= report.required {
        Ok(report)
    } else {
        Err(PreflightFailure::Short(report))
    }
}

/// Adds up what the data directory needs from the actual sizes and fails unless free space covers it.
pub fn run(data_dir: &Path, v1_db: Option<&Path>, flip: bool) -> Result<PreflightReport, PreflightFailure> {
    run_with(data_dir, v1_db, flip, &Probe::system())
}

/// The `preflight` command.
pub fn command() -> Command {
    config::target_args(Command::new("preflight"))
        .about("Check that the disk can hold what a flip needs")
        .arg(
            Arg::new("flip")
                .long("flip")
                .action(ArgAction::SetTrue)
                .help("Also count the pre-flip backup and the mirror"),
        )
        .arg(
            Arg::new("v1-db")
                .long("v1-db")
                .value_name("PATH")
                .help("The v1 database the journal will be imported from"),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print the report as JSON"),
        )
}

fn mib(bytes: u64) -> String {
    format!("{:>10.1} MiB", bytes as f64 / (1024.0 * 1024.0))
}

fn table(r: &PreflightReport) -> String {
    let mut out = String::new();
    for (name, bytes) in [
        ("journal", r.journal),
        ("transcript", r.transcript),
        ("mirror", r.mirror),
        ("pre-flip backup", r.backup),
        ("binary slots", r.slots),
        ("WAL headroom", r.wal_headroom),
        ("reserve file", r.reserve),
    ] {
        out.push_str(&format!("  {name:<16}{}\n", mib(bytes)));
    }
    out.push_str(&format!("  {:<16}{}\n", "needed", mib(r.need)));
    out.push_str(&format!("  {:<16}{}\n", "floor", mib(r.floor)));
    out.push_str(&format!("  {:<16}{}\n", "required", mib(r.required)));
    out.push_str(&format!("  {:<16}{}\n", "free", mib(r.free)));
    out
}

fn preflight(matches: &ArgMatches) -> Result<bool, Failure> {
    let target = config::target(matches)?;
    let v1_db = matches.get_one::<String>("v1-db").map(PathBuf::from);
    let flip = matches.get_flag("flip");
    let json = matches.get_flag("json");
    let (report, ok) = match run(&target.data_dir, v1_db.as_deref(), flip) {
        Ok(report) => (report, true),
        Err(PreflightFailure::Short(report)) => (report, false),
        Err(other) => return Err(other.into()),
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&report.to_json())?);
    } else {
        println!("Disk preflight for {}", target.data_dir.display());
        print!("{}", table(&report));
        if ok {
            println!("ok: {} to spare", mib(report.free - report.required).trim());
        } else {
            println!("FAILED: short by {}", mib(report.required - report.free).trim());
        }
    }
    Ok(ok)
}

/// Runs the `preflight` command (the clap entry point; `run` is the library entry other modules call).
pub fn cli(matches: &ArgMatches) -> ExitCode {
    match preflight(matches) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(failure) => config::finish("preflight", Err(failure)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;

    fn fixture() -> Sizes {
        Sizes {
            v1_db: Some(93 * MIB),
            journal: 0,
            transcript: 0,
            binary: 30 * MIB,
        }
    }

    #[test]
    fn the_sum_is_the_documented_one() {
        let r = compute(&fixture(), false, 10 * 1024 * MIB);
        assert_eq!(r.journal, 93 * MIB, "a new journal is at most the size of its source");
        assert_eq!(
            r.transcript,
            93 * MIB,
            "an unimported transcript is bounded by its source"
        );
        assert_eq!(
            (r.mirror, r.backup),
            (0, 0),
            "the flip's terms are not counted before the flip"
        );
        assert_eq!(r.slots, 60 * MIB);
        assert_eq!(r.wal_headroom, 128 * MIB);
        assert_eq!(r.reserve, 64 * MIB);
        assert_eq!(r.need, (93 + 93 + 60 + 128 + 64) * MIB);
        assert_eq!(r.floor, 1536 * MIB);
        assert_eq!(r.required, r.need + 1536 * MIB);
    }

    #[test]
    fn the_flip_adds_the_mirror_and_the_backup() {
        let r = compute(&fixture(), true, 0);
        assert_eq!(r.mirror, 93 * MIB, "one more copy of the v1 database");
        assert_eq!(r.backup, (93 + 93) * MIB, "the journal and the transcript");
        assert_eq!(r.need, (93 + 93 + 93 + 186 + 60 + 128 + 64) * MIB);
        // Without a v1 database the mirror is as big as the journal.
        let r = compute(
            &Sizes {
                v1_db: None,
                journal: 100 * MIB,
                transcript: 40 * MIB,
                binary: 10 * MIB,
            },
            true,
            0,
        );
        assert_eq!(
            (r.journal, r.transcript, r.mirror, r.backup),
            (100 * MIB, 40 * MIB, 100 * MIB, 140 * MIB)
        );
    }

    #[test]
    fn an_existing_journal_counts_by_its_actual_size() {
        let r = compute(
            &Sizes {
                v1_db: Some(93 * MIB),
                journal: 150 * MIB,
                transcript: 40 * MIB,
                binary: 30 * MIB,
            },
            false,
            0,
        );
        assert_eq!((r.journal, r.transcript), (150 * MIB, 40 * MIB));
        let none = compute(&Sizes::default(), false, 0);
        assert_eq!(none.need, WAL_HEADROOM_BYTES + RESERVE_BYTES);
    }

    fn probe(free: u64, binary: u64) -> Probe {
        Probe {
            free: Box::new(move |_| Ok(free)),
            binary: Box::new(move || Ok(binary)),
        }
    }

    fn sparse(path: &Path, len: u64) {
        let file = std::fs::File::create(path).expect("create");
        file.set_len(len).expect("set length");
    }

    #[test]
    fn it_fails_one_byte_under_the_sum_and_passes_at_it() {
        let dir = tempfile::tempdir().expect("temp dir");
        let v1 = dir.path().join("controller.sqlite3");
        sparse(&v1, 90 * MIB);
        sparse(&dir.path().join("controller.sqlite3-wal"), 3 * MIB);
        let data = dir.path().join("data");
        std::fs::create_dir(&data).expect("data dir");
        sparse(&data.join("journal.db"), 10 * MIB);
        sparse(&data.join("transcript.db"), 40 * MIB);
        let expected = compute(
            &Sizes {
                v1_db: Some(93 * MIB),
                journal: 10 * MIB,
                transcript: 40 * MIB,
                binary: 25 * MIB,
            },
            true,
            0,
        );
        assert_eq!(expected.journal, 93 * MIB, "the v1 database with its WAL");
        assert_eq!(expected.transcript, 40 * MIB);
        let required = expected.required;
        let ok = run_with(&data, Some(&v1), true, &probe(required, 25 * MIB)).expect("exactly enough passes");
        assert_eq!(ok.required, required);
        assert_eq!(ok.free, required);
        let short = run_with(&data, Some(&v1), true, &probe(required - 1, 25 * MIB)).unwrap_err();
        let PreflightFailure::Short(report) = &short else {
            panic!("a shortfall: {short}");
        };
        assert_eq!(report.required - report.free, 1, "short by one byte");
        assert!(short.to_string().contains("short by 1 bytes"), "{short}");
        // Without the flip the terms of the flip are not asked for.
        let before = run_with(&data, Some(&v1), false, &probe(u64::MAX / 2, 25 * MIB)).expect("passes");
        assert!(before.required < required);
    }

    #[test]
    fn a_missing_v1_database_is_an_error_not_a_zero() {
        let dir = tempfile::tempdir().expect("temp dir");
        let error = run_with(
            dir.path(),
            Some(&dir.path().join("none.sqlite3")),
            false,
            &probe(u64::MAX / 2, 1),
        )
        .unwrap_err();
        assert_eq!(
            error,
            PreflightFailure::Unreadable {
                what: "the v1 database",
                reason: "no such file".to_string()
            }
        );
        assert!(error.to_string().starts_with("cannot measure the v1 database"));
    }

    #[test]
    fn a_data_directory_that_does_not_exist_yet_asks_its_nearest_ancestor() {
        let dir = tempfile::tempdir().expect("temp dir");
        let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
        let record = seen.clone();
        let probe = Probe {
            free: Box::new(move |p| {
                *record.lock().unwrap() = Some(p.to_path_buf());
                Ok(u64::MAX / 2)
            }),
            binary: Box::new(|| Ok(1)),
        };
        run_with(&dir.path().join("a/b/c"), None, false, &probe).expect("passes");
        assert_eq!(seen.lock().unwrap().as_deref(), Some(dir.path()));
    }

    #[test]
    fn the_report_is_json_with_every_term() {
        let r = compute(&fixture(), true, 1);
        let j = r.to_json();
        assert_eq!(j["ok"], json!(false));
        assert_eq!(j["required"], json!(r.required));
        assert_eq!(j["terms"]["mirror"], json!(93 * MIB));
        assert_eq!(j["terms"].as_object().map(|t| t.len()), Some(8));
        let text = table(&r);
        assert!(text.contains("pre-flip backup") && text.contains("required"), "{text}");
    }

    #[test]
    fn the_real_machine_can_be_measured() {
        let dir = tempfile::tempdir().expect("temp dir");
        let result = run(dir.path(), None, false);
        match result {
            Ok(r) => assert!(r.free >= r.required),
            Err(PreflightFailure::Short(r)) => assert!(r.free < r.required),
            Err(other) => panic!("the machine could not be measured: {other}"),
        }
    }
}
