//! Web Push: stops reach the owner's phone (`ARCHITECTURE.md` 4.9).
//!
//! The owner's browser subscriptions are kept in the setting [`SUBSCRIPTIONS_KEY`]. A push is sent when a run becomes
//! `blocked` (`run.blocked`) and when an approval starts waiting for the owner (v1's `approval.requested`, a deploy
//! approval recorded on a run, a participant's deploy request included, and the approval entity's `approval.opened`).
//! A push carries an opaque id and a fixed title only, never card or run text: the phone opens the hub to read the
//! rest. Each fixed title stands for one kind ([`kind_of`]), which the phone app uses to open the right screen.
//!
//! The encryption (RFC 8291) and the VAPID token live in `kordlet_api::v2::push`, the crate with the cryptography;
//! the binary installs that [`Sender`] at start ([`install`]). The service sends only while this controller holds
//! the write authority, so a sidecar or a controller before the flip never pushes, and only for events committed
//! after it started, never for history. A subscription the push service answers 404 or 410 for is removed.
//!
//! Sends run beside the event loop, every subscription on its own thread and within [`SEND_DEADLINE`], so a dead push
//! service never holds back the next event or another device. The list of subscriptions is read and changed in one
//! job on the journal's single writer thread, so a registration and a prune never undo each other.

use std::sync::{Arc, OnceLock, mpsc};
use std::time::{Duration, Instant};

use kordlet_journal::{Journal, TxError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::bus::StreamItem;

/// The setting that holds the subscriptions.
pub const SUBSCRIPTIONS_KEY: &str = "push.subscriptions";
/// The service's name.
pub const SERVICE: &str = "push";
/// The most subscriptions kept (oldest dropped first).
pub const MAX_SUBSCRIPTIONS: usize = 20;
/// How long a fan-out waits for the push services; a send still going after that finishes on its own, uncounted.
pub const SEND_DEADLINE: Duration = Duration::from_secs(25);
/// The most fan-outs at once; more wait for a turn without holding back the event loop.
pub const MAX_FAN_OUTS: usize = 4;
/// The most fan-outs that may wait for a turn. Beyond it a new push is skipped: every push says only that something
/// needs the owner, and the inbox shows all of it, so a long-dead push service never builds a backlog that arrives
/// minutes late.
pub const MAX_WAITING_FAN_OUTS: usize = 32;

/// One browser subscription.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subscription {
    pub id: String,
    /// The push service's URL for this browser.
    pub endpoint: String,
    /// The browser's P-256 public key, base64url (65 bytes uncompressed).
    pub p256dh: String,
    /// The browser's 16-byte authentication secret, base64url.
    pub auth: String,
}

/// What a push carries: an opaque id and a generic title.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushBody {
    pub id: String,
    pub title: String,
}

/// The generic title of a run that needs the owner.
pub const BLOCKED_TITLE: &str = "A run needs you";
/// The generic title of an approval waiting for the owner.
pub const APPROVAL_TITLE: &str = "An approval is waiting for you";

/// The kind a push's fixed title stands for, as the phone app reads it (`mobile/src/push/payload.ts`): `run` for a
/// blocked run (the id a run id), `approval` for a waiting approval (the id an approval id). Any other title, such as
/// the sentinel's page, has no kind, and the phone opens its inbox.
pub fn kind_of(body: &PushBody) -> Option<&'static str> {
    match body.title.as_str() {
        BLOCKED_TITLE => Some("run"),
        APPROVAL_TITLE => Some("approval"),
        _ => None,
    }
}

/// Kordlet's identifier grammar: an id that is not plain is never pushed.
fn plain_id(id: &str) -> Option<String> {
    let ok = (1..=128).contains(&id.len())
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    ok.then(|| id.to_string())
}

/// How a send went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Delivered,
    /// The push service no longer knows the subscription (404 or 410): remove it.
    Gone,
    Failed(String),
}

/// Sends one push.
pub trait Sender: Send + Sync {
    fn send(&self, subscription: &Subscription, body: &PushBody) -> Outcome;
}

static SENDER: OnceLock<Arc<dyn Sender>> = OnceLock::new();

/// Installs the sender (once, at start).
pub fn install(sender: Arc<dyn Sender>) {
    let _ = SENDER.set(sender);
}

/// The subscriptions.
pub fn subscriptions(journal: &Journal) -> Vec<Subscription> {
    journal
        .readers()
        .setting(SUBSCRIPTIONS_KEY)
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}

/// Reads the list, lets `change` edit it and writes it back, in one job on the journal's writer thread: no other
/// change to the list lands in between. The list is written only when `change` answers `true`.
fn update<R: Send + 'static>(
    journal: &Journal,
    change: impl FnOnce(&mut Vec<Subscription>) -> (bool, R) + Send + 'static,
) -> Result<R, String> {
    journal
        .writer()
        .submit(move |tx| {
            let mut list: Vec<Subscription> = tx
                .setting(SUBSCRIPTIONS_KEY)?
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            let (write, answer) = change(&mut list);
            if write {
                let value = serde_json::to_value(&list).map_err(|_| TxError::Internal)?;
                tx.put_setting(SUBSCRIPTIONS_KEY, &value)?;
            }
            Ok(answer)
        })
        .wait()
        .map(|c| c.value)
        .map_err(|e| e.to_string())
}

/// Adds or replaces (by endpoint) a subscription; keeps at most [`MAX_SUBSCRIPTIONS`].
pub fn subscribe(journal: &Journal, subscription: Subscription) -> Result<(), String> {
    update(journal, move |list| {
        list.retain(|s| s.endpoint != subscription.endpoint && s.id != subscription.id);
        list.push(subscription);
        if list.len() > MAX_SUBSCRIPTIONS {
            let extra = list.len() - MAX_SUBSCRIPTIONS;
            list.drain(..extra);
        }
        (true, ())
    })
}

/// Removes a subscription; answers whether it existed.
pub fn unsubscribe(journal: &Journal, id: &str) -> Result<bool, String> {
    let id = id.to_string();
    update(journal, move |list| {
        let before = list.len();
        list.retain(|s| s.id != id);
        let removed = list.len() != before;
        (removed, removed)
    })
}

/// Removes the subscriptions a push service no longer knows, matched by id and endpoint both, so one registered again
/// since the send was read stays. Answers how many were removed.
fn prune(journal: &Journal, gone: Vec<(String, String)>) -> Result<usize, String> {
    if gone.is_empty() {
        return Ok(0);
    }
    update(journal, move |list| {
        let before = list.len();
        list.retain(|s| !gone.iter().any(|(id, endpoint)| *id == s.id && *endpoint == s.endpoint));
        let removed = before - list.len();
        (removed > 0, removed)
    })
}

/// The push an event calls for, if any: a fixed title and an opaque id, nothing else from the event.
pub fn push_for(kind: &str, stream: &str, payload: &Value) -> Option<PushBody> {
    let field = |pointer: &str| payload.pointer(pointer).and_then(Value::as_str);
    let (id, title) = match kind {
        "run.blocked" => (stream.strip_prefix("run:").or_else(|| field("/run_id"))?, BLOCKED_TITLE),
        // v1's approval recorded on a run: a deploy waiting for the owner, a participant's deploy request included.
        "approval.requested" => (
            field("/data/approval_id").or_else(|| field("/approval_id"))?,
            APPROVAL_TITLE,
        ),
        // The approval entity, on `approval:<id>`.
        "approval.opened" => (
            stream.strip_prefix("approval:").or_else(|| field("/id"))?,
            APPROVAL_TITLE,
        ),
        _ => return None,
    };
    Some(PushBody {
        id: plain_id(id)?,
        title: title.to_string(),
    })
}

/// Sends `body` to every subscription and removes the ones the push service no longer knows. Answers how many were
/// delivered within [`SEND_DEADLINE`].
pub fn fan_out(journal: &Journal, sender: &Arc<dyn Sender>, body: &PushBody) -> usize {
    fan_out_within(journal, sender, body, SEND_DEADLINE)
}

/// [`fan_out`] with its deadline: each subscription is sent to on its own thread, so a slow one never holds back the
/// others, and one that has not answered by `deadline` counts as not delivered.
fn fan_out_within(journal: &Journal, sender: &Arc<dyn Sender>, body: &PushBody, deadline: Duration) -> usize {
    let (tx, rx) = mpsc::channel::<(Subscription, Outcome)>();
    for s in subscriptions(journal) {
        let (tx, sender, body) = (tx.clone(), sender.clone(), body.clone());
        let spawned = std::thread::Builder::new().name("kordlet-push".into()).spawn(move || {
            let outcome = sender.send(&s, &body);
            let _ = tx.send((s, outcome));
        });
        if let Err(e) = spawned {
            tracing::warn!(target: "kordlet::push", error = %e, "a push could not be started");
        }
    }
    drop(tx);
    let end = Instant::now() + deadline;
    let mut delivered = 0;
    let mut gone = Vec::new();
    loop {
        match rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
            Ok((_, Outcome::Delivered)) => delivered += 1,
            Ok((s, Outcome::Gone)) => gone.push((s.id, s.endpoint)),
            Ok((_, Outcome::Failed(e))) => {
                tracing::warn!(target: "kordlet::push", error = %e, "a push could not be sent");
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                tracing::warn!(target: "kordlet::push", "a push service did not answer in time");
                break;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    if let Err(e) = prune(journal, gone) {
        tracing::warn!(target: "kordlet::push", error = %e, "forgotten subscriptions could not be removed");
    }
    delivered
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: pushes for events committed from now on, while this controller holds authority and a sender
/// is installed.
pub fn service(deps: &crate::ServiceDeps) -> Option<crate::ServiceHandle> {
    let sender = SENDER.get()?.clone();
    let journal = deps.handle.journal().clone();
    if journal.readers().epoch().unwrap_or(0) == 0 {
        return None;
    }
    let handle = deps.handle.clone();
    let turns = Arc::new(tokio::sync::Semaphore::new(MAX_FAN_OUTS));
    let queued = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let task = tokio::spawn(async move {
        let mut after = journal.readers().head().ok().flatten().map_or(0, |h| h.seq);
        loop {
            let mut stream = handle.subscribe(after);
            while let Some(item) = stream.next().await {
                match item {
                    StreamItem::Event(e) => {
                        after = e.seq;
                        if let Some(body) = push_for(&e.kind, &e.stream, &e.payload) {
                            use std::sync::atomic::Ordering::SeqCst;
                            if queued.fetch_add(1, SeqCst) >= MAX_FAN_OUTS + MAX_WAITING_FAN_OUTS {
                                queued.fetch_sub(1, SeqCst);
                                tracing::warn!(target: "kordlet::push", seq = e.seq, "push backlog full; this push is skipped");
                                continue;
                            }
                            // Beside the loop: the next event is read while the push services answer.
                            let (journal, sender, turns, queued) =
                                (journal.clone(), sender.clone(), turns.clone(), queued.clone());
                            tokio::spawn(async move {
                                if let Ok(_turn) = turns.acquire_owned().await {
                                    let _ =
                                        tokio::task::spawn_blocking(move || fan_out(&journal, &sender, &body)).await;
                                }
                                queued.fetch_sub(1, SeqCst);
                            });
                        }
                    }
                    // `last_seq` is the last event this stream delivered (or the journal's head, for a cursor ahead
                    // of it): subscribing after it again replays the rest from the bus's ring or the journal, so a
                    // lag skips no event and loses no push.
                    StreamItem::Resync { last_seq } => {
                        after = last_seq;
                        break;
                    }
                    #[allow(unreachable_patterns)]
                    _ => {}
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    });
    Some(crate::ServiceHandle {
        name: SERVICE,
        state: None,
        task,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use kordlet_journal::OpenOpts;
    use kordlet_types::TsUs;
    use serde_json::json;

    use super::*;

    struct Fixed;
    impl kordlet_types::Clock for Fixed {
        fn now(&self) -> TsUs {
            TsUs(1_767_225_600_000_000)
        }
        fn monotonic_us(&self) -> u64 {
            0
        }
        fn continuous_us(&self) -> u64 {
            0
        }
    }

    fn journal(dir: &std::path::Path) -> Journal {
        let mut o = OpenOpts::new(Arc::new(Fixed));
        o.pragmas.fs_check = |_| Ok(kordlet_proc::FsKind::Local);
        o.reserve_bytes = 64 * 1024;
        Journal::open(dir, o).unwrap()
    }

    fn sub(id: &str, endpoint: &str) -> Subscription {
        Subscription {
            id: id.into(),
            endpoint: endpoint.into(),
            p256dh: "key".into(),
            auth: "auth".into(),
        }
    }

    struct Script(Mutex<Vec<(String, PushBody)>>);
    impl Sender for Script {
        fn send(&self, s: &Subscription, body: &PushBody) -> Outcome {
            self.0.lock().unwrap().push((s.id.clone(), body.clone()));
            if s.endpoint.contains("gone") {
                Outcome::Gone
            } else if s.endpoint.contains("slow") {
                std::thread::sleep(Duration::from_secs(3));
                Outcome::Delivered
            } else {
                Outcome::Delivered
            }
        }
    }

    #[test]
    fn a_blocked_run_pushes_an_opaque_id_and_a_generic_title_only() {
        let body = push_for(
            "run.blocked",
            "run:run-7",
            &json!({"summary": "SECRET-CARD-TEXT the deploy needs a token"}),
        )
        .unwrap();
        assert_eq!(body.id, "run-7");
        assert_eq!(body.title, BLOCKED_TITLE);
        assert_eq!(kind_of(&body), Some("run"));
        assert!(!serde_json::to_string(&body).unwrap().contains("SECRET-CARD-TEXT"));
        assert!(push_for("run.completed", "run:run-7", &json!({})).is_none());
    }

    #[test]
    fn a_new_approval_pushes_its_id_and_a_fixed_title_only() {
        // v1's deploy approval recorded on a run (the owner's own or a participant's request).
        let v1 = push_for(
            "approval.requested",
            "run:run-7",
            &json!({"data": {"approval_id": "approval-1", "environment": "SECRET-ENV", "head": "SECRET-HEAD"},
                    "run_id": "run-7"}),
        )
        .unwrap();
        assert_eq!(v1.id, "approval-1");
        assert_eq!(v1.title, APPROVAL_TITLE);
        assert_eq!(kind_of(&v1), Some("approval"));
        // The approval entity.
        let v2 = push_for(
            "approval.opened",
            "approval:ap-9",
            &json!({"id": "ap-9", "preview": "SECRET-PREVIEW", "subject": "SECRET-SUBJECT"}),
        )
        .unwrap();
        assert_eq!(v2.id, "ap-9");
        assert_eq!(kind_of(&v2), Some("approval"));
        for body in [&v1, &v2] {
            let text = serde_json::to_string(body).unwrap();
            assert!(!text.contains("SECRET"), "{text}");
        }
        // A decision, or an id that is not plain, pushes nothing.
        assert!(push_for("approval.decided", "approval:ap-9", &json!({})).is_none());
        assert!(push_for("approval.opened", "approval:../x", &json!({})).is_none());
        assert!(push_for("approval.requested", "run:r", &json!({"data": {}})).is_none());
        // A title of no kind (the sentinel's page) opens the inbox.
        let page = PushBody {
            id: "controller".into(),
            title: "Controller not responding".into(),
        };
        assert_eq!(kind_of(&page), None);
    }

    #[test]
    fn a_subscription_the_push_service_forgot_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let j = journal(dir.path());
        subscribe(&j, sub("a", "https://push.example.com/a")).unwrap();
        subscribe(&j, sub("b", "https://push.example.com/gone")).unwrap();
        // The same endpoint again replaces, never duplicates.
        subscribe(&j, sub("a2", "https://push.example.com/a")).unwrap();
        assert_eq!(subscriptions(&j).len(), 2);
        let sender: Arc<dyn Sender> = Arc::new(Script(Mutex::new(Vec::new())));
        let body = PushBody {
            id: "run-1".into(),
            title: BLOCKED_TITLE.into(),
        };
        assert_eq!(fan_out(&j, &sender, &body), 1);
        let left: Vec<String> = subscriptions(&j).into_iter().map(|s| s.id).collect();
        assert_eq!(left, ["a2"]);
        assert!(unsubscribe(&j, "a2").unwrap());
        assert!(!unsubscribe(&j, "a2").unwrap());
    }

    #[test]
    fn a_slow_push_service_holds_back_no_other_device() {
        let dir = tempfile::tempdir().unwrap();
        let j = journal(dir.path());
        subscribe(&j, sub("slow", "https://push.example.com/slow")).unwrap();
        subscribe(&j, sub("a", "https://push.example.com/a")).unwrap();
        subscribe(&j, sub("b", "https://push.example.com/b")).unwrap();
        let script = Arc::new(Script(Mutex::new(Vec::new())));
        let sender: Arc<dyn Sender> = script.clone();
        let body = PushBody {
            id: "run-1".into(),
            title: BLOCKED_TITLE.into(),
        };
        let started = Instant::now();
        assert_eq!(fan_out_within(&j, &sender, &body, Duration::from_millis(500)), 2);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the deadline bounds the fan-out"
        );
        let mut sent: Vec<String> = script.0.lock().unwrap().iter().map(|(id, _)| id.clone()).collect();
        sent.sort();
        assert_eq!(sent, ["a", "b", "slow"], "every device was sent to at once");
        assert_eq!(subscriptions(&j).len(), 3, "a slow device is not removed");
    }

    #[test]
    fn concurrent_registrations_and_prunes_lose_and_revive_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let j = journal(dir.path());
        for i in 0..8 {
            subscribe(
                &j,
                sub(&format!("old-{i}"), &format!("https://push.example.com/old-{i}")),
            )
            .unwrap();
        }
        std::thread::scope(|scope| {
            for i in 0..8 {
                let j = &j;
                scope.spawn(move || {
                    subscribe(
                        j,
                        sub(&format!("new-{i}"), &format!("https://push.example.com/new-{i}")),
                    )
                    .unwrap();
                });
                scope.spawn(move || {
                    let gone = vec![(format!("old-{i}"), format!("https://push.example.com/old-{i}"))];
                    assert_eq!(prune(j, gone).unwrap(), 1);
                });
            }
        });
        let mut left: Vec<String> = subscriptions(&j).into_iter().map(|s| s.id).collect();
        left.sort();
        let want: Vec<String> = (0..8).map(|i| format!("new-{i}")).collect();
        assert_eq!(left, want, "every registration kept, every pruned device gone");
        // A device registered again for the same endpoint since the send is not pruned by the old id.
        subscribe(&j, sub("again", "https://push.example.com/new-0")).unwrap();
        assert_eq!(
            prune(&j, vec![("new-0".into(), "https://push.example.com/new-0".into())]).unwrap(),
            0
        );
    }
}
