//! The retention service (`ARCHITECTURE.md` 3.6, BUILD_PLAN P11-04): runs the journal's retention jobs
//! (`kordlet_journal::retention`) [`FIRST_AFTER`] after start and then every [`EVERY`], on the one writer.
//!
//! What is retained:
//!
//! - journal events and entity documents: forever (the journal is the record);
//! - idempotency receipts: until their expiry (30 days for ingress keys; publication and effect receipts carry none
//!   and are kept), then purged. A receipt past its expiry still answers a retry until it is purged;
//! - fired timers and lease rows that ended: 30 days;
//! - transcripts: in full (the default, `retention.transcripts = "keep"`, `ARCHITECTURE.md` 16 item 23), or, when
//!   the owner sets `compact_after_days:<n>`, compacted (never deleted) as described below.
//!
//! # Transcript compaction
//!
//! [`compact_transcripts`] runs in its own task of this service, [`FIRST_AFTER`] after start, then every
//! [`COMPACT_EVERY`], again after [`COMPACT_AGAIN`] while a bounded pass left work, and on a failure after a back-off
//! from [`BACKOFF_MIN`] doubling to [`BACKOFF_MAX`]. One pass changes at most [`CompactLimits::blobs`] blobs of at most
//! [`CompactLimits::rows_per_blob`] entries, each blob its own transaction of `transcript.db`
//! (`kordlet_journal::transcript`), and compacts a run's entries only when all of these hold:
//!
//! - the owner set `retention.transcripts = "compact_after_days:<n>"` (keeping them in full is the default);
//! - the compat window is closed (or was never opened) and this controller holds the authority: the same rule
//!   retention prunes by, so the v1 mirror and the handback always find every entry in full;
//! - the run is finished (a terminal status) and its document was last updated at least `n` days ago: an open run's
//!   entries are never compacted;
//! - no eval case references the run or its card ([`EvalPins`], read through [`EvalRefs`] from the eval plane's
//!   cases). When the references cannot be read, nothing is compacted; when this controller has no way to read them
//!   and the journal shows an eval plane was set up, nothing is compacted either. A run an eval case came to
//!   reference after its compaction is put back in full;
//! - its transcript holds at least [`MIN_RUN_BYTES`] when its compaction begins: a small transcript gains nothing.
//!
//! Every transcript reader reads a compacted entry back transparently (the transcript store, the v1 routes, stream,
//! markdown download and counters of `kordlet_compat_v1::api::transcript`), and nothing is lost: the entries go into
//! gzip JSONL blobs of the content-addressed store, which backups copy with `transcript.db`. The concierge's
//! `transcript_search` reads run messages from the journal's documents and the eval role reads the journal through
//! its views; neither reads `transcript.db`, and journal documents are never compacted. Each blob compacted or
//! restored is journaled as a `system.transcript_compaction` event from the transcript store's own log; the last
//! log row journaled is a journal setting written with the events, so each is journaled exactly once.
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

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use kordlet_domain::command::approval::{AuthorizeArgs, Cmd as ApprovalCmd, Reply as ApprovalReply, RequestArgs};
use kordlet_domain::tier::Tier;
use kordlet_journal::chain::Checkpoint;
use kordlet_journal::retention::{Pruned, TranscriptRetention};
use kordlet_journal::settings::{COMPAT_WINDOW_OPEN, compat_window_closed};
use kordlet_journal::transcript::{Compaction, TranscriptStore};
use kordlet_journal::{Journal, JournalError};
use kordlet_types::events::system::{CompatWindowClosed, SystemEvent, TranscriptCompaction};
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

// ------------------------------------------------------------------------------------------ transcript compaction

/// How often a compaction pass runs when the last one finished its work.
pub const COMPACT_EVERY: Duration = Duration::from_secs(3600);
/// How soon the next pass runs when the last one stopped at its bounds.
pub const COMPACT_AGAIN: Duration = Duration::from_secs(30);
/// The first wait after a failed pass; it doubles with each failure up to [`BACKOFF_MAX`].
pub const BACKOFF_MIN: Duration = Duration::from_secs(60);
/// The longest wait after failed passes.
pub const BACKOFF_MAX: Duration = Duration::from_secs(6 * 3600);
/// A run whose entries in full hold fewer bytes is left as it is.
pub const MIN_RUN_BYTES: i64 = 16 * 1024;
/// The journal setting that holds the last compaction log row journaled, written with its events.
pub const JOURNALED_SETTING: &str = "retention.transcript_log_journaled";
/// The kind of event that shows an eval plane was set up.
const EVAL_MARK: &str = "eval.mode_set";
/// Log rows journaled per transaction.
const JOURNAL_BATCH: usize = 200;

/// The cards and runs eval cases reference. Compaction never touches their transcripts, and puts back in full any it
/// compacted before the case was made.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EvalPins {
    pub cards: BTreeSet<String>,
    pub runs: BTreeSet<String>,
}

impl EvalPins {
    /// Whether a run (of `card`, when it has one) is referenced. A run without a card is its own card, as the eval
    /// plane reads it.
    pub fn holds(&self, run_id: &str, card: Option<&str>) -> bool {
        self.runs.contains(run_id) || self.cards.contains(run_id) || card.is_some_and(|c| self.cards.contains(c))
    }
}

/// Reads the eval cases' references; the binary reads the eval plane's `eval.db` read-only. An error stops
/// compaction: what cannot be read cannot be protected.
#[derive(Clone)]
pub struct EvalRefs(pub Arc<dyn Fn() -> Result<EvalPins, String> + Send + Sync>);

impl std::fmt::Debug for EvalRefs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EvalRefs(..)")
    }
}

/// The bounds of one compaction pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactLimits {
    /// Blobs compacted or restored at most, each its own transaction.
    pub blobs: usize,
    /// Entries one blob holds at most.
    pub rows_per_blob: usize,
}

impl Default for CompactLimits {
    fn default() -> Self {
        CompactLimits {
            blobs: 64,
            rows_per_blob: 5_000,
        }
    }
}

/// What one compaction pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CompactReport {
    /// Why nothing was compacted, when the pass stood down.
    pub stood_down: Option<String>,
    pub compacted_blobs: usize,
    pub compacted_entries: i64,
    pub restored_blobs: usize,
    pub restored_entries: i64,
    /// Compaction events journaled.
    pub journaled: usize,
    /// Runs left in full, by reason: `open`, `recent`, `eval_case`, `small`, `unknown_run`.
    pub skipped: BTreeMap<&'static str, usize>,
    /// The pass stopped at its bounds with work left.
    pub more: bool,
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, JournalError> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

/// A timestamp field of a document: RFC 3339 text, or epoch seconds as v1 writes a few.
fn doc_time(doc: &Value, key: &str) -> Option<i64> {
    match doc.get(key)? {
        Value::String(s) => kordlet_types::parse_rfc3339(s).map(|t| t.0),
        Value::Number(n) => n.as_f64().map(|s| (s * 1_000_000.0).round() as i64),
        _ => None,
    }
}

/// Journals the compactions and restorations the transcript store logged and the journal does not hold yet: in
/// batches, each in one transaction with [`JOURNALED_SETTING`], then marked in the store. Nothing while compaction
/// is not allowed (authority, compat window).
async fn journal_compactions(
    journal: &Journal,
    store: &TranscriptStore,
    policy: TranscriptRetention,
    now: TsUs,
) -> Result<usize, String> {
    let mut total = 0;
    loop {
        let pending: Vec<Compaction> = blocking({
            let store = store.clone();
            move || store.unjournaled(JOURNAL_BATCH)
        })
        .await?;
        let Some(last) = pending.last().map(|c| c.id) else {
            return Ok(total);
        };
        let count = pending.len();
        let ids: Vec<i64> = pending.iter().map(|c| c.id).collect();
        let reason = policy.as_text();
        let written = journal
            .writer()
            .submit(move |tx| {
                if !tx.may_compact_transcripts()? {
                    return Ok(None);
                }
                let upto = tx.setting(JOURNALED_SETTING)?.and_then(|v| v.as_i64()).unwrap_or(0);
                let events: Vec<NewEvent> = pending
                    .into_iter()
                    .filter(|c| c.id > upto)
                    .map(|c| NewEvent {
                        stream: "system".into(),
                        event: Event::System(SystemEvent::TranscriptCompaction(TranscriptCompaction {
                            reason: if c.action == "restored" {
                                "an eval case references the run".into()
                            } else {
                                reason.clone()
                            },
                            action: c.action,
                            run_id: c.run_id,
                            blob: c.blob,
                            entries: c.entries,
                            raw_bytes: c.raw_bytes,
                            stored_bytes: c.stored_bytes,
                        })),
                        actor: "system".into(),
                        cause: None,
                        corr: None,
                    })
                    .collect();
                let n = events.len();
                if n > 0 {
                    tx.append(events, now)?;
                }
                tx.put_setting(JOURNALED_SETTING, &json!(last.max(upto)))?;
                Ok(Some(n))
            })
            .await
            .map(|c| c.value)
            .map_err(|e| e.to_string())?;
        let Some(n) = written else {
            return Ok(total);
        };
        total += n;
        blocking({
            let store = store.clone();
            move || store.mark_journaled(ids)
        })
        .await?;
        if count < JOURNAL_BATCH {
            return Ok(total);
        }
    }
}

/// One bounded compaction pass at `now` under `policy` (see the module documentation for what compacts and what
/// never does). It journals what the store logged first and last, puts back in full the compacted entries of runs
/// an eval case references, then compacts the eligible runs, oldest first, at most `limits.blobs` blobs in all. An
/// error is a pass to retry after a back-off; a pass that may not compact (the window, authority, the policy)
/// stands down and says why.
pub async fn compact_transcripts(
    journal: &Journal,
    store: &TranscriptStore,
    policy: TranscriptRetention,
    refs: Option<&EvalRefs>,
    now: TsUs,
    limits: CompactLimits,
) -> Result<CompactReport, String> {
    let mut report = CompactReport::default();
    let allowed = journal
        .writer()
        .submit(|tx| tx.may_compact_transcripts())
        .await
        .map(|c| c.value)
        .map_err(|e| e.to_string())?;
    if !allowed {
        report.stood_down = Some(
            "the compat window is open or this controller does not hold the authority: transcripts stay in full".into(),
        );
        return Ok(report);
    }
    report.journaled += journal_compactions(journal, store, policy, now).await?;
    let any_compacted = blocking({
        let store = store.clone();
        move || store.any_compacted()
    })
    .await?;
    if policy == TranscriptRetention::Keep && !any_compacted {
        report.stood_down = Some("transcripts are kept in full (retention.transcripts = \"keep\")".into());
        return Ok(report);
    }
    let pins = match refs {
        Some(refs) => (refs.0)().map_err(|e| format!("the eval cases cannot be read, so nothing is compacted: {e}"))?,
        None if journal
            .readers()
            .newest_of_kind(EVAL_MARK)
            .map_err(|e| e.to_string())?
            .is_some() =>
        {
            return Err(
                "an eval plane was set up but this controller cannot read its cases (KORDLET_EVAL_DIR), so \
                        nothing is compacted"
                    .into(),
            );
        }
        None => EvalPins::default(),
    };
    let runs = blocking({
        let store = store.clone();
        move || store.runs()
    })
    .await?;
    let readers = journal.readers();
    let run_doc = |run_id: &str| -> Result<Option<Value>, String> {
        Ok(readers
            .entity(kordlet_domain::entities::run::KIND, run_id)
            .map_err(|e| e.to_string())?
            .map(|d| d.doc))
    };
    let card_of = |doc: &Value| -> Option<String> {
        doc.get("card_id")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
            .map(str::to_string)
    };
    let mut budget = limits.blobs;
    let rows = limits.rows_per_blob;
    // Runs an eval case came to reference after they were compacted go back in full first.
    for run in runs.iter().filter(|r| r.compacted_entries > 0) {
        let card = run_doc(&run.run_id)?.as_ref().and_then(card_of);
        if !pins.holds(&run.run_id, card.as_deref()) {
            continue;
        }
        loop {
            if budget == 0 {
                report.more = true;
                break;
            }
            let restored = blocking({
                let (store, run_id) = (store.clone(), run.run_id.clone());
                move || store.restore_run(&run_id, rows, now.0)
            })
            .await?;
            let Some(c) = restored else { break };
            budget -= 1;
            report.restored_blobs += 1;
            report.restored_entries += c.entries;
        }
    }
    if let TranscriptRetention::CompactAfterDays(days) = policy {
        let cutoff = now.0 - i64::from(days) * DAY_US;
        let cas = journal.cas();
        let mut skip = |why: &'static str| *report.skipped.entry(why).or_insert(0) += 1;
        let mut compacted = (0usize, 0i64);
        for run in runs.iter().filter(|r| r.full_entries > 0) {
            if budget == 0 {
                report.more = true;
                break;
            }
            let Some(doc) = run_doc(&run.run_id)? else {
                skip("unknown_run");
                continue;
            };
            if !kordlet_domain::entities::run::is_terminal_text(doc.get("status").and_then(Value::as_str)) {
                skip("open");
                continue;
            }
            if doc_time(&doc, "updated_at").is_none_or(|t| t > cutoff) {
                skip("recent");
                continue;
            }
            if pins.holds(&run.run_id, card_of(&doc).as_deref()) {
                skip("eval_case");
                continue;
            }
            // A run whose compaction began carries on to its last entries, however few.
            if run.compacted_entries == 0 && run.full_bytes < MIN_RUN_BYTES {
                skip("small");
                continue;
            }
            loop {
                if budget == 0 {
                    report.more = true;
                    break;
                }
                let done = blocking({
                    let (store, cas, run_id) = (store.clone(), cas.clone(), run.run_id.clone());
                    move || store.compact_run(&cas, &run_id, rows, now.0)
                })
                .await?;
                let Some(c) = done else { break };
                budget -= 1;
                compacted.0 += 1;
                compacted.1 += c.entries;
            }
        }
        report.compacted_blobs = compacted.0;
        report.compacted_entries = compacted.1;
    }
    report.journaled += journal_compactions(journal, store, policy, now).await?;
    Ok(report)
}

/// The transcript store the transcript service owns, once it runs.
fn transcript_store(handle: &crate::startup::Handle) -> Option<TranscriptStore> {
    let any = handle.service_state(crate::session_svc::SERVICE)?;
    let service = any.downcast::<crate::session_svc::TranscriptService>().ok()?;
    Some(service.store().clone())
}

/// The compaction task: a bounded pass [`FIRST_AFTER`] after start, then every [`COMPACT_EVERY`], after
/// [`COMPACT_AGAIN`] while work is left, and after a doubling back-off from [`BACKOFF_MIN`] to [`BACKOFF_MAX`] when a
/// pass fails (or the transcript store is not running).
async fn compaction_loop(
    handle: crate::startup::Handle,
    clock: Arc<dyn kordlet_types::Clock>,
    policy: TranscriptRetention,
    refs: Option<EvalRefs>,
) {
    tokio::time::sleep(FIRST_AFTER).await;
    let mut backoff = BACKOFF_MIN;
    loop {
        let outcome = match transcript_store(&handle) {
            Some(store) => {
                compact_transcripts(
                    handle.journal(),
                    &store,
                    policy,
                    refs.as_ref(),
                    clock.now(),
                    CompactLimits::default(),
                )
                .await
            }
            None => Err("the transcript store is not running".into()),
        };
        let wait = match outcome {
            Ok(report) => {
                backoff = BACKOFF_MIN;
                if report.compacted_blobs + report.restored_blobs > 0 {
                    tracing::info!(target: "kordlet::retention", compacted = report.compacted_entries,
                        restored = report.restored_entries, blobs = report.compacted_blobs + report.restored_blobs,
                        "transcript entries compacted");
                } else if let Some(why) = &report.stood_down {
                    tracing::debug!(target: "kordlet::retention", why = %why, "no transcript compaction");
                }
                if report.more { COMPACT_AGAIN } else { COMPACT_EVERY }
            }
            Err(error) => {
                tracing::warn!(target: "kordlet::retention", %error, wait_s = backoff.as_secs(),
                    "transcript compaction failed; trying again later");
                let wait = backoff;
                backoff = (backoff * 2).min(BACKOFF_MAX);
                wait
            }
        };
        tokio::time::sleep(wait).await;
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
    // Transcript compaction runs in its own task: a slow pass never holds up the pruning jobs. With transcripts kept in
    // full (the default) a pass only checks that nothing was compacted before.
    let compaction = tokio::spawn(compaction_loop(
        deps.handle.clone(),
        clock.clone(),
        deps.config.retention.transcripts,
        deps.config.eval_refs.clone(),
    ));
    deps.handle.on_shutdown(Box::new(move || compaction.abort()));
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

    // ------------------------------------------------------------------------------------ transcript compaction

    const COMPACT: TranscriptRetention = TranscriptRetention::CompactAfterDays(30);

    fn transcripts(j: &Journal) -> TranscriptStore {
        TranscriptStore::open(
            j.dir(),
            kordlet_journal::db::Pragmas {
                fs_check: |_| Ok(kordlet_proc::FsKind::Local),
                ..kordlet_journal::db::Pragmas::transcript()
            },
        )
        .unwrap()
    }

    /// A run document with its status, last update and card.
    fn run(j: &Journal, id: &str, status: &str, updated: TsUs, card: &str) {
        let doc = kordlet_types::EntityDoc {
            kind: kordlet_domain::entities::run::KIND,
            id: id.into(),
            rev: 1,
            status: Some(status.into()),
            doc: json!({"id": id, "status": status, "updated_at": kordlet_types::rfc3339(updated), "card_id": card}),
        };
        j.writer().submit(move |tx| tx.put_entity(&doc)).wait().unwrap();
    }

    /// `n` entries of about 1 KiB each for a run.
    fn entries(s: &TranscriptStore, run_id: &str, n: usize) {
        let entries = (0..n)
            .map(|i| json!({"id": format!("e{i}"), "kind": "message", "text": format!("{i} {}", "words ".repeat(170))}))
            .collect();
        s.upsert(&format!("step-{run_id}"), run_id, entries).unwrap();
    }

    fn compacted_runs(s: &TranscriptStore) -> Vec<String> {
        s.runs()
            .unwrap()
            .into_iter()
            .filter(|r| r.compacted_entries > 0)
            .map(|r| r.run_id)
            .collect()
    }

    fn compaction_events(j: &Journal) -> Vec<TranscriptCompaction> {
        j.readers()
            .events_after(0, 10_000)
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.event().ok()? {
                Event::System(SystemEvent::TranscriptCompaction(c)) => Some(c),
                _ => None,
            })
            .collect()
    }

    fn pins(cards: &[&str], runs: &[&str]) -> EvalRefs {
        let pins = EvalPins {
            cards: cards.iter().map(|c| c.to_string()).collect(),
            runs: runs.iter().map(|r| r.to_string()).collect(),
        };
        EvalRefs(Arc::new(move || Ok(pins.clone())))
    }

    /// A journal where the window is closed, with five runs: `old` (finished 40 days ago), `fresh` (finished 3 days
    /// ago), `open` (running), `small` (finished long ago, one entry), `pinned` (finished long ago, its card in an
    /// eval case), and one transcript of a run the journal does not know.
    fn world(dir: &std::path::Path, now: TsUs) -> (Journal, TranscriptStore) {
        let j = journal(dir);
        j.writer()
            .submit(|tx| tx.put_setting(COMPAT_WINDOW_OPEN, &json!(false)))
            .wait()
            .unwrap();
        let s = transcripts(&j);
        let long_ago = TsUs(now.0 - 40 * DAY);
        run(&j, "run-old", "completed", long_ago, "card-old");
        run(&j, "run-fresh", "failed", TsUs(now.0 - 3 * DAY), "card-fresh");
        run(&j, "run-open", "running", long_ago, "card-open");
        run(&j, "run-small", "completed", long_ago, "card-small");
        run(&j, "run-pinned", "completed", long_ago, "card-pinned");
        for (r, n) in [
            ("run-old", 30),
            ("run-fresh", 30),
            ("run-open", 30),
            ("run-small", 1),
            ("run-pinned", 30),
        ] {
            entries(&s, r, n);
        }
        entries(&s, "run-ghost", 30);
        (j, s)
    }

    // Keeping transcripts in full is the default: a pass compacts nothing and says so; an open compat window keeps
    // everything in full whatever the owner set.
    #[tokio::test]
    async fn nothing_compacts_by_default_or_while_the_compat_window_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let now = TsUs(400 * DAY);
        let (j, s) = world(dir.path(), now);
        assert_eq!(
            kordlet_journal::retention::RetentionPolicy::default().transcripts,
            TranscriptRetention::Keep
        );
        assert_eq!(
            crate::Config::default().retention.transcripts,
            TranscriptRetention::Keep
        );
        let keep = compact_transcripts(&j, &s, TranscriptRetention::Keep, None, now, CompactLimits::default())
            .await
            .unwrap();
        assert!(
            keep.stood_down.as_deref().is_some_and(|w| w.contains("kept in full")),
            "{keep:?}"
        );
        j.writer()
            .submit(|tx| tx.put_setting(COMPAT_WINDOW_OPEN, &json!(true)))
            .wait()
            .unwrap();
        let open = compact_transcripts(&j, &s, COMPACT, None, now, CompactLimits::default())
            .await
            .unwrap();
        assert!(
            open.stood_down.as_deref().is_some_and(|w| w.contains("compat window")),
            "{open:?}"
        );
        assert!(compacted_runs(&s).is_empty());
        assert!(compaction_events(&j).is_empty());
    }

    // Only a finished, old enough, large enough run no eval case references is compacted; it reads as before, and
    // each blob is journaled once.
    #[tokio::test]
    async fn only_old_finished_unreferenced_runs_compact_and_each_is_journaled_once() {
        let dir = tempfile::tempdir().unwrap();
        let now = TsUs(400 * DAY);
        let (j, s) = world(dir.path(), now);
        let before = s.after(0, None, None, 1000).unwrap();
        let refs = pins(&["card-pinned"], &[]);
        let report = compact_transcripts(&j, &s, COMPACT, Some(&refs), now, CompactLimits::default())
            .await
            .unwrap();
        assert_eq!(compacted_runs(&s), ["run-old"]);
        assert_eq!(
            (report.compacted_blobs, report.compacted_entries, report.journaled),
            (1, 30, 1)
        );
        assert_eq!(
            report.skipped,
            [
                ("eval_case", 1),
                ("open", 1),
                ("recent", 1),
                ("small", 1),
                ("unknown_run", 1)
            ]
            .into_iter()
            .collect()
        );
        assert!(!report.more && report.stood_down.is_none());
        assert_eq!(
            s.after(0, None, None, 1000).unwrap(),
            before,
            "every entry reads as before"
        );
        let events = compaction_events(&j);
        assert_eq!(events.len(), 1);
        assert_eq!(
            (
                events[0].action.as_str(),
                events[0].run_id.as_str(),
                events[0].entries,
                events[0].reason.as_str()
            ),
            ("compacted", "run-old", 30, "compact_after_days:30")
        );
        assert!(events[0].stored_bytes < events[0].raw_bytes);
        // A second pass finds nothing new and journals nothing twice, even when the store's marks were lost.
        let again = compact_transcripts(&j, &s, COMPACT, Some(&refs), now, CompactLimits::default())
            .await
            .unwrap();
        assert_eq!((again.compacted_blobs, again.journaled), (0, 0));
        let rw = kordlet_journal::db::open(
            &j.dir().join(kordlet_journal::transcript::TRANSCRIPT_FILE),
            kordlet_journal::db::Mode::ReadWrite,
            kordlet_journal::db::Pragmas {
                fs_check: |_| Ok(kordlet_proc::FsKind::Local),
                ..kordlet_journal::db::Pragmas::transcript()
            },
        )
        .unwrap();
        rw.execute("UPDATE transcript_compactions SET journaled = 0", [])
            .unwrap();
        let replay = compact_transcripts(&j, &s, COMPACT, Some(&refs), now, CompactLimits::default())
            .await
            .unwrap();
        assert_eq!(replay.journaled, 0);
        assert_eq!(compaction_events(&j).len(), 1, "journaled exactly once");
        assert!(s.unjournaled(10).unwrap().is_empty());
    }

    // A run an eval case came to reference after its compaction goes back in full; a pass is bounded and the next one
    // carries on where it stopped.
    #[tokio::test]
    async fn a_run_an_eval_case_references_is_restored_and_passes_are_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let now = TsUs(400 * DAY);
        let (j, s) = world(dir.path(), now);
        let none = pins(&[], &[]);
        let one = CompactLimits {
            blobs: 1,
            rows_per_blob: 10,
        };
        let first = compact_transcripts(&j, &s, COMPACT, Some(&none), now, one)
            .await
            .unwrap();
        assert!(first.more && first.compacted_blobs == 1, "{first:?}");
        let mut passes = 1;
        while compact_transcripts(&j, &s, COMPACT, Some(&none), now, one)
            .await
            .unwrap()
            .more
        {
            passes += 1;
            assert!(passes < 20);
        }
        assert_eq!(compacted_runs(&s), ["run-old", "run-pinned"]);
        assert_eq!(compaction_events(&j).len(), 6, "three blobs of ten for each run");
        let full = s.after(0, Some("step-run-pinned"), None, 1000).unwrap();
        // The eval plane now references run-pinned (by its run this time): it goes back in full, and is never
        // compacted again while referenced.
        let refs = pins(&[], &["run-pinned"]);
        let report = compact_transcripts(&j, &s, COMPACT, Some(&refs), now, CompactLimits::default())
            .await
            .unwrap();
        assert_eq!((report.restored_blobs, report.restored_entries), (3, 30));
        assert_eq!(compacted_runs(&s), ["run-old"]);
        assert_eq!(s.after(0, Some("step-run-pinned"), None, 1000).unwrap(), full);
        let restored: Vec<_> = compaction_events(&j)
            .into_iter()
            .filter(|e| e.action == "restored")
            .collect();
        assert_eq!(restored.len(), 3);
        assert!(restored.iter().all(|e| e.reason.contains("eval case")));
        // Even with transcripts kept in full again, a referenced run is put back.
        let report = compact_transcripts(
            &j,
            &s,
            TranscriptRetention::Keep,
            Some(&pins(&["card-old"], &[])),
            now,
            CompactLimits::default(),
        )
        .await
        .unwrap();
        assert_eq!(report.restored_entries, 30);
        assert!(compacted_runs(&s).is_empty());
    }

    // What cannot be read cannot be protected: an unreadable eval store, or an eval plane this controller has no way
    // to read, stops compaction with its reason; a pass without authority does nothing.
    #[tokio::test]
    async fn unknown_eval_references_or_lost_authority_compact_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let now = TsUs(400 * DAY);
        let (j, s) = world(dir.path(), now);
        let broken = EvalRefs(Arc::new(|| Err("eval.db is not readable".into())));
        let err = compact_transcripts(&j, &s, COMPACT, Some(&broken), now, CompactLimits::default())
            .await
            .unwrap_err();
        assert!(err.contains("eval cases cannot be read"), "{err}");
        j.writer()
            .submit(move |tx| {
                tx.append(
                    vec![NewEvent {
                        stream: "eval".into(),
                        event: Event::Eval(kordlet_types::events::eval::EvalEvent::ModeSet(
                            kordlet_types::events::eval::ModeSet {
                                scope: "global".into(),
                                mode: "observe".into(),
                                previous: "off".into(),
                                custody: "isolated".into(),
                                by: "owner".into(),
                                at_us: 1,
                            },
                        )),
                        actor: "owner".into(),
                        cause: None,
                        corr: None,
                    }],
                    now,
                )
            })
            .wait()
            .unwrap();
        let err = compact_transcripts(&j, &s, COMPACT, None, now, CompactLimits::default())
            .await
            .unwrap_err();
        assert!(err.contains("KORDLET_EVAL_DIR"), "{err}");
        j.writer()
            .submit(|tx| tx.authority_release(1, "handback", TsUs(2)))
            .wait()
            .unwrap();
        let report = compact_transcripts(&j, &s, COMPACT, Some(&pins(&[], &[])), now, CompactLimits::default())
            .await
            .unwrap();
        assert!(report.stood_down.is_some());
        assert!(compacted_runs(&s).is_empty());
        assert!(compaction_events(&j).is_empty());
    }
}
