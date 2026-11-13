//! The kit surface of Claude Code (`ARCHITECTURE.md` 7.2, P7-01). A frozen safety surface (F7).
//!
//! The always-on text reaches the session through the composed stage prompt. Everything else is written under
//! `<session_dir>/kit/`, outside the worktree, and handed to the CLI by flags: `--settings <kit>/settings.json` and
//! `--add-dir <kit>`, where Claude Code finds the kit's skills (`.claude/skills/<name>/`) and subagents
//! (`.claude/agents/<name>.md`). The settings file carries the native form of the kit's `deny` hooks and of the frozen
//! credential rule as `permissions.deny`; hooks with no native form (`inject_text`, `ask_continue`,
//! `run_kit_script`) are returned for the driver to enforce at turn boundaries. Nothing is written into the
//! repository's `.claude/` or any tracked path, and the user's global settings are never read or written. An install
//! fails rather than shadow a skill or subagent the repository already defines.

use std::path::{Path, PathBuf};

use kordlet_kit::hooks::{CREDENTIAL_PATHS, HookAction, HookEvent};
use kordlet_kit::surface::{self, InstallError};
use kordlet_kit::{InstallReceipt, KitSurface, ResolvedKit};
use serde_json::json;

/// Where the repository defines Claude Code skills and subagents.
pub const REPO_SKILLS: &[&str] = &[".claude/skills"];
pub const REPO_AGENTS: &[&str] = &[".claude/agents"];

/// The surface that installs a resolved kit for Claude Code sessions.
#[derive(Debug, Clone)]
pub struct ClaudeSurface {
    /// The worktree the session runs in: the install checks collisions there and refuses a session directory inside.
    pub worktree: PathBuf,
}

impl ClaudeSurface {
    pub fn new(worktree: impl Into<PathBuf>) -> ClaudeSurface {
        ClaudeSurface {
            worktree: worktree.into(),
        }
    }
}

/// The Claude Code tools of a kit tool class.
pub fn tools_of(class: &str) -> &'static [&'static str] {
    match class {
        "read" => &["Read"],
        "edit" => &["Edit", "Write", "NotebookEdit"],
        "run" => &["Bash"],
        "search" => &["Grep", "Glob"],
        "web" => &["WebFetch", "WebSearch"],
        "subagent" => &["Task"],
        _ => &[
            "Read",
            "Edit",
            "Write",
            "NotebookEdit",
            "Bash",
            "Grep",
            "Glob",
            "WebFetch",
            "WebSearch",
            "Task",
        ],
    }
}

/// The settings file of an install: the kit's deny hooks, the frozen credential rule and a rule that keeps the session
/// from editing its own kit, as `permissions.deny`.
pub fn settings(kit: &ResolvedKit, root: &Path) -> serde_json::Value {
    let mut deny: Vec<String> = Vec::new();
    // Claude Code writes an absolute path in a permission rule with a leading `//`.
    let abs = format!("/{}/**", root.display());
    deny.push(format!("Edit({abs})"));
    deny.push(format!("Write({abs})"));
    for h in &kit.hooks {
        if let (HookEvent::PreTool, HookAction::Deny { .. }) = (h.event, &h.action) {
            for tool in tools_of(h.matcher.as_deref().unwrap_or("*")) {
                deny.push((*tool).to_string());
            }
        }
    }
    for c in CREDENTIAL_PATHS {
        let pattern = if c.ends_with('/') {
            format!("~/{c}**")
        } else {
            format!("~/{c}")
        };
        deny.push(format!("Read({pattern})"));
        deny.push(format!("Edit({pattern})"));
    }
    deny.sort();
    deny.dedup();
    json!({"permissions": {"deny": deny}})
}

impl KitSurface for ClaudeSurface {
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
        let settings = serde_json::to_vec_pretty(&settings(kit, &root)).unwrap_or_default();
        let written = match surface::materialise(
            kit,
            &root,
            ".claude/skills",
            ".claude/agents",
            &[("settings.json", settings)],
        ) {
            Ok(w) => w,
            Err(e) => return InstallReceipt::failed(kit, e),
        };
        let turn_hooks = kit
            .hooks
            .iter()
            .filter(|h| !matches!(h.action, HookAction::Deny { .. }))
            .cloned()
            .collect();
        InstallReceipt {
            kit_hash: kit.hash.clone(),
            flags: vec![
                "--settings".into(),
                root.join("settings.json").display().to_string(),
                "--add-dir".into(),
                root.display().to_string(),
            ],
            root: Some(root),
            written,
            prompt_addendum: String::new(),
            turn_hooks,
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

    fn kit() -> ResolvedKit {
        let mut t = KitTree::new();
        t.insert(
            MANIFEST,
            KitFile::text("id = \"k\"\nlayer = \"L3\"\ncontext_cost = 0\n"),
        );
        t.insert(
            "skills/triage/SKILL.md",
            KitFile::text("description: triage a failing test"),
        );
        t.insert("subagents/reader.md", KitFile::text("Reads code."));
        t.insert(
            "hooks/hooks.toml",
            KitFile::text(
                "[[hooks]]\nid = \"no-web\"\nevent = \"pre_tool\"\nmatcher = \"web\"\naction = \"deny\"\nreason = \"offline\"\n\n[[hooks]]\nid = \"tests\"\nevent = \"stop\"\naction = \"ask_continue\"\nreason = \"run the tests\"\n",
            ),
        );
        let h = kordlet_kit::hash::tree_hash(&t);
        let builtin = kordlet_kit::load::embedded_tree();
        let bh = kordlet_kit::hash::tree_hash(&builtin);
        kordlet_kit::layers::merge(&[(Layer::L0, bh, &builtin), (Layer::L3, h, &t)])
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    #[test]
    fn an_install_lives_in_the_session_directory_and_leaves_the_repository_and_home_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join(".claude")).unwrap();
        std::fs::write(repo.join(".claude/settings.json"), "{\"tracked\":true}\n").unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["add", "."]);
        git(
            &repo,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "commit",
                "-qm",
                "init",
            ],
        );
        // A stand-in home: the install must not read or write it.
        let home = tmp.path().join("home");
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::write(home.join(".claude/settings.json"), "{\"user\":1}\n").unwrap();
        let before = std::fs::read(home.join(".claude/settings.json")).unwrap();

        let surface = ClaudeSurface::new(&repo);
        let session = tmp.path().join("sessions/s1");
        let receipt = surface.install(&kit(), &session);
        assert!(receipt.ok(), "{:?}", receipt.error);
        let root = session.join("kit");
        assert!(root.join(".claude/skills/triage/SKILL.md").exists());
        assert!(root.join(".claude/agents/reader.md").exists());
        let settings: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.join("settings.json")).unwrap()).unwrap();
        let deny = settings["permissions"]["deny"].as_array().unwrap();
        assert!(deny.iter().any(|d| d == "WebFetch"), "the deny hook is native");
        assert!(
            deny.iter().any(|d| d == "Read(~/.ssh/**)"),
            "the frozen credential rule"
        );
        assert!(
            deny.iter().any(|d| d
                .as_str()
                .is_some_and(|d| d.starts_with("Edit(//") && d.ends_with("/kit/**)"))),
            "the kit is not editable"
        );
        assert_eq!(
            receipt.turn_hooks.len(),
            1,
            "ask_continue is enforced at turn boundaries"
        );
        assert!(receipt.flags.windows(2).any(|w| w[0] == "--settings"));
        assert_eq!(git(&repo, &["status", "--porcelain"]), "", "the worktree is clean");
        assert_eq!(std::fs::read(home.join(".claude/settings.json")).unwrap(), before);
        surface.uninstall(&receipt);
        assert!(!root.exists());
    }

    #[test]
    fn a_tracked_skill_of_the_same_name_or_a_session_inside_the_worktree_fails_the_install() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join(".claude/skills/triage")).unwrap();
        std::fs::write(repo.join(".claude/skills/triage/SKILL.md"), "description: ours").unwrap();
        let surface = ClaudeSurface::new(&repo);
        let session = tmp.path().join("sessions/s1");
        let receipt = surface.install(&kit(), &session);
        assert_eq!(receipt.error, Some(InstallError::Collision("skill triage".into())));
        assert!(!session.exists(), "nothing was written");
        assert_eq!(
            std::fs::read_to_string(repo.join(".claude/skills/triage/SKILL.md")).unwrap(),
            "description: ours"
        );
        let inside = surface.install(&kit(), &repo.join(".kordlet/s1"));
        assert_eq!(inside.error, Some(InstallError::InsideWorktree));
    }
}
