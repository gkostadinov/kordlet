//! Web Push: stops reach the owner's phone (`ARCHITECTURE.md` 4.9).
//!
//! The owner's browser subscriptions are kept in the setting [`SUBSCRIPTIONS_KEY`]. A push is sent when a run becomes
//! `blocked` (`run.blocked`) and when an approval starts waiting for the owner (v1's `approval.requested`, a deploy
//! approval recorded on a run, a participant's deploy request included, and the approval entity's `approval.opened`).
//! A push carries an opaque id and a fixed title only, never card or run text: the phone opens the hub to read the
//! rest. Each fixed title stands for one kind ([`kind_of`]), which the phone app uses to open the right screen. With
//! `waits_stops` an owner stop (`wait.opened`) pushes as a blocked run does, and a stop that names a recovery default
//! (`recovery_ladders`) says in Kordlet's own words what happens by itself and when; the stop's first two reminders
//! (15 minutes and 2 hours) push again with the time left; a default the policy took because nobody answered pushes
//! once more and says how long nobody answered ([`push_for`]).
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
use kordlet_types::TsUs;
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

/// The title of a recovery default the policy took because nobody answered its stop (`recovery_ladders`), before the
/// default's fixed label.
pub const DEFAULT_TAKEN_TITLE: &str = "Nobody answered, so Kordlet took its default";
/// A taken default whose stop recorded when it opened says how long nobody answered: "After 1 h <this>", then the
/// default's fixed label.
pub const DEFAULT_TAKEN_AFTER: &str = "without an answer, Kordlet took its default";
/// The generic title of a reminder of an owner stop nobody answered yet (`wait.escalated`: 15 minutes, then 2 hours).
pub const REMINDER_TITLE: &str = "A run still needs you";
/// The reminders that push: the first (15 minutes) and the second (2 hours). Later ones belong to the daily digest.
pub const PUSHED_REMINDERS: u64 = 2;

/// The kind a push's fixed title stands for, as the phone app reads it (`mobile/src/push/payload.ts`): `run` for a
/// blocked run or an owner stop and its reminders, with or without the default it names, and for a default the
/// policy took (the id a run id); `approval` for a waiting approval (the id an approval id). Any other title, such as
/// the sentinel's page, has no kind, and the phone opens its inbox.
pub fn kind_of(body: &PushBody) -> Option<&'static str> {
    let title = body.title.as_str();
    let with_default = |base: &str| title.strip_prefix(base).is_some_and(|rest| rest.starts_with(". "));
    match title {
        BLOCKED_TITLE | REMINDER_TITLE => Some("run"),
        APPROVAL_TITLE => Some("approval"),
        _ if with_default(BLOCKED_TITLE)
            || with_default(REMINDER_TITLE)
            || title.starts_with(DEFAULT_TAKEN_TITLE)
            || (title.starts_with("After ") && title.contains(DEFAULT_TAKEN_AFTER)) =>
        {
            Some("run")
        }
        _ => None,
    }
}

/// The fixed label of a recovery default named by its remedy id (`kordlet_domain::recovery::ladders::Remedy`), never
/// the label stored with it: a push carries only Kordlet's own words. `None` for a remedy that is not a default.
fn default_label(remedy: &str) -> Option<&'static str> {
    kordlet_domain::recovery::ladders::Remedy::parse(remedy)
        .filter(|r| r.action().is_applied())
        .map(|r| r.label())
}

/// A span of time in the few words a notification shows: "under a minute", "42 min", "2 h 5 min", "3 days".
fn span_words(us: i64) -> String {
    if us < 60 * TsUs::SECOND {
        return "under a minute".into();
    }
    let min = (us + 60 * TsUs::SECOND - 1) / (60 * TsUs::SECOND);
    if min < 60 {
        return format!("{min} min");
    }
    let (h, rest) = (min / 60, min % 60);
    match (h < 48, rest) {
        (true, 0) => format!("{h} h"),
        (true, rest) => format!("{h} h {rest} min"),
        (false, _) => format!("{} days", (h + 12) / 24),
    }
}

/// The title of an owner stop `stop` at `at` (when it opened, or a reminder of it): the generic `base`
/// ([`BLOCKED_TITLE`] or [`REMINDER_TITLE`]), and, when the stop names a default (`recovery_ladders`), what Kordlet
/// does by itself and when if nobody answers, in Kordlet's own words: the remedy's fixed label and the time left,
/// nothing from the stop's text.
fn stop_title(base: &str, stop: &Value, at: TsUs) -> String {
    let default = stop.get("default").filter(|d| !d.is_null());
    let label = default
        .and_then(|d| d.get("remedy"))
        .and_then(Value::as_str)
        .and_then(default_label);
    let when = default.and_then(|d| d.get("at_us")).and_then(Value::as_i64);
    match (label, when) {
        (Some(label), Some(when)) => {
            let until = if when > at.0 {
                format!("in {}", span_words(when - at.0))
            } else {
                "shortly".into()
            };
            let mut chars = label.chars();
            let lower: String = chars
                .next()
                .map(|c| c.to_lowercase().chain(chars).collect())
                .unwrap_or_default();
            format!("{base}. If nobody answers, Kordlet will {lower} {until}")
        }
        _ => base.to_string(),
    }
}

/// The notice of a default the policy took at `at` for the stop `doc` (the wait's document, if still known): its fixed
/// label, and how long nobody answered when the wait recorded when it opened (`opened_us`).
fn default_taken_title(doc: Option<&Value>, at: TsUs) -> String {
    let label = doc
        .and_then(|d| d.pointer("/stop/default/remedy"))
        .and_then(Value::as_str)
        .and_then(default_label);
    let waited = doc
        .and_then(|d| d.get("opened_us"))
        .and_then(Value::as_i64)
        .filter(|opened| *opened <= at.0)
        .map(|opened| span_words(at.0 - opened));
    let head = match waited {
        Some(span) => format!("After {span} {DEFAULT_TAKEN_AFTER}"),
        None => DEFAULT_TAKEN_TITLE.to_string(),
    };
    match label {
        Some(label) => format!("{head}: {label}"),
        None => head,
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

/// The push an event committed at `at` calls for, if any: a fixed title and an opaque id, nothing else from the event.
/// `wait` reads a wait's stored document by id (the live state's), for a reminder and for a default the policy took.
///
/// With `waits_stops` a stop opens on `wait.opened` instead of `run.blocked`: it pushes the run's id and the generic
/// title, which for a stop that names a default (`recovery_ladders`) also says what Kordlet does by itself and when.
/// The first two reminders of a stop nobody answered (`wait.escalated`, 15 minutes and 2 hours) push the run's id and
/// [`REMINDER_TITLE`], with the time left to the default when the stop names one. A default the policy took because
/// nobody answered (`wait.acted`, action `default` by `policy`) pushes once more, so the owner learns what was done
/// instead of finding the stop gone, and says how long nobody answered when the wait recorded when it opened. None of
/// these events exists with those flags off.
pub fn push_for(
    kind: &str,
    stream: &str,
    payload: &Value,
    at: TsUs,
    wait: &dyn Fn(&str) -> Option<Value>,
) -> Option<PushBody> {
    let field = |pointer: &str| payload.pointer(pointer).and_then(Value::as_str);
    let owned: String;
    let (id, title) = match kind {
        "run.blocked" => (stream.strip_prefix("run:").or_else(|| field("/run_id"))?, BLOCKED_TITLE),
        // An owner stop; a wait the controller clears by itself pushes nothing.
        "wait.opened" => {
            let stop = payload.get("stop").filter(|s| !s.is_null())?;
            owned = stop_title(BLOCKED_TITLE, stop, at);
            (field("/run_id")?, owned.as_str())
        }
        // A reminder of an owner stop nobody answered: the first two push; a stop answered or cleared since pushes
        // nothing. Only `escalate` writes the event, and only for an open stop.
        "wait.escalated" => {
            let level = payload.get("level").and_then(Value::as_u64)?;
            if !(1..=PUSHED_REMINDERS).contains(&level) {
                return None;
            }
            let doc = field("/wait_id").and_then(wait);
            if doc
                .as_ref()
                .is_some_and(|d| d.get("status").and_then(Value::as_str) != Some("open"))
            {
                return None;
            }
            owned = match doc.as_ref().and_then(|d| d.get("stop")).filter(|s| !s.is_null()) {
                Some(stop) => stop_title(REMINDER_TITLE, stop, at),
                None => REMINDER_TITLE.to_string(),
            };
            (field("/run_id")?, owned.as_str())
        }
        "wait.acted" if field("/action") == Some("default") && field("/by") == Some("policy") => {
            owned = default_taken_title(field("/wait_id").and_then(wait).as_ref(), at);
            (field("/run_id")?, owned.as_str())
        }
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
                        let wait = |id: &str| {
                            use kordlet_domain::View;
                            handle.live().entity(kordlet_domain::entities::wait::KIND, id)
                        };
                        if let Some(body) = push_for(&e.kind, &e.stream, &e.payload, e.ts, &wait) {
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

    /// The push of an event that needs no wait document (every v1 event).
    fn v1_push(kind: &str, stream: &str, payload: &Value) -> Option<PushBody> {
        push_for(kind, stream, payload, TsUs(0), &|_| None)
    }

    const AT: TsUs = TsUs(1_767_225_600_000_000);

    /// An owner stop as `wait.opened` carries it, its text all canaries, naming `default` if any.
    fn stop_opened(default: Option<Value>) -> Value {
        let mut stop = json!({"class": "owner.decision", "code": "recovery_stopped",
            "headline": "SECRET-HEADLINE", "because": "SECRET-BECAUSE the card text", "kept": "SECRET-KEPT",
            "primary": {"id": "default", "label": "SECRET-PRIMARY now", "tier": 0},
            "secondary": [{"id": "retry", "label": "Retry the step", "tier": 0}],
            "blocks": "SECRET-BLOCKS"});
        if let Some(d) = default {
            stop["default"] = d;
        }
        json!({"wait_id": "wait-1", "run_id": "run-7", "step_id": "job-1", "kind": "owner",
            "cause": "recovery_stopped", "clears_by": "owner", "stop": stop, "resume_status": "running"})
    }

    // STOP-DEFAULT-UI-01: with `waits_stops` a stop opens on `wait.opened`, not `run.blocked`; it pushes as a blocked
    // run does, and a stop that names a default says what Kordlet does by itself and when, in Kordlet's own words.
    #[test]
    fn an_owner_stop_pushes_and_a_named_default_says_what_happens_and_when() {
        let none = |_: &str| None;
        let plain = push_for("wait.opened", "wait:wait-1", &stop_opened(None), AT, &none).unwrap();
        assert_eq!((plain.id.as_str(), plain.title.as_str()), ("run-7", BLOCKED_TITLE));
        assert_eq!(kind_of(&plain), Some("run"));

        let in_42 = AT.0 + 42 * 60 * TsUs::SECOND;
        let default = json!({"remedy": "repair_turn", "label": "SECRET-LABEL", "at_us": in_42});
        let body = push_for("wait.opened", "wait:wait-1", &stop_opened(Some(default)), AT, &none).unwrap();
        assert_eq!(body.id, "run-7");
        assert_eq!(
            body.title,
            "A run needs you. If nobody answers, Kordlet will start a repair turn in 42 min"
        );
        assert_eq!(kind_of(&body), Some("run"), "the phone opens the run");
        assert!(
            body.title.chars().count() <= 120,
            "the service worker shows 120 characters"
        );
        // An hour and a quarter, and a default already due.
        let later = json!({"remedy": "other_provider", "label": "x", "at_us": AT.0 + 75 * 60 * TsUs::SECOND});
        let later = push_for("wait.opened", "w", &stop_opened(Some(later)), AT, &none).unwrap();
        assert!(
            later.title.ends_with("will try another provider in 1 h 15 min"),
            "{}",
            later.title
        );
        let due = json!({"remedy": "other_node", "label": "x", "at_us": AT.0});
        let due = push_for("wait.opened", "w", &stop_opened(Some(due)), AT, &none).unwrap();
        assert!(
            due.title.ends_with("will move to another machine shortly"),
            "{}",
            due.title
        );
        // A remedy that is not a default, or a malformed one, falls back to the generic title.
        for bad in [
            json!({"remedy": "SECRET-REMEDY", "label": "x", "at_us": in_42}),
            json!({"remedy": "owner.decision", "label": "x", "at_us": in_42}),
            json!({"remedy": "repair_turn", "label": "x"}),
            Value::Null,
        ] {
            let body = push_for("wait.opened", "w", &stop_opened(Some(bad)), AT, &none).unwrap();
            assert_eq!(body.title, BLOCKED_TITLE);
        }
        // A wait Kordlet clears by itself (no stop) pushes nothing.
        let timer = json!({"wait_id": "wait-2", "run_id": "run-7", "kind": "timer", "clears_by": "timer",
            "cause": "lease_expired", "stop": null});
        assert!(push_for("wait.opened", "wait:wait-2", &timer, AT, &none).is_none());
    }

    // STOP-DEFAULT-UI-01: a default the policy took because nobody answered pushes a short notice with the default's
    // fixed label; the owner's own press, or any other action, pushes nothing. No stop text reaches the push.
    #[test]
    fn a_default_taken_by_the_policy_pushes_a_short_notice_and_nothing_private() {
        let doc = stop_opened(Some(
            json!({"remedy": "repair_turn", "label": "SECRET-LABEL", "at_us": AT.0}),
        ));
        let wait = |id: &str| (id == "wait-1").then(|| doc.clone());
        let acted =
            |action: &str, by: &str| json!({"wait_id": "wait-1", "run_id": "run-7", "action": action, "by": by});
        let body = push_for("wait.acted", "wait:wait-1", &acted("default", "policy"), AT, &wait).unwrap();
        assert_eq!(body.id, "run-7");
        assert_eq!(
            body.title,
            "Nobody answered, so Kordlet took its default: Start a repair turn"
        );
        assert_eq!(kind_of(&body), Some("run"));
        let opened = push_for("wait.opened", "wait:wait-1", &doc, AT, &wait).unwrap();
        for b in [&body, &opened] {
            let text = serde_json::to_string(b).unwrap();
            assert!(!text.contains("SECRET"), "{text}");
        }
        // The wait's document gone: the notice without the label.
        let none = |_: &str| None;
        let bare = push_for("wait.acted", "w", &acted("default", "policy"), AT, &none).unwrap();
        assert_eq!(bare.title, DEFAULT_TAKEN_TITLE);
        // The owner pressed it, or another button: nothing.
        assert!(push_for("wait.acted", "w", &acted("default", "owner"), AT, &wait).is_none());
        assert!(push_for("wait.acted", "w", &acted("retry", "policy"), AT, &wait).is_none());
        assert!(push_for("wait.cleared", "w", &acted("default", "policy"), AT, &wait).is_none());
    }

    /// The live document of the owner stop `stop_opened(default)` after the domain folded its `wait.opened` (opened at
    /// `opened`, if recorded) and `escalations` reminders, as the push service reads it.
    fn folded_stop(default: Option<Value>, opened: Option<TsUs>, escalations: u32) -> Value {
        use kordlet_types::events::wait::{WaitEscalated, WaitEvent, WaitOpened};
        let mut payload = stop_opened(default);
        if let Some(at) = opened {
            payload["opened_us"] = json!(at.0);
        }
        let opened: WaitOpened = serde_json::from_value(payload).unwrap();
        let mut doc = kordlet_types::EntityDoc {
            kind: kordlet_domain::entities::wait::KIND,
            id: "wait-1".into(),
            rev: 0,
            status: None,
            doc: json!({}),
        };
        kordlet_domain::apply(
            &mut doc,
            &kordlet_types::Event::Wait(WaitEvent::Opened(Box::new(opened))),
        );
        for level in 1..=escalations {
            let reminder = WaitEscalated {
                wait_id: "wait-1".into(),
                run_id: "run-7".into(),
                level,
                next_us: None,
            };
            kordlet_domain::apply(&mut doc, &kordlet_types::Event::Wait(WaitEvent::Escalated(reminder)));
        }
        doc.doc
    }

    fn escalated(level: u32) -> Value {
        json!({"wait_id": "wait-1", "run_id": "run-7", "level": level, "next_us": null})
    }

    // STOP-REMINDERS-01: under `waits_stops` an owner stop nobody answered is escalated at 15 minutes and at 2 hours;
    // both reminders push the run's id and a generic title, with the time left to the stop's default when it names
    // one, in Kordlet's own words only. A later reminder (the daily digest's), or a stop answered since, pushes
    // nothing.
    #[test]
    fn the_reminders_of_an_unanswered_stop_push_with_the_time_left_to_its_default() {
        let opened = TsUs(AT.0 - 15 * 60 * TsUs::SECOND);
        // The default is due an hour after the stop opened: 45 minutes are left at the first reminder.
        let default =
            json!({"remedy": "repair_turn", "label": "SECRET-LABEL", "at_us": opened.0 + 3600 * TsUs::SECOND});
        let doc = folded_stop(Some(default), Some(opened), 1);
        let wait = |id: &str| (id == "wait-1").then(|| doc.clone());
        let first = push_for("wait.escalated", "wait:wait-1", &escalated(1), AT, &wait).unwrap();
        assert_eq!(first.id, "run-7");
        assert_eq!(
            first.title,
            "A run still needs you. If nobody answers, Kordlet will start a repair turn in 45 min"
        );
        assert_eq!(kind_of(&first), Some("run"), "the phone opens the run");
        // The second reminder, two hours later: the default is due by now.
        let later = TsUs(AT.0 + 2 * 3600 * TsUs::SECOND);
        let second = push_for("wait.escalated", "wait:wait-1", &escalated(2), later, &wait).unwrap();
        assert!(
            second.title.ends_with("will start a repair turn shortly"),
            "{}",
            second.title
        );
        // A stop that names no default: the generic reminder.
        let plain_doc = folded_stop(None, Some(opened), 2);
        let plain_wait = |_: &str| Some(plain_doc.clone());
        for level in [1, 2] {
            let body = push_for("wait.escalated", "w", &escalated(level), later, &plain_wait).unwrap();
            assert_eq!((body.id.as_str(), body.title.as_str()), ("run-7", REMINDER_TITLE));
            assert_eq!(kind_of(&body), Some("run"));
        }
        // The wait's document not known: the generic reminder still goes out.
        let none = |_: &str| None;
        let bare = push_for("wait.escalated", "w", &escalated(1), AT, &none).unwrap();
        assert_eq!(bare.title, REMINDER_TITLE);
        for b in [&first, &second, &bare] {
            let text = serde_json::to_string(b).unwrap();
            assert!(!text.contains("SECRET"), "{text}");
            assert!(b.title.chars().count() <= 120, "{}", b.title);
        }
        // The daily digest's reminders do not push one by one, nor does a malformed one.
        assert!(push_for("wait.escalated", "w", &escalated(3), later, &wait).is_none());
        assert!(
            push_for(
                "wait.escalated",
                "w",
                &json!({"wait_id": "wait-1", "run_id": "run-7"}),
                AT,
                &wait
            )
            .is_none()
        );
        // Answered or cleared since: nothing.
        let mut cleared = doc.clone();
        cleared["status"] = json!("cleared");
        let gone = |_: &str| Some(cleared.clone());
        assert!(push_for("wait.escalated", "w", &escalated(1), AT, &gone).is_none());
    }

    // STOP-REMINDERS-01: the wait records when it opened, so the notice of a default the policy took says how long
    // nobody answered; a wait opened before the field existed keeps the earlier notice.
    #[test]
    fn a_default_taken_by_the_policy_says_how_long_nobody_answered() {
        let opened = TsUs(AT.0 - 3600 * TsUs::SECOND);
        let doc = folded_stop(
            Some(json!({"remedy": "repair_turn", "label": "SECRET-LABEL", "at_us": AT.0})),
            Some(opened),
            2,
        );
        let wait = |_: &str| Some(doc.clone());
        let acted = json!({"wait_id": "wait-1", "run_id": "run-7", "action": "default", "by": "policy"});
        let body = push_for("wait.acted", "wait:wait-1", &acted, AT, &wait).unwrap();
        assert_eq!(body.id, "run-7");
        assert_eq!(
            body.title,
            "After 1 h without an answer, Kordlet took its default: Start a repair turn"
        );
        assert_eq!(kind_of(&body), Some("run"));
        assert!(!serde_json::to_string(&body).unwrap().contains("SECRET"));
        // Without a label the notice still says how long.
        let no_default = folded_stop(None, Some(TsUs(AT.0 - 90 * 60 * TsUs::SECOND)), 0);
        let wait = |_: &str| Some(no_default.clone());
        let body = push_for("wait.acted", "w", &acted, AT, &wait).unwrap();
        assert_eq!(
            body.title,
            "After 1 h 30 min without an answer, Kordlet took its default"
        );
        assert_eq!(kind_of(&body), Some("run"));
        // A wait opened before the field existed: as before.
        let old = folded_stop(
            Some(json!({"remedy": "repair_turn", "label": "x", "at_us": AT.0})),
            None,
            1,
        );
        assert!(old.get("opened_us").is_none());
        let wait = |_: &str| Some(old.clone());
        let body = push_for("wait.acted", "w", &acted, AT, &wait).unwrap();
        assert_eq!(
            body.title,
            "Nobody answered, so Kordlet took its default: Start a repair turn"
        );
    }

    #[test]
    fn a_blocked_run_pushes_an_opaque_id_and_a_generic_title_only() {
        let body = v1_push(
            "run.blocked",
            "run:run-7",
            &json!({"summary": "SECRET-CARD-TEXT the deploy needs a token"}),
        )
        .unwrap();
        assert_eq!(body.id, "run-7");
        assert_eq!(body.title, BLOCKED_TITLE);
        assert_eq!(kind_of(&body), Some("run"));
        assert!(!serde_json::to_string(&body).unwrap().contains("SECRET-CARD-TEXT"));
        assert!(v1_push("run.completed", "run:run-7", &json!({})).is_none());
    }

    #[test]
    fn a_new_approval_pushes_its_id_and_a_fixed_title_only() {
        // v1's deploy approval recorded on a run (the owner's own or a participant's request).
        let v1 = v1_push(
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
        let v2 = v1_push(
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
        assert!(v1_push("approval.decided", "approval:ap-9", &json!({})).is_none());
        assert!(v1_push("approval.opened", "approval:../x", &json!({})).is_none());
        assert!(v1_push("approval.requested", "run:r", &json!({"data": {}})).is_none());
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
