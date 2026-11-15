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

/// One subtree a worker saw at a commit: its path (`.` for the root), its Git tree hash and the names directly in it
/// (a directory's name ends with `/`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subtree {
    pub path: String,
    pub tree: String,
    pub entries: Vec<String>,
}

/// What a worker observed of a repository at a commit: the step result's `data.atlas`, `{"head": "<sha>",
/// "subtrees": [{"path", "tree", "entries": [...]}]}`, written by the worker from Git (`git ls-tree`), never by an
/// agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    pub head: String,
    pub subtrees: Vec<Subtree>,
}

fn is_hex(s: &str, lengths: &[usize]) -> bool {
    lengths.contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn safe_path(path: &str) -> bool {
    path == "."
        || (!path.is_empty()
            && path.chars().count() <= MAX_NAME
            && !path.starts_with('/')
            && !path.contains('\\')
            && !path.chars().any(char::is_control)
            && path.split('/').all(|seg| !seg.is_empty() && seg != "." && seg != ".."))
}

/// Reads a step result's `data.atlas`; `None` unless it is well formed: a SHA-1 or SHA-256 head and tree hashes,
/// relative paths inside the repository, bounded counts and names. Names are kept as given (they are repository
/// content: data, never instructions); a name with control characters is dropped.
pub fn observation(value: &serde_json::Value) -> Option<Observation> {
    let head = value.get("head")?.as_str()?.to_ascii_lowercase();
    if !is_hex(&head, &[40, 64]) {
        return None;
    }
    let list = value.get("subtrees")?.as_array()?;
    if list.is_empty() || list.len() > MAX_SUBTREES {
        return None;
    }
    let mut subtrees = Vec::new();
    for item in list {
        let path = item.get("path")?.as_str()?.to_string();
        let tree = item.get("tree")?.as_str()?.to_ascii_lowercase();
        if !safe_path(&path) || !is_hex(&tree, &[40, 64]) || subtrees.iter().any(|s: &Subtree| s.path == path) {
            return None;
        }
        let entries = item
            .get("entries")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .filter(|n| !n.is_empty() && n.chars().count() <= MAX_NAME && !n.chars().any(char::is_control))
            .take(MAX_ENTRIES)
            .map(str::to_string)
            .collect();
        subtrees.push(Subtree { path, tree, entries });
    }
    Some(Observation { head, subtrees })
}

/// The structural summary of a subtree, from its entry names alone: what the atlas holds until the reader role
/// summarises the subtree with a provider on the project's privacy list. It is built by Kordlet, so no provider ever
/// reads the project's material for it.
pub fn structure(sub: &Subtree) -> String {
    if sub.entries.is_empty() {
        return format!("{}: no entries listed", sub.path);
    }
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
