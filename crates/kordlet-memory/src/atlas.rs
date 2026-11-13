//! The repo atlas (P6-04): a summary per subtree of a project, keyed by the subtree's Git tree hash.
//!
//! [`update`] re-summarises only the subtrees whose tree hash changed since the last update (the reader role does
//! the summary; the caller passes it in). [`lookup`] answers a summary only when its tree hash is the one the session's
//! base has for that path: a stale entry is invisible.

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
}
