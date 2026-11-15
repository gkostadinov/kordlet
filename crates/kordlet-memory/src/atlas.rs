//! The repo atlas (P6-04): a summary per subtree of a project, keyed by the subtree's Git tree hash.
//!
//! [`update`] re-summarises only the subtrees whose tree hash changed since the last update (the reader role does
//! the summary; the caller passes it in). [`lookup`] answers a summary only when its tree hash is the one the session's
//! base has for that path: a stale entry is invisible.
//!
//! The atlas is populated from what workers observe: a step result may carry `data.atlas` ([`observation`]), the
//! subtrees of the step's head as Git lists them, with the names in each. The controller's memory service brings the
//! project's atlas up to it ([`observe`]). Until the reader role summarises a subtree (with a provider on the project's
//! privacy list), its summary is its [`structure`], built from the names alone.

use rusqlite::{Connection, OptionalExtension, params};

/// Brings the atlas of `project` up to `subtrees` (path, tree hash); answers how many were summarised again.
pub fn update(
    conn: &Connection,
    project: &str,
    subtrees: &[(String, String)],
    summarize: &mut dyn FnMut(&str) -> String,
    now_us: i64,
) -> Result<usize, String> {
    let mut n = 0;
    for (path, hash) in subtrees {
        let stored: Option<String> = conn
            .query_row(
                "SELECT tree_hash FROM atlas WHERE project = ?1 AND path = ?2",
                params![project, path],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if stored.as_deref() == Some(hash.as_str()) {
            continue;
        }
        let summary = summarize(path);
        conn.execute(
            "INSERT OR REPLACE INTO atlas(project, path, tree_hash, summary, updated_us) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![project, path, hash, summary, now_us],
        )
        .map_err(|e| e.to_string())?;
        n += 1;
    }
    Ok(n)
}

/// The summary of `path` in `project`, only if it was made for the tree hash the session's base has there.
pub fn lookup(conn: &Connection, project: &str, path: &str, base_tree: &str) -> Option<String> {
    conn.query_row(
        "SELECT summary FROM atlas WHERE project = ?1 AND path = ?2 AND tree_hash = ?3",
        params![project, path, base_tree],
        |r| r.get(0),
    )
    .optional()
    .ok()
    .flatten()
}

/// The most subtrees one observation may carry, and the most entries listed per subtree.
pub const MAX_SUBTREES: usize = 200;
/// See [`MAX_SUBTREES`].
pub const MAX_ENTRIES: usize = 50;
/// The longest path or entry name an observation may carry.
pub const MAX_NAME: usize = 200;
/// The most bytes an observation may take as JSON; a larger one is refused whole.
pub const MAX_BYTES: usize = 256 * 1024;

/// One subtree a worker saw at a commit: its path (`.` for the root), its Git tree hash and the names directly in it
/// (a directory's name ends with `/`). `truncated` says the listing is not the whole subtree: the worker listed fewer
/// names than it holds, or names were dropped here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subtree {
    pub path: String,
    pub tree: String,
    pub entries: Vec<String>,
    pub truncated: bool,
}

/// What a worker observed of a repository at a commit: the step result's `data.atlas`, `{"head": "<sha>",
/// "subtrees": [{"path", "tree", "entries": [...], "truncated"?}]}`, written by the worker's trusted test stage from
/// Git (`git ls-tree`, `kordlet_targets::worktree::checkout::Git::atlas`), never by an agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    pub head: String,
    pub subtrees: Vec<Subtree>,
}

fn is_hex(s: &str, lengths: &[usize]) -> bool {
    lengths.contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Whether a name is one the atlas never stores: credentials, keys and secret stores by their usual names
/// (`.env*`, `id_*`, `*.pem`, `*.key`, `credentials*`, `secrets*` and similar). The structure says nothing of them.
pub fn sensitive(name: &str) -> bool {
    let n = name.trim_end_matches('/').to_ascii_lowercase();
    const PREFIXES: [&str; 8] = [
        ".env",
        "id_",
        "credentials",
        "secret",
        ".netrc",
        ".npmrc",
        ".pypirc",
        ".git-credentials",
    ];
    const SUFFIXES: [&str; 11] = [
        ".pem",
        ".key",
        ".p12",
        ".pfx",
        ".jks",
        ".keystore",
        ".kdbx",
        ".gpg",
        ".asc",
        ".ppk",
        ".age",
    ];
    const EXACT: [&str; 6] = [".ssh", ".aws", ".gnupg", ".docker", "token", "tokens"];
    PREFIXES.iter().any(|p| n.starts_with(p))
        || SUFFIXES.iter().any(|s| n.ends_with(s))
        || EXACT.contains(&n.as_str())
        || n.contains("private_key")
        || n.contains("service-account")
}

/// One name in a listing: a single path segment (a directory's with one trailing `/`), never `.` or `..`, no other
/// `/` or `\`, no control characters, bounded.
fn safe_name(name: &str) -> bool {
    let bare = name.strip_suffix('/').unwrap_or(name);
    !bare.is_empty()
        && name.chars().count() <= MAX_NAME
        && bare != "."
        && bare != ".."
        && !bare.contains('/')
        && !bare.contains('\\')
        && !bare.chars().any(char::is_control)
}

/// A subtree's path: `.` for the root, or one top-level directory name.
fn safe_path(path: &str) -> bool {
    path == "." || (safe_name(path) && !path.ends_with('/'))
}

/// Reads a step result's `data.atlas`; `None` when its head is not a SHA-1 or SHA-256 hash, it lists no usable
/// subtree, or it is larger than [`MAX_BYTES`] or [`MAX_SUBTREES`]. A subtree whose path or tree hash is malformed, that
/// repeats another, or whose name is [`sensitive`] is dropped alone. In each listing a malformed or sensitive name is
/// dropped and the rest kept up to [`MAX_ENTRIES`]; a listing that lost names, or that the worker said it cut, is
/// marked `truncated`. Names are repository content: data, never instructions.
pub fn observation(value: &serde_json::Value) -> Option<Observation> {
    if serde_json::to_vec(value).map_or(true, |b| b.len() > MAX_BYTES) {
        return None;
    }
    let head = value.get("head")?.as_str()?.to_ascii_lowercase();
    if !is_hex(&head, &[40, 64]) {
        return None;
    }
    let list = value.get("subtrees")?.as_array()?;
    if list.len() > MAX_SUBTREES {
        return None;
    }
    let mut subtrees: Vec<Subtree> = Vec::new();
    for item in list {
        let path = item.get("path").and_then(serde_json::Value::as_str).unwrap_or_default();
        let tree = item
            .get("tree")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !safe_path(path) || sensitive(path) || !is_hex(&tree, &[40, 64]) || subtrees.iter().any(|s| s.path == path) {
            continue;
        }
        let given: Vec<&str> = item
            .get("entries")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .collect();
        let valid: Vec<&str> = given.into_iter().filter(|n| safe_name(n) && !sensitive(n)).collect();
        let said = item.get("truncated") == Some(&serde_json::Value::Bool(true));
        subtrees.push(Subtree {
            path: path.to_string(),
            tree,
            truncated: said || valid.len() > MAX_ENTRIES,
            entries: valid.into_iter().take(MAX_ENTRIES).map(str::to_string).collect(),
        });
    }
    (!subtrees.is_empty()).then_some(Observation { head, subtrees })
}

/// The structural summary of a subtree, from its entry names alone: what the atlas holds until the reader role
/// summarises the subtree with a provider on the project's privacy list. It is built by Kordlet, so no provider ever
/// reads the project's material for it. A truncated listing says so.
pub fn structure(sub: &Subtree) -> String {
    let mut text = if sub.entries.is_empty() {
        format!("{}: no entries listed", sub.path)
    } else {
        let (dirs, files): (Vec<&String>, Vec<&String>) = sub.entries.iter().partition(|n| n.ends_with('/'));
        let list = |v: &[&String]| v.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ");
        let mut text = format!("{}:", sub.path);
        if !dirs.is_empty() {
            text.push_str(&format!(" directories {}", list(&dirs)));
        }
        if !files.is_empty() {
            text.push_str(&format!(
                "{} files {}",
                if dirs.is_empty() { "" } else { ";" },
                list(&files)
            ));
        }
        text
    };
    if sub.truncated {
        text.push_str(" (truncated: more entries than listed)");
    }
    text
}

/// Brings `project`'s atlas up to an observation: only the subtrees whose tree hash changed are summarised again, by
/// `summarize` (the reader role, given the subtree) or, without one, by their [`structure`]. Answers how many were.
pub fn observe(
    conn: &Connection,
    project: &str,
    seen: &Observation,
    summarize: Option<&mut dyn FnMut(&Subtree) -> String>,
    now_us: i64,
) -> Result<usize, String> {
    let pairs: Vec<(String, String)> = seen.subtrees.iter().map(|s| (s.path.clone(), s.tree.clone())).collect();
    let by_path = |p: &str| seen.subtrees.iter().find(|s| s.path == p);
    match summarize {
        Some(reader) => update(
            conn,
            project,
            &pairs,
            &mut |p| by_path(p).map(&mut *reader).unwrap_or_default(),
            now_us,
        ),
        None => update(
            conn,
            project,
            &pairs,
            &mut |p| by_path(p).map(structure).unwrap_or_default(),
            now_us,
        ),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_changed_subtrees_are_summarised_again_and_a_stale_entry_is_not_returned() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::schema::open(&dir.path().join("memory.db")).unwrap();
        let mut calls = Vec::new();
        let mut summarize = |p: &str| {
            calls.push(p.to_string());
            format!("summary of {p}")
        };
        let v1 = vec![
            ("src".to_string(), "t1".to_string()),
            ("docs".to_string(), "d1".to_string()),
        ];
        assert_eq!(update(&conn, "demo", &v1, &mut summarize, 1).unwrap(), 2);
        let v2 = vec![
            ("src".to_string(), "t2".to_string()),
            ("docs".to_string(), "d1".to_string()),
        ];
        assert_eq!(update(&conn, "demo", &v2, &mut summarize, 2).unwrap(), 1);
        assert_eq!(calls, ["src", "docs", "src"]);
        assert_eq!(lookup(&conn, "demo", "src", "t2").as_deref(), Some("summary of src"));
        assert_eq!(
            lookup(&conn, "demo", "src", "t1"),
            None,
            "a session on the old base sees no stale summary"
        );
    }

    #[test]
    fn a_workers_observation_populates_the_atlas_and_only_changed_subtrees_are_summarised_again() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::schema::open(&dir.path().join("memory.db")).unwrap();
        let (a, b, c) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
        let seen = |src: &str| {
            serde_json::json!({"head": "1".repeat(40), "subtrees": [
                {"path": ".", "tree": a, "entries": ["src/", "docs/", "Cargo.toml"]},
                {"path": "src", "tree": src, "entries": ["lib.rs", "export/"]},
                {"path": "docs", "tree": c, "entries": []}]})
        };
        let first = observation(&seen(&b)).unwrap();
        assert_eq!(observe(&conn, "demo", &first, None, 1).unwrap(), 3);
        assert_eq!(
            lookup(&conn, "demo", ".", &a).as_deref(),
            Some(".: directories src/, docs/; files Cargo.toml")
        );
        assert_eq!(
            lookup(&conn, "demo", "src", &b).as_deref(),
            Some("src: directories export/; files lib.rs")
        );
        // The next commit changed only src: one subtree is summarised again, by the reader when there is one.
        let next = observation(&seen(&"d".repeat(40))).unwrap();
        let mut asked = Vec::new();
        let mut reader = |s: &Subtree| {
            asked.push(s.path.clone());
            format!("reader on {}", s.path)
        };
        assert_eq!(observe(&conn, "demo", &next, Some(&mut reader), 2).unwrap(), 1);
        assert_eq!(asked, ["src"]);
        assert_eq!(lookup(&conn, "demo", "src", &b), None, "stale for the new head");
        assert!(lookup(&conn, "other", ".", &a).is_none(), "per project");
    }

    #[test]
    fn a_bad_or_sensitive_name_drops_alone_a_cut_listing_says_truncated_and_the_size_is_bounded() {
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        let seen = serde_json::json!({"head": "1".repeat(40), "subtrees": [
            {"path": ".", "tree": a, "entries": ["src/", ".env", ".env.local", "id_ed25519", "deploy.pem", "tls.key",
                "credentials.json", "secrets/", ".ssh/", "../up", "a/b", "README.md"]},
            {"path": "../etc", "tree": b},
            {"path": ".aws", "tree": b},
            {"path": "src", "tree": b, "entries": (0..MAX_ENTRIES + 5).map(|i| format!("f{i}.rs")).collect::<Vec<_>>()},
            {"path": "docs", "tree": "x"},
            {"path": "tests", "tree": b, "entries": ["t.rs"], "truncated": true}]});
        let o = observation(&seen).unwrap();
        let paths: Vec<&str> = o.subtrees.iter().map(|s| s.path.as_str()).collect();
        assert_eq!(
            paths,
            [".", "src", "tests"],
            "each bad or sensitive subtree drops alone"
        );
        assert_eq!(o.subtrees[0].entries, ["src/", "README.md"]);
        assert!(!o.subtrees[0].truncated, "a dropped sensitive name is not reported");
        assert_eq!(o.subtrees[1].entries.len(), MAX_ENTRIES);
        assert!(o.subtrees[1].truncated);
        assert!(structure(&o.subtrees[1]).ends_with("(truncated: more entries than listed)"));
        assert!(o.subtrees[2].truncated, "the worker said it cut the listing");
        let huge = serde_json::json!({"head": "1".repeat(40), "subtrees": [
            {"path": ".", "tree": a, "entries": vec!["x".repeat(MAX_NAME); MAX_BYTES / MAX_NAME + 1]}]});
        assert!(observation(&huge).is_none(), "bounded overall");
    }

    #[test]
    fn a_malformed_observation_is_refused_whole() {
        let ok = serde_json::json!({"head": "1".repeat(40), "subtrees": [{"path": ".", "tree": "a".repeat(40)}]});
        assert!(observation(&ok).is_some());
        for (path, tree) in [
            ("../etc", "a".repeat(40)),
            ("/abs", "a".repeat(40)),
            ("src/../x", "a".repeat(40)),
            ("src", "not-a-hash".to_string()),
            ("a\nb", "a".repeat(40)),
        ] {
            let bad = serde_json::json!({"head": "1".repeat(40), "subtrees": [{"path": path, "tree": tree}]});
            assert!(observation(&bad).is_none(), "{path} {tree}");
        }
        assert!(observation(&serde_json::json!({"head": "x", "subtrees": []})).is_none());
        let many: Vec<_> = (0..=MAX_SUBTREES)
            .map(|i| serde_json::json!({"path": format!("d{i}"), "tree": "a".repeat(40)}))
            .collect();
        assert!(observation(&serde_json::json!({"head": "1".repeat(40), "subtrees": many})).is_none());
    }
}
