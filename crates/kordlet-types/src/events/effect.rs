//! Events of the `effect` family. Not built yet; the read-back types the decider and the probes share are here.

use serde::{Deserialize, Serialize};

/// Events of the `effect` family. The variants arrive with the owning package.
#[derive(Debug, Clone, PartialEq)]
pub enum EffectEvent {}

/// What a confirmed effect must look like when read back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Expect {
    /// A remote ref pointing at `head` whose tree is `tree`; `before` is what it pointed at before.
    Ref {
        remote: String,
        name: String,
        head: String,
        tree: String,
        before: Option<String>,
    },
    /// A merged pull request with that merge commit.
    Pr {
        repo: String,
        number: u64,
        merge_commit: String,
    },
    /// The health URL reports `revision`; `previous` is the revision that served before.
    Health {
        url: String,
        revision: String,
        previous: Option<String>,
    },
}

/// What a probe saw.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Observation {
    Ref {
        head: Option<String>,
        tree: Option<String>,
    },
    Pr {
        found: bool,
        merged: bool,
        merge_commit: Option<String>,
    },
    Health {
        status: u16,
        revision: Option<String>,
    },
    /// The connection was refused or the probe could not run.
    Unreachable {
        detail: String,
    },
}

crate::empty_event_family!(EffectEvent);
