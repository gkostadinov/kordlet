//! Reservation hooks and the per-job hub resource lock.
//!
//! A project may enroll a machine reservation (`reservation_command` and `release_command`, always together) and a
//! hub resource (`hub_resource`, a template over `{worker_id}`, `{project_id}`, `{run_id}`, `{job_id}`). Both are
//! taken before a job touches its checkout and fail closed: a reservation that is not granted stops the job, and a
//! hub lock the hub refuses lets another machine take the job (`worker_unavailable`). Both are released when the job
//! ends; a release that fails stops the worker for inspection instead of guessing. Before a lock is taken, the
//! locks this worker recorded and no longer holds are released; a lock it never recorded is never touched.
//!
//! Ported from `swarmhub/worker.py:458-469` (validation), `1849-1872` (acquire) and `2091-2108` (release).

use std::path::Path;
use std::time::Duration;

use kordlet_targets::worktree::deps::{CommandExec, CommandRequest};
use serde_json::Value;

use crate::execute::command_stage::{StageError, commands};
use crate::hub_bridge::{HubLocks, LockHub};

/// The bound on a reservation or release command.
pub const RESERVATION_TIMEOUT: Duration = Duration::from_secs(60);

/// Checks a project's reservation enrollment (v1 worker startup): both commands or neither, each a valid argv.
pub fn validate(local: &Value) -> Result<(), StageError> {
    let present = |key: &str| {
        local
            .get(key)
            .is_some_and(|v| !v.is_null() && v != &Value::Array(Vec::new()) && v != &Value::Bool(false))
    };
    for key in ["reservation_command", "release_command"] {
        if present(key) {
            commands(&Value::Array(vec![local[key].clone()]))?;
        }
    }
    if present("reservation_command") != present("release_command") {
        return Err(StageError::config(
            "Reservation and release commands must be configured together",
        ));
    }
    Ok(())
}

/// The identities a hub resource template may name.
#[derive(Debug, Clone, Copy)]
pub struct JobIds<'a> {
    pub worker_id: &'a str,
    pub project_id: &'a str,
    pub run_id: &'a str,
    pub job_id: &'a str,
}

/// Fills a hub resource template (Python `str.format` over the four names; `{{` and `}}` are literal braces).
pub fn resource_name(template: &str, ids: JobIds<'_>) -> Result<String, StageError> {
    let invalid = || StageError::config("Invalid hub resource template");
    let mut out = String::new();
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
                out.push('{');
            }
            '}' if chars.peek() == Some(&'}') => {
                chars.next();
                out.push('}');
            }
            '{' => {
                let name: String = chars.by_ref().take_while(|c| *c != '}').collect();
                out.push_str(match name.as_str() {
                    "worker_id" => ids.worker_id,
                    "project_id" => ids.project_id,
                    "run_id" => ids.run_id,
                    "job_id" => ids.job_id,
                    _ => return Err(invalid()),
                });
            }
            '}' => return Err(invalid()),
            c => out.push(c),
        }
    }
    Ok(out)
}

/// What a job holds and must give back.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Holds {
    /// The machine reservation was granted.
    pub reservation: bool,
    /// The hub resource this job asked for.
    pub resource: Option<String>,
}

/// The outcome of giving the holds back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Release {
    Clean,
    /// A release failed: the worker stops and the owner inspects.
    StopForInspection(String),
}

fn argv(local: &Value, key: &str) -> Option<Vec<String>> {
    let value = local.get(key)?;
    commands(&Value::Array(vec![value.clone()]))
        .ok()
        .map(|mut c| c.remove(0))
}

/// Takes the job's reservation and hub lock, in that order. The holds are returned also on failure, so the caller
/// always gives back what was taken.
pub fn acquire(
    local: &Value,
    root: &Path,
    ids: JobIds<'_>,
    exec: &dyn CommandExec,
    cancelled: &(dyn Fn() -> bool + Sync),
    hub: Option<&mut dyn LockHub>,
    locks: &HubLocks,
) -> (Holds, Result<(), StageError>) {
    let mut holds = Holds::default();
    if local.get("reservation_command").is_some_and(|v| !v.is_null()) {
        // Reservation commands live in local configuration and fail closed.
        let granted = argv(local, "reservation_command").is_some_and(|cmd| {
            exec.run(
                &CommandRequest::new(cmd, root, RESERVATION_TIMEOUT),
                &mut |_, _| {},
                cancelled,
            )
            .is_ok_and(|o| !o.failed())
        });
        if !granted {
            return (holds, Err(StageError::config("Machine reservation was not granted")));
        }
        holds.reservation = true;
    }
    let Some(template) = local
        .get("hub_resource")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
    else {
        return (holds, Ok(()));
    };
    let Some(hub) = hub else {
        return (
            holds,
            Err(StageError::config(
                "Hub resource enrollment requires a configured hub bridge",
            )),
        );
    };
    let resource = match resource_name(template, ids) {
        Ok(r) => r,
        Err(e) => return (holds, Err(e)),
    };
    holds.resource = Some(resource.clone());
    locks.release_stale(hub);
    if locks.record(&resource, true).is_err() {
        return (
            holds,
            Err(StageError::new(
                "Hub lock record is unavailable",
                "worker_unavailable",
                "runtime",
            )),
        );
    }
    if let Err(error) = hub.acquire(&resource) {
        // Another machine can take the job; the owner is needed only if none can.
        return (holds, Err(StageError::new(&error.0, "worker_unavailable", "runtime")));
    }
    (holds, Ok(()))
}

/// Gives back what [`acquire`] took: the hub lock if this worker holds it, then the reservation.
pub fn release(
    holds: &Holds,
    local: &Value,
    root: &Path,
    exec: &dyn CommandExec,
    hub: Option<&mut dyn LockHub>,
    locks: &HubLocks,
) -> Release {
    let mut outcome = Release::Clean;
    if let (Some(resource), Some(hub)) = (holds.resource.as_deref(), hub)
        && hub.owns(resource)
    {
        match hub.release(resource) {
            Ok(()) => {
                let _ = locks.record(resource, false);
            }
            Err(_) => {
                tracing::error!("hub lock release requires inspection; worker will stop");
                outcome = Release::StopForInspection("Hub lock release requires inspection".into());
            }
        }
    }
    if holds.reservation {
        let released = argv(local, "release_command").is_some_and(|cmd| {
            exec.run(
                &CommandRequest::new(cmd, root, RESERVATION_TIMEOUT),
                &mut |_, _| {},
                &|| false,
            )
            .is_ok_and(|o| !o.failed())
        });
        if !released {
            tracing::error!("machine reservation release requires inspection; worker will stop");
            outcome = Release::StopForInspection("Machine reservation release requires inspection".into());
        }
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub_bridge::HubError;
    use kordlet_targets::worktree::deps::{Channel, CommandOutcome, ExecError};
    use serde_json::json;
    use std::collections::BTreeSet;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeHub {
        owned: BTreeSet<String>,
        released: Vec<String>,
        refuse: bool,
        fail_release: bool,
    }

    impl LockHub for FakeHub {
        fn owns(&self, resource: &str) -> bool {
            self.owned.contains(resource)
        }
        fn acquire(&mut self, resource: &str) -> Result<(), HubError> {
            if self.refuse {
                return Err(HubError(
                    "Hub command rejected; no automatic mutation retry. Inspect hub state before retrying.".into(),
                ));
            }
            self.owned.insert(resource.to_string());
            Ok(())
        }
        fn release(&mut self, resource: &str) -> Result<(), HubError> {
            if self.fail_release {
                return Err(HubError("Hub unavailable".into()));
            }
            self.released.push(resource.to_string());
            self.owned.remove(resource);
            Ok(())
        }
    }

    struct Exec {
        codes: Mutex<Vec<i64>>,
        calls: Mutex<Vec<Vec<String>>>,
    }

    impl Exec {
        fn new(codes: &[i64]) -> Self {
            Exec {
                codes: Mutex::new(codes.to_vec()),
                calls: Mutex::default(),
            }
        }
    }

    impl CommandExec for Exec {
        fn run(
            &self,
            req: &CommandRequest,
            _: &mut dyn FnMut(Channel, &str),
            _: &(dyn Fn() -> bool + Sync),
        ) -> Result<CommandOutcome, ExecError> {
            self.calls.lock().unwrap().push(req.argv.clone());
            let code = self.codes.lock().unwrap().remove(0);
            Ok(CommandOutcome {
                returncode: Some(code),
                error: None,
                duration_s: 0.0,
            })
        }
    }

    const IDS: JobIds<'static> = JobIds {
        worker_id: "w",
        project_id: "demo",
        run_id: "run-1",
        job_id: "job-1",
    };

    fn project() -> Value {
        json!({"reservation_command": ["reserve"], "release_command": ["release"], "hub_resource": "kordlet:managed:{worker_id}:{project_id}"})
    }

    #[test]
    fn a_reservation_that_is_not_granted_fails_closed_before_any_lock() {
        let dir = tempfile::tempdir().unwrap();
        let locks = HubLocks::new(dir.path());
        let mut hub = FakeHub::default();
        let exec = Exec::new(&[1]);
        let (holds, result) = acquire(&project(), dir.path(), IDS, &exec, &|| false, Some(&mut hub), &locks);
        assert_eq!(result.unwrap_err().message, "Machine reservation was not granted");
        assert_eq!(holds, Holds::default());
        assert!(hub.owned.is_empty());
        assert!(validate(&json!({"reservation_command": ["reserve"]})).is_err());
        assert!(validate(&project()).is_ok());
    }

    #[test]
    fn a_refused_hub_lock_lets_another_machine_take_the_job_and_nothing_unheld_is_released() {
        let dir = tempfile::tempdir().unwrap();
        let locks = HubLocks::new(dir.path());
        let mut hub = FakeHub {
            refuse: true,
            ..Default::default()
        };
        let exec = Exec::new(&[0, 0]);
        let (holds, result) = acquire(&project(), dir.path(), IDS, &exec, &|| false, Some(&mut hub), &locks);
        let error = result.unwrap_err();
        assert_eq!(
            (error.reason.as_str(), error.category.as_str()),
            ("worker_unavailable", "runtime")
        );
        assert!(holds.reservation);
        assert_eq!(holds.resource.as_deref(), Some("kordlet:managed:w:demo"));
        assert_eq!(
            release(&holds, &project(), dir.path(), &exec, Some(&mut hub), &locks),
            Release::Clean
        );
        assert!(hub.released.is_empty());
        assert_eq!(exec.calls.lock().unwrap().last().unwrap(), &vec!["release".to_string()]);
    }

    #[test]
    fn a_failed_release_stops_the_worker_for_inspection() {
        let dir = tempfile::tempdir().unwrap();
        let locks = HubLocks::new(dir.path());
        let mut hub = FakeHub::default();
        let exec = Exec::new(&[0, 1]);
        let (holds, result) = acquire(&project(), dir.path(), IDS, &exec, &|| false, Some(&mut hub), &locks);
        result.unwrap();
        assert_eq!(locks.recorded(), vec!["kordlet:managed:w:demo".to_string()]);
        assert!(matches!(
            release(&holds, &project(), dir.path(), &exec, Some(&mut hub), &locks),
            Release::StopForInspection(_)
        ));
        assert!(locks.recorded().is_empty());
        let mut stuck = FakeHub {
            fail_release: true,
            ..Default::default()
        };
        stuck.owned.insert("kordlet:managed:w:demo".into());
        let holds = Holds {
            reservation: false,
            resource: Some("kordlet:managed:w:demo".into()),
        };
        assert!(matches!(
            release(&holds, &project(), dir.path(), &exec, Some(&mut stuck), &locks),
            Release::StopForInspection(_)
        ));
    }

    #[test]
    fn recorded_stale_locks_are_released_and_forgotten_but_held_or_foreign_ones_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let locks = HubLocks::new(dir.path());
        let mut hub = FakeHub::default();
        assert!(locks.release_stale(&mut hub).is_empty());
        locks.record("kordlet:managed:w:stale", true).unwrap();
        locks.record("kordlet:managed:w:held", true).unwrap();
        locks.record("kordlet:managed:w:other", true).unwrap();
        locks.record("kordlet:managed:w:other", false).unwrap();
        hub.owned.insert("kordlet:managed:w:held".into());
        hub.owned.insert("kordlet:managed:host-a:foreign".into());
        assert_eq!(
            locks.release_stale(&mut hub),
            vec!["kordlet:managed:w:stale".to_string()]
        );
        assert_eq!(hub.released, vec!["kordlet:managed:w:stale".to_string()]);
        assert_eq!(locks.recorded(), vec!["kordlet:managed:w:held".to_string()]);
        assert!(hub.owned.contains("kordlet:managed:host-a:foreign"));
    }

    #[test]
    fn resource_templates_name_only_the_job_identities() {
        let ids = IDS;
        assert_eq!(
            resource_name("lock:{project_id}:{run_id}:{job_id}{{x}}", ids).unwrap(),
            "lock:demo:run-1:job-1{x}"
        );
        assert!(resource_name("lock:{secret}", ids).is_err());
        assert!(resource_name("lock:}", ids).is_err());
    }
}
