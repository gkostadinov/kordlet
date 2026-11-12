//! `kordlet admin import-v1`: imports a v1 database into a journal, and translates its configuration.
//!
//! The import (`kordlet_compat_v1::manifest::import`) opens the v1 database read-only through SQLite's backup API,
//! never writes to it, is deterministic and is idempotent: a second run appends nothing. Before a real import the disk
//! preflight runs (`admin preflight`), because the import is what grows the disk. `--dry-run` writes nothing at all:
//! it copies the v1 database to a private scratch file, removes the copy on every exit path, and reports the tables,
//! row counts and hash roots the import would produce, the tables it does not know and the rows that hold a `NaN`.
//!
//! `--controller-json` translates a v1 `controller.json` into a `kordlet.toml` (`kordlet_compat_v1::config_v1`); without
//! `--db` it does only that. The source is never edited and its secret files are referenced, not copied. The translation is checked against the
//! strict schema before it is written, `--write-config` refuses to overwrite a file, and under `--dry-run` it only
//! reports what it would write and which keys it kept under `[passthrough]`.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Arg, ArgAction, ArgMatches, Command};
use kordlet_compat_v1::config_v1;
use kordlet_compat_v1::manifest::{self, ImportOpts};
use kordlet_journal::db::Pragmas;
use serde_json::{Value, json};

use super::preflight::{self, PreflightFailure, Probe};
use crate::config::{self, Failure, Kordlet};
use crate::controller;

/// The largest `controller.json` read.
const MAX_JSON_BYTES: u64 = 1024 * 1024;

/// The `import-v1` command.
pub fn command() -> Command {
    config::target_args(Command::new("import-v1"))
        .about("Import a v1 database")
        .arg(
            Arg::new("db")
                .long("db")
                .value_name("PATH")
                .help("The v1 database")
                .required_unless_present("controller-json"),
        )
        .arg(
            Arg::new("dry-run")
                .long("dry-run")
                .action(ArgAction::SetTrue)
                .help("Report what would be imported; write nothing"),
        )
        .arg(
            Arg::new("controller-json")
                .long("controller-json")
                .value_name("PATH")
                .help("Translate this v1 controller.json into a kordlet.toml (with --db, also import)"),
        )
        .arg(
            Arg::new("write-config")
                .long("write-config")
                .value_name("PATH")
                .help("Where to write the translated kordlet.toml (a new file)"),
        )
}

/// A scratch directory that holds a copy of the v1 database, removed when dropped.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// What an import would do, from a scratch copy of the v1 database. Writes nothing that outlives the call.
pub fn dry_run(v1_db: &Path, scratch_root: &Path) -> Result<Value, Failure> {
    if !v1_db.is_file() {
        return Err(Failure(format!("no v1 database at {}", v1_db.display())));
    }
    let dir = scratch_root.join(format!("kordlet-import-dry-{}", std::process::id()));
    kordlet_proc::private_dir(&dir).map_err(|e| Failure(format!("cannot prepare a scratch directory: {e}")))?;
    let _scratch = Scratch(dir.clone());
    let pragmas = Pragmas::default();
    let conn = manifest::snapshot(v1_db, &dir.join("snapshot.sqlite3"), &pragmas)?;
    let infos = manifest::table_infos(&conn)?;
    let (built, nonfinite) = manifest::build(&conn)?;
    let unknown: Vec<&str> = infos.iter().filter(|t| !t.known).map(|t| t.name.as_str()).collect();
    let events = built.table("events").map_or(0, |t| t.rows);
    Ok(json!({
        "snapshot_sha256": built.snapshot_sha256,
        "tables": serde_json::to_value(&built.tables)?,
        "unknown_tables": unknown,
        "v1_events": events,
        "nonfinite_rows": nonfinite.len(),
    }))
}

/// Imports a v1 database into the journal of `data_dir`, after the disk preflight, holding the directory's lock.
pub fn import_into(
    data_dir: &Path,
    v1_db: &Path,
    head_key: Option<Vec<u8>>,
    floor_bytes: u64,
    probe: &Probe,
) -> Result<Value, Failure> {
    match preflight::run_with(data_dir, Some(v1_db), false, probe) {
        Ok(_) => {}
        Err(failure @ PreflightFailure::Short(_)) => {
            return Err(Failure(format!(
                "{failure}; run `kordlet admin preflight` for the numbers"
            )));
        }
        Err(other) => return Err(other.into()),
    }
    let _lock = controller::lock_data_dir(data_dir)?;
    let journal = controller::open_journal(
        data_dir,
        Arc::new(kordlet_proc::clock::SystemClock),
        head_key,
        floor_bytes,
    )?;
    let report = manifest::import(v1_db, &journal, &ImportOpts::default());
    journal.close();
    Ok(serde_json::to_value(report?)?)
}

/// Translates a v1 `controller.json` and, unless `dry`, writes the result to `out` (which must not exist).
pub fn translate(controller_json: &Path, out: Option<&Path>, dry: bool) -> Result<Value, Failure> {
    let meta = std::fs::metadata(controller_json)
        .map_err(|e| Failure(format!("cannot read {}: {}", controller_json.display(), e.kind())))?;
    if !meta.is_file() || meta.len() > MAX_JSON_BYTES {
        return Err(Failure(format!(
            "{} must be a regular file of at most 1 MiB",
            controller_json.display()
        )));
    }
    let text = std::fs::read_to_string(controller_json)
        .map_err(|e| Failure(format!("cannot read {}: {}", controller_json.display(), e.kind())))?;
    let source: Value = serde_json::from_str(&text).map_err(|e| {
        Failure(format!(
            "{} is not valid JSON (line {}, column {})",
            controller_json.display(),
            e.line(),
            e.column()
        ))
    })?;
    let base = controller_json.parent().unwrap_or(Path::new("."));
    let base = std::path::absolute(base).unwrap_or_else(|_| base.to_path_buf());
    let translated = config_v1::translate_in(&source, Some(&base))?;
    let rendered = translated.to_toml_string("controller.json")?;
    // A file the controller would refuse is not written.
    Kordlet::parse(&rendered, &base, "kordlet.toml")?;
    if let Some(out) = out
        && !dry
    {
        if out.exists() {
            return Err(Failure(format!(
                "{} already exists; it is not overwritten",
                out.display()
            )));
        }
        kordlet_proc::atomic_write(out, rendered.as_bytes(), true)
            .map_err(|e| Failure(format!("cannot write {}: {e}", out.display())))?;
    } else if out.is_none() && !dry {
        return Err(Failure(
            "--controller-json needs --write-config (or --dry-run)".to_string(),
        ));
    }
    Ok(json!({
        "written": if dry { Value::Null } else { out.map_or(Value::Null, |o| json!(o.to_string_lossy())) },
        "passthrough": translated.passthrough,
        "dropped_nulls": translated.dropped_nulls,
    }))
}

fn import(matches: &ArgMatches) -> Result<(), Failure> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let dry = matches.get_flag("dry-run");
    let mut result = serde_json::Map::new();
    result.insert("dry_run".into(), Value::Bool(dry));
    if let Some(path) = matches.get_one::<String>("controller-json") {
        let out = matches.get_one::<String>("write-config").map(|p| cwd.join(p));
        result.insert("config".into(), translate(&cwd.join(path), out.as_deref(), dry)?);
    } else if matches.get_one::<String>("write-config").is_some() {
        return Err(Failure("--write-config needs --controller-json".to_string()));
    }
    if let Some(db) = matches.get_one::<String>("db") {
        let db = cwd.join(db);
        if dry {
            result.insert("import".into(), dry_run(&db, &std::env::temp_dir())?);
        } else {
            let target = config::target(matches)?;
            let grant = kordlet_net::LiveGrant::issue("admin import-v1");
            let (head_key, floor) = match &target.config {
                Some(c) => (c.head_key(&grant)?, c.limits.disk_floor_mib * 1024 * 1024),
                None => (None, kordlet_journal::reserve::MIN_FREE_BYTES),
            };
            result.insert(
                "import".into(),
                import_into(&target.data_dir, &db, head_key, floor, &Probe::system())?,
            );
        }
    }
    println!("{}", serde_json::to_string_pretty(&Value::Object(result))?);
    Ok(())
}

/// Runs the `import-v1` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    config::finish("import-v1", import(matches))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn probe(free: u64) -> Probe {
        Probe {
            free: Box::new(move |_| Ok(free)),
            binary: Box::new(|| Ok(1)),
        }
    }

    fn write(path: &Path, value: &Value) {
        std::fs::write(path, serde_json::to_vec_pretty(value).expect("json")).expect("write");
    }

    fn controller_json() -> Value {
        json!({
            "host": "127.0.0.1", "port": 8787, "data_dir": "data", "token_file": "keys/controller.key",
            "worker_tokens": {"worker-1": "keys/w1.key"},
            "projects": {"demo": {"authorization": "Fixture scope", "max_attempts": 2, "future_key": 1}},
            "unknown_top_key": {"x": 1},
        })
    }

    #[test]
    fn a_controller_file_is_translated_without_touching_its_source() {
        let dir = tempfile::tempdir().expect("temp dir");
        let source = dir.path().join("controller.json");
        write(&source, &controller_json());
        let before = std::fs::read(&source).expect("read");
        let out = dir.path().join("kordlet.toml");
        let report = translate(&source, Some(&out), false).expect("translates");
        assert_eq!(
            std::fs::read(&source).expect("read"),
            before,
            "the source is never edited"
        );
        assert_eq!(report["written"], json!(out.to_string_lossy()));
        let mut kept: Vec<&str> = report["passthrough"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        kept.sort();
        assert_eq!(kept, ["projects.demo.future_key", "unknown_top_key"]);
        // What was written is what the controller reads, with the secrets referenced where they were.
        let loaded = Kordlet::load(&out).expect("the translation loads");
        assert_eq!(loaded.secrets.admin_token_file, dir.path().join("keys/controller.key"));
        assert_eq!(loaded.project_ids(), ["demo"]);
        assert!(
            !dir.path().join("keys").exists(),
            "no secret file was created or copied"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&out).expect("metadata").permissions().mode();
            assert_eq!(mode & 0o077, 0, "the translation is private");
        }
        // A second run does not overwrite.
        let error = translate(&source, Some(&out), false).unwrap_err();
        assert!(error.0.contains("already exists"), "{}", error.0);
    }

    #[test]
    fn a_dry_translation_writes_nothing() {
        let dir = tempfile::tempdir().expect("temp dir");
        let source = dir.path().join("controller.json");
        write(&source, &controller_json());
        let out = dir.path().join("kordlet.toml");
        let report = translate(&source, Some(&out), true).expect("translates");
        assert_eq!(report["written"], Value::Null);
        assert!(!out.exists());
        let nothing = translate(&source, None, true).expect("a dry run needs no output file");
        assert_eq!(nothing["passthrough"].as_array().map(Vec::len), Some(2));
        let error = translate(&source, None, false).unwrap_err();
        assert!(error.0.contains("--write-config"), "{}", error.0);
    }

    #[test]
    fn a_translation_the_controller_would_refuse_is_not_written() {
        let dir = tempfile::tempdir().expect("temp dir");
        let source = dir.path().join("controller.json");
        // v1 itself refuses a project without its human-authorized scope.
        write(
            &source,
            &json!({"token_file": "k", "projects": {"demo": {"max_attempts": 2}}}),
        );
        let out = dir.path().join("kordlet.toml");
        let error = translate(&source, Some(&out), false).unwrap_err();
        assert!(error.0.contains("projects.demo.authorization"), "{}", error.0);
        assert!(!out.exists());
        std::fs::write(&source, "{not json").expect("write");
        assert!(
            translate(&source, Some(&out), false)
                .unwrap_err()
                .0
                .contains("not valid JSON")
        );
        let missing = translate(&dir.path().join("none.json"), Some(&out), false).unwrap_err();
        assert!(missing.0.contains("cannot read"), "{}", missing.0);
    }

    #[test]
    fn a_real_import_stops_on_a_full_disk_before_it_writes() {
        let dir = tempfile::tempdir().expect("temp dir");
        let v1 = dir.path().join("controller.sqlite3");
        std::fs::write(&v1, b"not even a database").expect("write");
        let data = dir.path().join("data");
        let error = import_into(&data, &v1, None, 0, &probe(10)).unwrap_err();
        assert!(error.0.contains("not enough free space"), "{}", error.0);
        assert!(error.0.contains("kordlet admin preflight"), "{}", error.0);
        assert!(!data.exists(), "nothing was created");
    }

    /// A v1 data directory built by v1's own code (the builder of the importer's tests), and its database.
    fn v1_database(dir: &Path) -> PathBuf {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../kordlet-compat-v1/tests/p1_13_v1_db.py");
        let data = dir.join("v1data");
        let python = std::env::var("KORDLET_PYTHON").unwrap_or_else(|_| "python3".to_string());
        let out = std::process::Command::new(python)
            .arg(script)
            .arg("build")
            .arg(&data)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .output()
            .expect("run python3");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        data.join("controller.sqlite3")
    }

    #[test]
    fn an_import_reads_the_v1_database_and_a_second_one_changes_nothing() {
        let dir = tempfile::tempdir().expect("temp dir");
        let v1 = v1_database(dir.path());
        let before = kordlet_types::sha256(&std::fs::read(&v1).expect("read"));
        let dry = dry_run(&v1, dir.path()).expect("dry run");
        let events = dry["v1_events"].as_u64().expect("an event count");
        assert!(events > 0, "{dry}");
        assert!(dry["tables"].as_array().is_some_and(|t| !t.is_empty()));
        assert!(
            std::fs::read_dir(dir.path())
                .expect("list")
                .flatten()
                .all(|e| !e.file_name().to_string_lossy().starts_with("kordlet-import-dry")),
            "the scratch copy of the v1 database is gone"
        );
        let data = dir.path().join("data");
        let first = import_into(&data, &v1, None, 0, &probe(u64::MAX / 2)).expect("imports");
        assert_eq!(first["v1_events"].as_u64(), Some(events));
        assert_eq!(first["manifest_journaled"], json!(true));
        assert_eq!(
            first["nonfinite"].as_array().map(Vec::len).map(|n| json!(n)),
            Some(dry["nonfinite_rows"].clone()),
            "the dry run counts the rows the import reports as holding a NaN"
        );
        assert_eq!(
            first["manifest"]["tables"], dry["tables"],
            "the dry run reports what the import then produced"
        );
        let second = import_into(&data, &v1, None, 0, &probe(u64::MAX / 2)).expect("imports again");
        assert_eq!(second["events_appended"], json!(0), "a second import appends nothing");
        assert_eq!(second["manifest_journaled"], json!(false));
        assert_eq!(
            kordlet_types::sha256(&std::fs::read(&v1).expect("read")),
            before,
            "the v1 database was not written"
        );
    }

    #[test]
    fn an_import_refuses_a_data_directory_that_is_in_use() {
        let dir = tempfile::tempdir().expect("temp dir");
        let v1 = v1_database(dir.path());
        let data = dir.path().join("data");
        let _held = controller::lock_data_dir(&data).expect("lock");
        let error = import_into(&data, &v1, None, 0, &probe(u64::MAX / 2)).unwrap_err();
        assert!(error.0.contains("another controller or admin command"), "{}", error.0);
    }

    #[test]
    fn a_missing_v1_database_is_an_error() {
        let dir = tempfile::tempdir().expect("temp dir");
        let error = dry_run(&dir.path().join("none.sqlite3"), dir.path()).unwrap_err();
        assert!(error.0.contains("no v1 database"), "{}", error.0);
        let error = import_into(
            &dir.path().join("data"),
            &dir.path().join("none.sqlite3"),
            None,
            0,
            &probe(u64::MAX / 2),
        )
        .unwrap_err();
        assert!(error.0.contains("v1 database"), "{}", error.0);
    }
}
