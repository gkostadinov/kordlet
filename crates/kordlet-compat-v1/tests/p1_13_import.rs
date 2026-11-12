//! P1-13: the v1 importer against synthetic v1 databases built by the Python oracle.

mod p1_13_support;

mod import {
    use kordlet_compat_v1::import::settings::PASSTHROUGH;
    use kordlet_compat_v1::manifest::{
        self, NAN, RowRef, TYPED, Typed, V1Row, hash_form, join, read_rows, table_infos,
    };
    use kordlet_compat_v1::tokens::TokenVault;
    use kordlet_types::{EntityDoc, Event};
    use serde_json::{Map, Value, json};

    use super::p1_13_support::*;

    fn rows_of(conn: &rusqlite::Connection, table: &str) -> Vec<V1Row> {
        let infos = table_infos(conn).unwrap();
        let info = infos.iter().find(|t| t.name == table).unwrap();
        read_rows(conn, info, 0, 100_000)
            .unwrap()
            .into_iter()
            .map(|(_, r)| r)
            .collect()
    }

    fn all_payload_text(j: &kordlet_journal::Journal) -> String {
        let mut text = String::new();
        let mut after = 0;
        loop {
            let batch = j.readers().events_after(after, 1000).unwrap();
            let Some(last) = batch.last() else { break };
            after = last.seq;
            for e in batch {
                text.push_str(&e.payload.to_string());
                text.push('\n');
            }
        }
        text
    }

    #[test]
    fn counts_and_hash_roots_match_and_every_row_is_reachable() {
        let v1 = V1Data::build(&[]);
        let dir = tempfile::tempdir().unwrap();
        let j = journal(dir.path());
        let report = manifest::import(&v1.db(), &j, &import_opts()).unwrap();
        let source = report.manifest.clone().unwrap();
        let (direct, _) = manifest::build(&v1.conn()).unwrap();
        assert_eq!(source, direct, "the snapshot's manifest equals the live file's");
        let rebuilt = manifest::from_journal(&j, &pragmas()).unwrap();
        assert_eq!(source.differences(&rebuilt), Vec::<String>::new());
        assert_eq!(source, rebuilt);
        for (table, at_least) in [
            ("runs", 2),
            ("jobs", 20),
            ("events", 40),
            ("workers", 2),
            ("nodes", 1),
            ("messages", 2),
            ("settings", 5),
            ("submissions", 1),
            ("transcript", 2),
            ("board_cards", 1),
            ("board_submissions", 1),
            ("brainstorm_drafts", 1),
            ("brainstorm_requests", 1),
            ("hub_intake_origins", 1),
            ("session_history_imports", 1),
            ("auth_credentials", 1),
            ("auth_sessions", 1),
            ("auth_meta", 1),
        ] {
            let rows = source.table(table).map_or(0, |t| t.rows);
            assert!(rows >= at_least, "{table} has {rows} rows");
        }
        assert!(report.unknown_tables.is_empty());
        assert_eq!(report.artifacts, 2);
        assert!(report.v1_events >= 40);
    }

    #[test]
    fn a_second_import_changes_nothing() {
        let v1 = V1Data::build(&[]);
        let dir = tempfile::tempdir().unwrap();
        let j = journal(dir.path());
        let first = manifest::import(&v1.db(), &j, &import_opts()).unwrap();
        let head = j.readers().head().unwrap();
        let documents = j.readers().all_entities().unwrap();
        let second = manifest::import(&v1.db(), &j, &import_opts()).unwrap();
        assert_eq!(second.events_appended, 0);
        assert_eq!(second.v1_events, 0);
        assert_eq!(second.transcript_rows, 0);
        assert_eq!(j.readers().head().unwrap(), head);
        assert_eq!(j.readers().all_entities().unwrap(), documents);
        assert_eq!(first.manifest, second.manifest);
    }

    #[test]
    fn the_import_is_deterministic() {
        let v1 = V1Data::build(&[]);
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let ja = journal(a.path());
        let jb = journal(b.path());
        manifest::import(&v1.db(), &ja, &import_opts()).unwrap();
        manifest::import(&v1.db(), &jb, &import_opts()).unwrap();
        assert_eq!(ja.readers().head().unwrap(), jb.readers().head().unwrap());
        assert!(ja.verify_chain(None).is_ok());
    }

    #[test]
    fn v1_cursor_equals_the_v1_event_id() {
        let v1 = V1Data::build(&[]);
        let dir = tempfile::tempdir().unwrap();
        let j = journal(dir.path());
        let report = manifest::import(&v1.db(), &j, &import_opts()).unwrap();
        assert!(report.cursor_mismatches.is_empty());
        let source = rows_of(&v1.conn(), "events");
        let journaled = j.readers().events_after_v1(0, 100_000).unwrap();
        assert_eq!(journaled.len(), source.len());
        for (row, env) in source.iter().zip(&journaled) {
            assert_eq!(env.v1_cursor, row.key[0].as_i64());
            assert_eq!(Some(env.kind.as_str()), row.text("kind"));
            assert_eq!(env.payload.get("data"), row.columns.get("data"));
            assert!(matches!(env.event().unwrap(), Event::V1(_)));
        }
    }

    fn entity(j: &kordlet_journal::Journal, spec: &Typed, id: &str) -> EntityDoc {
        j.readers()
            .entity(spec.kind.clone(), id)
            .unwrap()
            .expect("the entity exists")
    }

    #[test]
    fn every_imported_entity_exports_back_to_its_source_row() {
        let v1 = V1Data::build(&[]);
        let dir = tempfile::tempdir().unwrap();
        let j = journal(dir.path());
        manifest::import(&v1.db(), &j, &import_opts()).unwrap();
        let conn = v1.conn();
        let mut floats = 0;
        for spec in TYPED {
            for row in rows_of(&conn, spec.table) {
                let id = row.key[0].as_str().unwrap();
                let doc = entity(&j, spec, id);
                let mut volatile = Map::new();
                for field in spec.volatile {
                    if let Some(v) = j.readers().volatile(spec.kind.clone(), id, field).unwrap() {
                        volatile.insert(field.to_string(), v);
                    }
                }
                let exported = join(spec, id, doc.doc.as_object().unwrap(), &volatile);
                assert_eq!(exported, hash_form(&row), "{} {id}", spec.table);
                floats += row.columns["data"]
                    .as_object()
                    .unwrap()
                    .values()
                    .filter(|v| v.is_f64())
                    .count();
            }
        }
        assert!(floats >= 3, "the fixture carries float timestamps and costs");
        // The typed entities read the imported documents and write them back unchanged.
        for doc in j.readers().entities_of(kordlet_domain::entities::step::KIND).unwrap() {
            let step = kordlet_domain::entities::step::Step::from_v1(&doc.doc).unwrap();
            assert_eq!(step.to_v1(), doc.doc);
        }
        for doc in j.readers().entities_of(kordlet_domain::entities::run::KIND).unwrap() {
            let run = kordlet_domain::entities::run::Run::from_v1(&doc.doc).unwrap();
            assert_eq!(run.to_v1(), doc.doc);
        }
    }

    #[test]
    fn a_nan_row_imports_and_is_reported() {
        let v1 = V1Data::build(&[]);
        let dir = tempfile::tempdir().unwrap();
        let j = journal(dir.path());
        let report = manifest::import(&v1.db(), &j, &import_opts()).unwrap();
        assert_eq!(
            report.nonfinite,
            vec![RowRef {
                table: "settings".into(),
                key: "[\"custom:thing\"]".into()
            }]
        );
        let doc = j
            .readers()
            .entity(PASSTHROUGH, "settings/[\"custom:thing\"]")
            .unwrap()
            .expect("unknown settings keys pass through");
        assert_eq!(doc.doc["row"]["data"]["ratio"], json!(NAN));
        assert_eq!(doc.doc["row"]["data"]["ok"], json!(true));
    }

    #[test]
    fn a_planted_secret_is_reported_by_sequence_number_never_by_text() {
        let marker = format!(
            "{}{}",
            kordlet_secrets::canary::MARKER_PREFIX,
            "00112233445566778899aabbccddeeff"
        );
        let v1 = V1Data::build(&["--secret", &marker]);
        let dir = tempfile::tempdir().unwrap();
        let j = journal(dir.path());
        let report = manifest::import(&v1.db(), &j, &import_opts()).unwrap();
        let secret_id = v1.info["secret_event_id"].as_i64().unwrap();
        let hits: Vec<_> = report.secret_hits.iter().filter(|h| h.rule == "canary").collect();
        assert_eq!(hits.len(), 1, "{:?}", report.secret_hits);
        assert_eq!(hits[0].v1_id, Some(secret_id));
        let env = j.readers().events_after_v1(secret_id - 1, 1).unwrap().remove(0);
        assert_eq!(hits[0].seq, env.seq);
        let shown = format!("{report:?}{}", serde_json::to_string(&report).unwrap());
        assert!(!shown.contains(&marker), "the report never carries the text");
    }

    #[test]
    fn live_lease_tokens_go_to_the_vault_and_only_hashes_to_the_journal() {
        let v1 = V1Data::build(&[]);
        let dir = tempfile::tempdir().unwrap();
        let j = journal(dir.path());
        let report = manifest::import(&v1.db(), &j, &import_opts()).unwrap();
        assert_eq!(report.live_leases, 1);
        let job = v1.info["running_job"].as_str().unwrap();
        let conn = v1.conn();
        let jobs = rows_of(&conn, "jobs");
        let tokens: Vec<String> = jobs
            .iter()
            .filter_map(|r| r.columns["data"].get("lease_token")?.as_str().map(str::to_string))
            .collect();
        assert_eq!(
            tokens.len(),
            2,
            "a running job and a finished one carry plaintext tokens in v1"
        );
        let live = jobs.iter().find(|r| r.key[0] == json!(job)).unwrap();
        let token = live.columns["data"]["lease_token"].as_str().unwrap();
        let vault = TokenVault::open(&TokenVault::default_path(dir.path()), pragmas()).unwrap();
        assert_eq!(vault.get(job, 1).unwrap().as_deref(), Some(token));
        assert_eq!(vault.len().unwrap(), 1);
        let lease = j.readers().lease(job).unwrap().expect("a lease row");
        assert_eq!(lease.token_hash, kordlet_types::sha256(token.as_bytes()).to_vec());
        let text = all_payload_text(&j);
        let docs = serde_json::to_string(
            &j.readers()
                .all_entities()
                .unwrap()
                .iter()
                .map(|d| &d.doc)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        for t in &tokens {
            assert!(!text.contains(t.as_str()), "no plaintext token in any event");
            assert!(!docs.contains(t.as_str()), "no plaintext token in any document");
        }
        let step = j
            .readers()
            .entity(kordlet_domain::entities::step::KIND, job)
            .unwrap()
            .unwrap();
        assert_eq!(
            step.doc["lease_token_sha256"],
            json!(kordlet_compat_v1::import::jobs::token_sha256(token))
        );
        assert!(step.doc.get("lease_until").is_none());
    }

    #[test]
    fn older_release_shapes_import_cleanly() {
        let v1 = V1Data::old();
        let dir = tempfile::tempdir().unwrap();
        let j = journal(dir.path());
        let report = manifest::import(&v1.db(), &j, &import_opts()).unwrap();
        let source = report.manifest.unwrap();
        assert!(source.table("board_cards").is_none(), "an old release had no board");
        assert_eq!(source.table("session_history_imports").map(|t| t.rows), Some(1));
        assert_eq!(source, manifest::from_journal(&j, &pragmas()).unwrap());
        assert_eq!(report.artifacts, 0);
    }

    #[test]
    fn a_backup_archive_imports_directly() {
        let v1 = V1Data::build(&["--no-running"]);
        let archive = v1.dir.path().join("backup.tar.gz");
        python(&["archive", v1.data().to_str().unwrap(), archive.to_str().unwrap()]);
        let dir = tempfile::tempdir().unwrap();
        let j = journal(dir.path());
        let report = kordlet_compat_v1::import::artifacts::import_archive(&archive, &j, &import_opts()).unwrap();
        let (live, _) = manifest::build(&v1.conn()).unwrap();
        assert_eq!(report.manifest.as_ref(), Some(&live));
        assert_eq!(manifest::from_journal(&j, &pragmas()).unwrap(), live);
        assert_eq!(report.artifacts, 2);
        assert!(
            !dir.path().join("v1-import").join("archive").exists(),
            "the extraction is removed"
        );
        let names = j
            .readers()
            .setting(kordlet_compat_v1::import::artifacts::ARTIFACTS_KEY)
            .unwrap()
            .unwrap();
        let digest = names["artifact-1.bundle"]["sha256"].as_str().unwrap();
        let blob = j
            .cas()
            .get(&kordlet_journal::cas::Sha256::from_hex(digest).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(blob, b"example bundle bytes\n".repeat(10));
    }

    #[test]
    fn an_archive_with_an_unsafe_member_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("bad.tar.gz");
        let file = std::fs::File::create(&archive).unwrap();
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(file, flate2::Compression::default()));
        let body = b"{\"schema\": \"swarmhub.backup.v1\"}";
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(0o600);
        header.set_cksum();
        tar.append_data(&mut header, "manifest.json", &body[..]).unwrap();
        let mut header = tar::Header::new_gnu();
        header.set_size(1);
        header.set_cksum();
        tar.append_data(&mut header, "other/escape", &b"x"[..]).unwrap();
        tar.into_inner().unwrap().finish().unwrap();
        let jdir = tempfile::tempdir().unwrap();
        let j = journal(jdir.path());
        let err = kordlet_compat_v1::import::artifacts::import_archive(&archive, &j, &import_opts());
        assert!(err.is_err());
    }

    #[test]
    fn a_rebuild_restores_every_imported_document() {
        let v1 = V1Data::build(&[]);
        let dir = tempfile::tempdir().unwrap();
        let j = journal(dir.path());
        let report = manifest::import(&v1.db(), &j, &import_opts()).unwrap();
        let before = j.readers().all_entities().unwrap();
        j.rebuild(|tx, env| {
            let Ok(Event::Fields(f)) = env.event() else {
                return Ok(());
            };
            let mut doc = tx.entity(f.kind.clone(), &f.id)?.unwrap_or(EntityDoc {
                kind: f.kind.clone(),
                id: f.id.clone(),
                rev: 0,
                status: None,
                doc: Value::Object(Map::new()),
            });
            kordlet_domain::apply(&mut doc, &Event::Fields(f));
            doc.rev += 1;
            tx.put_entity(&doc)
        })
        .unwrap();
        assert_eq!(j.readers().all_entities().unwrap(), before);
        assert_eq!(
            manifest::from_journal(&j, &pragmas()).unwrap(),
            report.manifest.unwrap()
        );
    }

    #[test]
    fn permission_profiles_become_explicit_bypass_enrollments_and_liveness_is_bucketed() {
        let v1 = V1Data::build(&[]);
        let dir = tempfile::tempdir().unwrap();
        let j = journal(dir.path());
        let report = manifest::import(&v1.db(), &j, &import_opts()).unwrap();
        let claude: Vec<_> = report
            .bypass_enrollments
            .iter()
            .filter(|e| e.harness == "claude")
            .collect();
        assert_eq!(claude.len(), 1);
        assert!(
            !claude[0].explicit,
            "claude runs on v1's default, which bypasses its permission checks"
        );
        assert!(
            report.bypass_enrollments.iter().all(|e| e.harness != "codex"),
            "codex was set to read_only"
        );
        let buckets = j
            .readers()
            .setting(kordlet_compat_v1::import::nodes::LIVENESS_KEY)
            .unwrap()
            .unwrap();
        let total: u64 = buckets
            .as_object()
            .unwrap()
            .values()
            .flat_map(|per| per.as_object().unwrap().values().map(|c| c.as_u64().unwrap()))
            .sum();
        assert_eq!(total, 12);
        let blobs = j
            .readers()
            .setting(kordlet_compat_v1::import::nodes::REGISTERED_BLOBS_KEY)
            .unwrap()
            .unwrap();
        assert_eq!(blobs[0]["rows"], json!(12));
        let digest = blobs[0]["sha256"].as_str().unwrap();
        assert!(
            j.cas()
                .contains(&kordlet_journal::cas::Sha256::from_hex(digest).unwrap())
                .unwrap()
        );
    }

    #[test]
    fn a_later_release_table_and_event_kind_are_kept_verbatim() {
        let v1 = V1Data::build(&["--no-running"]);
        // A later v1 release: a table this binary does not know, and an event kind it does not know.
        let conn = kordlet_journal::db::open(&v1.db(), kordlet_journal::db::Mode::ReadWrite, pragmas()).unwrap();
        conn.execute_batch(
            "CREATE TABLE later_things(id TEXT PRIMARY KEY, data TEXT NOT NULL);
             INSERT INTO later_things VALUES ('x', '{\"a\": 1}');
             INSERT INTO events(run_id, kind, data, created_at) VALUES (NULL, 'later.kind', '{}', '2026-01-01T00:00:00+00:00');",
        )
        .unwrap();
        drop(conn);
        let dir = tempfile::tempdir().unwrap();
        let j = journal(dir.path());
        let report = manifest::import(&v1.db(), &j, &import_opts()).unwrap();
        assert_eq!(report.unknown_tables, vec!["later_things".to_string()]);
        assert_eq!(
            report.manifest.clone().unwrap(),
            manifest::from_journal(&j, &pragmas()).unwrap()
        );
        assert!(
            j.readers()
                .entity(PASSTHROUGH, "later_things/[\"x\"]")
                .unwrap()
                .is_some()
        );
    }
}
