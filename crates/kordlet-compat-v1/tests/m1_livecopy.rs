//! The handback and the flip found wanting on a copy of a live journal (M1-LIVECOPY-01), reproduced on synthetic data:
//! a handback that released the authority before its mirror failed on a missing artifact, a mirror whose event ids did
//! not continue after the journal's cursor, and settings of the Rust controller that came back from a handback and a
//! flip as passthrough rows.

mod p1_13_support;

use kordlet_compat_v1::handback::{self, HandbackError, HandbackOpts};
use kordlet_compat_v1::manifest;
use kordlet_compat_v1::mirror::{self, MIRROR_DB, MirrorError, MirrorOpts};
use kordlet_types::TsUs;
use serde_json::json;

use p1_13_support::*;

fn handback_opts() -> HandbackOpts {
    HandbackOpts {
        mirror: MirrorOpts {
            pragmas: pragmas(),
            vault: None,
        },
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

fn authority_held(j: &kordlet_journal::Journal) -> bool {
    j.readers()
        .with(|c| Ok(kordlet_journal::retention::authority_held(c)?))
        .unwrap()
}

/// Removes every blob of the data directory's content-addressed store, as a copy of the journal without its store has.
fn empty_store(data_dir: &std::path::Path) -> usize {
    fn walk(dir: &std::path::Path, removed: &mut usize) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, removed);
            } else {
                std::fs::remove_file(&path).unwrap();
                *removed += 1;
            }
        }
    }
    let mut removed = 0;
    walk(&data_dir.join("cas").join("sha256"), &mut removed);
    removed
}

mod tests {
    mod livecopy {
        use super::super::*;

        // The mirror fails on an artifact missing from the store, and it is built after the release: the refusal came
        // with the authority already released and no mirror for v1, so a controller started again on the journal
        // took itself for handed back. The handback now asks the store first and releases nothing.
        #[test]
        fn a_handback_with_an_artifact_missing_from_the_store_refuses_before_it_releases_anything() {
            let (_v1, dir, j) = imported();
            j.writer()
                .submit(|tx| tx.authority_acquire("rust-controller", TsUs(T0)))
                .wait()
                .unwrap();
            assert!(empty_store(dir.path()) > 0, "the import stored the artifact");
            let head = j.readers().head().unwrap().unwrap().seq;
            match handback::handback(&j, &handback_opts()) {
                Err(HandbackError::Mirror(MirrorError::MissingArtifacts(text))) => {
                    assert_eq!(text, "2 files: artifact-1.bundle, artifact-1.json")
                }
                other => panic!("expected a refusal, got {:?}", other.map(|r| r.released_epoch)),
            }
            assert_eq!(j.readers().head().unwrap().unwrap().seq, head, "nothing journaled");
            assert!(authority_held(&j), "the authority is still held");
            assert!(!mirror::mirror_dir(dir.path()).join(MIRROR_DB).exists());
            assert_eq!(
                mirror::missing_artifacts(&j).unwrap(),
                ["artifact-1.bundle", "artifact-1.json"]
            );
        }

        // REVIEW-FIXES-02: any other deterministic failure of the mirror (here a token vault SQLite cannot read; live,
        // rows of a table v1 does not create or a mismatch) came after the release too, and left the journal released
        // with no mirror. The handback now builds the mirror once in a scratch directory first and releases nothing.
        #[test]
        fn a_handback_whose_mirror_cannot_be_built_refuses_before_it_releases_anything() {
            let (_v1, dir, j) = imported();
            j.writer()
                .submit(|tx| tx.authority_acquire("rust-controller", TsUs(T0)))
                .wait()
                .unwrap();
            let vault = kordlet_compat_v1::tokens::TokenVault::default_path(dir.path());
            std::fs::create_dir_all(vault.parent().unwrap()).unwrap();
            std::fs::write(&vault, vec![0x5a; 8192]).unwrap();
            let head = j.readers().head().unwrap().unwrap().seq;
            match handback::handback(&j, &handback_opts()) {
                Err(HandbackError::Mirror(_)) => {}
                other => panic!("expected a refusal, got {:?}", other.map(|r| r.released_epoch)),
            }
            assert_eq!(j.readers().head().unwrap().unwrap().seq, head, "nothing journaled");
            assert!(authority_held(&j), "the authority is still held");
            assert!(!mirror::mirror_dir(dir.path()).join(MIRROR_DB).exists());
            // Once the vault is readable, the same handback goes through and leaves no scratch behind.
            std::fs::remove_file(&vault).unwrap();
            let report = handback::handback(&j, &handback_opts()).unwrap();
            assert!(report.released_epoch.is_some());
            assert!(report.mirror.path.is_file());
            assert!(!mirror::mirror_dir(dir.path()).join(mirror::DRY_RUN_DIR).exists());
        }

        // REVIEW-FIXES-03 (Low 4): a dry run interrupted by a crash left its scratch database, with the lease tokens the
        // vault restored in plaintext, inside the mirror directory, and nothing removed it. The real build now does.
        #[test]
        fn building_the_mirror_removes_a_dry_run_left_behind() {
            let (_v1, dir, j) = imported();
            let scratch = mirror::mirror_dir(dir.path()).join(mirror::DRY_RUN_DIR);
            std::fs::create_dir_all(&scratch).unwrap();
            std::fs::write(scratch.join(MIRROR_DB), "left by a crash").unwrap();
            let report = mirror::build(&j, &handback_opts().mirror).unwrap();
            assert!(report.path.is_file());
            assert!(!scratch.exists(), "the dry run's scratch directory is gone");
        }

        // `sqlite_sequence` has no unique key: written with `INSERT OR REPLACE` beside the row SQLite made itself, the
        // journal's cursor sat in a second row the counter never read, and v1 went on from its highest row.
        #[test]
        fn v1s_event_ids_continue_after_the_journals_cursor_when_its_last_events_are_not_rows() {
            let dir = tempfile::tempdir().unwrap();
            let conn = kordlet_journal::db::open(
                &dir.path().join(MIRROR_DB),
                kordlet_journal::db::Mode::ReadWrite,
                pragmas(),
            )
            .unwrap();
            for sql in mirror::V1_SCHEMA {
                conn.execute(sql, []).unwrap();
            }
            let insert = |conn: &rusqlite::Connection| {
                conn.execute(
                    "INSERT INTO events(run_id, kind, data, created_at) VALUES(NULL, 'x', '{}', 't')",
                    [],
                )
                .unwrap();
                conn.last_insert_rowid()
            };
            for _ in 0..3 {
                insert(&conn);
            }
            mirror::continue_events_after(&conn, 10).unwrap();
            let rows: i64 = conn
                .query_row("SELECT COUNT(*) FROM sqlite_sequence WHERE name = 'events'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(rows, 1, "one counter row");
            assert_eq!(insert(&conn), 11, "v1 continues after the journal's cursor");
            // A cursor below the highest row never moves the counter back.
            mirror::continue_events_after(&conn, 2).unwrap();
            assert_eq!(insert(&conn), 12);
        }

        // A handback mirrors every setting into v1's table, the Rust controller's own keys too; the flip imported those
        // as passthrough rows, which `View::setting` does not answer, so the caps ledger of the model calls and the
        // owner's Paseo execution defaults were gone after a handback and a flip.
        #[test]
        fn a_setting_of_the_rust_controller_comes_back_typed_after_a_handback_and_a_flip() {
            let (_v1, _dir, j) = imported();
            let settings = [
                (kordlet_domain::model_call::STATE_SETTING, json!({"ledger": {"day": 3}})),
                (
                    kordlet_domain::exec_settings::PASEO_DEFAULTS_KEY,
                    json!({"codex": {"model": "m"}}),
                ),
            ];
            let events: Vec<_> = settings
                .iter()
                .map(|(k, v)| kordlet_types::NewEvent {
                    actor: "test".into(),
                    ..kordlet_domain::entities::settings::put(k, v.clone())
                })
                .collect();
            j.writer()
                .submit(move |tx| {
                    let envelopes = tx.append(events, TsUs(T0))?;
                    kordlet_controller::writer_loop::fold_envelopes(tx, &envelopes)?;
                    Ok(())
                })
                .wait()
                .unwrap();
            let report = mirror::build(
                &j,
                &MirrorOpts {
                    pragmas: pragmas(),
                    vault: None,
                },
            )
            .unwrap();

            let fresh = tempfile::tempdir().unwrap();
            let back = journal(fresh.path());
            manifest::import(&report.path, &back, &import_opts()).unwrap();
            for (key, value) in &settings {
                let doc = back
                    .readers()
                    .entity(kordlet_domain::entities::settings::KIND, key)
                    .unwrap()
                    .unwrap_or_else(|| panic!("{key} is a setting again"));
                assert_eq!(doc.doc["data"], *value, "{key}");
                let verbatim = kordlet_compat_v1::import::settings::passthrough_id("settings", &json!([key]));
                let kept = back
                    .readers()
                    .entity(kordlet_compat_v1::import::settings::PASSTHROUGH, &verbatim)
                    .unwrap();
                assert!(
                    kept.is_none_or(|d| d.doc.as_object().is_none_or(|m| m.is_empty())),
                    "{key} is not kept verbatim as well"
                );
            }
        }
    }
}
