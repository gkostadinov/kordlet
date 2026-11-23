//! The retention service (`ARCHITECTURE.md` 3.6, BUILD_PLAN P11-04): runs the journal's retention jobs
//! (`kordlet_journal::retention`) [`FIRST_AFTER`] after start and then every [`EVERY`], on the one writer.
//!
//! What is retained:
//!
//! - journal events and entity documents: forever (the journal is the record);
//! - idempotency receipts: until their expiry (30 days for ingress keys; publication and effect receipts carry none
//!   and are kept), then purged. A receipt past its expiry still answers a retry until it is purged;
//! - fired timers and lease rows that ended: 30 days;
//! - transcripts: in full (the default, `retention.transcripts = "keep"`, `ARCHITECTURE.md` 16 item 23). Compaction
//!   (`compact_after_days:<n>`) is not built: nothing here compacts a transcript. It needs a gzip codec the journal
//!   does not depend on, a read path from every transcript reader to a compacted blob, and the eval references that
//!   keep an entry whole, so it waits for a package that may add the dependency.
//!
//! **Nothing is pruned while the compat window is open** (`kordlet_journal::retention::may_prune`): while
//! `compat_window_open` is true, or was never set on a journal that holds any v1 data (the import's setting, its
//! `system.import_manifest` event, an event with a v1 cursor), so the v1 mirror and the handback always find every
//! row they need. Only the owner's closing of the window ([`compat_close`]) lets the jobs prune.
//!
//! # Closing the compat window
//!
//! [`compat_close`] is the owner's `kordlet admin compat close` (`ARCHITECTURE.md` 11, "Close"; BUILD_PLAN O-10 and
//! P11-05), served on the admin socket (`crate::admin_sock`, op `compat-close`). It is irreversible by design, so:
//!
//! - **Preview by default.** Without `confirm` it answers every precondition ([`close_checks`]) and what closing would
//!   change ([`close_effects`]), and changes nothing: no approval is asked for and nothing is written.
//! - **Every precondition must hold**, each refused with its plain reason: this controller holds the write authority
//!   (not a sidecar, not a journal handed back); the window is not closed already; no worker without the Rust
//!   worker's capability (a v1-protocol Python worker) was seen in the last [`V1_QUIET_DAYS`] days; the last flag
//!   change, or the flip when no flag changed since, is at least [`WATCH_DAYS`] days old (the plan's two-week watch);
//!   and a backup of this very journal, verified against its manifest, is at most [`BACKUP_FRESH_HOURS`] hours old
//!   (its chain head must be an event of this journal with the same hash).
//! - **Only the owner closes it.** Closing spends a tier 3 approval of kind [`CLOSE_APPROVAL_KIND`] bound to the
//!   payload ([`close_payload`]: the reason and the authority epoch). The domain lets only the owner decide an
//!   approval, and an accepting tier 3 decision needs a passkey assertion bound to that approval
//!   (`kordlet_domain::approval::check_decision`); an agent, a brain or a participant can ask, never decide, and no
//!   standing grant covers tier 3. The first confirmed run asks the owner and is refused; once the owner accepted it
//!   with a passkey on the web or mobile app, the same command closes within 15 minutes, consuming the approval
//!   (`Authorize`), so one approval closes once.
//! - **One transaction** journals `system.compat_window_closed` (the reason, the approval, the epoch, the backup's
//!   head and every check) and sets `compat_window_open` to `false`. Nothing sets it back.
//!
//! What the window kept then stops (`kordlet_journal::settings::window_closed`): retention prunes; build mode ends
//! (`crate::release::build_mode` needs the window open); the v1 mirror is no longer rebuilt and `kordlet admin
//! handback` is refused; the plaintext lease-token vault is wiped and the v1 claim route stops writing to it
//! (`kordlet_compat_v1::tokens`). The `/api/v1` facade itself stays until P11-05 removes it with the rest of the v1
//! code, because Rust workers still claim through its claim route.
//!
//! Each run checks in its own transactions that this journal's latest authority epoch is still held (a sidecar, or a
//! controller after a handback, prunes nothing), and prunes in batches of at most
//! `kordlet_journal::retention::BATCH` rows per table, one transaction each, yielding between them. Pruning does not
//! give disk space back: SQLite reuses the freed pages and a `DELETE` first grows the write-ahead log, so the jobs
//! go through the writer's normal path and stand down under the disk floor like any other write.

use std::path::{Path, PathBuf};
use std::time::Duration;

use kordlet_domain::command::approval::{AuthorizeArgs, Cmd as ApprovalCmd, Reply as ApprovalReply, RequestArgs};
use kordlet_domain::tier::Tier;
use kordlet_journal::chain::Checkpoint;
use kordlet_journal::retention::Pruned;
use kordlet_journal::settings::{COMPAT_WINDOW_OPEN, compat_window_closed};
use kordlet_journal::{Journal, JournalError};
use kordlet_types::events::system::{CompatWindowClosed, SystemEvent};
use kordlet_types::{Event, NewEvent, TsUs};
use serde::Serialize;
use serde_json::{Map, Value, json};

/// How long after start the jobs first run.
pub const FIRST_AFTER: Duration = Duration::from_secs(10 * 60);
/// How often they run.
pub const EVERY: Duration = Duration::from_secs(6 * 3600);
/// The service's name.
pub const SERVICE: &str = "retention";

/// Runs every retention job at `now` in bounded batches of `limit` rows per table, one transaction each, until a
/// batch removes fewer than `limit` from every table: the rows each table lost in all, nothing while the compat
/// window is open or authority is not held.
pub async fn prune_once(journal: &Journal, now: TsUs, limit: usize) -> Result<Vec<Pruned>, String> {
    let mut total: Vec<Pruned> = Vec::new();
    loop {
        let batch = journal
            .writer()
            .submit(move |tx| tx.run_retention(now, limit))
            .await
            .map(|c| c.value)
            .map_err(|e| e.to_string())?;
        let more = batch.iter().any(|p| p.rows >= limit);
        for p in batch {
            match total.iter_mut().find(|t| t.table == p.table) {
                Some(t) => t.rows += p.rows,
                None => total.push(p),
            }
        }
        if !more {
            return Ok(total);
        }
        tokio::task::yield_now().await;
    }
}

/// The effect type a closing is approved as (undeclared in the effect classes, so never below tier 3).
pub const CLOSE_EFFECT: &str = "compat.close";
/// The one target of a closing.
pub const CLOSE_TARGET: &str = "compat:window";
/// The approval kind a closing needs.
pub const CLOSE_APPROVAL_KIND: &str = "compat_close";
/// The subject of every closing approval: a request with another reason supersedes a pending one.
pub const CLOSE_APPROVAL_SUBJECT: &str = "compat:window";
/// How long a closing approval stays pending.
pub const CLOSE_APPROVAL_TTL_S: i64 = 24 * 3_600;
/// A v1-protocol worker seen within this many days keeps the window open.
pub const V1_QUIET_DAYS: i64 = 14;
/// Days after the last flag change (or the flip) before the window may close: the plan's two-week watch.
pub const WATCH_DAYS: i64 = 14;
/// The oldest backup a closing accepts, in hours.
pub const BACKUP_FRESH_HOURS: i64 = 24;
/// The actor and `by` of the closing event.
pub const CLOSE_ACTOR: &str = "owner";
/// The longest reason kept.
pub const MAX_REASON_CHARS: usize = 500;
/// The kind of the closing event.
pub const CLOSED_KIND: &str = "system.compat_window_closed";

const HOUR_US: i64 = 3_600 * TsUs::SECOND;
const DAY_US: i64 = 24 * HOUR_US;

/// What `kordlet admin compat close` asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloseRequest {
    /// The owner's reason, journaled with the closing.
    pub reason: String,
    /// The fresh backup of this journal (`kordlet admin backup --output <dir>`).
    pub backup: Option<PathBuf>,
    /// Close; without it the request is a preview that changes nothing.
    pub confirm: bool,
}

impl CloseRequest {
    /// Reads `{"reason", "backup"?, "confirm"?}` (and the admin socket's `op`); anything else is refused.
    pub fn from_json(req: &Value) -> Result<CloseRequest, String> {
        let Some(map) = req.as_object() else {
            return Err("compat-close needs a JSON object".into());
        };
        if let Some(other) = map
            .keys()
            .find(|k| !["op", "reason", "backup", "confirm"].contains(&k.as_str()))
        {
            return Err(format!("compat-close does not take {other:?}"));
        }
        let reason = map
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        if reason.is_empty() {
            return Err("compat-close needs a reason".into());
        }
        if reason.chars().count() > MAX_REASON_CHARS {
            return Err(format!("the reason is longer than {MAX_REASON_CHARS} characters"));
        }
        let backup = match map.get("backup") {
            None | Some(Value::Null) => None,
            Some(Value::String(p)) if !p.trim().is_empty() => Some(PathBuf::from(p)),
            Some(_) => return Err("backup is the path of a backup directory".into()),
        };
        let confirm = match map.get("confirm") {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err("confirm is true or false".into()),
        };
        Ok(CloseRequest {
            reason,
            backup,
            confirm,
        })
    }
}

/// One precondition of a closing and what it found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    pub name: &'static str,
    pub ok: bool,
    pub detail: String,
}

impl Check {
    fn new(name: &'static str, ok: bool, detail: impl Into<String>) -> Check {
        Check {
            name,
            ok,
            detail: detail.into(),
        }
    }
}

fn ago(now: TsUs, at: TsUs) -> String {
    let hours = (now.0 - at.0).max(0) / HOUR_US;
    if hours < 48 {
        format!("{hours} h ago")
    } else {
        format!("{} days ago", hours / 24)
    }
}

/// The workers that speak only the v1 protocol (without the Rust worker's capability), with their last contact.
fn v1_workers(journal: &Journal) -> Result<Vec<(String, Option<TsUs>)>, JournalError> {
    let read = journal.readers();
    let rust = kordlet_types::events::effect::HEALTH_CHECK_CAPABILITY;
    let mut out = Vec::new();
    for doc in read.entities_of(kordlet_domain::entities::worker::KIND)? {
        let capable = doc
            .doc
            .get("capabilities")
            .and_then(Value::as_array)
            .is_some_and(|c| c.iter().any(|x| x.as_str() == Some(rust)));
        if capable {
            continue;
        }
        let seen = match read.worker_seen(&doc.id)? {
            Some((at, _)) => Some(at),
            None => doc
                .doc
                .get("last_seen")
                .and_then(Value::as_f64)
                .filter(|s| s.is_finite() && *s > 0.0)
                .map(|s| TsUs((s * 1e6) as i64)),
        };
        out.push((doc.id.clone(), seen));
    }
    Ok(out)
}

/// The backup check, and the backup's chain head when it passes.
fn backup_check(journal: &Journal, backup: Option<&Path>, now: TsUs) -> Result<(Check, Option<String>), JournalError> {
    const NAME: &str = "backup";
    let refuse = |detail: String| Ok((Check::new(NAME, false, detail), None));
    let Some(dir) = backup else {
        return refuse(
            "no backup named: take one with `kordlet admin backup --output <dir>` and pass that directory with --backup"
                .into(),
        );
    };
    let manifest = match kordlet_journal::backup::verify_backup(dir) {
        Ok(m) => m,
        Err(e) => return refuse(format!("the backup at {} does not verify: {e}", dir.display())),
    };
    let taken = kordlet_journal::backup::created(&manifest);
    if now.0 - taken.0 > BACKUP_FRESH_HOURS * HOUR_US || taken.0 - now.0 > HOUR_US {
        return refuse(format!(
            "the backup was taken {}; take a fresh one (at most {BACKUP_FRESH_HOURS} h old)",
            ago(now, taken)
        ));
    }
    let Some(head) = manifest.head.as_deref().and_then(Checkpoint::parse) else {
        return refuse("the backup holds no journal events".into());
    };
    if journal.readers().event(head.seq)?.is_none_or(|e| e.hash != head.hash) {
        return refuse(format!(
            "the backup is not of this journal: its head seq {} is not this journal's event",
            head.seq
        ));
    }
    Ok((
        Check::new(
            NAME,
            true,
            format!(
                "a backup of this journal up to seq {}, taken {}, verifies",
                head.seq,
                ago(now, taken)
            ),
        ),
        Some(head.to_text()),
    ))
}

/// Every precondition of a closing, in order, and the head of the checked backup.
pub fn close_checks(
    journal: &Journal,
    req: &CloseRequest,
    now: TsUs,
) -> Result<(Vec<Check>, Option<String>), JournalError> {
    let read = journal.readers();
    let mut checks = Vec::new();
    let authority = read.latest_authority()?;
    checks.push(match authority {
        Some((epoch, _, true)) => Check::new(
            "authority",
            true,
            format!("this controller holds authority epoch {epoch}"),
        ),
        Some((epoch, _, false)) => Check::new(
            "authority",
            false,
            format!(
                "authority epoch {epoch} was released (a handback): close the window on the controller that holds it"
            ),
        ),
        None => Check::new(
            "authority",
            false,
            "this journal never took the write authority (a sidecar): close the window on the controller that holds it",
        ),
    });
    checks.push(if compat_window_closed(read.setting(COMPAT_WINDOW_OPEN)?.as_ref()) {
        let seq = read.newest_of_kind(CLOSED_KIND)?.map_or(0, |(_, s)| s);
        Check::new(
            "window",
            false,
            format!("the window was closed already (event seq {seq}); nothing reopens it"),
        )
    } else {
        Check::new("window", true, "the compat window is open")
    });
    let workers = v1_workers(journal)?;
    let quiet_since = now.0 - V1_QUIET_DAYS * DAY_US;
    let recent: Vec<String> = workers
        .iter()
        .filter_map(|(id, seen)| {
            seen.filter(|s| s.0 >= quiet_since)
                .map(|s| format!("{id} (seen {})", ago(now, s)))
        })
        .collect();
    checks.push(if recent.is_empty() {
        Check::new(
            "v1_workers",
            true,
            format!(
                "no v1-protocol worker was seen in the last {V1_QUIET_DAYS} days ({} quiet v1 registrations stay as \
                 history)",
                workers.len()
            ),
        )
    } else {
        Check::new(
            "v1_workers",
            false,
            format!(
                "v1-protocol workers were seen in the last {V1_QUIET_DAYS} days: {}; hand each over to the Rust worker \
                 first, then wait until none has been seen for {V1_QUIET_DAYS} days",
                recent.join(", ")
            ),
        )
    });
    let flip = authority.map(|(_, acquired, _)| acquired);
    let flag = read.newest_of_kind("system.flag_changed")?.map(|(ts, _)| ts);
    let watched = match (flip, flag) {
        (Some(a), Some(b)) if b.0 >= a.0 => Some((b, "the last flag change")),
        (Some(a), _) => Some((a, "the flip")),
        (None, Some(b)) => Some((b, "the last flag change")),
        (None, None) => None,
    };
    checks.push(match watched {
        Some((at, what)) if now.0 - at.0 >= WATCH_DAYS * DAY_US => Check::new(
            "watch",
            true,
            format!("{what} was {}: the {WATCH_DAYS}-day watch is over", ago(now, at)),
        ),
        Some((at, what)) => Check::new(
            "watch",
            false,
            format!(
                "{what} was {}: the {WATCH_DAYS}-day watch ends at {}",
                ago(now, at),
                kordlet_types::time::rfc3339(TsUs(at.0 + WATCH_DAYS * DAY_US))
            ),
        ),
        None => Check::new(
            "watch",
            false,
            "neither a flip nor a flag change is recorded: there is nothing to have watched",
        ),
    });
    let (backup, head) = backup_check(journal, req.backup.as_deref(), now)?;
    checks.push(backup);
    Ok((checks, head))
}

/// The payload a closing approval is bound to: the reason and the authority epoch, so an approval given before a
/// handback and a new flip closes nothing.
pub fn close_payload(reason: &str, epoch: i64) -> Value {
    json!({
        "effect_type": CLOSE_EFFECT,
        "targets": [CLOSE_TARGET],
        "params": {"reason": reason, "epoch": epoch},
    })
}

/// What closing changes, for the preview and the answer.
pub fn close_effects(journal: &Journal) -> Result<Vec<String>, JournalError> {
    let build_mode = journal.readers().setting(crate::release::BUILD_MODE_KEY)? == Some(Value::Bool(true));
    Ok(vec![
        "journal system.compat_window_closed and set compat_window_open to false, in one transaction; nothing reopens \
         the window"
            .into(),
        "retention starts: expired ingress receipts, fired timers and lease rows that ended more than 30 days ago are \
         pruned from the next run on; events, entities and transcripts are kept"
            .into(),
        "the v1 mirror is no longer rebuilt; its last build stays on disk for the archive".into(),
        "kordlet admin handback is refused from then on".into(),
        "the plaintext lease-token vault (v1-mirror/lease-tokens.sqlite3) is wiped within a minute, and the v1 claim \
         route stops writing tokens to it: leases are held by their hashes only"
            .into(),
        if build_mode {
            "build mode ends: every fleet release needs the owner's tap again".into()
        } else {
            "build mode is off: fleet releases keep needing the owner's tap".into()
        },
        "the /api/v1 facade stays served (Rust workers claim through its claim route) until P11-05 removes the v1 code"
            .into(),
    ])
}

/// The approvals a closing goes through: in production the domain's approval commands on the one writer
/// ([`HandleApprovals`]).
pub trait CloseApprovals {
    /// Spends the accepted approval bound to `payload`; answers its source (`approval:<id>`), or why there is none.
    fn authorize(&self, payload: &Value) -> Result<String, String>;
    /// Asks the owner for the approval of `payload`; answers its id.
    fn ask_owner(&self, payload: &Value, preview: &str) -> Result<String, String>;
}

/// [`CloseApprovals`] through a running controller's writer, as the actor `admin`. Blocking: call it from a blocking
/// thread (the admin socket's).
pub struct HandleApprovals<'a> {
    pub handle: &'a crate::Handle,
    pub rt: &'a tokio::runtime::Handle,
}

impl HandleApprovals<'_> {
    fn submit(&self, cmd: ApprovalCmd) -> Result<kordlet_domain::Reply, String> {
        let sub = kordlet_domain::Submission::new(
            kordlet_domain::Command::Approval(cmd),
            kordlet_domain::Actor::new("admin"),
        );
        let handle = self.handle.clone();
        match self
            .rt
            .block_on(async move { tokio::time::timeout(Duration::from_secs(30), handle.submit_detailed(sub)).await })
        {
            Ok(Ok(kordlet_domain::Reply::RejectedAfterCommit(r))) => Err(format!("rejected: {}", r.status())),
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err("the writer did not answer in time".into()),
        }
    }
}

impl CloseApprovals for HandleApprovals<'_> {
    fn authorize(&self, payload: &Value) -> Result<String, String> {
        let args = AuthorizeArgs {
            payload: payload.clone(),
            tier: Tier::T3,
            attempt: 0,
        };
        match self.submit(ApprovalCmd::Authorize(Box::new(args)))? {
            kordlet_domain::Reply::Approval(ApprovalReply::Authorized { source, .. }) => Ok(source),
            other => Err(format!("unexpected reply: {other:?}")),
        }
    }

    fn ask_owner(&self, payload: &Value, preview: &str) -> Result<String, String> {
        let args = RequestArgs {
            kind: CLOSE_APPROVAL_KIND.into(),
            tier: Tier::T3,
            subject: CLOSE_APPROVAL_SUBJECT.into(),
            payload: payload.clone(),
            preview: preview.into(),
            targets: Vec::new(),
            blast_radius: "controller".into(),
            requested_by: "admin".into(),
            ttl_s: CLOSE_APPROVAL_TTL_S,
        };
        match self.submit(ApprovalCmd::Request(Box::new(args)))? {
            kordlet_domain::Reply::Approval(ApprovalReply::Requested { id, .. }) => Ok(id),
            other => Err(format!("unexpected reply: {other:?}")),
        }
    }
}

fn refusal(message: impl Into<String>, checks: &[Check]) -> Value {
    json!({"ok": false, "error": message.into(), "checks": checks})
}

/// `kordlet admin compat close`: a preview without `confirm`; with it, the closing once every precondition holds and
/// the owner's approval is spent (see the module documentation). Answers the admin socket's JSON.
pub fn compat_close(journal: &Journal, req: &CloseRequest, now: TsUs, approvals: &dyn CloseApprovals) -> Value {
    let read_failed =
        |e: JournalError| json!({"ok": false, "error": format!("the preconditions could not be read: {e}")});
    let (checks, head) = match close_checks(journal, req, now) {
        Ok(c) => c,
        Err(e) => return read_failed(e),
    };
    let effects = match close_effects(journal) {
        Ok(e) => e,
        Err(e) => return read_failed(e),
    };
    let failed: Vec<String> = checks
        .iter()
        .filter(|c| !c.ok)
        .map(|c| format!("{}: {}", c.name, c.detail))
        .collect();
    if !req.confirm {
        return json!({
            "ok": true,
            "preview": true,
            "closed": false,
            "ready": failed.is_empty(),
            "checks": checks,
            "would": effects,
            "approval": "closing spends the owner's tier 3 approval: the first run with --confirm asks for it, the \
                         owner accepts it with a passkey on the web or mobile app, and the same command with the same \
                         reason closes within 15 minutes",
        });
    }
    if let Some(closed) = checks.iter().find(|c| c.name == "window" && !c.ok) {
        return refusal(closed.detail.clone(), &checks);
    }
    if !failed.is_empty() {
        return refusal(format!("the compat window stays open: {}", failed.join("; ")), &checks);
    }
    let epoch = match journal.readers().latest_authority() {
        Ok(Some((epoch, _, true))) => epoch,
        _ => return refusal("the compat window stays open: the authority could not be read", &checks),
    };
    let payload = close_payload(&req.reason, epoch);
    let source = match approvals.authorize(&payload) {
        Ok(source) if source.starts_with("approval:") => source,
        Ok(other) => {
            return refusal(
                format!("the compat window stays open: only an owner's approval closes it, not {other}"),
                &checks,
            );
        }
        Err(why) => {
            let preview = format!(
                "Close the v1 compatibility window (irreversible). Reason: {}",
                req.reason
            );
            let message = match approvals.ask_owner(&payload, &preview) {
                Ok(id) => format!(
                    "the compat window stays open: no accepted compat_close approval is bound to this reason ({why}). \
                     Approval {id} asks the owner: accept it with a passkey on the web or mobile app, then run this \
                     command again with the same reason within 15 minutes"
                ),
                Err(e) => format!(
                    "the compat window stays open: no accepted compat_close approval is bound to this reason ({why}), \
                     and none could be requested: {e}"
                ),
            };
            return refusal(message, &checks);
        }
    };
    let found: Map<String, Value> = checks
        .iter()
        .map(|c| (c.name.to_string(), json!({"ok": c.ok, "detail": c.detail})))
        .collect();
    let event = CompatWindowClosed {
        by: CLOSE_ACTOR.into(),
        reason: req.reason.clone(),
        approval: source.clone(),
        epoch,
        backup_head: head,
        checks: found,
    };
    let written = journal
        .writer()
        .submit(move |tx| {
            if compat_window_closed(tx.setting(COMPAT_WINDOW_OPEN)?.as_ref()) {
                return Err(kordlet_journal::TxError::Conflict(
                    "the compat window was closed already".into(),
                ));
            }
            let out = tx.append(
                vec![NewEvent {
                    stream: "system".into(),
                    event: Event::System(SystemEvent::CompatWindowClosed(event)),
                    actor: CLOSE_ACTOR.into(),
                    cause: None,
                    corr: None,
                }],
                now,
            )?;
            tx.put_setting(COMPAT_WINDOW_OPEN, &Value::Bool(false))?;
            Ok(out.first().map_or(0, |e| e.seq))
        })
        .wait();
    match written {
        Ok(committed) => json!({
            "ok": true,
            "closed": true,
            "seq": committed.value,
            "approval": source,
            "checks": checks,
            "changed": effects,
        }),
        Err(e) => refusal(
            format!("the approval {source} was spent but the closing was not written ({e}); ask for a new one"),
            &checks,
        ),
    }
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: runs the retention jobs while this controller holds authority.
pub fn service(deps: &crate::ServiceDeps) -> Option<crate::ServiceHandle> {
    let journal = deps.handle.journal().clone();
    if journal.readers().epoch().unwrap_or(0) == 0 {
        return None;
    }
    // Every run checks again, in its transactions, that the latest epoch is still held.
    let clock = deps.clock.clone();
    let task = tokio::spawn(async move {
        tokio::time::sleep(FIRST_AFTER).await;
        loop {
            match prune_once(&journal, clock.now(), kordlet_journal::retention::BATCH).await {
                Ok(pruned) if pruned.is_empty() => {
                    tracing::debug!(target: "kordlet::retention", "the compat window is open: nothing pruned")
                }
                Ok(pruned) => {
                    for p in pruned.iter().filter(|p| p.rows > 0) {
                        tracing::info!(target: "kordlet::retention", table = p.table, rows = p.rows, "pruned");
                    }
                }
                Err(e) => tracing::warn!(target: "kordlet::retention", error = %e, "the retention jobs failed"),
            }
            tokio::time::sleep(EVERY).await;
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
    use super::*;
    use kordlet_journal::settings::{COMPAT_WINDOW_OPEN, V1_IMPORTED};
    use serde_json::json;

    const DAY: i64 = 86_400 * TsUs::SECOND;

    fn journal(dir: &std::path::Path) -> Journal {
        let mut o = kordlet_journal::db::OpenOpts::new(std::sync::Arc::new(kordlet_proc::clock::SystemClock));
        o.pragmas.fs_check = |_| Ok(kordlet_proc::FsKind::Local);
        o.reserve_bytes = 4096;
        let j = Journal::open(dir, o).unwrap();
        j.writer()
            .submit(|tx| tx.authority_acquire("controller:test", TsUs(1)).map(|_| ()))
            .wait()
            .unwrap();
        j
    }

    /// Two ingress receipts, one expired, and one publication receipt that never expires.
    fn receipts(j: &Journal, now: TsUs) {
        j.writer()
            .submit(move |tx| {
                tx.put_idem("ingress", "old", b"d", "{}", Some(TsUs(now.0 - DAY)))?;
                tx.put_idem("ingress", "new", b"d", "{}", Some(TsUs(now.0 + DAY)))?;
                tx.put_idem("publication", "kept", b"d", "{}", None)
            })
            .wait()
            .unwrap();
    }

    fn left(j: &Journal) -> Vec<bool> {
        ["old", "new"]
            .iter()
            .map(|k| j.readers().idem("ingress", k).unwrap().is_some())
            .chain(std::iter::once(
                j.readers().idem("publication", "kept").unwrap().is_some(),
            ))
            .collect()
    }

    // A flipped journal (a v1 import, the window never set) and an explicitly open window prune nothing, not even an
    // expired receipt; once the owner closes the window, expired ingress receipts go and the rest stay.
    #[tokio::test]
    async fn nothing_is_pruned_until_the_owner_closes_the_compat_window() {
        let dir = tempfile::tempdir().unwrap();
        let j = journal(dir.path());
        let now = TsUs(400 * DAY);
        receipts(&j, now);
        j.writer()
            .submit(|tx| tx.put_setting(V1_IMPORTED, &json!({"tables": []})))
            .wait()
            .unwrap();
        assert!(prune_once(&j, now, 1).await.unwrap().is_empty(), "a flipped journal");
        assert_eq!(left(&j), [true, true, true]);
        j.writer()
            .submit(|tx| tx.put_setting(COMPAT_WINDOW_OPEN, &json!(true)))
            .wait()
            .unwrap();
        assert!(prune_once(&j, now, 1).await.unwrap().is_empty(), "an open window");
        assert_eq!(left(&j), [true, true, true]);
        j.writer()
            .submit(|tx| tx.put_setting(COMPAT_WINDOW_OPEN, &json!(false)))
            .wait()
            .unwrap();
        let pruned = prune_once(&j, now, 1).await.unwrap();
        assert_eq!(
            pruned.iter().find(|p| p.table == "idempotency").map(|p| p.rows),
            Some(1)
        );
        assert_eq!(left(&j), [false, true, true], "only the expired ingress receipt");
        // Events are never pruned.
        assert!(!pruned.iter().any(|p| p.table == "events"));
    }

    // Batches of one row each still prune everything due, and a released authority (a handback) prunes nothing.
    #[tokio::test]
    async fn pruning_goes_in_bounded_batches_and_only_while_authority_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let j = journal(dir.path());
        let now = TsUs(400 * DAY);
        j.writer()
            .submit(move |tx| {
                for k in ["a", "b", "c"] {
                    tx.put_idem("ingress", k, b"d", "{}", Some(TsUs(now.0 - DAY)))?;
                }
                Ok(())
            })
            .wait()
            .unwrap();
        j.writer()
            .submit(|tx| tx.authority_release(1, "handback", TsUs(2)))
            .wait()
            .unwrap();
        assert!(prune_once(&j, now, 1).await.unwrap().is_empty(), "authority released");
        j.writer()
            .submit(|tx| tx.authority_acquire("controller:test", TsUs(3)).map(|_| ()))
            .wait()
            .unwrap();
        let pruned = prune_once(&j, now, 1).await.unwrap();
        assert_eq!(
            pruned.iter().find(|p| p.table == "idempotency").map(|p| p.rows),
            Some(3)
        );
    }

    // A journal without v1's data (a fresh install) prunes from the start.
    #[tokio::test]
    async fn a_fresh_journal_purges_expired_receipts() {
        let dir = tempfile::tempdir().unwrap();
        let j = journal(dir.path());
        let now = TsUs(400 * DAY);
        receipts(&j, now);
        prune_once(&j, now, 1).await.unwrap();
        assert_eq!(left(&j), [false, true, true]);
    }
}
