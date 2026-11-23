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
//! `.config/kordlet/`) is denied around them instead ([`credential_denies`]): in every directory on the way to a
//! granted one, each entry there at install time gets its own rule (the keys, the token files, `worker.toml`,
//! `hub.toml`, another card's worktree, the CLI homes), and pattern rules hold for what is made there later: the names
//! in [`NAMED_DENIES`] (`keys/`, `cli-homes/`, `*.toml`, `*.key`, ...) and every name but the ones on the way
//! ([`other_names`]: Claude Code's deny always wins and its globs have no portable negation, so the complement of the
//! names on the way is spelled with positive bracket ranges, prefix by prefix). The way is followed by the granted
//! paths' names, through a symlinked state directory as through a real one, and no rule that may cover a granted
//! directory is ever written ([`rule_may_cover`]). On a machine in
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

/// Entries denied by name in every directory [`credential_denies`] walks through, whether or not they exist yet: the
/// worker's keys, its configuration and token files, and the CLI homes of its confined sessions.
pub const NAMED_DENIES: &[&str] = &["keys", "cli-homes", "*.toml", "*.key", "*.token", "*.pem"];

/// The characters [`other_names`] spells names of; a directory on the way to a granted one whose name has another
/// gets no name pattern (its entries are still denied one by one as they are at install time).
const NAME_PUNCT: [char; 3] = ['.', '_', '-'];

/// A path with every symlink in its longest existing ancestor resolved, and the missing rest appended as written.
fn resolve(path: &Path) -> PathBuf {
    let mut existing = path;
    let mut rest: Vec<&std::ffi::OsStr> = Vec::new();
    loop {
        if let Ok(real) = std::fs::canonicalize(existing) {
            let mut out = real;
            for seg in rest.iter().rev() {
                out.push(seg);
            }
            return out;
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name);
                existing = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Whether `inner` is `outer` or lies below it, by the paths as given or as resolved.
fn within(inner: &Path, outer: &Path) -> bool {
    inner.starts_with(outer) || resolve(inner).starts_with(resolve(outer))
}

/// Whether two paths name the same place, as given or as resolved.
fn same(a: &Path, b: &Path) -> bool {
    a == b || resolve(a) == resolve(b)
}

/// The name of the entry of `dir` on the way to `grant` (or the grant itself), when the grant lies below `dir`.
fn step_towards(dir: &Path, grant: &Path) -> Option<std::ffi::OsString> {
    let rest = grant
        .strip_prefix(dir)
        .ok()
        .map(Path::to_path_buf)
        .or_else(|| resolve(grant).strip_prefix(resolve(dir)).ok().map(Path::to_path_buf))?;
    rest.components().next().and_then(|c| match c {
        std::path::Component::Normal(name) => Some(name.to_os_string()),
        _ => None,
    })
}

/// A rule's path: `~/<rest>` below `home`, else Claude Code's absolute form (`//<path>`).
fn rule_path(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => format!("/{}", path.display()),
    }
}

/// A bracket class of every letter, digit and [`NAME_PUNCT`] character but those in `taken` (compared without case),
/// as ranges (`[0-9A-IK-Za-ik-z._-]`); `None` when nothing is left. `-` is last, so every glob reads it literally.
fn class_without(taken: &std::collections::BTreeSet<char>) -> Option<String> {
    fn flush(run: &mut Option<(char, char)>, class: &mut String) {
        match run.take() {
            Some((a, b)) if a == b => class.push(a),
            Some((a, b)) if (b as u32) == (a as u32) + 1 => {
                class.push(a);
                class.push(b);
            }
            Some((a, b)) => class.push_str(&format!("{a}-{b}")),
            None => {}
        }
    }
    let mut class = String::new();
    for (lo, hi) in [('0', '9'), ('A', 'Z'), ('a', 'z')] {
        let mut run: Option<(char, char)> = None;
        for c in lo..=hi {
            if taken.contains(&c.to_ascii_lowercase()) {
                flush(&mut run, &mut class);
            } else {
                run = Some(run.map_or((c, c), |(a, _)| (a, c)));
            }
        }
        flush(&mut run, &mut class);
    }
    for p in NAME_PUNCT {
        if !taken.contains(&p) {
            class.push(p);
        }
    }
    (!class.is_empty()).then(|| format!("[{class}]"))
}

fn other_names_below(prefix: &str, names: &[&[char]], out: &mut Vec<String>) {
    let whole = names.iter().any(|n| n.is_empty());
    if !whole && !prefix.is_empty() {
        out.push(prefix.to_string());
    }
    let next: std::collections::BTreeSet<char> = names
        .iter()
        .filter_map(|n| n.first())
        .map(char::to_ascii_lowercase)
        .collect();
    if next.is_empty() {
        out.push(format!("{prefix}?*"));
        return;
    }
    if let Some(class) = class_without(&next) {
        out.push(format!("{prefix}{class}*"));
    }
    for c in next {
        let below: Vec<&[char]> = names
            .iter()
            .filter(|n| n.first().map(char::to_ascii_lowercase) == Some(c))
            .map(|n| &n[1..])
            .collect();
        let spelled = names
            .iter()
            .find_map(|n| n.first().filter(|f| f.to_ascii_lowercase() == c))
            .copied()
            .unwrap_or(c);
        other_names_below(&format!("{prefix}{spelled}"), &below, out);
    }
}

/// Glob patterns of one path segment that together match every name of letters, digits and [`NAME_PUNCT`] except
/// the names in `keep` (and names that differ from one only in case): a name that is a strict prefix of a kept one, a
/// name that differs from every kept one at some character, and a name that goes on past a kept one. Only `*`, `?`
/// and positive bracket ranges are used, which every glob dialect (gitignore, fnmatch, picomatch) reads alike; a
/// negated class (`[!x]`, `[^x]`) is not, so none is used. `None` when a kept name has another character.
pub fn other_names(keep: &[String]) -> Option<Vec<String>> {
    let ok = |n: &String| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || NAME_PUNCT.contains(&c));
    if keep.is_empty() || !keep.iter().all(ok) {
        return None;
    }
    let names: Vec<Vec<char>> = keep.iter().map(|k| k.chars().collect()).collect();
    let slices: Vec<&[char]> = names.iter().map(Vec::as_slice).collect();
    let mut out = Vec::new();
    other_names_below("", &slices, &mut out);
    Some(out)
}

/// Whether one glob segment (`*`, `?`, `[...]` of characters and ranges) matches `name`, without regard to case.
fn segment_matches(pattern: &[char], name: &[char]) -> bool {
    match pattern.split_first() {
        None => name.is_empty(),
        Some(('*', rest)) => (0..=name.len()).any(|i| segment_matches(rest, &name[i..])),
        Some(('?', rest)) => !name.is_empty() && segment_matches(rest, &name[1..]),
        Some(('[', rest)) => {
            let Some(end) = rest.iter().position(|c| *c == ']') else {
                return false;
            };
            let Some((&c, tail)) = name.split_first() else {
                return false;
            };
            let class = &rest[..end];
            let mut i = 0;
            let mut hit = false;
            while i < class.len() {
                if i + 2 < class.len() && class[i + 1] == '-' {
                    let (lo, hi) = (class[i], class[i + 2]);
                    hit |= [c, c.to_ascii_lowercase(), c.to_ascii_uppercase()]
                        .iter()
                        .any(|x| (lo..=hi).contains(x));
                    i += 3;
                } else {
                    hit |= class[i].eq_ignore_ascii_case(&c);
                    i += 1;
                }
            }
            hit && segment_matches(&rest[end + 1..], tail)
        }
        Some((p, rest)) => name.first().is_some_and(|c| c.eq_ignore_ascii_case(p)) && segment_matches(rest, &name[1..]),
    }
}

fn may_cover(pattern: &[Vec<char>], path: &[Vec<char>]) -> bool {
    match (pattern.split_first(), path.split_first()) {
        // The pattern matched the path or one of its ancestors, or it goes on below the path.
        (None, _) | (_, None) => true,
        (Some((p, prest)), Some((s, srest))) => {
            if p.iter().collect::<String>() == "**" {
                may_cover(prest, path) || may_cover(pattern, srest)
            } else {
                segment_matches(p, s) && may_cover(prest, srest)
            }
        }
    }
}

fn segments(path: &str) -> Vec<Vec<char>> {
    path.split('/')
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().collect())
        .collect()
}

/// A rule's pattern as path segments: `~/` resolved against `home`, `//` absolute.
fn rule_segments(rule: &str, home: &Path) -> Option<Vec<Vec<char>>> {
    let inner = rule.split_once('(').and_then(|(_, r)| r.strip_suffix(')'))?;
    let pattern = match inner.strip_prefix("~/") {
        Some(rest) => format!("{}/{rest}", home.display()),
        None => inner.strip_prefix('/').unwrap_or(inner).to_string(),
    };
    Some(segments(&pattern))
}

/// Whether a `Read(...)` or `Edit(...)` rule may cover `path` or anything below it (or an ancestor of it, which covers
/// it too): its pattern matched segment by segment against the path as given and as resolved, without regard to case.
/// [`credential_denies`] drops every rule that may cover a granted directory, whatever produced it.
pub fn rule_may_cover(rule: &str, home: &Path, path: &Path) -> bool {
    let Some(pattern) = rule_segments(rule, home) else {
        return false;
    };
    [path.to_path_buf(), resolve(path)]
        .iter()
        .any(|p| may_cover(&pattern, &segments(&p.to_string_lossy())))
}

fn deny(pattern: String, out: &mut Vec<String>) {
    out.push(format!("Read({pattern})"));
    out.push(format!("Edit({pattern})"));
}

/// Denies everything in `dir` but the way to each granted directory below it, walking down that way: every entry
/// there now gets its own rule; the entries named in [`NAMED_DENIES`] and every name but the ones on the way
/// ([`other_names`]) get a pattern rule that holds for an entry made after the install too (another card's worktree, a
/// rotated key, a new CLI home). The way is followed by the granted paths' names, through a symlink as through a
/// directory, and whether or not it exists yet.
fn deny_around(dir: &Path, grants: &[PathBuf], home: &Path, depth: usize, out: &mut Vec<String>) {
    if depth > MAX_DENY_DEPTH {
        return;
    }
    let mut keep: Vec<std::ffi::OsString> = grants.iter().filter_map(|g| step_towards(dir, g)).collect();
    keep.sort();
    keep.dedup();
    let base = rule_path(dir, home);
    for named in NAMED_DENIES {
        let pattern = if named.contains('*') {
            format!("{base}/{named}")
        } else {
            format!("{base}/{named}/**")
        };
        deny(pattern, out);
    }
    let spelled: Vec<String> = keep.iter().map(|k| k.to_string_lossy().into_owned()).collect();
    for name in other_names(&spelled).unwrap_or_default() {
        deny(format!("{base}/{name}"), out);
        deny(format!("{base}/{name}/**"), out);
    }
    if let Ok(entries) = std::fs::read_dir(dir) {
        let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
        paths.sort();
        for path in paths {
            if path.file_name().is_some_and(|n| keep.iter().any(|k| k == n)) {
                continue;
            }
            let pattern = if path.is_dir() {
                format!("{}/**", rule_path(&path, home))
            } else {
                rule_path(&path, home)
            };
            deny(pattern, out);
        }
    }
    for name in keep {
        let child = dir.join(&name);
        if !grants.iter().any(|g| same(g, &child)) {
            deny_around(&child, grants, home, depth + 1, out);
        }
    }
}

/// The frozen credential rule (`kordlet_kit::hooks::CREDENTIAL_PATHS`) as `permissions.deny` entries. A credential
/// directory that holds a granted directory is not denied as a whole: everything in it is, but the way to each granted
/// directory ([`deny_around`]): each entry there at install time by its own rule, and by name pattern what is made
/// later. No rule that may cover a granted directory is ever returned ([`rule_may_cover`]). Without a home directory
/// the rule is the frozen paths alone.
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
        deny(pattern, &mut out);
    }
    if let Some(home) = home {
        let granted: Vec<Vec<Vec<char>>> = grants
            .iter()
            .flat_map(|g| [g.to_path_buf(), resolve(g)])
            .map(|g| segments(&g.to_string_lossy()))
            .collect();
        out.retain(|rule| {
            rule_segments(rule, home).is_none_or(|pattern| !granted.iter().any(|g| may_cover(&pattern, g)))
        });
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
    /// Whether a `Read(...)` rule covers `path` exactly as a glob does: segment by segment, `**` for any number of
    /// segments, no ancestor rule (a reader that does not apply gitignore's directory rule still sees it denied).
    fn covers(rule: &str, home: &Path, path: &Path) -> bool {
        fn strict(pattern: &[Vec<char>], path: &[Vec<char>]) -> bool {
            match (pattern.split_first(), path.split_first()) {
                (None, None) => true,
                (Some((p, rest)), _) if p.iter().collect::<String>() == "**" => {
                    strict(rest, path) || (!path.is_empty() && strict(pattern, &path[1..]))
                }
                (Some((p, prest)), Some((s, srest))) => segment_matches(p, s) && strict(prest, srest),
                _ => false,
            }
        }
        rule.starts_with("Read(")
            && rule_segments(rule, home).is_some_and(|p| strict(&p, &segments(&path.to_string_lossy())))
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

    fn settings_of(session: &Path) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(session.join("kit/settings.json")).unwrap()).unwrap()
    }

    // DENY-SCOPE-02: what is made below `~/.config/kordlet` after the install (another card's worktree, another
    // session's kit, a rotated key, a new token or configuration file, a new CLI home, a state directory made later) is
    // denied as well, by name, while the session's own places stay readable.
    #[test]
    fn an_entry_made_after_the_install_is_denied_too() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let kordlet = home.join(".config/kordlet");
        let state = kordlet.join("worker-state");
        let worktree = state.join("worktrees/.warm/demo/cards/job-1-attempt-1");
        let session = state.join("kit-sessions/job-1-attempt-1");
        std::fs::create_dir_all(worktree.join("src")).unwrap();
        let mut surface = ClaudeSurface::new(&worktree);
        surface.home = Some(home.clone());
        let receipt = surface.install(&kit(), &session);
        assert!(receipt.ok(), "{:?}", receipt.error);
        let rules = reads(&settings_of(&session));
        for later in [
            state.join("worktrees/.warm/demo/cards/job-2-attempt-1/src/main.rs"),
            state.join("worktrees/.warm/demo/cards/job-1-attempt-10/src/main.rs"),
            state.join("worktrees/.warm/demo/cards/job-1/notes.md"),
            state.join("worktrees/.warm/demo/cards/JOB-9/notes.md"),
            state.join("worktrees/.warm/other/cards/job-3-attempt-1/src/main.rs"),
            state.join("kit-sessions/job-2-attempt-1/kit/settings.json"),
            state.join("cli-homes/claude/job-2/.credentials.json"),
            state.join("evidence/job-2-attempt-1/report.json"),
            kordlet.join("keys/release-2.key"),
            kordlet.join("worker-2.toml"),
            kordlet.join("worker.token"),
            kordlet.join("hub.toml"),
            kordlet.join("v2/public-denylist.txt"),
        ] {
            assert!(
                rules.iter().any(|r| covers(r, &home, &later)),
                "{} is readable",
                later.display()
            );
        }
        for own in [
            worktree.clone(),
            worktree.join("src/lib.rs"),
            worktree.join("keys/fixture.key"),
            worktree.join("Cargo.toml"),
            session.join("kit/.claude/skills/triage/SKILL.md"),
        ] {
            let by: Vec<&String> = rules.iter().filter(|r| rule_may_cover(r, &home, &own)).collect();
            assert!(by.is_empty(), "{} is denied by {by:?}", own.display());
        }
        assert!(rules.len() < 4_000, "{} rules", rules.len());
        surface.uninstall(&receipt);
    }

    // DENY-SCOPE-02: a state directory that is a symlink (`~/.config/kordlet/worker-state` -> elsewhere) is followed
    // by the granted paths' names as a real one is: the worktree below it stays readable, its secrets stay denied.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_state_directory_is_followed_to_the_granted_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let kordlet = home.join(".config/kordlet");
        let real_state = tmp.path().join("data/worker-state");
        std::fs::create_dir_all(real_state.join("worktrees/.warm/demo/cards/job-1-attempt-1/src")).unwrap();
        std::fs::create_dir_all(real_state.join("worktrees/.warm/demo/cards/job-2-attempt-1")).unwrap();
        std::fs::create_dir_all(real_state.join("cli-homes/claude")).unwrap();
        std::fs::create_dir_all(kordlet.join("keys")).unwrap();
        std::fs::write(kordlet.join("keys/release.key"), "secret").unwrap();
        std::os::unix::fs::symlink(&real_state, kordlet.join("worker-state")).unwrap();
        let state = kordlet.join("worker-state");
        let worktree = state.join("worktrees/.warm/demo/cards/job-1-attempt-1");
        let session = state.join("kit-sessions/job-1-attempt-1");
        let mut surface = ClaudeSurface::new(&worktree);
        surface.home = Some(home.clone());
        let receipt = surface.install(&kit(), &session);
        assert!(receipt.ok(), "{:?}", receipt.error);
        let rules = reads(&settings_of(&session));
        for own in [worktree.join("src/lib.rs"), session.join("kit/settings.json")] {
            let by: Vec<&String> = rules.iter().filter(|r| rule_may_cover(r, &home, &own)).collect();
            assert!(by.is_empty(), "{} is denied by {by:?}", own.display());
        }
        assert!(
            !rules.contains(&"Read(~/.config/kordlet/worker-state/**)".to_string()),
            "{rules:?}"
        );
        for secret in [
            kordlet.join("keys/release.key"),
            state.join("cli-homes/claude/.credentials.json"),
            state.join("worktrees/.warm/demo/cards/job-2-attempt-1/src/main.rs"),
        ] {
            assert!(
                rules.iter().any(|r| covers(r, &home, &secret)),
                "{} is readable",
                secret.display()
            );
        }
        surface.uninstall(&receipt);
    }

    // The name patterns match every name of letters, digits, `.`, `_` and `-` but the kept ones, with nothing but `*`,
    // `?` and positive bracket ranges.
    #[test]
    fn the_other_names_match_every_name_but_the_kept_ones() {
        let keep = vec!["job-1-attempt-1".to_string(), "job-1".to_string(), "kit".to_string()];
        let patterns = other_names(&keep).unwrap();
        assert!(patterns.iter().all(|p| !p.contains('!') && !p.contains('^')));
        let matched = |name: &str| {
            let name: Vec<char> = name.chars().collect();
            patterns
                .iter()
                .any(|p| segment_matches(&p.chars().collect::<Vec<_>>(), &name))
        };
        for kept in &keep {
            assert!(!matched(kept), "{kept}");
            assert!(!matched(&kept.to_uppercase()), "{kept} in another case");
        }
        let alphabet: Vec<char> = "ajot-1.Z_9k".chars().collect();
        let mut seed = 7u64;
        for _ in 0..5_000 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let len = 1 + (seed >> 33) as usize % 17;
            let name: String = (0..len)
                .map(|i| alphabet[((seed >> (i % 40)) as usize + i * 7) % alphabet.len()])
                .collect();
            let kept = keep.iter().any(|k| k.eq_ignore_ascii_case(&name));
            assert_eq!(matched(&name), !kept, "{name}");
        }
        for other in [
            "job-2-attempt-1",
            "job-1-attempt-10",
            "job-",
            "j",
            "kits",
            "ki",
            "x",
            ".warm",
        ] {
            assert!(matched(other), "{other}");
        }
        assert_eq!(other_names(&["a b".to_string()]), None, "a name outside the alphabet");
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
