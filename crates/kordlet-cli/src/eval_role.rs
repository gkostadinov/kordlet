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
struct WorkerOracleLane {
    sources: Vec<OracleSource>,
    lane: verifier_lane::Lane,
    seq: u64,
}

fn now_us() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_micros()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

impl OracleLane for WorkerOracleLane {
    fn measure(&mut self, request: &OracleRequest) -> Result<Vec<CheckResult>, String> {
        let source = self
            .sources
            .iter()
            .find(|s| s.project == request.project)
            .ok_or_else(|| "no oracle source is configured for the project".to_string())?;
        // A stale or missing pass is renewed here; a failed one stays and the lane refuses.
        if matches!(
            canary::admits(self.lane.canary.as_ref(), now_us()),
            Err(canary::CanaryRefusal::Stale | canary::CanaryRefusal::Never)
        ) {
            self.lane.canary = Some(canary::run(now_us()));
        }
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
    std::fs::create_dir_all(&work_root).map_err(|e| format!("the lane directory: {}", e.kind()))?;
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
        canary: Some(canary::run(now_us())),
    };
    Ok(Some(Box::new(WorkerOracleLane {
        sources: config.oracles.clone(),
        lane,
        seq: 0,
    })))
}
