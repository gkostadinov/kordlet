//! P7-01: a worker reads the kit its leased attempt runs on, and nothing else.

mod p1_14_support;

use kordlet_controller::link_svc::{KitRefusal, MAX_KIT_BYTES, worker_kit};
use kordlet_controller::startup::Extensions;
use kordlet_kit::format::{KitFile, KitTree, Layer};
use kordlet_types::{EntityDoc, LeaseState, TsUs};
use p1_14_support::*;
use serde_json::json;

fn doc(kind: &'static str, id: &str, body: serde_json::Value) -> EntityDoc {
    EntityDoc {
        kind: kordlet_types::EntityKind::new(kind),
        id: id.into(),
        rev: 1,
        status: None,
        doc: body,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_reads_only_the_kit_of_its_own_leased_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    // A project-level (L3) variant, the project's champion since the start of time.
    let mut tree = KitTree::new();
    tree.insert(
        "kit.toml",
        KitFile::text(format!(
            "id = \"demo\"\nlayer = \"L3\"\nparent = \"{}\"\ncontext_cost = 0\n",
            "a".repeat(64)
        )),
    );
    tree.insert("review/rubric.md", KitFile::text("Check that tests cover the change."));
    let store = kordlet_kit::store::KitStore::new(journal.cas());
    let variant = store.put(&tree, &kordlet_kit::validate::Policy::default()).unwrap();
    let hash = kordlet_kit::layers::resolve_variants(&[(Layer::L3, variant.clone())], &store)
        .unwrap()
        .hash;
    let created = kordlet_types::rfc3339(TsUs(T0 - 60 * TsUs::SECOND));
    let docs = vec![
        doc(
            "kit",
            "project:demo",
            json!({"history": [{"variant": variant, "at_us": 0}]}),
        ),
        doc(
            "run",
            "run-1",
            json!({"id": "run-1", "project": "demo", "kind": "workspace", "status": "running",
            "created_at": created}),
        ),
        doc(
            "step",
            "job-1",
            json!({"id": "job-1", "run_id": "run-1", "project": "demo", "stage": "answer",
            "status": "running", "worker_id": "worker-1", "harness": "codex", "kit_executor": "codex",
            "kit_hash": hash, "kit_layers": ["builtin", "L3"], "attempt": 1, "created_at": created}),
        ),
    ];
    let lease = LeaseState {
        step: "job-1".into(),
        attempt: 1,
        token_hash: vec![0; 32],
        lease_until_us: (T0 + 600 * TsUs::SECOND) as u64,
        last_beat_us: T0 as u64,
    };
    journal
        .writer()
        .submit(move |tx| {
            for d in &docs {
                tx.put_entity(d)?;
            }
            tx.lease_put(&lease)
        })
        .wait()
        .unwrap();
    let h = start(journal, clock, config(), Extensions::default());
    let now = TsUs(T0);
    let answer = worker_kit(&h, "worker-1", &hash, now).expect("served");
    assert_eq!(answer["hash"], json!(hash));
    let variants = answer["variants"].as_array().unwrap();
    assert_eq!(variants.len(), 1, "the layers above the builtin kit only");
    assert_eq!(variants[0]["layer"], "L3");
    assert_eq!(variants[0]["variant"], json!(variant));
    assert_eq!(
        variants[0]["files"]["review/rubric.md"]["text"],
        "Check that tests cover the change."
    );
    assert_eq!(
        worker_kit(&h, "worker-2", &hash, now).unwrap_err(),
        KitRefusal::NotLeased,
        "another worker"
    );
    assert_eq!(
        worker_kit(&h, "worker-1", &"0".repeat(64), now).unwrap_err(),
        KitRefusal::NotLeased,
        "a kit no attempt records"
    );
    assert_eq!(
        worker_kit(&h, "worker-1", &hash, TsUs(T0 + 601 * TsUs::SECOND)).unwrap_err(),
        KitRefusal::NotLeased,
        "a lease that ran out"
    );
    const _: () = assert!(
        MAX_KIT_BYTES >= 5 * kordlet_kit::store::ADMIT_MAX_BYTES,
        "five admitted layers fit"
    );
    h.shutdown().await;
}
