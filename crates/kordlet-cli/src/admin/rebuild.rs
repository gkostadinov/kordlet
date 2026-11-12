//! `kordlet admin rebuild`: rebuilds entity documents from the journal.
//!
//! The entity documents and the index tables are a projection of the event journal: the controller folds each event
//! into them with `kordlet_domain::apply` as it commits it. This command clears them and folds every event again, in
//! one writer transaction, then compares what it built with what was there. A difference means the live documents had
//! drifted from the journal, and the rebuilt ones are the truth. Leases, worker contact times and the other state
//! that is not journaled (`lease_state`, `worker_liveness`, `volatile`) are neither read nor changed. The command
//! needs the data directory to itself: it refuses while a controller runs.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{ArgMatches, Command};
use kordlet_types::EntityDoc;
use serde_json::json;

use crate::config::{self, Failure};
use crate::controller;

/// What a rebuild did and found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// Events folded.
    pub events: i64,
    /// Documents after the rebuild.
    pub documents: i64,
    /// Documents before the rebuild.
    pub before: usize,
    /// The documents that differ, as `kind/id: how`.
    pub differences: Vec<String>,
}

/// The documents that differ between two listings.
fn differences(before: &[EntityDoc], after: &[EntityDoc]) -> Vec<String> {
    let key = |d: &EntityDoc| (d.kind.as_str().to_string(), d.id.clone());
    let old: BTreeMap<_, _> = before.iter().map(|d| (key(d), d)).collect();
    let new: BTreeMap<_, _> = after.iter().map(|d| (key(d), d)).collect();
    let mut out = Vec::new();
    for (k, doc) in &old {
        match new.get(k) {
            None => out.push(format!("{}/{}: not in the journal's fold", k.0, k.1)),
            Some(rebuilt) if rebuilt.doc != doc.doc || rebuilt.status != doc.status => {
                out.push(format!("{}/{}: differs", k.0, k.1));
            }
            Some(_) => {}
        }
    }
    for k in new.keys() {
        if !old.contains_key(k) {
            out.push(format!("{}/{}: missing from the live documents", k.0, k.1));
        }
    }
    out
}

/// Rebuilds the documents of the journal in `data_dir`, which the caller holds the lock of.
pub fn rebuild_dir(data_dir: &Path, head_key: Option<Vec<u8>>) -> Result<Outcome, Failure> {
    if !data_dir.join(kordlet_journal::db::JOURNAL_FILE).is_file() {
        return Err(Failure(format!("there is no journal in {}", data_dir.display())));
    }
    let clock = Arc::new(kordlet_proc::clock::SystemClock);
    let journal = controller::open_journal(data_dir, clock, head_key, 0)?;
    let readers = journal.readers();
    let before = readers.all_entities()?;
    let report = journal.rebuild(kordlet_controller::writer_loop::rebuild_fold)?;
    let after = readers.all_entities()?;
    drop(readers);
    journal.close();
    Ok(Outcome {
        events: report.events,
        documents: report.documents,
        before: before.len(),
        differences: differences(&before, &after),
    })
}

/// The `rebuild` command.
pub fn command() -> Command {
    config::target_args(Command::new("rebuild")).about("Rebuild entity documents from the journal")
}

fn rebuild(matches: &ArgMatches) -> Result<(), Failure> {
    let target = config::target(matches)?;
    let grant = kordlet_net::LiveGrant::issue("admin rebuild");
    let head_key = match &target.config {
        Some(c) => c.head_key(&grant)?,
        None => None,
    };
    let _lock = controller::lock_data_dir(&target.data_dir)?;
    let outcome = rebuild_dir(&target.data_dir, head_key)?;
    let equal = outcome.differences.is_empty();
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "events": outcome.events,
            "documents": outcome.documents,
            "documents_before": outcome.before,
            "equal_to_live": equal,
            "differences": outcome.differences,
        }))?
    );
    if equal {
        Ok(())
    } else {
        Err(Failure(
            "the rebuilt documents differ from the live ones; the rebuilt ones are now in place".to_string(),
        ))
    }
}

/// Runs the `rebuild` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    config::finish("rebuild", rebuild(matches))
}

#[cfg(test)]
mod tests {
    use kordlet_domain::command::operator::Cmd as OperatorCmd;
    use kordlet_domain::{Actor, Command as DomainCommand, Submission};
    use serde_json::{Map, Value};

    use super::*;
    use crate::controller::test_support;

    fn doc(kind: &'static str, id: &str, value: Value) -> EntityDoc {
        EntityDoc {
            kind: kordlet_types::EntityKind::new(kind),
            id: id.to_string(),
            rev: 1,
            status: None,
            doc: value,
        }
    }

    #[test]
    fn differences_name_each_document_once() {
        let a = [doc("card", "1", json!({"x": 1})), doc("card", "2", json!({"x": 2}))];
        let b = [doc("card", "1", json!({"x": 1})), doc("card", "3", json!({"x": 3}))];
        assert_eq!(
            differences(&a, &b),
            [
                "card/2: not in the journal's fold",
                "card/3: missing from the live documents"
            ]
        );
        let changed = [doc("card", "1", json!({"x": 9}))];
        assert_eq!(differences(&a[..1], &changed), ["card/1: differs"]);
        assert!(differences(&a, &a).is_empty());
    }

    /// Runs a controller on `dir`, has it decide a few commands and stops it again.
    async fn commit_some_work(dir: &Path) {
        let run_dir = dir.join("run");
        let handle = test_support::start(&dir.join("data"), &run_dir);
        let pause = |paused: bool| {
            let mut body = Map::new();
            body.insert("paused".into(), Value::Bool(paused));
            Submission::new(
                DomainCommand::Operator(OperatorCmd::Control { body }),
                Actor::new("owner"),
            )
        };
        handle.submit(pause(true)).await.expect("paused");
        handle.submit(pause(false)).await.expect("resumed");
        handle.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_rebuilt_documents_equal_the_live_ones() {
        let dir = tempfile::tempdir().expect("temp dir");
        commit_some_work(dir.path()).await;
        let data = dir.path().join("data");
        let outcome = tokio::task::spawn_blocking(move || rebuild_dir(&data, None))
            .await
            .expect("joined")
            .expect("rebuild");
        assert!(outcome.events > 0, "the journal has events: {outcome:?}");
        assert!(outcome.differences.is_empty(), "{:?}", outcome.differences);
        assert_eq!(outcome.documents as usize, outcome.before);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_planted_stale_document_is_reported_and_replaced() {
        let dir = tempfile::tempdir().expect("temp dir");
        commit_some_work(dir.path()).await;
        let data = dir.path().join("data");
        {
            let journal = test_support::journal(&data, Arc::new(kordlet_proc::clock::SystemClock));
            let stale = doc("test_stale", "ghost", json!({"id": "ghost"}));
            journal
                .writer()
                .submit(move |tx| tx.put_entity(&stale))
                .wait()
                .expect("planted");
            journal.close();
        }
        let again = data.clone();
        let outcome = tokio::task::spawn_blocking(move || rebuild_dir(&data, None))
            .await
            .expect("joined")
            .expect("rebuild");
        assert_eq!(outcome.differences, ["test_stale/ghost: not in the journal's fold"]);
        let second = tokio::task::spawn_blocking(move || rebuild_dir(&again, None))
            .await
            .expect("joined")
            .expect("rebuild");
        assert!(second.differences.is_empty(), "the rebuilt documents are in place now");
    }

    #[test]
    fn a_missing_journal_is_not_created() {
        let dir = tempfile::tempdir().expect("temp dir");
        let error = rebuild_dir(&dir.path().join("typo"), None).unwrap_err();
        assert!(error.0.contains("no journal"), "{}", error.0);
        assert!(!dir.path().join("typo").exists());
    }
}
