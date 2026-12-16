//! P1-13: the v1 importer against synthetic v1 databases in the v1 data shape, written by the test builder from a
//! recorded v1 schema.

mod p1_13_support;

mod import {
    use kordlet_compat_v1::import::settings::PASSTHROUGH;
    use kordlet_compat_v1::manifest::{
        self, NAN, RowRef, TYPED, Typed, V1Row, hash_form, join, read_rows, table_infos,
    };
    use kordlet_compat_v1::tokens::TokenVault;
    use kordlet_types::events::system::SystemEvent;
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

    fn manifest_events(j: &kordlet_journal::Journal) -> Vec<kordlet_types::Envelope> {
        let mut out = Vec::new();
        let mut after = 0;
        loop {
            let batch = j.readers().events_after(after, 1000).unwrap();
            let Some(last) = batch.last() else { break };
            after = last.seq;
            out.extend(batch.into_iter().filter(|e| e.kind == "system.import_manifest"));
        }
        out
    }

    #[test]
    fn the_import_journals_one_manifest_event() {
        let v1 = V1Data::build(&[]);
        let dir = tempfile::tempdir().unwrap();
        let j = journal(dir.path());
        let may_prune = |j: &kordlet_journal::Journal| {
            j.readers()
                .with(|c| Ok(kordlet_journal::retention::may_prune(c)?))
                .unwrap()
        };
        assert!(may_prune(&j), "a journal without v1's data may prune");
        let first = manifest::import(&v1.db(), &j, &import_opts()).unwrap();
        assert!(first.manifest_journaled);
        // A v1 import opens the compat window by itself: retention prunes nothing the handback needs.
        assert_eq!(kordlet_journal::settings::V1_IMPORTED, manifest::MANIFEST_KEY);
        assert!(!may_prune(&j), "an imported journal prunes nothing");
        let events = manifest_events(&j);
        assert_eq!(events.len(), 1);
        let Ok(Event::System(SystemEvent::ImportManifest(m))) = events[0].event() else {
            panic!("a system.import_manifest event")
        };
        let source = first.manifest.clone().unwrap();
        assert_eq!(m.snapshot_sha256, source.snapshot_sha256);
        assert_eq!(m.tables.len(), source.tables.len());
        for (t, s) in m.tables.iter().zip(&source.tables) {
            assert_eq!(
                (t.name.as_str(), t.rows as u64, t.hash_root.as_str()),
                (s.name.as_str(), s.rows, s.hash_root.as_str())
            );
        }
        let max_id = rows_of(&v1.conn(), "events")
            .iter()
            .filter_map(|r| r.key[0].as_i64())
            .max()
            .unwrap();
        assert_eq!(m.v1_max_event_id, max_id);
        assert!(
            events[0].v1_cursor.is_none(),
            "the manifest event is not on v1's cursor"
        );
        let second = manifest::import(&v1.db(), &j, &import_opts()).unwrap();
        assert!(!second.manifest_journaled);
        assert_eq!(
            manifest_events(&j).len(),
            1,
            "an unchanged manifest is not journaled again"
        );
        v1.mutate();
        let third = manifest::import(&v1.db(), &j, &import_opts()).unwrap();
        assert!(third.manifest_journaled);
        assert_eq!(manifest_events(&j).len(), 2);
    }

    #[test]
    fn a_failed_import_leaves_no_snapshot_behind() {
        let v1 = V1Data::build(&["--no-running"]);
        let dir = tempfile::tempdir().unwrap();
        let j = journal(dir.path());
        let mut opts = import_opts();
        // A vault path whose parent is a file: opening the vault fails after the snapshot was taken.
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        opts.vault = Some(blocker.join("vault.sqlite3"));
        assert!(manifest::import(&v1.db(), &j, &opts).is_err());
        let snapshot = dir.path().join("v1-import").join("snapshot.sqlite3");
        assert!(!snapshot.exists(), "the snapshot copy is removed on failure");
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
        // Every typed entity reads its imported documents and writes them back unchanged.
        use kordlet_domain::entities as e;
        let mut kinds = 0;
        kinds += round_trip::<e::step::Step>(&j);
        kinds += round_trip::<e::run::Run>(&j);
        kinds += round_trip::<e::message::Message>(&j);
        kinds += round_trip::<e::worker::Worker>(&j);
        kinds += round_trip::<e::node::Node>(&j);
        kinds += round_trip::<e::card::Card>(&j);
        kinds += round_trip::<e::brainstorm::Brainstorm>(&j);
        kinds += round_trip::<e::settings::Setting>(&j);
        assert_eq!(kinds, TYPED.len() + 1, "every typed table and the settings are covered");
    }

    /// Reads every document of `T`'s kind through `from_v1` and checks `to_v1` gives it back; 1 when there was one.
    fn round_trip<T: kordlet_domain::entities::run::V1Entity>(j: &kordlet_journal::Journal) -> usize {
        let docs = j.readers().entities_of(T::KIND).unwrap();
        assert!(!docs.is_empty(), "{:?} has imported documents", T::KIND);
        for doc in &docs {
            let entity = T::from_v1(&doc.doc).unwrap();
            assert_eq!(entity.to_v1(), doc.doc, "{:?} {}", T::KIND, doc.id);
        }
        1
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
        assert_eq!(
            hits.len(),
            3,
            "the event, the job result and the message: {:?}",
            report.secret_hits
        );
        let event_hit = hits.iter().find(|h| h.v1_id.is_some()).unwrap();
        assert_eq!(event_hit.v1_id, Some(secret_id));
        let env = j.readers().events_after_v1(secret_id - 1, 1).unwrap().remove(0);
        assert_eq!(event_hit.seq, env.seq);
        // The document hits name the journal events that carry the job result and the message.
        let plan = v1.info["plan_job"].as_str().unwrap();
        let mut streams = Vec::new();
        for hit in hits.iter().filter(|h| h.v1_id.is_none()) {
            let env = j.readers().events_after(hit.seq - 1, 1).unwrap().remove(0);
            assert_eq!(env.seq, hit.seq);
            streams.push(env.stream.clone());
        }
        assert!(streams.iter().any(|s| s.contains(plan)), "{streams:?}");
        assert!(streams.iter().any(|s| s.contains("msg")), "{streams:?}");
        let shown = format!("{report:?}{}", serde_json::to_string(&report).unwrap());
        assert!(!shown.contains(&marker), "the report never carries the text");
        // The counts survive the process, in the manifest event.
        let events = manifest_events(&j);
        let Ok(Event::System(SystemEvent::ImportManifest(m))) = events[0].event() else {
            panic!("a system.import_manifest event")
        };
        assert_eq!(m.redaction_hits.get("canary"), Some(&json!(3)));
        assert!(!serde_json::to_string(&m).unwrap().contains(&marker));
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
        super::p1_13_support::archive(&v1.data(), &archive);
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
        let stored = j
            .readers()
            .setting(kordlet_compat_v1::import::nodes::BYPASS_KEY)
            .unwrap()
            .expect("the enrollments are stored");
        assert_eq!(stored, serde_json::to_value(&report.bypass_enrollments).unwrap());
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
    fn an_unknown_event_kind_in_the_middle_is_reported_as_a_cursor_mismatch() {
        // Known gap (see `import::events`): until the journal can carry a v1-visible event of an arbitrary kind,
        // an unknown kind followed by known ones shifts their cursors. The importer must say so, never hide it.
        let v1 = V1Data::build(&["--no-running"]);
        let conn = kordlet_journal::db::open(&v1.db(), kordlet_journal::db::Mode::ReadWrite, pragmas()).unwrap();
        conn.execute_batch(
            "INSERT INTO events(run_id, kind, data, created_at) VALUES (NULL, 'later.kind', '{}', '2026-01-01T00:00:00+00:00');
             INSERT INTO events(run_id, kind, data, created_at) VALUES (NULL, 'controller.paused', '{}', '2026-01-01T00:00:01+00:00');",
        )
        .unwrap();
        let last: i64 = conn.query_row("SELECT MAX(id) FROM events", [], |r| r.get(0)).unwrap();
        drop(conn);
        let dir = tempfile::tempdir().unwrap();
        let j = journal(dir.path());
        let report = manifest::import(&v1.db(), &j, &import_opts()).unwrap();
        assert_eq!(report.cursor_mismatches, vec![last]);
        assert!(
            j.readers()
                .entity(PASSTHROUGH, &format!("events/[{}]", last - 1))
                .unwrap()
                .is_some(),
            "the unknown row is kept verbatim"
        );
    }

    #[test]
    fn in_flight_and_foreign_artifact_files_are_skipped_and_gone_names_dropped() {
        let v1 = V1Data::build(&["--no-running"]);
        let artifacts = v1.data().join("artifacts");
        std::fs::write(artifacts.join("artifact-9.bundle.tmp"), b"partial").unwrap();
        std::fs::write(artifacts.join("notes"), b"not an artifact").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let j = journal(dir.path());
        let report = manifest::import(&v1.db(), &j, &import_opts()).unwrap();
        assert_eq!(report.artifacts, 2);
        let key = kordlet_compat_v1::import::artifacts::ARTIFACTS_KEY;
        let names = j.readers().setting(key).unwrap().unwrap();
        assert!(names.get("artifact-9.bundle.tmp").is_none());
        assert!(names.get("notes").is_none());
        let first = names.as_object().unwrap().keys().next().unwrap().clone();
        std::fs::remove_file(artifacts.join(&first)).unwrap();
        let report = manifest::import(&v1.db(), &j, &import_opts()).unwrap();
        assert_eq!(report.artifacts, 1);
        let names = j.readers().setting(key).unwrap().unwrap();
        assert!(names.get(&first).is_none(), "a removed file leaves the map");
    }

    #[test]
    fn an_archive_without_the_controller_key_is_incomplete() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("partial.tar.gz");
        let file = std::fs::File::create(&archive).unwrap();
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(file, flate2::Compression::default()));
        for (name, body) in [
            ("manifest.json", &b"{\"schema\": \"swarmhub.backup.v1\"}"[..]),
            ("controller.json", &b"{}"[..]),
            ("data/controller.sqlite3", &b""[..]),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o600);
            header.set_cksum();
            tar.append_data(&mut header, name, body).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap();
        let jdir = tempfile::tempdir().unwrap();
        let j = journal(jdir.path());
        let err = kordlet_compat_v1::import::artifacts::import_archive(&archive, &j, &import_opts()).unwrap_err();
        assert!(err.to_string().contains("keys/controller.key"), "{err}");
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
