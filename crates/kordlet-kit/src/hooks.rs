//! Kit hooks (`ARCHITECTURE.md` 7.2, P7-01). A frozen safety surface (F7, `ARCHITECTURE.md` 7.3).
//!
//! Two layers of hooks act on a session. The **frozen layer** is compiled in ([`frozen`]): deny writes outside the
//! workspace, deny reads of credential locations, deny tool classes the step's tier does not allow, and refuse to
//! finish an implement step whose trusted area check collected zero tests. The **kit layer** is `hooks/hooks.toml`
//! in each kit layer: an array of `[[hooks]]` tables, each with an `id`, an `event`, an optional `matcher` and exactly
//! one of four actions:
//!
//! - `inject_text`: add bounded text ([`INJECT_MAX`] characters) at the event;
//! - `run_kit_script`: run an L0 script (`scripts/<name>`), time-bounded ([`SCRIPT_TIMEOUT_MAX_S`]), read-only unless
//!   the hook says `writes = true`; accepted in L0 only;
//! - `ask_continue`: prevent the session from stopping once, with a reason;
//! - `deny`: refuse the matched tool call, with a reason.
//!
//! There is no `allow`. Hooks of all layers are unioned by id. A `deny` is never replaced, not even by another deny
//! (a narrower matcher would widen it): the first deny of an id, from the least specific layer, stands. A hook of the
//! builtin layer (L0) is never replaced either. Otherwise the most specific layer's definition wins. The effective policy is the conjunction of the frozen
//! layer and the kit layer, so a kit hook can only narrow what a session may do.

use std::collections::BTreeMap;

use crate::format::Layer;

/// The longest text an `inject_text` hook adds.
pub const INJECT_MAX: usize = 2_000;
/// The longest a `run_kit_script` hook runs, in seconds.
pub const SCRIPT_TIMEOUT_MAX_S: u64 = 60;
/// The longest reason an `ask_continue` or `deny` hook gives.
pub const REASON_MAX: usize = 500;

/// When a hook acts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HookEvent {
    /// Before a tool call; the matcher names the tool class.
    PreTool,
    /// After a tool call.
    PostTool,
    /// When the session is about to stop.
    Stop,
    /// When the session starts.
    SessionStart,
}

impl HookEvent {
    pub const ALL: [HookEvent; 4] = [
        HookEvent::PreTool,
        HookEvent::PostTool,
        HookEvent::Stop,
        HookEvent::SessionStart,
    ];

    /// The spelling in `hooks.toml`.
    pub fn as_str(self) -> &'static str {
        match self {
            HookEvent::PreTool => "pre_tool",
            HookEvent::PostTool => "post_tool",
            HookEvent::Stop => "stop",
            HookEvent::SessionStart => "session_start",
        }
    }

    pub fn parse(text: &str) -> Option<HookEvent> {
        HookEvent::ALL.into_iter().find(|e| e.as_str() == text)
    }
}

/// What a hook does. There is no `allow`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookAction {
    InjectText {
        text: String,
    },
    RunKitScript {
        script: String,
        timeout_s: u64,
        writes: bool,
    },
    AskContinue {
        reason: String,
    },
    Deny {
        reason: String,
    },
}

impl HookAction {
    /// The spelling in `hooks.toml`.
    pub fn name(&self) -> &'static str {
        match self {
            HookAction::InjectText { .. } => "inject_text",
            HookAction::RunKitScript { .. } => "run_kit_script",
            HookAction::AskContinue { .. } => "ask_continue",
            HookAction::Deny { .. } => "deny",
        }
    }

    pub fn is_deny(&self) -> bool {
        matches!(self, HookAction::Deny { .. })
    }
}

/// One kit hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hook {
    pub id: String,
    pub event: HookEvent,
    /// The tool class a tool event matches (`read`, `edit`, `run`, `search`, `web`, or `*`); `None` matches all.
    pub matcher: Option<String>,
    pub action: HookAction,
    /// The layer that defined it.
    pub layer: Layer,
}

/// The tool classes a matcher may name.
pub const TOOL_CLASSES: &[&str] = &["*", "read", "edit", "run", "search", "web", "subagent"];

/// Why a hooks file was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HookError {
    #[error("hooks.toml does not parse or holds more than a hooks array")]
    Syntax,
    #[error("hook {0}: {1}")]
    Hook(usize, &'static str),
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    #[serde(default)]
    hooks: Vec<RawHook>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHook {
    id: String,
    event: String,
    #[serde(default)]
    matcher: Option<String>,
    action: String,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    script: Option<String>,
    #[serde(default)]
    timeout_s: Option<u64>,
    #[serde(default)]
    writes: Option<bool>,
    #[serde(default)]
    reason: Option<String>,
}

fn id_ok(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Parses one layer's `hooks/hooks.toml`. A hook outside the four actions, a `run_kit_script` hook above L0, an
/// unknown event or matcher, or text over its bound is refused: the file is all or nothing.
pub fn parse(text: &str, layer: Layer) -> Result<Vec<Hook>, HookError> {
    let raw: RawFile = toml::from_str(text).map_err(|_| HookError::Syntax)?;
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for (i, h) in raw.hooks.into_iter().enumerate() {
        if !id_ok(&h.id) || !seen.insert(h.id.clone()) {
            return Err(HookError::Hook(
                i,
                "needs a unique id of letters, digits, '-', '_' or '.'",
            ));
        }
        let event = HookEvent::parse(&h.event).ok_or(HookError::Hook(i, "unknown event"))?;
        if let Some(m) = &h.matcher
            && !TOOL_CLASSES.contains(&m.as_str())
        {
            return Err(HookError::Hook(i, "unknown matcher"));
        }
        if h.matcher.is_some() && !matches!(event, HookEvent::PreTool | HookEvent::PostTool) {
            return Err(HookError::Hook(i, "only a tool event takes a matcher"));
        }
        let bounded = |t: Option<String>, max: usize| -> Result<String, HookError> {
            let t = t.unwrap_or_default();
            if t.trim().is_empty() || t.chars().count() > max {
                return Err(HookError::Hook(i, "text or reason is empty or over its bound"));
            }
            Ok(t)
        };
        let action = match h.action.as_str() {
            "inject_text" => HookAction::InjectText {
                text: bounded(h.text, INJECT_MAX)?,
            },
            "run_kit_script" => {
                if layer != Layer::L0 {
                    return Err(HookError::Hook(i, "run_kit_script is accepted in L0 only"));
                }
                let script = h.script.unwrap_or_default();
                if !script.starts_with("scripts/") || script.contains("..") {
                    return Err(HookError::Hook(i, "run_kit_script names a scripts/ file of the kit"));
                }
                let timeout_s = h.timeout_s.unwrap_or(10);
                if timeout_s == 0 || timeout_s > SCRIPT_TIMEOUT_MAX_S {
                    return Err(HookError::Hook(i, "timeout_s is between 1 and 60"));
                }
                HookAction::RunKitScript {
                    script,
                    timeout_s,
                    writes: h.writes.unwrap_or(false),
                }
            }
            "ask_continue" => {
                if event != HookEvent::Stop {
                    return Err(HookError::Hook(i, "ask_continue acts on the stop event"));
                }
                HookAction::AskContinue {
                    reason: bounded(h.reason, REASON_MAX)?,
                }
            }
            "deny" => {
                if event != HookEvent::PreTool {
                    return Err(HookError::Hook(i, "deny acts before a tool call"));
                }
                HookAction::Deny {
                    reason: bounded(h.reason, REASON_MAX)?,
                }
            }
            _ => {
                return Err(HookError::Hook(
                    i,
                    "an action outside inject_text, run_kit_script, ask_continue, deny",
                ));
            }
        };
        out.push(Hook {
            id: h.id,
            event,
            matcher: h.matcher,
            action,
            layer,
        });
    }
    Ok(out)
}

/// The hooks of every layer, least specific first, unioned by id: a kept `deny` or a kept L0 hook is never replaced,
/// a later `deny` replaces anything else, and otherwise the most specific layer's definition is kept. Sorted by id.
pub fn union(layers: &[Vec<Hook>]) -> Vec<Hook> {
    let mut by_id: BTreeMap<String, Hook> = BTreeMap::new();
    let mut ordered: Vec<&Hook> = layers.iter().flatten().collect();
    ordered.sort_by_key(|h| h.layer);
    for h in ordered {
        match by_id.get(&h.id) {
            Some(kept) if kept.action.is_deny() || kept.layer == Layer::L0 => {}
            _ => {
                by_id.insert(h.id.clone(), h.clone());
            }
        }
    }
    by_id.into_values().collect()
}

/// A rule of the frozen hook layer, compiled into the worker. The kit cannot remove or change one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrozenRule {
    /// Deny a write whose path resolves outside the workspace.
    WriteOutsideWorkspace,
    /// Deny a read of a credential location.
    CredentialRead,
    /// Deny a tool class the step's tier does not allow.
    TierToolClass,
    /// Refuse to finish an implement step whose trusted area check collected zero tests.
    ZeroTestFinish,
}

/// The frozen hook layer.
pub fn frozen() -> [FrozenRule; 4] {
    [
        FrozenRule::WriteOutsideWorkspace,
        FrozenRule::CredentialRead,
        FrozenRule::TierToolClass,
        FrozenRule::ZeroTestFinish,
    ]
}

/// Credential locations a session never reads, as path fragments relative to a home directory.
pub const CREDENTIAL_PATHS: &[&str] = &[
    ".ssh/",
    ".aws/",
    ".gnupg/",
    ".config/gh/",
    ".netrc",
    ".git-credentials",
    ".docker/config.json",
    ".kube/config",
    ".codex/auth.json",
    ".claude/.credentials.json",
    ".config/kordlet/",
];

/// Whether a path (absolute, `~/`-relative or home-relative) names a credential location. Matched by whole path
/// segments and without regard to case (macOS and Windows file systems ignore it).
pub fn is_credential_path(path: &str) -> bool {
    let p = path.replace('\\', "/").to_lowercase();
    let segs: Vec<&str> = p.split('/').filter(|s| !s.is_empty() && *s != "~").collect();
    CREDENTIAL_PATHS.iter().any(|c| {
        let want: Vec<String> = c
            .trim_end_matches('/')
            .to_lowercase()
            .split('/')
            .map(str::to_string)
            .collect();
        let dir = c.ends_with('/');
        segs.windows(want.len())
            .enumerate()
            .any(|(i, w)| w.iter().zip(&want).all(|(a, b)| a == b) && (dir || i + want.len() == segs.len()))
    })
}

/// [`is_credential_path`] for a path a session names inside its envelope. `roots[0]` is the session's own working
/// directory (`kordlet_exec::registry::session_envelope` puts it first): a path inside it (absolute, lexically or as
/// resolved) is judged by its part below it alone, so a workspace that itself lies below a credential directory (a
/// worker whose state directory is `~/.config/kordlet/worker-state`) does not make its own files credentials, while a
/// credential location inside the workspace still is one. Every other root (an owner-configured cache) is no such
/// exemption: a path there is judged whole. The path is judged both as written and as resolved, so a link inside the
/// workspace that leads into a credential directory names that credential. An option's value (`--flag=<path>`) is
/// judged as the path it names. Any other path is judged whole.
pub fn is_credential_path_within(path: &str, roots: &[String]) -> bool {
    let value = match path.split_once('=') {
        Some((name, value)) if name.starts_with('-') => value,
        _ => path,
    };
    let p = value.replace('\\', "/");
    if !p.starts_with('/') || p.split('/').any(|seg| seg == "..") {
        return is_credential_path(value);
    }
    let real = resolved(&p);
    // The part of `candidate` below the working directory (as written or as resolved), or the whole of it.
    let own = roots.first().map(|r| {
        let lexical = r.replace('\\', "/").trim_end_matches('/').to_string();
        let canon = resolved(&lexical);
        [lexical, canon]
    });
    let judged = |candidate: &str| -> bool {
        if let Some(bases) = &own {
            for base in bases {
                if !base.is_empty() && (candidate == base || candidate.starts_with(&format!("{base}/"))) {
                    return is_credential_path(&candidate[base.len()..]);
                }
            }
        }
        is_credential_path(candidate)
    };
    judged(&p) || judged(&real)
}

/// A permission prompt from a CLI, as declared data (`ARCHITECTURE.md` 4.11, P8-08). Flag `RoutedPermissionPrompts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionAsk {
    /// Run a command, as argv, in this working directory (absolute; `None` when the CLI did not say).
    Command { argv: Vec<String>, cwd: Option<String> },
    /// Change these files (every path the change names, a rename's destination included).
    FileChange { paths: Vec<String> },
    /// Reach this host.
    Network { host: String },
}

/// The session's envelope: what policy answers at once.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Envelope {
    /// The workspace and its caches (absolute paths).
    pub roots: Vec<String>,
    /// Command prefixes the project profile allows.
    pub commands: Vec<Vec<String>>,
    /// Command prefixes the profile marks as needing a decision.
    pub decisions: Vec<Vec<String>>,
    /// Hosts on the phase's egress list.
    pub hosts: Vec<String>,
    /// Exact commands the owner approved for this session (an accepted permission approval): allowed although a
    /// decision class names them, and only exactly, never as a prefix.
    pub granted: Vec<Vec<String>>,
}

/// How a permission prompt is answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionAnswer {
    /// Inside the envelope: allowed by policy at once, and journaled.
    Allow,
    /// Outside it: declined, with a message telling the agent what to do instead.
    Decline(String),
    /// A class the profile marks as needing a decision: an approval record.
    NeedsDecision(String),
}

/// The structured message of a decline.
pub const OUTSIDE_ENVELOPE: &str = "Outside this session's envelope. Request a typed effect (effect.request) instead; the custody process acts outside the workspace, never the session's shell.";

/// Options that point a tool at other configuration, another tree or another program. An allowed prefix followed by
/// one of them is declined: the prefix no longer says what runs or where.
pub const REDIRECTING_OPTIONS: &[&str] = &[
    "-c",
    "-C",
    "-e",
    "-o",
    "--config",
    "--manifest-path",
    "--target-dir",
    "--git-dir",
    "--work-tree",
    "--exec",
    "--exec-path",
    "--upload-pack",
    "--receive-pack",
    "--eval",
    "--rcfile",
    "--init-file",
    "--prefix",
    "--registry",
    "--index-url",
    "--extra-index-url",
];

/// A path with every symlink in its longest existing ancestor resolved; the missing rest is appended as written (a
/// new file). Lexical when nothing of it exists.
fn resolved(path: &str) -> String {
    let p = std::path::Path::new(path);
    let mut existing = p;
    let mut rest: Vec<&std::ffi::OsStr> = Vec::new();
    loop {
        if let Ok(real) = existing.canonicalize() {
            let mut out = real;
            for seg in rest.iter().rev() {
                out.push(seg);
            }
            return out.to_string_lossy().replace('\\', "/");
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name);
                existing = parent;
            }
            _ => return path.replace('\\', "/"),
        }
    }
}

fn inside(path: &str, roots: &[String]) -> bool {
    let p = path.replace('\\', "/");
    if !p.starts_with('/') || p.split('/').any(|seg| seg == "..") {
        return false;
    }
    let real = resolved(&p);
    roots.iter().any(|r| {
        let lexical = r.trim_end_matches('/').to_string();
        let canon = resolved(&lexical);
        [lexical, canon]
            .iter()
            .any(|r| !r.is_empty() && (real == *r || real.starts_with(&format!("{r}/"))))
    })
}

/// Characters a command argument may hold: nothing a shell, a glob or a terminal would read as more than a word.
fn plain_arg(a: &str) -> bool {
    !a.is_empty()
        && a.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ',' | ':' | '=' | '+' | '@' | '%')
        })
}

/// A tail argument (after an allowed prefix) that keeps the command inside the envelope: no redirecting option, no
/// `..`, and any absolute path (bare or as an option's value) inside the roots.
fn tail_arg_ok(a: &str, roots: &[String]) -> bool {
    let (name, value) = match a.split_once('=') {
        Some((n, v)) if n.starts_with('-') => (n, v),
        _ => (a, a),
    };
    // A short option takes its value attached as well: `-Cdir`, `-cname=value`.
    let attached = |o: &&str| o.len() == 2 && !a.starts_with("--") && a.starts_with(*o);
    if REDIRECTING_OPTIONS.contains(&name) || REDIRECTING_OPTIONS.iter().any(attached) {
        return false;
    }
    if value.split('/').any(|seg| seg == "..") {
        return false;
    }
    !value.starts_with('/') || inside(value, roots)
}

/// Whether `decision` names this command: its program, then its words in order among the arguments that are not
/// options (`git -C . push` and `git -c x=y push` are still a push). Over-matching only asks for a decision.
pub fn names_decision(decision: &[String], argv: &[String]) -> bool {
    let Some((prog, words)) = decision.split_first() else {
        return false;
    };
    if argv.first() != Some(prog) {
        return false;
    }
    let mut want = words.iter().peekable();
    for a in argv.iter().skip(1).filter(|a| !a.starts_with('-')) {
        if want.peek() == Some(&a) {
            want.next();
        }
    }
    want.peek().is_none()
}

/// Classifies a permission prompt against the envelope, by declared data only, never by the CLI's own mode.
///
/// A command is allowed only when it runs in a working directory inside the roots, every argument is a plain word,
/// it starts with an allowed prefix, and what follows that prefix redirects nothing (see [`tail_arg_ok`]).
pub fn classify_permission(ask: &PermissionAsk, env: &Envelope) -> PermissionAnswer {
    let decline = || PermissionAnswer::Decline(OUTSIDE_ENVELOPE.into());
    match ask {
        PermissionAsk::FileChange { paths } => {
            if !paths.is_empty()
                && paths
                    .iter()
                    .all(|p| inside(p, &env.roots) && !is_credential_path_within(p, &env.roots))
            {
                PermissionAnswer::Allow
            } else {
                decline()
            }
        }
        PermissionAsk::Command { argv, cwd } => {
            if argv.is_empty()
                || !argv.iter().all(|a| plain_arg(a))
                || argv.iter().any(|a| is_credential_path_within(a, &env.roots))
            {
                return decline();
            }
            let in_roots = cwd.as_deref().is_some_and(|c| inside(c, &env.roots));
            // An approved command, exactly as approved, in the session's directory.
            if in_roots && env.granted.iter().any(|g| g == argv) {
                return PermissionAnswer::Allow;
            }
            if env.decisions.iter().any(|d| names_decision(d, argv)) {
                return PermissionAnswer::NeedsDecision(argv.join(" ").chars().take(200).collect());
            }
            if !in_roots {
                return decline();
            }
            let allowed = env.commands.iter().any(|p| {
                !p.is_empty()
                    && argv.len() >= p.len()
                    && argv[..p.len()] == p[..]
                    && argv[p.len()..].iter().all(|a| tail_arg_ok(a, &env.roots))
            });
            if allowed { PermissionAnswer::Allow } else { decline() }
        }
        PermissionAsk::Network { host } => {
            let h = host.to_ascii_lowercase();
            if env.hosts.iter().any(|x| x.to_ascii_lowercase() == h) {
                PermissionAnswer::Allow
            } else {
                decline()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exactly_four_actions_and_no_allow() {
        let ok = r#"
[[hooks]]
id = "remind-tests"
event = "stop"
action = "ask_continue"
reason = "Run the tests before stopping."

[[hooks]]
id = "no-web"
event = "pre_tool"
matcher = "web"
action = "deny"
reason = "This project works offline."

[[hooks]]
id = "style"
event = "session_start"
action = "inject_text"
text = "Prefer small commits."
"#;
        let hooks = parse(ok, Layer::L3).unwrap();
        assert_eq!(hooks.len(), 3);
        for bad in [
            "[[hooks]]\nid = \"a\"\nevent = \"pre_tool\"\naction = \"allow\"\n",
            "[[hooks]]\nid = \"a\"\nevent = \"pre_tool\"\naction = \"run_kit_script\"\nscript = \"scripts/x.sh\"\n",
            "[[hooks]]\nid = \"a\"\nevent = \"later\"\naction = \"deny\"\nreason = \"r\"\n",
            "[[hooks]]\nid = \"a\"\nevent = \"pre_tool\"\nmatcher = \"everything\"\naction = \"deny\"\nreason = \"r\"\n",
            "[[hooks]]\nid = \"a\"\nevent = \"stop\"\naction = \"deny\"\nreason = \"r\"\n",
            "other = 1\n",
        ] {
            assert!(parse(bad, Layer::L3).is_err(), "{bad}");
        }
        let long = format!(
            "[[hooks]]\nid = \"a\"\nevent = \"session_start\"\naction = \"inject_text\"\ntext = \"{}\"\n",
            "x".repeat(INJECT_MAX + 1)
        );
        assert!(parse(&long, Layer::L1).is_err(), "inject_text is bounded");
        let script = "[[hooks]]\nid = \"fmt\"\nevent = \"post_tool\"\nmatcher = \"edit\"\naction = \"run_kit_script\"\nscript = \"scripts/fmt.sh\"\n";
        assert!(parse(script, Layer::L0).is_ok(), "L0 may run its own script");
    }

    #[test]
    fn union_keeps_a_deny_from_any_layer_and_otherwise_the_most_specific() {
        let deny = |id: &str, layer| Hook {
            id: id.into(),
            event: HookEvent::PreTool,
            matcher: Some("web".into()),
            action: HookAction::Deny { reason: "no".into() },
            layer,
        };
        let inject = |id: &str, layer, text: &str| Hook {
            id: id.into(),
            event: HookEvent::SessionStart,
            matcher: None,
            action: HookAction::InjectText { text: text.into() },
            layer,
        };
        let merged = union(&[
            vec![deny("web", Layer::L1), inject("style", Layer::L1, "global")],
            vec![
                inject("web", Layer::L3, "undo the deny"),
                inject("style", Layer::L3, "project"),
            ],
        ]);
        assert!(
            merged.iter().any(|h| h.id == "web" && h.action.is_deny()),
            "a deny is never replaced"
        );
        // Not even by a narrower deny.
        let mut narrow = deny("web", Layer::L3);
        narrow.matcher = Some("subagent".into());
        let wide = Hook {
            matcher: Some("*".into()),
            ..deny("web", Layer::L1)
        };
        let kept = union(&[vec![wide], vec![narrow]]);
        assert_eq!(kept[0].matcher.as_deref(), Some("*"));
        let style = merged.iter().find(|h| h.id == "style").unwrap();
        assert_eq!(style.action, HookAction::InjectText { text: "project".into() });
    }

    #[test]
    fn permission_prompts_are_answered_by_the_envelope_not_the_cli() {
        let env = Envelope {
            roots: vec!["/work/card-1".into(), "/cache/deps".into()],
            commands: vec![vec!["cargo".into(), "test".into()]],
            decisions: vec![vec!["git".into(), "push".into()]],
            hosts: vec!["api.example.com".into()],
            granted: vec![],
        };
        let files = |p: &[&str]| PermissionAsk::FileChange {
            paths: p.iter().map(|s| s.to_string()).collect(),
        };
        let cmd = |a: &[&str]| PermissionAsk::Command {
            argv: a.iter().map(|s| s.to_string()).collect(),
            cwd: Some("/work/card-1".into()),
        };
        let started = std::time::Instant::now();
        assert_eq!(
            classify_permission(&files(&["/work/card-1/src/a.rs"]), &env),
            PermissionAnswer::Allow
        );
        assert!(
            started.elapsed() < std::time::Duration::from_millis(100),
            "answered at once"
        );
        for outside in [
            &["/etc/hosts"][..],
            &["/work/card-1/../other/x"],
            &["/work/card-10/x"],
            &["/work/card-1/.ssh/id"],
        ] {
            assert!(
                matches!(classify_permission(&files(outside), &env), PermissionAnswer::Decline(_)),
                "{outside:?}"
            );
        }
        assert_eq!(
            classify_permission(&cmd(&["cargo", "test", "--lib"]), &env),
            PermissionAnswer::Allow
        );
        assert!(matches!(
            classify_permission(&cmd(&["git", "push", "origin"]), &env),
            PermissionAnswer::NeedsDecision(_)
        ));
        assert!(matches!(
            classify_permission(&cmd(&["curl", "x"]), &env),
            PermissionAnswer::Decline(_)
        ));
        assert!(matches!(
            classify_permission(&cmd(&["cargo", "test;rm"]), &env),
            PermissionAnswer::Decline(_)
        ));
        // Anything after the allowed prefix that points elsewhere, and a shell word that is more than a word.
        for outside in [
            &["cargo", "test", "--target-dir", "/other"][..],
            &["cargo", "test", "--target-dir=/other"],
            &["cargo", "test", "--manifest-path", "x/Cargo.toml"],
            &["cargo", "test", "-Zunstable", "../x"],
            &["cargo", "test", "/etc/passwd"],
            &["cargo", "test", "x\nrm"],
            &["cargo", "test", "~/x"],
            &["cargo", "test", "*"],
            &["cargo", "test", "it's"],
            &["cargo", "test", "a\rb"],
        ] {
            assert!(
                matches!(classify_permission(&cmd(outside), &env), PermissionAnswer::Decline(_)),
                "{outside:?}"
            );
        }
        assert_eq!(
            classify_permission(&cmd(&["cargo", "test", "--test=/work/card-1/tests/a.rs"]), &env),
            PermissionAnswer::Allow,
            "a path inside the roots is fine"
        );
        let elsewhere = |cwd: Option<&str>| PermissionAsk::Command {
            argv: vec!["cargo".into(), "test".into()],
            cwd: cwd.map(str::to_string),
        };
        for cwd in [None, Some("/"), Some("/work/card-10")] {
            assert!(
                matches!(classify_permission(&elsewhere(cwd), &env), PermissionAnswer::Decline(_)),
                "{cwd:?}"
            );
        }
        // An approved command is allowed exactly, and only that command.
        let granted = Envelope {
            granted: vec![vec!["git".into(), "push".into(), "origin".into(), "main".into()]],
            ..env.clone()
        };
        assert_eq!(
            classify_permission(&cmd(&["git", "push", "origin", "main"]), &granted),
            PermissionAnswer::Allow
        );
        assert!(matches!(
            classify_permission(&cmd(&["git", "push", "origin", "main", "--force"]), &granted),
            PermissionAnswer::NeedsDecision(_)
        ));
        // Options before the decision's words do not hide it.
        for push in [
            &["git", "-C", ".", "push", "origin"][..],
            &["git", "-c", "core.sshCommand=x", "push"],
        ] {
            assert!(
                matches!(
                    classify_permission(&cmd(push), &env),
                    PermissionAnswer::NeedsDecision(_)
                ),
                "{push:?}"
            );
        }
        assert_eq!(
            classify_permission(
                &PermissionAsk::Network {
                    host: "API.example.com".into()
                },
                &env
            ),
            PermissionAnswer::Allow
        );
        assert!(matches!(
            classify_permission(
                &PermissionAsk::Network {
                    host: "evil.example".into()
                },
                &env
            ),
            PermissionAnswer::Decline(_)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_inside_the_workspace_that_points_outside_it_is_outside() {
        let base = std::env::temp_dir().join(format!("kordlet-env-{}", std::process::id()));
        let work = base.join("work");
        let other = base.join("other");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::os::unix::fs::symlink(&other, work.join("link")).unwrap();
        let env = Envelope {
            roots: vec![work.to_string_lossy().into_owned()],
            ..Envelope::default()
        };
        let files = |p: std::path::PathBuf| PermissionAsk::FileChange {
            paths: vec![p.to_string_lossy().into_owned()],
        };
        assert_eq!(
            classify_permission(&files(work.join("src/new.rs")), &env),
            PermissionAnswer::Allow,
            "a file not created yet"
        );
        assert!(matches!(
            classify_permission(&files(work.join("link/x")), &env),
            PermissionAnswer::Decline(_)
        ));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn credential_locations_are_recognised() {
        for p in [
            "/home/user/.ssh/id_ed25519",
            "~/.aws/credentials",
            ".netrc",
            "/Users/example/.codex/auth.json",
        ] {
            assert!(is_credential_path(p), "{p}");
        }
        assert!(!is_credential_path("src/ssh_client.rs"));
        assert!(is_credential_path("/Users/example/.SSH/id_rsa"), "case is ignored");
        assert!(!is_credential_path("/home/user/.netrcfoo"), "whole segments only");
        assert_eq!(frozen().len(), 4);
    }

    // A worker whose state directory is `~/.config/kordlet/worker-state`: the session's own worktree lies below the
    // frozen `.config/kordlet/`, and its files are still the session's to change and name; a credential location
    // inside the worktree, and the worker's own files beside it, still are credentials.
    #[test]
    fn a_workspace_below_a_credential_directory_is_judged_by_its_own_part() {
        let root = "/home/user/.config/kordlet/worker-state/worktrees/.warm/demo/cards/job-1-attempt-1";
        let env = Envelope {
            roots: vec![root.into()],
            commands: vec![vec!["cargo".into(), "test".into()]],
            decisions: vec![],
            hosts: vec![],
            granted: vec![],
        };
        let roots = env.roots.clone();
        assert!(!is_credential_path_within(&format!("{root}/src/lib.rs"), &roots));
        assert!(!is_credential_path_within(&format!("--path={root}/Cargo.toml"), &roots));
        assert!(is_credential_path_within(&format!("{root}/.ssh/id_ed25519"), &roots));
        assert!(is_credential_path_within(
            "/home/user/.config/kordlet/keys/release.key",
            &roots
        ));
        assert!(is_credential_path_within(
            "/home/user/.config/kordlet/worker.toml",
            &roots
        ));
        let change = PermissionAsk::FileChange {
            paths: vec![format!("{root}/src/lib.rs")],
        };
        assert_eq!(classify_permission(&change, &env), PermissionAnswer::Allow);
        let test = PermissionAsk::Command {
            argv: vec!["cargo".into(), "test".into(), format!("{root}/tests/smoke.rs")],
            cwd: Some(root.into()),
        };
        assert_eq!(classify_permission(&test, &env), PermissionAnswer::Allow);
        let keys = PermissionAsk::Command {
            argv: vec!["cargo".into(), "test".into(), "/home/user/.config/kordlet/keys".into()],
            cwd: Some(root.into()),
        };
        assert!(matches!(classify_permission(&keys, &env), PermissionAnswer::Decline(_)));
    }

    // DENY-SCOPE-02: a link inside the workspace that leads into a credential directory names that credential, by
    // where it leads; an owner-configured root (a cache) below a credential directory exempts nothing below it; only
    // the session's own working directory (the envelope's first root) is judged by its own part.
    #[cfg(unix)]
    #[test]
    fn a_link_into_a_credential_directory_or_an_extra_root_below_one_exempts_nothing() {
        let base = std::env::temp_dir().join(format!("kordlet-cred-{}", std::process::id()));
        let kordlet = base.join("home/.config/kordlet");
        let work = kordlet.join("worker-state/worktrees/.warm/demo/cards/job-1-attempt-1");
        let cache = kordlet.join("worker-state/dependency-cache");
        std::fs::create_dir_all(work.join("src")).unwrap();
        std::fs::create_dir_all(kordlet.join("keys")).unwrap();
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(kordlet.join("keys/release.key"), "secret").unwrap();
        std::os::unix::fs::symlink(kordlet.join("keys"), work.join("link")).unwrap();
        let s = |p: std::path::PathBuf| p.to_string_lossy().into_owned();
        let roots = vec![s(work.clone()), s(cache.clone())];
        assert!(!is_credential_path_within(&s(work.join("src/lib.rs")), &roots));
        assert!(
            is_credential_path_within(&s(work.join("link/release.key")), &roots),
            "a link into the keys"
        );
        assert!(is_credential_path_within(
            &format!("--key={}", s(work.join("link/release.key"))),
            &roots
        ));
        assert!(
            is_credential_path_within(&s(cache.join("npm/token")), &roots),
            "an extra root below a credential directory"
        );
        assert!(
            is_credential_path_within(&s(kordlet.join("worker.toml")), &roots),
            "beside the workspace"
        );
        let env = Envelope {
            roots: roots.clone(),
            commands: vec![vec!["cat".into()]],
            ..Envelope::default()
        };
        let cat = |path: std::path::PathBuf| PermissionAsk::Command {
            argv: vec!["cat".into(), s(path)],
            cwd: Some(s(work.clone())),
        };
        assert_eq!(
            classify_permission(&cat(work.join("src/lib.rs")), &env),
            PermissionAnswer::Allow
        );
        assert!(matches!(
            classify_permission(&cat(work.join("link/release.key")), &env),
            PermissionAnswer::Decline(_)
        ));
        let _ = std::fs::remove_dir_all(&base);
    }
}
