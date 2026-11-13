//! The disk governor of one node (`ARCHITECTURE.md` 4.12, P4-13). Flag `WarmWorktrees`.
//!
//! Each node has a byte budget for Kordlet's trees, a free-space floor, and protected paths it never touches (the
//! owner's own worktrees). When the trees pass the budget or free space falls under the floor, [`DiskGovernor::plan`]
//! answers what to do, in this order: finished card worktrees past retention; cold dependency and build caches by
//! last use; pool extras. A dirty retained checkout is never deleted by Kordlet: it is bundled with its untracked
//! files into the artifact store and listed for the owner, who alone deletes it. A plan that still leaves the node
//! short is a typed capacity wait with the numbers (`capacity.disk_low`), never a silent stop.
//!
//! The plan is pure: the caller lists the candidates and performs the actions.

use std::path::{Path, PathBuf};

/// What a candidate tree is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TreeKind {
    /// A card's worktree whose card finished, past retention.
    FinishedCard,
    DependencyCache,
    BuildCache,
    PoolExtra,
    /// A card's worktree still in use, a gate checkout in use, a landing worktree: never evicted.
    InUse,
}

/// One tree the governor may act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub path: PathBuf,
    pub kind: TreeKind,
    pub bytes: u64,
    /// Unix seconds of the last use.
    pub last_used: i64,
    /// Uncommitted or untracked work.
    pub dirty: bool,
}

/// What to do with a tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Delete(PathBuf),
    /// Bundle its work (untracked files included) into the artifact store and list it for the owner; keep it.
    BundleAndList(PathBuf),
}

/// The governor's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub actions: Vec<Action>,
    /// Bytes the deletions free.
    pub frees: u64,
    /// Still short after the plan: `capacity.disk_low` with the numbers.
    pub short: Option<String>,
}

/// The budget, the floor and the protected paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskGovernor {
    pub budget_bytes: u64,
    pub floor_bytes: u64,
    pub protected_paths: Vec<PathBuf>,
}

impl DiskGovernor {
    /// Whether a path is a protected path or inside one (or holds one: deleting a parent would touch it).
    pub fn protects(&self, path: &Path) -> bool {
        self.protected_paths
            .iter()
            .any(|p| path.starts_with(p) || p.starts_with(path))
    }

    /// What to evict so the trees fit the budget and free space stays above the floor. `used` is the bytes of all
    /// Kordlet trees, `free` the free bytes of the volume.
    pub fn plan(&self, candidates: &[Candidate], used: u64, free: u64) -> Plan {
        let over_budget = used.saturating_sub(self.budget_bytes);
        let under_floor = self.floor_bytes.saturating_sub(free);
        let mut need = over_budget.max(under_floor);
        let mut actions = Vec::new();
        let mut frees = 0;
        if need == 0 {
            return Plan {
                actions,
                frees,
                short: None,
            };
        }
        let mut order: Vec<&Candidate> = candidates
            .iter()
            .filter(|c| c.kind != TreeKind::InUse && !self.protects(&c.path))
            .collect();
        order.sort_by(|a, b| (a.kind, a.last_used, &a.path).cmp(&(b.kind, b.last_used, &b.path)));
        for c in order {
            if need == 0 {
                break;
            }
            if c.dirty {
                // Never deleted by Kordlet: kept for the owner, so it frees nothing.
                actions.push(Action::BundleAndList(c.path.clone()));
                continue;
            }
            actions.push(Action::Delete(c.path.clone()));
            frees += c.bytes;
            need = need.saturating_sub(c.bytes);
        }
        let short = (need > 0).then(|| {
            format!(
                "capacity.disk_low: {} MiB free, floor {} MiB; {} MiB used of a {} MiB budget; {} MiB more is needed",
                free / (1 << 20),
                self.floor_bytes / (1 << 20),
                used / (1 << 20),
                self.budget_bytes / (1 << 20),
                need.div_ceil(1 << 20)
            )
        });
        Plan { actions, frees, short }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    const MIB: u64 = 1 << 20;

    fn cand(path: &str, kind: TreeKind, mib: u64, last_used: i64, dirty: bool) -> Candidate {
        Candidate {
            path: PathBuf::from(path),
            kind,
            bytes: mib * MIB,
            last_used,
            dirty,
        }
    }

    fn governor() -> DiskGovernor {
        DiskGovernor {
            budget_bytes: 1000 * MIB,
            floor_bytes: 500 * MIB,
            protected_paths: vec![PathBuf::from("/owner/worktrees")],
        }
    }

    #[test]
    fn eviction_follows_the_order_and_keeps_dirty_work_for_the_owner() {
        let candidates = vec![
            cand("/k/pool/wt-03", TreeKind::PoolExtra, 100, 1, false),
            cand("/k/caches/deps/b", TreeKind::DependencyCache, 100, 50, false),
            cand("/k/caches/deps/a", TreeKind::DependencyCache, 100, 10, false),
            cand("/k/cards/c1", TreeKind::FinishedCard, 100, 90, true),
            cand("/k/cards/c2", TreeKind::FinishedCard, 100, 99, false),
            cand("/k/cards/c3", TreeKind::InUse, 100, 1, false),
        ];
        let plan = governor().plan(&candidates, 1250 * MIB, 10_000 * MIB);
        assert_eq!(
            plan.actions,
            [
                Action::BundleAndList("/k/cards/c1".into()),
                Action::Delete("/k/cards/c2".into()),
                Action::Delete("/k/caches/deps/a".into()),
                Action::Delete("/k/caches/deps/b".into()),
            ]
        );
        assert_eq!(plan.frees, 300 * MIB);
        assert!(plan.short.is_none());
        // Under the floor with nothing left to free: a typed wait with the numbers.
        let plan = governor().plan(
            &[cand("/k/cards/c3", TreeKind::InUse, 100, 1, false)],
            100 * MIB,
            100 * MIB,
        );
        assert!(
            plan.short
                .as_deref()
                .is_some_and(|s| s.starts_with("capacity.disk_low: 100 MiB free"))
        );
    }

    proptest! {
        /// Whatever the candidates and the pressure, nothing under (or above) a protected path is ever an action,
        /// nothing in use is touched, and nothing dirty is deleted.
        #[test]
        fn protected_paths_are_never_touched(
            entries in proptest::collection::vec((0usize..6, 0u8..5, 1u64..500, 0i64..100, any::<bool>()), 0..40),
            used in 0u64..5000,
            free in 0u64..2000,
        ) {
            let roots = ["/owner/worktrees/app", "/owner/worktrees", "/owner", "/k/cards", "/k/caches/deps", "/k/pool"];
            let kinds = [TreeKind::FinishedCard, TreeKind::DependencyCache, TreeKind::BuildCache, TreeKind::PoolExtra, TreeKind::InUse];
            let candidates: Vec<Candidate> = entries
                .iter()
                .enumerate()
                .map(|(n, (root, kind, mib, last, dirty))| cand(&format!("{}/t{n}", roots[*root]), kinds[*kind as usize], *mib, *last, *dirty))
                .collect();
            let g = governor();
            let plan = g.plan(&candidates, used * MIB, free * MIB);
            for action in &plan.actions {
                let (path, deleted) = match action {
                    Action::Delete(p) => (p, true),
                    Action::BundleAndList(p) => (p, false),
                };
                prop_assert!(!g.protects(path), "touched {}", path.display());
                let c = candidates.iter().find(|c| &c.path == path).expect("a candidate");
                prop_assert!(c.kind != TreeKind::InUse);
                prop_assert!(!(deleted && c.dirty));
            }
        }
    }
}
