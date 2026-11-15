//! `kordlet eval`: role entry of the eval plane, and `kordlet eval report` for the owner.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command, value_parser};
use kordlet_eval::corpus::admit::CheckResult;
use kordlet_eval::replay::runner::{OracleLane, OracleRequest};
use kordlet_eval::role::{EvalConfig, OracleSource};
use kordlet_net::LiveGrant;
use kordlet_targets::worktree::checkout::Git;
use kordlet_worker::{canary, verifier_lane};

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
        Some(config) => kordlet_eval::role::run_with_lane(LiveGrant::issue("eval role entry"), config, &oracle_lane),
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
