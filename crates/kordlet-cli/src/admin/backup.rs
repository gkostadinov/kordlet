//! `kordlet admin backup`: writes an online backup of a controller's data directory.
//!
//! The databases are copied with SQLite's online backup API from a read-only connection, and the blobs of the
//! content-addressed store are copied as files, so the command works while the controller runs and never opens the
//! journal for writing: there is still one writer. The result is the layout `kordlet_journal::backup` writes (a
//! directory with `journal.db`, `transcript.db`, `cas/` and a `manifest.json` that lists every file with its size and
//! SHA-256 and names the chain head), and `kordlet_journal::backup::verify_backup` checks it. The output directory
//! must not exist.
//!
//! `--ship-to host:path` copies the finished backup to another machine with `scp` (no shell, key-based
//! authentication only: `BatchMode`), so an older backup can leave a host that is short of disk. The local backup is
//! kept whatever the copy does.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::{Arg, ArgMatches, Command};
use kordlet_journal::backup::{BackupFile, BackupManifest, FORMAT, verify_backup};
use kordlet_journal::chain::Checkpoint;
use kordlet_journal::db::{self, JOURNAL_FILE, Mode, Pragmas};
use kordlet_journal::transcript::TRANSCRIPT_FILE;
use kordlet_proc::run::{Runner, SystemRunner};
use kordlet_proc::{BoundedCommand, CancelToken};
use kordlet_types::hash::to_hex;
use serde_json::json;

use crate::config::{self, Failure};

/// The longest a copy to another host may take.
const SHIP_DEADLINE: Duration = Duration::from_secs(3600);

/// The `backup` command.
pub fn command() -> Command {
    config::target_args(Command::new("backup"))
        .about("Write an online backup of the data directory")
        .arg(
            Arg::new("output")
                .long("output")
                .value_name("PATH")
                .help("Where to write the backup (a new directory)")
                .required(true),
        )
        .arg(
            Arg::new("ship-to")
                .long("ship-to")
                .value_name("HOST:PATH")
                .help("Copy the backup to another host with scp"),
        )
}

fn file_entry(root: &Path, rel: &str) -> Result<BackupFile, Failure> {
    let bytes = std::fs::read(root.join(rel))?;
    Ok(BackupFile {
        path: rel.to_string(),
        size: bytes.len() as u64,
        sha256: to_hex(&kordlet_types::sha256(&bytes)),
    })
}

fn copy_database(src: &Path, dest: &Path) -> Result<(), Failure> {
    let conn = db::open(src, Mode::ReadOnly, Pragmas::default())?;
    kordlet_journal::migrate::backup_file(&conn, dest, Pragmas::default())?;
    Ok(())
}

/// Writes a backup of `data_dir` into `dest` without opening the journal for writing. Safe while a controller runs.
pub fn backup_dir(data_dir: &Path, dest: &Path) -> Result<BackupManifest, Failure> {
    let journal = data_dir.join(JOURNAL_FILE);
    if !journal.is_file() {
        return Err(Failure(format!("there is no journal in {}", data_dir.display())));
    }
    if dest.exists() {
        return Err(Failure("the backup destination already exists".to_string()));
    }
    db::private_dir(dest)?;
    let mut files = vec![JOURNAL_FILE.to_string()];
    copy_database(&journal, &dest.join(JOURNAL_FILE))?;
    let transcript = data_dir.join(TRANSCRIPT_FILE);
    if transcript.is_file() {
        copy_database(&transcript, &dest.join(TRANSCRIPT_FILE))?;
        files.push(TRANSCRIPT_FILE.to_string());
    }
    if data_dir.join("cas").is_dir() {
        let cas = kordlet_journal::cas::Cas::open(&data_dir.join("cas"))?;
        for digest in cas.list()? {
            let hex = digest.hex();
            let rel = format!("cas/sha256/{}/{}/{}", &hex[0..2], &hex[2..4], hex);
            let bytes = cas
                .get(&digest)?
                .ok_or_else(|| Failure(format!("blob {hex} vanished during the backup")))?;
            let target = dest.join(&rel);
            if let Some(parent) = target.parent() {
                db::private_dir(parent)?;
            }
            std::fs::write(&target, bytes)?;
            files.push(rel);
        }
    }
    let copied = db::open(&dest.join(JOURNAL_FILE), Mode::ReadOnly, Pragmas::default())?;
    let (seq, hash) = kordlet_journal::events::head(&copied)?;
    let schema_version = kordlet_journal::migrate::user_version(&copied)?;
    drop(copied);
    let entries = files
        .iter()
        .map(|rel| file_entry(dest, rel))
        .collect::<Result<Vec<_>, _>>()?;
    let manifest = BackupManifest {
        format: FORMAT.to_string(),
        created_us: kordlet_proc::clock::wall_us().0,
        schema_version,
        head: (seq > 0).then(|| Checkpoint { seq, hash }.to_text()),
        files: entries,
    };
    std::fs::write(dest.join("manifest.json"), serde_json::to_vec_pretty(&manifest)?)?;
    verify_backup(dest)?;
    Ok(manifest)
}

/// A `host:path` the backup may be shipped to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShipTarget {
    pub host: String,
    pub path: String,
}

impl ShipTarget {
    /// Parses `host:path`. The host is a name, an address or `user@host`; it may not start with `-`, which `scp`
    /// would read as an option, and neither part may hold whitespace or control characters.
    pub fn parse(text: &str) -> Result<ShipTarget, Failure> {
        let bad = || Failure("--ship-to must look like host:path".to_string());
        let (host, path) = text.split_once(':').ok_or_else(bad)?;
        let host_ok = !host.is_empty()
            && !host.starts_with('-')
            && host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '@' | '[' | ']'));
        let path_ok = !path.is_empty() && !path.chars().any(|c| c.is_control() || c.is_whitespace());
        if host_ok && path_ok {
            Ok(ShipTarget {
                host: host.to_string(),
                path: path.to_string(),
            })
        } else {
            Err(bad())
        }
    }

    /// The `scp` command line: key-based authentication only, no prompt, no shell.
    pub fn argv(&self, backup: &Path) -> Vec<OsString> {
        let mut argv: Vec<OsString> = ["scp", "-r", "-q", "-o", "BatchMode=yes", "--"]
            .into_iter()
            .map(OsString::from)
            .collect();
        argv.push(backup.as_os_str().to_owned());
        argv.push(format!("{}:{}", self.host, self.path).into());
        argv
    }
}

/// Copies a finished backup to another host with `runner`.
pub fn ship(runner: &dyn Runner, backup: &Path, target: &ShipTarget) -> Result<(), Failure> {
    let cwd = backup.parent().unwrap_or(Path::new(".")).to_path_buf();
    let command = BoundedCommand::new(target.argv(backup), cwd, SHIP_DEADLINE);
    let mut sink = kordlet_proc::run::NullSink;
    match runner.run(&command, &mut sink, &CancelToken::new()) {
        Ok(result) if result.success() => Ok(()),
        Ok(result) => Err(Failure(format!(
            "the copy to {} failed ({}); the backup is kept at {}",
            target.host,
            match (result.exit_code, result.timed_out) {
                (_, true) => "it timed out".to_string(),
                (Some(code), _) => format!("scp exited with {code}"),
                (None, _) => "scp was stopped".to_string(),
            },
            backup.display()
        ))),
        Err(e) => Err(Failure(format!(
            "the copy to {} could not run ({e}); the backup is kept at {}",
            target.host,
            backup.display()
        ))),
    }
}

fn backup(matches: &ArgMatches) -> Result<(), Failure> {
    let target = config::target(matches)?;
    let cwd = std::env::current_dir().unwrap_or_default();
    let output: PathBuf = cwd.join(
        matches
            .get_one::<String>("output")
            .map(String::as_str)
            .unwrap_or_default(),
    );
    let ship_to = matches
        .get_one::<String>("ship-to")
        .map(|t| ShipTarget::parse(t))
        .transpose()?;
    let manifest = backup_dir(&target.data_dir, &output)?;
    let shipped = match &ship_to {
        Some(t) => {
            ship(&SystemRunner, &output, t)?;
            Some(format!("{}:{}", t.host, t.path))
        }
        None => None,
    };
    let bytes: u64 = manifest.files.iter().map(|f| f.size).sum();
    let summary = json!({
        "output": output.to_string_lossy(),
        "files": manifest.files.len(),
        "bytes": bytes,
        "head": manifest.head,
        "shipped_to": shipped,
    });
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

/// Runs the `backup` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    config::finish("backup", backup(matches))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use kordlet_proc::RunResult;
    use kordlet_proc::run::{Scripted, ScriptedRunner};
    use kordlet_types::Clock;

    use super::*;
    use crate::controller::test_support;

    fn clock() -> Arc<dyn Clock> {
        Arc::new(kordlet_proc::clock::SystemClock)
    }

    /// A journal with a few events and one blob, closed again.
    fn populated(dir: &Path) -> i64 {
        let journal = test_support::journal(dir, clock());
        journal.cas().put(b"a blob of the backup test").expect("blob");
        let committed = journal
            .writer()
            .submit(|tx| {
                tx.append(
                    vec![kordlet_types::NewEvent {
                        stream: "test".into(),
                        event: kordlet_types::Event::Fields(kordlet_types::events::fields::FieldsSet {
                            kind: kordlet_types::EntityKind::new("test_kind"),
                            id: "one".into(),
                            set: serde_json::Map::new(),
                            unset: Vec::new(),
                        }),
                        actor: "test".into(),
                        cause: None,
                        corr: None,
                    }],
                    kordlet_types::TsUs(1),
                )
            })
            .wait()
            .expect("committed");
        let seq = committed.value[0].seq;
        journal.close();
        seq
    }

    #[test]
    fn a_backup_verifies_and_names_the_chain_head() {
        let dir = tempfile::tempdir().expect("temp dir");
        let data = dir.path().join("data");
        let seq = populated(&data);
        let out = dir.path().join("out");
        let manifest = backup_dir(&data, &out).expect("backup");
        assert_eq!(manifest.format, FORMAT);
        assert!(
            manifest
                .head
                .as_deref()
                .is_some_and(|h| h.starts_with(&format!("{seq}:"))),
            "{:?}",
            manifest.head
        );
        let paths: Vec<&str> = manifest.files.iter().map(|f| f.path.as_str()).collect();
        assert!(paths.contains(&"journal.db"), "{paths:?}");
        assert!(paths.iter().any(|p| p.starts_with("cas/sha256/")), "{paths:?}");
        assert_eq!(verify_backup(&out).expect("verifies"), manifest);
        // It is the same backup the journal's own writes, and restoring it opens as a journal.
        let restored = test_support::journal(&out, clock());
        assert_eq!(restored.readers().head().expect("head").map(|c| c.seq), Some(seq));
        restored.close();
    }

    #[test]
    fn a_backup_is_taken_while_the_journal_is_open_and_the_source_is_unchanged() {
        let dir = tempfile::tempdir().expect("temp dir");
        let data = dir.path().join("data");
        let journal = test_support::journal(&data, clock());
        let before = journal.readers().head().expect("head");
        let manifest = backup_dir(&data, &dir.path().join("out")).expect("backup beside a live journal");
        assert_eq!(manifest.head.is_some(), before.is_some());
        assert_eq!(
            journal.readers().head().expect("head"),
            before,
            "the live journal gained nothing"
        );
        journal.close();
    }

    #[test]
    fn a_backup_refuses_a_missing_journal_and_an_existing_destination() {
        let dir = tempfile::tempdir().expect("temp dir");
        let error = backup_dir(&dir.path().join("none"), &dir.path().join("out")).unwrap_err();
        assert!(error.0.contains("no journal"), "{}", error.0);
        assert!(!dir.path().join("none").exists(), "a mistyped path is not created");
        let data = dir.path().join("data");
        populated(&data);
        std::fs::create_dir(dir.path().join("taken")).expect("dir");
        let error = backup_dir(&data, &dir.path().join("taken")).unwrap_err();
        assert!(error.0.contains("already exists"), "{}", error.0);
    }

    #[test]
    fn a_ship_target_must_look_like_host_and_path() {
        let ok = ShipTarget::parse("user@host-b.example.com:/srv/backups").expect("parses");
        assert_eq!(
            (ok.host.as_str(), ok.path.as_str()),
            ("user@host-b.example.com", "/srv/backups")
        );
        for bad in [
            "",
            "host",
            ":/x",
            "host:",
            "-oProxyCommand=x:/y",
            "ho st:/x",
            "host:/a b",
            "host:/a\nb",
            "h/st:/x",
        ] {
            assert!(ShipTarget::parse(bad).is_err(), "{bad:?}");
        }
        assert!(ShipTarget::parse("[::1]:/x").is_ok());
    }

    #[test]
    fn shipping_runs_scp_without_a_shell_and_keeps_the_backup_on_failure() {
        let target = ShipTarget::parse("host-b:/srv/backups").expect("parses");
        let done = RunResult {
            exit_code: Some(0),
            signal: None,
            timed_out: false,
            stdout_truncated: false,
            stderr_truncated: false,
        };
        let failed = RunResult {
            exit_code: Some(1),
            ..done.clone()
        };
        let runner = ScriptedRunner::new([
            Scripted {
                stdout: Vec::new(),
                stderr: Vec::new(),
                result: done,
            },
            Scripted {
                stdout: Vec::new(),
                stderr: b"permission denied".to_vec(),
                result: failed,
            },
        ]);
        let out = Path::new("/backups/b1");
        ship(&runner, out, &target).expect("the first copy succeeds");
        let error = ship(&runner, out, &target).unwrap_err();
        assert!(
            error.0.contains("scp exited with 1") && error.0.contains("kept at"),
            "{}",
            error.0
        );
        assert!(!error.0.contains("permission denied"), "scp's own output is not echoed");
        let calls = runner.calls();
        let argv: Vec<String> = calls[0].iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(argv[0], "scp");
        assert!(argv.contains(&"BatchMode=yes".to_string()), "{argv:?}");
        assert_eq!(&argv[argv.len() - 3..], ["--", "/backups/b1", "host-b:/srv/backups"]);
        let empty = ScriptedRunner::new([]);
        assert!(ship(&empty, out, &target).unwrap_err().0.contains("could not run"));
    }
}
