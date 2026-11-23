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
//!
//! No deny rule ever covers a directory the session is granted: its worktree, its session directory (the kit) and
//! whatever else the worker hands it ([`ClaudeSurface::grants`]). A credential directory that holds one of them (the
//! worker's state directory may sit at `~/.config/kordlet/worker-state`, so every warm worktree lies below the frozen
//! `.config/kordlet/`) is denied entry by entry instead, as it is at install time: every entry that is not on the way
//! to a granted directory (the keys, the token files, `worker.toml`, `hub.toml`, another card's worktree, the CLI
//! homes) gets its own rule, and the granted directories stay readable ([`credential_denies`]). On a machine in
//! bypass mode ([`ClaudeSurface::bypass`]) Kordlet writes no deny rule of its own at all, neither the credential rule
//! nor the rule that keeps the kit uneditable; the kit's own `deny` hooks stay, since the kit asked for them.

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
    /// The other directories the session is granted besides its worktree and its session directory (its inputs,
    /// evidence directory, the Git directories its worktree uses, its checkout's root): no deny rule covers them.
    pub grants: Vec<PathBuf>,
    /// The home directory the credential rule is resolved against; `None` reads `HOME`.
    pub home: Option<PathBuf>,
    /// The machine runs in bypass mode: Kordlet writes no deny rule of its own (the credential rule, the rule that
    /// keeps the kit uneditable); the kit's own `deny` hooks stay.
    pub bypass: bool,
}

impl ClaudeSurface {
    pub fn new(worktree: impl Into<PathBuf>) -> ClaudeSurface {
        ClaudeSurface {
            worktree: worktree.into(),
            grants: Vec::new(),
            home: None,
            bypass: false,
        }
    }
}

/// What one install's deny rules are written for: the directories no rule may cover, the home the credential rule
/// resolves against, and whether Kordlet writes deny rules of its own at all.
#[derive(Debug, Clone, Default)]
pub struct DenyScope {
    pub grants: Vec<PathBuf>,
    pub home: Option<PathBuf>,
    pub bypass: bool,
}

/// How deep [`credential_denies`] walks below a credential directory towards a granted one.
const MAX_DENY_DEPTH: usize = 24;

/// Whether `inner` is `outer` or lies below it, by the paths as given or as resolved.
fn within(inner: &Path, outer: &Path) -> bool {
    if inner.starts_with(outer) {
        return true;
    }
    match (std::fs::canonicalize(inner), std::fs::canonicalize(outer)) {
        (Ok(i), Ok(o)) => i.starts_with(o),
        _ => false,
    }
}

/// Whether two paths name the same place, as given or as resolved.
fn same(a: &Path, b: &Path) -> bool {
    a == b || matches!((std::fs::canonicalize(a), std::fs::canonicalize(b)), (Ok(x), Ok(y)) if x == y)
}

/// A rule's path: `~/<rest>` below `home`, else Claude Code's absolute form (`//<path>`).
fn rule_path(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => format!("/{}", path.display()),
    }
}

/// Denies every entry of `dir` that is neither granted nor on the way to a granted directory, walking down towards
/// each granted one.
fn deny_around(dir: &Path, grants: &[PathBuf], home: &Path, depth: usize, out: &mut Vec<String>) {
    if depth > MAX_DENY_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort();
    for path in paths {
        if grants.iter().any(|g| same(g, &path)) {
            continue;
        }
        let real_dir = std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir());
        if real_dir && grants.iter().any(|g| within(g, &path)) {
            deny_around(&path, grants, home, depth + 1, out);
            continue;
        }
        let pattern = if path.is_dir() {
            format!("{}/**", rule_path(&path, home))
        } else {
            rule_path(&path, home)
        };
        out.push(format!("Read({pattern})"));
        out.push(format!("Edit({pattern})"));
    }
}

/// The frozen credential rule (`kordlet_kit::hooks::CREDENTIAL_PATHS`) as `permissions.deny` entries. A credential
/// directory that holds a granted directory is not denied as a whole: each of its entries is, as they are at install
/// time, except the granted directories and the directories on the way to them. Without a home directory the rule is
/// the frozen paths alone.
pub fn credential_denies(home: Option<&Path>, grants: &[PathBuf]) -> Vec<String> {
    let mut out = Vec::new();
    for c in CREDENTIAL_PATHS {
        let dir = c.ends_with('/');
        if let Some(home) = home {
            let full = home.join(c.trim_end_matches('/'));
            if dir && grants.iter().any(|g| within(g, &full)) {
                deny_around(&full, grants, home, 0, &mut out);
                continue;
            }
        }
        let pattern = if dir { format!("~/{c}**") } else { format!("~/{c}") };
        out.push(format!("Read({pattern})"));
        out.push(format!("Edit({pattern})"));
    }
    out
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

/// The settings file of an install that grants nothing but the kit itself, resolved against `HOME` ([`settings_in`]).
pub fn settings(kit: &ResolvedKit, root: &Path) -> serde_json::Value {
    let scope = DenyScope {
        grants: vec![root.to_path_buf()],
        home: std::env::var_os("HOME").map(PathBuf::from),
        bypass: false,
    };
    settings_in(kit, root, &scope)
}

/// The settings file of an install: the kit's deny hooks and, unless the machine runs in bypass mode, the frozen
/// credential rule (narrowed around the granted directories, [`credential_denies`]) and a rule that keeps the session
/// from editing its own kit, as `permissions.deny`.
pub fn settings_in(kit: &ResolvedKit, root: &Path, scope: &DenyScope) -> serde_json::Value {
    let mut deny: Vec<String> = Vec::new();
    if !scope.bypass {
        // Claude Code writes an absolute path in a permission rule with a leading `//`.
        let abs = format!("/{}/**", root.display());
        deny.push(format!("Edit({abs})"));
        deny.push(format!("Write({abs})"));
        deny.extend(credential_denies(scope.home.as_deref(), &scope.grants));
    }
    for h in &kit.hooks {
        if let (HookEvent::PreTool, HookAction::Deny { .. }) = (h.event, &h.action) {
            for tool in tools_of(h.matcher.as_deref().unwrap_or("*")) {
                deny.push((*tool).to_string());
            }
        }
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
        let mut grants = vec![self.worktree.clone(), session_dir.to_path_buf()];
        grants.extend(self.grants.iter().cloned());
        let scope = DenyScope {
            grants,
            home: self
                .home
                .clone()
                .or_else(|| std::env::var_os("HOME").map(PathBuf::from)),
            bypass: self.bypass,
        };
        let settings = serde_json::to_vec_pretty(&settings_in(kit, &root, &scope)).unwrap_or_default();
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

    /// Whether a `Read(...)` rule's path covers `path` (`~/` resolved against `home`, `//` absolute, `/**` below).
    fn covers(rule: &str, home: &Path, path: &Path) -> bool {
        let Some(inner) = rule.strip_prefix("Read(").and_then(|r| r.strip_suffix(')')) else {
            return false;
        };
        let (base, below) = match inner.strip_suffix("/**") {
            Some(b) => (b, true),
            None => (inner, false),
        };
        let base = match base.strip_prefix("~/") {
            Some(rest) => home.join(rest),
            None => PathBuf::from(base.strip_prefix('/').unwrap_or(base)),
        };
        if below { path.starts_with(&base) } else { path == base }
    }

    fn reads(settings: &serde_json::Value) -> Vec<String> {
        settings["permissions"]["deny"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|d| d.as_str())
            .filter(|d| d.starts_with("Read("))
            .map(str::to_string)
            .collect()
    }

    // The live layout of the owner's worker: `state_dir = "~/.config/kordlet/worker-state"`, so a warm worktree lies
    // below the frozen `.config/kordlet/`. No rule covers the worktree, the session directory or the worktree's Git
    // directory; the keys, the token and configuration files and everything else of the worker's stay denied.
    #[test]
    fn a_worktree_below_the_kordlet_config_directory_stays_readable_and_its_secrets_stay_denied() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let kordlet = home.join(".config/kordlet");
        let state = kordlet.join("worker-state");
        let worktree = state.join("worktrees/.warm/demo/cards/job-1-attempt-1");
        let session = state.join("kit-sessions/job-1-attempt-1");
        let gitdir = state.join("projects/demo/mirror.git/worktrees/job-1-attempt-1");
        for dir in [
            &worktree.join("src"),
            &state.join("worktrees/.warm/demo/cards/job-2-attempt-1"),
            &gitdir,
            &state.join("projects/demo/mirror.git/objects"),
            &state.join("cli-homes/claude"),
            &kordlet.join("keys"),
            &home.join(".ssh"),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        for file in ["worker.toml", "hub.toml", "worker.token"] {
            std::fs::write(kordlet.join(file), "secret").unwrap();
        }
        std::fs::write(kordlet.join("keys/release.key"), "secret").unwrap();
        std::fs::write(worktree.join("src/lib.rs"), "fn main() {}").unwrap();

        let mut surface = ClaudeSurface::new(&worktree);
        surface.home = Some(home.clone());
        surface.grants = vec![gitdir.clone()];
        let receipt = surface.install(&kit(), &session);
        assert!(receipt.ok(), "{:?}", receipt.error);
        let settings: serde_json::Value =
            serde_json::from_slice(&std::fs::read(session.join("kit/settings.json")).unwrap()).unwrap();
        let rules = reads(&settings);
        for granted in [
            worktree.clone(),
            worktree.join("src/lib.rs"),
            session.join("kit/.claude/skills/triage/SKILL.md"),
            gitdir.join("HEAD"),
        ] {
            let by: Vec<&String> = rules.iter().filter(|r| covers(r, &home, &granted)).collect();
            assert!(by.is_empty(), "{} is denied by {by:?}", granted.display());
        }
        for secret in [
            kordlet.join("keys/release.key"),
            kordlet.join("worker.toml"),
            kordlet.join("hub.toml"),
            kordlet.join("worker.token"),
            state.join("cli-homes/claude/.credentials.json"),
            state.join("worktrees/.warm/demo/cards/job-2-attempt-1/src/main.rs"),
            state.join("projects/demo/mirror.git/objects/pack"),
            home.join(".ssh/id_ed25519"),
        ] {
            assert!(
                rules.iter().any(|r| covers(r, &home, &secret)),
                "{} is readable: {rules:?}",
                secret.display()
            );
        }
        assert!(
            rules.contains(&"Read(~/.config/kordlet/keys/**)".to_string()),
            "{rules:?}"
        );
        assert!(!rules.contains(&"Read(~/.config/kordlet/**)".to_string()), "{rules:?}");
        surface.uninstall(&receipt);

        // A worker whose state lies elsewhere keeps the frozen rule whole.
        let elsewhere = tmp.path().join("state/worktrees/job-3");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let mut surface = ClaudeSurface::new(&elsewhere);
        surface.home = Some(home.clone());
        let receipt = surface.install(&kit(), &tmp.path().join("state/kit-sessions/job-3"));
        let settings: serde_json::Value = serde_json::from_slice(
            &std::fs::read(tmp.path().join("state/kit-sessions/job-3/kit/settings.json")).unwrap(),
        )
        .unwrap();
        assert!(reads(&settings).contains(&"Read(~/.config/kordlet/**)".to_string()));
        surface.uninstall(&receipt);
    }

    // On a machine in bypass mode Kordlet writes no deny rule of its own; the kit's own deny hooks stay.
    #[test]
    fn a_bypass_machine_gets_no_deny_rule_of_kordlets_own() {
        let tmp = tempfile::tempdir().unwrap();
        let worktree = tmp.path().join("home/.config/kordlet/worker-state/worktrees/job-1");
        std::fs::create_dir_all(&worktree).unwrap();
        let mut surface = ClaudeSurface::new(&worktree);
        surface.home = Some(tmp.path().join("home"));
        surface.bypass = true;
        let session = tmp.path().join("home/.config/kordlet/worker-state/kit-sessions/job-1");
        let receipt = surface.install(&kit(), &session);
        assert!(receipt.ok());
        let settings: serde_json::Value =
            serde_json::from_slice(&std::fs::read(session.join("kit/settings.json")).unwrap()).unwrap();
        assert_eq!(settings["permissions"]["deny"], json!(["WebFetch", "WebSearch"]));
        surface.uninstall(&receipt);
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
