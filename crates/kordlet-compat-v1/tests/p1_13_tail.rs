//! P1-13: the tailer follows the changes v1's controller makes after an import (its writes replayed by the test
//! builder).

mod p1_13_support;

mod tail {
    use std::time::Duration;

    use kordlet_compat_v1::manifest;
    use kordlet_compat_v1::tail::{TailCursor, Tailer, tail};
    use kordlet_types::TsUs;
    use serde_json::json;

    use super::p1_13_support::*;

    fn imported() -> (V1Data, tempfile::TempDir, kordlet_journal::Journal) {
        let v1 = V1Data::build(&[]);
        let dir = tempfile::tempdir().unwrap();
        let j = journal(dir.path());
        manifest::import(&v1.db(), &j, &import_opts()).unwrap();
        (v1, dir, j)
    }

    fn swept_at(t: i64) -> TailCursor {
        TailCursor {
            last_sweep: Some(TsUs(t)),
            ..TailCursor::default()
        }
    }

    #[test]
    fn the_tailer_picks_up_a_v1_change_within_one_poll() {
        let (v1, _dir, j) = imported();
        let job = v1.info["running_job"].as_str().unwrap().to_string();
        assert!(j.readers().lease(&job).unwrap().is_some());
        v1.mutate();
        let now = TsUs(T0 + 2_000_000);
        let report = tail(&v1.db(), &j, swept_at(T0), &tail_opts(now)).unwrap();
        assert!(report.paused.is_none());
        assert!(!report.swept, "the 15-minute sweep is not due");
        assert_eq!(report.events, 2, "job.succeeded and controller.paused");
        assert!(report.rows_reread >= 2);
        assert_eq!(report.transcript_rows, 1);
        let step = j
            .readers()
            .entity(kordlet_domain::entities::step::KIND, &job)
            .unwrap()
            .unwrap();
        assert_eq!(step.doc["status"], json!("succeeded"));
        assert_eq!(step.status.as_deref(), Some("succeeded"));
        assert!(
            j.readers().lease(&job).unwrap().is_none(),
            "the finished job's lease row is gone"
        );
        let setting = |key: &str| {
            j.readers()
                .entity(kordlet_domain::entities::settings::KIND, key)
                .unwrap()
                .unwrap()
                .doc["data"]
                .clone()
        };
        assert_eq!(
            setting("paused"),
            json!(true),
            "controller.paused re-reads the setting it implies in the same pass"
        );
        let accounts = json!({"codex": {"observed_at": 1.5}});
        assert_ne!(
            setting("accounts:worker-1"),
            accounts,
            "a change without an event waits for the sweep"
        );
        let later = TsUs(T0 + 16 * 60 * 1_000_000);
        let report = tail(&v1.db(), &j, report.cursor, &tail_opts(later)).unwrap();
        assert!(report.swept);
        assert_eq!(report.cursor.last_sweep, Some(later));
        assert_eq!(setting("accounts:worker-1"), accounts);
        let (live, _) = manifest::build(&v1.conn()).unwrap();
        assert_eq!(manifest::from_journal(&j, &pragmas()).unwrap(), live);
    }

    #[test]
    fn a_pass_with_nothing_new_appends_nothing() {
        let (v1, _dir, j) = imported();
        let head = j.readers().head().unwrap();
        let report = tail(&v1.db(), &j, swept_at(T0), &tail_opts(TsUs(T0 + 1))).unwrap();
        assert_eq!((report.events, report.appended, report.rows_reread), (0, 0, 0));
        let mut opts = tail_opts(TsUs(T0 + 2));
        opts.force_sweep = true;
        let report = tail(&v1.db(), &j, swept_at(T0), &opts).unwrap();
        assert!(report.swept);
        assert_eq!(report.appended, 0, "a sweep over unchanged rows writes nothing");
        assert_eq!(j.readers().head().unwrap(), head);
    }

    #[test]
    fn reads_stay_short_and_within_their_bound() {
        let (v1, _dir, j) = imported();
        v1.mutate();
        let mut opts = tail_opts(TsUs(T0 + 1));
        opts.batch = 4;
        // A generous wall-clock bound, so a loaded machine does not halve the batch; the bound under test is rows.
        opts.read_bound = Duration::from_secs(3600);
        opts.force_sweep = true;
        let report = tail(&v1.db(), &j, TailCursor::default(), &opts).unwrap();
        assert!(
            report.reads > 10,
            "small batches mean many short reads: {}",
            report.reads
        );
        assert!(report.max_rows_per_read >= 1);
        assert!(
            report.max_rows_per_read <= opts.batch,
            "no read returns more than the batch: {}",
            report.max_rows_per_read
        );
    }

    #[test]
    fn the_tailer_pauses_while_the_live_wal_is_above_its_limit() {
        let (v1, _dir, j) = imported();
        v1.mutate();
        let head = j.readers().head().unwrap();
        let mut wal = v1.db().into_os_string();
        wal.push("-wal");
        let wal = std::path::PathBuf::from(wal);
        let existed = wal.exists();
        if !existed {
            std::fs::write(&wal, vec![0u8; 4096]).unwrap();
        }
        let mut opts = tail_opts(TsUs(T0 + 1));
        opts.wal_limit_bytes = 1024;
        let report = tail(&v1.db(), &j, swept_at(T0), &opts).unwrap();
        assert!(report.paused.is_some());
        assert_eq!(report.reads, 0, "a paused pass does not open the database");
        assert_eq!(j.readers().head().unwrap(), head);
        if !existed {
            std::fs::remove_file(&wal).unwrap();
        }
        opts.wal_limit_bytes = 64 * 1024 * 1024;
        let report = tail(&v1.db(), &j, swept_at(T0), &opts).unwrap();
        assert!(report.paused.is_none());
        assert_eq!(report.events, 2);
    }

    #[test]
    fn a_tailer_keeps_its_cursor_between_passes() {
        let (v1, _dir, j) = imported();
        let mut tailer = Tailer::new(&v1.db(), tail_opts(TsUs(0)));
        let first = tailer.pass(&j, TsUs(T0)).unwrap();
        assert!(first.swept, "the first pass sweeps");
        v1.mutate();
        let second = tailer.pass(&j, TsUs(T0 + 2_000_000)).unwrap();
        assert!(!second.swept);
        assert_eq!(second.events, 2);
        assert_eq!(tailer.cursor().event_id, second.cursor.event_id);
        assert!(tailer.cursor().event_id > first.cursor.event_id);
    }

    #[test]
    fn registrations_in_many_passes_leave_the_blob_list_and_settings_bounded() {
        let (v1, _dir, j) = imported();
        let nodes = kordlet_compat_v1::import::nodes::REGISTERED_BLOBS_KEY;
        let pending = kordlet_compat_v1::import::nodes::REGISTERED_PENDING_KEY;
        let setting = |key: &str| j.readers().setting(key).unwrap();
        let blobs_after_import = setting(nodes).unwrap();
        assert_eq!(blobs_after_import.as_array().unwrap().len(), 1);
        let conn = kordlet_journal::db::open(&v1.db(), kordlet_journal::db::Mode::ReadWrite, pragmas()).unwrap();
        let mut largest = 0;
        for i in 0..200 {
            conn.execute(
                "INSERT INTO events(run_id, kind, data, created_at) VALUES (NULL, 'worker.registered', ?1, ?2)",
                rusqlite::params![
                    json!({"worker_id": "worker-1", "machine": "host-a"}).to_string(),
                    format!("2026-01-01T00:{:02}:{:02}+00:00", i / 60, i % 60)
                ],
            )
            .unwrap();
            let report = tail(&v1.db(), &j, swept_at(T0), &tail_opts(TsUs(T0 + 1 + i))).unwrap();
            assert_eq!(report.events, 1);
            let written = setting(pending).unwrap().to_string().len() + setting(nodes).unwrap().to_string().len();
            largest = largest.max(written);
        }
        assert_eq!(setting(nodes).unwrap(), blobs_after_import, "no blob per pass");
        assert!(
            largest < 512,
            "the settings a pass rewrites stay small: {largest} bytes"
        );
        assert_eq!(setting(pending).unwrap()["rows"], json!(200));
        // Once enough are pending, one blob holds them all, read back from the v1 database.
        let mut opts = tail_opts(TsUs(T0 + 1000));
        opts.registered_rows_per_blob = 200;
        conn.execute(
            "INSERT INTO events(run_id, kind, data, created_at) VALUES (NULL, 'controller.resumed', '{}', '2026-01-01T01:00:00+00:00')",
            [],
        )
        .unwrap();
        tail(&v1.db(), &j, swept_at(T0), &opts).unwrap();
        let blobs = setting(nodes).unwrap();
        let blobs = blobs.as_array().unwrap();
        assert_eq!(blobs.len(), 2);
        assert_eq!(blobs[1]["rows"], json!(200));
        assert_eq!(setting(pending).unwrap()["rows"], json!(0));
        let digest = kordlet_journal::cas::Sha256::from_hex(blobs[1]["sha256"].as_str().unwrap()).unwrap();
        assert!(j.cas().contains(&digest).unwrap());
    }

    #[test]
    fn nothing_is_imported_or_tailed_once_the_journal_took_authority() {
        let (v1, _dir, j) = imported();
        v1.mutate();
        j.writer()
            .submit(|tx| tx.authority_acquire("kordlet", TsUs(T0 + 5)).map(|_| ()))
            .wait()
            .unwrap();
        let head = j.readers().head().unwrap();
        let refused = tail(&v1.db(), &j, swept_at(T0), &tail_opts(TsUs(T0 + 10)));
        assert!(
            matches!(refused, Err(manifest::ImportError::AuthorityTaken(1))),
            "{refused:?}"
        );
        let refused = manifest::import(&v1.db(), &j, &import_opts());
        assert!(matches!(refused, Err(manifest::ImportError::AuthorityTaken(1))));
        assert_eq!(j.readers().head().unwrap(), head, "nothing was written");
    }
}
