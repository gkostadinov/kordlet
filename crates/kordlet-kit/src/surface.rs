//! Installing a resolved kit where a provider CLI reads it (`ARCHITECTURE.md` 7.2, P7-01). A frozen safety surface
//! (F7).
//!
//! Each driver implements [`KitSurface`]. The rules every install keeps, implemented here once:
//!
//! - everything is written under `<session_dir>/kit/` ([`kit_root`]), a per-session directory that must lie outside
//!   the worktree; nothing is written into the repository's `.claude/`, `.codex/` or any other path of the worktree,
//!   and no provider global configuration is read or written;
//! - before writing, the install looks for what the repository already defines under the same names (a skill, a
//!   subagent) and fails on a collision instead of shadowing it ([`collisions`]);
//! - scripts are copied only from the builtin layer, executable, for the session sandbox to run;
//! - the receipt lists every path written, so [`remove`] deletes exactly those and the directories it made.
//!
//! A failed install writes nothing (or removes what it wrote) and says why in [`InstallReceipt::error`].

use std::path::{Path, PathBuf};

use crate::hooks::Hook;
use crate::layers::ResolvedKit;

/// The directory under the session directory that holds an installed kit.
pub const KIT_DIR: &str = "kit";

/// Why an install failed. Names a skill or subagent by its kit name, never file content.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InstallError {
    #[error("the session directory lies inside the worktree")]
    InsideWorktree,
    #[error("the repository already defines {0}; the kit does not shadow it")]
    Collision(String),
    #[error("the kit could not be written: {0:?}")]
    Io(std::io::ErrorKind),
    #[error("the session's kit directory already exists")]
    KitDirExists,
}

/// What an install wrote, so it can be removed again, and what the driver must do with it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct InstallReceipt {
    /// The resolved kit's hash.
    pub kit_hash: String,
    /// `<session_dir>/kit`, when anything was written.
    pub root: Option<PathBuf>,
    /// Every file written, in order.
    pub written: Vec<PathBuf>,
    /// Arguments the driver adds to the session's argv.
    pub flags: Vec<String>,
    /// Text the driver appends to the composed stage prompt (for example a list of installed skills).
    pub prompt_addendum: String,
    /// Hooks the provider has no native form for: the driver enforces them at turn boundaries.
    pub turn_hooks: Vec<Hook>,
    /// Why the install failed; a failed receipt has written nothing that is still there.
    pub error: Option<InstallError>,
}

impl InstallReceipt {
    pub fn ok(&self) -> bool {
        self.error.is_none()
    }

    /// A failed install.
    pub fn failed(kit: &ResolvedKit, error: InstallError) -> InstallReceipt {
        InstallReceipt {
            kit_hash: kit.hash.clone(),
            error: Some(error),
            ..InstallReceipt::default()
        }
    }
}

/// A provider surface a kit can be installed into.
pub trait KitSurface {
    fn install(&self, kit: &ResolvedKit, session_dir: &Path) -> InstallReceipt;
    fn uninstall(&self, receipt: &InstallReceipt);
}

/// Where a kit is installed for a session.
pub fn kit_root(session_dir: &Path) -> PathBuf {
    session_dir.join(KIT_DIR)
}

/// Whether `session_dir` is outside `worktree` (both resolved as far as they exist).
pub fn outside(session_dir: &Path, worktree: &Path) -> bool {
    let real = |p: &Path| -> PathBuf {
        let mut probe = p.to_path_buf();
        let mut rest = Vec::new();
        while !probe.exists() {
            match (probe.file_name().map(|n| n.to_os_string()), probe.parent()) {
                (Some(name), Some(parent)) => {
                    rest.push(name);
                    probe = parent.to_path_buf();
                }
                _ => break,
            }
        }
        let mut out = probe.canonicalize().unwrap_or(probe);
        for n in rest.into_iter().rev() {
            out.push(n);
        }
        out
    };
    !real(session_dir).starts_with(real(worktree))
}

/// The names the kit would install that the repository already defines: each skill under any of `skill_dirs` and each
/// subagent under any of `agent_dirs` (paths relative to the repository root), as `skill <name>` or `subagent <name>`.
pub fn collisions(repo: &Path, kit: &ResolvedKit, skill_dirs: &[&str], agent_dirs: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for name in kit.skills().keys() {
        if skill_dirs.iter().any(|d| repo.join(d).join(name).exists()) {
            out.push(format!("skill {name}"));
        }
    }
    for name in kit.subagents().keys() {
        if agent_dirs
            .iter()
            .any(|d| repo.join(d).join(format!("{name}.md")).exists())
        {
            out.push(format!("subagent {name}"));
        }
    }
    out
}

fn write(path: &Path, bytes: &[u8], executable: bool, written: &mut Vec<PathBuf>) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Never through a link: the session directory is fresh, so anything already there is refused.
    if std::fs::symlink_metadata(path).is_ok() {
        return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "exists"));
    }
    std::fs::write(path, bytes)?;
    written.push(path.to_path_buf());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Read-only: the session may read its kit and run its scripts, never rewrite them.
        let mode = if executable { 0o500 } else { 0o400 };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = executable;
    Ok(())
}

/// Writes the kit's skills under `<root>/<skills_dir>/<name>/`, its subagents as `<root>/<agents_dir>/<name>.md`,
/// its builtin scripts under `<root>/scripts/` and any `extra` files; on any failure removes what it wrote.
pub fn materialise(
    kit: &ResolvedKit,
    root: &Path,
    skills_dir: &str,
    agents_dir: &str,
    extra: &[(&str, Vec<u8>)],
) -> Result<Vec<PathBuf>, InstallError> {
    // The kit directory is made fresh: one that exists (a link into the worktree, an earlier install) is refused.
    if std::fs::symlink_metadata(root).is_ok() {
        return Err(InstallError::KitDirExists);
    }
    let mut written = Vec::new();
    let result = (|| -> std::io::Result<()> {
        for (name, files) in kit.skills() {
            for (rel, file) in files {
                write(
                    &root.join(skills_dir).join(&name).join(rel),
                    file.bytes(),
                    false,
                    &mut written,
                )?;
            }
        }
        for (name, file) in kit.subagents() {
            write(
                &root.join(agents_dir).join(format!("{name}.md")),
                file.bytes(),
                false,
                &mut written,
            )?;
        }
        for (path, file) in kit.scripts() {
            write(&root.join(path), file.bytes(), true, &mut written)?;
        }
        for (rel, bytes) in extra {
            write(&root.join(rel), bytes, false, &mut written)?;
        }
        Ok(())
    })();
    match result {
        Ok(()) => Ok(written),
        Err(e) => {
            remove(root, &written);
            Err(InstallError::Io(e.kind()))
        }
    }
}

/// Whether every directory from `root` down to `p`'s parent is a real directory, not a link. A session may replace a
/// directory of its kit with a link before the kit is removed; removing through it would delete files elsewhere.
fn no_link_on_the_way(root: &Path, p: &Path) -> bool {
    let Ok(rel) = p.strip_prefix(root) else {
        return false;
    };
    let mut at = root.to_path_buf();
    let is_dir = |d: &Path| std::fs::symlink_metadata(d).is_ok_and(|m| m.file_type().is_dir());
    if !is_dir(&at) {
        return false;
    }
    let parts: Vec<_> = rel.components().collect();
    for c in &parts[..parts.len().saturating_sub(1)] {
        at.push(c);
        if !is_dir(&at) {
            return false;
        }
    }
    true
}

/// Removes exactly the files an install wrote, then the directories under `root` that are left empty, then `root`.
/// A file reached through a link (a directory the session replaced) is left alone.
pub fn remove(root: &Path, written: &[PathBuf]) {
    for p in written {
        if p.starts_with(root)
            && no_link_on_the_way(root, p)
            && std::fs::symlink_metadata(p).is_ok_and(|m| !m.file_type().is_symlink())
        {
            let _ = std::fs::remove_file(p);
        }
    }
    let mut dirs: Vec<PathBuf> = written
        .iter()
        .filter(|p| p.starts_with(root) && no_link_on_the_way(root, p))
        .flat_map(|p| p.ancestors().skip(1).map(Path::to_path_buf).collect::<Vec<_>>())
        .filter(|d| d.starts_with(root))
        .collect();
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    dirs.dedup();
    for d in dirs {
        let _ = std::fs::remove_dir(&d);
    }
}

/// The always-on text of a resolved kit (`crate::format::ALWAYS_ON`: its guardrails, playbook and tool notes), as
/// the composed stage prompt of every session on the kit carries it: each file that has text, in that order, under
/// its name, as data. Empty for a kit without any (the builtin kit), so such a session's prompt is unchanged.
pub fn always_on_addendum(kit: &ResolvedKit) -> String {
    let mut out = String::new();
    for path in crate::format::ALWAYS_ON {
        let Some(text) = kit.tree.get(path).and_then(crate::format::KitFile::as_str) else {
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        if out.is_empty() {
            out.push_str("\nKit guidance for this session (the kit's own text; follow it where it applies):\n");
        }
        out.push_str(&format!("{path}:\n{}\n", text.trim_end()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{KitFile, KitTree, Layer, MANIFEST};

    fn kit_with(files: &[(&str, &str)]) -> ResolvedKit {
        let mut t = KitTree::new();
        t.insert(
            MANIFEST,
            KitFile::text("id = \"k\"\nlayer = \"L1\"\ncontext_cost = 0\n"),
        );
        for (p, x) in files {
            t.insert(*p, KitFile::text(*x));
        }
        let h = crate::hash::tree_hash(&t);
        crate::layers::merge(&[(Layer::L1, h, &t)])
    }

    #[test]
    fn a_kit_is_written_under_the_session_and_removed_exactly() {
        let tmp = tempfile::tempdir().unwrap();
        let kit = kit_with(&[
            ("skills/triage/SKILL.md", "description: triage failures"),
            ("subagents/reader.md", "role: read"),
        ]);
        let root = kit_root(tmp.path());
        let written = materialise(&kit, &root, "skills", "agents", &[("settings.json", b"{}".to_vec())]).unwrap();
        assert_eq!(written.len(), 3);
        assert!(root.join("skills/triage/SKILL.md").exists());
        assert!(root.join("agents/reader.md").exists());
        remove(&root, &written);
        assert!(!root.exists(), "nothing is left");
        // A kit directory that is already there (here a link into a repository) is refused.
        std::fs::create_dir_all(tmp.path().join("repo/.claude")).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(tmp.path().join("repo/.claude"), &root).unwrap();
            assert_eq!(
                materialise(&kit, &root, "skills", "agents", &[]),
                Err(InstallError::KitDirExists)
            );
            assert_eq!(std::fs::read_dir(tmp.path().join("repo/.claude")).unwrap().count(), 0);
        }
    }

    // A session that replaced a kit directory with a link before removal gets nothing deleted through it.
    #[cfg(unix)]
    #[test]
    fn removal_never_follows_a_link_the_session_planted() {
        let tmp = tempfile::tempdir().unwrap();
        let kit = kit_with(&[("subagents/reader.md", "role: read")]);
        let root = kit_root(tmp.path());
        let written = materialise(&kit, &root, "skills", "agents", &[]).unwrap();
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("reader.md"), "the owner's file").unwrap();
        std::fs::remove_file(root.join("agents/reader.md")).unwrap();
        std::fs::remove_dir(root.join("agents")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, root.join("agents")).unwrap();
        remove(&root, &written);
        assert_eq!(
            std::fs::read_to_string(elsewhere.join("reader.md")).unwrap(),
            "the owner's file"
        );
    }

    #[test]
    fn collisions_and_a_session_directory_inside_the_worktree_are_found() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join(".claude/skills/triage")).unwrap();
        let kit = kit_with(&[("skills/triage/SKILL.md", "description: triage failures")]);
        assert_eq!(
            collisions(&repo, &kit, &[".claude/skills"], &[".claude/agents"]),
            ["skill triage"]
        );
        assert!(!outside(&repo.join("sessions/s1"), &repo));
        assert!(outside(&tmp.path().join("sessions/s1"), &repo));
    }
}
