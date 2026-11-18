//! `kordlet eval`: role entry of the eval plane, and `kordlet eval report` for the owner.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command, value_parser};
use kordlet_eval::corpus::admit::CheckResult;
use kordlet_eval::replay::runner::{AcceptedChange, OracleLane, OracleRequest, parse_accepted_change};
use kordlet_eval::role::{EvalConfig, OracleSource, ReplayMaterial};
use kordlet_net::LiveGrant;
use kordlet_targets::worktree::checkout::Git;
use kordlet_worker::{canary, verifier_lane};
use serde_json::{Value, json};

/// The `eval` command.
pub fn command() -> Command {
    Command::new("eval")
        .about("Run the eval role, or report on it")
        .arg(
            Arg::new("config")
                .long("config")
                .value_name("PATH")
                .value_parser(value_parser!(PathBuf))
                .help("Path of the eval configuration"),
        )
        .subcommand(
            Command::new("report")
                .about("Report what the eval plane decided")
                .arg(
                    Arg::new("eval-dir")
                        .long("eval-dir")
                        .value_name("PATH")
                        .value_parser(value_parser!(PathBuf))
                        .help("The eval directory (default: KORDLET_EVAL_DIR)"),
                )
                .arg(
                    Arg::new("json")
                        .long("json")
                        .action(ArgAction::SetTrue)
                        .help("Print JSON instead of text"),
                ),
        )
}

/// Runs the eval role, or hands `report` to the owner command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    if let Some(report) = matches.subcommand_matches("report") {
        return crate::owner::eval::run(report);
    }
    match matches.get_one::<PathBuf>("config") {
        Some(config) => kordlet_eval::role::run_with(
            LiveGrant::issue("eval role entry"),
            config,
            &oracle_lane,
            &replay_material,
        ),
        None => {
            eprintln!("kordlet eval: --config is required to run the eval role");
            ExitCode::from(2)
        }
    }
}

/// The worker's verifier lane, measuring the pending oracles of the configured projects (P7-04). Its checks run
/// through this binary's `sandbox-exec` helper under the lane's trusted profile (writes only in the lane directory,
/// egress closed, the eval directory and the mirrors denied); its git commands are the trusted runner's own.
///
/// The lane measures only with a fresh canary pass. A missing or stale pass is renewed when asked; a failed one is
/// run again on a back-off (one minute, doubling up to an hour), and until it passes the lane answers not ready, which
/// the role does not count as an oracle attempt.
struct WorkerOracleLane {
    sources: Vec<OracleSource>,
    lane: verifier_lane::Lane,
    seq: u64,
    /// Runs the canary at a time (the worker's own canary in production).
    run_canary: Box<dyn FnMut(i64) -> canary::CanaryResult + Send>,
    /// When a failed canary may run again, and the wait after the next failure.
    retry_at_us: i64,
    backoff_us: i64,
}

/// The first wait before a failed canary runs again; it doubles after each failure up to [`CANARY_RETRY_MAX_US`].
const CANARY_RETRY_MIN_US: i64 = 60 * 1_000_000;
const CANARY_RETRY_MAX_US: i64 = 3_600 * 1_000_000;

fn now_us() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_micros()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

impl WorkerOracleLane {
    fn new(sources: Vec<OracleSource>, lane: verifier_lane::Lane) -> WorkerOracleLane {
        WorkerOracleLane {
            sources,
            lane,
            seq: 0,
            run_canary: Box::new(canary::run),
            retry_at_us: i64::MIN,
            backoff_us: CANARY_RETRY_MIN_US,
        }
    }

    /// Whether the lane may measure at `now`: renews a missing or stale canary pass, and runs a failed canary again
    /// once its back-off has passed.
    fn ready_at(&mut self, now: i64) -> Result<(), String> {
        let refusal = match canary::admits(self.lane.canary.as_ref(), now) {
            Ok(()) => return Ok(()),
            Err(r) => r,
        };
        if refusal == canary::CanaryRefusal::Failed && now < self.retry_at_us {
            return Err(refusal.to_string());
        }
        self.lane.canary = Some((self.run_canary)(now));
        match canary::admits(self.lane.canary.as_ref(), now) {
            Ok(()) => {
                self.backoff_us = CANARY_RETRY_MIN_US;
                Ok(())
            }
            Err(r) => {
                self.retry_at_us = now.saturating_add(self.backoff_us);
                self.backoff_us = self.backoff_us.saturating_mul(2).min(CANARY_RETRY_MAX_US);
                Err(r.to_string())
            }
        }
    }
}

impl OracleLane for WorkerOracleLane {
    fn ready(&mut self) -> Result<(), String> {
        self.ready_at(now_us())
    }

    fn accepted_change(&mut self, project: &str, base: &str, accepted: &str) -> Result<Option<AcceptedChange>, String> {
        use kordlet_targets::worktree::checkout::is_revision;
        // A project with no oracle source has no mirror here: the card stays as recorded.
        let Some(source) = self.sources.iter().find(|s| s.project == project) else {
            return Ok(None);
        };
        if !is_revision(base) || !is_revision(accepted) {
            return Ok(None);
        }
        // Read only, by the trusted runner, in the mirror: no rename detection, no external diff or text conversion.
        let git = |args: &[&str]| -> Result<String, String> {
            let out = self
                .lane
                .git
                .try_git(&source.mirror, args)
                .map_err(|e| format!("git: {e:?}"))?;
            if out.ok() {
                Ok(out.stdout)
            } else {
                Err("the mirror does not hold the commits".into())
            }
        };
        let flags = ["diff", "--no-color", "--no-ext-diff", "--no-textconv", "--no-renames"];
        let names = git(&[&flags[..], &["--name-only", "-z", base, accepted]].concat())?;
        let diff = git(&[&flags[..], &["-U0", base, accepted]].concat())?;
        parse_accepted_change(&names, &diff).map(Some)
    }

    fn measure(&mut self, request: &OracleRequest) -> Result<Vec<CheckResult>, String> {
        let source = self
            .sources
            .iter()
            .find(|s| s.project == request.project)
            .ok_or_else(|| "no oracle source is configured for the project".to_string())?;
        let checks: Vec<verifier_lane::OracleCheck> = source
            .checks
            .iter()
            .map(|c| verifier_lane::OracleCheck {
                name: c.name.clone(),
                argv: c.argv.clone(),
            })
            .collect();
        self.seq += 1;
        let nonce = format!("{}-{}-{}", std::process::id(), self.seq, request.case_id);
        let measured = verifier_lane::measure(
            &self.lane,
            &source.mirror,
            &request.base,
            &request.accepted,
            &request.test_files,
            &checks,
            &nonce,
        )
        .map_err(|e| e.to_string())?;
        Ok(measured
            .into_iter()
            .map(|m| CheckResult {
                name: m.name,
                fail_to_pass: !m.base_passed,
                accepted_runs: m.accepted_runs,
                base_passed: m.base_passed,
            })
            .collect())
    }
}

/// Builds the lane when the configuration names oracle sources.
fn oracle_lane(config: &EvalConfig) -> Result<Option<Box<dyn OracleLane + Send>>, String> {
    if config.oracles.is_empty() {
        return Ok(None);
    }
    let work_root = config
        .lane_dir
        .clone()
        .unwrap_or_else(|| std::env::temp_dir().join(format!("kordlet-verifier-{}", std::process::id())));
    private_lane_dir(&work_root).map_err(|e| format!("the lane directory: {e}"))?;
    let mut deny = vec![config.eval_dir.clone()];
    deny.extend(config.oracles.iter().map(|o| o.mirror.clone()));
    let helper = std::env::current_exe().map_err(|e| format!("this binary: {}", e.kind()))?;
    let runner = verifier_lane::SandboxedRunner {
        helper,
        profile: verifier_lane::trusted_profile(&work_root, &deny),
    };
    let lane = verifier_lane::Lane {
        git: Git::new(&work_root.join("git-state")),
        runner: std::sync::Arc::new(runner),
        work_root: work_root.join("runs"),
        canary: None,
    };
    let mut worker = WorkerOracleLane::new(config.oracles.clone(), lane);
    // The first canary runs now; a failure is not fatal: it runs again on its back-off when the role asks.
    if let Err(why) = worker.ready() {
        eprintln!("kordlet eval: the verifier lane is not ready ({why}); its canary runs again later");
    }
    Ok(Some(Box::new(worker)))
}

/// Reads a replay case's oracle from its project's mirror (P7-04, the gate pass): the accepted commit's test files,
/// and the project's trusted checks expanded per test file as the verifier lane expands them, kept to the checks the
/// case's oracle measured. A test file the accepted commit deleted is not part of the oracle. Git runs as the trusted
/// runner, read only, in the mirror.
struct MirrorMaterial {
    sources: Vec<OracleSource>,
    git: Git,
}

impl ReplayMaterial for MirrorMaterial {
    fn oracle(&mut self, project: &str, bundle: &Value) -> Result<Value, String> {
        let source = self
            .sources
            .iter()
            .find(|s| s.project == project)
            .ok_or_else(|| "no oracle source is configured for the project".to_string())?;
        let accepted = bundle
            .get("accepted")
            .and_then(Value::as_str)
            .filter(|c| kordlet_targets::worktree::checkout::is_revision(c))
            .ok_or("the oracle names no accepted commit")?;
        let held = self
            .git
            .try_git(&source.mirror, &["cat-file", "-e", &format!("{accepted}^{{commit}}")])
            .map_err(|e| format!("git: {e:?}"))?;
        if !held.ok() {
            return Err("the mirror does not hold the accepted commit".into());
        }
        let test_files: Vec<String> = bundle
            .get("test_files")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|f| f.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        let mut files = Vec::new();
        for f in &test_files {
            if !kordlet_types::link::oracle_path_ok(f) {
                return Err("an oracle file path leaves the checkout".into());
            }
            let out = self
                .git
                .try_git(&source.mirror, &["show", &format!("{accepted}:{f}")])
                .map_err(|e| format!("git: {e:?}"))?;
            if out.ok() {
                files.push(json!({"path": f, "hex": hex::encode(out.stdout.as_bytes())}));
            }
        }
        let measured: std::collections::BTreeSet<&str> = bundle
            .get("checks")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|c| c.get("name").and_then(Value::as_str))
            .collect();
        let checks: Vec<verifier_lane::OracleCheck> = source
            .checks
            .iter()
            .map(|c| verifier_lane::OracleCheck {
                name: c.name.clone(),
                argv: c.argv.clone(),
            })
            .collect();
        let checks: Vec<Value> = verifier_lane::expand(&checks, &test_files)
            .into_iter()
            .filter(|c| measured.is_empty() || measured.contains(c.name.as_str()))
            .map(|c| json!({"name": c.name, "argv": c.argv}))
            .collect();
        if checks.is_empty() {
            return Err("none of the project's checks is the case's oracle".into());
        }
        Ok(json!({"files": files, "checks": checks}))
    }
}

/// Builds the replay material when the configuration names oracle sources.
fn replay_material(config: &EvalConfig) -> Result<Option<Box<dyn ReplayMaterial>>, String> {
    if config.oracles.is_empty() {
        return Ok(None);
    }
    let work_root = config
        .lane_dir
        .clone()
        .unwrap_or_else(|| std::env::temp_dir().join(format!("kordlet-verifier-{}", std::process::id())));
    private_lane_dir(&work_root).map_err(|e| format!("the lane directory: {e}"))?;
    Ok(Some(Box::new(MirrorMaterial {
        sources: config.oracles.clone(),
        git: Git::new(&work_root.join("material-git-state")),
    })))
}

/// Makes the lane's directory private: created owner-only (0700), an existing one set to 0700, and a symbolic link
/// or a non-directory refused. The accepted commits it holds stay out of other users' reach; replay sessions deny
/// it in their profile (`ReplayEnv::lane_dir`).
fn private_lane_dir(dir: &std::path::Path) -> Result<(), String> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir).map_err(|e| e.kind().to_string())?;
    let meta = std::fs::symlink_metadata(dir).map_err(|e| e.kind().to_string())?;
    if !meta.is_dir() {
        return Err("not a plain directory".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(|e| e.kind().to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    fn lane(root: &std::path::Path) -> verifier_lane::Lane {
        verifier_lane::Lane {
            git: Git::new(&root.join("git-state")),
            runner: Arc::new(verifier_lane::SandboxedRunner {
                helper: root.join("no-helper"),
                profile: verifier_lane::trusted_profile(root, &[]),
            }),
            work_root: root.join("runs"),
            canary: None,
        }
    }

    // The lane reads what an accepted commit changed from the project's mirror: names (unquoted, renames as a delete
    // and an add) and added lines; a commit the mirror lacks is an error (asked again later), a project with no source
    // or a name that is not a commit id is nothing to read.
    #[test]
    fn the_lane_reads_an_accepted_change_from_the_mirror() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@example.com",
                    "-c",
                    "init.defaultBranch=main",
                ])
                .args(args)
                .current_dir(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        git(&["init", "-q"]);
        std::fs::write(repo.join("src/old.rs"), "fn old() {}\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        let base = git(&["rev-parse", "HEAD"]);
        std::fs::rename(repo.join("src/old.rs"), repo.join("src/névé.rs")).unwrap();
        std::fs::create_dir_all(repo.join("tests")).unwrap();
        std::fs::write(repo.join("tests/a_test.rs"), "fn checks_the_answer() {}\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "accepted"]);
        let accepted = git(&["rev-parse", "HEAD"]);
        let source = OracleSource {
            project: "demo".into(),
            mirror: repo.clone(),
            checks: Vec::new(),
        };
        let mut w = WorkerOracleLane::new(vec![source], lane(tmp.path()));
        let change = w.accepted_change("demo", &base, &accepted).unwrap().unwrap();
        assert_eq!(change.files, ["src/névé.rs", "src/old.rs", "tests/a_test.rs"]);
        assert_eq!(change.added, ["fn old() {}", "fn checks_the_answer() {}"]);
        assert_eq!(
            w.accepted_change("other", &base, &accepted),
            Ok(None),
            "no source, no mirror"
        );
        assert_eq!(
            w.accepted_change("demo", "HEAD", &accepted),
            Ok(None),
            "only commit ids"
        );
        assert!(
            w.accepted_change("demo", &base, &"e".repeat(40)).is_err(),
            "not fetched yet"
        );
    }

    #[test]
    fn a_failed_canary_runs_again_on_a_back_off_and_the_lane_is_ready_once_it_passes() {
        let tmp = tempfile::tempdir().unwrap();
        let runs = Arc::new(AtomicU32::new(0));
        let healthy = Arc::new(AtomicBool::new(false));
        let mut w = WorkerOracleLane::new(Vec::new(), lane(tmp.path()));
        let (r, h) = (runs.clone(), healthy.clone());
        w.run_canary = Box::new(move |now| {
            r.fetch_add(1, Ordering::SeqCst);
            let ok = h.load(Ordering::SeqCst);
            canary::run_with(
                now,
                &|| {
                    if ok {
                        canary::CHAIN_ANSWER.into()
                    } else {
                        "wrong".into()
                    }
                },
                &|| canary::FIXTURE_ANSWER,
            )
        });
        let t0 = 1_000_000_000_000_000_i64;
        assert!(w.ready_at(t0).unwrap_err().contains("failed"));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        // Within the back-off nothing runs; after it the canary runs again, and the next wait is twice as long.
        assert!(w.ready_at(t0 + CANARY_RETRY_MIN_US - 1).is_err());
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert!(w.ready_at(t0 + CANARY_RETRY_MIN_US).is_err());
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        let t1 = t0 + CANARY_RETRY_MIN_US;
        assert!(w.ready_at(t1 + 2 * CANARY_RETRY_MIN_US - 1).is_err());
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        // The machine is healthy again: the next try passes and the lane measures without running it again.
        healthy.store(true, Ordering::SeqCst);
        let t2 = t1 + 2 * CANARY_RETRY_MIN_US;
        assert_eq!(w.ready_at(t2), Ok(()));
        assert_eq!(w.ready_at(t2 + 1), Ok(()));
        assert_eq!(runs.load(Ordering::SeqCst), 3);
        assert_eq!(w.backoff_us, CANARY_RETRY_MIN_US);
        // A stale pass is renewed at once.
        assert_eq!(w.ready_at(t2 + canary::FRESH_US + 1), Ok(()));
        assert_eq!(runs.load(Ordering::SeqCst), 4);
    }

    #[cfg(unix)]
    #[test]
    fn a_replays_oracle_is_the_accepted_commits_test_files_and_the_checks_the_case_measured() {
        let tmp = tempfile::tempdir().unwrap();
        let mirror = tmp.path().join("mirror");
        std::fs::create_dir_all(mirror.join("tests")).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .current_dir(&mirror)
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-q"]);
        std::fs::write(mirror.join("tests/a_test.sh"), "exit 0\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "accepted"]);
        let accepted = git(&["rev-parse", "HEAD"]);
        let mut material = MirrorMaterial {
            sources: vec![OracleSource {
                project: "demo".into(),
                mirror: mirror.clone(),
                checks: vec![
                    kordlet_eval::role::OracleCheckSpec {
                        name: "file".into(),
                        argv: vec!["/bin/sh".into(), "{test_file}".into()],
                    },
                    kordlet_eval::role::OracleCheckSpec {
                        name: "lint".into(),
                        argv: vec!["true".into()],
                    },
                ],
            }],
            git: Git::new(&tmp.path().join("git-state")),
        };
        let bundle = json!({"accepted": accepted, "test_files": ["tests/a_test.sh", "tests/gone.sh"],
            "checks": [{"name": "file:tests/a_test.sh"}]});
        let oracle = material.oracle("demo", &bundle).unwrap();
        // The deleted file is left out; the check the case did not measure too; the rest reads as the wire form.
        assert_eq!(
            oracle["files"],
            json!([{"path": "tests/a_test.sh", "hex": hex::encode("exit 0\n")}])
        );
        assert_eq!(
            oracle["checks"],
            json!([{"name": "file:tests/a_test.sh", "argv": ["/bin/sh", "tests/a_test.sh"]}])
        );
        assert!(kordlet_types::link::ReplayOracle::from_json(&oracle).is_ok());
        assert!(material.oracle("other", &bundle).is_err(), "no source for the project");
        let unknown = json!({"accepted": "0".repeat(40), "test_files": [], "checks": []});
        assert!(
            material
                .oracle("demo", &unknown)
                .unwrap_err()
                .contains("accepted commit")
        );
        let escape = json!({"accepted": accepted, "test_files": ["../x"], "checks": []});
        assert!(material.oracle("demo", &escape).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn the_lane_directory_is_private_and_never_a_link() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let fresh = tmp.path().join("fresh");
        private_lane_dir(&fresh).unwrap();
        assert_eq!(mode(&fresh), 0o700);
        let open = tmp.path().join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
        private_lane_dir(&open).unwrap();
        assert_eq!(mode(&open), 0o700);
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&open, &link).unwrap();
        assert!(private_lane_dir(&link).is_err());
    }
}
