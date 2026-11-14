//! Knowledge import (P6-05): `kordlet import knowledge <dir>`.
//!
//! Each note (`*.md` under the directory, which is always an argument) becomes owner-stated legacy facts: one per
//! bullet or paragraph line, its subject the file's name, its evidence the file's hash, its verification date the
//! file's own date. Imported facts are active but stale (a short time to live), so they render "unverified since"
//! until re-verified. A line that repeats a current fact changes nothing; a line that contradicts one (same subject,
//! other words) becomes a dispute. A line marked with a fact id (`[F-...]`, an exported note) that is unchanged is
//! skipped; one that was edited by hand comes back as a candidate, not a fact.

use std::path::Path;

use crate::acl::{Principal, Scope};
use crate::asof::AsOf;
use crate::evidence::EvidenceLink;
use crate::facts::{FactCandidate, Memory, Trust};

/// How long an imported fact counts as verified, in seconds (30 days).
pub const LEGACY_TTL_S: i64 = 30 * 86_400;

/// What an import did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Imported {
    pub added: usize,
    pub unchanged: usize,
    pub disputes: usize,
    /// Edited lines of an exported note: candidates for the owner, never facts.
    pub candidates: Vec<String>,
}

fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .map(|l| l.trim().trim_start_matches(['-', '*']).trim())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
}

/// An exported line, `<statement> (verified <date>) [F-<id>]`: its statement and fact id.
fn fact_id_of(line: &str) -> Option<(&str, &str)> {
    let start = line.rfind("[F-")?;
    let end = line[start..].find(']')? + start;
    let mut statement = line[..start].trim();
    if let Some(v) = statement.rfind(" (verified ")
        && statement.ends_with(')')
    {
        statement = statement[..v].trim();
    }
    Some((statement, &line[start + 1..end]))
}

fn sourced_from(mem: &Memory, fact: &str, locator: &str) -> bool {
    mem.conn()
        .query_row(
            "SELECT count(*) FROM fact_evidence WHERE fact_id = ?1 AND locator = ?2",
            rusqlite::params![fact, locator],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
        > 0
}

/// One note read from a notes directory: its file name (`<subject>.md`), its bytes and its own date.
#[derive(Debug, Clone, PartialEq)]
pub struct NoteFile {
    pub name: String,
    pub bytes: Vec<u8>,
    pub modified_us: i64,
}

/// Whether `name` is a note's plain file name: `<subject>.md`, no directory part, nothing hidden.
pub fn note_name_ok(name: &str) -> bool {
    name.len() <= 200
        && name.ends_with(".md")
        && name.len() > 3
        && !name.starts_with('.')
        && !name.contains(['/', '\\', '\0'])
        && !name.chars().any(char::is_control)
}

/// The notes of `dir` (`*.md`, sorted by name), each with its file date (`now_us` when the disk has none).
pub fn read_notes(dir: &Path, now_us: i64) -> Result<Vec<NoteFile>, String> {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("md") && p.is_file())
        .collect();
    files.sort();
    let mut notes = Vec::new();
    for path in files {
        let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
        let modified_us = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(now_us, |d| i64::try_from(d.as_micros()).unwrap_or(now_us));
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        notes.push(NoteFile {
            name,
            bytes,
            modified_us,
        });
    }
    Ok(notes)
}

/// Imports the notes of `dir` into `scope`.
pub fn import(mem: &Memory, dir: &Path, scope: &Scope, now_us: i64) -> Result<Imported, String> {
    let dir_name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
    import_notes(mem, dir_name, &read_notes(dir, now_us)?, scope, now_us)
}

/// Imports notes read elsewhere (the owner's machine, through the memory API) as if from a directory named
/// `dir_name`: the evidence locator of each fact is `file:<dir_name>/<name>`, so importing the same directory again
/// recognises its own lines.
pub fn import_notes(
    mem: &Memory,
    dir_name: &str,
    notes: &[NoteFile],
    scope: &Scope,
    now_us: i64,
) -> Result<Imported, String> {
    let mut out = Imported::default();
    let mut notes: Vec<&NoteFile> = notes.iter().collect();
    notes.sort_by(|a, b| a.name.cmp(&b.name));
    for note in notes {
        if !note_name_ok(&note.name) {
            return Err(format!("{:?} is not a note's file name", note.name));
        }
        let bytes = note.bytes.clone();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let subject = note.name.trim_end_matches(".md").to_string();
        let modified_us = note.modified_us;
        let locator = format!("file:{dir_name}/{}", note.name);
        let evidence = vec![EvidenceLink {
            locator: locator.clone(),
            sha256: kordlet_types::hash::sha256_hex(&bytes),
        }];
        let current = mem
            .query(&Principal::Owner, scope, None, AsOf::now(now_us))
            .unwrap_or_default();
        for line in lines(&text) {
            if let Some((statement, id)) = fact_id_of(line) {
                match mem.get(id) {
                    Some(f) if f.statement == statement => out.unchanged += 1,
                    _ => out.candidates.push(statement.to_string()),
                }
                continue;
            }
            if current.iter().any(|f| f.subject == subject && f.statement == line) {
                out.unchanged += 1;
                continue;
            }
            let id = mem
                .assert(
                    &FactCandidate {
                        scope: scope.clone(),
                        subject: subject.clone(),
                        statement: line.to_string(),
                        trust: Trust::OwnerStated,
                        sensitivity: "normal".into(),
                        world_from: Some(modified_us),
                    },
                    &evidence,
                    &|l| (l == locator).then(|| bytes.clone()),
                    now_us,
                )
                .map_err(|e| e.to_string())?;
            let _ = mem.conn().execute(
                "UPDATE facts SET verified_us = ?2, ttl_s = ?3 WHERE id = ?1",
                rusqlite::params![id, modified_us, LEGACY_TTL_S],
            );
            out.added += 1;
            // A conflict is a current fact of the same subject from another source; lines of one note never
            // dispute each other.
            let other = current
                .iter()
                .find(|f| f.subject == subject && f.statement != line && !sourced_from(mem, &f.id, &locator));
            if let Some(other) = other {
                let _ = mem.dispute(&id, &other.id);
                out.disputes += 1;
            }
        }
    }
    Ok(out)
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}
