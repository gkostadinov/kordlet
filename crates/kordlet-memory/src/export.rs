//! Knowledge export (P6-05): `kordlet export knowledge <dir>` regenerates notes from memory, one file per subject,
//! each line a current fact with its verification date and id. The export is read-only output: a hand edit found in
//! it on the next import becomes a candidate fact. A fact above `normal` sensitivity is never exported.

use std::collections::BTreeMap;
use std::path::Path;

use crate::acl::{Principal, Scope};
use crate::asof::AsOf;
use crate::facts::Memory;

/// `text` on one line: every control character, and the Unicode line and paragraph separators, become spaces.
fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() || c == '\u{2028}' || c == '\u{2029}' {
                ' '
            } else {
                c
            }
        })
        .collect()
}

/// Writes the notes of `scope` into `dir`; answers the files written.
pub fn export(mem: &Memory, dir: &Path, scope: &Scope, now_us: i64) -> Result<Vec<String>, String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let mut written = Vec::new();
    for (name, body) in render(mem, scope, now_us)? {
        std::fs::write(dir.join(&name), body).map_err(|e| e.to_string())?;
        written.push(name);
    }
    Ok(written)
}

/// The notes of `scope` as `(file name, text)`, one per subject, in subject order: what [`export`] writes.
pub fn render(mem: &Memory, scope: &Scope, now_us: i64) -> Result<Vec<(String, String)>, String> {
    let facts = mem
        .query(&Principal::Owner, scope, None, AsOf::now(now_us))
        .map_err(|e| e.to_string())?;
    let mut by_subject: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for f in facts.iter().filter(|f| f.sensitivity == "normal") {
        let verified: String = kordlet_types::rfc3339(kordlet_types::TsUs(f.system.0))
            .chars()
            .take(10)
            .collect();
        by_subject
            .entry(f.subject.clone())
            .or_default()
            // One line per fact: a statement with a line break would come back from an import as several
            // owner-stated facts, so control characters (line and paragraph separators too) become spaces.
            .push(format!("- {} (verified {verified}) [{}]", one_line(&f.statement), f.id));
    }
    let mut out = Vec::new();
    let mut used = std::collections::BTreeSet::new();
    for (subject, lines) in by_subject {
        let safe: String = subject
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        // Two subjects never share a file: a name that had to change, or that a case-insensitive disk would merge
        // with one already written, carries a short hash of the subject.
        // A name that had to change (an empty, unsafe or over-long subject) carries a short hash of the subject,
        // so it stays unique and within the note name rules ([`crate::import::knowledge::note_name_ok`]).
        let safe: String = if safe.is_empty() {
            "note".into()
        } else {
            safe.chars().take(120).collect()
        };
        let mut name = format!("{safe}.md");
        if safe != subject || used.contains(&name.to_lowercase()) {
            let h = kordlet_types::hash::sha256_hex(subject.as_bytes());
            name = format!("{safe}-{}.md", &h[..8]);
        }
        used.insert(name.to_lowercase());
        out.push((name, format!("# {subject}\n\n{}\n", lines.join("\n"))));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_import_with_sources_and_stale_flags_and_export_then_import_is_stable() {
        let dir = tempfile::tempdir().unwrap();
        let mem = Memory::new(crate::schema::open(&dir.path().join("memory.db")).unwrap());
        let notes = dir.path().join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::write(
            notes.join("build.md"),
            "# Build\n\n- run cargo xtask ci before a push\n- never trigger hosted CI\n",
        )
        .unwrap();
        let scope = Scope::Project("demo".into());
        let now = 1_900_000_000_000_000;
        let first = crate::import::knowledge::import(&mem, &notes, &scope, now).unwrap();
        assert_eq!(
            (first.added, first.disputes),
            (2, 0),
            "lines of one note never dispute each other"
        );
        // Another source that says something else about the same subject is a conflict.
        let other = dir.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("build.md"), "- build with make\n").unwrap();
        let conflicting = crate::import::knowledge::import(&mem, &other, &scope, now).unwrap();
        assert_eq!((conflicting.added, conflicting.disputes), (1, 1));
        let fact = &mem.query(&Principal::Owner, &scope, None, AsOf::now(now)).unwrap()[0];
        assert_eq!(fact.trust, crate::facts::Trust::OwnerStated);
        let ttl: Option<i64> = mem
            .conn()
            .query_row("SELECT ttl_s FROM facts WHERE id = ?1", [&fact.id], |r| r.get(0))
            .unwrap();
        assert_eq!(ttl, Some(crate::import::knowledge::LEGACY_TTL_S), "active but stale");
        // Export, then import the export: nothing changes.
        let out = dir.path().join("export");
        let files = export(&mem, &out, &scope, now).unwrap();
        assert_eq!(files, ["build.md"]);
        let again = crate::import::knowledge::import(&mem, &out, &scope, now + 1).unwrap();
        assert_eq!((again.added, again.unchanged), (0, 3));
        // A hand edit in the export is a candidate, not a fact.
        let edited = std::fs::read_to_string(out.join("build.md"))
            .unwrap()
            .replace("before a push", "before every push");
        std::fs::write(out.join("build.md"), edited).unwrap();
        let third = crate::import::knowledge::import(&mem, &out, &scope, now + 2).unwrap();
        assert_eq!(third.added, 0);
        assert_eq!(third.candidates.len(), 1);
    }

    #[test]
    fn every_exported_name_is_a_note_name_and_every_fact_one_line() {
        use crate::evidence::EvidenceLink;
        use crate::facts::{FactCandidate, Trust};
        let dir = tempfile::tempdir().unwrap();
        let mem = Memory::new(crate::schema::open(&dir.path().join("memory.db")).unwrap());
        let scope = Scope::Global;
        let now = 1_900_000_000_000_000;
        for (subject, statement) in [
            ("".to_string(), "no subject".to_string()),
            ("s".repeat(300), "a long subject".to_string()),
            ("x".to_string(), "line one\nline two\u{2028}three".to_string()),
        ] {
            mem.assert(
                &FactCandidate {
                    scope: scope.clone(),
                    subject,
                    statement,
                    trust: Trust::UntrustedSource,
                    sensitivity: "normal".into(),
                    world_from: None,
                },
                &[EvidenceLink {
                    locator: "l".into(),
                    sha256: kordlet_types::hash::sha256_hex(b"e"),
                }],
                &|_| Some(b"e".to_vec()),
                now - 1,
            )
            .unwrap();
        }
        let files = render(&mem, &scope, now).unwrap();
        assert_eq!(files.len(), 3);
        for (name, body) in &files {
            assert!(crate::import::knowledge::note_name_ok(name), "{name}");
            let facts: Vec<&str> = body.lines().filter(|l| l.starts_with("- ")).collect();
            assert_eq!(facts.len(), 1, "one line per fact in {name}: {body:?}");
        }
    }

    #[test]
    fn the_export_never_contains_a_fact_above_normal_sensitivity() {
        let dir = tempfile::tempdir().unwrap();
        let mem = Memory::new(crate::schema::open(&dir.path().join("memory.db")).unwrap());
        let ev = vec![crate::evidence::EvidenceLink {
            locator: "l".into(),
            sha256: kordlet_types::hash::sha256_hex(b"x"),
        }];
        for (statement, sensitivity) in [("public fact", "normal"), ("the private address", "private")] {
            mem.assert(
                &crate::facts::FactCandidate {
                    scope: Scope::Global,
                    subject: "s".into(),
                    statement: statement.into(),
                    trust: crate::facts::Trust::Verified,
                    sensitivity: sensitivity.into(),
                    world_from: Some(0),
                },
                &ev,
                &|_| Some(b"x".to_vec()),
                1,
            )
            .unwrap();
        }
        export(&mem, &dir.path().join("out"), &Scope::Global, 10).unwrap();
        let text = std::fs::read_to_string(dir.path().join("out/s.md")).unwrap();
        assert!(text.contains("public fact") && !text.contains("private address"));
    }
}
