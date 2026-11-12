//! Custody isolation on the controller host (`ARCHITECTURE.md` 10.2).
//!
//! The controller records `custody_isolation`. It is `isolated` only when the custody store (the permit key, the
//! release key, metered API keys) and the eval directory belong to an OS user that no agent enrollment on this host
//! runs as, and no other user may enter them. Otherwise it is `shared_user`, and the controller then creates none
//! of the custody keys, issues no tier 2 or higher permit, signs no fleet release and holds no metered key.
//!
//! [`local_check`] is the part one host can answer by itself. The fleet-wide part, a canary job on every bypass
//! enrollment that must fail to read the store, also over that machine's ordinary SSH configuration, is run by the
//! controller (P3-02) and can only lower the result.
//!
//! This file is a frozen safety surface (`frozen.d/`).

use std::path::Path;

/// Whether custody is separated from every agent on this host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CustodyIsolation {
    /// The custody store and the eval directory belong to a user no agent runs as, and only that user may enter.
    Isolated,
    /// Anything else, including every case this check cannot decide.
    SharedUser,
}

/// Why a check answered `shared_user`. Safe to show; never holds a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SharedReason {
    /// A directory belongs to a user that an agent enrollment runs as.
    AgentOwnsStore,
    /// Group or other users may enter or read a directory.
    StoreNotPrivate,
    /// A directory is missing, a symlink, or not a directory.
    StoreMissing,
    /// The custody store and the eval directory belong to different users.
    OwnersDiffer,
    /// This platform has no owner and mode check here (Windows); isolation needs the fleet canary there.
    Unsupported,
}

/// The answer of [`local_check`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CustodyCheck {
    pub isolation: CustodyIsolation,
    pub reason: Option<SharedReason>,
}

impl CustodyCheck {
    fn shared(reason: SharedReason) -> CustodyCheck {
        CustodyCheck {
            isolation: CustodyIsolation::SharedUser,
            reason: Some(reason),
        }
    }
}

/// What the check needs to know about one directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirFacts {
    /// The owning uid, or `None` when the path is missing, a symlink or not a directory.
    pub owner: Option<u32>,
    /// The permission bits.
    pub mode: u32,
}

/// The decision, from facts alone: both directories exist, belong to one uid that is none of `agent_uids`, and
/// grant nothing to group or other users.
pub fn decide(store: DirFacts, eval: DirFacts, agent_uids: &[u32]) -> CustodyCheck {
    let (Some(store_owner), Some(eval_owner)) = (store.owner, eval.owner) else {
        return CustodyCheck::shared(SharedReason::StoreMissing);
    };
    if agent_uids.contains(&store_owner) || agent_uids.contains(&eval_owner) {
        return CustodyCheck::shared(SharedReason::AgentOwnsStore);
    }
    if store_owner != eval_owner {
        return CustodyCheck::shared(SharedReason::OwnersDiffer);
    }
    if store.mode & 0o077 != 0 || eval.mode & 0o077 != 0 {
        return CustodyCheck::shared(SharedReason::StoreNotPrivate);
    }
    CustodyCheck {
        isolation: CustodyIsolation::Isolated,
        reason: None,
    }
}

/// Checks the custody store and the eval directory on this host against the uids that agent enrollments here run
/// as. Never fails: anything it cannot establish counts as `shared_user`.
pub fn local_check(store_dir: &Path, eval_dir: &Path, agent_uids: &[u32]) -> CustodyCheck {
    #[cfg(unix)]
    {
        decide(facts(store_dir), facts(eval_dir), agent_uids)
    }
    #[cfg(not(unix))]
    {
        let _ = (store_dir, eval_dir, agent_uids);
        CustodyCheck::shared(SharedReason::Unsupported)
    }
}

#[cfg(unix)]
fn facts(path: &Path) -> DirFacts {
    use std::os::unix::fs::MetadataExt;
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() => DirFacts {
            owner: Some(meta.uid()),
            mode: meta.mode() & 0o7777,
        },
        _ => DirFacts { owner: None, mode: 0 },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(owner: u32, mode: u32) -> DirFacts {
        DirFacts {
            owner: Some(owner),
            mode,
        }
    }

    #[test]
    fn isolated_needs_a_private_store_of_a_non_agent_user() {
        let ok = decide(dir(600, 0o700), dir(600, 0o700), &[501, 502]);
        assert_eq!(
            ok,
            CustodyCheck {
                isolation: CustodyIsolation::Isolated,
                reason: None
            }
        );
        let cases = [
            (dir(501, 0o700), dir(600, 0o700), SharedReason::AgentOwnsStore),
            (dir(600, 0o700), dir(502, 0o700), SharedReason::AgentOwnsStore),
            (dir(600, 0o750), dir(600, 0o700), SharedReason::StoreNotPrivate),
            (dir(600, 0o700), dir(600, 0o701), SharedReason::StoreNotPrivate),
            (dir(600, 0o700), dir(601, 0o700), SharedReason::OwnersDiffer),
            (
                DirFacts { owner: None, mode: 0 },
                dir(600, 0o700),
                SharedReason::StoreMissing,
            ),
        ];
        for (store, eval, reason) in cases {
            assert_eq!(decide(store, eval, &[501, 502]), CustodyCheck::shared(reason));
        }
    }

    #[test]
    fn the_isolation_values_serialise_as_the_design_names_them() {
        assert_eq!(serde_json::to_value(CustodyIsolation::Isolated).unwrap(), "isolated");
        assert_eq!(
            serde_json::to_value(CustodyIsolation::SharedUser).unwrap(),
            "shared_user"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_store_owned_by_an_agent_user_is_shared() {
        use std::os::unix::fs::MetadataExt;
        let root = tempfile::tempdir().unwrap();
        let store = root.path().join("custody");
        let eval = root.path().join("eval");
        kordlet_proc::private_dir(&store).unwrap();
        kordlet_proc::private_dir(&eval).unwrap();
        let me = std::fs::metadata(&store).unwrap().uid();
        assert_eq!(
            local_check(&store, &eval, &[me]),
            CustodyCheck::shared(SharedReason::AgentOwnsStore)
        );
        let others: Vec<u32> = vec![me.wrapping_add(1)];
        assert_eq!(
            local_check(&store, &eval, &others).isolation,
            CustodyIsolation::Isolated
        );
        assert_eq!(
            local_check(&root.path().join("missing"), &eval, &others),
            CustodyCheck::shared(SharedReason::StoreMissing)
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_open_or_symlinked_store_is_shared() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let root = tempfile::tempdir().unwrap();
        let store = root.path().join("custody");
        let eval = root.path().join("eval");
        kordlet_proc::private_dir(&store).unwrap();
        kordlet_proc::private_dir(&eval).unwrap();
        let others = [std::fs::metadata(&store).unwrap().uid().wrapping_add(1)];
        std::fs::set_permissions(&eval, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            local_check(&store, &eval, &others),
            CustodyCheck::shared(SharedReason::StoreNotPrivate)
        );
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&store, &link).unwrap();
        assert_eq!(
            local_check(&link, &store, &others),
            CustodyCheck::shared(SharedReason::StoreMissing)
        );
    }
}
