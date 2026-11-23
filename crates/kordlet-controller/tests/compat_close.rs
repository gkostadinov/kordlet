//! `kordlet admin compat close` over the admin socket: a preview that changes nothing, a refusal with plain reasons
//! while any precondition fails, and a closing only on the owner's tier 3 approval with a passkey, once.

mod p1_14_support;

use std::path::PathBuf;

use kordlet_controller::admin_sock;
use kordlet_controller::startup::Extensions;
use kordlet_domain::approval::{AssertionProof, Channel, Principal, t3_challenge};
use kordlet_domain::command::approval::Cmd as ApprovalCmd;
use kordlet_domain::entities::run::V1Entity as _;
use kordlet_domain::{Actor, Command, Submission};
use kordlet_journal::settings::{COMPAT_WINDOW_OPEN, V1_IMPORTED};
use kordlet_types::events::system::{FlagChanged, SystemEvent};
use kordlet_types::{Event, Flag, NewEvent, TsUs};
use p1_14_support::*;
use serde_json::{Value, json};

const DAY: i64 = 86_400 * TsUs::SECOND;

async fn call(dir: PathBuf, req: Value) -> Value {
    tokio::task::spawn_blocking(move || admin_sock::call(&dir, &req))
        .await
        .unwrap()
        .expect("the admin socket answers")
}

fn close(reason: &str, backup: Option<&std::path::Path>, confirm: bool) -> Value {
    json!({"op": "compat-close", "reason": reason, "backup": backup.map(|b| b.display().to_string()),
           "confirm": confirm})
}

fn failed(answer: &Value) -> Vec<String> {
    answer["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["ok"] == json!(false))
        .map(|c| c["name"].as_str().unwrap().to_string())
        .collect()
}

fn worker(id: &str, rust: bool) -> kordlet_types::EntityDoc {
    let mut capabilities = vec![json!("git-bundle-v1")];
    if rust {
        capabilities.push(json!(kordlet_types::events::effect::HEALTH_CHECK_CAPABILITY));
    }
    let row = json!({"id": id, "machine": "host-a", "harnesses": ["codex"], "projects": ["demo"], "capacity": 1,
                     "capabilities": capabilities, "registered_at": "2025-12-01T00:00:00+00:00"});
    kordlet_domain::entities::worker::Worker::from_v1(&row)
        .unwrap()
        .to_doc(id, 1)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_owners_passkey_approval_closes_the_window_once_every_precondition_holds() {
    let data = tempfile::tempdir().unwrap();
    let run = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(data.path(), clock.clone());
    // A flipped journal 20 days old, a flag turned on then, build mode on, a Python worker seen 3 days ago and a Rust
    // worker seen now.
    journal
        .writer()
        .submit(|tx| {
            tx.authority_acquire("controller:test", TsUs(T0 - 20 * DAY))?;
            tx.append(
                vec![NewEvent {
                    stream: "system".into(),
                    event: Event::System(SystemEvent::FlagChanged(FlagChanged::new(
                        Flag::TimeLedger,
                        true,
                        "owner",
                        None,
                    ))),
                    actor: "owner".into(),
                    cause: None,
                    corr: None,
                }],
                TsUs(T0 - 20 * DAY),
            )?;
            tx.put_setting(V1_IMPORTED, &json!({"tables": {}}))?;
            tx.put_setting(COMPAT_WINDOW_OPEN, &json!(true))?;
            tx.put_setting(kordlet_controller::release::BUILD_MODE_KEY, &json!(true))?;
            tx.put_entity(&worker("worker-py", false))?;
            tx.put_entity(&worker("worker-rs", true))?;
            tx.seen_put("worker-py", TsUs(T0 - 3 * DAY), "{}")?;
            tx.seen_put("worker-rs", TsUs(T0), "{}")
        })
        .wait()
        .unwrap();
    let readers = journal.readers();
    let mut cfg = config();
    cfg.run_dir = Some(run.path().to_path_buf());
    let h = start(journal, clock.clone(), cfg, Extensions::default());
    let dir = run.path().to_path_buf();
    let pending = |r: &kordlet_journal::ReadPool| {
        r.entities_of(kordlet_domain::entities::approval::KIND)
            .unwrap()
            .into_iter()
            .filter(|d| d.doc["status"] == json!("pending"))
            .count()
    };
    let head = readers.head().unwrap();

    // The preview changes nothing and names what fails: a v1 worker seen 3 days ago, no backup.
    let preview = call(dir.clone(), close("every worker speaks v2", None, false)).await;
    assert_eq!(
        (preview["ok"].clone(), preview["preview"].clone()),
        (json!(true), json!(true)),
        "{preview}"
    );
    assert_eq!(preview["ready"], json!(false));
    assert_eq!(failed(&preview), ["v1_workers", "backup"]);
    let workers = preview["checks"][2]["detail"].as_str().unwrap();
    assert!(
        workers.contains("worker-py") && !workers.contains("worker-rs"),
        "{workers}"
    );
    assert!(
        preview["would"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap().starts_with("build mode ends")),
        "{preview}"
    );
    // Confirmed, it is refused with the same plain reasons and asks nobody.
    let refused = call(dir.clone(), close("every worker speaks v2", None, true)).await;
    assert_eq!(refused["ok"], json!(false));
    let why = refused["error"].as_str().unwrap();
    assert!(why.starts_with("the compat window stays open: v1_workers: "), "{why}");
    assert!(why.contains("backup: no backup named"), "{why}");
    assert_eq!(readers.head().unwrap(), head, "nothing was written");
    assert_eq!(pending(&readers), 0, "no approval was asked for");

    // Twelve days on the Python worker has been quiet for 15 days; a backup of another journal is refused.
    clock.advance(12 * DAY);
    let other_dir = tempfile::tempdir().unwrap();
    let other = open_journal(other_dir.path(), clock.clone());
    other
        .writer()
        .submit(|tx| tx.put_setting("x", &json!(1)).map(|_| ()))
        .wait()
        .unwrap();
    other
        .writer()
        .submit(|tx| {
            tx.append(
                vec![NewEvent {
                    stream: "system".into(),
                    event: Event::System(SystemEvent::FlagChanged(FlagChanged::new(Flag::Slots, true, "x", None))),
                    actor: "x".into(),
                    cause: None,
                    corr: None,
                }],
                TsUs(T0),
            )
            .map(|_| ())
        })
        .wait()
        .unwrap();
    let foreign = scratch.path().join("foreign");
    kordlet_journal::backup::backup(&other, &foreign).unwrap();
    let wrong = call(dir.clone(), close("every worker speaks v2", Some(&foreign), false)).await;
    assert_eq!(failed(&wrong), ["backup"]);
    assert!(
        wrong["checks"][4]["detail"]
            .as_str()
            .unwrap()
            .contains("not of this journal")
    );
    let backup = scratch.path().join("fresh");
    kordlet_journal::backup::backup(h.journal(), &backup).unwrap();
    let ready = call(dir.clone(), close("every worker speaks v2", Some(&backup), false)).await;
    assert_eq!(ready["ready"], json!(true), "{ready}");

    // The first confirmed run asks the owner for a tier 3 approval and is refused.
    let asked = call(dir.clone(), close("every worker speaks v2", Some(&backup), true)).await;
    assert_eq!(asked["ok"], json!(false));
    let why = asked["error"].as_str().unwrap();
    assert!(why.contains("asks the owner"), "{why}");
    let id = why
        .split_whitespace()
        .find(|w| w.starts_with("ap-"))
        .expect("the approval's id")
        .to_string();
    let approval = readers
        .entity(kordlet_domain::entities::approval::KIND, &id)
        .unwrap()
        .expect("the approval");
    assert_eq!(approval.doc["tier"], json!("T3"));
    assert_eq!(approval.doc["kind"], json!("compat_close"));
    assert_eq!(compat_window_open(&readers), Some(json!(true)), "still open");

    // An agent cannot decide it, and the owner cannot accept it without a passkey.
    let decide = |principal: Principal, assertion: Option<AssertionProof>| {
        Submission::new(
            Command::Approval(ApprovalCmd::Decide {
                id: id.clone(),
                accepted: true,
                principal,
                assertion,
            }),
            Actor::new("owner"),
        )
    };
    assert!(h.submit(decide(Principal::Agent, None)).await.is_err(), "an agent");
    assert!(h.submit(decide(Principal::Brain, None)).await.is_err(), "a brain");
    assert!(
        h.submit(decide(Principal::Owner(Channel::Web), None)).await.is_err(),
        "the owner without a passkey"
    );
    let undecided = call(dir.clone(), close("every worker speaks v2", Some(&backup), true)).await;
    assert_eq!(undecided["ok"], json!(false), "still not approved: {undecided}");

    // The owner accepts it with a passkey assertion bound to this approval.
    let nonce = "nonce-of-one-ceremony".to_string();
    let sha = approval.doc["payload_sha256"].as_str().unwrap().to_string();
    let proof = AssertionProof {
        challenge: t3_challenge(&id, &sha, &nonce),
        nonce,
        started_us: T0 + 12 * DAY,
    };
    h.submit(decide(Principal::Owner(Channel::Mobile), Some(proof)))
        .await
        .expect("the owner accepts");
    // An approval for one reason does not close for another.
    let other_reason = call(dir.clone(), close("some other reason", Some(&backup), true)).await;
    assert_eq!(other_reason["ok"], json!(false));
    assert_eq!(compat_window_open(&readers), Some(json!(true)));

    let closed = call(dir.clone(), close("every worker speaks v2", Some(&backup), true)).await;
    assert_eq!(closed["ok"], json!(true), "{closed}");
    assert_eq!(closed["closed"], json!(true));
    assert_eq!(closed["approval"], json!(format!("approval:t3:{id}")));
    let event = readers.event(closed["seq"].as_i64().unwrap()).unwrap().unwrap();
    assert_eq!(event.kind, "system.compat_window_closed");
    assert_eq!(event.actor, "owner");
    assert_eq!(event.payload["reason"], json!("every worker speaks v2"));
    assert_eq!(event.payload["approval"], json!(format!("approval:t3:{id}")));
    assert!(event.payload["backup_head"].is_string());
    assert_eq!(event.payload["checks"]["v1_workers"]["ok"], json!(true));
    assert_eq!(compat_window_open(&readers), Some(json!(false)));
    assert!(
        readers.with(|c| Ok(kordlet_journal::retention::may_prune(c)?)).unwrap(),
        "retention starts"
    );
    assert!(
        !kordlet_controller::release::build_mode(h.journal()).unwrap(),
        "build mode ends"
    );
    let consumed = readers
        .entity(kordlet_domain::entities::approval::KIND, &id)
        .unwrap()
        .unwrap();
    assert_eq!(consumed.doc["status"], json!("consumed"), "one approval closes once");

    // Closing again is refused: nothing reopens or re-closes the window.
    let again = call(dir.clone(), close("every worker speaks v2", Some(&backup), true)).await;
    assert_eq!(again["ok"], json!(false));
    assert!(again["error"].as_str().unwrap().contains("closed already"), "{again}");
    let bad = call(dir.clone(), json!({"op": "compat-close", "confirm": true})).await;
    assert!(bad["error"].as_str().unwrap().contains("needs a reason"), "{bad}");
    h.shutdown().await;
}

fn compat_window_open(r: &kordlet_journal::ReadPool) -> Option<Value> {
    r.setting(COMPAT_WINDOW_OPEN).unwrap()
}

// A sidecar's journal (no authority) and a journal whose flip is days old are refused, each with its reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sidecar_and_a_fresh_flip_cannot_close_the_window() {
    let data = tempfile::tempdir().unwrap();
    let run = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(data.path(), clock.clone());
    let mut cfg = config();
    cfg.run_dir = Some(run.path().to_path_buf());
    let h = start(journal, clock.clone(), cfg, Extensions::default());
    let dir = run.path().to_path_buf();
    let sidecar = call(dir.clone(), close("r", None, false)).await;
    assert_eq!(failed(&sidecar), ["authority", "watch", "backup"]);
    assert!(sidecar["checks"][0]["detail"].as_str().unwrap().contains("sidecar"));
    h.journal()
        .writer()
        .submit(|tx| tx.authority_acquire("controller:test", TsUs(T0 - 3 * DAY)).map(|_| ()))
        .wait()
        .unwrap();
    let fresh = call(dir.clone(), close("r", None, false)).await;
    assert_eq!(failed(&fresh), ["watch", "backup"]);
    let watch = fresh["checks"][3]["detail"].as_str().unwrap();
    assert!(
        watch.starts_with("the flip was 3 days ago: the 14-day watch ends at 2026-01-12"),
        "{watch}"
    );
    h.shutdown().await;
}
