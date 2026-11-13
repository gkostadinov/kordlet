//! The kit surface of Codex (`ARCHITECTURE.md` 7.2, P7-01). A frozen safety surface (F7).
//!
//! The always-on text reaches the session through the composed stage prompt (exec: standard input; app-server: the
//! `turn/start` input). Codex has no per-session skills or hooks configuration that leaves its global `config.toml`
//! untouched, so the kit's skills, subagents and builtin scripts are written under `<session_dir>/kit/` (outside the
//! worktree) and named in a prompt addendum the driver appends to the stage prompt; every kit hook, `deny` included,
//! is enforced by the driver at turn boundaries (a `deny` there stops the next turn, it cannot stop a call already
//! made: a known limit of this surface), and the frozen hook layer is enforced by the sandbox profile. Nothing
//! is written into the repository or the Codex home. An install fails rather than shadow a skill the repository
//! already defines (`.codex/skills`, `.agents/skills`).

use std::path::{Path, PathBuf};

use kordlet_kit::surface::{self, InstallError};
use kordlet_kit::{InstallReceipt, KitSurface, ResolvedKit};

/// Where the repository defines Codex skills and agents.
pub const REPO_SKILLS: &[&str] = &[".codex/skills", ".agents/skills"];
pub const REPO_AGENTS: &[&str] = &[".codex/agents", ".agents/agents"];

/// The surface that installs a resolved kit for Codex sessions.
#[derive(Debug, Clone)]
pub struct CodexSurface {
    /// The worktree the session runs in: the install checks collisions there and refuses a session directory inside.
    pub worktree: PathBuf,
}

impl CodexSurface {
    pub fn new(worktree: impl Into<PathBuf>) -> CodexSurface {
        CodexSurface {
            worktree: worktree.into(),
        }
    }
}

/// The prompt addendum that names the installed skills and subagents, as data.
pub fn addendum(kit: &ResolvedKit, root: &Path) -> String {
    let skills = kit.skills();
    let agents = kit.subagents();
    if skills.is_empty() && agents.is_empty() {
        return String::new();
    }
    let mut out = String::from("Kit material for this session (read it when its description fits the task):\n");
    for name in skills.keys() {
        out.push_str(&format!(
            "- skill {name}: {}\n",
            root.join("skills").join(name).join("SKILL.md").display()
        ));
    }
    for name in agents.keys() {
        out.push_str(&format!(
            "- role {name}: {}\n",
            root.join("agents").join(format!("{name}.md")).display()
        ));
    }
    out
}

impl KitSurface for CodexSurface {
    fn install(&self, kit: &ResolvedKit, session_dir: &Path) -> InstallReceipt {
        if !surface::outside(session_dir, &self.worktree) {
            return InstallReceipt::failed(kit, InstallError::InsideWorktree);
        }
        if let Some(name) = surface::collisions(&self.worktree, kit, REPO_SKILLS, REPO_AGENTS)
            .into_iter()
            .next()
        {
            return InstallReceipt::failed(kit, InstallError::Collision(name));
        }
        let root = surface::kit_root(session_dir);
        let written = match surface::materialise(kit, &root, "skills", "agents", &[]) {
            Ok(w) => w,
            Err(e) => return InstallReceipt::failed(kit, e),
        };
        InstallReceipt {
            kit_hash: kit.hash.clone(),
            prompt_addendum: addendum(kit, &root),
            root: (!written.is_empty()).then_some(root),
            written,
            flags: Vec::new(),
            turn_hooks: kit.hooks.clone(),
            error: None,
        }
    }

    fn uninstall(&self, receipt: &InstallReceipt) {
        if let Some(root) = &receipt.root {
            surface::remove(root, &receipt.written);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kordlet_kit::format::{KitFile, KitTree, Layer, MANIFEST};

    fn kit(files: &[(&str, &str)]) -> ResolvedKit {
        let mut t = KitTree::new();
        t.insert(
            MANIFEST,
            KitFile::text("id = \"k\"\nlayer = \"L2\"\ncontext_cost = 0\n"),
        );
        for (p, x) in files {
            t.insert(*p, KitFile::text(*x));
        }
        let h = kordlet_kit::hash::tree_hash(&t);
        kordlet_kit::layers::merge(&[(Layer::L2, h, &t)])
    }

    #[test]
    fn installing_the_builtin_kit_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let surface = CodexSurface::new(dir.path().join("repo"));
        let receipt = surface.install(&ResolvedKit::builtin(), &dir.path().join("session"));
        assert!(receipt.ok());
        assert!(!dir.path().join("session").exists(), "nothing was written");
        assert!(receipt.flags.is_empty() && receipt.prompt_addendum.is_empty());
        surface.uninstall(&receipt);
    }

    #[test]
    fn skills_go_to_the_session_directory_and_a_repository_skill_is_never_shadowed() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let k = kit(&[("skills/triage/SKILL.md", "description: triage a failing test")]);
        let surface = CodexSurface::new(&repo);
        let session = tmp.path().join("s1");
        let receipt = surface.install(&k, &session);
        assert!(receipt.ok());
        assert!(session.join("kit/skills/triage/SKILL.md").exists());
        assert!(receipt.prompt_addendum.contains("skill triage"));
        assert_eq!(
            std::fs::read_dir(&repo).unwrap().count(),
            0,
            "the repository is untouched"
        );
        surface.uninstall(&receipt);
        assert!(!session.join("kit").exists());
        std::fs::create_dir_all(repo.join(".agents/skills/triage")).unwrap();
        let clash = surface.install(&k, &tmp.path().join("s2"));
        assert_eq!(clash.error, Some(InstallError::Collision("skill triage".into())));
    }
}
