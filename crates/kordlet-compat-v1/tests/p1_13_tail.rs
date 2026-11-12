//! P1-13: the tailer follows changes the Python controller makes after an import.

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
    fn the_tailer_picks_up_a_python_change_within_one_poll() {
        let (v1, _dir, j) = imported();
        let job = v1.info["running_job"].as_str().unwrap().to_string();
        assert!(j.readers().lease(&job).unwrap().is_some());
        v1.mutate();
        let now = TsUs(T0 + 2_000_000);
        let report = tail(&v1.db(), &j, swept_at(T0), &tail_opts(now)).unwrap();
        assert!(report.paused.is_none());
        assert!(!report.swept, "the 15-minute sweep is not due");
        assert_eq!(report.events, 1);
        assert!(report.rows_reread >= 1);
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
        let paused = || {
            j.readers()
                .entity(kordlet_domain::entities::settings::KIND, "paused")
                .unwrap()
                .unwrap()
                .doc["data"]
                .clone()
        };
        assert_eq!(paused(), json!(false), "a change without an event waits for the sweep");
        let later = TsUs(T0 + 16 * 60 * 1_000_000);
        let report = tail(&v1.db(), &j, report.cursor, &tail_opts(later)).unwrap();
        assert!(report.swept);
        assert_eq!(report.cursor.last_sweep, Some(later));
        assert_eq!(paused(), json!(true));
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
        assert_eq!(report.events, 1);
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
        assert_eq!(second.events, 1);
        assert_eq!(tailer.cursor().event_id, second.cursor.event_id);
        assert!(tailer.cursor().event_id > first.cursor.event_id);
    }
}
