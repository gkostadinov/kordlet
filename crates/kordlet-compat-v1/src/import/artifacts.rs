//! v1 artifacts into the content-addressed store, and `swarmhub.backup.v1` archives (`swarmhub/portable.py:42-114`).
//!
//! Every regular file in v1's artifact directory with one of the suffixes v1's `backup` takes ([`SUFFIXES`]:
//! bundles, payloads, their metadata JSON, images, text) is added to the store by hard link (a copy only where
//! linking is impossible), its hash re-verified on the stored bytes. v1's in-flight `*.tmp` files are skipped, and a
//! file that is renamed or rewritten while it is added (v1 writes a temporary file, syncs it and renames it,
//! `swarmhub/controller.py:2967-2973`) is skipped and picked up by the next import. The setting [`ARTIFACTS_KEY`]
//! maps each v1 file name present to its digest and size, which the mirror (P3-01) uses to link the files back
//! under their v1 names; names no longer present are dropped from it.
//!
//! An archive written by v1's `backup` is accepted directly: its members are checked the way v1's `restore` checks
//! them (`swarmhub/portable.py:117-137`: the allowed names and prefixes, and the required members), and only `data/controller.sqlite3` and `data/artifacts/*` are extracted, into a private directory that is
//! removed afterwards. Key files, node credentials, TLS files and `controller.json` are never extracted here; the
//! configuration translation reads them (P1-23).

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Component, Path};

use kordlet_journal::Journal;
use kordlet_journal::db;
use serde_json::{Map, Value, json};

use crate::import::events::{Op, apply_ops};
use crate::manifest::{ImportError, ImportOpts, ImportReport};

/// The setting that maps v1 artifact names to `{sha256, size}`.
pub const ARTIFACTS_KEY: &str = "v1.import.artifacts";
/// The schema a v1 backup archive declares.
pub const BACKUP_SCHEMA: &str = "swarmhub.backup.v1";
/// v1's member limit for an archive.
pub const MAX_MEMBERS: usize = 100_000;
/// v1's size limit for an archive's members together.
pub const MAX_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// The artifact suffixes v1's `backup` takes (`swarmhub/portable.py`, the artifacts loop).
pub const SUFFIXES: &[&str] = &[".json", ".payload", ".bundle", ".png", ".jpg", ".jpeg", ".webp", ".txt"];
/// Member names v1's `restore` allows outright.
pub const MEMBER_NAMES: &[&str] = &["manifest.json", "controller.json", "data/controller.sqlite3"];
/// Member prefixes v1's `restore` allows.
pub const MEMBER_PREFIXES: &[&str] = &["keys/", "data/artifacts/", "data/node-credentials/", "data/tls/"];
/// Members without which v1's `restore` reports an incomplete backup.
pub const REQUIRED_MEMBERS: &[&str] = &[
    "manifest.json",
    "controller.json",
    "data/controller.sqlite3",
    "keys/controller.key",
];

/// Whether v1's `backup` would take an artifact file of this name.
pub fn artifact_name_ok(name: &str) -> bool {
    !name.ends_with(".tmp") && SUFFIXES.iter().any(|s| name.ends_with(s) && name.len() > s.len())
}

/// Links every artifact file of `dir` into the store; returns how many files are recorded. A missing directory is
/// not an error (an old v1 data directory may have none).
pub fn import_dir(dir: &Path, journal: &Journal) -> Result<usize, ImportError> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(0);
    };
    let mut names: Vec<(String, std::path::PathBuf)> = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue; // renamed or removed since it was listed
        };
        if !meta.is_file() {
            continue;
        }
        if let Some(name) = entry.file_name().to_str()
            && artifact_name_ok(name)
        {
            names.push((name.to_string(), entry.path()));
        }
    }
    names.sort();
    let cas = journal.cas();
    let previous: Map<String, Value> = journal
        .readers()
        .setting(ARTIFACTS_KEY)?
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let mut map = Map::new();
    for (name, path) in &names {
        let Ok(meta) = std::fs::metadata(path) else {
            continue; // vanished between listing and linking
        };
        let digest = match cas.put_link(path) {
            Ok(d) => d,
            // Renamed away, or rewritten while it was hashed and linked: the next import takes it.
            Err(_) if !path.exists() => continue,
            Err(kordlet_journal::JournalError::Invalid(_)) => {
                if let Some(old) = previous.get(name) {
                    map.insert(name.clone(), old.clone());
                }
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        map.insert(name.clone(), json!({"sha256": digest.hex(), "size": meta.len()}));
    }
    let recorded = map.len();
    apply_ops(
        journal,
        vec![Op::Setting {
            key: ARTIFACTS_KEY.to_string(),
            value: Value::Object(map),
        }],
        kordlet_types::TsUs(0),
    )?;
    Ok(recorded)
}

/// Checks one archive member name as v1's `restore` does: relative, no `..`, no backslash, an allowed prefix.
pub fn member_ok(name: &str) -> bool {
    if name.is_empty() || name.contains('\\') || name.starts_with('/') {
        return false;
    }
    if Path::new(name).components().any(|c| !matches!(c, Component::Normal(_))) {
        return false;
    }
    MEMBER_NAMES.contains(&name) || MEMBER_PREFIXES.iter().any(|p| name.starts_with(p))
}

/// Imports a `swarmhub.backup.v1` archive: the database and the artifacts it carries.
pub fn import_archive(archive: &Path, journal: &Journal, opts: &ImportOpts) -> Result<ImportReport, ImportError> {
    let work = journal.dir().join("v1-import").join("archive");
    let _ = std::fs::remove_dir_all(&work);
    db::private_dir(&work.join("artifacts"))?;
    let result = extract_and_import(archive, &work, journal, opts);
    let _ = std::fs::remove_dir_all(&work);
    result
}

fn extract_and_import(
    archive: &Path,
    work: &Path,
    journal: &Journal,
    opts: &ImportOpts,
) -> Result<ImportReport, ImportError> {
    let file = std::fs::File::open(archive)?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(file));
    let mut seen = BTreeSet::new();
    let mut total = 0u64;
    let mut schema_ok = false;
    let mut has_db = false;
    for entry in tar.entries()? {
        let mut entry = entry?;
        let name = entry.path()?.to_string_lossy().into_owned();
        if !entry.header().entry_type().is_file() || !member_ok(&name) || !seen.insert(name.clone()) {
            return Err(ImportError::Invalid(
                "the archive has an unsafe or duplicate member".into(),
            ));
        }
        if seen.len() > MAX_MEMBERS {
            return Err(ImportError::Invalid("the archive has too many members".into()));
        }
        total = total.saturating_add(entry.size());
        if total > MAX_BYTES {
            return Err(ImportError::Invalid("the archive is too large".into()));
        }
        if name == "manifest.json" {
            let mut text = String::new();
            entry.take(65_536).read_to_string(&mut text)?;
            let manifest: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            schema_ok = manifest.get("schema").and_then(Value::as_str) == Some(BACKUP_SCHEMA);
        } else if name == "data/controller.sqlite3" {
            has_db = true;
            write_private(&mut entry, &work.join("controller.sqlite3"))?;
        } else if let Some(file) = name.strip_prefix("data/artifacts/")
            && !file.contains('/')
        {
            write_private(&mut entry, &work.join("artifacts").join(file))?;
        }
        // Everything else (keys, node credentials, TLS files, controller.json) is not extracted.
    }
    if let Some(missing) = REQUIRED_MEMBERS.iter().find(|m| !seen.contains(**m)) {
        return Err(ImportError::Invalid(format!(
            "incomplete backup: the archive has no {missing}"
        )));
    }
    if !schema_ok {
        return Err(ImportError::Invalid(format!(
            "the archive is not a {BACKUP_SCHEMA} archive"
        )));
    }
    if !has_db {
        return Err(ImportError::Invalid(
            "the archive has no data/controller.sqlite3".into(),
        ));
    }
    let mut opts = opts.clone();
    opts.artifacts_dir = Some(work.join("artifacts"));
    crate::manifest::import(&work.join("controller.sqlite3"), journal, &opts)
}

fn write_private(from: &mut impl Read, path: &Path) -> Result<(), ImportError> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut out = options.open(path)?;
    std::io::copy(from, &mut out)?;
    out.sync_all()?;
    Ok(())
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn member_names_are_checked_like_v1_restore() {
        for ok in [
            "manifest.json",
            "controller.json",
            "data/controller.sqlite3",
            "data/artifacts/a.bundle",
            "data/node-credentials/worker-1.key",
            "data/tls/server.crt",
            "keys/x.key",
        ] {
            assert!(member_ok(ok), "{ok}");
        }
        for bad in [
            "",
            "/etc/passwd",
            "../x",
            "data/../../x",
            "data\\x",
            "other/file",
            "./manifest.json",
            "data/other.sqlite3",
            "data/controller.sqlite3-wal",
        ] {
            assert!(!member_ok(bad), "{bad}");
        }
    }

    #[test]
    fn only_v1_artifact_suffixes_are_taken() {
        for ok in ["a.bundle", "a.payload", "a.json", "b.png", "c.jpeg", "d.txt"] {
            assert!(artifact_name_ok(ok), "{ok}");
        }
        for bad in ["a.bundle.tmp", "a.json.tmp", "notes", ".json", "x.sqlite3"] {
            assert!(!artifact_name_ok(bad), "{bad}");
        }
    }
}
