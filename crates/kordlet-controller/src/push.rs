//! Web Push: stops reach the owner's phone (`ARCHITECTURE.md` 4.9).
//!
//! The owner's browser subscriptions are kept in the setting [`SUBSCRIPTIONS_KEY`]. In parity mode a push is sent
//! when a run becomes `blocked` (`run.blocked`); approvals add theirs when they exist. A push carries an opaque id and
//! a generic title only, never card or run text: the phone opens the hub to read the rest.
//!
//! The encryption (RFC 8291) and the VAPID token live in `kordlet_api::v2::push`, the crate with the cryptography;
//! the binary installs that [`Sender`] at start ([`install`]). The service sends only while this controller holds
//! the write authority, so a sidecar or a controller before the flip never pushes, and only for events committed
//! after it started, never for history. A subscription the push service answers 404 or 410 for is removed.

use std::sync::{Arc, OnceLock};

use kordlet_journal::Journal;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::bus::StreamItem;

/// The setting that holds the subscriptions.
pub const SUBSCRIPTIONS_KEY: &str = "push.subscriptions";
/// The service's name.
pub const SERVICE: &str = "push";
/// The most subscriptions kept (oldest dropped first).
pub const MAX_SUBSCRIPTIONS: usize = 20;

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

fn store(journal: &Journal, list: Vec<Subscription>) -> Result<(), String> {
    let value = serde_json::to_value(list).map_err(|e| e.to_string())?;
    journal
        .writer()
        .submit(move |tx| tx.put_setting(SUBSCRIPTIONS_KEY, &value))
        .wait()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Adds or replaces (by endpoint) a subscription; keeps at most [`MAX_SUBSCRIPTIONS`].
pub fn subscribe(journal: &Journal, subscription: Subscription) -> Result<(), String> {
    let mut list = subscriptions(journal);
    list.retain(|s| s.endpoint != subscription.endpoint && s.id != subscription.id);
    list.push(subscription);
    if list.len() > MAX_SUBSCRIPTIONS {
        let extra = list.len() - MAX_SUBSCRIPTIONS;
        list.drain(..extra);
    }
    store(journal, list)
}

/// Removes a subscription; answers whether it existed.
pub fn unsubscribe(journal: &Journal, id: &str) -> Result<bool, String> {
    let mut list = subscriptions(journal);
    let before = list.len();
    list.retain(|s| s.id != id);
    if list.len() == before {
        return Ok(false);
    }
    store(journal, list)?;
    Ok(true)
}

/// The push an event calls for, if any.
pub fn push_for(kind: &str, stream: &str, payload: &Value) -> Option<PushBody> {
    match kind {
        "run.blocked" => {
            let run = stream
                .strip_prefix("run:")
                .map(str::to_string)
                .or_else(|| payload.get("run_id").and_then(Value::as_str).map(str::to_string))?;
            Some(PushBody {
                id: run,
                title: BLOCKED_TITLE.to_string(),
            })
        }
        _ => None,
    }
}

/// Sends `body` to every subscription and removes the ones the push service no longer knows. Answers how many were
/// delivered.
pub fn fan_out(journal: &Journal, sender: &dyn Sender, body: &PushBody) -> usize {
    let list = subscriptions(journal);
    let mut delivered = 0;
    let mut gone = Vec::new();
    for s in &list {
        match sender.send(s, body) {
            Outcome::Delivered => delivered += 1,
            Outcome::Gone => gone.push(s.id.clone()),
            Outcome::Failed(e) => {
                tracing::warn!(target: "kordlet::push", error = %e, "a push could not be sent");
            }
        }
    }
    for id in gone {
        let _ = unsubscribe(journal, &id);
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
    let task = tokio::spawn(async move {
        let mut after = journal.readers().head().ok().flatten().map_or(0, |h| h.seq);
        loop {
            let mut stream = handle.subscribe(after);
            while let Some(item) = stream.next().await {
                match item {
                    StreamItem::Event(e) => {
                        after = e.seq;
                        if let Some(body) = push_for(&e.kind, &e.stream, &e.payload) {
                            let journal = journal.clone();
                            let sender = sender.clone();
                            let _ = tokio::task::spawn_blocking(move || fan_out(&journal, &*sender, &body)).await;
                        }
                    }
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
        assert!(!serde_json::to_string(&body).unwrap().contains("SECRET-CARD-TEXT"));
        assert!(push_for("run.completed", "run:run-7", &json!({})).is_none());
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
        let sender = Script(Mutex::new(Vec::new()));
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
}
