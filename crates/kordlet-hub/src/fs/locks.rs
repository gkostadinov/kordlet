//! Locks of the hub-v1 tree (R:agent-hub section 5). A frozen safety surface.
//!
//! Exclusion is directory creation, as in the reference: the task and `messages/` `.mutation` locks, `claim/`,
//! `resources/<sha256>/` and `registry/<id>.registration/`. Nothing here ever removes a lock it did not take: a
//! held lock is reported, never stolen.
//!
//! * [`Mutation`] takes `<dir>/.mutation`, retrying every 100 ms until its wait runs out ("Task is busy or
//!   interrupted; inspect .mutation, do not steal a live lock"), and removes it when dropped. The directory stays
//!   empty, as the reference expects (it removes its own lock with `rmdir`).
//! * [`held`] turns the `FileExistsError` of a lock directory into the same error plus `holder`, `since` and
//!   `stale`: the holder's record when the lock has one (`owner.json`), the lock's age otherwise. `stale` is a hint
//!   for the operator (an old lock, or a holder whose registration is not recent); it never permits taking it.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::layout::{HubError, Json, check_cancel, iso, mkdir, now_us, read_json};

/// The reference's wait for a task or `messages/` lock.
pub const MUTATION_WAIT: Duration = Duration::from_secs(8);
/// How often a held lock is tried again.
pub const RETRY: Duration = Duration::from_millis(100);
/// A lock older than this is reported stale (it is still never taken).
pub const STALE_AFTER_S: i64 = 24 * 3600;
/// The text of a lock that stayed held for the whole wait.
pub const BUSY: &str = "Task is busy or interrupted; inspect .mutation, do not steal a live lock";

/// A held `.mutation` lock; released when dropped.
#[derive(Debug)]
pub struct Mutation {
    lock: PathBuf,
}

impl Mutation {
    /// Takes `<dir>/.mutation`, waiting up to `wait`. Any error but "exists" is returned at once (a missing
    /// directory, a permission error), as the reference does.
    pub fn take(dir: &Path, wait: Duration) -> Result<Mutation, HubError> {
        let lock = dir.join(".mutation");
        let deadline = Instant::now() + wait;
        loop {
            match mkdir(&lock) {
                Ok(()) => return Ok(Mutation { lock }),
                Err(e) if e.exists() => {
                    check_cancel()?;
                    if Instant::now() >= deadline {
                        return Err(HubError::value(BUSY));
                    }
                    std::thread::sleep(RETRY);
                }
                Err(e) => return Err(e),
            }
        }
    }
}

impl Drop for Mutation {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.lock);
    }
}

/// The error of a lock directory that exists, with who holds it: `holder` (the agent in `<lock>/owner.json`, or
/// `null` when the lock records none), `since` (the record's time, or the directory's age), and `stale`.
/// `recent` says whether an agent's registration is recent (heartbeat under 600 s and not offline).
pub fn held(error: HubError, lock: &Path, recent: &dyn Fn(&str) -> bool) -> HubError {
    if !error.exists() {
        return error;
    }
    let record = read_json(&lock.join("owner.json")).ok();
    let holder = record
        .as_ref()
        .and_then(|r| r.as_obj())
        .and_then(|o| o.get("agent"))
        .cloned()
        .unwrap_or(Json::Null);
    let recorded_at = record
        .as_ref()
        .and_then(|r| r.as_obj())
        .and_then(|o| o.get("at").or_else(|| o.get("claimed_at")))
        .and_then(Json::as_str)
        .and_then(kordlet_types::time::parse_rfc3339)
        .map(|t| t.0);
    let made_at = std::fs::metadata(lock)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_micros()).ok());
    let since_us = recorded_at.or(made_at);
    let old = since_us.is_some_and(|t| now_us() - t > STALE_AFTER_S * 1_000_000);
    let absent = holder.as_str().is_some_and(|a| !recent(a));
    HubError::Held {
        error: Box::new(error),
        holder,
        since: since_us.map_or(Json::Null, |t| Json::Str(iso(t))),
        stale: old || absent,
    }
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
    use crate::fs::layout::{obj, s, write_json};

    #[test]
    fn a_mutation_lock_waits_then_reports_busy_and_never_takes_a_held_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let first = Mutation::take(tmp.path(), MUTATION_WAIT).unwrap();
        let started = Instant::now();
        let second = Mutation::take(tmp.path(), Duration::from_millis(250));
        assert_eq!(second.err(), Some(HubError::value(BUSY)));
        assert!(started.elapsed() >= Duration::from_millis(250));
        assert!(tmp.path().join(".mutation").is_dir(), "the held lock is untouched");
        drop(first);
        assert!(!tmp.path().join(".mutation").exists(), "released on drop");
        assert!(Mutation::take(tmp.path(), Duration::ZERO).is_ok());
        assert!(
            Mutation::take(&tmp.path().join("missing"), MUTATION_WAIT)
                .unwrap_err()
                .not_found(),
            "a missing directory fails at once"
        );
    }

    #[test]
    fn a_held_lock_reports_its_holder_and_whether_it_looks_stale() {
        let tmp = tempfile::tempdir().unwrap();
        let lock = tmp.path().join("res");
        std::fs::create_dir(&lock).unwrap();
        write_json(
            &lock.join("owner.json"),
            &obj(vec![
                ("resource", s("p:c")),
                ("agent", s("a1")),
                ("at", s("2020-01-01T00:00:00+00:00")),
            ]),
        )
        .unwrap();
        let exists = mkdir(&lock).unwrap_err();
        let HubError::Held {
            error,
            holder,
            since,
            stale,
        } = held(exists.clone(), &lock, &|_| true)
        else {
            panic!("not reported as held");
        };
        assert_eq!(*error, exists);
        assert_eq!(holder, s("a1"));
        assert_eq!(since, s("2020-01-01T00:00:00+00:00"));
        assert!(stale, "years old");
        assert_eq!(
            held(HubError::value("other"), &lock, &|_| true),
            HubError::value("other"),
            "only an existing lock is annotated"
        );
        assert!(lock.join("owner.json").is_file(), "nothing was removed");
    }
}
