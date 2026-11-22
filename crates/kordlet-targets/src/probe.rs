//! Read-back probes: look at the world instead of trusting an acknowledgement (`ARCHITECTURE.md` 4.8).
//!
//! - [`RefProbe`]: `git ls-remote` for the remote ref's head. A matching commit hash fixes the tree, so the probe
//!   reports the tree only when it can read it, and the verdict confirms on an exact head.
//! - [`HealthProbe`]: an HTTP GET of the environment's health URL, reading the revision it reports. A 403 or a
//!   refused connection is reported as such; the verdict makes it `health_unverified`, never "the old revision
//!   serves".
//! - [`PrProbe`]: the pull request read through the forge client (`gh api repos/<repo>/pulls/<number>`, read-only),
//!   with whether it merged and its merge commit. The effect names the base repository the pull request targets;
//!   a pull request read there must have that repository as its base. Absent needs proof: a 404 counts only when the
//!   repository itself reads (GitHub answers 404 for a repository the credential cannot see too) and is not a fork
//!   (a fork may be the head side of the change, and a number missing there says nothing about the base). Number 0,
//!   a mismatched base, and every other failure are reported as unreachable, never as absent. The reads run on a
//!   blocking thread.

use std::time::Duration;

use kordlet_net::{Client, LiveGrant, NetPolicy, Request};
use kordlet_types::events::effect::{Expect, Observation};
use kordlet_types::{BoxFut, FailureClass, FailureCode};
use serde_json::Value;

/// How long one probe may take.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
/// The keys a health document's revision is read from, in order.
pub const REVISION_KEYS: [&str; 5] = ["revision", "commit", "sha", "git_sha", "version"];

/// Observes the world for one expectation.
pub trait Probe: Send + Sync {
    fn observe<'a>(&'a self, g: &'a LiveGrant, expect: &'a Expect) -> BoxFut<'a, Result<Observation, FailureCode>>;
}

fn unknown() -> FailureCode {
    FailureCode::new(FailureClass::Effect, "outcome_unknown").unwrap_or_else(|_| FailureCode::unclassified())
}

/// The revision a health document reports.
pub fn revision_of(body: &[u8]) -> Option<String> {
    let doc: Value = serde_json::from_slice(body).ok()?;
    REVISION_KEYS
        .iter()
        .find_map(|k| doc.get(*k).and_then(Value::as_str))
        .map(str::to_string)
}

/// The head a `git ls-remote <remote> <ref>` line names.
pub fn head_of(ls_remote: &str, name: &str) -> Option<String> {
    ls_remote.lines().find_map(|line| {
        let (sha, r) = line.split_once(char::is_whitespace)?;
        (r.trim() == name && sha.len() >= 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())).then(|| sha.to_string())
    })
}

/// The health probe.
pub struct HealthProbe {
    client: Client,
}

impl HealthProbe {
    pub fn new() -> Result<Self, String> {
        Ok(HealthProbe {
            client: Client::try_new(NetPolicy::new().with_timeout(PROBE_TIMEOUT)).map_err(|e| e.to_string())?,
        })
    }
}

impl Probe for HealthProbe {
    fn observe<'a>(&'a self, g: &'a LiveGrant, expect: &'a Expect) -> BoxFut<'a, Result<Observation, FailureCode>> {
        Box::pin(async move {
            let Expect::Health { url, .. } = expect else {
                return Err(unknown());
            };
            let req = Request::get(url).map_err(|_| unknown())?;
            match self.client.send(g, req).await {
                Ok(resp) => Ok(Observation::Health {
                    status: resp.status.as_u16(),
                    revision: if resp.is_success() {
                        revision_of(&resp.body)
                    } else {
                        None
                    },
                }),
                Err(e) => Ok(Observation::Unreachable { detail: e.to_string() }),
            }
        })
    }
}

/// The health probe as a node runs it for the controller (a `probe` frame on the worker link): one bounded request
/// to the expectation's health address through `get` (`crate::deploy::NetHealth` reaches only that address, follows
/// no redirect), read as the controller's [`HealthProbe`] reads it. A 403 is reported with its status and a refused
/// or failed connection as unreachable, so the verdict is `health_unverified`, never "the old revision serves". The
/// revision is read from `revision_field` when the environment enrols one (as the deploy check reads it), otherwise
/// from the usual keys ([`REVISION_KEYS`]). `None` for an expectation that is not a health address.
pub fn observe_health(
    get: &dyn crate::deploy::HealthGet,
    expect: &Expect,
    revision_field: Option<&str>,
) -> Option<Observation> {
    let Expect::Health { url, .. } = expect else {
        return None;
    };
    Some(match get.get(url) {
        Ok(reply) => Observation::Health {
            status: reply.status,
            revision: if (200..300).contains(&reply.status) {
                match revision_field {
                    Some(field) => serde_json::from_slice::<Value>(&reply.body)
                        .ok()
                        .and_then(|d| d.get(field).and_then(Value::as_str).map(str::to_string)),
                    None => revision_of(&reply.body),
                }
            } else {
                None
            },
        },
        Err(crate::deploy::ProbeError::Refused) => Observation::Unreachable {
            detail: "the connection was refused".into(),
        },
        Err(crate::deploy::ProbeError::Timeout) => Observation::Unreachable {
            detail: "the health address did not answer in time".into(),
        },
        Err(crate::deploy::ProbeError::Failed) => Observation::Unreachable {
            detail: "the health address could not be asked".into(),
        },
    })
}

/// The remote-ref probe.
pub struct RefProbe {
    /// A directory `git` runs in (any; `ls-remote` needs no repository when the remote is a URL).
    pub cwd: std::path::PathBuf,
}

impl Probe for RefProbe {
    fn observe<'a>(&'a self, _g: &'a LiveGrant, expect: &'a Expect) -> BoxFut<'a, Result<Observation, FailureCode>> {
        Box::pin(async move {
            let Expect::Ref { remote, name, .. } = expect else {
                return Err(unknown());
            };
            let argv = ["git", "ls-remote", remote.as_str(), name.as_str()];
            let cmd = kordlet_proc::BoundedCommand::new(argv, &self.cwd, PROBE_TIMEOUT);
            let mut sink = kordlet_proc::run::CollectSink::default();
            match kordlet_proc::run(&cmd, &mut sink, &kordlet_proc::CancelToken::new()) {
                Ok(r) if r.success() => Ok(Observation::Ref {
                    head: head_of(&String::from_utf8_lossy(&sink.stdout), name),
                    tree: None,
                }),
                Ok(_) | Err(_) => Ok(Observation::Unreachable {
                    detail: "git ls-remote failed".into(),
                }),
            }
        })
    }
}

/// The pull request probe, through the forge client's bounded read-only reads.
#[derive(Clone)]
pub struct PrProbe {
    pub gh: crate::forge::github::Gh,
}

fn unreachable_because(detail: &str) -> Observation {
    Observation::Unreachable {
        detail: detail.to_string(),
    }
}

/// The forge read that finds a pull request expectation: the pull request by its number, or, for an effect written
/// before the merge ran (number 0), the pull requests from the effect's source branch (in its own repository) into
/// its target branch. `Err` names why the effect cannot be read back.
pub fn pull_read(expect: &Expect) -> Result<String, String> {
    use crate::forge::github::{branch_name, quote};
    let Expect::Pr {
        repo,
        number,
        source_branch,
        target_branch,
        ..
    } = expect
    else {
        return Err("the effect is not a pull request".into());
    };
    if *number > 0 {
        return Ok(format!("/pulls/{number}"));
    }
    let (Some(source), Some(target)) = (
        source_branch.as_deref().and_then(branch_name),
        target_branch.as_deref().and_then(branch_name),
    ) else {
        return Err("the effect names no pull request number and no source and target branch".into());
    };
    let owner = repo
        .split_once('/')
        .map(|(o, _)| o)
        .filter(|o| !o.is_empty())
        .ok_or("the effect names no repository owner")?;
    Ok(format!(
        "/pulls?state=all&head={}&base={}&per_page=100",
        quote(&format!("{owner}:{source}"), ""),
        quote(target, "")
    ))
}

fn text_at<'v>(v: &'v Value, path: &[&str]) -> Option<&'v str> {
    path.iter().try_fold(v, |v, k| v.get(*k))?.as_str()
}

/// Whether a pull request row is the effect's: its base repository is the effect's, and, when the effect names them,
/// its base branch is the target and its head is the source branch of the same repository.
fn is_effects_pull(expect: &Expect, row: &Value) -> bool {
    let Expect::Pr {
        repo,
        source_branch,
        target_branch,
        ..
    } = expect
    else {
        return false;
    };
    let same_repo =
        |side: &str| text_at(row, &[side, "repo", "full_name"]).is_some_and(|r| r.eq_ignore_ascii_case(repo));
    same_repo("base")
        && target_branch
            .as_deref()
            .is_none_or(|t| text_at(row, &["base", "ref"]) == Some(t))
        && source_branch
            .as_deref()
            .is_none_or(|s| text_at(row, &["head", "ref"]) == Some(s) && same_repo("head"))
}

fn observed_pull(row: &Value) -> Observation {
    let merged = row.get("merged").and_then(Value::as_bool) == Some(true)
        || row.get("merged_at").and_then(Value::as_str).is_some();
    Observation::Pr {
        found: true,
        merged,
        merge_commit: merged
            .then(|| row.get("merge_commit_sha").and_then(Value::as_str).map(str::to_string))
            .flatten(),
        number: row.get("number").and_then(Value::as_u64),
        head: text_at(row, &["head", "sha"]).map(str::to_string),
    }
}

/// Reads the forge's answer to [`pull_read`]: `Ok(Some(_))` for the effect's pull request, `Ok(None)` when it has none
/// (which proves absence only together with a readable repository that is no fork, [`absence`]), and `Err` with why
/// when the answer proves nothing (a pull request of another base or source, or more than one candidate).
pub fn pull_answer(expect: &Expect, answer: &Value) -> Result<Option<Observation>, String> {
    let Expect::Pr { number, head, .. } = expect else {
        return Err("the effect is not a pull request".into());
    };
    if *number > 0 {
        if !is_effects_pull(expect, answer) {
            return Err("the pull request read there does not target the effect's base repository".into());
        }
        return Ok(Some(observed_pull(answer)));
    }
    let Value::Array(rows) = answer else {
        return Err("the forge answered no pull request list".into());
    };
    let mine: Vec<&Value> = rows.iter().filter(|r| is_effects_pull(expect, r)).collect();
    match mine.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some(observed_pull(one))),
        many => {
            // A source branch reused after a closed pull request: only the one merged from the exact head counts.
            let exact: Vec<&&Value> = many
                .iter()
                .filter(|r| {
                    matches!(observed_pull(r), Observation::Pr { merged: true, .. })
                        && head.as_deref().is_some_and(|h| text_at(r, &["head", "sha"]) == Some(h))
                })
                .collect();
            match exact.as_slice() {
                [one] => Ok(Some(observed_pull(one))),
                _ => Err("more than one pull request comes from the effect's source branch".into()),
            }
        }
    }
}

/// The observation once the effect's pull request was not found, from the read of its repository: absent only when the
/// repository reads and is no fork (GitHub answers 404 for a repository the credential cannot see too, and a number
/// missing in a fork says nothing about the base).
pub fn absence(repository: Option<&Value>) -> Observation {
    match repository {
        Some(meta) if meta.get("fork").and_then(Value::as_bool) == Some(false) => Observation::Pr {
            found: false,
            merged: false,
            merge_commit: None,
            number: None,
            head: None,
        },
        Some(_) => unreachable_because("the repository may be a fork, so a missing pull request proves nothing"),
        None => unreachable_because("the repository cannot be read, so a missing pull request proves nothing"),
    }
}

/// The remote of a [`Expect::Ref`] read through the forge rather than `git ls-remote`: `github:<owner>/<repo>`.
pub const FORGE_REMOTE: &str = "github:";

/// For a ref expectation on a forge remote, the repository and the forge read of its branch.
pub fn branch_read(expect: &Expect) -> Option<(String, String)> {
    let Expect::Ref { remote, name, .. } = expect else {
        return None;
    };
    let repo = remote.strip_prefix(FORGE_REMOTE)?;
    let branch = name
        .strip_prefix("refs/heads/")
        .and_then(crate::forge::github::branch_name)?;
    Some((
        repo.to_string(),
        format!("/branches/{}", crate::forge::github::quote(branch, "")),
    ))
}

/// The forge's answer to [`branch_read`]: the branch's head. The tree is not read (the commit fixes it).
pub fn branch_answer(answer: &Value) -> Observation {
    match text_at(answer, &["commit", "sha"]) {
        Some(sha) if sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()) => Observation::Ref {
            head: Some(sha.to_ascii_lowercase()),
            tree: None,
        },
        _ => unreachable_because("the forge answered no branch head"),
    }
}

impl PrProbe {
    /// What a read of the pull request (and, when it is missing, of its repository) shows.
    pub fn observe_pr(&self, repo: &str, number: u64) -> Observation {
        self.observe_expect(&Expect::Pr {
            repo: repo.to_string(),
            number,
            merge_commit: String::new(),
            head: None,
            source_branch: None,
            target_branch: None,
        })
    }

    /// What reading the pull request of an expectation shows: [`pull_read`], [`pull_answer`] and, when there is none,
    /// [`absence`].
    pub fn observe_expect(&self, expect: &Expect) -> Observation {
        use crate::forge::github::{GitHubReader, ReadError};
        let Expect::Pr { repo, .. } = expect else {
            return unreachable_because("the effect is not a pull request");
        };
        let path = match pull_read(expect) {
            Ok(path) => path,
            Err(why) => return Observation::Unreachable { detail: why },
        };
        let reader = GitHubReader::new(self.gh.clone(), repo);
        let found = match reader.read(&path) {
            Ok(answer) => pull_answer(expect, &answer),
            Err(ReadError::NotFound) => Ok(None),
            Err(ReadError::Unavailable(detail)) => return Observation::Unreachable { detail },
        };
        match found {
            Ok(Some(seen)) => seen,
            Ok(None) => absence(reader.read("").ok().as_ref()),
            Err(why) => Observation::Unreachable { detail: why },
        }
    }
}

impl Probe for PrProbe {
    fn observe<'a>(&'a self, _g: &'a LiveGrant, expect: &'a Expect) -> BoxFut<'a, Result<Observation, FailureCode>> {
        Box::pin(async move {
            if !matches!(expect, Expect::Pr { .. }) {
                return Err(unknown());
            }
            let (probe, expect) = (self.clone(), expect.clone());
            tokio::task::spawn_blocking(move || probe.observe_expect(&expect))
                .await
                .map_err(|_| unknown())
        })
    }
}

/// Picks the reference, pull request or health probe for an expectation and runs it.
pub fn observe<'a>(g: &'a LiveGrant, expect: &'a Expect) -> BoxFut<'a, Result<Observation, FailureCode>> {
    Box::pin(async move {
        match expect {
            Expect::Health { .. } => {
                let probe = HealthProbe::new().map_err(|_| unknown())?;
                probe.observe(g, expect).await
            }
            // A branch on a forge is read through the forge with the project's own access (the controller's probe
            // service does that); `git ls-remote` is never run with such a remote.
            Expect::Ref { remote, .. } if remote.starts_with(FORGE_REMOTE) => Ok(unreachable_because(
                "a forge branch is read through the project's forge access",
            )),
            Expect::Ref { .. } => {
                let probe = RefProbe {
                    cwd: std::env::temp_dir(),
                };
                probe.observe(g, expect).await
            }
            Expect::Pr { .. } => {
                let probe = PrProbe {
                    gh: crate::forge::github::Gh::new(&std::env::temp_dir()),
                };
                probe.observe(g, expect).await
            }
            // A custody effect is read back by the custody process, which holds the target's credentials.
            Expect::Custody { .. } => Ok(unreachable_because(
                "a custody effect is read back by the custody process",
            )),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake forge: answers `gh api` by the path it reads, with GitHub's JSON and exit code.
    struct Forge(Vec<(&'static str, i32, String)>);

    impl kordlet_proc::run::Runner for Forge {
        fn run(
            &self,
            cmd: &kordlet_proc::BoundedCommand,
            sink: &mut dyn kordlet_proc::run::OutputSink,
            _c: &kordlet_proc::CancelToken,
        ) -> Result<kordlet_proc::run::RunResult, kordlet_proc::run::RunError> {
            let argv: Vec<String> = cmd.argv.iter().map(|a| a.to_string_lossy().into_owned()).collect();
            assert!(
                !argv.iter().any(|a| a == "--method" || a == "--input"),
                "reads only: {argv:?}"
            );
            let path = argv.last().cloned().unwrap_or_default();
            let (code, body) = self
                .0
                .iter()
                .find(|(p, _, _)| *p == path)
                .map(|(_, c, b)| (*c, b.clone()))
                .unwrap_or((1, r#"{"message": "Server Error", "status": "500"}"#.into()));
            sink.stdout(body.as_bytes());
            Ok(kordlet_proc::run::RunResult {
                exit_code: Some(code),
                signal: None,
                timed_out: false,
                stdout_truncated: false,
                stderr_truncated: false,
            })
        }
    }

    fn probe(answers: Vec<(&'static str, i32, String)>) -> PrProbe {
        let gh = crate::forge::github::Gh::with_runner(&std::env::temp_dir(), std::sync::Arc::new(Forge(answers)));
        PrProbe { gh }
    }

    const MISSING: &str = r#"{"message": "Not Found", "status": "404"}"#;

    // A merged pull request reports its merge commit, an open one is found but not merged, and a missing one is
    // absent only when the base repository itself reads and is no fork; an unreadable repository, a fork, a pull
    // request of another base, number 0 or a failed read proves nothing.
    #[test]
    fn a_pull_request_is_read_and_absence_needs_a_readable_repository() {
        let commit = "c".repeat(40);
        let merged = probe(vec![(
            "repos/acme/demo/pulls/7",
            0,
            format!(
                r#"{{"number": 7, "merged": true, "merged_at": "2026-01-01T00:00:00Z", "merge_commit_sha": "{commit}",
                    "base": {{"repo": {{"full_name": "Acme/Demo"}}}}}}"#
            ),
        )]);
        assert_eq!(
            merged.observe_pr("acme/demo", 7),
            Observation::Pr {
                found: true,
                merged: true,
                merge_commit: Some(commit.clone()),
                number: Some(7),
                head: None,
            }
        );
        let open = probe(vec![(
            "repos/acme/demo/pulls/7",
            0,
            r#"{"number": 7, "merged": false, "merged_at": null, "merge_commit_sha": "tentative",
                "base": {"repo": {"full_name": "acme/demo"}}}"#
                .into(),
        )]);
        assert_eq!(
            open.observe_pr("acme/demo", 7),
            Observation::Pr {
                found: true,
                merged: false,
                merge_commit: None,
                number: Some(7),
                head: None,
            },
            "an open pull request's tentative merge commit is not a merge"
        );
        let absent = probe(vec![
            ("repos/acme/demo/pulls/7", 1, MISSING.into()),
            (
                "repos/acme/demo",
                0,
                r#"{"full_name": "acme/demo", "fork": false}"#.into(),
            ),
        ]);
        assert_eq!(
            absent.observe_pr("acme/demo", 7),
            Observation::Pr {
                found: false,
                merged: false,
                merge_commit: None,
                number: None,
                head: None,
            }
        );
        let hidden = probe(vec![
            ("repos/acme/demo/pulls/7", 1, MISSING.into()),
            ("repos/acme/demo", 1, MISSING.into()),
        ]);
        assert!(
            matches!(hidden.observe_pr("acme/demo", 7), Observation::Unreachable { .. }),
            "a repository the credential cannot see"
        );
        let unreachable = |o: Observation| matches!(o, Observation::Unreachable { .. });
        let fork = probe(vec![
            ("repos/acme/demo/pulls/7", 1, MISSING.into()),
            (
                "repos/acme/demo",
                0,
                r#"{"full_name": "acme/demo", "fork": true}"#.into(),
            ),
        ]);
        assert!(
            unreachable(fork.observe_pr("acme/demo", 7)),
            "a fork may be the head side"
        );
        let unknown_fork = probe(vec![
            ("repos/acme/demo/pulls/7", 1, MISSING.into()),
            ("repos/acme/demo", 0, r#"{"full_name": "acme/demo"}"#.into()),
        ]);
        assert!(
            unreachable(unknown_fork.observe_pr("acme/demo", 7)),
            "whether it is a fork is not known"
        );
        let elsewhere = probe(vec![(
            "repos/acme/demo/pulls/7",
            0,
            r#"{"number": 7, "merged": true, "merge_commit_sha": "x", "base": {"repo": {"full_name": "other/demo"}}}"#
                .into(),
        )]);
        assert!(unreachable(elsewhere.observe_pr("acme/demo", 7)), "another base");
        assert!(unreachable(absent.observe_pr("acme/demo", 0)), "number 0");
        let down = probe(vec![]);
        assert!(matches!(
            down.observe_pr("acme/demo", 7),
            Observation::Unreachable { .. }
        ));
        // Through the probe interface, for a PR expectation only.
        let expect = Expect::Pr {
            repo: "acme/demo".into(),
            number: 7,
            merge_commit: commit.clone(),
            head: None,
            source_branch: None,
            target_branch: None,
        };
        let grant = kordlet_testkit::sut::test_grant();
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let seen = runtime.block_on(merged.observe(&grant, &expect));
        assert!(matches!(
            seen,
            Ok(Observation::Pr {
                found: true,
                merged: true,
                ..
            })
        ));
        let health = Expect::Health {
            url: "https://staging.example.com/health".into(),
            revision: "b".repeat(40),
            previous: None,
        };
        assert!(
            runtime.block_on(merged.observe(&grant, &health)).is_err(),
            "only a PR expectation"
        );
    }

    // An effect written before its merge ran has no number: its pull request is looked up by the exact source branch
    // of its own repository into its target branch. One candidate is read as it is; none is absent only with a
    // readable repository that is no fork; a pull request from a fork's branch of the same name, or into another
    // branch, is not the effect's; two candidates prove nothing unless exactly one merged the exact head.
    #[test]
    fn a_pull_request_without_a_number_is_found_by_its_source_branch() {
        let head = "b".repeat(40);
        let commit = "c".repeat(40);
        let expect = Expect::Pr {
            repo: "acme/demo".into(),
            number: 0,
            merge_commit: String::new(),
            head: Some(head.clone()),
            source_branch: Some("kordlet/run-1".into()),
            target_branch: Some("main".into()),
        };
        let path = pull_read(&expect).unwrap();
        assert_eq!(
            path,
            "/pulls?state=all&head=acme%3Akordlet%2Frun-1&base=main&per_page=100"
        );
        let row = |number: u64, head_repo: &str, base_ref: &str, sha: &str, merged: bool| {
            serde_json::json!({"number": number, "merged_at": merged.then_some("2026-01-01T00:00:00Z"),
                "merge_commit_sha": commit, "head": {"ref": "kordlet/run-1", "sha": sha,
                "repo": {"full_name": head_repo}}, "base": {"ref": base_ref, "repo": {"full_name": "acme/demo"}}})
        };
        let found = pull_answer(&expect, &serde_json::json!([row(12, "acme/demo", "main", &head, true)])).unwrap();
        assert_eq!(
            found,
            Some(Observation::Pr {
                found: true,
                merged: true,
                merge_commit: Some(commit.clone()),
                number: Some(12),
                head: Some(head.clone()),
            })
        );
        let foreign = serde_json::json!([
            row(3, "fork/demo", "main", &head, true),
            row(4, "acme/demo", "dev", &head, true)
        ]);
        assert_eq!(pull_answer(&expect, &foreign).unwrap(), None, "not the effect's");
        let two = serde_json::json!([
            row(12, "acme/demo", "main", &"d".repeat(40), false),
            row(13, "acme/demo", "main", &head, true)
        ]);
        assert!(matches!(
            pull_answer(&expect, &two).unwrap(),
            Some(Observation::Pr { number: Some(13), .. })
        ));
        let ambiguous = serde_json::json!([
            row(12, "acme/demo", "main", &head, false),
            row(13, "acme/demo", "main", &head, false)
        ]);
        assert!(pull_answer(&expect, &ambiguous).is_err());
        assert!(pull_answer(&expect, &serde_json::json!({"message": "x"})).is_err());
        assert!(matches!(
            absence(Some(&serde_json::json!({"fork": false}))),
            Observation::Pr { found: false, .. }
        ));
        assert!(matches!(absence(None), Observation::Unreachable { .. }));
        // Through the blocking forge reader, end to end.
        let listed = probe(vec![
            (
                "repos/acme/demo/pulls?state=all&head=acme%3Akordlet%2Frun-1&base=main&per_page=100",
                0,
                "[]".into(),
            ),
            ("repos/acme/demo", 0, r#"{"fork": false}"#.into()),
        ]);
        assert!(matches!(
            listed.observe_expect(&expect),
            Observation::Pr { found: false, .. }
        ));
        // Without a number and a source branch nothing can be read.
        let blind = Expect::Pr {
            repo: "acme/demo".into(),
            number: 0,
            merge_commit: String::new(),
            head: None,
            source_branch: None,
            target_branch: None,
        };
        assert!(pull_read(&blind).is_err());
    }

    // A branch on the forge is read through the forge, never with `git ls-remote`.
    #[test]
    fn a_forge_branch_is_read_through_the_forge() {
        let expect = Expect::Ref {
            remote: format!("{FORGE_REMOTE}acme/demo"),
            name: "refs/heads/release/1".into(),
            head: "b".repeat(40),
            tree: String::new(),
            before: Some("a".repeat(40)),
        };
        assert_eq!(
            branch_read(&expect),
            Some(("acme/demo".to_string(), "/branches/release%2F1".to_string()))
        );
        assert_eq!(
            branch_answer(&serde_json::json!({"commit": {"sha": "B".repeat(40)}})),
            Observation::Ref {
                head: Some("b".repeat(40)),
                tree: None
            }
        );
        assert!(matches!(
            branch_answer(&serde_json::json!({"commit": {}})),
            Observation::Unreachable { .. }
        ));
        let plain = Expect::Ref {
            remote: "origin".into(),
            name: "refs/heads/main".into(),
            head: "b".repeat(40),
            tree: String::new(),
            before: None,
        };
        assert_eq!(branch_read(&plain), None);
        let grant = kordlet_testkit::sut::test_grant();
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        assert!(matches!(
            runtime.block_on(observe(&grant, &expect)),
            Ok(Observation::Unreachable { .. })
        ));
    }

    #[test]
    fn a_health_document_names_its_revision_under_any_of_the_usual_keys() {
        assert_eq!(revision_of(br#"{"revision": "abc123"}"#).as_deref(), Some("abc123"));
        assert_eq!(
            revision_of(br#"{"ok": true, "commit": "def456"}"#).as_deref(),
            Some("def456")
        );
        assert_eq!(revision_of(b"<html>Forbidden</html>"), None);
    }

    // A node's health probe reads the answer as the controller's does: the revision on a 2xx, the status of a 403
    // with no revision, and a refused connection as unreachable.
    #[test]
    fn a_nodes_health_probe_reports_a_403_and_a_refusal_as_such() {
        use crate::deploy::{HealthGet, HealthReply, ProbeError};
        struct Answer(Result<HealthReply, ProbeError>);
        impl HealthGet for Answer {
            fn get(&self, _: &str) -> Result<HealthReply, ProbeError> {
                self.0.clone()
            }
        }
        let expect = Expect::Health {
            url: "https://staging.example.com/health".into(),
            revision: "b".repeat(40),
            previous: None,
        };
        let reply = |status: u16, body: &str| {
            Answer(Ok(HealthReply {
                status,
                body: body.as_bytes().to_vec(),
            }))
        };
        assert_eq!(
            observe_health(&reply(200, r#"{"revision": "abc"}"#), &expect, None),
            Some(Observation::Health {
                status: 200,
                revision: Some("abc".into())
            })
        );
        // The enrolled revision field is the one read.
        assert_eq!(
            observe_health(
                &reply(200, r#"{"revision": "abc", "build": "def"}"#),
                &expect,
                Some("build")
            ),
            Some(Observation::Health {
                status: 200,
                revision: Some("def".into())
            })
        );
        assert_eq!(
            observe_health(&reply(403, r#"{"revision": "abc"}"#), &expect, None),
            Some(Observation::Health {
                status: 403,
                revision: None
            })
        );
        assert!(matches!(
            observe_health(&Answer(Err(ProbeError::Refused)), &expect, None),
            Some(Observation::Unreachable { detail }) if detail.contains("refused")
        ));
        let other = Expect::Pr {
            repo: "acme/demo".into(),
            number: 1,
            merge_commit: "c".repeat(40),
            head: None,
            source_branch: None,
            target_branch: None,
        };
        assert_eq!(observe_health(&reply(200, "{}"), &other, None), None);
    }

    #[test]
    fn ls_remote_output_gives_the_exact_ref_only() {
        let out = "1111111111111111111111111111111111111111\trefs/heads/main\n\
                   2222222222222222222222222222222222222222\trefs/heads/main-old\n";
        assert_eq!(
            head_of(out, "refs/heads/main").as_deref(),
            Some("1111111111111111111111111111111111111111")
        );
        assert_eq!(head_of(out, "refs/heads/feature"), None);
        assert_eq!(head_of("short\trefs/heads/main", "refs/heads/main"), None);
    }
}
