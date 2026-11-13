//! The `landing` stage: one landing action on the worker's warm integration worktree (`ARCHITECTURE.md` 4.7, P4-05).
//! Flag `LandingTrain`.
//!
//! A Rust worker with a pinned `landing` slot performs the train's actions next to the code: the job names the
//! target (remote, branch, trusted commands), the entry (card and integrated head), the verified delta and the
//! action, as the landing service has them; the result's `data.observation` is what the action saw, which the
//! service feeds back to the train. The worktree is kept warm under the root [`install_root`] names, one per target,
//! so an entry costs a fetch, not a clone. The work is `kordlet_targets::worktree::landing::perform`, the same the
//! controller's own driver does.
//!
//! The job's `landing` object:
//!
//! ```json
//! {"target": "acme/demo#main", "remote": "git@host:acme/demo.git", "branch": "main",
//!  "trusted": [["python3", "-m", "unittest"]], "trusted_deadline_s": 1800,
//!  "card_id": "card-1", "base": "<target head it is on>", "head": "<integrated head>", "delta_base": "<sha>", "delta_head": "<sha>",
//!  "delta_ref": "refs/heads/kordlet/card-1", "action": {"action": "integrate", "onto": "<sha>"}}
//! ```

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use kordlet_proc::CancelToken;
use kordlet_proc::run::{Runner, SystemRunner};
use kordlet_targets::worktree::checkout::Git;
use kordlet_targets::worktree::landing::{IntegrationWorktree, LandingFacts, LandingTarget, perform};
use serde_json::{Map, Value, json};

use crate::run_loop::{Job, JobCtx, JobResult};

static ROOT: OnceLock<PathBuf> = OnceLock::new();

/// Where the warm integration worktrees live (the worker's private state). Only the first call counts.
pub fn install_root(root: PathBuf) {
    let _ = ROOT.set(root);
}

fn text(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

/// A directory name for a target: its characters that are not safe in a path become `_`.
pub fn dir_name(target: &str) -> String {
    let safe: String = target
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let digest = kordlet_types::hash::sha256_hex(target.as_bytes());
    format!("{}-{}", safe.trim_matches('.'), &digest[..12])
}

/// Performs the job's landing action under `root`; answers the observation.
pub fn execute(root: &std::path::Path, spec: &Value, cancel: &CancelToken) -> Result<Value, String> {
    let l = spec.get("landing").ok_or("the job has no landing object")?;
    let (target, remote, branch) = (text(l, "target"), text(l, "remote"), text(l, "branch"));
    if target.is_empty() || remote.is_empty() || branch.is_empty() {
        return Err("the landing object needs target, remote and branch".into());
    }
    let trusted: Vec<Vec<String>> = l
        .get("trusted")
        .and_then(Value::as_array)
        .map(|cmds| {
            cmds.iter()
                .filter_map(Value::as_array)
                .map(|argv| argv.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .collect()
        })
        .unwrap_or_default();
    let deadline = Duration::from_secs(l.get("trusted_deadline_s").and_then(Value::as_u64).unwrap_or(1800));
    let dir = root.join(dir_name(&target));
    let git = Git::new(&dir.with_extension("state")).with_cancel(cancel.clone());
    let wt = IntegrationWorktree::open(git, &dir, &remote)
        .map_err(|e| format!("{} {}", e.full_code(), Value::Object(e.params)))?;
    let runner: Arc<dyn Runner> = Arc::new(SystemRunner);
    let facts = LandingFacts {
        card_id: text(l, "card_id"),
        base: text(l, "base"),
        head: text(l, "head"),
        delta_base: text(l, "delta_base"),
        delta_head: text(l, "delta_head"),
        delta_ref: l.get("delta_ref").and_then(Value::as_str).map(str::to_string),
    };
    let target = LandingTarget {
        branch,
        trusted,
        trusted_deadline: deadline,
    };
    perform(
        &wt,
        &runner,
        cancel,
        &target,
        &facts,
        l.get("action").unwrap_or(&Value::Null),
    )
}

/// Registration point: runs a job of this stage kind.
pub fn run(job: &Job, ctx: &mut JobCtx) -> JobResult {
    let Some(root) = ROOT.get() else {
        return JobResult::failure(
            "The landing stage needs the worker's landing directory, which is not installed",
            "authority_required",
        );
    };
    let cancel = CancelToken::new();
    if ctx.cancelled() {
        cancel.cancel();
    }
    match execute(root, &job.spec, &cancel) {
        Ok(observation) => {
            let mut extra = Map::new();
            extra.insert("data".into(), json!({"observation": observation}));
            JobResult {
                ok: true,
                summary: "Landing action performed".into(),
                extra,
            }
        }
        Err(why) => JobResult::failure(&why, "landing_failed"),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;

    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args([
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@localhost",
                "-c",
                "commit.gpgsign=false",
            ])
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn a_landing_job_observes_integrates_and_pushes() {
        let tmp = tempfile::tempdir().unwrap();
        let (bare, seed) = (tmp.path().join("remote.git"), tmp.path().join("seed"));
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::create_dir_all(&seed).unwrap();
        git(&bare, &["init", "-q", "--bare", "-b", "main"]);
        git(&seed, &["init", "-q", "-b", "main"]);
        std::fs::write(seed.join("a.txt"), "a\n").unwrap();
        git(&seed, &["add", "."]);
        git(&seed, &["commit", "-q", "-m", "base"]);
        git(&seed, &["remote", "add", "origin", &bare.to_string_lossy()]);
        git(&seed, &["push", "-q", "origin", "main"]);
        let base = git(&seed, &["rev-parse", "HEAD"]);
        git(&seed, &["checkout", "-q", "-b", "card-1"]);
        std::fs::write(seed.join("b.txt"), "b\n").unwrap();
        git(&seed, &["add", "."]);
        git(&seed, &["commit", "-q", "-m", "card"]);
        git(&seed, &["push", "-q", "origin", "card-1"]);
        let head = git(&seed, &["rev-parse", "HEAD"]);
        let root = tmp.path().join("landing");
        let cancel = CancelToken::new();
        let job = |action: Value, at: &str| {
            json!({"landing": {"target": "local/demo#main", "remote": bare.to_string_lossy(), "branch": "main",
                "trusted": [["git", "--version"]], "card_id": "card-1", "base": base, "head": at, "delta_base": base,
                "delta_head": head, "delta_ref": "refs/heads/card-1", "action": action}})
        };
        let seen = execute(&root, &job(json!({"action": "observe"}), &head), &cancel).unwrap();
        assert_eq!(seen, json!({"kind": "target_head", "head": base}));
        let seen = execute(
            &root,
            &job(json!({"action": "integrate", "onto": base}), &head),
            &cancel,
        )
        .unwrap();
        assert_eq!(seen["kind"], "integrated");
        assert_eq!(seen["conflict"], false);
        let integrated = seen["head"].as_str().unwrap().to_string();
        let seen = execute(
            &root,
            &job(json!({"action": "run_trusted_tests"}), &integrated),
            &cancel,
        )
        .unwrap();
        assert_eq!(seen["kind"], "tests_passed");
        let seen = execute(&root, &job(json!({"action": "push"}), &integrated), &cancel).unwrap();
        assert_eq!(seen["kind"], "pushed");
        assert_eq!(git(&bare, &["rev-parse", "main"]), integrated);
        let seen = execute(&root, &job(json!({"action": "prove"}), &integrated), &cancel).unwrap();
        assert_eq!(seen, json!({"kind": "proved", "ok": true}));
        assert!(execute(&root, &json!({}), &cancel).is_err());
    }

    #[test]
    fn target_directories_are_safe_and_distinct() {
        let a = dir_name("acme/demo#main");
        assert!(a.starts_with("acme_demo_main-"));
        assert_ne!(a, dir_name("acme/demo#dev"));
        assert!(!dir_name("../../etc").contains('/'));
    }
}
