//! P3-05: the flip, step by step, against v1 databases built by v1's own code.

mod p1_13_support;

use std::path::Path;
use std::time::Duration;

use kordlet_compat_v1::flip::{self, FlipError, FlipOpts, FlipState, Hooks, RunningJob, Step};
use kordlet_compat_v1::manifest;
use kordlet_journal::db::{self, Mode};
use kordlet_types::TsUs;

use p1_13_support::*;

/// A fault planted when a step completes; it may move the clock.
type Fault = (Step, Box<dyn FnMut(&mut u64)>);

/// Scripted hooks: records every call, moves a fake clock, and can plant faults.
#[derive(Default)]
struct Script {
    calls: Vec<String>,
    clock_ms: u64,
    jobs: Vec<RunningJob>,
    /// The running jobs finish once the clock passes this.
    jobs_done_at_ms: Option<u64>,
    fail_preflight: bool,
    fail_bind: bool,
    /// Runs when a step completes.
    on: Option<Fault>,
}

impl Hooks for Script {
    fn preflight(&mut self) -> Result<String, String> {
        self.calls.push("preflight".into());
        if self.fail_preflight {
            Err("the disk is short".into())
        } else {
            Ok("enough disk".into())
        }
    }
    fn pause_v1(&mut self) -> Result<(), String> {
        self.calls.push("pause".into());
        Ok(())
    }
    fn resume_v1(&mut self) -> Result<(), String> {
        self.calls.push("resume".into());
        Ok(())
    }
    fn running_jobs(&mut self) -> Result<Vec<RunningJob>, String> {
        if self.jobs_done_at_ms.is_some_and(|t| self.clock_ms >= t) {
            self.jobs.clear();
        }
        Ok(self.jobs.clone())
    }
    fn stop_v1(&mut self) -> Result<(), String> {
        self.calls.push("stop_v1".into());
        Ok(())
    }
    fn start_v1(&mut self) -> Result<(), String> {
        self.calls.push("start_v1".into());
        Ok(())
    }
    fn release(&mut self) {
        self.calls.push("release".into());
    }
    fn bind_rust(&mut self) -> Result<(), String> {
        self.calls.push("bind".into());
        if self.fail_bind {
            self.fail_bind = false;
            Err("the port is taken".into())
        } else {
            Ok(())
        }
    }
    fn now_ms(&mut self) -> u64 {
        self.clock_ms
    }
    fn sleep(&mut self, d: Duration) {
        self.clock_ms += d.as_millis() as u64;
    }
    fn observe(&mut self, step: Step) {
        if let Some((at, f)) = &mut self.on
            && *at == step
        {
            f(&mut self.clock_ms);
        }
    }
}

fn pin(data: &Path) {
    let source = data.join(flip::PINNED_SOURCE).join("swarmhub");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("__main__.py"), "# the pinned v1 tree\n").unwrap();
}

fn opts(v1: &V1Data) -> FlipOpts {
    FlipOpts {
        v1_db: v1.db(),
        wait_bound: Duration::from_secs(60),
        swap_budget: Duration::from_secs(45),
        dry_run: false,
        import: import_opts(),
        holder: "controller:host-a".into(),
        now: TsUs(T0 + 5_000_000),
    }
}

fn setup() -> (V1Data, tempfile::TempDir, kordlet_journal::Journal) {
    let v1 = V1Data::build(&[]);
    let dir = tempfile::tempdir().unwrap();
    let j = journal(dir.path());
    pin(dir.path());
    (v1, dir, j)
}

/// Writes one artifact the way v1's `upload_artifact` does: the payload, then its metadata JSON. Returns the
/// metadata.
fn v1_artifact(v1: &V1Data, id: &str, suffix: &str, raw: &[u8]) -> serde_json::Value {
    let dir = v1.data().join("artifacts");
    std::fs::create_dir_all(&dir).unwrap();
    let storage_suffix = if suffix == ".json" { ".payload" } else { suffix };
    let meta = serde_json::json!({
        "id": id, "name": format!("out{suffix}"),
        "sha256": kordlet_journal::cas::Sha256::of(raw).hex(), "size": raw.len(),
        "run_id": "run-1", "project": "demo", "job_id": "job-test", "worker_id": "worker-1",
        "created_at": 1_800_000_000.25, "kind": if suffix == ".bundle" { "git_bundle" } else { "text" },
        "mime": "application/octet-stream", "suffix": suffix, "machine": "mac-1", "storage_suffix": storage_suffix,
    });
    std::fs::write(dir.join(format!("{id}{storage_suffix}")), raw).unwrap();
    std::fs::write(dir.join(format!("{id}.json")), serde_json::to_vec(&meta).unwrap()).unwrap();
    meta
}

mod tests {
    mod flip {
        use super::super::*;

        #[test]
        fn a_flip_runs_every_step_takes_authority_and_leaves_the_original_read_only() {
            let (v1, dir, j) = setup();
            let running = v1.info["running_job"].as_str().unwrap().to_string();
            let mut hooks = Script {
                jobs: vec![RunningJob {
                    id: running.clone(),
                    stage: "implement".into(),
                    critical: false,
                }],
                ..Script::default()
            };
            let before = std::fs::read(v1.db()).unwrap();
            let report = flip::run(j.clone(), &opts(&v1), &mut hooks).unwrap();
            assert_eq!(report.state.done, Step::ALL.to_vec());
            assert_eq!(report.state.epoch, Some(1));
            assert_eq!(
                report.state.carried,
                std::slice::from_ref(&running),
                "a job past the bound is carried, not cancelled"
            );
            assert_eq!(
                hooks.calls,
                ["preflight", "pause", "stop_v1", "release", "bind"],
                "the data directory is let go before the Rust controller starts on it"
            );
            assert!(hooks.clock_ms >= 60_000, "the flip waited out the bound");
            assert_eq!(j.readers().epoch().unwrap(), 1);
            // The carried job's lease came across with it.
            assert!(j.readers().lease(&running).unwrap().is_some());
            // And the journal knows the flip carried it, with the epoch and the window in which a transport failure of its
            // worker is the swap's: the acquire plus v1's lease and the swap budget.
            let record = j
                .readers()
                .entity(
                    kordlet_domain::failure_routing::FLIP_KIND,
                    kordlet_domain::failure_routing::CARRIED_ID,
                )
                .unwrap()
                .expect("the carried record");
            assert_eq!(record.doc["jobs"], serde_json::json!([running]));
            assert_eq!(record.doc["epoch"], serde_json::json!(1));
            // Taken when authority was, after the pause waited its bound, not when the command started.
            let acquired = T0 + 5_000_000 + hooks.clock_ms as i64 * 1000;
            assert_eq!(record.doc["acquired_at_us"], serde_json::json!(acquired));
            assert_eq!(record.doc["until_us"], serde_json::json!(acquired + 300 * 1_000_000));
            assert!(record.doc["attempts"][&running].is_i64(), "the attempt it carried");
            // The mirror equals the original, which was never written.
            let mirror = db::open(&report.mirror, Mode::ReadOnly, pragmas()).unwrap();
            let original = manifest::build(&v1.conn()).unwrap().0;
            assert!(manifest::build(&mirror).unwrap().0.differences(&original).is_empty());
            assert_eq!(std::fs::read(v1.db()).unwrap(), before);
            // A Python controller started on the original now fails loudly.
            assert!(std::fs::metadata(v1.db()).unwrap().permissions().readonly());
            let python = std::env::var("KORDLET_PYTHON").unwrap_or_else(|_| "python3".to_string());
            let out = std::process::Command::new(python)
                .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/p1_13_v1_db.py"))
                .args(["mutate", v1.data().to_str().unwrap()])
                .env("PYTHONDONTWRITEBYTECODE", "1")
                .output()
                .unwrap();
            assert!(!out.status.success(), "v1 wrote to a read-only database");
            // Run again: nothing is left to do and authority is not taken twice.
            let again = flip::run(j.clone(), &opts(&v1), &mut Script::default()).unwrap();
            assert_eq!(again.state.epoch, Some(1));
            assert_eq!(j.readers().epoch().unwrap(), 1);
            let _ = dir;
        }

        // A pause that waits longer than the carried window still leaves the window open after the acquire: its start is
        // read when authority is taken, not when the command started, and the authority event carries the same time.
        #[test]
        fn a_long_pause_still_opens_the_carried_window_at_the_acquire() {
            let (v1, dir, j) = setup();
            let running = v1.info["running_job"].as_str().unwrap().to_string();
            let mut hooks = Script {
                jobs: vec![RunningJob {
                    id: running.clone(),
                    stage: "implement".into(),
                    critical: false,
                }],
                ..Script::default()
            };
            let long = FlipOpts {
                wait_bound: Duration::from_secs(600),
                ..opts(&v1)
            };
            let report = flip::run(j.clone(), &long, &mut hooks).unwrap();
            assert_eq!(report.state.carried, std::slice::from_ref(&running));
            assert!(hooks.clock_ms >= 600_000, "the pause waited its bound");
            let record = j
                .readers()
                .entity(
                    kordlet_domain::failure_routing::FLIP_KIND,
                    kordlet_domain::failure_routing::CARRIED_ID,
                )
                .unwrap()
                .expect("the carried record");
            let acquired = record.doc["acquired_at_us"].as_i64().unwrap();
            assert!(acquired >= T0 + 5_000_000 + 600 * 1_000_000, "{acquired}");
            assert!(record.doc["until_us"].as_i64().unwrap() > acquired + 299 * 1_000_000);
            let authority = j
                .readers()
                .events_after(0, 100_000)
                .unwrap()
                .into_iter()
                .find(|e| e.kind == "system.authority_acquired")
                .expect("the authority event");
            assert_eq!(
                authority.ts.0, acquired,
                "the authority event is journaled at the acquire too"
            );
            let _ = dir;
        }

        #[test]
        fn a_critical_job_is_waited_for_past_the_bound() {
            let (v1, _dir, j) = setup();
            let mut hooks = Script {
                jobs: vec![RunningJob {
                    id: "job-publish".into(),
                    stage: "publish".into(),
                    critical: true,
                }],
                jobs_done_at_ms: Some(90_000),
                ..Script::default()
            };
            let report = flip::run(j.clone(), &opts(&v1), &mut hooks).unwrap();
            assert!(report.state.carried.is_empty());
            assert!(hooks.clock_ms >= 90_000);
        }

        #[test]
        fn a_failed_preflight_stops_before_v1_is_paused() {
            let (v1, dir, j) = setup();
            let mut hooks = Script {
                fail_preflight: true,
                ..Script::default()
            };
            assert!(matches!(
                flip::run(j.clone(), &opts(&v1), &mut hooks),
                Err(FlipError::Refused {
                    step: Step::Preflight,
                    ..
                })
            ));
            assert_eq!(hooks.calls, ["preflight"]);
            // Without the pinned v1 tree nothing is asked at all.
            std::fs::remove_dir_all(dir.path().join(flip::PINNED_SOURCE)).unwrap();
            let mut hooks = Script::default();
            assert!(flip::run(j.clone(), &opts(&v1), &mut hooks).is_err());
            assert!(hooks.calls.is_empty());
        }

        #[test]
        fn a_manifest_mismatch_after_the_import_aborts_and_starts_v1_again_untouched() {
            let (v1, dir, j) = setup();
            let data = v1.data();
            let mut hooks = Script {
                // v1 was not really stopped: it writes after the import.
                on: Some((
                    Step::Import,
                    Box::new(move |_| {
                        python(&["mutate", data.to_str().unwrap()]);
                    }),
                )),
                ..Script::default()
            };
            let result = flip::run(j.clone(), &opts(&v1), &mut hooks);
            assert!(
                matches!(result, Err(FlipError::Aborted { step: Step::Import, .. })),
                "{result:?}"
            );
            let tail: Vec<&str> = hooks.calls.iter().rev().take(2).rev().map(String::as_str).collect();
            assert_eq!(tail, ["start_v1", "resume"], "v1 starts again and is no longer paused");
            assert_eq!(j.readers().epoch().unwrap(), 0, "no authority was taken");
            assert!(!std::fs::metadata(v1.db()).unwrap().permissions().readonly());
            // An aborted record is a fresh start next time.
            assert!(FlipState::load(dir.path()).done.is_empty());
        }

        #[test]
        fn a_swap_over_its_budget_aborts_before_authority() {
            let (v1, _dir, j) = setup();
            let mut hooks = Script {
                on: Some((Step::Mirror, Box::new(|clock: &mut u64| *clock += 46_000))),
                ..Script::default()
            };
            let result = flip::run(j.clone(), &opts(&v1), &mut hooks);
            assert!(
                matches!(
                    result,
                    Err(FlipError::Aborted {
                        step: Step::Acquire,
                        ..
                    })
                ),
                "{result:?}"
            );
            let tail: Vec<&str> = hooks.calls.iter().rev().take(2).rev().map(String::as_str).collect();
            assert_eq!(tail, ["start_v1", "resume"], "v1 starts again and is no longer paused");
            assert_eq!(j.readers().epoch().unwrap(), 0);
        }

        #[test]
        fn rows_only_in_the_wal_reach_the_mirror() {
            let (v1, _dir, j) = setup();
            // A v1 process killed by SIGTERM does not checkpoint: this connection keeps its commit in the WAL.
            let writer = db::open(&v1.db(), Mode::ReadWrite, pragmas()).unwrap();
            writer.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
            writer
        .execute(
            "INSERT INTO events(run_id, kind, data, created_at) VALUES(NULL, 'controller.note', '{}', '2026-01-01T00:00:00+00:00')",
            [],
        )
        .unwrap();
            let wal = std::fs::metadata(format!("{}-wal", v1.db().display()))
                .map(|m| m.len())
                .unwrap_or(0);
            assert!(wal > 0, "the row lives in the WAL");
            let report = flip::run(j.clone(), &opts(&v1), &mut Script::default()).unwrap();
            let mirror = db::open(&report.mirror, Mode::ReadOnly, pragmas()).unwrap();
            let found: i64 = mirror
                .query_row("SELECT COUNT(*) FROM events WHERE kind = 'controller.note'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(found, 1);
            drop(writer);
        }

        #[test]
        fn a_step_that_fails_after_authority_resumes_on_the_next_run() {
            let (v1, _dir, j) = setup();
            let mut hooks = Script {
                fail_bind: true,
                ..Script::default()
            };
            assert!(matches!(
                flip::run(j.clone(), &opts(&v1), &mut hooks),
                Err(FlipError::AfterAuthority { step: Step::Bind, .. })
            ));
            assert_eq!(j.readers().epoch().unwrap(), 1);
            let report = flip::run(j.clone(), &opts(&v1), &mut hooks).unwrap();
            assert_eq!(report.state.done.last(), Some(&Step::ReadOnly));
            assert_eq!(
                hooks.calls.iter().filter(|c| *c == "stop_v1").count(),
                1,
                "v1 is stopped once"
            );
            assert_eq!(j.readers().epoch().unwrap(), 1, "authority is taken once");
        }

        #[test]
        fn pinning_copies_the_v1_release_paths_without_caches() {
            let src = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(src.path().join("swarmhub/__pycache__")).unwrap();
            std::fs::write(src.path().join("swarmhub/__main__.py"), "main\n").unwrap();
            std::fs::write(src.path().join("swarmhub/__pycache__/x.pyc"), "c").unwrap();
            std::fs::create_dir_all(src.path().join("scripts")).unwrap();
            std::fs::write(src.path().join("scripts/install_service.py"), "s\n").unwrap();
            std::fs::write(src.path().join("pyproject.toml"), "[project]\n").unwrap();
            std::fs::write(src.path().join("controller.json"), "{}").unwrap();
            let data = tempfile::tempdir().unwrap();
            let dest = flip::pin_v1_tree(src.path(), data.path()).unwrap();
            assert!(dest.join("swarmhub/__main__.py").is_file());
            assert!(dest.join("scripts/install_service.py").is_file());
            assert!(dest.join("pyproject.toml").is_file());
            assert!(!dest.join("swarmhub/__pycache__").exists());
            assert!(
                !dest.join("controller.json").exists(),
                "configuration and secrets are not part of the tree"
            );
            assert!(flip::pin_v1_tree(data.path(), tempfile::tempdir().unwrap().path()).is_err());
        }

        #[test]
        fn a_dry_run_stops_after_the_mirror_and_touches_nothing_outside() {
            let (v1, dir, j) = setup();
            let mut o = opts(&v1);
            o.dry_run = true;
            let mut hooks = Script::default();
            let report = flip::run(j.clone(), &o, &mut hooks).unwrap();
            assert!(report.dry_run);
            assert_eq!(report.state.done.last(), Some(&Step::Mirror));
            assert_eq!(hooks.calls, ["preflight"], "no pause, stop or start");
            assert_eq!(j.readers().epoch().unwrap(), 0);
            assert!(!dir.path().join(flip::STATE_FILE).exists(), "a dry run keeps no record");
        }

        #[test]
        fn a_run_that_died_after_taking_authority_finds_its_epoch_instead_of_taking_another() {
            let (v1, dir, j) = setup();
            let mut hooks = Script {
                fail_bind: true,
                ..Script::default()
            };
            assert!(flip::run(j.clone(), &opts(&v1), &mut hooks).is_err());
            // Lose the record of step 6, as a crash between the commit and the save would.
            let path = dir.path().join(flip::STATE_FILE);
            let mut state: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            state["done"].as_array_mut().unwrap().retain(|s| s != "acquire");
            std::fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
            let report = flip::run(j.clone(), &opts(&v1), &mut hooks).unwrap();
            assert_eq!(report.state.epoch, Some(1));
            assert_eq!(j.readers().epoch().unwrap(), 1, "no second epoch");
        }

        #[test]
        fn a_flip_brings_every_v1_artifact_into_the_store_with_its_record() {
            use kordlet_domain::complete::ARTIFACT_KIND;
            let (v1, _dir, j) = setup();
            let bundle = b"PACK bundle bytes\n".repeat(40);
            let text = br#"{"report": "ok"}"#.to_vec();
            let bundle_meta = v1_artifact(&v1, "artifact-b", ".bundle", &bundle);
            let text_meta = v1_artifact(&v1, "artifact-t", ".json", &text);
            let report = flip::run(j.clone(), &opts(&v1), &mut Script::default()).unwrap();
            assert_eq!(report.state.done, Step::ALL.to_vec());
            assert!(
                report.state.log.iter().any(|l| l.contains("3 artifacts verified")),
                "{:?}",
                report.state.log
            );
            let cas = j.cas();
            for (id, meta, raw) in [("artifact-b", &bundle_meta, &bundle), ("artifact-t", &text_meta, &text)] {
                let record = j
                    .readers()
                    .entity(ARTIFACT_KIND, id)
                    .unwrap()
                    .expect("the artifact's record");
                assert_eq!(&record.doc, meta, "v1's metadata, verbatim");
                let digest = kordlet_journal::cas::Sha256::from_hex(meta["sha256"].as_str().unwrap()).unwrap();
                assert_eq!(
                    cas.get(&digest).unwrap().as_deref(),
                    Some(raw.as_slice()),
                    "the bytes, under their hash"
                );
            }
            // The fixture's own artifact (metadata without a checksum) is recorded too, as v1 reads it.
            assert!(j.readers().entity(ARTIFACT_KIND, "artifact-1").unwrap().is_some());
        }

        #[test]
        fn a_repeated_artifact_import_journals_nothing_and_skips_metadata_that_does_not_match() {
            use kordlet_domain::complete::ARTIFACT_KIND;
            let (v1, _dir, j) = setup();
            v1_artifact(&v1, "artifact-b", ".bundle", b"bundle bytes");
            let dir = v1.data().join("artifacts");
            kordlet_compat_v1::import::artifacts::import_dir(&dir, &j).unwrap();
            let head = j.readers().head().unwrap().unwrap().seq;
            kordlet_compat_v1::import::artifacts::import_dir(&dir, &j).unwrap();
            assert_eq!(j.readers().head().unwrap().unwrap().seq, head, "nothing new to journal");
            // Metadata whose payload differs from its checksum is not recorded (the flip's check reports it).
            v1_artifact(&v1, "artifact-c", ".bundle", b"what v1 hashed");
            std::fs::write(dir.join("artifact-c.bundle"), b"what is on disk").unwrap();
            kordlet_compat_v1::import::artifacts::import_dir(&dir, &j).unwrap();
            assert!(j.readers().entity(ARTIFACT_KIND, "artifact-c").unwrap().is_none());
            let err = kordlet_compat_v1::import::artifacts::verify_dir(&dir, &j).unwrap_err();
            assert!(err.contains("artifact-c.bundle does not match its checksum"), "{err}");
        }

        #[test]
        fn a_corrupt_v1_artifact_aborts_the_flip_before_authority() {
            use kordlet_domain::complete::ARTIFACT_KIND;
            let (v1, _dir, j) = setup();
            v1_artifact(&v1, "artifact-b", ".bundle", b"the bundle v1 hashed");
            // A changed byte after v1 recorded the checksum.
            std::fs::write(v1.data().join("artifacts/artifact-b.bundle"), b"the bundle v1 hashes").unwrap();
            let mut hooks = Script::default();
            let result = flip::run(j.clone(), &opts(&v1), &mut hooks);
            match &result {
                Err(FlipError::Aborted {
                    step: Step::Import,
                    reason,
                }) => {
                    assert!(
                        reason.contains("artifact-b.bundle does not match its checksum"),
                        "{reason}"
                    );
                }
                other => panic!("{other:?}"),
            }
            let tail: Vec<&str> = hooks.calls.iter().rev().take(2).rev().map(String::as_str).collect();
            assert_eq!(tail, ["start_v1", "resume"], "v1 starts again and is no longer paused");
            assert_eq!(j.readers().epoch().unwrap(), 0, "no authority was taken");
            assert!(
                j.readers().entity(ARTIFACT_KIND, "artifact-b").unwrap().is_none(),
                "no record of corrupt bytes"
            );
        }

        #[test]
        fn a_missing_payload_or_unreadable_metadata_aborts_the_flip() {
            let (v1, _dir, j) = setup();
            v1_artifact(&v1, "artifact-b", ".bundle", b"bundle");
            std::fs::remove_file(v1.data().join("artifacts/artifact-b.bundle")).unwrap();
            let result = flip::run(j.clone(), &opts(&v1), &mut Script::default());
            match &result {
                Err(FlipError::Aborted {
                    step: Step::Import,
                    reason,
                }) => assert!(reason.contains("artifact-b.bundle is missing"), "{reason}"),
                other => panic!("{other:?}"),
            }
            assert_eq!(j.readers().epoch().unwrap(), 0);
            let (v1, _dir, j) = setup();
            std::fs::write(v1.data().join("artifacts/artifact-x.json"), b"{\"id\": \"artifact-x\"").unwrap();
            let result = flip::run(j.clone(), &opts(&v1), &mut Script::default());
            match &result {
                Err(FlipError::Aborted {
                    step: Step::Import,
                    reason,
                }) => assert!(reason.contains("artifact-x.json is not a JSON object"), "{reason}"),
                other => panic!("{other:?}"),
            }
            assert_eq!(j.readers().epoch().unwrap(), 0);
        }
    }
}
