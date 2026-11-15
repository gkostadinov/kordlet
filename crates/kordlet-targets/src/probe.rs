//! Read-back probes: look at the world instead of trusting an acknowledgement (`ARCHITECTURE.md` 4.8).
//!
//! - [`RefProbe`]: `git ls-remote` for the remote ref's head. A matching commit hash fixes the tree, so the probe
//!   reports the tree only when it can read it, and the verdict confirms on an exact head.
//! - [`HealthProbe`]: an HTTP GET of the environment's health URL, reading the revision it reports. A 403 or a
//!   refused connection is reported as such; the verdict makes it `health_unverified`, never "the old revision
//!   serves".
//! - Pull requests need the GitHub read client of the controller; until it is wired here a PR expectation answers
//!   `effect.outcome_unknown`, which reconciles as unverifiable.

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

/// Picks the reference, pull request or health probe for an expectation and runs it.
pub fn observe<'a>(g: &'a LiveGrant, expect: &'a Expect) -> BoxFut<'a, Result<Observation, FailureCode>> {
    Box::pin(async move {
        match expect {
            Expect::Health { .. } => {
                let probe = HealthProbe::new().map_err(|_| unknown())?;
                probe.observe(g, expect).await
            }
            Expect::Ref { .. } => {
                let probe = RefProbe {
                    cwd: std::env::temp_dir(),
                };
                probe.observe(g, expect).await
            }
            Expect::Pr { .. } => Err(unknown()),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
