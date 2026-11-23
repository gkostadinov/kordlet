//! P1-14: the admin socket. The controller here serves no HTTP listener at all: the admin socket stands alone.

mod p1_14_support;

use std::path::PathBuf;

use kordlet_controller::admin_sock;
use kordlet_controller::startup::Extensions;
use kordlet_domain::View;
use kordlet_domain::entities::run::V1Entity as _;
use p1_14_support::*;
use serde_json::{Value, json};

async fn call(dir: PathBuf, req: Value) -> Value {
    tokio::task::spawn_blocking(move || admin_sock::call(&dir, &req))
        .await
        .unwrap()
        .expect("the admin socket answers")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pause_over_the_admin_socket_works_while_the_http_listener_is_down() {
    let data = tempfile::tempdir().unwrap();
    let run = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(data.path(), clock.clone());
    let readers = journal.readers();
    let mut cfg = config();
    cfg.run_dir = Some(run.path().to_path_buf());
    let h = start(journal, clock, cfg, Extensions::default());
    let dir = run.path().to_path_buf();

    let paused = call(dir.clone(), json!({"op": "pause"})).await;
    assert_eq!(paused, json!({"ok": true, "reply": {"ok": true, "paused": true}}));
    assert_eq!(h.live().setting("paused"), Some(json!(true)));
    let stored = readers
        .entity(kordlet_domain::entities::settings::KIND, "paused")
        .unwrap();
    assert_eq!(
        stored.map(|d| d.doc["data"].clone()),
        Some(json!(true)),
        "committed through the one writer"
    );

    let status = call(dir.clone(), json!({"op": "status"})).await;
    assert_eq!(status["ok"], true);
    assert_eq!(status["paused"], true);
    assert_eq!(status["read_only"], false);
    assert_eq!(status["last_seq"], h.live().last_seq());

    let resumed = call(dir.clone(), json!({"op": "resume"})).await;
    assert_eq!(resumed["reply"]["paused"], false);
    assert_eq!(h.live().setting("paused"), Some(json!(false)));

    // Redaction replaces one payload and journals the redaction, and the chain still verifies.
    let redacted = call(
        dir.clone(),
        json!({"op": "redact-event", "seq": 1, "reason": "test purge"}),
    )
    .await;
    assert_eq!(redacted["ok"], true, "{redacted}");
    let tombstone = readers.event(1).unwrap().unwrap();
    assert!(kordlet_types::event::is_tombstone(&tombstone.payload));
    let audit = readers.event(redacted["seq"].as_i64().unwrap()).unwrap().unwrap();
    assert_eq!(audit.kind, "system.event_redacted");
    assert!(h.journal().verify_chain(None).is_ok());
    let twice = call(dir.clone(), json!({"op": "redact-event", "seq": 1, "reason": "again"})).await;
    assert_eq!(twice["ok"], false);

    for bad in [
        json!({"op": "redact-event", "seq": 1}),
        json!({"op": "redact-event", "reason": "x"}),
        json!({"op": "reboot"}),
        json!({}),
    ] {
        let answer = call(dir.clone(), bad.clone()).await;
        assert_eq!(answer["ok"], false, "{bad}");
        assert!(answer["error"].as_str().is_some_and(|e| !e.is_empty()));
    }
    h.shutdown().await;
    // After the shutdown nobody listens any more.
    let gone = tokio::task::spawn_blocking(move || admin_sock::call(&dir, &json!({"op": "status"})))
        .await
        .unwrap();
    assert!(gone.is_err());
}

// The custody and release ops are answered over the admin socket as `kordlet admin custody` and `sign-release` send
// them: relayed to the custody process at `fx_socket` (here a stand-in that answers `keys`), and refused with a cause
// when the controller has none. The connection thread is not a runtime thread, so none of them may drop it unanswered.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn custody_and_release_ops_are_answered_over_the_admin_socket() {
    let fleet = json!({"public_key": "ab".repeat(32), "fingerprint": "SHA256:fleet"});
    let fx_dir = tempfile::tempdir().unwrap();
    let fx_socket = fx_dir.path().join("fx.sock");
    let listener = kordlet_net::ipc::bind(&kordlet_net::ipc::Endpoint::Unix(fx_socket.clone())).unwrap();
    let fx_stopper = listener.stopper();
    let answer = fleet.clone();
    std::thread::spawn(move || {
        kordlet_net::ipc::serve(
            listener,
            kordlet_net::ipc::PeerRule::same_user(),
            move |_peer: &kordlet_proc::PeerCred, req: Value| match req["op"].as_str() {
                Some("keys") => json!({"ok": true, "epoch": 5, "fleet": answer, "permit": null}),
                _ => json!({"ok": false, "error": "not this op"}),
            },
        )
    });

    for fx in [None, Some(fx_socket)] {
        let data = tempfile::tempdir().unwrap();
        let run = tempfile::tempdir().unwrap();
        let clock = ManualClock::at(T0);
        let journal = open_journal(data.path(), clock.clone());
        let mut cfg = config();
        cfg.run_dir = Some(run.path().to_path_buf());
        cfg.fx_socket = fx.clone();
        let h = start(journal, clock, cfg, Extensions::default());
        let dir = run.path().to_path_buf();

        let keys = call(dir.clone(), json!({"op": "custody-keys"})).await;
        let init = call(dir.clone(), json!({"op": "custody-key-init", "key": "permit"})).await;
        let publish = call(dir.clone(), json!({"op": "publish-release", "channel": "staging"})).await;
        let sign = call(dir.clone(), json!({"op": "sign-release"})).await;
        assert_eq!(publish["ok"], false, "{publish}");
        assert!(
            publish["error"].as_str().unwrap().contains("no signed manifest"),
            "{publish}"
        );
        assert_eq!(sign["ok"], false, "{sign}");
        assert_eq!(init["ok"], false, "{init}");
        if fx.is_none() {
            for answer in [&keys, &init] {
                assert_eq!(answer["ok"], false, "{answer}");
                assert!(answer["error"].as_str().unwrap().contains("fx_socket"), "{answer}");
            }
        } else {
            assert_eq!(keys["ok"], true, "{keys}");
            assert_eq!(keys["epoch"], 5);
            assert_eq!(keys["controller_epoch"], 0);
            assert_eq!(keys["fleet"], fleet);
            assert_eq!(keys["permit"], Value::Null);
            // A test host runs agents as its own user: no key is made on it.
            assert!(init["error"].as_str().unwrap().contains("shared_user"), "{init}");
        }
        // The controller still answers after them.
        assert_eq!(call(dir.clone(), json!({"op": "status"})).await["ok"], true);
        h.shutdown().await;
    }
    fx_stopper.stop();
}

async fn eval_call(dir: PathBuf, req: Value) -> Value {
    tokio::task::spawn_blocking(move || kordlet_net::ipc::call(&admin_sock::eval_endpoint(&dir), &req))
        .await
        .unwrap()
        .expect("the eval channel answers")
}

/// A variant kit of `layer` with one review rubric: its hash and its files as `kit-put` sends them.
fn variant(layer: &str, rubric: &str) -> (String, Value) {
    variant_with(layer, rubric, &[])
}

fn variant_with(layer: &str, rubric: &str, extra: &[(&str, &str)]) -> (String, Value) {
    use kordlet_kit::format::{KitFile, KitTree};
    let mut files = serde_json::Map::new();
    files.insert(
        "kit.toml".into(),
        json!(format!(
            "id = \"demo\"\nlayer = \"{layer}\"\nparent = \"{}\"\ncontext_cost = 0\n",
            "a".repeat(64)
        )),
    );
    files.insert("review/rubric.md".into(), json!(rubric));
    for (path, text) in extra {
        files.insert((*path).into(), json!(text));
    }
    let mut tree = KitTree::new();
    for (path, text) in &files {
        tree.insert(path.clone(), KitFile::text(text.as_str().unwrap()));
    }
    (kordlet_kit::hash::tree_hash(&tree), Value::Object(files))
}

/// The eval channel's kit-put: a variant's content reaches the controller's content store, admitted under the same
/// validator and the builtin's bounds, idempotent by hash and journaled as `eval`; a promotion names only a kit whose
/// content the controller holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_eval_channel_puts_a_variants_content_before_it_promotes_it() {
    let data = tempfile::tempdir().unwrap();
    let run = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(data.path(), clock.clone());
    let readers = journal.readers();
    let mut cfg = config();
    cfg.run_dir = Some(run.path().to_path_buf());
    let h = start(journal, clock, cfg, Extensions::default());
    let dir = run.path().to_path_buf();
    let scope = "project:demo";
    let (variant_hash, files) = variant("L3", "Check the tests.");
    let promote = |candidate: &str| {
        json!({"op": "kit-command", "command": {"op": "start_canary", "scope": scope, "candidate": candidate,
            "cause": null, "by": "eval", "expect_latest_us": null}})
    };

    // Before its content is put, a promotion is refused.
    let before = h.live().last_seq();
    let early = eval_call(dir.clone(), promote(&variant_hash)).await;
    assert_eq!(early["ok"], false, "{early}");
    assert!(early["error"].as_str().unwrap().contains("kit-put"), "{early}");
    assert_eq!(h.live().last_seq(), before);

    let put = json!({"op": "kit-put", "scope": scope, "variant": variant_hash, "files": files});
    let stored = eval_call(dir.clone(), put.clone()).await;
    assert_eq!(
        stored,
        json!({"ok": true, "variant": variant_hash, "new": true}),
        "{stored}"
    );
    let last = readers.event(h.live().last_seq()).unwrap().unwrap();
    assert_eq!(last.actor, "eval");
    assert_eq!(last.stream, format!("kit_variant:{variant_hash}"));
    let store = kordlet_kit::store::KitStore::new(h.journal().cas());
    assert!(
        store.get(&variant_hash).unwrap().is_some(),
        "in the controller's content store"
    );
    // Putting it again stores and journals nothing new.
    let seq = h.live().last_seq();
    let again = eval_call(dir.clone(), put).await;
    assert_eq!(again, json!({"ok": true, "variant": variant_hash, "new": false}));
    assert_eq!(h.live().last_seq(), seq);

    let put_of =
        |(hash, files): (String, Value)| json!({"op": "kit-put", "scope": scope, "variant": hash, "files": files});
    let big = "x".repeat(kordlet_kit::store::ADMIT_MAX_BYTES + 1);
    let with = |extra: &[(&str, &str)]| put_of(variant_with("L3", "Check the tests.", extra));
    // Each refusal with the words of its reason.
    let refused = [
        (with(&[("review/big.md", &big)]), "larger than"),
        (with(&[("kit.toml", "not a manifest")]), "validate"),
        (with(&[("../outside.md", "x")]), "validate"),
        (put_of(variant("L2", "Check the tests.")), "layer"),
        // A ladder past the builtin's bounds: a looser budget class.
        (
            with(&[(
                "recovery.toml",
                "[[ladder]]\ncode = \"code.tests_failed\"\nremedies = [\"repair_turn\"]\nbudget = \"quick\"\n",
            )]),
            "recovery.toml",
        ),
        // A routing table that names a provider the builtin does not rank, or changes a subagent's model.
        (
            with(&[(
                "routing.toml",
                "[[role]]\nrole = \"lead\"\nproviders = [\"elsewhere\"]\n",
            )]),
            "routing.toml",
        ),
        (
            with(&[("routing.toml", "[[model]]\nrole = \"implementer\"\nmodel = \"opus\"\n")]),
            "routing.toml",
        ),
        (
            json!({"op": "kit-put", "scope": scope, "variant": "c".repeat(64), "files": files}),
            "do not hash to the variant",
        ),
        (
            json!({"op": "kit-put", "scope": "nowhere", "variant": variant_hash, "files": files}),
            "unknown kit scope",
        ),
        (
            json!({"op": "kit-put", "scope": scope, "variant": variant_hash, "files": files, "by": "owner"}),
            "does not take \"by\"",
        ),
        (
            json!({"op": "kit-put", "scope": scope, "variant": variant_hash}),
            "needs a scope, a variant and its files",
        ),
        (
            json!({"op": "kit-put", "scope": scope, "variant": variant_hash, "files": {"review/rubric.md": 1}}),
            "is text",
        ),
        // A variant is recorded only with its content.
        (
            json!({"op": "kit-command", "command": {"op": "record_variant", "scope": scope,
                "variant": "d".repeat(64), "files": 1, "bytes": 1, "by": "eval"}}),
            "only with its content",
        ),
    ];
    let seq = h.live().last_seq();
    for (bad, why) in refused {
        let answer = eval_call(dir.clone(), bad.clone()).await;
        assert_eq!(answer["ok"], false, "{answer}");
        let error = answer["error"].as_str().unwrap_or_default();
        assert!(error.contains(why), "{why:?} not in {error:?}");
    }
    assert_eq!(h.live().last_seq(), seq, "nothing refused was journaled");

    let promoted = eval_call(dir.clone(), promote(&variant_hash)).await;
    assert_eq!(promoted, json!({"ok": true}), "{promoted}");
    let doc = eval_call(dir.clone(), json!({"op": "kit-doc", "scope": scope})).await;
    assert_eq!(doc["doc"]["champion"], json!(variant_hash));
    h.shutdown().await;
}

/// The eval role's power report reaches the domain through the eval channel, journaled as `eval`; the owner's mode
/// switch and the controller's own demotion are refused there, whoever they claim to be from.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_eval_channel_takes_the_power_report_and_refuses_the_mode_switch() {
    let data = tempfile::tempdir().unwrap();
    let run = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(data.path(), clock.clone());
    let readers = journal.readers();
    let mut cfg = config();
    cfg.run_dir = Some(run.path().to_path_buf());
    let h = start(journal, clock, cfg, Extensions::default());
    let dir = run.path().to_path_buf();
    let scope = "project:demo";
    let report = json!({"op": "kit-command", "command": {"op": "record_power", "scope": scope,
        "points": [[12, 0.3], [60, 0.85]], "volume": 62.4, "by": "owner"}});
    assert_eq!(eval_call(dir.clone(), report.clone()).await, json!({"ok": true}));
    let last = readers.event(h.live().last_seq()).unwrap().unwrap();
    assert_eq!(
        (last.actor.as_str(), last.kind.as_str()),
        ("eval", "learning_power.fields_set")
    );
    let evidence = kordlet_domain::command::kit::power_evidence(&*h.live(), scope).unwrap();
    assert_eq!(evidence.1, 62.4);
    let seq = h.live().last_seq();
    assert_eq!(eval_call(dir.clone(), report).await, json!({"ok": true}));
    assert_eq!(h.live().last_seq(), seq, "the same report again journals nothing");
    for (refused, why) in [
        (
            json!({"op": "set_mode", "scope": scope, "mode": "auto", "custody": "isolated", "by": "owner"}),
            "only the owner",
        ),
        (
            json!({"op": "demote_modes", "scopes": [scope], "custody": "shared_user", "reason": "x",
                "by": "controller"}),
            "only the controller",
        ),
    ] {
        let answer = eval_call(dir.clone(), json!({"op": "kit-command", "command": refused})).await;
        assert_eq!(answer["ok"], false, "{answer}");
        assert!(answer["error"].as_str().unwrap().contains(why), "{answer}");
    }
    assert_eq!(h.live().last_seq(), seq, "nothing refused was journaled");
    assert_eq!(
        kordlet_domain::command::kit::learning_mode(&*h.live(), scope),
        "observe"
    );
    h.shutdown().await;
}

/// Concurrent puts cannot pass the per-scope cap together: each reserves its place before it writes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_puts_hold_the_per_scope_cap() {
    let data = tempfile::tempdir().unwrap();
    let run = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(data.path(), clock.clone());
    let mut cfg = config();
    cfg.run_dir = Some(run.path().to_path_buf());
    let h = start(journal, clock, cfg, Extensions::default());
    let dir = run.path().to_path_buf();
    let put = |n: usize| {
        let (hash, files) = variant("L3", &format!("Check the tests, take {n}."));
        json!({"op": "kit-put", "scope": "project:race", "variant": hash, "files": files})
    };
    let first = admin_sock::EVAL_VARIANTS_PER_SCOPE - 2;
    for n in 0..first {
        assert_eq!(eval_call(dir.clone(), put(n)).await["ok"], true);
    }
    let racing: Vec<_> = (first..first + 6)
        .map(|n| tokio::spawn(eval_call(dir.clone(), put(n))))
        .collect();
    let mut taken = 0;
    for r in racing {
        let answer = r.await.unwrap();
        if answer["ok"] == true {
            taken += 1;
        } else {
            assert!(
                answer["error"].as_str().unwrap().contains("variants already"),
                "{answer}"
            );
        }
    }
    assert_eq!(taken, 2, "exactly the places left");
    let held = h
        .live()
        .docs_of(&kordlet_types::EntityKind::new(
            kordlet_domain::command::kit::VARIANT_KIND,
        ))
        .into_iter()
        .filter(|d| d.doc["scope"] == "project:race")
        .count();
    assert_eq!(held, admin_sock::EVAL_VARIANTS_PER_SCOPE);
    h.shutdown().await;
}

/// The eval plane's kit storage is bounded per scope: past the cap a new variant is refused, while a variant it holds
/// can still be put again and another scope still takes its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_eval_channel_stores_a_bounded_number_of_variants_per_scope() {
    let data = tempfile::tempdir().unwrap();
    let run = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(data.path(), clock.clone());
    let mut cfg = config();
    cfg.run_dir = Some(run.path().to_path_buf());
    let h = start(journal, clock, cfg, Extensions::default());
    let dir = run.path().to_path_buf();
    let put = |scope: &str, layer: &str, n: usize| {
        let (hash, files) = variant(layer, &format!("Check the tests, round {n}."));
        json!({"op": "kit-put", "scope": scope, "variant": hash, "files": files})
    };
    for n in 0..admin_sock::EVAL_VARIANTS_PER_SCOPE {
        let answer = eval_call(dir.clone(), put("project:demo", "L3", n)).await;
        assert_eq!(answer["new"], true, "{n}: {answer}");
    }
    let seq = h.live().last_seq();
    let full = eval_call(
        dir.clone(),
        put("project:demo", "L3", admin_sock::EVAL_VARIANTS_PER_SCOPE),
    )
    .await;
    assert_eq!(full["ok"], false);
    assert!(full["error"].as_str().unwrap().contains("variants already"), "{full}");
    assert_eq!(h.live().last_seq(), seq);
    let again = eval_call(dir.clone(), put("project:demo", "L3", 0)).await;
    assert_eq!((again["ok"].clone(), again["new"].clone()), (json!(true), json!(false)));
    let other = eval_call(dir.clone(), put("project:other", "L3", 0)).await;
    assert_eq!(other["ok"], true, "{other}");
    h.shutdown().await;
}

/// P7-07: the eval channel reads a scope's kit document and journals only the loop's own kit commands, as `eval`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_eval_channel_journals_only_the_loops_kit_commands_as_eval() {
    let data = tempfile::tempdir().unwrap();
    let run = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(data.path(), clock.clone());
    let readers = journal.readers();
    let mut cfg = config();
    cfg.run_dir = Some(run.path().to_path_buf());
    let h = start(journal, clock, cfg, Extensions::default());
    let dir = run.path().to_path_buf();
    let scope = "project:demo";
    let (candidate, files) = variant("L3", "Check the tests.");

    let empty = eval_call(dir.clone(), json!({"op": "kit-doc", "scope": scope})).await;
    assert_eq!(empty, json!({"ok": true, "doc": null}));
    let put = json!({"op": "kit-put", "scope": scope, "variant": candidate, "files": files});
    assert_eq!(eval_call(dir.clone(), put).await["ok"], true);

    // A promotion that claims to be the owner's is journaled as the eval plane's.
    let start_canary = json!({"op": "start_canary", "scope": scope, "candidate": candidate, "cause": null,
        "by": "owner", "expect_latest_us": null});
    let started = eval_call(dir.clone(), json!({"op": "kit-command", "command": start_canary})).await;
    assert_eq!(started, json!({"ok": true}));
    let last = readers.event(h.live().last_seq()).unwrap().unwrap();
    assert_eq!(last.actor, "eval");
    let doc = eval_call(dir.clone(), json!({"op": "kit-doc", "scope": scope})).await;
    assert_eq!(doc["doc"]["champion"], json!(candidate));
    assert_eq!(doc["doc"]["canary"]["phase"], "canary");

    let refused = [
        // Moving a pointer for any reason but a rollback, and lifting a pause, stay the owner's.
        json!({"op": "kit-command", "command": {"op": "set_champion", "scope": scope, "variant": null,
            "reason": "owner", "cause": null, "by": "eval", "expect_latest_us": null}}),
        json!({"op": "kit-command", "command": {"op": "set_promotions", "scope": scope, "paused": false,
            "needs_you": null, "audit": null, "by": "eval"}}),
        // A rollback goes back only to a kit the scope ran before.
        json!({"op": "kit-command", "command": {"op": "set_champion", "scope": scope, "variant": "c".repeat(64),
            "reason": "rolled_back", "cause": "x", "by": "eval", "expect_latest_us": null}}),
        // A field the domain would ignore is refused, not dropped.
        json!({"op": "kit-command", "command": {"op": "set_canary", "scope": scope, "candidate": candidate,
            "phase": "probation", "by": "eval", "force": true}}),
        // The admin ops are not served here.
        json!({"op": "pause"}),
        json!({"op": "redact-event", "seq": 1, "reason": "x"}),
        json!({"op": "kit-doc"}),
        json!({}),
    ];
    let before = h.live().last_seq();
    for bad in refused {
        let answer = eval_call(dir.clone(), bad.clone()).await;
        assert_eq!(answer["ok"], false, "{bad}");
        assert!(answer["error"].as_str().is_some_and(|e| !e.is_empty()));
    }
    assert_eq!(h.live().last_seq(), before, "nothing refused was journaled");
    assert_eq!(
        h.live().setting("paused"),
        None,
        "the eval channel cannot pause the controller"
    );

    // A rollback with its cause is the loop's to make.
    let rollback = json!({"op": "set_champion", "scope": scope, "variant": null, "reason": "rolled_back",
        "cause": "first-pass failures rose", "by": "eval", "expect_latest_us": null});
    let rolled = eval_call(dir.clone(), json!({"op": "kit-command", "command": rollback})).await;
    assert_eq!(rolled, json!({"ok": true}), "{rolled}");
    let doc = eval_call(dir.clone(), json!({"op": "kit-doc", "scope": scope})).await;
    assert_eq!(doc["doc"]["champion"], Value::Null);
    h.shutdown().await;
}

/// Submits `cmd` as `actor` and answers the reply.
async fn as_actor(h: &kordlet_controller::Handle, cmd: kordlet_domain::Command, actor: &str) -> kordlet_domain::Reply {
    h.submit(kordlet_domain::Submission::new(cmd, kordlet_domain::Actor::new(actor)))
        .await
        .expect("accepted")
}

/// P7-03: the eval channel queues a candidate replay as `eval` and reads it back: the step's status and result, and
/// its custody sessions' settled usage from the journaled spend record once the step finished. The hidden case and the
/// oracle stay in the content store: the step names only their blob. A malformed request, and any request before
/// custody is isolated, is refused and journals nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_eval_channel_queues_a_replay_and_reads_it_back() {
    use kordlet_domain::Command;
    use kordlet_domain::command::{link, system, worker};
    let data = tempfile::tempdir().unwrap();
    let run = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(data.path(), clock.clone());
    let mut cfg = config();
    cfg.run_dir = Some(run.path().to_path_buf());
    cfg.domain = kordlet_domain::config::Config::from_v1(
        &json!({"projects": {"demo": {"allowed_harnesses": ["codex"], "max_attempts": 2}}}),
    );
    // The worker attests its replay needs in a link beat.
    cfg.flags.set(kordlet_types::Flag::LinkV2, true);
    // A custody process that opens any lease and settles each session at 0.07 dollars, and the custody store's key.
    let fx_dir = tempfile::Builder::new().prefix("kfxa").tempdir_in("/tmp").unwrap();
    let fx_socket = fx_dir.path().join("fx.sock");
    let listener = kordlet_net::ipc::bind(&kordlet_net::ipc::Endpoint::Unix(fx_socket.clone())).unwrap();
    let fx_stopper = listener.stopper();
    let fx_seen: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let seen = fx_seen.clone();
    std::thread::spawn(move || {
        kordlet_net::ipc::serve(
            listener,
            kordlet_net::ipc::PeerRule::same_user(),
            move |_: &kordlet_proc::PeerCred, req: Value| {
                let op = req["op"].as_str().unwrap_or_default().to_string();
                seen.lock().unwrap().push(op.clone());
                match op.as_str() {
                    "boot" => json!({"ok": true, "boot": "boot-1"}),
                    "open" => json!({"ok": true, "session": "s"}),
                    "end" => json!({"ok": true, "usage": {"requests": 3, "input_tokens": 30, "output_tokens": 9,
                        "cost_usd": 0.07}}),
                    _ => json!({"ok": false, "error": "unknown"}),
                }
            },
        )
    });
    let store_dir = fx_dir.path().join("store");
    kordlet_secrets::SecretStore::write(
        &kordlet_secrets::file::FileStore::new(&store_dir),
        &kordlet_testkit::sut::test_grant(),
        &"metered/p".parse().unwrap(),
        &kordlet_secrets::Secret::from_string("sk-test-key-of-the-admin-test-0123".into()),
    )
    .unwrap();
    cfg.custody = Some(kordlet_controller::fx_sessions::CustodyConfig {
        fx_socket,
        fx_seal_key: kordlet_secrets::seal::OpenKey::generate(&mut kordlet_secrets::sign::OsEntropy).seal_key(),
        store_dir,
        providers: [(
            "p".to_string(),
            kordlet_controller::fx_sessions::ProviderTerms {
                slot: "metered/p".into(),
                price: kordlet_exec::broker::Price {
                    usd_per_mtok_in: 0.1,
                    usd_per_mtok_out: 0.2,
                },
                max_spend_cap_usd: 1.0,
                models: vec!["small".into()],
                production: None,
            },
        )]
        .into(),
    });
    // The controller's record of the owner's login uid on the worker's host.
    let owners = kordlet_domain::entities::settings::Setting::new(
        kordlet_domain::sched::eligible::REPLAY_OWNER_UIDS,
        json!({"worker-1": 502}),
    )
    .to_doc(kordlet_domain::sched::eligible::REPLAY_OWNER_UIDS, 1);
    journal.writer().submit(move |tx| tx.put_entity(&owners)).await.unwrap();
    let h = start(journal.clone(), clock, cfg, Extensions::default());
    let dir = run.path().to_path_buf();
    let replay = json!({"project": "demo", "kit_hash": kordlet_kit::Kit::load_embedded().hash(), "replicates": 1,
        "case": {"case_id": "case-secret-1", "card_id": "card-1", "base_commit": "a".repeat(40),
            "accepted_commit": "b".repeat(40), "brief": "Fix the parser quietly", "base_time_us": 5},
        "oracle": {"files": [{"path": "tests/p_test.rs", "hex": hex::encode("hidden test")}],
            "checks": [{"name": "parse", "argv": ["cargo", "test"]}]},
        "model": {"wire": "openai", "model": "small", "max_tokens": 4096, "turn_timeout_s": 300},
        "terms": {"provider": "p", "models": ["small"], "spend_cap_usd": 1.0}});
    let seq = h.live().last_seq();
    let not_isolated = eval_call(dir.clone(), json!({"op": "queue-replay", "replay": replay})).await;
    assert_eq!(not_isolated["ok"], false, "{not_isolated}");
    let isolated = kordlet_secrets::custody::CustodyCheck {
        isolation: kordlet_secrets::custody::CustodyIsolation::Isolated,
        reason: None,
    };
    kordlet_controller::release::record_custody(&journal, isolated, kordlet_types::TsUs(T0)).unwrap();
    let seq = seq.max(h.live().last_seq());
    for bad in [
        {
            let mut b = replay.clone();
            b["replicates"] = json!(0);
            b
        },
        {
            let mut b = replay.clone();
            b["oracle"]["files"][0]["path"] = json!("../escape");
            b
        },
        {
            let mut b = replay.clone();
            b.as_object_mut().unwrap().remove("oracle");
            b
        },
    ] {
        let refused = eval_call(dir.clone(), json!({"op": "queue-replay", "replay": bad})).await;
        assert_eq!(refused["ok"], false, "{refused}");
    }
    assert_eq!(h.live().last_seq(), seq, "nothing journaled");
    let queued = eval_call(dir.clone(), json!({"op": "queue-replay", "replay": replay})).await;
    assert_eq!(queued["ok"], true, "{queued}");
    let job_id = queued["job_id"].as_str().unwrap().to_string();
    let step = h.live().step(&job_id).unwrap().to_v1();
    let text = step.to_string();
    assert!(
        !text.contains("case-secret-1") && !text.contains("quietly") && !text.contains(&"b".repeat(40)),
        "the step holds none of the hidden case: {text}"
    );
    let hidden = admin_sock::hidden_of(&h.journal().cas(), &step).unwrap();
    assert_eq!(hidden.case["case_id"], "case-secret-1");
    assert_eq!(hidden.oracle.files[0].1, b"hidden test");
    let read = eval_call(dir.clone(), json!({"op": "replay-result", "job_id": job_id})).await;
    assert_eq!(read["ok"], true, "{read}");
    assert_eq!(
        (read["status"].clone(), read["settled"].clone()),
        (json!("queued"), Value::Null)
    );
    // An attested worker claims the step and completes it; the custody sessions journaled what the attempt spent.
    let register = worker::Cmd::Register {
        worker_id: "worker-1".into(),
        body: json!({"id": "worker-1", "machine": "host-a", "harnesses": ["codex"], "projects": ["demo"],
            "capacity": 1, "version": "release-a", "capabilities": ["os:linux"]})
        .as_object()
        .cloned()
        .unwrap(),
    };
    as_actor(&h, Command::Worker(register), "node:worker-1").await;
    let beat = link::Cmd::Beat {
        worker_id: "worker-1".into(),
        boot: 1,
        sequence: 1,
        telemetry: json!({"replay": {"os": "linux", "egress_enforced": true, "canary_at_us": T0 - 1,
            "dedicated_user": true, "uid": 501}}),
        held: Vec::new(),
    };
    as_actor(&h, Command::Link(beat), "node:worker-1").await;
    let claim = worker::Cmd::Claim {
        worker_id: "worker-1".into(),
        interactive: false,
        ticket: None,
    };
    let kordlet_domain::Reply::Claim { job: Some(job) } = as_actor(&h, Command::Worker(claim), "node:worker-1").await
    else {
        panic!("the attested worker claims the replay");
    };
    let attempt = job["attempt"].as_i64().unwrap();
    let record = system::Cmd::RecordReplaySpend {
        step_id: job_id.clone(),
        attempt,
        account: json!({"spent_usd": 0.0}),
    };
    let refused = h
        .submit(kordlet_domain::Submission::new(
            Command::System(record),
            kordlet_domain::Actor::new("eval"),
        ))
        .await;
    assert!(refused.is_err(), "only the custody sessions record spending");
    // The controller's custody sessions open the running attempt's session in the custody process on their sweep.
    let opened = async {
        while !fx_seen.lock().unwrap().iter().any(|op| op == "open") {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(20), opened)
        .await
        .expect("the custody sessions opened the attempt's session");
    // The worker reports the replicate's session ended (as its route does): the custody session ends, settled.
    let sessions = h
        .service_state("fx_sessions")
        .and_then(|s| s.downcast::<kordlet_controller::fx_sessions::FxSessions>().ok())
        .expect("the custody sessions run");
    let at = kordlet_types::link::AttemptRef {
        step_id: job_id.clone(),
        attempt,
    };
    let usage = tokio::task::spawn_blocking(move || sessions.end_replicate(&at, 0))
        .await
        .unwrap();
    assert_eq!(usage["cost_usd"], 0.07, "{usage}");
    let complete = worker::Cmd::Complete {
        worker_id: "worker-1".into(),
        body: json!({"job_id": job_id, "lease_token": job["lease_token"], "result": {"ok": true,
            "summary": "1 replicate", "data": {"records": [{"case_id": job_id, "replicate": 0, "cost_usd": 9.99,
            "oracle_passed": true}]}}})
        .as_object()
        .cloned()
        .unwrap(),
    };
    as_actor(&h, Command::Worker(complete), "node:worker-1").await;
    let read = eval_call(dir.clone(), json!({"op": "replay-result", "job_id": job_id})).await;
    fx_stopper.stop();
    assert_eq!(read["status"], "succeeded", "{read}");
    assert_eq!(read["settled"]["cost_usd"], 0.07, "{read}");
    assert_eq!(read["settled"]["sessions"], 1);
    assert_eq!(
        read["records"][0]["cost_usd"], 0.07,
        "the settled cost, never the worker's"
    );
    assert_eq!(read["records"][0]["oracle_passed"], true);
    let other = eval_call(dir.clone(), json!({"op": "replay-result", "job_id": "job-none"})).await;
    assert_eq!(other["ok"], false);
    // A replay queued under an idempotency key is queued once: asked again (an answer the eval role lost), the
    // channel answers the same step and journals nothing.
    let mut keyed = replay.clone();
    keyed["idempotency_key"] = json!("replay:run-1:case-secret-1:candidate");
    let first = eval_call(dir.clone(), json!({"op": "queue-replay", "replay": keyed})).await;
    assert_eq!((&first["ok"], &first["new"]), (&json!(true), &json!(true)), "{first}");
    let seq = h.live().last_seq();
    let again = eval_call(dir.clone(), json!({"op": "queue-replay", "replay": keyed})).await;
    assert_eq!(
        (&again["job_id"], &again["run_id"], &again["new"]),
        (&first["job_id"], &first["run_id"], &json!(false)),
        "{again}"
    );
    assert_eq!(h.live().last_seq(), seq, "nothing journaled again");
    keyed["idempotency_key"] = json!("not a key");
    let refused = eval_call(dir.clone(), json!({"op": "queue-replay", "replay": keyed})).await;
    assert_eq!(refused["ok"], false, "{refused}");
    h.shutdown().await;
}

/// P7-08: the eval channel files a weakness's source card once: a backlog card journaled as `eval` with autopilot off
/// and neither merge nor deploy allowed; filing the same weakness again answers that card. The domain refuses the
/// command from any other actor, the owner's admin socket does not serve the op, and a request past the wire limit is
/// refused before it reaches the writer while a long body within it is clipped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_eval_channel_files_a_weakness_source_card_once() {
    use kordlet_domain::Command;
    use kordlet_domain::command::system;
    let data = tempfile::tempdir().unwrap();
    let run = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(data.path(), clock.clone());
    let mut cfg = config();
    cfg.run_dir = Some(run.path().to_path_buf());
    cfg.domain = kordlet_domain::config::Config::from_v1(
        &json!({"projects": {"kordlet": {"allowed_harnesses": ["codex"], "max_attempts": 2}}}),
    );
    let h = start(journal, clock, cfg, Extensions::default());
    let dir = run.path().to_path_buf();
    let card = json!({"project": "kordlet", "weakness_key": "failure:code.controller_panic",
        "title": "The controller panics on a malformed beat", "body": "Seen 4 times in the window.",
        "evidence": ["case-1", "step-9"]});

    let filed = eval_call(dir.clone(), json!({"op": "file-source-card", "card": card})).await;
    assert_eq!((&filed["ok"], &filed["filed"]), (&json!(true), &json!(true)), "{filed}");
    let card_id = filed["card_id"].as_str().unwrap().to_string();
    let doc = h.live().card(&card_id).unwrap().to_v1();
    assert_eq!(
        (&doc["lane"], &doc["autopilot"], &doc["created_by"]),
        (&json!("backlog"), &json!(false), &json!("eval"))
    );
    assert_eq!(doc["terminal_permissions"], json!({"merge": false, "deploy": false}));
    assert!(doc["description"].as_str().unwrap().contains("- step-9"), "{doc}");

    let mut again = card.clone();
    again["body"] = json!("Seen 9 times in the window.");
    let twice = eval_call(dir.clone(), json!({"op": "file-source-card", "card": again})).await;
    assert_eq!(twice, json!({"ok": true, "card_id": card_id, "filed": false}));

    // Any other actor is refused by the domain, and the owner's admin socket does not serve the op.
    for actor in ["owner", "system", "node:worker-1", "brain:a", "custody"] {
        let cmd = Command::System(system::Cmd::FileSourceCard {
            body: card.as_object().cloned().unwrap(),
        });
        let refused = h
            .submit(kordlet_domain::Submission::new(cmd, kordlet_domain::Actor::new(actor)))
            .await;
        assert!(refused.is_err(), "{actor}");
    }
    let owner = call(dir.clone(), json!({"op": "file-source-card", "card": card})).await;
    assert_eq!(owner["ok"], false, "{owner}");

    // A long body is clipped; a request past the wire limit, extra fields and malformed cards are refused.
    let mut long = card.clone();
    long["weakness_key"] = json!("unclassified");
    long["body"] = json!("x".repeat(system::SOURCE_CARD_BODY_MAX * 2));
    let clipped = eval_call(dir.clone(), json!({"op": "file-source-card", "card": long})).await;
    assert_eq!(clipped["filed"], true, "{clipped}");
    let text = h.live().card(clipped["card_id"].as_str().unwrap()).unwrap().to_v1()["description"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(text.ends_with("Evidence:\n- case-1\n- step-9") && text.contains(system::SOURCE_CARD_CLIPPED));
    assert!(text.len() < system::SOURCE_CARD_BODY_MAX + 200);
    let seq = h.live().last_seq();
    let mut huge = card.clone();
    huge["weakness_key"] = json!("failure:huge");
    huge["body"] = json!("y".repeat(system::SOURCE_CARD_WIRE_MAX));
    for bad in [
        json!({"op": "file-source-card", "card": huge}),
        json!({"op": "file-source-card", "card": card, "by": "owner"}),
        json!({"op": "file-source-card"}),
        json!({"op": "file-source-card", "card": {"project": "kordlet", "weakness_key": "Not A Key",
            "title": "t", "body": "b"}}),
        json!({"op": "file-source-card", "card": {"project": "nowhere", "weakness_key": "failure:x",
            "title": "t", "body": "b"}}),
    ] {
        let answer = eval_call(dir.clone(), bad.clone()).await;
        assert_eq!(answer["ok"], false, "{bad}");
    }
    assert_eq!(h.live().last_seq(), seq, "a refused card journals nothing");
    h.shutdown().await;
}
