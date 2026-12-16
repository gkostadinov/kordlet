//! Capability probes: what an installed CLI can really do, found without spending a token.
//!
//! A probe reads `--help` or a features listing, never calls a model, and fails closed: a binary that cannot be
//! found or run, a listing that does not name a required flag, an output that is cut off: each means "unsupported",
//! never "probably fine". Port of `swarmhub/adapters.py:113-248` (binary resolution, the evidence and brainstorm
//! isolation probes, the session label, transport choice). The flags themselves are data of the provider's
//! [`CliSpec`], so a new CLI is a spec and not a code change.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use kordlet_proc::run::CollectSink;
use kordlet_proc::{BoundedCommand, CancelToken, run};

use crate::registry::{CliSpec, ExecutorConfig, KnownPath, NativeProbe};

/// The most of a probe's output that is read (`adapters._help_text`).
pub const PROBE_OUTPUT_CHARS: usize = 60_000;
/// The time a probe may take.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// The most characters of a session label (`adapters.session_label`).
pub const LABEL_CHARS: usize = 80;

/// Why a probe says "unsupported".
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProbeFailure {
    #[error("{0} executable unavailable; configure its binary path")]
    BinaryMissing(String),
    #[error("Installed harness does not support {0}")]
    Unsupported(&'static str),
    #[error("Installed harness lacks required {what}: {missing}")]
    Missing { what: &'static str, missing: String },
}

/// The system a binary is looked up in: injected so a probe is testable without the real `PATH` and home.
#[derive(Debug, Clone)]
pub struct Env {
    /// The value of `PATH`.
    pub path: std::ffi::OsString,
    pub home: Option<PathBuf>,
    /// `macos`, `linux` or `windows`.
    pub os: &'static str,
}

impl Env {
    /// The running system.
    pub fn current() -> Env {
        Env {
            path: std::env::var_os("PATH").unwrap_or_default(),
            home: std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(PathBuf::from),
            os: std::env::consts::OS,
        }
    }
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// `shutil.which`: a name with a separator is checked as it is, a bare name is searched on `PATH`. On Windows only
/// native executables are found (`.exe`, `.com`); a `.cmd` or `.bat` shim is never one.
pub fn which(name: &str, env: &Env) -> Option<PathBuf> {
    let candidates = |base: PathBuf| -> Vec<PathBuf> {
        if env.os == "windows" && base.extension().is_none() {
            vec![base.with_extension("exe"), base.with_extension("com")]
        } else {
            vec![base]
        }
    };
    if name.contains('/') || name.contains('\\') {
        return candidates(PathBuf::from(name)).into_iter().find(|p| is_executable(p));
    }
    std::env::split_paths(&env.path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .flat_map(|dir| candidates(dir.join(name)))
        .find(|p| is_executable(p))
}

fn known(paths: &[KnownPath], env: &Env) -> Vec<PathBuf> {
    paths
        .iter()
        .filter(|p| p.os.is_empty() || p.os == env.os)
        .filter_map(|p| {
            if p.home_relative {
                env.home.as_ref().map(|h| h.join(&p.path))
            } else {
                Some(PathBuf::from(&p.path))
            }
        })
        .collect()
}

/// Set by test harnesses: [`resolve_binary`] accepts only a configured absolute path to an executable, with no
/// preferred install location and no `PATH` lookup.
pub const STRICT_BINARY_ENV: &str = "KORDLET_STRICT_CLI_BINARY";

/// The executable of a CLI (`adapters.resolve_binary`): a configured name or path; else a preferred install
/// location of the spec; else the CLI's own name on `PATH`. When the configured one has moved, the name on `PATH`
/// and then the known install locations are tried, so an update or a new installer does not strand an enrollment.
pub fn resolve_binary(cli: &CliSpec, configured: Option<&str>, env: &Env) -> Result<PathBuf, ProbeFailure> {
    let configured = configured.filter(|c| !c.is_empty());
    // Test harnesses set this so a missing fake fails the test instead of finding the developer's real CLI through a
    // preferred install location or `PATH`.
    if std::env::var_os(STRICT_BINARY_ENV).is_some() {
        return configured
            .map(PathBuf::from)
            .filter(|p| p.is_absolute() && is_executable(p))
            .ok_or_else(|| ProbeFailure::BinaryMissing(cli.harness.clone()));
    }
    let mut chosen: Option<String> = configured.map(str::to_string);
    if chosen.is_none()
        && let Some(preferred) = known(&cli.preferred_paths, env).into_iter().find(|p| is_executable(p))
    {
        chosen = Some(preferred.to_string_lossy().into_owned());
    }
    let wanted = chosen.clone().unwrap_or_else(|| cli.binary.clone());
    if let Some(found) = which(&wanted, env) {
        return Ok(found);
    }
    if chosen.is_some() {
        let fallback =
            which(&cli.binary, env).or_else(|| known(&cli.fallback_paths, env).into_iter().find(|p| is_executable(p)));
        if let Some(found) = fallback {
            return Ok(found);
        }
    }
    Err(ProbeFailure::BinaryMissing(cli.harness.clone()))
}

/// Runs a CLI with arguments and returns its standard output, or `None`.
pub trait ProbeRunner {
    /// The output of `<binary> <args>`, cut to [`PROBE_OUTPUT_CHARS`]; `None` when the command could not be run,
    /// timed out or exited non-zero. Never calls a model: callers pass only `--help` and listing commands.
    fn output(&self, binary: &Path, args: &[&str]) -> Option<String>;
}

/// The real runner: a bounded process, answers cached by binary, its modification time and arguments
/// (`adapters._help_text` is cached the same way), so an upgraded binary is probed again.
#[derive(Default)]
pub struct ProcRunner {
    cache: Mutex<HashMap<CacheKey, Option<String>>>,
}

type CacheKey = (PathBuf, Option<SystemTime>, Vec<String>);

impl ProbeRunner for ProcRunner {
    fn output(&self, binary: &Path, args: &[&str]) -> Option<String> {
        let modified = std::fs::metadata(binary).and_then(|m| m.modified()).ok();
        let key = (
            binary.to_path_buf(),
            modified,
            args.iter().map(|a| (*a).to_string()).collect::<Vec<_>>(),
        );
        if let Ok(cache) = self.cache.lock()
            && let Some(hit) = cache.get(&key)
        {
            return hit.clone();
        }
        let mut argv: Vec<std::ffi::OsString> = vec![binary.as_os_str().to_owned()];
        argv.extend(args.iter().map(|a| OsStr::new(a).to_owned()));
        let cwd = std::env::temp_dir();
        let cmd = BoundedCommand::new(argv, cwd, PROBE_TIMEOUT);
        let mut sink = CollectSink::default();
        let result = run(&cmd, &mut sink, &CancelToken::new());
        let answer = match result {
            Ok(r) if r.exit_code == Some(0) && !r.timed_out => {
                let text = String::from_utf8_lossy(&sink.stdout);
                Some(text.chars().take(PROBE_OUTPUT_CHARS).collect::<String>())
            }
            _ => None,
        };
        if let Ok(mut cache) = self.cache.lock() {
            cache.insert(key, answer.clone());
        }
        answer
    }
}

fn args_with_help<'a>(prefix: &'a [String], extra: &'a [&'a str]) -> Vec<&'a str> {
    prefix.iter().map(String::as_str).chain(extra.iter().copied()).collect()
}

/// What an isolation probe is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Isolation {
    /// A context-only answer: no tools, nothing saved.
    Evidence,
    /// Read-only brainstorming.
    Brainstorm,
}

/// Checks that the installed CLI can isolate `purpose`: its `--help` names every flag the spec requires and its
/// features listing, when the spec has one, names every feature (`adapters._evidence_capabilities`,
/// `_brainstorm_capabilities`). Any run that fails is "unsupported".
pub fn isolation(
    cli: &CliSpec,
    purpose: Isolation,
    binary: &Path,
    runner: &dyn ProbeRunner,
) -> Result<(), ProbeFailure> {
    let (flags, features, no_flags) = match purpose {
        Isolation::Evidence => (
            &cli.evidence_flags,
            &cli.evidence_features,
            ProbeFailure::Unsupported("context-only evidence isolation"),
        ),
        Isolation::Brainstorm => (
            &cli.brainstorm_flags,
            &cli.brainstorm_features,
            ProbeFailure::Unsupported("read-only brainstorming isolation"),
        ),
    };
    let help = runner
        .output(binary, &args_with_help(&cli.isolation_help_args, &["--help"]))
        .ok_or(no_flags.clone())?;
    if flags.iter().any(|f| !help.contains(f.as_str())) {
        return Err(no_flags);
    }
    if !cli.features_args.is_empty() {
        let args: Vec<&str> = cli.features_args.iter().map(String::as_str).collect();
        let listing = runner.output(binary, &args).ok_or(ProbeFailure::Missing {
            what: "isolation features",
            missing: "the features listing".into(),
        })?;
        let names = feature_names(&listing);
        if let Some(missing) = features.iter().find(|f| !names.contains(f.as_str())) {
            return Err(ProbeFailure::Missing {
                what: "isolation features",
                missing: missing.clone(),
            });
        }
    }
    Ok(())
}

/// The feature names of a features listing: the first word of each line.
fn feature_names(listing: &str) -> std::collections::HashSet<&str> {
    listing.lines().filter_map(|l| l.split_whitespace().next()).collect()
}

/// The screen features ([`CliSpec::screen_features`]) a session not granted computer use switches off: those the
/// installed CLI's features listing names, since the CLI refuses to start on a feature it does not know. It fails
/// closed: without a listing command, or when the listing cannot be read or names no screen feature, every screen
/// feature of the spec is returned, so a CLI that lacks one refuses to start instead of running with screen control
/// on. An isolation probe still requires its own features ([`isolation`]).
pub fn screen_features(cli: &CliSpec, binary: &Path, runner: &dyn ProbeRunner) -> Vec<String> {
    if cli.screen_features.is_empty() || cli.features_args.is_empty() {
        return cli.screen_features.clone();
    }
    let args: Vec<&str> = cli.features_args.iter().map(String::as_str).collect();
    let Some(listing) = runner.output(binary, &args) else {
        return cli.screen_features.clone();
    };
    let names = feature_names(&listing);
    let listed: Vec<String> = cli
        .screen_features
        .iter()
        .filter(|f| names.contains(f.as_str()))
        .cloned()
        .collect();
    // An empty or changed listing must not quietly remove every disable flag. On an older CLI with no screen
    // features this can refuse startup; doing so is safer than accepting a listing we cannot recognize.
    if listed.is_empty() {
        cli.screen_features.clone()
    } else {
        listed
    }
}

/// Whether a context-only answer is supported (`adapters.evidence_supported`): not switched off, not disabled, no
/// extra enrollment argv (it could weaken the isolation), and the isolation probe passes. Any error is `false`.
/// Whether a CLI can run a model call's workspace session (`kordlet_types::model_call`): a context-only answer's
/// flags (no user configuration, no execution rules, no saved session) and a brainstorm's feature switches. Fails
/// closed like [`isolation`].
pub fn model_call_isolation(cli: &CliSpec, binary: &Path, runner: &dyn ProbeRunner) -> Result<(), ProbeFailure> {
    isolation(cli, Isolation::Evidence, binary, runner)?;
    isolation(cli, Isolation::Brainstorm, binary, runner)
}

pub fn evidence_supported(cli: &CliSpec, cfg: &ExecutorConfig, env: &Env, runner: &dyn ProbeRunner) -> bool {
    // The private opt-out precedes any binary or help probing.
    if !cfg.context_only_enabled || !cfg.enabled || !cfg.args.is_empty() {
        return false;
    }
    match resolve_binary(cli, cfg.binary.as_deref(), env) {
        Ok(binary) => isolation(cli, Isolation::Evidence, &binary, runner).is_ok(),
        Err(_) => false,
    }
}

/// The transport a session of `stage` uses (`adapters.harness_transport`): `exec` (one process per turn), or the
/// CLI's native session transport for a steerable stage of an enrollment without extra argv. `auto` probes the
/// binary; an explicit choice of the native transport is taken as it is, anything else is `exec`.
pub fn transport_for(cli: &CliSpec, cfg: &ExecutorConfig, stage: &str, env: &Env, runner: &dyn ProbeRunner) -> String {
    let exec = "exec".to_string();
    let Some(native) = cli.native_transport.clone() else {
        return exec;
    };
    if !crate::steer::STEERABLE_STAGES.contains(&stage) || !cfg.args.is_empty() || !cfg.enabled {
        return exec;
    }
    if cfg.transport == native {
        return native;
    }
    if cfg.transport != "auto" {
        return exec;
    }
    let Ok(binary) = resolve_binary(cli, cfg.binary.as_deref(), env) else {
        return exec;
    };
    let supported = match &cli.native_probe {
        Some(NativeProbe::UsageLine { subcommand }) => runner
            .output(&binary, &[subcommand.as_str(), "--help"])
            .is_some_and(|text| has_usage_line(&text, subcommand)),
        Some(NativeProbe::AllFlags { args, flags }) => {
            let extra = args_with_help(args, &["--help"]);
            runner
                .output(&binary, &extra)
                .is_some_and(|text| flags.iter().all(|f| text.contains(f.as_str())))
        }
        None => false,
    };
    if supported { native } else { exec }
}

/// A line that starts `Usage: <word> <subcommand>` (the `(?m)^Usage: \S+ app-server\b` of v1).
fn has_usage_line(text: &str, subcommand: &str) -> bool {
    text.lines().any(|line| {
        let Some(rest) = line.strip_prefix("Usage: ") else {
            return false;
        };
        let mut parts = rest.splitn(2, ' ');
        let program = parts.next().unwrap_or("");
        let tail = parts.next().unwrap_or("");
        !program.is_empty()
            && tail
                .strip_prefix(subcommand)
                .is_some_and(|after| after.chars().next().is_none_or(|c| !(c.is_alphanumeric() || c == '_')))
    })
}

/// Whether `--help` lists the `-n, --name` option, which names a session in the provider's resume picker
/// (`adapters._claude_names_sessions`).
pub fn names_sessions(help: &str) -> bool {
    help.lines().any(|l| {
        l.trim_start().strip_prefix("-n, --name").is_some_and(|after| {
            after
                .chars()
                .next()
                .is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == '-'))
        })
    })
}

/// A printable, bounded display name for a provider's resume picker (`adapters.session_label`):
/// `Kordlet <title> · <stage>` within 80 characters, the stage at most 24.
pub fn session_label(title: &str, stage: &str) -> String {
    let clean = |value: &str| -> String {
        value
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .filter(|c| !c.is_control())
            .collect()
    };
    let stage_part: String = clean(stage).chars().take(24).collect();
    let suffix = format!(" · {stage_part}");
    let room = LABEL_CHARS.saturating_sub(suffix.chars().count());
    let head: String = format!("Kordlet {}", clean(title)).chars().take(room).collect();
    format!("{}{suffix}", head.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::{claude_code, codex};
    use std::cell::RefCell;

    struct Fake {
        answers: Vec<(Vec<&'static str>, Option<String>)>,
        calls: RefCell<Vec<Vec<String>>>,
    }

    impl ProbeRunner for Fake {
        fn output(&self, _: &Path, args: &[&str]) -> Option<String> {
            self.calls
                .borrow_mut()
                .push(args.iter().map(|a| (*a).to_string()).collect());
            self.answers
                .iter()
                .find(|(a, _)| a.as_slice() == args)
                .and_then(|(_, out)| out.clone())
        }
    }

    fn fake(answers: Vec<(Vec<&'static str>, Option<String>)>) -> Fake {
        Fake {
            answers,
            calls: RefCell::new(Vec::new()),
        }
    }

    #[test]
    fn isolation_fails_closed_on_a_missing_flag_or_a_failed_run() {
        let cli = claude_code().cli.unwrap();
        let all = cli.evidence_flags.join("\n");
        let ok = fake(vec![(vec!["--help"], Some(all.clone()))]);
        assert!(isolation(&cli, Isolation::Evidence, Path::new("claude"), &ok).is_ok());
        let short = fake(vec![(vec!["--help"], Some(all.replace("--safe-mode", "")))]);
        assert!(isolation(&cli, Isolation::Evidence, Path::new("claude"), &short).is_err());
        let broken = fake(vec![(vec!["--help"], None)]);
        assert!(isolation(&cli, Isolation::Evidence, Path::new("claude"), &broken).is_err());
    }

    #[test]
    fn the_features_listing_is_required_when_the_spec_has_one() {
        let cli = codex().cli.unwrap();
        let help = cli.evidence_flags.join(" ");
        let features = cli
            .evidence_features
            .iter()
            .map(|f| format!("{f}  stable  true"))
            .collect::<Vec<_>>()
            .join("\n");
        let ok = fake(vec![
            (vec!["exec", "--help"], Some(help.clone())),
            (vec!["features", "list"], Some(features.clone())),
        ]);
        assert!(isolation(&cli, Isolation::Evidence, Path::new("codex"), &ok).is_ok());
        let lacking = features.replace("memories", "other");
        let bad = fake(vec![
            (vec!["exec", "--help"], Some(help)),
            (vec!["features", "list"], Some(lacking)),
        ]);
        let err = isolation(&cli, Isolation::Evidence, Path::new("codex"), &bad).unwrap_err();
        assert_eq!(
            err,
            ProbeFailure::Missing {
                what: "isolation features",
                missing: "memories".into()
            }
        );
    }

    // A model call's session needs the flags that keep it from being saved or ruled (`--ephemeral`,
    // `--ignore-rules`): a CLI without them runs none.
    #[test]
    fn a_model_call_needs_the_ephemeral_and_rule_free_flags() {
        let cli = codex().cli.unwrap();
        let features = cli
            .evidence_features
            .iter()
            .map(|f| format!("{f}  stable  true"))
            .collect::<Vec<_>>()
            .join("\n");
        let probe = |help: String| {
            fake(vec![
                (vec!["exec", "--help"], Some(help)),
                (vec!["features", "list"], Some(features.clone())),
            ])
        };
        let full = cli.evidence_flags.join(" ");
        assert!(model_call_isolation(&cli, Path::new("codex"), &probe(full.clone())).is_ok());
        for flag in ["--ephemeral", "--ignore-rules"] {
            let without = full.replace(flag, "");
            assert!(
                model_call_isolation(&cli, Path::new("codex"), &probe(without.clone())).is_err(),
                "{flag}"
            );
            assert!(isolation(&cli, Isolation::Brainstorm, Path::new("codex"), &probe(without)).is_ok());
        }
    }

    #[test]
    fn a_probe_never_runs_anything_but_help_and_listings() {
        let cli = codex().cli.unwrap();
        let r = fake(vec![]);
        let _ = isolation(&cli, Isolation::Brainstorm, Path::new("codex"), &r);
        let cfg = ExecutorConfig::new("codex");
        let _ = transport_for(
            &cli,
            &cfg,
            "implement",
            &Env {
                path: "/nowhere".into(),
                home: None,
                os: "linux",
            },
            &r,
        );
        for call in r.calls.borrow().iter() {
            assert!(call.last().is_some_and(|a| a == "--help" || a == "list"), "{call:?}");
        }
    }

    // SCREEN-GUARD-01: the screen features a session switches off are those the features listing names; a listing that
    // cannot be read, or a spec without a listing command, gives every screen feature (the CLI then refuses to start
    // rather than run with screen control on), and a spec without screen features runs no probe.
    #[test]
    fn screen_features_follow_the_listing_and_fail_closed() {
        let cli = codex().cli.unwrap();
        let listing = "computer_use  stable  true\nbrowser_use  stable  true\nother  stable  true\n".to_string();
        let r = fake(vec![(vec!["features", "list"], Some(listing))]);
        assert_eq!(
            screen_features(&cli, Path::new("codex"), &r),
            ["computer_use", "browser_use"]
        );
        let broken = fake(vec![(vec!["features", "list"], None)]);
        assert_eq!(screen_features(&cli, Path::new("codex"), &broken), cli.screen_features);
        for listing in [
            "",
            "feature listing is unavailable",
            "{\"features\":[\"computer_use\"]}",
        ] {
            let unreadable = fake(vec![(vec!["features", "list"], Some(listing.into()))]);
            assert_eq!(
                screen_features(&cli, Path::new("codex"), &unreadable),
                cli.screen_features
            );
        }
        assert_eq!(cli.screen_features.len(), 3);
        let mut unlisted = cli.clone();
        unlisted.features_args.clear();
        let none = fake(vec![]);
        assert_eq!(
            screen_features(&unlisted, Path::new("codex"), &none),
            cli.screen_features
        );
        assert!(none.calls.borrow().is_empty());
        let claude = claude_code().cli.unwrap();
        assert!(screen_features(&claude, Path::new("claude"), &none).is_empty());
        assert!(none.calls.borrow().is_empty());
        // The isolation probe still requires its own features, screen features among them.
        let help = cli.evidence_flags.join(" ");
        let without = fake(vec![
            (vec!["exec", "--help"], Some(help)),
            (
                vec!["features", "list"],
                Some(
                    cli.evidence_features
                        .iter()
                        .filter(|f| *f != "in_app_browser")
                        .map(|f| format!("{f} stable true\n"))
                        .collect(),
                ),
            ),
        ]);
        assert_eq!(
            isolation(&cli, Isolation::Evidence, Path::new("codex"), &without),
            Err(ProbeFailure::Missing {
                what: "isolation features",
                missing: "in_app_browser".into()
            })
        );
    }

    #[test]
    fn evidence_support_is_off_with_extra_argv_or_the_private_opt_out() {
        let cli = claude_code().cli.unwrap();
        let env = Env {
            path: "/nowhere".into(),
            home: None,
            os: "linux",
        };
        let r = fake(vec![]);
        let mut cfg = ExecutorConfig::new("claude-code");
        assert!(!evidence_supported(&cli, &cfg, &env, &r), "no binary: fails closed");
        cfg.args = vec!["--x".into()];
        assert!(!evidence_supported(&cli, &cfg, &env, &r));
        cfg.args.clear();
        cfg.context_only_enabled = false;
        assert!(!evidence_supported(&cli, &cfg, &env, &r));
        assert!(r.calls.borrow().is_empty(), "the opt-out precedes any probing");
    }

    #[cfg(unix)]
    #[test]
    fn a_binary_is_found_on_path_and_a_moved_one_falls_back() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("claude");
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env = Env {
            path: dir.path().into(),
            home: None,
            os: "linux",
        };
        let cli = claude_code().cli.unwrap();
        assert_eq!(resolve_binary(&cli, None, &env).unwrap(), bin);
        assert_eq!(resolve_binary(&cli, Some("/old/place/claude"), &env).unwrap(), bin);
        let empty = Env {
            path: "".into(),
            home: None,
            os: "linux",
        };
        assert_eq!(
            resolve_binary(&cli, None, &empty),
            Err(ProbeFailure::BinaryMissing("claude".into()))
        );
        // A file without the execute bit is not an executable.
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(resolve_binary(&cli, None, &env).is_err());
    }

    #[test]
    fn the_native_transport_needs_a_steerable_stage_and_no_extra_argv() {
        let cli = claude_code().cli.unwrap();
        let env = Env {
            path: "/nowhere".into(),
            home: None,
            os: "linux",
        };
        let r = fake(vec![]);
        let mut cfg = ExecutorConfig::new("claude-code");
        assert_eq!(transport_for(&cli, &cfg, "evidence_answer", &env, &r), "exec");
        cfg.transport = "stream-json".into();
        assert_eq!(transport_for(&cli, &cfg, "implement", &env, &r), "stream-json");
        cfg.args = vec!["--x".into()];
        assert_eq!(transport_for(&cli, &cfg, "implement", &env, &r), "exec");
        cfg.args.clear();
        cfg.transport = "websocket".into();
        assert_eq!(transport_for(&cli, &cfg, "implement", &env, &r), "exec");
    }

    #[test]
    fn usage_lines_and_the_name_option_are_matched_like_v1() {
        assert!(has_usage_line("Usage: codex app-server [OPTIONS]", "app-server"));
        assert!(has_usage_line("x\nUsage: codex app-server", "app-server"));
        assert!(!has_usage_line("Usage: codex app-servers", "app-server"));
        assert!(!has_usage_line("  Usage: codex app-server", "app-server"));
        assert!(names_sessions("Options:\n  -n, --name <name>  Set a name\n"));
        assert!(!names_sessions("  -n, --names\n"));
    }

    #[test]
    fn labels_are_printable_and_bounded() {
        let label = session_label(&"t".repeat(200), "implement");
        assert!(label.chars().count() <= LABEL_CHARS);
        assert!(label.ends_with(" · implement"));
        assert_eq!(session_label("Fix\n the  bug", "plan"), "Kordlet Fix the bug · plan");
        assert_eq!(session_label("a\u{7}b", "x"), "Kordlet ab · x");
    }
}
