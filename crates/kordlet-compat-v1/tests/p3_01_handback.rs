//! P3-01: the v1 mirror and the handback, against v1 databases in the v1 data shape, written by the test builder from
//! a recorded v1 schema.

mod p1_13_support;

use kordlet_compat_v1::handback::{self, HandbackError, HandbackOpts};
use kordlet_compat_v1::manifest;
use kordlet_compat_v1::mirror::{self, MIRROR_DB, MirrorOpts};
use kordlet_journal::db::{self, Mode};
use kordlet_types::{EntityDoc, EntityKind, Flag, Flags, TsUs};
use serde_json::{Value, json};

use p1_13_support::*;

fn mirror_opts() -> MirrorOpts {
    MirrorOpts {
        pragmas: pragmas(),
        vault: None,
    }
}

fn handback_opts() -> HandbackOpts {
    HandbackOpts {
        mirror: mirror_opts(),
        now: TsUs(T0 + 1_000_000),
        ..HandbackOpts::default()
    }
}

fn imported() -> (V1Data, tempfile::TempDir, kordlet_journal::Journal) {
    let v1 = V1Data::build(&[]);
    let dir = tempfile::tempdir().unwrap();
    let j = journal(dir.path());
    manifest::import(&v1.db(), &j, &import_opts()).unwrap();
    (v1, dir, j)
}

fn job_data(conn: &rusqlite::Connection, id: &str) -> Value {
    let text: String = conn
        .query_row("SELECT data FROM jobs WHERE id = ?1", [id], |r| r.get(0))
        .unwrap();
    serde_json::from_str(&text).unwrap()
}

mod tests {
    mod handback {
        use super::super::*;

        #[test]
        fn the_mirror_holds_v1s_rows_the_live_token_and_the_artifacts_and_v1_carries_on_from_it() {
            let (v1, _dir, j) = imported();
            let report = mirror::build(&j, &mirror_opts()).unwrap();
            assert_eq!(report.watermark, j.readers().head().unwrap().unwrap().seq);
            assert_eq!(report.tokens_restored, 1);
            assert!(report.tokens_missing.is_empty());

            // Every v1 table matches the original database. The manifest compares lease tokens by their hash, so the finished
            // job, whose token the journal keeps only as a hash (v1 never presents it again), matches too.
            let original = manifest::build(&v1.conn()).unwrap().0;
            let conn = db::open(&report.path, Mode::ReadOnly, pragmas()).unwrap();
            let mirrored = manifest::build(&conn).unwrap().0;
            assert!(mirrored.differences(&original).is_empty());
            let running = v1.info["running_job"].as_str().unwrap();
            let live = job_data(&v1.conn(), running);
            let back = job_data(&conn, running);
            assert_eq!(
                back["lease_token"], live["lease_token"],
                "the worker's token keeps working"
            );
            assert_eq!(back["lease_until"], live["lease_until"]);
            let plan = v1.info["plan_job"].as_str().unwrap();
            assert!(job_data(&conn, plan).get("lease_token").is_none());

            // The artifact is there under its v1 name with the same bytes.
            let dir = report.path.parent().unwrap();
            assert_eq!(
                std::fs::read(dir.join("artifacts/artifact-1.bundle")).unwrap(),
                std::fs::read(v1.data().join("artifacts/artifact-1.bundle")).unwrap()
            );
            drop(conn);

            // Installed into a v1 data directory, v1's controller writes to it (its writes replayed by the test
            // builder) and its event ids continue after the journal's.
            let target = tempfile::tempdir().unwrap();
            let data = target.path().join("data");
            let installed = handback::install(&report.path, &data, "test").unwrap();
            assert!(installed.kept.is_none());
            let events_before = v1.info["events"].as_i64().unwrap();
            let changed = mutate(&data);
            assert_eq!(changed["job"], json!(running));
            let after = db::open(&data.join(MIRROR_DB), Mode::ReadOnly, pragmas()).unwrap();
            let (min_new, status): (i64, String) = after
                .query_row(
                    "SELECT MIN(id), (SELECT status FROM jobs WHERE id = ?1) FROM events WHERE kind = 'job.succeeded' \
             AND json_extract(data, '$.job_id') = ?1",
                    [running],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert!(
                min_new > events_before,
                "v1's AUTOINCREMENT continues after the journal's cursor"
            );
            assert_eq!(status, "succeeded");
        }

        #[test]
        fn a_rebuild_happens_only_when_the_journal_moved_and_a_broken_build_leaves_the_mirror_alone() {
            let (v1, dir, j) = imported();
            let first = mirror::rebuild_if_behind(&j, &mirror_opts()).expect("the first build");
            assert!(mirror::rebuild_if_behind(&j, &mirror_opts()).is_none(), "nothing moved");

            // A build killed half way leaves its scratch file; the next one starts afresh and the mirror is never partial.
            let building = mirror::mirror_dir(dir.path()).join(format!("{MIRROR_DB}.building"));
            std::fs::write(&building, b"half a database").unwrap();
            v1.mutate();
            manifest::import(&v1.db(), &j, &import_opts()).unwrap();
            let second = mirror::rebuild_if_behind(&j, &mirror_opts()).expect("the journal moved");
            assert!(second.watermark > first.watermark);
            assert!(!building.exists());
            assert_eq!(
                mirror::watermark(&second.path, &pragmas()).unwrap(),
                Some(second.watermark)
            );
            let conn = db::open(&second.path, Mode::ReadOnly, pragmas()).unwrap();
            let mirrored = manifest::build(&conn).unwrap().0;
            let original = manifest::build(&v1.conn()).unwrap().0;
            assert!(mirrored.differences(&original).is_empty());
            assert_eq!(second.tokens_restored, 0);
        }

        #[test]
        fn the_handback_releases_the_epoch_journals_it_and_mirrors_the_head() {
            let (_v1, _dir, j) = imported();
            let epoch = j
                .writer()
                .submit(|tx| tx.authority_acquire("rust-controller", TsUs(T0)))
                .wait()
                .unwrap()
                .value;
            let report = handback::handback(&j, &handback_opts()).unwrap();
            assert_eq!(report.released_epoch, Some(epoch));
            let head = j.readers().head().unwrap().unwrap();
            assert_eq!(report.mirror.watermark, head.seq);
            let last = j.readers().events_after(head.seq - 1, 1).unwrap();
            assert_eq!(last[0].kind, "system.authority_released");
            assert_eq!(last[0].payload["epoch"], json!(epoch));
            // A second handback has nothing left to release and still builds a checked mirror.
            let again = handback::handback(&j, &handback_opts()).unwrap();
            assert_eq!(again.released_epoch, None);
        }

        #[test]
        fn every_flag_v1_cannot_read_exactly_has_a_mapping_and_the_handback_refuses_attempts_v1_cannot_hold() {
            let (_v1, dir, j) = imported();
            // The refusal of unmapped flags guards a flag added later: today every degrade or park flag has its mapping, so
            // a handback with every flag on is never refused for its flags.
            let mapped: Vec<Flag> = mirror::maps().iter().map(|m| m.flag()).collect();
            let unmapped: Vec<Flag> = Flag::ALL
                .into_iter()
                .filter(|f| f.handback() != kordlet_types::HandbackClass::Exact && !mapped.contains(f))
                .collect();
            assert_eq!(unmapped, [], "flags of class degrade or park without a mapping");
            let mut all = Flags::none();
            for f in Flag::ALL {
                all.set(f, true);
            }
            let refused = handback::handback(
                &j,
                &HandbackOpts {
                    flags: all,
                    ..handback_opts()
                },
            );
            assert!(
                !matches!(refused, Err(HandbackError::UnmappedFlags(_))),
                "{:?}",
                refused.err()
            );
            std::fs::remove_dir_all(mirror::mirror_dir(dir.path())).unwrap();

            j.writer()
                .submit(|tx| {
                    tx.put_entity(&EntityDoc {
                        kind: EntityKind::new("attempt"),
                        id: "attempt-1".into(),
                        rev: 1,
                        status: Some("disconnected".into()),
                        doc: json!({"id": "attempt-1", "state": "disconnected"}),
                    })
                })
                .wait()
                .unwrap();
            let refused = handback::handback(&j, &handback_opts());
            assert!(matches!(refused, Err(HandbackError::OpenAttempts(ref ids)) if ids == "attempt-1"));
            assert!(
                !mirror::mirror_dir(dir.path()).join(MIRROR_DB).exists(),
                "a refused handback builds nothing"
            );
        }

        // A merge or deploy step that runs is in its publication or deploy critical section, which the handback always
        // waits for, under any merge policy and with no flag on; the same step queued is carried, since v1 claims it.
        #[test]
        fn a_handback_waits_for_a_running_merge_or_deploy_step_and_carries_a_queued_one() {
            let set_step = |j: &kordlet_journal::Journal, id: &str, stage: &str, status: &str| {
                let mut doc = j
                    .readers()
                    .entity(kordlet_domain::entities::step::KIND, id)
                    .unwrap()
                    .unwrap();
                doc.doc["stage"] = json!(stage);
                doc.doc["status"] = json!(status);
                doc.status = Some(status.into());
                doc.rev += 1;
                j.writer().submit(move |tx| tx.put_entity(&doc)).wait().unwrap();
            };
            for stage in ["merge", "deploy"] {
                let (v1, dir, j) = imported();
                let running = v1.info["running_job"].as_str().unwrap().to_string();
                set_step(&j, &running, stage, "running");
                let head = j.readers().head().unwrap().unwrap().seq;
                match handback::handback(&j, &handback_opts()) {
                    Err(HandbackError::CriticalRunning(ids)) => assert_eq!(ids, format!("{running} ({stage})")),
                    other => panic!("{stage}: expected a refusal, got {:?}", other.map(|r| r.released_epoch)),
                }
                assert_eq!(j.readers().head().unwrap().unwrap().seq, head, "nothing journaled");
                assert!(!mirror::mirror_dir(dir.path()).join(MIRROR_DB).exists());
                // A drill asks the same question of a journal a controller holds.
                assert_eq!(
                    handback::critical_running_in(dir.path(), &pragmas()).unwrap(),
                    [format!("{running} ({stage})")]
                );

                set_step(&j, &running, stage, "queued");
                assert!(
                    handback::critical_running_in(dir.path(), &pragmas())
                        .unwrap()
                        .is_empty()
                );
                let report = handback::handback(&j, &handback_opts()).unwrap();
                assert_eq!(report.mirror.watermark, j.readers().head().unwrap().unwrap().seq);
            }
        }

        #[test]
        fn installing_keeps_the_v1_database_that_was_there() {
            let (v1, _dir, j) = imported();
            let report = handback::handback(&j, &handback_opts()).unwrap();
            let before = std::fs::read(v1.db()).unwrap();
            let installed = handback::install(&report.mirror.path, &v1.data(), "20260101T000000Z").unwrap();
            let kept = installed.kept.expect("the old database is kept");
            assert_eq!(std::fs::read(kept).unwrap(), before);
            assert!(handback::install(&report.mirror.path, &v1.data(), "20260101T000000Z").is_err());
        }

        #[test]
        fn a_handback_with_waits_and_stops_on_goes_through_because_parked_runs_map_to_blocked() {
            let (_v1, _dir, j) = imported();
            let mut flags = Flags::none();
            flags.set(Flag::WaitsStops, true);
            let report = handback::handback(
                &j,
                &HandbackOpts {
                    flags,
                    ..handback_opts()
                },
            )
            .unwrap();
            assert_eq!(report.mirror.watermark, j.readers().head().unwrap().unwrap().seq);
        }
    }
}
