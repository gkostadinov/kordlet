//! The warm integration worktree of the landing train (`ARCHITECTURE.md` 4.7, P4-05).
//!
//! One worktree per target stays checked out between entries, so landing an entry costs a fetch, not a clone. For
//! each entry it re-applies the verified delta (`base..head`, as a patch, never the card's branch history) onto the
//! target's current head, runs the trusted commands there, and pushes the integrated head to the target branch
//! without force: a push the remote refuses because the branch moved is [`PushOutcome::Moved`], a queue state, not a
//! failure. The service turns each result into a `LandingObservation`.
//!
//! "Line-identical" compares the change lines of the two patches (added and removed lines with their file headers,
//! ignoring hunk positions and index lines): a re-integration that changes no line of the reviewed patch keeps the
//! review.
//!
//! Ported from `swarmhub/worker.py` `_apply_integration` (`:1208-1254`) and `_integrate_mechanically`
//! (`:1284-1292`): the mechanical apply. It removes v1's unbounded merge path (`controller.py:945`), where a merge
//! step that found the destination moved failed and was retried without a bound.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use kordlet_proc::CancelToken;
use kordlet_proc::run::{BoundedCommand, CollectSink, Runner};
use kordlet_types::failure::FailureCode;

use super::checkout::{Git, checkout_failed, path_arg};

/// What re-applying a delta did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reapplied {
    /// The head the delta was applied on.
    pub base: String,
    /// The integrated head; empty on a conflict.
    pub head: String,
    pub conflict: bool,
    /// The integrated patch changes the same lines as the verified one.
    pub line_identical: bool,
}

/// What a push did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushOutcome {
    Pushed,
    /// The remote refused it because the branch moved (not a fast-forward): integrate again.
    Moved,
    /// The remote refused it for another reason (branch protection, permissions).
    Refused(String),
}

/// The integration worktree of one target.
#[derive(Debug, Clone)]
pub struct IntegrationWorktree {
    git: Git,
    dir: PathBuf,
}

fn tracking(branch: &str) -> String {
    format!("refs/remotes/origin/{branch}")
}

/// The change lines of a patch: file headers and added or removed lines, in order.
fn change_lines(patch: &str) -> Vec<&str> {
    patch
        .lines()
        .filter(|l| (l.starts_with('+') || l.starts_with('-')) && !l.starts_with("+++ /dev/null"))
        .collect()
}

impl IntegrationWorktree {
    /// Opens the worktree at `dir`, making it on first use, with `remote` as `origin`.
    pub fn open(git: Git, dir: &Path, remote: &str) -> Result<IntegrationWorktree, FailureCode> {
        std::fs::create_dir_all(dir).map_err(|e| checkout_failed(&format!("Cannot make {}: {e}", dir.display())))?;
        if !dir.join(".git").exists() {
            git.git(dir, &["init", "-q"])?;
        }
        if git.try_git(dir, &["remote", "get-url", "origin"])?.ok() {
            git.git(dir, &["remote", "set-url", "origin", remote])?;
        } else {
            git.git(dir, &["remote", "add", "origin", remote])?;
        }
        Ok(IntegrationWorktree {
            git,
            dir: dir.to_path_buf(),
        })
    }

    /// Where it is.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Fetches `branch` and answers its head on the remote.
    pub fn target_head(&self, branch: &str) -> Result<String, FailureCode> {
        let spec = format!("+refs/heads/{branch}:{}", tracking(branch));
        self.git
            .git(&self.dir, &["fetch", "-q", "--no-tags", "origin", &spec])?;
        Ok(self
            .git
            .git(&self.dir, &["rev-parse", &tracking(branch)])?
            .text()
            .to_string())
    }

    /// Fetches a ref that holds a card's verified delta (its branch, for example).
    pub fn fetch_ref(&self, name: &str) -> Result<(), FailureCode> {
        let spec = format!("+{name}:refs/kordlet/landing/{}", name.trim_start_matches("refs/"));
        self.git
            .git(&self.dir, &["fetch", "-q", "--no-tags", "origin", &spec])?;
        Ok(())
    }

    fn diff(&self, from: &str, to: &str) -> Result<String, FailureCode> {
        Ok(self.git.git(&self.dir, &["diff", "--binary", from, to])?.stdout)
    }

    fn reset_to(&self, rev: &str) -> Result<(), FailureCode> {
        self.git
            .git(&self.dir, &["checkout", "-q", "--force", "--detach", rev])?;
        self.git.git(&self.dir, &["reset", "-q", "--hard", rev])?;
        self.git.git(&self.dir, &["clean", "-q", "-fdx"])?;
        Ok(())
    }

    /// Checks out `rev` clean, for the trusted commands.
    pub fn checkout(&self, rev: &str) -> Result<(), FailureCode> {
        self.reset_to(rev)
    }

    /// Whether `ancestor` is an ancestor of `descendant` (both fetched).
    pub fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool, FailureCode> {
        self.git.is_ancestor(&self.dir, ancestor, descendant)
    }

    /// Re-applies the verified delta `base..head` onto `onto` and commits it. A delta that does not apply leaves the
    /// worktree clean on `onto` and answers a conflict.
    pub fn reapply(&self, base: &str, head: &str, onto: &str, message: &str) -> Result<Reapplied, FailureCode> {
        let patch = self.diff(base, head)?;
        self.reset_to(onto)?;
        let conflict = |line_identical| Reapplied {
            base: onto.to_string(),
            head: String::new(),
            conflict: true,
            line_identical,
        };
        if patch.trim().is_empty() {
            // Nothing to land: the delta is already on the target, or empty.
            return Ok(Reapplied {
                base: onto.to_string(),
                head: onto.to_string(),
                conflict: false,
                line_identical: true,
            });
        }
        let file = self.dir.join(".git").join("kordlet-landing.patch");
        std::fs::write(&file, patch.as_bytes())
            .map_err(|e| checkout_failed(&format!("Cannot write the landing patch: {e}")))?;
        let applied = self
            .git
            .try_git(&self.dir, &["apply", "--3way", "--index", &path_arg(&file)])?;
        let _ = std::fs::remove_file(&file);
        let unmerged = self.git.git(&self.dir, &["diff", "--name-only", "--diff-filter=U"])?;
        if !applied.ok() || !unmerged.text().is_empty() {
            self.reset_to(onto)?;
            return Ok(conflict(false));
        }
        self.git
            .git(&self.dir, &["commit", "-q", "--no-verify", "-m", message])?;
        let new_head = self.git.git(&self.dir, &["rev-parse", "HEAD"])?.text().to_string();
        let integrated = self.diff(onto, &new_head)?;
        Ok(Reapplied {
            base: onto.to_string(),
            head: new_head,
            conflict: false,
            line_identical: change_lines(&integrated) == change_lines(&patch),
        })
    }

    /// Runs the trusted commands in the worktree, in order, each under `deadline`; answers whether all passed.
    pub fn run_trusted(
        &self,
        runner: &Arc<dyn Runner>,
        commands: &[Vec<String>],
        deadline: Duration,
        cancel: &CancelToken,
    ) -> Result<bool, FailureCode> {
        for argv in commands {
            if argv.is_empty() {
                continue;
            }
            let command = BoundedCommand::new(argv.iter().cloned(), &self.dir, deadline);
            let mut sink = CollectSink::default();
            match runner.run(&command, &mut sink, cancel) {
                Ok(result) if !result.timed_out && result.exit_code == Some(0) => {}
                Ok(_) => return Ok(false),
                Err(e) => return Err(checkout_failed(&format!("A trusted command could not run: {e:?}"))),
            }
        }
        Ok(true)
    }

    /// Pushes `head` to `branch` without force. When the push fails the branch is fetched again: a branch that no
    /// longer points at `expected_base` moved under the push ([`PushOutcome::Moved`], whatever the remote's words: a
    /// non-fast-forward, a lost ref-lock race); one that still does refused it ([`PushOutcome::Refused`]).
    pub fn push(&self, head: &str, branch: &str, expected_base: &str) -> Result<PushOutcome, FailureCode> {
        let spec = format!("{head}:refs/heads/{branch}");
        let out = self.git.try_git(&self.dir, &["push", "--porcelain", "origin", &spec])?;
        if out.ok() {
            return Ok(PushOutcome::Pushed);
        }
        let now = self.target_head(branch)?;
        if now == head {
            // An earlier try of the same push already landed it.
            return Ok(PushOutcome::Pushed);
        }
        if now != expected_base {
            return Ok(PushOutcome::Moved);
        }
        let text = format!("{}\n{}", out.stdout, out.stderr);
        Ok(PushOutcome::Refused(self.git.redacted(text.trim())))
    }
}

/// A target as the landing worktree sees it: the branch to land on and the trusted commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandingTarget {
    pub branch: String,
    pub trusted: Vec<Vec<String>>,
    pub trusted_deadline: Duration,
}

/// The entry an action is performed for: its card, its current (integrated) head, and the verified delta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandingFacts {
    pub card_id: String,
    /// The target head the entry is integrated on.
    pub base: String,
    pub head: String,
    pub delta_base: String,
    pub delta_head: String,
    pub delta_ref: Option<String>,
}

fn text<'v>(v: &'v serde_json::Value, key: &str) -> &'v str {
    v.get(key).and_then(serde_json::Value::as_str).unwrap_or("")
}

/// Whether a value is a commit id (7 to 64 lowercase hex): nothing else reaches Git as a revision here, so no value
/// can turn into an option (`-...`) or a forced refspec (`+...`).
pub fn is_sha(value: &str) -> bool {
    (7..=64).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Whether a value is a plain `refs/` name with nothing Git would read as syntax.
pub fn is_plain_ref(value: &str) -> bool {
    value.starts_with("refs/")
        && value.len() <= 255
        && !value.contains("..")
        && !value
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, ':' | '+' | '~' | '^' | '\\' | '?' | '*' | '['))
}

/// Performs one landing action, given as `kordlet_domain::landing::LandingAction` serialises it, and answers the
/// observation as `LandingObservation` serialises it. The controller's driver and the worker's `landing` stage both
/// go through here. A target with no forge has no pull request: opening one, waiting for checks and merging are the
/// push that already landed, and the proof is that the target's head is the pushed head or descends from it. `Err`
/// is a failure to perform (a remote that cannot be reached, a refused push); the entry is looked at again later.
pub fn perform(
    wt: &IntegrationWorktree,
    runner: &Arc<dyn Runner>,
    cancel: &CancelToken,
    target: &LandingTarget,
    facts: &LandingFacts,
    action: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    use serde_json::json;
    let why = |e: FailureCode| format!("{} {}", e.full_code(), serde_json::Value::Object(e.params));
    let shas = [&facts.delta_base, &facts.delta_head]
        .into_iter()
        .chain((!facts.head.is_empty()).then_some(&facts.head))
        .chain((!facts.base.is_empty()).then_some(&facts.base));
    for value in shas {
        if !is_sha(value) {
            return Err(format!("{value:?} is not a commit id"));
        }
    }
    if facts.delta_ref.as_deref().is_some_and(|r| !is_plain_ref(r)) {
        return Err("the delta ref is not a plain refs/ name".into());
    }
    if text(action, "action") == "integrate" && !is_sha(text(action, "onto")) {
        return Err("the integration target is not a commit id".into());
    }
    if target.branch.is_empty() || !is_plain_ref(&format!("refs/heads/{}", target.branch)) {
        return Err("the target branch is not a plain branch name".into());
    }
    let head = || wt.target_head(&target.branch).map_err(why);
    let fetch_delta = || match &facts.delta_ref {
        Some(r) => wt.fetch_ref(r).map_err(why),
        None => Ok(()),
    };
    Ok(match text(action, "action") {
        "observe" => json!({"kind": "target_head", "head": head()?}),
        "integrate" => {
            fetch_delta()?;
            let r = wt
                .reapply(
                    &facts.delta_base,
                    &facts.delta_head,
                    text(action, "onto"),
                    &format!("Land {}", facts.card_id),
                )
                .map_err(why)?;
            json!({"kind": "integrated", "base": r.base, "head": r.head, "conflict": r.conflict,
                "line_identical": r.line_identical})
        }
        "run_trusted_tests" => {
            fetch_delta()?;
            wt.checkout(&facts.head).map_err(why)?;
            let passed = wt
                .run_trusted(runner, &target.trusted, target.trusted_deadline, cancel)
                .map_err(why)?;
            json!({"kind": if passed { "tests_passed" } else { "tests_failed" }})
        }
        "push" => match wt.push(&facts.head, &target.branch, &facts.base).map_err(why)? {
            PushOutcome::Pushed => json!({"kind": "pushed"}),
            PushOutcome::Moved => json!({"kind": "target_head", "head": head()?}),
            // Refused for another reason than a moved branch (protection, permissions): the train parks the entry
            // with one owner action and never retries it.
            PushOutcome::Refused(_) => json!({"kind": "merge_refused", "protected": true}),
        },
        "open_or_update_pr" => json!({"kind": "pr_opened", "number": 0}),
        "wait_checks" => json!({"kind": "checks_passed"}),
        "merge_pr" => json!({"kind": "merged", "commit": facts.head}),
        "prove" => {
            let now = head()?;
            let landed = now == facts.head || wt.is_ancestor(&facts.head, &now).map_err(why)?;
            json!({"kind": "proved", "ok": landed})
        }
        other => return Err(format!("the landing worktree does not perform {other:?}")),
    })
}

#[cfg(test)]
mod tests {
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

    /// A bare remote with `main` holding `a.txt` and `b.txt`, a card branch changing `a.txt`, and a seed clone
    /// that moves `main` by changing `b.txt`.
    struct Remote {
        _tmp: tempfile::TempDir,
        bare: PathBuf,
        seed: PathBuf,
        work: PathBuf,
    }

    impl Remote {
        fn new() -> Remote {
            let tmp = tempfile::tempdir().expect("tempdir");
            let bare = tmp.path().join("remote.git");
            let seed = tmp.path().join("seed");
            std::fs::create_dir_all(&bare).unwrap();
            git(&bare, &["init", "-q", "--bare", "-b", "main"]);
            std::fs::create_dir_all(&seed).unwrap();
            git(&seed, &["init", "-q", "-b", "main"]);
            std::fs::write(seed.join("a.txt"), "one\ntwo\nthree\n").unwrap();
            std::fs::write(seed.join("b.txt"), "0\n").unwrap();
            git(&seed, &["add", "."]);
            git(&seed, &["commit", "-q", "-m", "base"]);
            git(&seed, &["remote", "add", "origin", &bare.to_string_lossy()]);
            git(&seed, &["push", "-q", "origin", "main"]);
            let work = tmp.path().join("landing");
            Remote {
                _tmp: tmp,
                bare,
                seed,
                work,
            }
        }

        fn head(&self) -> String {
            git(&self.bare, &["rev-parse", "main"])
        }

        /// A card branch off the current head that rewrites `a.txt`'s line `two`; answers (base, head).
        fn card(&self, name: &str, line: &str) -> (String, String) {
            git(&self.seed, &["fetch", "-q", "origin"]);
            git(&self.seed, &["checkout", "-q", "-B", name, "origin/main"]);
            let base = git(&self.seed, &["rev-parse", "HEAD"]);
            let text = std::fs::read_to_string(self.seed.join("a.txt"))
                .unwrap()
                .replace("two", line);
            std::fs::write(self.seed.join("a.txt"), text).unwrap();
            git(&self.seed, &["commit", "-q", "-am", name]);
            git(&self.seed, &["push", "-q", "-f", "origin", name]);
            (base, git(&self.seed, &["rev-parse", "HEAD"]))
        }

        /// Moves `main` with an unrelated change.
        fn bump(&self, n: u32) {
            git(&self.seed, &["fetch", "-q", "origin"]);
            git(&self.seed, &["checkout", "-q", "-B", "main", "origin/main"]);
            std::fs::write(self.seed.join("b.txt"), format!("{n}\n")).unwrap();
            git(&self.seed, &["commit", "-q", "-am", &format!("bump {n}")]);
            git(&self.seed, &["push", "-q", "origin", "main"]);
        }

        fn worktree(&self) -> IntegrationWorktree {
            let git = Git::new(&self.work.with_extension("state"));
            IntegrationWorktree::open(git, &self.work, &self.bare.to_string_lossy()).expect("opens")
        }
    }

    #[test]
    fn a_moved_destination_is_reintegrated_and_pushed_without_force() {
        let remote = Remote::new();
        let (base, head) = remote.card("card-1", "TWO");
        remote.bump(1);
        let wt = remote.worktree();
        wt.fetch_ref("refs/heads/card-1").unwrap();
        let onto = wt.target_head("main").unwrap();
        assert_eq!(onto, remote.head());
        let r = wt.reapply(&base, &head, &onto, "Land card-1").unwrap();
        assert!(!r.conflict);
        assert!(
            r.line_identical,
            "only the destination moved: the patch is the reviewed one"
        );
        // The destination moves again before the push: the push is refused as moved, nothing is forced.
        remote.bump(2);
        let moved_to = remote.head();
        assert_eq!(wt.push(&r.head, "main", &onto).unwrap(), PushOutcome::Moved);
        assert_eq!(remote.head(), moved_to);
        // Integrate again on the new head and push.
        let onto = wt.target_head("main").unwrap();
        let r = wt.reapply(&base, &head, &onto, "Land card-1").unwrap();
        assert_eq!(wt.push(&r.head, "main", &onto).unwrap(), PushOutcome::Pushed);
        assert_eq!(remote.head(), r.head);
        let landed = git(&remote.bare, &["show", "main:a.txt"]);
        assert_eq!(landed, "one\nTWO\nthree");
        assert_eq!(git(&remote.bare, &["show", "main:b.txt"]), "2");
    }

    #[test]
    fn a_conflicting_delta_is_a_conflict_and_leaves_the_worktree_clean() {
        let remote = Remote::new();
        let (base1, head1) = remote.card("card-1", "TWO");
        let (base2, head2) = remote.card("card-2", "deux");
        let wt = remote.worktree();
        wt.fetch_ref("refs/heads/card-1").unwrap();
        wt.fetch_ref("refs/heads/card-2").unwrap();
        let onto = wt.target_head("main").unwrap();
        let first = wt.reapply(&base1, &head1, &onto, "Land card-1").unwrap();
        assert_eq!(wt.push(&first.head, "main", &onto).unwrap(), PushOutcome::Pushed);
        let onto = wt.target_head("main").unwrap();
        let second = wt.reapply(&base2, &head2, &onto, "Land card-2").unwrap();
        assert!(second.conflict);
        assert!(second.head.is_empty());
        let status = git(&remote.work, &["status", "--porcelain"]);
        assert!(status.is_empty(), "{status}");
    }

    #[test]
    fn trusted_commands_gate_the_landing() {
        let remote = Remote::new();
        let wt = remote.worktree();
        let runner: Arc<dyn Runner> = Arc::new(kordlet_proc::run::SystemRunner);
        let cancel = CancelToken::new();
        let pass = vec![vec!["git".to_string(), "--version".to_string()]];
        let fail = vec![vec!["git".to_string(), "no-such-subcommand".to_string()]];
        assert!(
            wt.run_trusted(&runner, &pass, Duration::from_secs(30), &cancel)
                .unwrap()
        );
        assert!(
            !wt.run_trusted(&runner, &fail, Duration::from_secs(30), &cancel)
                .unwrap()
        );
    }

    #[test]
    fn only_commit_ids_and_plain_refs_reach_git() {
        assert!(is_sha("0123abc") && !is_sha("--output=x") && !is_sha("+0123abc"));
        assert!(is_plain_ref("refs/heads/card-1") && !is_plain_ref("+refs/heads/x") && !is_plain_ref("refs/a..b"));
    }

    #[test]
    fn change_lines_ignore_positions() {
        let a = "diff --git a/x b/x\nindex 1..2\n--- a/x\n+++ b/x\n@@ -1,3 +1,3 @@\n one\n-two\n+TWO\n";
        let b = "diff --git a/x b/x\nindex 7..8\n--- a/x\n+++ b/x\n@@ -9,3 +9,3 @@\n one\n-two\n+TWO\n";
        assert_eq!(change_lines(a), change_lines(b));
        assert_ne!(change_lines(a), change_lines(&b.replace("TWO", "2")));
    }
}
