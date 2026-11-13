//! Who may read which memory (`ARCHITECTURE.md` 6, P6-01). This file is a frozen safety surface (`frozen.d/`).
//!
//! A session reads global memory, its own project, its machine or target, and its task. The owner reads everything.
//! Another project's memory is readable only through a digest-bound grant: a grant names the project and the digest
//! of what it allows, so a grant cannot be stretched to other content (the pattern of v1's private history,
//! `swarmhub/private_history.py:86-109`).

/// A memory scope.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Scope {
    Global,
    Project(String),
    Machine(String),
    Target(String),
    Task(String),
}

impl Scope {
    /// The stored form: `global`, `project:<id>`, `machine:<id>`, `target:<id>`, `task:<id>`.
    pub fn key(&self) -> String {
        match self {
            Scope::Global => "global".into(),
            Scope::Project(p) => format!("project:{p}"),
            Scope::Machine(m) => format!("machine:{m}"),
            Scope::Target(t) => format!("target:{t}"),
            Scope::Task(t) => format!("task:{t}"),
        }
    }

    pub fn parse(key: &str) -> Option<Scope> {
        if key == "global" {
            return Some(Scope::Global);
        }
        let (kind, id) = key.split_once(':')?;
        let id = id.to_string();
        Some(match kind {
            "project" => Scope::Project(id),
            "machine" => Scope::Machine(id),
            "target" => Scope::Target(id),
            "task" => Scope::Task(id),
            _ => return None,
        })
    }
}

/// A grant to read another project's memory, bound to the digest of what it allows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    pub project: String,
    pub digest: String,
}

/// Who reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Principal {
    Owner,
    Session {
        project: String,
        machine: String,
        target: String,
        task: String,
        grants: Vec<Grant>,
    },
}

/// Why a read was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("memory of {0} is outside this session's scope")]
pub struct Denied(pub String);

/// Checks a read of `scope`; `digest` is the digest of the content asked for, which a grant must match.
pub fn check(principal: &Principal, scope: &Scope, digest: Option<&str>) -> Result<(), Denied> {
    let Principal::Session {
        project,
        machine,
        target,
        task,
        grants,
    } = principal
    else {
        return Ok(());
    };
    let own = match scope {
        Scope::Global => true,
        Scope::Project(p) => p == project,
        Scope::Machine(m) => m == machine,
        Scope::Target(t) => t == target,
        Scope::Task(t) => t == task,
    };
    if own {
        return Ok(());
    }
    if let (Scope::Project(p), Some(d)) = (scope, digest)
        && grants.iter().any(|g| &g.project == p && g.digest == d)
    {
        return Ok(());
    }
    Err(Denied(scope.key()))
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(grants: Vec<Grant>) -> Principal {
        Principal::Session {
            project: "demo".into(),
            machine: "mac".into(),
            target: "demo#main".into(),
            task: "card-1".into(),
            grants,
        }
    }

    #[test]
    fn a_session_reads_its_own_scopes_and_another_project_only_through_a_digest_bound_grant() {
        let s = session(vec![]);
        for scope in [
            Scope::Global,
            Scope::Project("demo".into()),
            Scope::Machine("mac".into()),
            Scope::Task("card-1".into()),
        ] {
            assert_eq!(check(&s, &scope, None), Ok(()), "{scope:?}");
        }
        let other = Scope::Project("secret".into());
        assert!(check(&s, &other, Some("d1")).is_err());
        let granted = session(vec![Grant {
            project: "secret".into(),
            digest: "d1".into(),
        }]);
        assert_eq!(check(&granted, &other, Some("d1")), Ok(()));
        assert!(
            check(&granted, &other, Some("d2")).is_err(),
            "the grant is bound to its digest"
        );
        assert!(check(&granted, &other, None).is_err());
        assert_eq!(check(&Principal::Owner, &other, None), Ok(()));
        assert_eq!(Scope::parse(&other.key()), Some(other));
    }
}
