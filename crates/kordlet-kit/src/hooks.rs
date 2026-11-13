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

/// A permission prompt from a CLI, as declared data (`ARCHITECTURE.md` 4.11, P8-08). Flag `RoutedPermissionPrompts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionAsk {
    /// Run a command.
    Command { argv: Vec<String> },
    /// Change these files.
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

fn inside(path: &str, roots: &[String]) -> bool {
    let p = path.replace('\\', "/");
    if !p.starts_with('/') || p.split('/').any(|seg| seg == "..") {
        return false;
    }
    roots.iter().any(|r| {
        let r = r.trim_end_matches('/');
        !r.is_empty() && (p == r || p.starts_with(&format!("{r}/")))
    })
}

/// Classifies a permission prompt against the envelope, by declared data only, never by the CLI's own mode.
pub fn classify_permission(ask: &PermissionAsk, env: &Envelope) -> PermissionAnswer {
    match ask {
        PermissionAsk::FileChange { paths } => {
            if !paths.is_empty() && paths.iter().all(|p| inside(p, &env.roots) && !is_credential_path(p)) {
                PermissionAnswer::Allow
            } else {
                PermissionAnswer::Decline(OUTSIDE_ENVELOPE.into())
            }
        }
        PermissionAsk::Command { argv } => {
            let safe = !argv.is_empty()
                && argv
                    .iter()
                    .all(|a| !a.is_empty() && !a.contains(['\0', '\n', ';', '|', '&', '`', '$', '>', '<']));
            let prefix = |p: &Vec<String>| !p.is_empty() && argv.len() >= p.len() && argv[..p.len()] == p[..];
            if !safe || argv.iter().any(|a| is_credential_path(a)) {
                return PermissionAnswer::Decline(OUTSIDE_ENVELOPE.into());
            }
            if env.decisions.iter().any(prefix) {
                return PermissionAnswer::NeedsDecision(argv.join(" ").chars().take(200).collect());
            }
            if env.commands.iter().any(prefix) {
                PermissionAnswer::Allow
            } else {
                PermissionAnswer::Decline(OUTSIDE_ENVELOPE.into())
            }
        }
        PermissionAsk::Network { host } => {
            let h = host.to_ascii_lowercase();
            if env.hosts.iter().any(|x| x.to_ascii_lowercase() == h) {
                PermissionAnswer::Allow
            } else {
                PermissionAnswer::Decline(OUTSIDE_ENVELOPE.into())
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
        };
        let files = |p: &[&str]| PermissionAsk::FileChange {
            paths: p.iter().map(|s| s.to_string()).collect(),
        };
        let cmd = |a: &[&str]| PermissionAsk::Command {
            argv: a.iter().map(|s| s.to_string()).collect(),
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
}
