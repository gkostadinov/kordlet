//! The landing train service: performs the `LandingAction`s the train decides (`ARCHITECTURE.md` 4.7). Flag
//! `LandingTrain`.
//!
//! Every [`SWEEP`] it walks each target's entries in queue order. For an entry it performs the actions the last
//! decision named (`last_actions` on the entry's document, `observe` for a new one) through a [`LandingDriver`],
//! feeds each observation back as `landing.observe`, and keeps going while the train answers with work, up to
//! [`STEPS_PER_SWEEP`] decisions; an entry waiting its turn answers `observe` and is looked at again next sweep.
//!
//! [`GitDriver`] lands on a plain Git remote from a warm integration worktree per target
//! (`kordlet_targets::worktree::landing`): fetch, re-apply the verified delta onto the target's head, run the
//! trusted commands, and push without force. A target with no forge has no pull request: opening one, waiting for
//! checks and merging are the push that already landed, and the proof is that the target's head is the pushed head
//! or descends from it. The targets come from `landing_targets` in `controller.json`:
//!
//! ```json
//! {"landing_targets": {"acme/demo#main": {"remote": "/srv/git/demo.git", "branch": "main",
//!   "worktree": "/var/lib/kordlet/landing/demo", "trusted": [["python3", "-m", "unittest"]]}}}
//! ```
//!
//! Entries are driven one at a time, so one long trusted-command run delays the other targets' sweeps; a refused
//! push parks its entry (one owner action) and an entry in conflict waits for the lead session's `landing.resolved`
//! outside the queue head.
//!
//! The train's production form is the controller-side one (`kordlet_domain::command::landing::board_enqueue`): a card
//! that reaches its merge step joins its target's train, and its v1 merge step (a pull request through the forge,
//! or a direct push, on whichever worker v1 picks, Python or Rust) is claimed only once the train lets it into the
//! target's critical section; the domain follows the step and lets the next entry in. Those entries carry
//! `merge_step_id` and are not driven here ([`controller_side`]). The service drives only entries it integrates and
//! pushes itself on a `landing_targets` remote; production puts no card on that path yet (a card landed there has no
//! merge step and no merge receipt for its run to complete on).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kordlet_domain::command::landing::{Cmd, Reply as LandingReply, entry_of};
use kordlet_domain::landing::{LandingAction, LandingEntry, LandingObservation, LandingState};
use kordlet_domain::{Actor, Command, Reply, Submission};
use kordlet_proc::CancelToken;
use kordlet_proc::run::{Runner, SystemRunner};
use kordlet_targets::worktree::checkout::Git;
use kordlet_targets::worktree::landing::{self, IntegrationWorktree, LandingFacts, LandingTarget};
use kordlet_types::Flag;
use serde_json::Value;

/// How often the service looks.
pub const SWEEP: Duration = Duration::from_secs(2);
/// The most decisions one entry gets per sweep.
pub const STEPS_PER_SWEEP: usize = 16;
/// The longest a trusted command may run.
pub const TRUSTED_DEADLINE: Duration = Duration::from_secs(1800);

/// What the service knows of an entry beyond the entry itself: the verified delta it was enqueued with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delta {
    pub base: String,
    pub head: String,
    /// The ref on the target's remote that holds it.
    pub reference: Option<String>,
}

/// Performs landing actions. `Err` is a failure to perform (a remote that cannot be reached): the entry is looked
/// at again next sweep.
pub trait LandingDriver: Send + Sync {
    fn perform(
        &self,
        entry: &LandingEntry,
        delta: &Delta,
        action: &LandingAction,
    ) -> Result<LandingObservation, String>;
}

/// One target of the [`GitDriver`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitTarget {
    pub remote: String,
    pub branch: String,
    pub worktree: PathBuf,
    pub trusted: Vec<Vec<String>>,
}

/// The targets `controller.json` names under `landing_targets`.
pub fn targets_of(config: &kordlet_domain::config::Config) -> BTreeMap<String, GitTarget> {
    let mut out = BTreeMap::new();
    let Some(all) = config.v1.get("landing_targets").and_then(Value::as_object) else {
        return out;
    };
    for (name, t) in all {
        let text = |k: &str| t.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let (remote, branch, worktree) = (text("remote"), text("branch"), text("worktree"));
        if remote.is_empty() || branch.is_empty() || worktree.is_empty() {
            continue;
        }
        let trusted = t
            .get("trusted")
            .and_then(Value::as_array)
            .map(|cmds| {
                cmds.iter()
                    .filter_map(|c| c.as_array())
                    .map(|argv| argv.iter().filter_map(Value::as_str).map(str::to_string).collect())
                    .collect()
            })
            .unwrap_or_default();
        out.insert(
            name.clone(),
            GitTarget {
                remote,
                branch,
                worktree: PathBuf::from(worktree),
                trusted,
            },
        );
    }
    out
}

/// Lands on plain Git remotes from warm integration worktrees.
pub struct GitDriver {
    targets: BTreeMap<String, GitTarget>,
    open: Mutex<BTreeMap<String, IntegrationWorktree>>,
    runner: Arc<dyn Runner>,
    cancel: CancelToken,
}

impl GitDriver {
    pub fn new(targets: BTreeMap<String, GitTarget>) -> GitDriver {
        GitDriver {
            targets,
            open: Mutex::new(BTreeMap::new()),
            runner: Arc::new(SystemRunner),
            cancel: CancelToken::new(),
        }
    }

    fn worktree(&self, target: &str) -> Result<(IntegrationWorktree, GitTarget), String> {
        let t = self
            .targets
            .get(target)
            .cloned()
            .ok_or_else(|| format!("no landing target {target}"))?;
        let mut open = self.open.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(wt) = open.get(target) {
            return Ok((wt.clone(), t));
        }
        let git = Git::new(&t.worktree.with_extension("state"));
        let wt = IntegrationWorktree::open(git, &t.worktree, &t.remote).map_err(why)?;
        open.insert(target.to_string(), wt.clone());
        Ok((wt, t))
    }
}

impl LandingDriver for GitDriver {
    fn perform(
        &self,
        entry: &LandingEntry,
        delta: &Delta,
        action: &LandingAction,
    ) -> Result<LandingObservation, String> {
        let (wt, t) = self.worktree(&entry.target)?;
        let target = LandingTarget {
            branch: t.branch,
            trusted: t.trusted,
            trusted_deadline: TRUSTED_DEADLINE,
        };
        let facts = LandingFacts {
            card_id: entry.card_id.clone(),
            base: entry.base.clone(),
            head: entry.head.clone(),
            delta_base: delta.base.clone(),
            delta_head: delta.head.clone(),
            delta_ref: delta.reference.clone(),
        };
        let action = serde_json::to_value(action).map_err(|e| e.to_string())?;
        let seen = landing::perform(&wt, &self.runner, &self.cancel, &target, &facts, &action)?;
        serde_json::from_value(seen).map_err(|e| format!("an observation that does not decode: {e}"))
    }
}

/// A failure's code and parameters, for the service's log and retry.
fn why(e: kordlet_types::failure::FailureCode) -> String {
    format!("{} {}", e.full_code(), Value::Object(e.params))
}

/// The verified delta an entry's document records.
pub fn delta_of(doc: &Value) -> Delta {
    let text = |k: &str| doc.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    Delta {
        base: text("delta_base"),
        head: text("delta_head"),
        reference: doc.get("delta_ref").and_then(Value::as_str).map(str::to_string),
    }
}

/// Whether an entry is the train's controller-side form (it holds a v1 merge step, `command::landing::board_enqueue`),
/// which the domain moves as its merge step moves; the service drives only the entries it integrates itself.
pub fn controller_side(doc: &Value) -> bool {
    doc.get(kordlet_domain::command::landing::MERGE_STEP)
        .is_some_and(|s| s.as_str().is_some_and(|s| !s.is_empty()))
}

/// The actions the entry's last decision named; `observe` when it has none.
pub fn pending(doc: &Value) -> Vec<LandingAction> {
    doc.get("last_actions")
        .cloned()
        .and_then(|a| serde_json::from_value::<Vec<LandingAction>>(a).ok())
        .filter(|a| !a.is_empty())
        .unwrap_or_else(|| vec![LandingAction::Observe])
}

/// Drives one entry for one sweep: performs its pending actions, feeds each observation back with `submit`, and
/// keeps going while the train answers with work. Answers the entry's state when it stopped. Actions that are not
/// the driver's (the lead session's, eject, park) end the sweep for the entry.
pub fn drive(
    doc: &Value,
    driver: &dyn LandingDriver,
    submit: &mut dyn FnMut(Cmd) -> Result<(LandingEntry, Vec<LandingAction>), String>,
) -> Result<Option<LandingState>, String> {
    let Some(mut entry) = entry_of(doc) else {
        return Ok(None);
    };
    let delta = delta_of(doc);
    let mut actions = pending(doc);
    for _ in 0..STEPS_PER_SWEEP {
        if entry.state.is_final() || entry.state == LandingState::Parked {
            break;
        }
        let Some(action) = actions.first().cloned() else { break };
        if matches!(
            action,
            LandingAction::ResumeLead { .. } | LandingAction::Eject { .. } | LandingAction::Park { .. }
        ) {
            break;
        }
        let observation = driver.perform(&entry, &delta, &action)?;
        let (next, next_actions) = submit(Cmd::Observe {
            entry_id: entry.id.clone(),
            observation,
        })?;
        let waiting = next == entry && next_actions == [LandingAction::Observe] && action == LandingAction::Observe;
        entry = next;
        actions = next_actions;
        if waiting {
            break;
        }
    }
    Ok(Some(entry.state))
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: starts the service when `LandingTrain` is on and `controller.json` names landing targets.
pub fn service(deps: &crate::ServiceDeps) -> Option<crate::ServiceHandle> {
    if !deps.config.flags.on(Flag::LandingTrain) {
        return None;
    }
    let targets = targets_of(&deps.config.domain);
    if targets.is_empty() {
        return None;
    }
    let driver: Arc<dyn LandingDriver> = Arc::new(GitDriver::new(targets));
    let handle = deps.handle.clone();
    let task = tokio::spawn(async move {
        loop {
            tokio::time::sleep(SWEEP).await;
            let mut docs: Vec<Value> = handle
                .live()
                .docs_of(&kordlet_domain::entities::landing::KIND)
                .into_iter()
                .map(|d| d.doc)
                // The controller-side form follows its v1 merge steps in the domain; it has nothing to drive here.
                .filter(|d| !controller_side(d))
                .collect();
            docs.sort_by_key(|d| d.get("queued_at").and_then(Value::as_i64).unwrap_or(0));
            for doc in docs {
                let driver = driver.clone();
                let handle = handle.clone();
                let rt = tokio::runtime::Handle::current();
                // Git and the trusted commands block: run them off the runtime, one entry at a time.
                let _outcome = tokio::task::spawn_blocking(move || {
                    let mut submit = |cmd: Cmd| {
                        let reply =
                            rt.block_on(handle.submit(Submission::new(Command::Landing(cmd), Actor::new("system"))));
                        match reply {
                            Ok(Reply::Landing(LandingReply::Entry { entry, actions })) => Ok((*entry, actions)),
                            Ok(other) => Err(format!("unexpected reply {other:?}")),
                            Err(e) => Err(format!("{e:?}")),
                        }
                    };
                    drive(&doc, &*driver, &mut submit)
                })
                .await;
                // A remote that cannot be reached is tried again next sweep; say so once per failure.
                if let Ok(Err(why)) = &_outcome {
                    tracing::warn!(%why, "a landing action could not be performed");
                }
            }
        }
    });
    Some(crate::ServiceHandle {
        name: "landing",
        state: None,
        task,
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command as Process;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    use kordlet_domain::config::Config;
    use kordlet_domain::engine::Ctx;
    use kordlet_domain::prompts::{PromptKey, PromptVars, Prompts, Rendered};
    use kordlet_domain::view::MemView;
    use kordlet_types::Entropy;
    use kordlet_types::{Flags, TsUs};
    use serde_json::json;

    use super::*;

    struct NoKit;

    impl Prompts for NoKit {
        fn render(&self, key: PromptKey, _: &PromptVars) -> Rendered {
            Rendered {
                text: key.name().to_string(),
                kit_hash: "none".into(),
            }
        }
        fn data(&self, _: &str) -> Option<&str> {
            None
        }
        fn data_paths(&self, _: &str) -> Vec<&str> {
            Vec::new()
        }
    }

    struct Counter(u8);

    impl Entropy for Counter {
        fn fill(&mut self, buf: &mut [u8]) {
            for b in buf {
                self.0 = self.0.wrapping_add(1);
                *b = self.0;
            }
        }
    }

    /// The domain engine over an in-memory view: what the controller's single writer does, without the journal.
    struct Engine {
        view: MemView,
        entropy: Counter,
        now: i64,
        ejected: usize,
    }

    impl Engine {
        fn submit(&mut self, cmd: Cmd) -> Result<(LandingEntry, Vec<LandingAction>), String> {
            self.now += 1_000_000;
            let flags = Flags::from_iter([Flag::LandingTrain]);
            let config = Config::default();
            let mut ctx = Ctx {
                view: &self.view,
                now: TsUs(self.now),
                config: &config,
                flags: &flags,
                prompts: &NoKit,
                entropy: &mut self.entropy,
            };
            let d =
                kordlet_domain::engine::decide(&mut ctx, Submission::new(Command::Landing(cmd), Actor::new("system")))
                    .map_err(|e| format!("{e:?}"))?;
            self.view.apply_events(&d.events);
            match d.reply {
                Reply::Landing(LandingReply::Entry { entry, actions }) => {
                    if actions.iter().any(|a| matches!(a, LandingAction::Eject { .. })) {
                        self.ejected += 1;
                    }
                    Ok((*entry, actions))
                }
                other => Err(format!("{other:?}")),
            }
        }

        fn docs(&self) -> Vec<Value> {
            let mut docs: Vec<Value> = self
                .view
                .docs_of(&kordlet_domain::entities::landing::KIND)
                .map(|d| d.doc.clone())
                .collect();
            docs.sort_by_key(|d| d.get("queued_at").and_then(Value::as_i64).unwrap_or(0));
            docs
        }
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Process::new("git")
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

    /// Against a bare remote that a script keeps moving, every verified head lands, no step fails and nothing is
    /// forced: every commit the script pushed is still on the target.
    #[test]
    fn every_verified_head_lands_on_a_moving_remote_without_force() {
        let tmp = tempfile::tempdir().unwrap();
        let bare = tmp.path().join("remote.git");
        let seed = tmp.path().join("seed");
        let cards_dir = tmp.path().join("cards");
        for d in [&bare, &seed, &cards_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        git(&bare, &["init", "-q", "--bare", "-b", "main"]);
        git(&seed, &["init", "-q", "-b", "main"]);
        std::fs::write(seed.join("churn.txt"), "0\n").unwrap();
        git(&seed, &["add", "."]);
        git(&seed, &["commit", "-q", "-m", "base"]);
        git(&seed, &["remote", "add", "origin", &bare.to_string_lossy()]);
        git(&seed, &["push", "-q", "origin", "main"]);
        // Five verified cards, each a delta on the head of its time touching its own file.
        git(&cards_dir, &["clone", "-q", &bare.to_string_lossy(), "."]);
        let mut cards = Vec::new();
        for n in 0..5 {
            git(
                &cards_dir,
                &["checkout", "-q", "-B", &format!("card-{n}"), "origin/main"],
            );
            let base = git(&cards_dir, &["rev-parse", "HEAD"]);
            std::fs::write(cards_dir.join(format!("card-{n}.txt")), format!("card {n}\n")).unwrap();
            git(&cards_dir, &["add", "."]);
            git(&cards_dir, &["commit", "-q", "-m", &format!("card {n}")]);
            git(&cards_dir, &["push", "-q", "origin", &format!("card-{n}")]);
            cards.push((format!("card-{n}"), base, git(&cards_dir, &["rev-parse", "HEAD"])));
        }
        // The script: moves main with an unrelated change every 500 ms, ten times (the plan's "every few seconds",
        // scaled to a local remote). Ten moves cannot spend an entry's twelve quick iterations, so every entry must
        // land; a remote that moves faster than an iteration parks entries with `destination.churn` by design.
        let stop = Arc::new(AtomicBool::new(false));
        let bumps = Arc::new(AtomicU32::new(0));
        let mover = {
            let (stop, bumps, seed) = (stop.clone(), bumps.clone(), seed.clone());
            std::thread::spawn(move || {
                let run = |args: &[&str]| {
                    Process::new("git")
                        .args([
                            "-c",
                            "user.name=S",
                            "-c",
                            "user.email=s@localhost",
                            "-c",
                            "commit.gpgsign=false",
                        ])
                        .arg("-C")
                        .arg(&seed)
                        .args(args)
                        .output()
                        .map(|o| o.status.success())
                        .unwrap_or(false)
                };
                let mut n = 0;
                while !stop.load(Ordering::SeqCst) && n < 10 {
                    n += 1;
                    run(&["fetch", "-q", "origin"]);
                    run(&["reset", "-q", "--hard", "origin/main"]);
                    std::fs::write(seed.join("churn.txt"), format!("{n}\n")).unwrap();
                    run(&["commit", "-q", "-am", &format!("churn {n}")]);
                    if run(&["push", "-q", "origin", "main"]) {
                        bumps.fetch_add(1, Ordering::SeqCst);
                    }
                    std::thread::sleep(Duration::from_millis(500));
                }
            })
        };
        let target = "local/demo#main";
        let mut targets = BTreeMap::new();
        targets.insert(
            target.to_string(),
            GitTarget {
                remote: bare.to_string_lossy().into_owned(),
                branch: "main".into(),
                worktree: tmp.path().join("landing"),
                trusted: vec![vec!["git".into(), "--version".into()]],
            },
        );
        let driver = GitDriver::new(targets);
        let mut engine = Engine {
            view: MemView::new(),
            entropy: Counter(0),
            now: 1_800_000_000_000_000,
            ejected: 0,
        };
        for (card, base, head) in &cards {
            engine
                .submit(Cmd::Enqueue {
                    card_id: card.clone(),
                    target: target.into(),
                    base: base.clone(),
                    head: head.clone(),
                    delta_ref: Some(format!("refs/heads/{card}")),
                })
                .unwrap();
        }
        let mut sweeps = 0;
        loop {
            sweeps += 1;
            assert!(sweeps < 2000, "the train did not drain: {:?}", engine.docs());
            let docs = engine.docs();
            if docs.iter().all(|d| d["state"] == "landed") {
                break;
            }
            for doc in docs {
                let mut submit = |cmd: Cmd| engine.submit(cmd);
                // A remote that could not be reached is tried again next sweep.
                let _ = drive(&doc, &driver, &mut submit);
            }
        }
        stop.store(true, Ordering::SeqCst);
        mover.join().unwrap();
        assert_eq!(engine.ejected, 0, "no step failed");
        let main = git(&bare, &["rev-parse", "main"]);
        for (card, _, _) in &cards {
            let file = git(&bare, &["show", &format!("{main}:{card}.txt")]);
            assert_eq!(file, format!("card {}", &card[5..]));
        }
        // Nothing was forced: the history is linear and holds every churn commit that was pushed.
        let log = git(&bare, &["log", "--format=%s", "main"]);
        let churns = log.lines().filter(|l| l.starts_with("churn")).count() as u32;
        assert_eq!(churns, bumps.load(Ordering::SeqCst));
        let merges = git(&bare, &["log", "--merges", "--format=%H", "main"]);
        assert!(merges.is_empty());
        assert!(bumps.load(Ordering::SeqCst) > 0, "the remote moved during the test");
    }

    #[test]
    fn targets_come_from_controller_json_and_incomplete_ones_are_skipped() {
        let mut config = Config::default();
        config.v1.insert(
            "landing_targets".into(),
            json!({"a#main": {"remote": "/r.git", "branch": "main", "worktree": "/w", "trusted": [["make", "test"]]},
                "b#main": {"remote": "/r.git"}}),
        );
        let targets = targets_of(&config);
        assert_eq!(targets.len(), 1);
        assert_eq!(
            targets["a#main"].trusted,
            vec![vec!["make".to_string(), "test".to_string()]]
        );
    }

    #[test]
    fn pending_actions_default_to_observe() {
        assert_eq!(pending(&json!({})), vec![LandingAction::Observe]);
        assert_eq!(
            pending(&json!({"last_actions": [{"action": "push"}]})),
            vec![LandingAction::Push]
        );
        let d = delta_of(&json!({"delta_base": "b", "delta_head": "h", "delta_ref": "refs/heads/x"}));
        assert_eq!(d.reference.as_deref(), Some("refs/heads/x"));
    }
}
