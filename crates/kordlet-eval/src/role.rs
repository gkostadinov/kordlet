//! The `eval` role (`ARCHITECTURE.md` 7.4, 7.6, 7.8, P7-02): the process that owns `eval.db`, the gate and the sealed
//! material.
//!
//! `kordlet eval --config <file>` reads `eval_dir`, the host's custody isolation fact (`custody`, `isolated` or
//! `shared_user`; anything else, or nothing, is `shared_user`), optionally the worker's numeric user id
//! (`worker_uid`), the controller's journal directory (`journal_dir`) and the poll interval (`poll_ms`). It makes
//! the eval directory private, attests its isolation level (a read as the worker identity must fail for `os_user`;
//! the level and the custody fact are recorded in `eval.db`, where the Learning API reads them), opens the store
//! (creating gate and sealed material only on an isolated host) and reports one status line. Without `journal_dir`
//! it stops there.
//!
//! With a journal it serves until SIGINT or SIGTERM: [`Observer::pass`] tails the journal read-only, in short read
//! transactions, through the redacted views of `crate::views` (it never sees a dropped kind or a credential-shaped
//! value), folds the `run` and `step` documents, and turns every finished card into corpus cases
//! (`crate::corpus::oracle::build_cases`) with admission, a forward-in-time split by card, and the oracle stored
//! only where its split allows (`crate::store`). It mines the dev cases' signals for weaknesses (`crate::mine`) and
//! records, per scope, what it observed: case volume per gate window, the power curve the power test gives at that
//! volume (`crate::gate::power_test`, shown by the Learning API) and the time to the gate's first decision at that
//! volume.
//!
//! Memory stays bounded: a recorded card outside the gate window, quiet for ten minutes and, with a lane, with no
//! replay case still pending on its oracle is retired (in one transaction with its dev signals, added once to the
//! mined totals; its folds dropped, later events for it ignored).
//! The role persists where a restart resumes (just before the first event of any card it still holds) and the modes
//! the journal set, and observes again only the scopes whose cases changed, plus every scope once an hour.
//!
//! With that hourly pass it also replays the routing table (`crate::decision::ope`): the routed steps of each
//! finished card are kept per scope (`loop:routing_log:<scope>`), and the builtin table's off-policy value on them,
//! with its interval and effective sample size or an inconclusive answer, is the loop fact
//! `loop:routing_replay:<scope>`. Observe level only: nothing is promoted and no kit command is sent.
//!
//! Every scope is observed here. The role never gates and never writes to the journal itself: with the
//! controller's run directory (`controller_run_dir`) it sends the loop's kit commands to the controller's eval
//! endpoint (`crate::kit_channel`), which journals them as `eval` and refuses any other kind. Through it the role
//! drives each scope in `auto`, and each scope with an open rollout, once per pass ([`crate::canary::drive`]): the
//! rollout counts the live cards that finished on its candidate, graduates, settles or rolls back, a scope that left
//! `auto` rolls back, and the sealed audit runs when due. A scope set to `off` is skipped. In a scope the journal set to `shadow` or `auto`, on a custody-isolated host, the role
//! also runs the improver (`crate::improver`) at most every six hours ([`Observer::learning_mode`]): with a model
//! ([`Observer::with_improver_model`]; the configuration's `improver` names one of its `model_providers`, which
//! [`improver_model`] carries over HTTP) its accepted proposals go to `eval.db`'s proposal store for the gate, and
//! without one the step is skipped and counted (`skipped_model_steps`, and the loop fact `loop:improver:<scope>`).
//! In `observe` and `off` the improver never runs. An improver session spends surplus only (`crate::budget`): the
//! account of its provider with the most surplus that no production step waits for, metered dollars only as far as
//! the owner's `metered_eval_usd` (zero by default), and it yields the account between turns the moment a production
//! step waits for it. A scope the journal set to `shadow` or `auto` is refused on a
//! host without custody isolation (and stays `observe`, recorded as refused); `auto` is refused too while the
//! scope's stored power curve does not reach the target at its observed volume (`crate::modes::PowerEvidence`); on
//! an isolated host its observations are otherwise recorded as not served yet, since candidate replays and the gate
//! (P7-04, P7-05) are not wired into this loop. A gate decision reaches the canary as the loop fact
//! `loop:gate:<scope>` ([`record_gate_decision`]); nothing records one until replays are wired, so no new canary
//! starts yet. A passing decision in an `auto` scope is offered once: the candidate's files go to the controller's
//! content store first ([`crate::kit_channel::KitChannel::put_kit`]), then [`crate::canary::drive`] proposes the
//! promotion; a decision in a scope that is not `auto`, older than a day, gated against a champion that has since
//! moved, or for a kit the scope rolled back before is dropped, never kept for later. With a
//! verifier
//! lane ([`Observer::with_oracle_lane`], built by the binary from the `[[oracle]]` sources of the configuration) the
//! loop measures each pending replay case's oracle against its accepted commit, with no candidate session, and moves
//! the case to admitted, regression-only, `flaky` or refused by the corpus rules; a failed oracle run leaves it
//! pending as unscored, never zero, and is retried a bounded number of times (then held until a restart measures it
//! again). A lane that cannot measure at all (no fresh canary pass) is not an attempt: the case waits, pending, until
//! the lane is ready. A model-backed
//! step (a plain-language description of a weakness) is skipped and counted when no model is configured; no model
//! is configurable yet. On an `os_user` host the journal belongs to another user: the IPC source over
//! `kordlet_net::ipc` that replaces [`JournalFile`] there is not built yet.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use kordlet_net::LiveGrant;
use serde_json::{Map, Value, json};

use crate::corpus::oracle::{CardRecord, CaseKind, CaseState, assess, build_cases, bundle, min_cases, scope_of};
use crate::corpus::split::{GATE_DAYS, Split, assign_split};
use crate::corpus::v1::{IMPORT_CAUSE, V1_BUILTIN, card_record, is_terminal};
use crate::isolation::{IsolationLevel, ReadProbe, attest};
use crate::modes::{Custody, Mode};
use crate::replay::runner::{Measured, OracleLane, measure_oracle, state_after_measuring};
use crate::store::{CaseRow, EvalStore, Observed, WeaknessRow};

/// The role's configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct EvalConfig {
    pub eval_dir: PathBuf,
    pub custody: Custody,
    pub worker_uid: Option<u32>,
    /// The controller's journal directory (holding `journal.db`), read only.
    pub journal_dir: Option<PathBuf>,
    pub poll: Duration,
    /// Per project, where the verifier lane measures oracles from and which trusted checks it runs.
    pub oracles: Vec<OracleSource>,
    /// Where the verifier lane makes its fresh directories (outside the eval directory, which its profile denies).
    pub lane_dir: Option<PathBuf>,
    /// Dollars an improver session may spend on a metered account (`metered_eval_usd`): zero unless the owner
    /// raises it. Subscriptions are spent from their surplus only (`crate::budget`).
    pub metered_eval_usd: f64,
    /// The controller's run directory, where its eval endpoint takes the loop's kit commands
    /// (`crate::kit_channel`). Without it the role journals nothing and drives no canary.
    pub controller_run_dir: Option<PathBuf>,
    /// The improver's provider (`improver`, one of the configuration's `model_providers` allowed the `improver`
    /// role; `kordlet_exec::apiloop::transport`). Without it the improver is skipped for want of a model.
    pub improver: Option<kordlet_exec::apiloop::transport::ApiProvider>,
}

/// A project's oracle source: its mirror and the project's trusted checks (`{test_file}` in an argument runs the
/// check once per test file of the accepted commit).
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OracleSource {
    pub project: String,
    pub mirror: PathBuf,
    pub checks: Vec<OracleCheckSpec>,
}

/// One trusted check of a project.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OracleCheckSpec {
    pub name: String,
    pub argv: Vec<String>,
}

/// The default time between passes once the role has caught up with the journal.
pub const DEFAULT_POLL_MS: u64 = 5_000;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    eval_dir: PathBuf,
    #[serde(default)]
    custody: Option<String>,
    #[serde(default)]
    worker_uid: Option<u32>,
    #[serde(default)]
    journal_dir: Option<PathBuf>,
    #[serde(default)]
    poll_ms: Option<u64>,
    #[serde(default)]
    oracle: Vec<OracleSource>,
    #[serde(default)]
    lane_dir: Option<PathBuf>,
    #[serde(default)]
    metered_eval_usd: Option<f64>,
    #[serde(default)]
    controller_run_dir: Option<PathBuf>,
    #[serde(default)]
    model_providers: Option<toml::Table>,
    #[serde(default)]
    improver: Option<String>,
}

/// Parses the role's configuration file.
pub fn parse_config(text: &str) -> Result<EvalConfig, String> {
    let raw: RawConfig = toml::from_str(text).map_err(|e| e.message().to_string())?;
    if !raw.eval_dir.is_absolute() {
        return Err("eval_dir must be an absolute path".into());
    }
    if raw.journal_dir.as_deref().is_some_and(|p| !p.is_absolute()) {
        return Err("journal_dir must be an absolute path".into());
    }
    if raw.controller_run_dir.as_deref().is_some_and(|p| !p.is_absolute()) {
        return Err("controller_run_dir must be an absolute path".into());
    }
    if raw
        .lane_dir
        .as_deref()
        .is_some_and(|lane| !lane.is_absolute() || lane.starts_with(&raw.eval_dir))
    {
        return Err("lane_dir must be an absolute path outside eval_dir".into());
    }
    let metered_eval_usd = raw.metered_eval_usd.unwrap_or(0.0);
    if !metered_eval_usd.is_finite() || metered_eval_usd < 0.0 {
        return Err("metered_eval_usd must be zero or a positive number of dollars".into());
    }
    let mut projects = BTreeSet::new();
    for o in &raw.oracle {
        if !o.mirror.is_absolute() {
            return Err("an oracle mirror must be an absolute path".into());
        }
        if !projects.insert(o.project.as_str()) {
            return Err(format!("two oracle sources for project {}", o.project));
        }
        if o.checks.is_empty() || o.checks.iter().any(|c| c.argv.is_empty() || c.name.is_empty()) {
            return Err(format!(
                "the oracle checks of project {} need a name and a command",
                o.project
            ));
        }
    }
    let improver = improver_of(raw.model_providers.as_ref(), raw.improver.as_deref())?;
    Ok(EvalConfig {
        eval_dir: raw.eval_dir,
        custody: Custody::parse(raw.custody.as_deref().unwrap_or("")),
        worker_uid: raw.worker_uid,
        journal_dir: raw.journal_dir,
        poll: Duration::from_millis(raw.poll_ms.unwrap_or(DEFAULT_POLL_MS).clamp(50, 600_000)),
        oracles: raw.oracle,
        lane_dir: raw.lane_dir,
        metered_eval_usd,
        controller_run_dir: raw.controller_run_dir,
        improver,
    })
}

/// The improver's provider: `improver` names one of `model_providers`, allowed the `improver` role. Every
/// `key_file` must be an absolute path. Without `improver` there is none, whatever `model_providers` holds.
fn improver_of(
    providers: Option<&toml::Table>,
    improver: Option<&str>,
) -> Result<Option<kordlet_exec::apiloop::transport::ApiProvider>, String> {
    use kordlet_exec::apiloop::transport::ApiProviders;
    let section = providers
        .map(|t| serde_json::to_value(t).map_err(|_| "model_providers cannot be read".to_string()))
        .transpose()?;
    let providers = ApiProviders::from_section(section.as_ref())?;
    if let Some(p) = providers
        .providers
        .values()
        .find(|p| p.key_file.as_deref().is_some_and(|k| !k.is_absolute()))
    {
        return Err(format!("model_providers.{}.key_file must be an absolute path", p.id));
    }
    let Some(id) = improver else {
        return Ok(None);
    };
    providers.for_role(id, kordlet_exec::registry::Role::Improver)?;
    let provider = providers.get(id).cloned();
    // A metered provider's spend is charged to the account the owner names, never one found by the provider's id.
    if let Some(p) = &provider
        && p.cost_basis == kordlet_exec::registry::CostBasis::Metered
        && p.account.is_none()
    {
        return Err(format!(
            "model_providers.{id}.account must name the controller account a metered improver is charged to"
        ));
    }
    Ok(provider)
}

/// The improver's model of a configuration: [`crate::improver::HttpImprover`] over its provider, on a runtime of
/// its own (the serving loop is synchronous), or `None` when the configuration names no improver. The custody and
/// learning-mode gates ([`Observer::learning_mode`]) still decide whether it ever runs.
pub fn improver_model(
    config: &EvalConfig,
    grant: &LiveGrant,
) -> Result<Option<Arc<dyn crate::improver::ImproverModel>>, String> {
    let Some(provider) = config.improver.clone() else {
        return Ok(None);
    };
    let model = kordlet_exec::apiloop::transport::HttpModel::new(provider, grant.clone(), None)?;
    Ok(Some(Arc::new(crate::improver::HttpImprover::new(model))))
}

/// Whether the worker's user could read a path, from its owner and mode: a probe that needs no second process.
pub struct OwnershipProbe {
    pub worker_uid: Option<u32>,
}

impl ReadProbe for OwnershipProbe {
    fn worker_can_read(&self, path: &Path) -> Option<bool> {
        let worker = self.worker_uid?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            // Root reads everything: a worker running as root is never kept out by permissions.
            if worker == 0 {
                return Some(true);
            }
            let file = std::fs::metadata(path).ok()?;
            let dir = std::fs::metadata(path.parent()?).ok()?;
            let readable = |m: &std::fs::Metadata, bits_owner: u32, bits_other: u32| {
                if m.uid() == worker {
                    m.mode() & bits_owner != 0
                } else {
                    // Group membership is not resolved here: group bits count as readable, failing toward
                    // sandbox_only.
                    m.mode() & (bits_other | (bits_other << 3)) != 0
                }
            };
            Some(readable(&dir, 0o100, 0o001) && readable(&file, 0o400, 0o004))
        }
        #[cfg(not(unix))]
        {
            let _ = (worker, path);
            None
        }
    }
}

/// Prepares the eval directory and opens the store; answers it with the status the role reports.
pub fn open(config: &EvalConfig) -> Result<(EvalStore, Value), String> {
    crate::isolation::prepare(&config.eval_dir).map_err(|e| e.to_string())?;
    let level = attest(
        &config.eval_dir,
        &OwnershipProbe {
            worker_uid: config.worker_uid,
        },
    );
    let store = EvalStore::open(&config.eval_dir, config.custody, level).map_err(|e| e.to_string())?;
    let status = serde_json::json!({
        "isolation": level.as_str(),
        "custody": config.custody.as_str(),
        "gate_material": store.hidden().is_some(),
        "learning_modes": if config.custody == Custody::Isolated && level == IsolationLevel::OsUser {
            "off observe shadow auto"
        } else {
            "off observe"
        },
    });
    Ok((store, status))
}

/// Prepares the eval directory and store; answers the status the role reports.
pub fn prepare(config: &EvalConfig) -> Result<Value, String> {
    open(config).map(|(_, status)| status)
}

// ---- The journal source. ----

/// One journal row as the role reads it, before the view redacts it.
#[derive(Debug, Clone, PartialEq)]
pub struct JournalRow {
    pub seq: i64,
    pub ts_us: i64,
    pub kind: String,
    pub stream: String,
    /// The fixed label of what journaled the event (`v1-import` for imported history); never free text.
    pub cause: Option<String>,
    pub payload: Value,
}

/// Where the role reads the journal from. `Send`, so an improver session's yield probe can read it between turns.
pub trait JournalSource: Send {
    /// Rows after `seq`, oldest first, at most `limit`.
    fn after(&mut self, seq: i64, limit: usize) -> Result<Vec<JournalRow>, String>;
}

/// The controller's journal file, opened read-only: each read is one short read transaction.
pub struct JournalFile {
    path: PathBuf,
}

impl JournalFile {
    /// The journal in `dir`; it must exist.
    pub fn open(dir: &Path) -> Result<JournalFile, String> {
        let path = dir.join(kordlet_journal::db::JOURNAL_FILE);
        if !path.is_file() {
            return Err(format!("no journal at {}", path.display()));
        }
        Ok(JournalFile { path })
    }
}

impl JournalSource for JournalFile {
    fn after(&mut self, seq: i64, limit: usize) -> Result<Vec<JournalRow>, String> {
        let conn = kordlet_journal::db::open(
            &self.path,
            kordlet_journal::db::Mode::ReadOnly,
            kordlet_journal::db::Pragmas::default(),
        )
        .map_err(|e| e.to_string())?;
        let rows = kordlet_journal::events::after(&conn, seq, limit).map_err(|e| e.to_string())?;
        Ok(rows
            .into_iter()
            .map(|e| JournalRow {
                seq: e.seq,
                ts_us: e.ts.0,
                kind: e.kind,
                stream: e.stream,
                cause: e.cause,
                payload: e.payload,
            })
            .collect())
    }
}

// ---- Folding the view. ----

#[derive(Debug, Default)]
struct Folded {
    runs: BTreeMap<String, Map<String, Value>>,
    steps: BTreeMap<String, Map<String, Value>>,
    steps_of: BTreeMap<String, BTreeSet<String>>,
    /// The account ledger's documents (`account`), for the eval budget.
    accounts: BTreeMap<String, Map<String, Value>>,
    imported: BTreeSet<String>,
    touches: BTreeMap<String, Vec<String>>,
    last_ts: BTreeMap<String, i64>,
    /// Per run, the first journal sequence folded for it: where a restart must resume to rebuild it.
    first_seq: BTreeMap<String, i64>,
    /// Per run, the journal time of its latest run or step event.
    quiet_since: BTreeMap<String, i64>,
    modes: BTreeMap<String, Mode>,
    modes_dirty: BTreeSet<String>,
    dirty: BTreeSet<String>,
}

impl Folded {
    fn touch(&mut self, run: &str, seq: i64, ts_us: i64) {
        self.first_seq.entry(run.to_string()).or_insert(seq);
        self.quiet_since.insert(run.to_string(), ts_us);
        self.dirty.insert(run.to_string());
    }

    /// Forgets everything folded for a run.
    fn drop_run(&mut self, run: &str) {
        self.runs.remove(run);
        for step in self.steps_of.remove(run).unwrap_or_default() {
            self.steps.remove(&step);
        }
        self.imported.remove(run);
        self.touches.remove(run);
        self.last_ts.remove(run);
        self.first_seq.remove(run);
        self.quiet_since.remove(run);
        self.dirty.remove(run);
    }

    /// The sequence a restart resumes after: just before the first event of any run still held (only runs whose
    /// run document was seen; a step of a run never seen holds nothing).
    fn resume_after(&self, cursor: i64) -> i64 {
        self.runs
            .keys()
            .filter_map(|r| self.first_seq.get(r))
            .map(|s| s - 1)
            .min()
            .map_or(cursor, |s| s.min(cursor))
    }

    fn fold(&mut self, view: &crate::views::EventView, seq: i64, ts_us: i64, cause: Option<&str>) {
        let p = &view.payload;
        if let Some(entity) = view.kind.strip_suffix(kordlet_types::events::fields::SUFFIX) {
            let Some(id) = p.get("id").and_then(Value::as_str) else {
                return;
            };
            let set = p.get("set").and_then(Value::as_object).cloned().unwrap_or_default();
            let unset: Vec<&str> = p
                .get("unset")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let apply = |doc: &mut Map<String, Value>| {
                for (k, v) in &set {
                    doc.insert(k.clone(), v.clone());
                }
                for k in &unset {
                    doc.remove(*k);
                }
            };
            match entity {
                "run" => {
                    if !self.runs.contains_key(id) && cause == Some(IMPORT_CAUSE) {
                        self.imported.insert(id.to_string());
                    }
                    apply(self.runs.entry(id.to_string()).or_default());
                    self.last_ts.insert(id.to_string(), ts_us);
                    self.touch(id, seq, ts_us);
                }
                "step" => {
                    let doc = self.steps.entry(id.to_string()).or_default();
                    apply(doc);
                    if let Some(run) = doc.get("run_id").and_then(Value::as_str).map(str::to_string) {
                        self.steps_of.entry(run.clone()).or_default().insert(id.to_string());
                        self.touch(&run, seq, ts_us);
                    }
                }
                "account" => apply(self.accounts.entry(id.to_string()).or_default()),
                _ => {}
            }
            return;
        }
        match view.kind.as_str() {
            "run.retry_requested" | "run.repair_requested" => {
                if let Some(run) = p.get("run_id").and_then(Value::as_str) {
                    let touch = view.kind.trim_start_matches("run.").trim_end_matches("_requested");
                    self.touches.entry(run.to_string()).or_default().push(touch.to_string());
                    self.touch(run, seq, ts_us);
                }
            }
            "eval.mode_set" => {
                let scope = p.get("scope").and_then(Value::as_str);
                let mode = p.get("mode").and_then(Value::as_str).and_then(Mode::parse);
                if let (Some(scope), Some(mode)) = (scope, mode) {
                    self.modes.insert(scope.to_string(), mode);
                    self.modes_dirty.insert(scope.to_string());
                }
            }
            _ => {}
        }
    }

    /// The routed steps of a folded run, for the routing replay (`crate::decision::ope::routed_entry`).
    fn routed_entries(&self, run: &str, fallback_us: i64) -> Vec<crate::decision::ope::RoutedEntry> {
        let touches = self.touches.get(run).map_or(0, Vec::len);
        self.steps_of
            .get(run)
            .into_iter()
            .flatten()
            .filter_map(|id| crate::decision::ope::routed_entry(id, self.steps.get(id)?, touches, fallback_us))
            .collect()
    }

    fn record(&self, run: &str) -> Option<CardRecord> {
        let doc = self.runs.get(run)?;
        if !doc.get("status").and_then(Value::as_str).is_some_and(is_terminal) {
            return None;
        }
        let steps: Vec<(String, Map<String, Value>)> = self
            .steps_of
            .get(run)
            .into_iter()
            .flatten()
            .filter_map(|id| Some((id.clone(), self.steps.get(id)?.clone())))
            .collect();
        card_record(
            run,
            doc,
            &steps,
            self.imported.contains(run),
            self.touches.get(run).cloned().unwrap_or_default(),
            self.last_ts.get(run).copied().unwrap_or(0),
        )
    }
}

/// What the journal says about `account` now, for an eval session under `budget`: whether a production step waits
/// for it (the step documents folded so far with the step changes in the journal rows after `cursor`, read through
/// the redacted view and not folded: the next pass folds them) and the newest utilization reading of the budget's
/// window (none once the window has reset). A journal that cannot be read cannot show the account free, so a
/// production step then waits.
fn production_probe<'a>(
    source: &'a mut dyn JournalSource,
    cursor: i64,
    account: &Value,
    budget: &crate::budget::Budget,
    steps: &BTreeMap<String, Map<String, Value>>,
) -> impl FnMut() -> crate::budget::Probe + Send + 'a {
    let account = account.clone();
    let id = budget.account.clone();
    let window = budget.window.clone();
    let reset_at = budget.reset_at;
    let steps = steps.clone();
    move || {
        let Ok(rows) = source.after(cursor, BATCH) else {
            return crate::budget::Probe::waits(true);
        };
        let mut docs = steps.clone();
        let mut acct = account.as_object().cloned().unwrap_or_default();
        let apply = |doc: &mut Map<String, Value>, p: &Value| {
            for (k, v) in p.get("set").and_then(Value::as_object).into_iter().flatten() {
                doc.insert(k.clone(), v.clone());
            }
            for k in p.get("unset").and_then(Value::as_array).into_iter().flatten() {
                if let Some(k) = k.as_str() {
                    doc.remove(k);
                }
            }
        };
        for row in rows {
            for view in crate::views::events(&[(row.seq, row.kind, row.stream, row.payload)]) {
                let family = view.kind.strip_suffix(kordlet_types::events::fields::SUFFIX);
                let p = &view.payload;
                let Some(doc_id) = p.get("id").and_then(Value::as_str) else {
                    continue;
                };
                match family {
                    Some("step") => apply(docs.entry(doc_id.to_string()).or_default(), p),
                    Some("account") if doc_id == id => apply(&mut acct, p),
                    _ => {}
                }
            }
        }
        let window_pct = window.as_deref().and_then(|name| {
            let w = kordlet_domain::sched::quota::Window::of(&Value::Object(acct), name);
            w.utilization_pct.filter(|_| w.reset_at == reset_at)
        });
        crate::budget::Probe {
            production_waits: docs
                .into_values()
                .any(|d| crate::budget::production_waits(&account, &Value::Object(d))),
            window_pct,
        }
    }
}

// ---- The observer. ----

const DAY_US: i64 = 86_400_000_000;
/// Rows read per journal read.
const BATCH: usize = 1_000;
/// Reads per pass at most, so a stop request is seen between passes even on a long history.
const READS_PER_PASS: usize = 50;
/// The window the case rate is measured over, at most.
const RATE_DAYS: i64 = 90;

/// What one pass did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PassReport {
    pub events: usize,
    pub cards: usize,
    pub cases: usize,
    pub caught_up: bool,
}

/// The observing half of the role: folds the journal view into the corpus and the per-scope observations.
pub struct Observer {
    store: EvalStore,
    custody: Custody,
    folded: Folded,
    cards: BTreeMap<String, (CardRecord, Split)>,
    cursor: i64,
    /// The verifier lane that measures pending oracles; without one they stay pending.
    lane: Option<Box<dyn OracleLane + Send>>,
    /// Failed oracle runs per card, and the last reason: unscored, retried up to [`MAX_ORACLE_ATTEMPTS`] times.
    unscored: BTreeMap<String, (u32, String)>,
    /// Cards whose oracle the lane could not measure at all (no fresh canary pass), and why: not an attempt; they
    /// are measured once the lane is ready again.
    waiting: BTreeMap<String, String>,
    /// When every scope was last observed (rates move with time even when no case changed).
    observed_all_us: Option<i64>,
    /// The improver's model; without one an improver step in `shadow` or `auto` is skipped and counted.
    improver: Option<Arc<dyn crate::improver::ImproverModel>>,
    /// Dollars an improver session may spend on a metered account; zero unless the owner raised it.
    metered_eval_usd: f64,
    /// Per account, what improver sessions spent in its current window (`crate::budget::WindowSpend`).
    eval_spent: std::sync::Mutex<BTreeMap<String, crate::budget::WindowSpend>>,
    /// The controller's eval endpoint; without it no kit command is journaled and no canary is driven.
    kits: Option<Box<dyn crate::kit_channel::KitChannel>>,
    /// Per scope, the live cards that finished since the canary last counted them (at most [`FINISHED_QUEUE`]).
    finished: BTreeMap<String, Vec<crate::canary::Finished>>,
    /// The held cards already queued for the canary (a gate card is held for its whole gate window), by run, with
    /// the outcome each was queued with: a card that finishes again with another outcome is queued again and
    /// replaces its first one. Kept in `eval.db` ([`QUEUED_FACT`]), so a restart does not queue them twice.
    canary_queued: BTreeMap<String, Value>,
}

/// A scope's last power test reported to the controller (`{points, volume, passes, at_us}`).
pub const POWER_REPORTED_FACT: &str = "loop:power_reported:";
/// How often an unchanged verdict of the power test is reported again when its numbers moved.
pub const POWER_REPORT_EVERY_US: i64 = 3_600 * 1_000_000;

/// The runs the role queued for the canary while it still holds them, with the outcome each was queued with.
pub const QUEUED_FACT: &str = "loop:canary_queued";

fn load_queued(store: &EvalStore) -> BTreeMap<String, Value> {
    store
        .meta(QUEUED_FACT)
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save_queued(store: &EvalStore, queued: &BTreeMap<String, Value>) {
    if let Err(e) = store.record_fact(QUEUED_FACT, &json!(queued).to_string()) {
        eprintln!("kordlet eval: the cards queued for the canary could not be kept: {e}");
    }
}

/// Where a scope's finished cards wait for its canary in `eval.db`, so a restart keeps them.
const FINISHED_FACT: &str = "loop:finished:";

/// The finished cards that waited for their canary when the role stopped.
fn load_finished(store: &EvalStore) -> BTreeMap<String, Vec<crate::canary::Finished>> {
    let mut out = BTreeMap::new();
    for (key, value) in store.facts(FINISHED_FACT) {
        let Some(scope) = key.strip_prefix(FINISHED_FACT) else {
            continue;
        };
        let Ok(rows) = serde_json::from_str::<Vec<Value>>(&value) else {
            continue;
        };
        let cards: Vec<crate::canary::Finished> = rows
            .iter()
            .filter_map(|r| {
                Some(crate::canary::Finished {
                    card_id: r.get("card_id")?.as_str()?.to_string(),
                    started_us: r.get("started_us")?.as_i64()?,
                    outcome: serde_json::from_value(r.get("outcome")?.clone()).ok()?,
                })
            })
            .collect();
        if !cards.is_empty() {
            out.insert(scope.to_string(), cards);
        }
    }
    out
}

/// Keeps a scope's waiting cards (none: the canary counted them). A failed write is not fatal: the cards are still
/// held in memory, and only a restart before the next write would lose them.
fn save_finished(store: &EvalStore, scope: &str, cards: Option<&[crate::canary::Finished]>) {
    let rows: Vec<Value> = cards
        .unwrap_or_default()
        .iter()
        .map(|f| json!({"card_id": f.card_id, "started_us": f.started_us, "outcome": f.outcome}))
        .collect();
    if let Err(e) = store.record_fact(&format!("{FINISHED_FACT}{scope}"), &Value::Array(rows).to_string()) {
        eprintln!("kordlet eval: the finished cards of {scope} could not be kept: {e}");
    }
}

/// Where a scope's rollout is kept in `eval.db` (`crate::canary`).
const ROLLOUT_FACT: &str = "loop:rollout:";

/// A scope's last gate decision (`{"candidate", "verdict", "reasons", "quarantine", "champion", "at_us"}`, and
/// `offered_us` with `outcome` once a canary pass offered it), written by [`record_gate_decision`].
pub const GATE_FACT: &str = "loop:gate:";
/// The candidates of a scope whose gate decision a canary pass offered, newest last: never armed again.
pub const GATE_OFFERED_FACT: &str = "loop:gate_offered:";
/// How many offered candidates a scope remembers.
const GATE_OFFERED_KEPT: usize = 500;
/// The oldest a gate decision may be when a canary pass offers it.
pub const GATE_MAX_AGE_US: i64 = 24 * 3_600 * 1_000_000;

/// A gate decision waiting for the canary pass.
#[derive(Debug, Clone, PartialEq)]
struct PendingGate {
    candidate: String,
    decision: crate::gate::GateDecision,
    /// The champion the candidate was gated against (`None`: the less specific layers).
    champion: Option<String>,
    at_us: i64,
}

fn offered_candidates(store: &EvalStore, scope: &str) -> Vec<String> {
    store
        .meta(&format!("{GATE_OFFERED_FACT}{scope}"))
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

/// Records the gate's decision on `candidate` for `scope`, gated against `champion` (the scope's champion when the
/// replays ran; `None` for the less specific layers). The next canary pass offers it once ([`Observer::pass`]),
/// and only while that champion is still the scope's and the decision is at most [`GATE_MAX_AGE_US`] old. A newer
/// decision replaces one not offered yet. Answers `false`, recording nothing, for a candidate a canary pass was
/// offered before: a decision is never armed twice.
pub fn record_gate_decision(
    store: &EvalStore,
    scope: &str,
    candidate: &str,
    decision: &crate::gate::GateDecision,
    champion: Option<&str>,
    now_us: i64,
) -> Result<bool, String> {
    use crate::gate::GateDecision;
    if offered_candidates(store, scope).iter().any(|c| c == candidate) {
        return Ok(false);
    }
    let (verdict, reasons, quarantine) = match decision {
        GateDecision::Pass { reasons } => ("pass", reasons, false),
        GateDecision::Fail { reasons, quarantine } => ("fail", reasons, *quarantine),
        GateDecision::Inconclusive { reasons } => ("inconclusive", reasons, false),
    };
    let fact = json!({"candidate": candidate, "verdict": verdict, "reasons": reasons, "quarantine": quarantine,
        "champion": champion, "at_us": now_us});
    store
        .record_fact(&format!("{GATE_FACT}{scope}"), &fact.to_string())
        .map_err(|e| e.to_string())?;
    Ok(true)
}

/// A scope's gate decision that no canary pass offered yet.
fn pending_gate(store: &EvalStore, scope: &str) -> Option<PendingGate> {
    use crate::gate::GateDecision;
    let fact: Value = serde_json::from_str(&store.meta(&format!("{GATE_FACT}{scope}"))?).ok()?;
    if fact.get("offered_us").is_some() {
        return None;
    }
    let candidate = fact.get("candidate")?.as_str()?.to_string();
    let reasons: Vec<String> = fact
        .get("reasons")
        .and_then(Value::as_array)
        .map(|r| r.iter().filter_map(|t| t.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let decision = match fact.get("verdict")?.as_str()? {
        "pass" => GateDecision::Pass { reasons },
        "fail" => GateDecision::Fail {
            reasons,
            quarantine: fact.get("quarantine").and_then(Value::as_bool).unwrap_or(false),
        },
        _ => GateDecision::Inconclusive { reasons },
    };
    Some(PendingGate {
        candidate,
        decision,
        champion: fact.get("champion").and_then(Value::as_str).map(str::to_string),
        at_us: fact.get("at_us")?.as_i64()?,
    })
}

/// Marks a scope's gate decision offered, with what came of it, and remembers its candidate as offered.
fn gate_offered(store: &EvalStore, scope: &str, outcome: &str, now_us: i64) -> Result<(), String> {
    let key = format!("{GATE_FACT}{scope}");
    let mut fact: Value = store
        .meta(&key)
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| json!({}));
    let candidate = fact.get("candidate").and_then(Value::as_str).map(str::to_string);
    if let Some(o) = fact.as_object_mut() {
        o.insert("offered_us".into(), json!(now_us));
        o.insert("outcome".into(), json!(outcome));
    }
    store.record_fact(&key, &fact.to_string()).map_err(|e| e.to_string())?;
    if let Some(candidate) = candidate {
        let mut offered = offered_candidates(store, scope);
        if !offered.contains(&candidate) {
            offered.push(candidate);
        }
        if offered.len() > GATE_OFFERED_KEPT {
            offered.drain(..offered.len() - GATE_OFFERED_KEPT);
        }
        store
            .record_fact(&format!("{GATE_OFFERED_FACT}{scope}"), &json!(offered).to_string())
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Whether the scope's kit document shows `candidate` rolled back before: a pointer move away from it for that
/// reason, or a rollout of it that ended rolled back.
fn rolled_back_before(doc: Option<&Value>, candidate: &str) -> bool {
    let entries = |list: &str| {
        doc.and_then(|d| d.get(list))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    entries("history").iter().any(|h| {
        h.get("reason").and_then(Value::as_str) == Some("rolled_back")
            && h.get("previous").and_then(Value::as_str) == Some(candidate)
    }) || entries("canary_history").iter().any(|c| {
        c.get("phase").and_then(Value::as_str) == Some("rolled_back")
            && c.get("candidate").and_then(Value::as_str) == Some(candidate)
    })
}

/// A scope's kit histories ([`KitHistories`]): the outcomes of its finished cards, by the kit that served each.
pub const HISTORY_FACT: &str = "loop:history:";
/// How many cards one kit's history keeps.
pub const HISTORY_KEPT: usize = 200;
/// How many kits a scope keeps a history for; the least recently served goes first.
pub const HISTORY_KITS: usize = 8;

/// One kit's history in a scope: its finished cards' outcomes by card, oldest first.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct KitHistory {
    /// The kit that served the cards (`None`: the less specific layers).
    pub kit: Option<String>,
    pub cards: Vec<(String, crate::monitor::CardOutcome)>,
}

/// A scope's histories, one per kit that served its cards, the most recently served last. The monitors' baseline
/// at a promotion is the champion's ([`KitHistories::of`]): a canary's candidate cards go to the candidate's, its
/// other cards to the baseline's, so a rollback finds the earlier champion's history whole, and a card that a rolled
/// back candidate served never counts as the champion's.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct KitHistories {
    pub kits: Vec<KitHistory>,
}

impl KitHistories {
    /// The scope's histories in `eval.db` (none when unreadable).
    pub fn load(store: &EvalStore, scope: &str) -> KitHistories {
        store
            .meta(&format!("{HISTORY_FACT}{scope}"))
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    fn save(&self, store: &EvalStore, scope: &str) {
        let text = serde_json::to_string(self).unwrap_or_default();
        if let Err(e) = store.record_fact(&format!("{HISTORY_FACT}{scope}"), &text) {
            eprintln!("kordlet eval: the kit histories of {scope} could not be kept: {e}");
        }
    }

    /// Adds finished cards, each to the history of the kit that served it: the controller's own choice from the
    /// scope's kit document as of the card's start. A card already there is replaced, not added again.
    pub fn add(&mut self, scope: &str, doc: Option<&Value>, cards: &[crate::canary::Finished]) {
        use kordlet_domain::command::kit::{canary_at, champion_at, choose};
        for f in cards {
            let kit = doc.and_then(|d| {
                choose(
                    scope,
                    &f.card_id,
                    champion_at(d, f.started_us).as_deref(),
                    canary_at(d, f.started_us).as_ref(),
                )
            });
            for h in &mut self.kits {
                h.cards.retain(|(id, _)| id != &f.card_id);
            }
            let slot = match self.kits.iter().position(|h| h.kit == kit) {
                Some(i) => self.kits.remove(i),
                None => KitHistory { kit, cards: Vec::new() },
            };
            self.kits.push(slot);
            let last = self.kits.len() - 1;
            let cards = &mut self.kits[last].cards;
            cards.push((f.card_id.clone(), f.outcome));
            if cards.len() > HISTORY_KEPT {
                cards.drain(..cards.len() - HISTORY_KEPT);
            }
        }
        self.kits.retain(|h| !h.cards.is_empty());
        if self.kits.len() > HISTORY_KITS {
            self.kits.drain(..self.kits.len() - HISTORY_KITS);
        }
    }

    /// The outcomes of the cards `kit` served, oldest first.
    pub fn of(&self, kit: Option<&str>) -> Vec<crate::monitor::CardOutcome> {
        self.kits
            .iter()
            .find(|h| h.kit.as_deref() == kit)
            .map(|h| h.cards.iter().map(|(_, o)| *o).collect())
            .unwrap_or_default()
    }
}

/// The monitors an open rollout of `scope` runs without: `time_to_done` when its baseline had no time to done (it
/// is saved without a slow threshold), so the Learning view can say so.
pub fn disarmed(store: &EvalStore, scope: &str) -> Option<Vec<&'static str>> {
    let rollout: Value = serde_json::from_str(&store.meta(&format!("{ROLLOUT_FACT}{scope}"))?).ok()?;
    let open = matches!(
        rollout.get("phase").and_then(Value::as_str),
        Some("Canary" | "Probation")
    );
    let blind = rollout
        .get("monitors")
        .and_then(|m| m.get("baseline"))
        .and_then(|b| b.get("slow_s"))
        .is_some_and(Value::is_null);
    (open && blind).then(|| vec![crate::monitor::TIME_TO_DONE])
}

/// How far ahead of the role's clock a gate decision may be dated before it counts as wrongly dated.
pub const GATE_CLOCK_SKEW_US: i64 = 5 * 60 * 1_000_000;

/// The most finished cards held per scope for the canary while its channel is down; the oldest go first.
pub const FINISHED_QUEUE: usize = 1_000;

/// Oracle runs of one card that may fail before the role stops retrying it (it stays pending, unscored, and held:
/// a restart measures it again). A lane that could not measure at all does not count.
pub const MAX_ORACLE_ATTEMPTS: u32 = 3;
/// How long a finished card must be quiet in the journal before the role retires it from memory.
pub const QUIET_US: i64 = 10 * 60 * 1_000_000;
/// How often every scope is observed again although none of its cases changed.
pub const OBSERVE_ALL_US: i64 = 3_600 * 1_000_000;

/// A scope's routed steps for the routing replay, by step (`crate::decision::ope::RoutedEntry`).
pub const ROUTING_LOG_FACT: &str = "loop:routing_log:";
/// A scope's last routing replay (`crate::decision::ope::replay_fact`), where the Learning API reads it.
pub const ROUTING_REPLAY_FACT: &str = "loop:routing_replay:";

/// A stored replay log; an unreadable one is empty (it is rebuilt from the cards the role still sees).
fn routing_log(text: Option<&str>) -> BTreeMap<String, crate::decision::ope::RoutedEntry> {
    text.and_then(|t| serde_json::from_str(t).ok()).unwrap_or_default()
}

impl Observer {
    /// An observer that resumes where the last one left off: from just before the first event of any card it
    /// still held (`loop:resume_seq`), with the modes the journal set (`loop:mode:<scope>`).
    pub fn new(store: EvalStore, custody: Custody) -> Observer {
        let cursor = store
            .meta("loop:resume_seq")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0)
            .max(0);
        let finished = load_finished(&store);
        let canary_queued = load_queued(&store);
        let mut folded = Folded::default();
        for (key, value) in store.facts("loop:mode:") {
            if let (Some(scope), Some(mode)) = (key.strip_prefix("loop:mode:"), Mode::parse(&value)) {
                folded.modes.insert(scope.to_string(), mode);
            }
        }
        Observer {
            store,
            custody,
            folded,
            cards: BTreeMap::new(),
            cursor,
            lane: None,
            unscored: BTreeMap::new(),
            waiting: BTreeMap::new(),
            observed_all_us: None,
            improver: None,
            metered_eval_usd: 0.0,
            eval_spent: Default::default(),
            kits: None,
            finished,
            canary_queued,
        }
    }

    /// The observer with the controller's eval endpoint: in a scope in `auto` it drives the canary, the monitors
    /// and the sealed audit (`crate::canary::drive`), and in any mode it rolls back an open rollout once the scope
    /// leaves `auto`.
    pub fn with_kit_channel(mut self, kits: Box<dyn crate::kit_channel::KitChannel>) -> Observer {
        self.kits = Some(kits);
        self
    }

    /// The observer with the owner's allowance for metered improver spend (`metered_eval_usd`; zero by default).
    pub fn with_metered_eval_usd(mut self, usd: f64) -> Observer {
        self.metered_eval_usd = if usd.is_finite() { usd.max(0.0) } else { 0.0 };
        self
    }

    /// The account an improver session on `provider` may spend now (`crate::budget::pick`), from the account and
    /// step documents folded so far, less what earlier sessions spent in the same window that its reading does not
    /// show yet (`crate::budget::Budget::less_unreflected`).
    fn eval_budget(
        &self,
        charged: &crate::improver::ModelAccount,
        now_us: i64,
    ) -> Result<(crate::budget::Budget, Value), String> {
        use crate::improver::ModelAccount;
        let accounts: Vec<Value> = self.folded.accounts.values().cloned().map(Value::Object).collect();
        let steps: Vec<Value> = self.folded.steps.values().cloned().map(Value::Object).collect();
        let steps: Vec<&Value> = steps.iter().collect();
        let now_s = now_us.div_euclid(1_000_000);
        let budget = match charged {
            ModelAccount::Provider(provider) => {
                crate::budget::pick(&accounts, &steps, provider, now_s, self.metered_eval_usd)?
            }
            ModelAccount::Named(account) if account.is_empty() => {
                return Err("the improver's metered provider names no controller account".into());
            }
            ModelAccount::Named(account) => {
                crate::budget::pick_account(&accounts, &steps, account, now_s, self.metered_eval_usd)?
            }
            ModelAccount::Local => return Err("a local model has no account to budget".into()),
        };
        let budget = {
            let spent = self
                .eval_spent
                .lock()
                .map_err(|_| "the eval spend ledger is unreadable".to_string())?;
            let earlier = spent.get(&budget.account).cloned();
            budget.less_unreflected(earlier.as_ref())
        };
        if !budget.metered() && budget.pct <= 0.0 {
            return Err(format!(
                "earlier eval sessions spent the surplus of {} in this window",
                budget.account
            ));
        }
        let account = accounts
            .into_iter()
            .find(|a| a.get("id").and_then(Value::as_str) == Some(budget.account.as_str()))
            .unwrap_or(Value::Null);
        Ok((budget, account))
    }

    /// The observer with a model for the improver (`crate::improver`), which then runs in scopes in `shadow` or
    /// `auto` on a custody-isolated host.
    pub fn with_improver_model(mut self, model: Arc<dyn crate::improver::ImproverModel>) -> Observer {
        self.improver = Some(model);
        self
    }

    /// The learning mode the improver may act in for a scope: `shadow` or `auto` as the journal set it, when the
    /// host's custody isolation allows it (and, for `auto`, the power test passes); otherwise `observe` or `off`.
    pub fn learning_mode(&self, scope: &str) -> Mode {
        match self.folded.modes.get(scope).copied() {
            Some(Mode::Off) => Mode::Off,
            Some(m @ (Mode::Shadow | Mode::Auto))
                if self.custody == Custody::Isolated
                    && self.store.hidden().is_some()
                    && (m == Mode::Shadow
                        || crate::modes::PowerEvidence::from_store(&self.store, scope).is_some_and(|p| p.passes())) =>
            {
                m
            }
            _ => Mode::Observe,
        }
    }

    /// One improver step for a scope when its learning mode allows one and the last attempt is
    /// [`crate::improver::IMPROVE_EVERY_US`] old: answers whether it was skipped for want of a model. What it did
    /// is kept as the loop fact `loop:improver:<scope>` (the last attempt, and sessions, proposals, skips and
    /// errors, cumulative).
    ///
    /// A session spends surplus only (`crate::budget`): it starts on the account of the model's provider with the
    /// most surplus that no production step waits for, and yields that account the moment one does, read from the
    /// journal rows that arrive between its turns. It runs under that account's budget (`crate::budget::Budgeted`):
    /// it ends once its spend reaches the surplus share, or on a metered account the owner's `metered_eval_usd`, and
    /// is counted (`budget_stops`) and tried again after the interval; `budget` holds the last session's budget and
    /// spend. Without such an account the step waits (`last` says why) and is tried again when the scope is next
    /// observed; a yielded session is counted (`yielded`) and tried again the same way.
    fn improve_scope(&self, scope: &str, now_us: i64, source: &mut dyn JournalSource) -> Result<bool, String> {
        use crate::improver::{IMPROVE_EVERY_US, Run, improve, seed_for};
        let mode = self.learning_mode(scope);
        if !mode.needs_gate() {
            return Ok(false);
        }
        let key = format!("loop:improver:{scope}");
        let mut fact: Map<String, Value> = self
            .store
            .meta(&key)
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let last = fact.get("at_us").and_then(Value::as_i64);
        if last.is_some_and(|t| now_us.saturating_sub(t) < IMPROVE_EVERY_US) {
            return Ok(false);
        }
        let bump = |fact: &mut Map<String, Value>, k: &str| {
            let n = fact.get(k).and_then(Value::as_u64).unwrap_or(0) + 1;
            fact.insert(k.into(), n.into());
        };
        let keep = |fact: Map<String, Value>| {
            self.store
                .record_fact(&key, &Value::Object(fact).to_string())
                .map_err(|e| e.to_string())
        };
        let seed = seed_for(scope, now_us);
        let run = match self.improver.as_deref() {
            None => improve(&self.store, scope, mode, self.custody, None, seed, now_us),
            // A local model spends no metered allowance and no subscription window: no account, no budget to keep.
            Some(model) if model.account() == crate::improver::ModelAccount::Local => {
                fact.insert("account".into(), Value::Null);
                improve(&self.store, scope, mode, self.custody, Some(model), seed, now_us)
            }
            Some(model) => {
                let (budget, account) = match self.eval_budget(&model.account(), now_us) {
                    Ok(b) => b,
                    Err(why) => {
                        fact.insert("mode".into(), mode.as_str().into());
                        fact.insert("last".into(), format!("waiting: {why}").into());
                        keep(fact)?;
                        return Ok(false);
                    }
                };
                let budgeted = crate::budget::Budgeted::new(
                    model,
                    budget.clone(),
                    production_probe(source, self.cursor, &account, &budget, &self.folded.steps),
                );
                let run = improve(&self.store, scope, mode, self.custody, Some(&budgeted), seed, now_us);
                let (spent_pct, spent_usd) = budgeted.spent();
                if let Ok(mut ledger) = self.eval_spent.lock() {
                    let earlier = ledger.remove(&budget.account);
                    ledger.insert(
                        budget.account.clone(),
                        crate::budget::WindowSpend::add(earlier, &budget, spent_pct),
                    );
                }
                fact.insert("account".into(), budget.account.clone().into());
                fact.insert(
                    "budget".into(),
                    serde_json::json!({"pct": budget.pct, "usd": budget.metered_usd,
                        "spent_pct": spent_pct, "spent_usd": spent_usd}),
                );
                if budgeted.stopped() {
                    // The session ran out of budget: not tried again before the interval.
                    bump(&mut fact, "budget_stops");
                    fact.insert("at_us".into(), now_us.into());
                    fact.insert("mode".into(), mode.as_str().into());
                    fact.insert("last".into(), crate::budget::BUDGET_STOP.into());
                    keep(fact)?;
                    return Ok(false);
                }
                if budgeted.yielded() {
                    bump(&mut fact, "yielded");
                    fact.insert("mode".into(), mode.as_str().into());
                    fact.insert("last".into(), crate::budget::YIELDED.into());
                    keep(fact)?;
                    return Ok(false);
                }
                run
            }
        };
        // A failed step is recorded and tried again after the interval; it never stops the observing loop.
        let last = match &run {
            Err(e) => {
                bump(&mut fact, "errors");
                format!("error: {e}")
            }
            Ok(Run::NotAllowed) => "not_allowed".to_string(),
            Ok(Run::Idle(why)) => format!("idle: {why}"),
            Ok(Run::Skipped) => {
                bump(&mut fact, "skipped_no_model");
                "skipped: no model is configured".to_string()
            }
            Ok(Run::Ran { outcome, variant }) => {
                bump(&mut fact, "sessions");
                if variant.is_some() {
                    bump(&mut fact, "proposals");
                }
                format!("{:?}", outcome.ended)
            }
        };
        fact.insert("at_us".into(), now_us.into());
        fact.insert("mode".into(), mode.as_str().into());
        fact.insert("last".into(), last.into());
        keep(fact)?;
        Ok(run == Ok(Run::Skipped))
    }

    /// Whether a recorded card is final, so the role can forget it: not in the gate window (whose cards age into
    /// dev), quiet in the journal for [`QUIET_US`], and, with a lane, no replay case still pending on its oracle:
    /// such a card is held (also past the attempt cap), so a restart replays it from the journal and measures again.
    fn is_final(&self, run: &str, card: &CardRecord, split: Split, now_us: i64) -> bool {
        if split == Split::Gate {
            return false;
        }
        let quiet = self
            .folded
            .quiet_since
            .get(run)
            .is_none_or(|t| now_us.saturating_sub(*t) >= QUIET_US);
        let awaiting_lane = self.lane.is_some()
            && card.checks.is_empty()
            && build_cases(card)
                .iter()
                .any(|c| matches!(assess(c, card), CaseState::Pending(_)) && bundle(c, card).is_some());
        quiet && !awaiting_lane
    }

    /// The observer with a verifier lane: each pending replay case's oracle is measured against its accepted
    /// commit, moving the case to admitted, regression-only, `flaky` or refused.
    pub fn with_oracle_lane(mut self, lane: Box<dyn OracleLane + Send>) -> Observer {
        self.lane = Some(lane);
        self
    }

    /// Fills `card.checks` from the verifier lane when one of its replay cases awaits it; answers why the oracle
    /// is unscored when its run failed.
    fn measure(&mut self, card: &mut CardRecord) -> Option<String> {
        if !card.checks.is_empty() {
            return None;
        }
        let lane = self.lane.as_mut()?;
        if let Some((_, reason)) = self
            .unscored
            .get(&card.run_id)
            .filter(|(n, _)| *n >= MAX_ORACLE_ATTEMPTS)
        {
            return Some(reason.clone());
        }
        for case in build_cases(card) {
            if !matches!(assess(&case, card), CaseState::Pending(_)) {
                continue;
            }
            match measure_oracle(lane.as_mut(), &case, card) {
                Measured::Checks(checks) => {
                    card.checks = checks;
                    self.unscored.remove(&card.run_id);
                    self.waiting.remove(&card.run_id);
                    return None;
                }
                Measured::Unavailable(why) => {
                    // Not an oracle run: no attempt is counted, and the card is measured once the lane is ready.
                    let reason = format!("the verifier lane cannot measure yet ({why})");
                    self.waiting.insert(card.run_id.clone(), reason.clone());
                    return Some(reason);
                }
                Measured::Unscored(reason) => {
                    self.waiting.remove(&card.run_id);
                    let entry = self.unscored.entry(card.run_id.clone()).or_insert((0, String::new()));
                    entry.0 += 1;
                    entry.1 = reason.clone();
                    return Some(reason);
                }
                Measured::Nothing => {}
            }
        }
        None
    }

    pub fn store(&self) -> &EvalStore {
        &self.store
    }

    /// The mode the role runs a scope in, and the mode asked for when it is not served (with why).
    pub fn effective_mode(&self, scope: &str) -> (Mode, Option<String>) {
        match self.folded.modes.get(scope).copied() {
            None | Some(Mode::Observe) => (Mode::Observe, None),
            Some(Mode::Off) => (Mode::Off, None),
            Some(m) if self.custody != Custody::Isolated || self.store.hidden().is_none() => (
                Mode::Observe,
                Some(format!(
                    "{}: refused, custody isolation is {}",
                    m.as_str(),
                    self.custody.as_str()
                )),
            ),
            Some(Mode::Auto)
                if !crate::modes::PowerEvidence::from_store(&self.store, scope).is_some_and(|p| p.passes()) =>
            {
                (
                    Mode::Observe,
                    Some("auto: refused, the power test does not pass at this scope's volume".into()),
                )
            }
            Some(m) => (
                Mode::Observe,
                Some(format!("{}: not served by this release", m.as_str())),
            ),
        }
    }

    /// Reads the journal from where it left off, observes the cards that changed, re-splits as time moves and
    /// records the observations.
    pub fn pass(&mut self, source: &mut dyn JournalSource, now_us: i64) -> Result<PassReport, String> {
        let mut report = PassReport::default();
        for _ in 0..READS_PER_PASS {
            let rows = source.after(self.cursor, BATCH)?;
            let n = rows.len();
            for row in rows {
                self.cursor = row.seq;
                let view = crate::views::events(&[(row.seq, row.kind, row.stream, row.payload)]);
                if let Some(v) = view.first() {
                    self.folded.fold(v, row.seq, row.ts_us, row.cause.as_deref());
                }
            }
            report.events += n;
            if n < BATCH {
                report.caught_up = true;
                break;
            }
        }
        // A retired card is final: later events for it are dropped, never folded into a partial record.
        let mut dirty = BTreeSet::new();
        for run in std::mem::take(&mut self.folded.dirty) {
            if self.store.is_retired(&run) {
                self.folded.drop_run(&run);
                self.cards.remove(&run);
            } else {
                dirty.insert(run);
            }
        }
        let mut touched_scopes = BTreeSet::new();
        // A card whose oracle run failed is retried on later passes, up to the attempt cap; one the lane could not
        // measure at all, once the lane is ready again (asked once per pass, so a failed canary costs nothing more).
        let lane_ready = !self.waiting.is_empty() && self.lane.as_mut().is_some_and(|l| l.ready().is_ok());
        let retry: Vec<String> = self
            .cards
            .iter()
            .filter(|(run, (c, _))| {
                c.checks.is_empty()
                    && if self.waiting.contains_key(*run) {
                        lane_ready
                    } else {
                        self.unscored.get(*run).is_some_and(|(n, _)| *n < MAX_ORACLE_ATTEMPTS)
                    }
            })
            .map(|(run, _)| run.clone())
            .collect();
        let mut work: BTreeSet<String> = dirty;
        work.extend(retry);
        let mut routes: BTreeMap<String, Vec<crate::decision::ope::RoutedEntry>> = BTreeMap::new();
        for run in work {
            let Some(mut card) = self.folded.record(&run) else {
                continue;
            };
            let scope = scope_of(&card);
            if self.effective_mode(&scope).0 == Mode::Off {
                continue;
            }
            match self.cards.get(&run) {
                // Measured before: the measurements stay with the card.
                Some((known, _)) if card.checks.is_empty() && !known.checks.is_empty() => {
                    card.checks = known.checks.clone();
                }
                _ => {}
            }
            let unscored = self.measure(&mut card);
            let split = assign_split(&card.card_id, card.closed_us, now_us);
            report.cases += self.record_card(&card, split, now_us, unscored.as_deref())?;
            report.cards += 1;
            routes
                .entry(scope.clone())
                .or_default()
                .extend(self.folded.routed_entries(&run, card.closed_us));
            touched_scopes.insert(scope);
            self.cards.insert(run, (card, split));
        }
        self.log_routes(routes)?;
        // Splits move forward in time: a gate card ages into dev, and its cases (and oracle) move with it.
        let aged: Vec<String> = self
            .cards
            .iter()
            .filter(|(_, (c, s))| assign_split(&c.card_id, c.closed_us, now_us) != *s)
            .map(|(run, _)| run.clone())
            .collect();
        for run in aged {
            if let Some((card, _)) = self.cards.get(&run).cloned() {
                let split = assign_split(&card.card_id, card.closed_us, now_us);
                let unscored = self
                    .unscored
                    .get(&run)
                    .map(|(_, r)| r.clone())
                    .or_else(|| self.waiting.get(&run).cloned());
                self.record_card(&card, split, now_us, unscored.as_deref())?;
                touched_scopes.insert(scope_of(&card));
                self.cards.insert(run, (card, split));
            }
        }
        // A finished card reaches the canary once it is quiet, whatever its split: a gate card stays held for its
        // 28-day window, far past a canary's, and the monitors must count the candidate's cards while its rollout is
        // open.
        // A card is queued once per outcome: one that finishes again (reopened, retried) with another outcome is
        // queued again and replaces the first. A card with no quiet time recorded waits.
        let quiet: Vec<String> = self
            .cards
            .iter()
            .filter(|(run, (card, _))| {
                self.canary_queued.get(*run) != Some(&json!(crate::kit_channel::outcome_of(card)))
            })
            .filter(|(run, _)| {
                self.folded
                    .quiet_since
                    .get(*run)
                    .is_some_and(|t| now_us.saturating_sub(*t) >= QUIET_US)
            })
            .map(|(run, _)| run.clone())
            .collect();
        let queued_any = !quiet.is_empty();
        for run in quiet {
            if let Some((card, _)) = self.cards.get(&run).cloned() {
                self.queue_finished(&scope_of(&card), &card);
                self.canary_queued
                    .insert(run, json!(crate::kit_channel::outcome_of(&card)));
            }
        }
        // Final cards leave memory: a dev card's signals go into the mined totals once, and the card is retired.
        let mut retired_queued = false;
        let finals: Vec<String> = self
            .cards
            .iter()
            .filter(|(run, (c, s))| self.is_final(run, c, *s, now_us))
            .map(|(run, _)| run.clone())
            .collect();
        for run in finals {
            if let Some((card, split)) = self.cards.remove(&run) {
                let scope = scope_of(&card);
                // One transaction: a crash cannot leave the signals added without the card retired (a restart
                // would replay it and add them again), nor retired without them.
                let signals = if split == Split::Dev {
                    crate::mine::signals(&card)
                } else {
                    Vec::new()
                };
                self.store
                    .retire_with_signals(&run, &scope, &signals, now_us)
                    .map_err(|e| e.to_string())?;
                if self.canary_queued.remove(&run) != Some(json!(crate::kit_channel::outcome_of(&card))) {
                    self.queue_finished(&scope, &card);
                }
                retired_queued = true;
                self.folded.drop_run(&run);
                self.unscored.remove(&run);
                self.waiting.remove(&run);
                touched_scopes.insert(scope);
            }
        }
        if queued_any || retired_queued {
            save_queued(&self.store, &self.canary_queued);
        }
        // Only scopes whose cases changed are observed again, and every scope once an hour as rates move; a scope
        // whose mode the owner just changed is observed now, so the new mode (the improver in `shadow` or `auto`)
        // starts in this pass, not an hour later.
        let mut scopes = touched_scopes;
        scopes.extend(self.folded.modes_dirty.iter().cloned());
        let all_due = self
            .observed_all_us
            .is_none_or(|t| now_us.saturating_sub(t) >= OBSERVE_ALL_US);
        if all_due {
            scopes.extend(self.store.case_scopes().map_err(|e| e.to_string())?);
            self.observed_all_us = Some(now_us);
        }
        for scope in scopes {
            self.observe_scope(&scope, now_us, source)?;
        }
        if all_due {
            self.replay_routes(now_us)?;
        }
        self.report_power(now_us);
        self.drive_kits(now_us)?;
        for scope in std::mem::take(&mut self.folded.modes_dirty) {
            if let Some(mode) = self.folded.modes.get(&scope) {
                self.store
                    .record_fact(&format!("loop:mode:{scope}"), mode.as_str())
                    .map_err(|e| e.to_string())?;
            }
        }
        self.store
            .record_fact("loop:journal_seq", &self.cursor.to_string())
            .map_err(|e| e.to_string())?;
        self.store
            .record_fact("loop:resume_seq", &self.folded.resume_after(self.cursor).to_string())
            .map_err(|e| e.to_string())?;
        Ok(report)
    }

    /// Keeps the routed steps of the cards recorded this pass in their scope's replay log (`loop:routing_log:<scope>`,
    /// keyed by step, the newest `crate::decision::ope::LOG_LIMIT` kept), so the replay reads every routed decision
    /// of the journal after its card left memory and across restarts. Written only when it changed.
    fn log_routes(&self, routes: BTreeMap<String, Vec<crate::decision::ope::RoutedEntry>>) -> Result<(), String> {
        for (scope, entries) in routes {
            if entries.is_empty() {
                continue;
            }
            let key = format!("{ROUTING_LOG_FACT}{scope}");
            let mut log = routing_log(self.store.meta(&key).as_deref());
            if crate::decision::ope::merge_log(&mut log, entries) {
                let text = serde_json::to_string(&log).map_err(|e| e.to_string())?;
                self.store.record_fact(&key, &text).map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    /// Decision-policy replay of the routing table, at observe level: for each scope with a replay log, what the
    /// builtin table would have earned on its routed decisions (`crate::decision::ope::replay_fact`), as the loop
    /// fact `loop:routing_replay:<scope>`, at most once an hour per scope (a restart within the hour does not
    /// repeat it). It promotes nothing and sends no kit command.
    fn replay_routes(&self, now_us: i64) -> Result<(), String> {
        for (key, text) in self.store.facts(ROUTING_LOG_FACT) {
            let Some(scope) = key.strip_prefix(ROUTING_LOG_FACT) else {
                continue;
            };
            let fact = format!("{ROUTING_REPLAY_FACT}{scope}");
            let last = self
                .store
                .meta(&fact)
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                .and_then(|v| v.get("at_us").and_then(Value::as_i64));
            if last.is_some_and(|t| now_us.saturating_sub(t) < OBSERVE_ALL_US) {
                continue;
            }
            let log = routing_log(Some(&text));
            let answer = crate::decision::ope::replay_fact(&log, kordlet_domain::routing_policy::builtin(), now_us);
            self.store
                .record_fact(&fact, &answer.to_string())
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// Reports each observed scope's power test to the controller (`kit::Cmd::RecordPower`, over the channel): the
    /// owner's `auto` is decided on it there, since the controller may not read `eval.db`. Reported when it changed
    /// (the volume to a tenth of a case), and at most hourly unless whether it passes changed. A report the channel
    /// does not take is tried again on the next pass.
    fn report_power(&mut self, now_us: i64) {
        let Some(kits) = self.kits.as_mut() else {
            return;
        };
        let Ok(scopes) = self.store.case_scopes() else {
            return;
        };
        for scope in scopes {
            let Some(evidence) = crate::modes::PowerEvidence::from_store(&self.store, &scope) else {
                continue;
            };
            let mut points = evidence.points.clone();
            points.truncate(kordlet_domain::command::kit::POWER_POINTS_MAX);
            let volume = (evidence.volume.max(0.0) * 10.0).round() / 10.0;
            let passes = evidence.passes();
            let key = format!("{POWER_REPORTED_FACT}{scope}");
            let last: Value = self
                .store
                .meta(&key)
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or(Value::Null);
            if last.get("points") == Some(&json!(points)) && last.get("volume") == Some(&json!(volume)) {
                continue;
            }
            let recent = last
                .get("at_us")
                .and_then(Value::as_i64)
                .is_some_and(|t| now_us.saturating_sub(t) < POWER_REPORT_EVERY_US);
            if recent && last.get("passes").and_then(Value::as_bool) == Some(passes) {
                continue;
            }
            let cmd = kordlet_domain::command::kit::Cmd::RecordPower {
                scope: scope.clone(),
                points: points.clone(),
                volume,
                by: "eval".into(),
            };
            if kits.submit(cmd).is_ok() {
                let fact = json!({"points": points, "volume": volume, "passes": passes, "at_us": now_us});
                if let Err(e) = self.store.record_fact(&key, &fact.to_string()) {
                    eprintln!("kordlet eval: the power report of {scope} could not be kept: {e}");
                }
            }
        }
    }

    /// Holds a retired live card for the canary of its scope, when a channel can count it there.
    fn queue_finished(&mut self, scope: &str, card: &CardRecord) {
        let Some(started_us) = card.created_us.known().copied() else {
            return;
        };
        if self.kits.is_none() || card.imported {
            return;
        }
        let queue = self.finished.entry(scope.to_string()).or_default();
        queue.retain(|f| f.card_id != card.card_id);
        queue.push(crate::canary::Finished {
            card_id: card.card_id.clone(),
            started_us,
            outcome: crate::kit_channel::outcome_of(card),
        });
        if queue.len() > FINISHED_QUEUE {
            queue.drain(..queue.len() - FINISHED_QUEUE);
        }
        save_finished(&self.store, scope, self.finished.get(scope).map(Vec::as_slice));
    }

    /// One canary pass ([`crate::canary::drive`]) for every scope that needs one: in `auto`, with a saved rollout
    /// (to follow it, or roll it back once the scope left `auto`), or with finished cards waiting. A scope whose kit
    /// document cannot be read is not driven this pass; its cards wait. A gate decision not offered yet
    /// ([`GATE_FACT`]) is offered once: in `auto`, a passing one's candidate is put into the controller's content
    /// store first and then proposed for promotion, with the champion's history ([`HISTORY_FACT`]) as the monitors'
    /// baseline; in any other mode, or when it is stale (`Observer::offer_refused`), it is dropped. Candidate replays
    /// are not wired, so nothing records a decision yet. What each pass did is the loop fact `loop:kits:<scope>`.
    fn drive_kits(&mut self, now_us: i64) -> Result<(), String> {
        let Some(mut kits) = self.kits.take() else {
            return Ok(());
        };
        let mut scopes: BTreeSet<String> = self
            .folded
            .modes
            .keys()
            .filter(|s| self.learning_mode(s) == Mode::Auto)
            .cloned()
            .collect();
        scopes.extend(
            self.store
                .facts(ROLLOUT_FACT)
                .into_iter()
                .filter_map(|(k, _)| k.strip_prefix(ROLLOUT_FACT).map(str::to_string)),
        );
        scopes.extend(self.finished.keys().cloned());
        scopes.extend(
            self.store
                .facts(GATE_FACT)
                .into_iter()
                .filter_map(|(k, _)| k.strip_prefix(GATE_FACT).map(str::to_string))
                .filter(|s| pending_gate(&self.store, s).is_some()),
        );
        let mut outcome = Ok(());
        for scope in scopes {
            let mode = self.learning_mode(&scope);
            let fact = format!("loop:kits:{scope}");
            if let Err(e) = kits.refresh(&scope) {
                let note = json!({"at_us": now_us, "error": format!("the kit document cannot be read: {e}")});
                if let Err(e) = self.store.record_fact(&fact, &note.to_string()) {
                    outcome = Err(e.to_string());
                }
                continue;
            }
            let lineage = crate::kit_channel::lineage_of(kits.doc(&scope).as_ref());
            let finished = self.finished.get(&scope).cloned().unwrap_or_default();
            // The monitors' baseline at a promotion: the champion's recent cards, gathered across passes by the kit
            // that served each. Kept only once this pass's drive succeeded: a failed one hands the same cards over
            // again, and a card is held once anyway.
            let doc = kits.doc(&scope);
            let champion = doc
                .as_ref()
                .and_then(|d| d.get("champion").and_then(Value::as_str).map(str::to_string));
            let mut histories = KitHistories::load(&self.store, &scope);
            histories.add(&scope, doc.as_ref(), &finished);
            let history = histories.of(champion.as_deref());
            // A gate decision is offered once. A passing one names a kit the controller must hold first.
            let pending = pending_gate(&self.store, &scope);
            let refused = pending
                .as_ref()
                .and_then(|g| self.offer_refused(kits.as_mut(), &scope, mode, g, now_us));
            let gated = pending
                .as_ref()
                .filter(|_| refused.is_none())
                .map(|g| crate::canary::Gated {
                    candidate: &g.candidate,
                    decision: &g.decision,
                    history: &history,
                });
            let note = match crate::canary::drive(
                &self.store,
                kits.as_mut(),
                &scope,
                mode,
                gated,
                &finished,
                &lineage,
                kordlet_types::TsUs(now_us),
            ) {
                Ok(drove) => {
                    if !finished.is_empty() {
                        histories.save(&self.store, &scope);
                    }
                    self.finished.remove(&scope);
                    save_finished(&self.store, &scope, None);
                    let mut actions = drove.actions;
                    actions.extend(refused.iter().cloned());
                    let mut note = json!({"at_us": now_us, "mode": mode.as_str(), "actions": actions,
                        "journaled": drove.journaled, "counted": finished.len()});
                    // A baseline without a time to done arms no time-to-done monitor: said, not left silent.
                    if let Some(off) = disarmed(&self.store, &scope) {
                        note["disarmed"] = json!(off);
                    }
                    note
                }
                // The rollout was saved before its commands; the next pass repeats what the journal missed. The
                // finished cards wait for it (a card is counted once: the rollout keeps which it saw).
                Err(e) => json!({"at_us": now_us, "mode": mode.as_str(), "error": e.to_string()}),
            };
            if pending.is_some() {
                let said = refused.or_else(|| note.get("error").and_then(Value::as_str).map(str::to_string));
                let said = said.or_else(|| {
                    let actions = note.get("actions").and_then(Value::as_array)?;
                    let text = actions
                        .iter()
                        .filter_map(Value::as_str)
                        .find(|t| t.starts_with("promoted kit ") || t.contains(" not promoted: "))?;
                    Some(text.to_string())
                });
                if let Err(e) = gate_offered(&self.store, &scope, said.as_deref().unwrap_or("offered"), now_us) {
                    outcome = Err(e);
                }
            }
            if let Err(e) = self.store.record_fact(&fact, &note.to_string()) {
                outcome = Err(e.to_string());
            }
        }
        self.kits = Some(kits);
        outcome
    }

    /// Why a pending gate decision is not offered to the canary: its scope is not in `auto`; it is older than
    /// [`GATE_MAX_AGE_US`]; the scope's champion is no longer the one it was gated against; its candidate was rolled
    /// back in the scope before; or it passed and the controller could not be given the candidate's content. `None`:
    /// offer it.
    fn offer_refused(
        &self,
        kits: &mut dyn crate::kit_channel::KitChannel,
        scope: &str,
        mode: Mode,
        gate: &PendingGate,
        now_us: i64,
    ) -> Option<String> {
        let candidate = gate.candidate.as_str();
        let dropped = |why: String| Some(format!("the gate decision on kit {candidate} is dropped: {why}"));
        if mode != Mode::Auto {
            return dropped(format!("the scope is in {}, not auto", mode.as_str()));
        }
        if now_us.saturating_sub(gate.at_us) > GATE_MAX_AGE_US {
            return dropped("it is more than a day old".into());
        }
        if gate.at_us.saturating_sub(now_us) > GATE_CLOCK_SKEW_US {
            return dropped("it is dated in the future".into());
        }
        let doc = kits.doc(scope);
        let champion = doc
            .as_ref()
            .and_then(|d| d.get("champion"))
            .and_then(Value::as_str)
            .map(str::to_string);
        if champion != gate.champion {
            return dropped("the scope's champion moved since it was gated".into());
        }
        if rolled_back_before(doc.as_ref(), candidate) {
            return dropped("the scope rolled that kit back before".into());
        }
        if !matches!(gate.decision, crate::gate::GateDecision::Pass { .. }) {
            return None;
        }
        let tree = crate::improver::layer_tree(&self.store, candidate);
        let put = if tree.is_empty() {
            Err("the eval store does not hold its files".to_string())
        } else {
            kits.put_kit(scope, candidate, &tree)
        };
        put.err()
            .map(|e| format!("kit {candidate} not promoted: the controller does not hold its content: {e}"))
    }

    fn record_card(
        &self,
        card: &CardRecord,
        split: Split,
        now_us: i64,
        unscored: Option<&str>,
    ) -> Result<usize, String> {
        let split_name = split_str(split);
        let cases = build_cases(card);
        for case in &cases {
            let (state, mut reason) = state_after_measuring(case, card);
            if let Some(why) = unscored.filter(|_| state == "pending") {
                // A failed oracle run is unscored, never zero: the case waits for the lane.
                reason = Some(format!("unscored: {why}"));
            }
            let mut doc = serde_json::to_value(case).unwrap_or(Value::Null);
            if let Some(o) = doc.as_object_mut() {
                o.insert("state".into(), Value::String(state.into()));
            }
            let row = CaseRow {
                id: case.id.clone(),
                scope: case.scope.clone(),
                card: card.card_id.clone(),
                kind: case.kind.as_str().into(),
                split: split_name.into(),
                state: state.into(),
                reason,
                kit: card.kit.clone(),
                closed_us: card.closed_us,
                doc,
            };
            self.store.record_case(&row, now_us).map_err(|e| e.to_string())?;
            if matches!(state, "refused" | "flaky") {
                // No usable oracle: none is kept anywhere.
                self.store.forget_oracle(&case.id).map_err(|e| e.to_string())?;
                continue;
            }
            if let Some(b) = bundle(case, card) {
                match split {
                    Split::Dev => self.store.record_dev_oracle(&case.id, &b.to_json()),
                    Split::Gate | Split::Sealed => {
                        self.store.hide_oracle(split_name, &case.id, &b.to_json()).map(|_| ())
                    }
                }
                .map_err(|e| e.to_string())?;
            }
        }
        Ok(cases.len())
    }

    fn observe_scope(&self, scope: &str, now_us: i64, source: &mut dyn JournalSource) -> Result<(), String> {
        let (mode, requested) = self.effective_mode(scope);
        // Counting needs every split; the documents of gate and sealed cases are stubs.
        let cases = self
            .store
            .cases(scope, crate::store::ALL_SPLITS)
            .map_err(|e| e.to_string())?;
        let mut o = Observed {
            mode: mode.as_str().into(),
            requested,
            cases: cases.len() as u64,
            min_cases: min_cases(scope),
            at_us: now_us,
            ..Observed::default()
        };
        for c in &cases {
            match c.split.as_str() {
                "dev" => o.dev += 1,
                "gate" => o.gate += 1,
                _ => o.sealed += 1,
            }
            match c.state.as_str() {
                "admitted" => o.admitted += 1,
                "regression_only" => o.regression_only += 1,
                "pending" => o.pending += 1,
                _ => o.refused += 1,
            }
            if c.kit == V1_BUILTIN {
                o.v1_builtin += 1;
            }
        }
        // The power test's input: replay candidates (admitted, or awaiting the verifier lane) per gate window.
        let replay: Vec<&CaseRow> = cases
            .iter()
            .filter(|c| c.kind == CaseKind::ReplayImplement.as_str())
            .filter(|c| matches!(c.state.as_str(), "admitted" | "pending"))
            .filter(|c| c.split != "sealed")
            .collect();
        let first = cases.iter().map(|c| c.closed_us).min().unwrap_or(now_us);
        let span_days = ((now_us - first) / DAY_US).clamp(GATE_DAYS, RATE_DAYS);
        let recent: Vec<&&CaseRow> = replay
            .iter()
            .filter(|c| c.closed_us >= now_us - span_days * DAY_US)
            .collect();
        let recent_cards: BTreeSet<&str> = recent.iter().map(|c| c.card.as_str()).collect();
        o.replay_per_window = recent.len() as f64 * GATE_DAYS as f64 / span_days as f64;
        o.replay_cases_per_card = (recent.len() as f64 / recent_cards.len().max(1) as f64).max(1.0);
        let in_gate = replay.iter().filter(|c| c.split == "gate").count() as u64;
        o.est_days_to_decision = if in_gate >= o.min_cases {
            Some(0.0)
        } else if o.replay_per_window < o.min_cases as f64 {
            None
        } else {
            Some((o.min_cases - in_gate) as f64 * GATE_DAYS as f64 / o.replay_per_window)
        };
        // The power test at that volume: how likely the gate is to see a real improvement. Stored to be shown; the
        // gate itself never runs here.
        let curve = crate::gate::power_test(&crate::gate::ScopeVolume {
            min_cases: o.min_cases,
            per_window: o.replay_per_window,
            cases_per_card: o.replay_cases_per_card,
        });
        self.store
            .record_power_curve(scope, &curve.points)
            .map_err(|e| e.to_string())?;
        // The miner reads the dev split only: what it finds is what the improver may see. Retired dev cards are in
        // the mined totals; the dev cards still in memory are mined here and added.
        let signals: Vec<crate::mine::Signal> = self
            .cards
            .values()
            .filter(|(c, s)| *s == Split::Dev && scope_of(c) == scope)
            .flat_map(|(c, _)| crate::mine::signals(c))
            .collect();
        let mut by: BTreeMap<String, WeaknessRow> = BTreeMap::new();
        let rows = self.store.mined(scope).map_err(|e| e.to_string())?;
        let live = crate::mine::mine(&signals)
            .into_iter()
            .map(|w| (w.key, w.count as u64, w.cost, w.source_card));
        for (key, count, cost, source_card) in rows.into_iter().chain(live) {
            // A total mined before keys were held to the code-like pattern is ranked as unclassified, a code defect.
            let source_card = source_card || !crate::mine::is_code_like(&key);
            let key = crate::mine::code_or_unclassified(&key);
            let e = by.entry(key.clone()).or_insert(WeaknessRow {
                key,
                count: 0,
                cost: 0.0,
                score: 0.0,
                source_card: false,
            });
            e.count += count;
            e.cost += cost;
            // Frequency times cost per occurrence, as the miner ranks.
            e.score = e.cost;
            e.source_card |= source_card;
        }
        let mut weaknesses: Vec<WeaknessRow> = by.into_values().collect();
        weaknesses.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.key.cmp(&b.key)));
        o.weaknesses = weaknesses.len() as u64;
        // Describing a weakness in plain words is a model step: with no model configured it is skipped, not failed.
        o.skipped_model_steps = o.weaknesses;
        self.store
            .record_weaknesses(scope, &weaknesses, now_us)
            .map_err(|e| e.to_string())?;
        // The volume just measured is the power evidence `auto` is served on (`crate::modes::PowerEvidence` reads the
        // stored curve and this record), so it is stored before the mode is read again: a scope's first observation
        // serves `auto` in the same pass instead of the next one.
        self.store.record_observed(scope, &o).map_err(|e| e.to_string())?;
        let (mode, requested) = self.effective_mode(scope);
        o.mode = mode.as_str().into();
        o.requested = requested;
        // The improver, in `shadow` and `auto` only: its proposals go to the proposal store for the gate. Without a
        // model it is skipped and counted.
        if self.improve_scope(scope, now_us, source)? {
            o.skipped_model_steps += 1;
        }
        self.store.record_observed(scope, &o).map_err(|e| e.to_string())
    }
}

fn split_str(s: Split) -> &'static str {
    match s {
        Split::Dev => "dev",
        Split::Gate => "gate",
        Split::Sealed => "sealed",
    }
}

/// How the serving loop ended.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ServeReport {
    pub passes: u64,
    pub events: usize,
    pub cards: usize,
    pub failed_passes: u64,
}

/// Consecutive failed passes before the loop gives up.
const MAX_FAILED_PASSES: u64 = 10;

/// Serves until `stop` is set: a pass, then (once caught up) a wait of `poll`, checking `stop` every 50 ms. A failed
/// read (the journal busy or briefly unreadable) is retried at the next poll; ten in a row end the loop with an
/// error.
pub fn serve(
    observer: &mut Observer,
    source: &mut dyn JournalSource,
    now: &dyn Fn() -> i64,
    poll: Duration,
    stop: &AtomicBool,
) -> Result<ServeReport, String> {
    let mut report = ServeReport::default();
    let mut failed_in_row = 0;
    observer
        .store
        .record_fact("loop:started_us", &now().to_string())
        .map_err(|e| e.to_string())?;
    while !stop.load(Ordering::SeqCst) {
        let caught_up = match observer.pass(source, now()) {
            Ok(p) => {
                failed_in_row = 0;
                report.passes += 1;
                report.events += p.events;
                report.cards += p.cards;
                p.caught_up
            }
            Err(e) => {
                failed_in_row += 1;
                report.failed_passes += 1;
                eprintln!("kordlet eval: a pass failed: {e}");
                if failed_in_row >= MAX_FAILED_PASSES {
                    return Err(e);
                }
                true
            }
        };
        if caught_up {
            let mut waited = Duration::ZERO;
            while waited < poll && !stop.load(Ordering::SeqCst) {
                let step = Duration::from_millis(50).min(poll - waited);
                std::thread::sleep(step);
                waited += step;
            }
        }
    }
    observer
        .store
        .record_fact("loop:stopped_us", &now().to_string())
        .map_err(|e| e.to_string())?;
    Ok(report)
}

fn wall_us() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_micros()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Sets `flag` on SIGINT or SIGTERM, from a thread of its own.
fn stop_on_signal(flag: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
            return;
        };
        rt.block_on(async {
            #[cfg(unix)]
            {
                use tokio::signal::unix::{SignalKind, signal};
                match signal(SignalKind::terminate()) {
                    Ok(mut term) => {
                        tokio::select! {
                            _ = term.recv() => {}
                            _ = tokio::signal::ctrl_c() => {}
                        }
                    }
                    Err(_) => {
                        let _ = tokio::signal::ctrl_c().await;
                    }
                }
            }
            #[cfg(not(unix))]
            {
                let _ = tokio::signal::ctrl_c().await;
            }
        });
        flag.store(true, Ordering::SeqCst);
    });
}

/// Builds the verifier lane the role measures oracles with, from its configuration; `None` leaves oracles pending.
pub type LaneFactory<'a> = &'a dyn Fn(&EvalConfig) -> Result<Option<Box<dyn OracleLane + Send>>, String>;

/// Runs the eval role with a grant issued by the binary, without a verifier lane.
pub fn run(grant: LiveGrant, config: &Path) -> ExitCode {
    run_with_lane(grant, config, &|_| Ok(None))
}

/// Runs the eval role with a grant issued by the binary; `lane` builds the verifier lane (the binary wires the
/// worker's, which this crate cannot depend on).
pub fn run_with_lane(grant: LiveGrant, config: &Path, lane: LaneFactory<'_>) -> ExitCode {
    let _ = grant.reason();
    let text = match std::fs::read_to_string(config) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("kordlet eval: the configuration cannot be read ({:?})", e.kind());
            return ExitCode::FAILURE;
        }
    };
    let parsed = match parse_config(&text) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("kordlet eval: bad configuration: {e}");
            return ExitCode::FAILURE;
        }
    };
    let (store, status) = match open(&parsed) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("kordlet eval: {e}");
            return ExitCode::FAILURE;
        }
    };
    println!("{status}");
    let Some(journal_dir) = parsed.journal_dir.as_deref() else {
        return ExitCode::SUCCESS;
    };
    let mut source = match JournalFile::open(journal_dir) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("kordlet eval: {e}");
            return ExitCode::FAILURE;
        }
    };
    let stop = Arc::new(AtomicBool::new(false));
    stop_on_signal(stop.clone());
    let mut observer = Observer::new(store, parsed.custody).with_metered_eval_usd(parsed.metered_eval_usd);
    if let Some(run_dir) = parsed.controller_run_dir.as_deref() {
        observer = observer.with_kit_channel(Box::new(crate::kit_channel::ControllerKits::new(run_dir)));
    }
    match improver_model(&parsed, &grant) {
        Ok(Some(model)) => observer = observer.with_improver_model(model),
        Ok(None) => {}
        Err(e) => {
            eprintln!("kordlet eval: the improver's model cannot start: {e}");
            return ExitCode::FAILURE;
        }
    }
    match lane(&parsed) {
        Ok(Some(l)) => observer = observer.with_oracle_lane(l),
        Ok(None) => {}
        Err(e) => {
            eprintln!("kordlet eval: the verifier lane cannot start: {e}");
            return ExitCode::FAILURE;
        }
    }
    match serve(&mut observer, &mut source, &wall_us, parsed.poll, &stop) {
        Ok(r) => {
            println!(
                "{}",
                serde_json::json!({"stopped": true, "passes": r.passes, "events": r.events, "cards": r.cards})
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("kordlet eval: the serving loop stopped: {e}");
            ExitCode::FAILURE
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_role_fails_closed_on_custody_and_creates_no_gate_on_a_shared_host() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("eval");
        let cfg = parse_config(&format!("eval_dir = {:?}\n", dir.display().to_string())).unwrap();
        assert_eq!(cfg.custody, Custody::SharedUser, "no custody fact reads as shared_user");
        let status = prepare(&cfg).unwrap();
        assert_eq!(status["isolation"], "sandbox_only");
        assert_eq!(status["gate_material"], false);
        assert_eq!(status["learning_modes"], "off observe");
        assert!(!dir.join("gate").exists());
        assert!(parse_config("eval_dir = \"relative\"\n").is_err());
        assert!(parse_config("eval_dir = \"/x\"\nextra = 1\n").is_err());
        assert!(parse_config("eval_dir = \"/x\"\njournal_dir = \"rel\"\n").is_err());
        let c = parse_config("eval_dir = \"/x\"\njournal_dir = \"/j\"\npoll_ms = 1\n").unwrap();
        assert_eq!(c.poll, Duration::from_millis(50), "the poll is clamped");
        assert_eq!(c.journal_dir.as_deref(), Some(Path::new("/j")));
        let with_oracle = "eval_dir = \"/e\"\nlane_dir = \"/l\"\n[[oracle]]\nproject = \"demo\"\nmirror = \"/m\"\n\
                           checks = [{ name = \"unit\", argv = [\"sh\", \"{test_file}\"] }]\n";
        let c = parse_config(with_oracle).unwrap();
        assert_eq!(c.oracles[0].checks[0].argv, ["sh", "{test_file}"]);
        assert!(
            parse_config(&with_oracle.replace("/l", "/e/lane")).is_err(),
            "the lane is outside eval_dir"
        );
        assert!(parse_config(&with_oracle.replace("\"/m\"", "\"m\"")).is_err());
        assert!(parse_config(&with_oracle.replace("\"sh\", \"{test_file}\"", "")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_private_directory_owned_by_another_user_attests_os_user() {
        use std::os::unix::fs::MetadataExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("eval");
        crate::isolation::prepare(&dir).unwrap();
        let me = std::fs::metadata(&dir).unwrap().uid();
        let as_me = OwnershipProbe { worker_uid: Some(me) };
        assert_eq!(
            attest(&dir, &as_me),
            IsolationLevel::SandboxOnly,
            "the worker is the owner"
        );
        let other = OwnershipProbe {
            worker_uid: Some(me.wrapping_add(1)),
        };
        assert_eq!(
            attest(&dir, &other),
            IsolationLevel::OsUser,
            "0700 keeps another user out"
        );
    }

    /// The controller's eval endpoint as the role sees it: the real domain deciding each command, shared so the
    /// test can look; `down` makes every read fail. With `cas`, it holds kit content as the controller does: `kit-put`
    /// admits a variant into it, and a promotion of a kit it does not hold is refused.
    struct FakeKits {
        kits: Arc<std::sync::Mutex<crate::rollback::journal::Kits>>,
        now: i64,
        down: bool,
        cas: Option<kordlet_journal::Cas>,
        /// Every command is refused, as a controller that answers but takes nothing.
        refuse: bool,
    }

    impl crate::canary::KitJournal for FakeKits {
        fn doc(&self, scope: &str) -> Option<Value> {
            use kordlet_domain::View;
            let kits = self.kits.lock().unwrap();
            kits.view.entity(kordlet_types::EntityKind::new("kit"), scope)
        }
        fn submit(&mut self, cmd: kordlet_domain::command::kit::Cmd) -> Result<(), String> {
            cmd.eval_may_issue().map_err(str::to_string)?;
            if self.refuse {
                return Err("the controller refused it".into());
            }
            if let (Some(cas), kordlet_domain::command::kit::Cmd::StartCanary { candidate, .. }) = (&self.cas, &cmd) {
                let held = kordlet_kit::store::KitStore::new(cas.clone()).get(candidate);
                if !matches!(held, Ok(Some(_))) {
                    return Err("the controller does not hold that kit's content".into());
                }
            }
            self.kits
                .lock()
                .unwrap()
                .submit(cmd, self.now)
                .map_err(|e| format!("{e:?}"))
        }
    }

    impl crate::kit_channel::KitChannel for FakeKits {
        fn refresh(&mut self, _scope: &str) -> Result<(), String> {
            if self.down { Err("no controller".into()) } else { Ok(()) }
        }
        fn put_kit(&mut self, scope: &str, variant: &str, tree: &kordlet_kit::format::KitTree) -> Result<(), String> {
            let cas = self.cas.clone().ok_or("no content store")?;
            let layer = crate::mutate::layer_of(scope).ok_or("not a kit scope")?;
            let stored = kordlet_kit::store::KitStore::new(cas)
                .admit(tree, layer, &kordlet_kit::validate::Policy::default())
                .map_err(|e| e.to_string())?;
            if stored != variant {
                return Err("the files do not hash to the variant".into());
            }
            // As the controller does: the domain records that it holds the variant.
            self.kits
                .lock()
                .unwrap()
                .submit(
                    kordlet_domain::command::kit::Cmd::RecordVariant {
                        scope: scope.into(),
                        variant: variant.into(),
                        files: tree.len() as u64,
                        bytes: tree.iter().map(|(_, f)| f.bytes().len() as u64).sum(),
                        by: "eval".into(),
                    },
                    self.now,
                )
                .map_err(|e| format!("{e:?}"))
        }
    }

    /// A store on an isolated host whose scope `auto` is served: the power curve reaches the target at its volume.
    fn auto_store(dir: &Path, scope: &str) -> EvalStore {
        let store = EvalStore::open(dir, Custody::Isolated, IsolationLevel::OsUser).unwrap();
        serve_auto(&store, scope);
        store
    }

    /// Power evidence that passes, planted in `store` (an observation of the scope measures it again).
    fn serve_auto(store: &EvalStore, scope: &str) {
        store.record_power_curve(scope, &[(1, 1.0)]).unwrap();
        let observed = Observed {
            replay_per_window: 10.0,
            ..Observed::default()
        };
        store.record_observed(scope, &observed).unwrap();
    }

    fn mode_row(seq: i64, scope: &str, mode: &str) -> JournalRow {
        JournalRow {
            seq,
            ts_us: seq,
            kind: "eval.mode_set".into(),
            stream: format!("eval:mode:{scope}"),
            cause: None,
            payload: serde_json::json!({"scope": scope, "mode": mode, "previous": "observe",
                "custody": "isolated", "by": "owner", "at_us": seq}),
        }
    }

    /// An improver candidate stored as the improver stores one (`loop:variant:<hash>`): its hash.
    fn stored_candidate(store: &EvalStore, rubric: &str) -> String {
        let files: BTreeMap<String, String> = [
            (
                "kit.toml".to_string(),
                format!(
                    "id = \"learned\"\nlayer = \"L3\"\nparent = \"{}\"\ncontext_cost = 0\n",
                    "a".repeat(64)
                ),
            ),
            ("review/rubric.md".to_string(), rubric.to_string()),
        ]
        .into_iter()
        .collect();
        let mut tree = kordlet_kit::format::KitTree::new();
        for (path, text) in &files {
            tree.insert(path.clone(), kordlet_kit::format::KitFile::text(text.clone()));
        }
        let hash = kordlet_kit::hash::tree_hash(&tree);
        store
            .record_fact(
                &crate::improver::variant_key(&hash),
                &json!({"layer": files}).to_string(),
            )
            .unwrap();
        hash
    }

    // A passing gate decision in an `auto` scope reaches the canary: the candidate's content is put into the
    // controller's store first, then its promotion is journaled; the decision is offered once. A decision whose
    // content cannot be put, or in a scope that is not `auto`, promotes nothing and is dropped.
    #[test]
    fn a_passing_gate_decision_in_auto_puts_the_kit_and_promotes_it_once() {
        let now = 1_800_000_000_000_000;
        let scope = "project:demo";
        let tmp = tempfile::tempdir().unwrap();
        let store = auto_store(&tmp.path().join("eval"), scope);
        let cas = kordlet_journal::Cas::open(&tmp.path().join("cas")).unwrap();
        let candidate = stored_candidate(&store, "Check the tests twice.");
        let kits = Arc::new(std::sync::Mutex::new(crate::rollback::journal::Kits::new()));
        let fake = |now: i64| FakeKits {
            kits: kits.clone(),
            now,
            down: false,
            cas: Some(cas.clone()),
            refuse: false,
        };
        let mut o = Observer::new(store, Custody::Isolated).with_kit_channel(Box::new(fake(now)));
        let mut rows = Rows(vec![mode_row(1, scope, "auto")]);
        o.pass(&mut rows, now).unwrap();
        // The pass observed the scope it just set to `auto` and measured its (empty) volume: the evidence again.
        serve_auto(o.store(), scope);
        assert_eq!(o.learning_mode(scope), Mode::Auto);
        assert_eq!(
            kits.lock().unwrap().pointer(scope).champion,
            None,
            "no decision, nothing promoted"
        );

        let pass = crate::gate::GateDecision::Pass {
            reasons: vec!["G2a".into()],
        };
        assert!(record_gate_decision(o.store(), scope, &candidate, &pass, None, now + 1).unwrap());
        o.pass(&mut rows, now + 2).unwrap();
        assert!(
            kordlet_kit::store::KitStore::new(cas.clone())
                .get(&candidate)
                .unwrap()
                .is_some(),
            "the controller holds the candidate's content"
        );
        assert_eq!(
            kits.lock().unwrap().pointer(scope).champion.as_deref(),
            Some(candidate.as_str())
        );
        let last = kits.lock().unwrap().journaled.last().cloned().unwrap();
        assert_eq!(last.actor, "eval");
        let gate: Value = serde_json::from_str(&o.store().meta(&format!("{GATE_FACT}{scope}")).unwrap()).unwrap();
        assert_eq!(gate["offered_us"], now + 2);
        assert!(gate["outcome"].as_str().unwrap().starts_with("promoted kit "), "{gate}");
        assert!(
            !record_gate_decision(o.store(), scope, &candidate, &pass, None, now + 3).unwrap(),
            "an offered candidate is never armed again"
        );
        // Offered once: the next pass journals nothing new.
        let journaled = kits.lock().unwrap().journaled.len();
        o.pass(&mut rows, now + 3).unwrap();
        assert_eq!(kits.lock().unwrap().journaled.len(), journaled);

        // A candidate whose files the eval store does not hold is not promoted, and its decision is spent.
        let other = "e".repeat(64);
        record_gate_decision(o.store(), scope, &other, &pass, Some(&candidate), now + 4).unwrap();
        o.pass(&mut rows, now + 5).unwrap();
        assert_eq!(kits.lock().unwrap().journaled.len(), journaled);
        let gate: Value = serde_json::from_str(&o.store().meta(&format!("{GATE_FACT}{scope}")).unwrap()).unwrap();
        assert_eq!(
            gate["outcome"],
            format!(
                "kit {other} not promoted: the controller does not hold its content: the eval store does not hold its files"
            ),
            "{gate}"
        );

        // In a scope that is not `auto` (custody refuses it on a shared host), a passing decision is dropped.
        let tmp2 = tempfile::tempdir().unwrap();
        let shared = EvalStore::open(tmp2.path(), Custody::SharedUser, IsolationLevel::SandboxOnly).unwrap();
        let held = stored_candidate(&shared, "Check the tests.");
        let kits2 = Arc::new(std::sync::Mutex::new(crate::rollback::journal::Kits::new()));
        let mut o = Observer::new(shared, Custody::SharedUser).with_kit_channel(Box::new(FakeKits {
            kits: kits2.clone(),
            now,
            down: false,
            cas: Some(cas.clone()),
            refuse: false,
        }));
        record_gate_decision(o.store(), scope, &held, &pass, None, now).unwrap();
        o.pass(&mut Rows(vec![mode_row(1, scope, "auto")]), now + 1).unwrap();
        assert!(kits2.lock().unwrap().journaled.is_empty());
        assert!(
            kordlet_kit::store::KitStore::new(cas).get(&held).unwrap().is_none(),
            "nothing put"
        );
        let gate: Value = serde_json::from_str(&o.store().meta(&format!("{GATE_FACT}{scope}")).unwrap()).unwrap();
        assert!(gate["outcome"].as_str().unwrap().contains("not auto"), "{gate}");
    }

    // A gate decision is offered only while it still describes the scope: one older than a day, one gated against a
    // champion that has moved since, and one for a kit the scope rolled back before are dropped and promote nothing.
    #[test]
    fn a_stale_gate_decision_or_a_rolled_back_kit_is_never_offered() {
        use kordlet_domain::command::kit::Cmd;
        let now = 1_800_000_000_000_000;
        let scope = "project:demo";
        let tmp = tempfile::tempdir().unwrap();
        let store = auto_store(&tmp.path().join("eval"), scope);
        let cas = kordlet_journal::Cas::open(&tmp.path().join("cas")).unwrap();
        let kits = Arc::new(std::sync::Mutex::new(crate::rollback::journal::Kits::new()));
        let mut o = Observer::new(store, Custody::Isolated).with_kit_channel(Box::new(FakeKits {
            kits: kits.clone(),
            now,
            down: false,
            cas: Some(cas.clone()),
            refuse: false,
        }));
        let mut rows = Rows(vec![mode_row(1, scope, "auto")]);
        o.pass(&mut rows, now).unwrap();
        serve_auto(o.store(), scope);
        let pass = crate::gate::GateDecision::Pass {
            reasons: vec!["G2a".into()],
        };
        let outcome = |o: &Observer| -> String {
            let gate: Value = serde_json::from_str(&o.store().meta(&format!("{GATE_FACT}{scope}")).unwrap()).unwrap();
            gate["outcome"].as_str().unwrap().to_string()
        };

        let old = stored_candidate(o.store(), "Old.");
        record_gate_decision(o.store(), scope, &old, &pass, None, now - GATE_MAX_AGE_US - 1).unwrap();
        o.pass(&mut rows, now + 1).unwrap();
        assert!(
            outcome(&o).ends_with("is dropped: it is more than a day old"),
            "{}",
            outcome(&o)
        );
        // Dated ahead of the role's clock past the skew: never expires, so never offered.
        let ahead = stored_candidate(o.store(), "Ahead.");
        record_gate_decision(o.store(), scope, &ahead, &pass, None, now + 2 * GATE_CLOCK_SKEW_US).unwrap();
        o.pass(&mut rows, now + 1).unwrap();
        assert!(
            outcome(&o).ends_with("is dropped: it is dated in the future"),
            "{}",
            outcome(&o)
        );

        let moved = stored_candidate(o.store(), "Moved.");
        record_gate_decision(o.store(), scope, &moved, &pass, Some(&"f".repeat(64)), now + 2).unwrap();
        o.pass(&mut rows, now + 3).unwrap();
        assert!(
            outcome(&o).ends_with("the scope's champion moved since it was gated"),
            "{}",
            outcome(&o)
        );
        assert!(kits.lock().unwrap().journaled.is_empty(), "nothing promoted");

        // A kit the scope rolled back: promoted by hand earlier, then rolled back to the less specific layers.
        let back = stored_candidate(o.store(), "Rolled back.");
        let mut k = kits.lock().unwrap();
        for (variant, reason) in [(Some(back.clone()), "owner"), (None, "rolled_back")] {
            k.submit(
                Cmd::SetChampion {
                    scope: scope.into(),
                    variant,
                    reason: reason.into(),
                    cause: Some("first-pass failures rose".into()),
                    by: "owner".into(),
                    expect_latest_us: None,
                },
                now + 4,
            )
            .unwrap();
        }
        drop(k);
        record_gate_decision(o.store(), scope, &back, &pass, None, now + 5).unwrap();
        o.pass(&mut rows, now + 6).unwrap();
        assert!(
            outcome(&o).ends_with("the scope rolled that kit back before"),
            "{}",
            outcome(&o)
        );
        assert_eq!(kits.lock().unwrap().pointer(scope).champion, None);
        assert!(
            kordlet_kit::store::KitStore::new(cas).get(&back).unwrap().is_none(),
            "nothing put for a dropped decision"
        );
    }

    #[test]
    fn the_role_rolls_back_an_open_canary_through_the_channel_once_the_scope_left_auto() {
        use kordlet_domain::command::kit::Cmd;
        const DAY: i64 = 86_400 * 1_000_000;
        let scope = "project:demo";
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let tmp = tempfile::tempdir().unwrap();
        let store = EvalStore::open(tmp.path(), Custody::SharedUser, IsolationLevel::SandboxOnly).unwrap();
        let kits = Arc::new(std::sync::Mutex::new(crate::rollback::journal::Kits::new()));
        kits.lock()
            .unwrap()
            .submit(
                Cmd::SetChampion {
                    scope: scope.into(),
                    variant: Some(a.clone()),
                    reason: "owner".into(),
                    cause: None,
                    by: "owner".into(),
                    expect_latest_us: None,
                },
                DAY,
            )
            .unwrap();
        // An earlier pass in `auto` put `b` into the controller's store, promoted it and opened its canary.
        kits.lock()
            .unwrap()
            .submit(
                Cmd::RecordVariant {
                    scope: scope.into(),
                    variant: b.clone(),
                    files: 2,
                    bytes: 100,
                    by: "eval".into(),
                },
                DAY,
            )
            .unwrap();
        let decision = crate::gate::GateDecision::Pass {
            reasons: vec!["G2a".into()],
        };
        let hist = crate::monitor::fixture::history(11);
        let mut fake = FakeKits {
            kits: kits.clone(),
            now: 2 * DAY,
            down: false,
            cas: None,
            refuse: false,
        };
        crate::canary::drive(
            &store,
            &mut fake,
            scope,
            Mode::Auto,
            Some(crate::canary::Gated {
                candidate: &b,
                decision: &decision,
                history: &hist,
            }),
            &[],
            &[],
            kordlet_types::TsUs(2 * DAY),
        )
        .unwrap();
        assert_eq!(
            kits.lock().unwrap().pointer(scope).champion.as_deref(),
            Some(b.as_str())
        );

        // The channel is down: the scope is not driven, and the pass still succeeds.
        let mut o = Observer::new(store, Custody::SharedUser).with_kit_channel(Box::new(FakeKits {
            kits: kits.clone(),
            now: 3 * DAY,
            down: true,
            cas: None,
            refuse: false,
        }));
        o.pass(&mut Rows(Vec::new()), 3 * DAY).unwrap();
        assert_eq!(
            kits.lock().unwrap().pointer(scope).champion.as_deref(),
            Some(b.as_str())
        );
        let fact = |o: &Observer| -> Value {
            let key = format!("loop:kits:{scope}");
            let v = o.store().facts(&key).into_iter().find(|(k, _)| *k == key).unwrap().1;
            serde_json::from_str(&v).unwrap()
        };
        assert!(fact(&o)["error"].as_str().unwrap().contains("cannot be read"));

        // With the channel up, the scope (never set to `auto` in this role's journal) rolls back to `a`.
        o.kits = Some(Box::new(FakeKits {
            kits: kits.clone(),
            now: 3 * DAY + 1,
            down: false,
            cas: None,
            refuse: false,
        }));
        o.pass(&mut Rows(Vec::new()), 3 * DAY + 1).unwrap();
        assert_eq!(
            kits.lock().unwrap().pointer(scope).champion.as_deref(),
            Some(a.as_str())
        );
        let note = fact(&o);
        assert_eq!(note["mode"], "observe");
        assert!(note["journaled"].as_u64().unwrap() >= 1, "{note}");
        let last = kits.lock().unwrap().journaled.last().cloned().unwrap();
        assert_eq!(
            last.event.kind(),
            "kit.champion_set",
            "one pointer move, no second event to lose"
        );
        let doc = {
            use kordlet_domain::View;
            kits.lock()
                .unwrap()
                .view
                .entity(kordlet_types::EntityKind::new("kit"), scope)
                .unwrap()
        };
        assert_eq!(
            doc["history"].as_array().unwrap().last().unwrap()["reason"],
            "rolled_back"
        );
        assert_eq!(
            doc["canary"]["phase"], "rolled_back",
            "and it ends the rollout in the same fold"
        );

        // Nothing is left to do on the next pass.
        o.pass(&mut Rows(Vec::new()), 3 * DAY + 2).unwrap();
        assert_eq!(fact(&o)["journaled"], 0);
    }

    // A card that closed recently sits in the gate split for weeks and is never retired in that time; the canary must
    // count it as soon as it is quiet, once.
    #[test]
    fn a_recent_card_reaches_the_canary_once_it_is_quiet_whatever_its_split() {
        let now = 1_800_000_000_000_000;
        let closed = now - DAY_US;
        let id = (0..1_000)
            .map(|n| format!("r{n}"))
            .find(|id| assign_split(id, closed, now) == Split::Gate)
            .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let store = EvalStore::open(tmp.path(), Custody::SharedUser, IsolationLevel::SandboxOnly).unwrap();
        let kits = Arc::new(std::sync::Mutex::new(crate::rollback::journal::Kits::new()));
        let mut o = Observer::new(store, Custody::SharedUser).with_kit_channel(Box::new(FakeKits {
            kits,
            now,
            down: false,
            cas: None,
            refuse: false,
        }));
        let secs = |us: i64| us as f64 / 1e6;
        let mut rows = Rows(vec![
            fields(
                1,
                "run",
                &id,
                serde_json::json!({"project": "demo", "idea": "x", "status": "failed",
                    "created_at": secs(closed - 3_600_000_000), "completed_at": secs(closed)}),
                None,
            ),
            fields(
                2,
                "step",
                &format!("{id}-s"),
                serde_json::json!({"run_id": id, "stage": "implement", "status": "failed",
                    "result": {"ok": false, "error": "tests_failed"}}),
                None,
            ),
        ]);
        let counted = |o: &Observer| -> Value {
            let key = "loop:kits:project:demo";
            serde_json::from_str::<Value>(&o.store().meta(key).unwrap()).unwrap()["counted"].clone()
        };
        o.pass(&mut rows, now).unwrap();
        assert!(o.cards.contains_key(&id), "held in the gate split");
        assert_eq!(counted(&o), 1, "counted for the canary although not retired");
        o.pass(&mut rows, now + QUIET_US).unwrap();
        assert!(o.finished.is_empty(), "queued once: {:?}", o.finished);
        let note: Value = serde_json::from_str(&o.store().meta("loop:kits:project:demo").unwrap()).unwrap();
        assert_eq!(note["at_us"], now, "nothing new to count");
        assert!(o.cards.contains_key(&id));
    }

    // Each finished card goes to the history of the kit that served it, as the controller chose that kit: during a
    // canary the slice's cards to the candidate and the others to the baseline, so a rollback finds the earlier
    // champion's history whole, and a straggler the rolled back candidate served never counts as the champion's.
    // A card is held once: handing it over again replaces its outcome.
    #[test]
    fn kit_histories_keep_each_card_once_under_the_kit_that_served_it() {
        let scope = "project:demo";
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let doc = serde_json::json!({
            "history": [
                {"variant": a, "previous": null, "reason": "owner", "at_us": 0},
                {"variant": b, "previous": a, "reason": "promoted", "at_us": 100},
                {"variant": a, "previous": b, "reason": "rolled_back", "at_us": 200}],
            "canary_history": [
                {"candidate": b, "baseline": a, "pct": 20, "phase": "canary", "at_us": 100},
                {"candidate": b, "baseline": a, "pct": 20, "phase": "rolled_back", "at_us": 200}]});
        let card = |id: &str, started: i64, ok: bool| crate::canary::Finished {
            card_id: id.to_string(),
            started_us: started,
            outcome: crate::monitor::CardOutcome {
                first_pass_ok: ok,
                ..Default::default()
            },
        };
        let before: Vec<_> = (0..10).map(|n| card(&format!("before-{n}"), 50, true)).collect();
        let during: Vec<_> = (0..40).map(|n| card(&format!("during-{n}"), 150, false)).collect();
        let sliced = during
            .iter()
            .filter(|f| kordlet_domain::command::kit::in_slice(&f.card_id, scope, 20))
            .count();
        assert!(sliced > 0 && sliced < during.len());
        let mut h = KitHistories::default();
        h.add(scope, Some(&doc), &before);
        h.add(scope, Some(&doc), &during);
        // The rollback: the baseline's history is whole, the candidate's cards (stragglers too) are its own.
        assert_eq!(h.of(Some(&a)).len(), 10 + during.len() - sliced);
        assert_eq!(h.of(Some(&b)).len(), sliced);
        assert!(h.of(None).is_empty());
        // Handed over again (a failed drive, a restart): held once; a new outcome replaces the old one.
        h.add(scope, Some(&doc), &before);
        let mut retried = card("before-0", 50, false);
        retried.outcome.repair_rounds = 1;
        h.add(scope, Some(&doc), std::slice::from_ref(&retried));
        let of_a = h.of(Some(&a));
        assert_eq!(of_a.len(), 10 + during.len() - sliced);
        assert_eq!(of_a.iter().filter(|o| o.repair_rounds == 1).count(), 1);
        // Bounded per kit; without a kit document the cards are the less specific layers'.
        let many: Vec<_> = (0..300).map(|n| card(&format!("m{n}"), 250, true)).collect();
        h.add(scope, Some(&doc), &many);
        assert_eq!(h.of(Some(&a)).len(), HISTORY_KEPT);
        h.add(scope, None, &[card("lone", 1, true)]);
        assert_eq!(h.of(None).len(), 1);
        // Saved and loaded whole.
        let tmp = tempfile::tempdir().unwrap();
        let store = EvalStore::open(tmp.path(), Custody::SharedUser, IsolationLevel::SandboxOnly).unwrap();
        h.save(&store, scope);
        assert_eq!(KitHistories::load(&store, scope), h);
    }

    // A pass whose drive fails keeps its finished cards for the next one; the histories take them only once the
    // drive succeeded, and a restart neither queues a held card again nor counts it twice.
    #[test]
    fn a_failed_drive_or_a_restart_counts_each_card_once() {
        use kordlet_domain::command::kit::Cmd;
        let now = 1_800_000_000_000_000;
        let scope = "project:demo";
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let tmp = tempfile::tempdir().unwrap();
        let store = EvalStore::open(tmp.path(), Custody::SharedUser, IsolationLevel::SandboxOnly).unwrap();
        let kits = Arc::new(std::sync::Mutex::new(crate::rollback::journal::Kits::new()));
        let setup = [
            Cmd::SetChampion {
                scope: scope.into(),
                variant: Some(a.clone()),
                reason: "owner".into(),
                cause: None,
                by: "owner".into(),
                expect_latest_us: None,
            },
            Cmd::RecordVariant {
                scope: scope.into(),
                variant: b.clone(),
                files: 2,
                bytes: 100,
                by: "eval".into(),
            },
        ];
        for cmd in setup {
            kits.lock().unwrap().submit(cmd, now - 2 * DAY_US).unwrap();
        }
        // An open canary of `b`, from an earlier pass in `auto`.
        let decision = crate::gate::GateDecision::Pass {
            reasons: vec!["G2a".into()],
        };
        let hist = crate::monitor::fixture::history(11);
        let fake = |refuse: bool| FakeKits {
            kits: kits.clone(),
            now,
            down: false,
            cas: None,
            refuse,
        };
        crate::canary::drive(
            &store,
            &mut fake(false),
            scope,
            Mode::Auto,
            Some(crate::canary::Gated {
                candidate: &b,
                decision: &decision,
                history: &hist,
            }),
            &[],
            &[],
            kordlet_types::TsUs(now - DAY_US),
        )
        .unwrap();
        let closed = now - DAY_US / 2;
        let id = (0..1_000)
            .map(|n| format!("r{n}"))
            .find(|id| assign_split(id, closed, now) == Split::Gate)
            .unwrap();
        let secs = |us: i64| us as f64 / 1e6;
        let rows = || {
            Rows(vec![
                fields(
                    1,
                    "run",
                    &id,
                    serde_json::json!({"project": "demo", "idea": "x", "status": "failed",
                        "created_at": secs(closed - 3_600_000_000), "completed_at": secs(closed)}),
                    None,
                ),
                fields(
                    2,
                    "step",
                    &format!("{id}-s"),
                    serde_json::json!({"run_id": id, "stage": "implement", "status": "failed",
                        "result": {"ok": false, "error": "tests_failed"}}),
                    None,
                ),
            ])
        };
        let held = |store: &EvalStore| -> usize {
            KitHistories::load(store, scope)
                .kits
                .iter()
                .map(|h| h.cards.len())
                .sum()
        };
        // The scope left `auto`: the rollback's command is refused, the drive fails, the card waits.
        let mut o = Observer::new(store, Custody::SharedUser).with_kit_channel(Box::new(fake(true)));
        o.pass(&mut rows(), now).unwrap();
        assert_eq!(o.finished.get(scope).map(Vec::len), Some(1), "kept for the next pass");
        assert_eq!(held(o.store()), 0, "not counted while the drive failed");
        let note: Value = serde_json::from_str(&o.store().meta(&format!("loop:kits:{scope}")).unwrap()).unwrap();
        assert!(note["error"].is_string(), "{note}");
        o.pass(&mut rows(), now + 1).unwrap();
        assert_eq!(o.finished.get(scope).map(Vec::len), Some(1), "still once");
        // The controller takes it now: counted once.
        o.kits = Some(Box::new(fake(false)));
        o.pass(&mut rows(), now + 2).unwrap();
        assert!(o.finished.is_empty());
        assert_eq!(held(o.store()), 1);
        // A restart over the same store: the held card is not queued again.
        drop(o);
        let store = EvalStore::open(tmp.path(), Custody::SharedUser, IsolationLevel::SandboxOnly).unwrap();
        let mut o = Observer::new(store, Custody::SharedUser).with_kit_channel(Box::new(fake(false)));
        assert!(o.canary_queued.contains_key(&id), "the queued set is kept");
        o.pass(&mut rows(), now + 3).unwrap();
        assert!(o.finished.is_empty(), "{:?}", o.finished);
        assert_eq!(held(o.store()), 1);
    }

    // In `auto`, a card the candidate served is counted by the rollout once: a restart of the role neither queues it
    // again nor counts it twice, and when it finishes again with another outcome, that outcome replaces the first.
    #[test]
    fn a_candidate_card_is_counted_by_the_rollout_once_across_a_restart_and_a_second_finish() {
        use kordlet_domain::command::kit::Cmd;
        let now = 1_800_000_000_000_000;
        let scope = "project:demo";
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let tmp = tempfile::tempdir().unwrap();
        let store = auto_store(tmp.path(), scope);
        store.record_fact(&format!("loop:mode:{scope}"), "auto").unwrap();
        let kits = Arc::new(std::sync::Mutex::new(crate::rollback::journal::Kits::new()));
        for cmd in [
            Cmd::SetChampion {
                scope: scope.into(),
                variant: Some(a.clone()),
                reason: "owner".into(),
                cause: None,
                by: "owner".into(),
                expect_latest_us: None,
            },
            Cmd::RecordVariant {
                scope: scope.into(),
                variant: b.clone(),
                files: 2,
                bytes: 100,
                by: "eval".into(),
            },
        ] {
            kits.lock().unwrap().submit(cmd, now - 30 * DAY_US).unwrap();
        }
        let fake_at = |now: i64| FakeKits {
            kits: kits.clone(),
            now,
            down: false,
            cas: None,
            refuse: false,
        };
        let fake = || fake_at(now);
        let decision = crate::gate::GateDecision::Pass {
            reasons: vec!["G2a".into()],
        };
        let hist = crate::monitor::fixture::history(11);
        crate::canary::drive(
            &store,
            &mut fake_at(now - DAY_US),
            scope,
            Mode::Auto,
            Some(crate::canary::Gated {
                candidate: &b,
                decision: &decision,
                history: &hist,
            }),
            &[],
            &[],
            kordlet_types::TsUs(now - DAY_US),
        )
        .unwrap();
        // The scope's volume: a hundred finished cards with accepted work over the last weeks, so the power test the
        // role measures itself passes and `auto` is served.
        let secs = |us: i64| us as f64 / 1e6;
        let card_rows = |seq: i64, id: &str, created: i64, closed: i64, ok: bool| {
            let result = if ok {
                serde_json::json!({"ok": true, "data": {"git": {"base_commit": "c".repeat(40), "head": "d".repeat(40),
                    "changed_files": ["src/a.rs", "tests/a_test.rs"]}}})
            } else {
                serde_json::json!({"ok": false, "error": "tests_failed"})
            };
            vec![
                fields(
                    seq,
                    "run",
                    id,
                    serde_json::json!({"project": "demo", "idea": format!("Build {id}"),
                        "status": if ok { "completed" } else { "failed" },
                        "created_at": secs(created), "completed_at": secs(closed),
                        "oracle_checks": [{"name": "t", "fail_to_pass": true, "accepted_runs": [true, true, true],
                            "base_passed": false}]}),
                    None,
                ),
                fields(
                    seq + 1,
                    "step",
                    &format!("{id}-i"),
                    serde_json::json!({"run_id": id, "stage": "implement",
                        "status": if ok { "succeeded" } else { "failed" }, "cycle": 0,
                        "started_at": secs(created + 60_000_000), "completed_at": secs(closed - 60_000_000),
                        "result": result}),
                    None,
                ),
            ]
        };
        let mut rows: Vec<JournalRow> = Vec::new();
        for n in 0..100i64 {
            let closed = now - 2 * DAY_US - (n % 20) * DAY_US - n * 60_000_000;
            rows.extend(card_rows(
                2 * n + 1,
                &format!("hist-{n}"),
                closed - 7_200_000_000,
                closed,
                true,
            ));
        }
        let id = (0..1_000)
            .map(|n| format!("live-{n}"))
            .find(|id| kordlet_domain::command::kit::in_slice(id, scope, 20))
            .unwrap();
        let created = now - DAY_US / 2;
        rows.extend(card_rows(1_001, &id, created, created + 1_800_000_000, true));
        let rollout = |o: &Observer| -> Value {
            serde_json::from_str(&o.store().meta(&format!("loop:rollout:{scope}")).unwrap()).unwrap()
        };
        let counted_of = |r: &Value| -> Vec<Value> {
            r["counted"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|c| c[0] == serde_json::json!(id))
                .cloned()
                .collect()
        };
        let mut o = Observer::new(store, Custody::Isolated).with_kit_channel(Box::new(fake()));
        o.pass(&mut Rows(rows.clone()), now).unwrap();
        assert_eq!(o.learning_mode(scope), Mode::Auto, "{:?}", o.effective_mode(scope));
        let r = rollout(&o);
        assert_eq!(r["canary_cards"], 1, "{r}");
        assert_eq!(counted_of(&r).len(), 1);
        // A restart: the card is not queued again, and the rollout still counts it once.
        drop(o);
        let store = EvalStore::open(tmp.path(), Custody::Isolated, IsolationLevel::OsUser).unwrap();
        let mut o = Observer::new(store, Custody::Isolated).with_kit_channel(Box::new(fake()));
        o.pass(&mut Rows(rows.clone()), now + 1).unwrap();
        assert!(o.finished.is_empty(), "not queued again: {:?}", o.finished);
        let r = rollout(&o);
        assert_eq!(r["canary_cards"], 1, "{r}");
        assert_eq!(counted_of(&r).len(), 1);
        // The card is reopened and fails: its final outcome replaces the first, still one card.
        rows.extend(card_rows(2_001, &id, created, created + 3_600_000_000, false));
        o.pass(&mut Rows(rows), now + QUIET_US + 2).unwrap();
        let r = rollout(&o);
        assert_eq!(r["canary_cards"], 1, "{r}");
        let counted = counted_of(&r);
        assert_eq!(counted.len(), 1);
        assert_eq!(counted[0][1]["failed"], true, "the final outcome: {counted:?}");
    }

    // The role reports each observed scope's power test to the controller, which decides the owner's `auto` on it:
    // once per change, read by the same rule and against the same target as the eval plane's own.
    #[test]
    fn the_role_reports_its_power_test_to_the_controller_once_per_change() {
        use kordlet_domain::command::kit::{POWER_TARGET, power_at_volume, power_evidence};
        assert_eq!(POWER_TARGET, crate::gate::POWER_TARGET);
        for (points, volume) in [
            (vec![(12, 0.3), (60, 0.85)], 59.9),
            (vec![(12, 0.3), (60, 0.85)], 60.0),
            (vec![(12, 0.3)], 0.0),
            (vec![(12, 0.3), (24, f64::NAN)], 30.0),
        ] {
            let ours = crate::modes::PowerEvidence {
                points: points.clone(),
                volume,
            };
            assert_eq!(
                power_at_volume(&points, volume),
                ours.at_volume(),
                "{points:?} at {volume}"
            );
        }
        let now = 1_800_000_000_000_000;
        let tmp = tempfile::tempdir().unwrap();
        let store = EvalStore::open(tmp.path(), Custody::SharedUser, IsolationLevel::SandboxOnly).unwrap();
        let kits = Arc::new(std::sync::Mutex::new(crate::rollback::journal::Kits::new()));
        let mut o = Observer::new(store, Custody::SharedUser).with_kit_channel(Box::new(FakeKits {
            kits: kits.clone(),
            now,
            down: false,
            cas: None,
            refuse: false,
        }));
        let secs = |us: i64| us as f64 / 1e6;
        let closed = now - 2 * DAY_US;
        let mut rows = Rows(vec![
            fields(
                1,
                "run",
                "r1",
                serde_json::json!({"project": "demo", "idea": "x", "status": "completed",
                    "created_at": secs(closed - 3_600_000_000), "completed_at": secs(closed)}),
                None,
            ),
            fields(
                2,
                "step",
                "r1-s",
                serde_json::json!({"run_id": "r1", "stage": "implement", "status": "succeeded",
                    "result": {"ok": true, "data": {"git": {"base_commit": "c".repeat(40), "head": "d".repeat(40),
                        "changed_files": ["src/a.rs", "tests/a_test.rs"]}}}}),
                None,
            ),
        ]);
        o.pass(&mut rows, now).unwrap();
        let reported = |kits: &Arc<std::sync::Mutex<crate::rollback::journal::Kits>>| {
            power_evidence(&kits.lock().unwrap().view, "project:demo")
        };
        let stored = crate::modes::PowerEvidence::from_store(o.store(), "project:demo").expect("measured");
        let (points, _) = reported(&kits).expect("reported to the controller");
        assert_eq!(points, stored.points);
        let events = kits.lock().unwrap().journaled.len();
        o.pass(&mut rows, now + OBSERVE_ALL_US).unwrap();
        assert_eq!(
            kits.lock().unwrap().journaled.len(),
            events,
            "unchanged: not reported again"
        );
        // New numbers with the same verdict wait for the hour; a flipped verdict is reported at once.
        let evidence = |store: &EvalStore, points: &[(u64, f64)], volume: f64| {
            store.record_power_curve("project:demo", points).unwrap();
            let observed = Observed {
                replay_per_window: volume,
                ..Observed::default()
            };
            store.record_observed("project:demo", &observed).unwrap();
        };
        let reported_at = |kits: &Arc<std::sync::Mutex<crate::rollback::journal::Kits>>| {
            use kordlet_domain::View;
            kits.lock()
                .unwrap()
                .view
                .entity(
                    kordlet_types::EntityKind::new(kordlet_domain::command::kit::POWER_KIND),
                    "project:demo",
                )
                .and_then(|d| d["at_us"].as_i64())
        };
        let first = reported_at(&kits);
        evidence(o.store(), &[(12, 0.3), (24, 0.5)], 30.0);
        o.kits = Some(Box::new(FakeKits {
            kits: kits.clone(),
            now: now + 10 * 60_000_000,
            down: false,
            cas: None,
            refuse: false,
        }));
        o.report_power(now + 10 * 60_000_000);
        assert_eq!(reported_at(&kits), first, "same verdict within the hour: not yet");
        o.kits = Some(Box::new(FakeKits {
            kits: kits.clone(),
            now: now + POWER_REPORT_EVERY_US + 1,
            down: false,
            cas: None,
            refuse: false,
        }));
        o.report_power(now + POWER_REPORT_EVERY_US + 1);
        assert_eq!(
            reported_at(&kits),
            Some(now + POWER_REPORT_EVERY_US + 1),
            "an hour on: reported"
        );
        assert_eq!(
            power_evidence(&kits.lock().unwrap().view, "project:demo").unwrap().1,
            30.0
        );
        // The verdict flips a minute later: reported at once.
        evidence(o.store(), &[(12, 0.3), (24, 0.9)], 30.0);
        let flip = now + POWER_REPORT_EVERY_US + 60_000_000;
        o.kits = Some(Box::new(FakeKits {
            kits: kits.clone(),
            now: flip,
            down: false,
            cas: None,
            refuse: false,
        }));
        o.report_power(flip);
        assert_eq!(reported_at(&kits), Some(flip), "a flipped verdict: reported at once");
        let fact: Value =
            serde_json::from_str(&o.store().meta(&format!("{POWER_REPORTED_FACT}project:demo")).unwrap()).unwrap();
        assert_eq!(fact["passes"], true);
    }

    #[test]
    fn finished_cards_waiting_for_their_canary_survive_a_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let store = EvalStore::open(tmp.path(), Custody::SharedUser, IsolationLevel::SandboxOnly).unwrap();
        let card = crate::canary::Finished {
            card_id: "card-1".into(),
            started_us: 5,
            outcome: crate::monitor::CardOutcome {
                failed: true,
                repair_rounds: 2,
                ..Default::default()
            },
        };
        save_finished(&store, "project:demo", Some(std::slice::from_ref(&card)));
        let o = Observer::new(store, Custody::SharedUser);
        assert_eq!(o.finished.get("project:demo"), Some(&vec![card]));
        save_finished(o.store(), "project:demo", None);
        assert!(load_finished(o.store()).is_empty(), "counted cards are not held again");
    }

    /// A source over fixed rows, for the pure tests.
    struct Rows(Vec<JournalRow>);

    impl JournalSource for Rows {
        fn after(&mut self, seq: i64, limit: usize) -> Result<Vec<JournalRow>, String> {
            Ok(self.0.iter().filter(|r| r.seq > seq).take(limit).cloned().collect())
        }
    }

    fn fields(seq: i64, kind: &str, id: &str, set: Value, cause: Option<&str>) -> JournalRow {
        JournalRow {
            seq,
            ts_us: seq,
            kind: format!("{kind}.fields_set"),
            stream: format!("{kind}:{id}"),
            cause: cause.map(str::to_string),
            payload: serde_json::json!({"kind": kind, "id": id, "set": set, "unset": []}),
        }
    }

    // The role keeps a finished card's routed steps per scope and records the builtin table's replay on them as a
    // loop fact, at most hourly, without a kit channel: observe level, nothing promoted.
    #[test]
    fn the_role_records_the_routing_replay_per_scope_at_most_hourly() {
        let tmp = tempfile::tempdir().unwrap();
        let store = EvalStore::open(tmp.path(), Custody::SharedUser, IsolationLevel::SandboxOnly).unwrap();
        let mut o = Observer::new(store, Custody::SharedUser);
        let cand = |id: &str, provider: &str| {
            serde_json::json!({"id": id, "executor": id, "provider": provider, "model": "unknown",
                "account": "unknown", "node": "unknown"})
        };
        let route = serde_json::json!({"role": "lead", "pinned": false, "explored": false,
            "decision": {"candidates": [cand("claude", "claude-code"), cand("codex", "codex")],
                "propensities": [0.975, 0.025], "chosen": 0, "policy_version": "builtin-1"},
            "outcomes": [{"attempt": 0, "outcome": "lost", "route": "claude"},
                {"attempt": 1, "outcome": "succeeded", "route": "claude"}]});
        let mut rows = Rows(vec![
            fields(
                1,
                "run",
                "r1",
                serde_json::json!({"project": "demo", "idea": "x", "status": "completed",
                    "updated_at": 1_700_000_000}),
                None,
            ),
            fields(
                2,
                "step",
                "s1",
                serde_json::json!({"run_id": "r1", "stage": "implement", "status": "succeeded",
                    "role_route": route}),
                None,
            ),
        ]);
        let now = 1_800_000_000_000_000;
        o.pass(&mut rows, now).unwrap();
        let fact = |o: &Observer| -> Value {
            serde_json::from_str(&o.store().meta("loop:routing_replay:project:demo").unwrap()).unwrap()
        };
        let first = fact(&o);
        assert_eq!(first["at_us"], now);
        assert_eq!(first["decisions"], 1);
        assert_eq!(first["builtin"]["n"], 1);
        assert_eq!(
            first["builtin"]["verdict"], "inconclusive",
            "one decision is far below the ESS floor"
        );
        assert_eq!(
            first["builtin"]["logged_value"], 1.0,
            "the lost attempt is left out, not a zero"
        );
        // Within the hour the replay is not repeated, also by a fresh observer after a restart.
        o.pass(&mut rows, now + 60_000_000).unwrap();
        assert_eq!(fact(&o)["at_us"], now);
        let store = EvalStore::open(tmp.path(), Custody::SharedUser, IsolationLevel::SandboxOnly).unwrap();
        let mut o = Observer::new(store, Custody::SharedUser);
        o.pass(&mut rows, now + 120_000_000).unwrap();
        assert_eq!(fact(&o)["at_us"], now);
        assert_eq!(fact(&o)["decisions"], 1, "the log survived the restart");
        o.pass(&mut rows, now + OBSERVE_ALL_US + 120_000_000).unwrap();
        assert_eq!(fact(&o)["at_us"], now + OBSERVE_ALL_US + 120_000_000);
        assert!(o.store().facts("loop:kits:").is_empty(), "no kit command, no canary");
    }

    #[test]
    fn shadow_and_auto_are_refused_on_a_shared_host_and_off_skips_the_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let store = EvalStore::open(tmp.path(), Custody::SharedUser, IsolationLevel::SandboxOnly).unwrap();
        let mut o = Observer::new(store, Custody::SharedUser);
        let mode = |seq: i64, scope: &str, m: &str| JournalRow {
            seq,
            ts_us: seq,
            kind: "eval.mode_set".into(),
            stream: format!("eval:mode:{scope}"),
            cause: None,
            payload: serde_json::json!({"scope": scope, "mode": m, "previous": "off", "custody": "isolated",
                "by": "owner", "at_us": seq}),
        };
        let done =
            serde_json::json!({"project": "quiet", "idea": "x", "status": "failed", "updated_at": 1_700_000_000});
        let mut rows = Rows(vec![
            mode(1, "project:demo", "shadow"),
            mode(2, "project:other", "auto"),
            mode(3, "project:quiet", "off"),
            fields(4, "run", "r1", done, None),
            fields(
                5,
                "step",
                "s1",
                serde_json::json!({"run_id": "r1", "stage": "implement", "status": "failed",
                "result": {"ok": false, "error": "tests_failed"}}),
                None,
            ),
        ]);
        o.pass(&mut rows, 1_800_000_000_000_000).unwrap();
        for scope in ["project:demo", "project:other"] {
            let (m, why) = o.effective_mode(scope);
            assert_eq!(m, Mode::Observe);
            assert!(why.unwrap().contains("refused, custody isolation is shared_user"));
        }
        assert_eq!(
            o.effective_mode("project:fresh"),
            (Mode::Observe, None),
            "observe from the flip"
        );
        assert_eq!(o.effective_mode("project:quiet").0, Mode::Off);
        assert!(
            o.store()
                .cases("project:quiet", crate::store::ALL_SPLITS)
                .unwrap()
                .is_empty(),
            "an off scope is skipped"
        );
        assert!(!tmp.path().join("gate").exists() && !tmp.path().join("sealed").exists());
        assert_eq!(o.store().proposal_count().unwrap(), 0);
    }

    /// The fake provider's subscription account, ten minutes before its five-hour reset with 40% used: surplus.
    fn lab_account(now_us: i64) -> Value {
        serde_json::json!({"id": "lab", "provider": "fake", "harness": "fake", "cost_basis": "subscription",
            "owner_reserve_pct": 15.0, "windows": {"five_hour": {"utilization_pct": 40.0,
                "reset_at": now_us / 1_000_000 + 600, "reservations": {}}}})
    }

    /// A journal another process appends to while the role reads it.
    struct Shared(Arc<std::sync::Mutex<Vec<JournalRow>>>);

    impl JournalSource for Shared {
        fn after(&mut self, seq: i64, limit: usize) -> Result<Vec<JournalRow>, String> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.seq > seq)
                .take(limit)
                .cloned()
                .collect())
        }
    }

    /// A model whose first turn reads the weaknesses while the controller queues a production step of its harness.
    struct BusyFleet {
        journal: Arc<std::sync::Mutex<Vec<JournalRow>>>,
        turns: std::sync::atomic::AtomicUsize,
    }

    impl crate::improver::ImproverModel for BusyFleet {
        fn id(&self) -> String {
            "fake/busy".into()
        }
        fn turn(
            &self,
            _: &str,
            _: &[kordlet_exec::apiloop::engine::Message],
            _: &[(&'static str, Value)],
        ) -> Result<kordlet_exec::apiloop::engine::ModelTurn, String> {
            let n = self.turns.fetch_add(1, Ordering::SeqCst);
            let mut journal = self.journal.lock().unwrap();
            let seq = journal.last().map_or(1, |r| r.seq + 1);
            journal.push(fields(
                seq,
                "step",
                "prod-1",
                serde_json::json!({"run_id": "live-1", "stage": "implement", "harness": "fake", "status": "queued"}),
                None,
            ));
            Ok(kordlet_exec::apiloop::engine::ModelTurn {
                text: String::new(),
                tool_calls: vec![kordlet_exec::apiloop::engine::ToolCall {
                    id: format!("c{n}"),
                    name: "trace_list".into(),
                    input: serde_json::json!({"path": "/weaknesses"}),
                }],
                truncated: false,
            })
        }
    }

    /// A model that reads the weaknesses every turn and reports ten million input tokens for it.
    struct Hungry {
        turns: std::sync::atomic::AtomicUsize,
    }

    impl crate::improver::ImproverModel for Hungry {
        fn id(&self) -> String {
            "fake/hungry".into()
        }
        fn turn(
            &self,
            _: &str,
            _: &[kordlet_exec::apiloop::engine::Message],
            _: &[(&'static str, Value)],
        ) -> Result<kordlet_exec::apiloop::engine::ModelTurn, String> {
            let n = self.turns.fetch_add(1, Ordering::SeqCst);
            Ok(kordlet_exec::apiloop::engine::ModelTurn {
                text: String::new(),
                tool_calls: vec![kordlet_exec::apiloop::engine::ToolCall {
                    id: format!("c{n}"),
                    name: "trace_list".into(),
                    input: serde_json::json!({"path": "/weaknesses"}),
                }],
                truncated: false,
            })
        }
        fn last_usage(&self) -> Option<crate::improver::Usage> {
            Some(crate::improver::Usage {
                input_tokens: 10_000_000,
                output_tokens: 0,
                cost_usd: None,
            })
        }
    }

    #[test]
    fn an_improver_session_stops_at_its_surplus_share_and_a_second_scope_finds_it_spent() {
        let now = 1_800_000_000_000_000;
        let tmp = tempfile::tempdir().unwrap();
        let store = EvalStore::open(tmp.path(), Custody::Isolated, IsolationLevel::OsUser).unwrap();
        let mode = |seq: i64, scope: &str| JournalRow {
            seq,
            ts_us: seq,
            kind: "eval.mode_set".into(),
            stream: format!("eval:mode:{scope}"),
            cause: None,
            payload: serde_json::json!({"scope": scope, "mode": "shadow", "previous": "observe",
                "custody": "isolated", "by": "owner", "at_us": seq}),
        };
        let failed = |seq: i64, run: &str, project: &str| {
            vec![
                fields(
                    seq,
                    "run",
                    run,
                    serde_json::json!({"project": project, "idea": "x", "status": "failed",
                        "updated_at": 1_700_000_000}),
                    None,
                ),
                fields(
                    seq + 1,
                    "step",
                    &format!("{run}-s"),
                    serde_json::json!({"run_id": run, "stage": "implement", "status": "failed",
                        "result": {"ok": false, "error": "tests_failed"}}),
                    None,
                ),
            ]
        };
        let mut rows = vec![
            fields(1, "account", "lab", lab_account(now), None),
            mode(2, "project:a"),
            mode(3, "project:b"),
        ];
        rows.extend(failed(4, "r1", "a"));
        rows.extend(failed(6, "r2", "b"));
        let model = Arc::new(Hungry {
            turns: Default::default(),
        });
        let mut o = Observer::new(store, Custody::Isolated).with_improver_model(model.clone());
        o.pass(&mut Rows(rows), now).unwrap();
        // One turn ran; it used far more than the share, so the session stopped before the next one.
        assert_eq!(model.turns.load(Ordering::SeqCst), 1);
        let fact = |scope: &str| -> Value {
            serde_json::from_str(&o.store().meta(&format!("loop:improver:{scope}")).unwrap()).unwrap()
        };
        let a = fact("project:a");
        assert_eq!(a["last"], crate::budget::BUDGET_STOP, "{a}");
        assert_eq!(a["budget_stops"].as_u64(), Some(1));
        assert!(a["at_us"].as_i64().is_some(), "not tried again before the interval");
        let budget = a["budget"]["pct"].as_f64().unwrap();
        assert!(budget > 0.0 && budget <= 30.0, "{a}");
        assert!(a["budget"]["spent_pct"].as_f64().unwrap() >= budget, "{a}");
        // The second scope's session would spend the same window, which the readings do not show spent yet: it waits.
        let b = fact("project:b");
        assert!(
            b["last"]
                .as_str()
                .unwrap()
                .contains("earlier eval sessions spent the surplus of lab"),
            "{b}"
        );
        assert_eq!(o.store().proposal_count().unwrap(), 0);
    }

    #[test]
    fn an_improver_session_yields_its_account_when_a_production_step_becomes_ready() {
        let now = 1_800_000_000_000_000;
        let tmp = tempfile::tempdir().unwrap();
        let store = EvalStore::open(tmp.path(), Custody::Isolated, IsolationLevel::OsUser).unwrap();
        let journal = Arc::new(std::sync::Mutex::new(vec![
            fields(1, "account", "lab", lab_account(now), None),
            JournalRow {
                seq: 2,
                ts_us: 2,
                kind: "eval.mode_set".into(),
                stream: "eval:mode:project:demo".into(),
                cause: None,
                payload: serde_json::json!({"scope": "project:demo", "mode": "shadow", "previous": "observe",
                    "custody": "isolated", "by": "owner", "at_us": 2}),
            },
            fields(
                3,
                "run",
                "r1",
                serde_json::json!({"project": "demo", "idea": "x", "status": "failed", "updated_at": 1_700_000_000}),
                None,
            ),
            fields(
                4,
                "step",
                "r1-s",
                serde_json::json!({"run_id": "r1", "stage": "implement", "status": "failed",
                    "result": {"ok": false, "error": "tests_failed"}}),
                None,
            ),
        ]));
        let model = Arc::new(BusyFleet {
            journal: journal.clone(),
            turns: Default::default(),
        });
        let mut o = Observer::new(store, Custody::Isolated).with_improver_model(model.clone());
        let mut source = Shared(journal.clone());
        o.pass(&mut source, now).unwrap();
        // One turn ran; before the second, the probe read the queued step from the journal and the session yielded.
        assert_eq!(model.turns.load(Ordering::SeqCst), 1);
        let fact: Value = serde_json::from_str(&o.store().meta("loop:improver:project:demo").unwrap()).unwrap();
        assert_eq!(fact["yielded"].as_u64(), Some(1), "{fact}");
        assert_eq!(fact["last"], crate::budget::YIELDED);
        assert_eq!(fact["account"], "lab");
        assert!(fact.get("at_us").is_none(), "tried again once production is served");
        assert_eq!(o.store().proposal_count().unwrap(), 0);
        // A later pass that observes the scope again has folded the queued step: no session starts while it waits.
        o.pass(&mut source, now + OBSERVE_ALL_US).unwrap();
        assert_eq!(model.turns.load(Ordering::SeqCst), 1);
        let fact: Value = serde_json::from_str(&o.store().meta("loop:improver:project:demo").unwrap()).unwrap();
        assert!(
            fact["last"]
                .as_str()
                .unwrap()
                .contains("a production step waits for every account of fake"),
            "{fact}"
        );
    }

    #[test]
    fn the_improver_never_runs_in_observe_or_off_and_runs_in_shadow_only_with_a_model() {
        use crate::improver::tests::{GUARD, Scripted};
        let mode = |seq: i64, scope: &str, m: &str| JournalRow {
            seq,
            ts_us: seq,
            kind: "eval.mode_set".into(),
            stream: format!("eval:mode:{scope}"),
            cause: None,
            payload: serde_json::json!({"scope": scope, "mode": m, "previous": "observe", "custody": "isolated",
                "by": "owner", "at_us": seq}),
        };
        let failed = |seq: i64, run: &str, project: &str| {
            vec![
                fields(
                    seq,
                    "run",
                    run,
                    serde_json::json!({"project": project, "idea": "x", "status": "failed",
                        "updated_at": 1_700_000_000}),
                    None,
                ),
                fields(
                    seq + 1,
                    "step",
                    &format!("{run}-s"),
                    serde_json::json!({"run_id": run, "stage": "implement", "status": "failed",
                        "result": {"ok": false, "error": "tests_failed"}}),
                    None,
                ),
            ]
        };
        let now = 1_800_000_000_000_000;
        let improver_fact = |o: &Observer, scope: &str| -> Value {
            o.store()
                .meta(&format!("loop:improver:{scope}"))
                .map(|t| serde_json::from_str(&t).unwrap())
                .unwrap_or(Value::Null)
        };
        let root = crate::improver::builtin_root();
        let script = || {
            Arc::new(Scripted::new(vec![(
                "kit_propose",
                serde_json::json!({"parent": root, "operator": "guardrail.add",
                    "patch": [{"path": "guardrails.md", "content": GUARD}],
                    "hypothesis": "Checking the test command first avoids tests_failed.",
                    "weakness": "failure:implement.tests_failed"}),
            )]))
        };

        // Observe and off: a model is configured and never asked.
        let tmp = tempfile::tempdir().unwrap();
        let store = EvalStore::open(tmp.path(), Custody::Isolated, IsolationLevel::OsUser).unwrap();
        let model = script();
        let mut o = Observer::new(store, Custody::Isolated).with_improver_model(model.clone());
        let mut rows = vec![mode(1, "project:quiet", "off")];
        rows.extend(failed(2, "r1", "demo"));
        rows.extend(failed(4, "r2", "quiet"));
        o.pass(&mut Rows(rows), now).unwrap();
        assert_eq!(o.learning_mode("project:demo"), Mode::Observe);
        assert_eq!(model.turns(), 0, "observe never runs the improver");
        assert_eq!(improver_fact(&o, "project:demo"), Value::Null);
        assert_eq!(improver_fact(&o, "project:quiet"), Value::Null);
        assert_eq!(o.store().proposal_count().unwrap(), 0);

        // Shadow on an isolated host with a model, before the provider's account is known: the session waits, since
        // evals spend an account's surplus only.
        let mut rows = failed(6, "r2b", "demo");
        rows.push(mode(8, "project:demo", "shadow"));
        o.pass(&mut Rows(rows), now).unwrap();
        assert_eq!(model.turns(), 0);
        let fact = improver_fact(&o, "project:demo");
        assert!(
            fact["last"]
                .as_str()
                .unwrap()
                .starts_with("waiting: no account of fake"),
            "{fact}"
        );
        assert!(
            fact.get("at_us").is_none(),
            "tried again when the scope is next observed"
        );

        // With the account and its surplus: one session, one proposal in the store.
        let mut rows = vec![fields(9, "account", "lab", lab_account(now), None)];
        rows.push(mode(10, "project:demo", "shadow"));
        rows.extend(failed(11, "r3", "demo"));
        o.pass(&mut Rows(rows), now + 1).unwrap();
        assert_eq!(o.learning_mode("project:demo"), Mode::Shadow);
        assert_eq!(model.turns(), 1);
        assert_eq!(o.store().proposal_count().unwrap(), 1);
        let fact = improver_fact(&o, "project:demo");
        assert_eq!(
            (fact["sessions"].as_u64(), fact["proposals"].as_u64()),
            (Some(1), Some(1)),
            "{fact}"
        );
        // Not again before the interval.
        o.pass(&mut Rows(failed(20, "r4", "demo")), now + 2).unwrap();
        assert_eq!(model.turns(), 1);

        // Shadow without a model: skipped and counted.
        let tmp = tempfile::tempdir().unwrap();
        let store = EvalStore::open(tmp.path(), Custody::Isolated, IsolationLevel::OsUser).unwrap();
        let mut o = Observer::new(store, Custody::Isolated);
        let mut rows = vec![mode(1, "project:demo", "shadow")];
        rows.extend(failed(2, "r1", "demo"));
        o.pass(&mut Rows(rows), now).unwrap();
        let fact = improver_fact(&o, "project:demo");
        assert_eq!(fact["skipped_no_model"].as_u64(), Some(1), "{fact}");
        let observed = o
            .store()
            .report()
            .unwrap()
            .into_iter()
            .find(|r| r.scope == "project:demo")
            .unwrap();
        let observed = observed.observed.unwrap();
        assert_eq!(observed.skipped_model_steps, observed.weaknesses + 1);
        assert_eq!(o.store().proposal_count().unwrap(), 0);

        // Shadow on a shared host: refused, so the improver never runs.
        let tmp = tempfile::tempdir().unwrap();
        let store = EvalStore::open(tmp.path(), Custody::SharedUser, IsolationLevel::SandboxOnly).unwrap();
        let model = script();
        let mut o = Observer::new(store, Custody::SharedUser).with_improver_model(model.clone());
        let mut rows = vec![mode(1, "project:demo", "shadow")];
        rows.extend(failed(2, "r1", "demo"));
        o.pass(&mut Rows(rows), now).unwrap();
        assert_eq!(o.learning_mode("project:demo"), Mode::Observe);
        assert_eq!(model.turns(), 0);
        assert_eq!(o.store().proposal_count().unwrap(), 0);
    }

    #[test]
    fn observe_stores_each_scopes_power_curve_and_decides_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let store = EvalStore::open(tmp.path(), Custody::SharedUser, IsolationLevel::SandboxOnly).unwrap();
        let mut o = Observer::new(store, Custody::SharedUser);
        let done = serde_json::json!({"project": "demo", "idea": "x", "status": "failed", "updated_at": 1_700_000_000});
        let mut rows = Rows(vec![
            fields(1, "run", "r1", done, None),
            fields(
                2,
                "step",
                "s1",
                serde_json::json!({"run_id": "r1", "stage": "implement", "status": "failed",
                "result": {"ok": false, "error": "tests_failed"}}),
                None,
            ),
        ]);
        o.pass(&mut rows, 1_800_000_000_000_000).unwrap();
        let report = o.store().report().unwrap();
        let demo = report
            .iter()
            .find(|r| r.scope == "project:demo")
            .expect("the scope is observed");
        let observed = demo.observed.as_ref().unwrap();
        let curve = crate::gate::power_test(&crate::gate::ScopeVolume {
            min_cases: observed.min_cases,
            per_window: observed.replay_per_window,
            cases_per_card: observed.replay_cases_per_card,
        });
        assert!(observed.replay_cases_per_card >= 1.0);
        assert!(!demo.power_curve.is_empty());
        assert_eq!(
            demo.power_curve, curve.points,
            "the stored curve is the power test's at the observed volume"
        );
        assert!(
            demo.power_curve.windows(2).all(|w| w[0].1 <= w[1].1),
            "{:?}",
            demo.power_curve
        );
        assert_eq!(observed.mode, "observe");
        assert_eq!((demo.proposed, demo.decided, demo.passed), (0, 0, 0));
        assert_eq!(o.store().proposal_count().unwrap(), 0);
        assert!(o.store().facts("loop:gate_shot:").is_empty(), "no gate shot taken");
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A stand-in for the worker's verifier lane (this crate cannot depend on it): measures the oracle on the
    /// synthetic mirror with git and `sh`, three runs on the accepted commit and one on the base with the test file in
    /// place. The first `fail` measurements fail, as a missing toolchain would.
    struct SyntheticLane {
        mirror: PathBuf,
        work: PathBuf,
        fail: u32,
        calls: u32,
        /// Whether the lane can measure (its canary passed); shared so a test can flip it.
        ready: Arc<AtomicBool>,
    }

    impl OracleLane for SyntheticLane {
        fn ready(&mut self) -> Result<(), String> {
            if self.ready.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err("the worker's last canary failed".into())
            }
        }

        fn measure(
            &mut self,
            r: &crate::replay::runner::OracleRequest,
        ) -> Result<Vec<crate::corpus::admit::CheckResult>, String> {
            self.calls += 1;
            if self.calls <= self.fail {
                return Err("the toolchain is missing".into());
            }
            let run = |dir: &Path, f: &str| {
                std::process::Command::new("sh")
                    .arg(f)
                    .current_dir(dir)
                    .status()
                    .unwrap()
                    .success()
            };
            let checkout = |rev: &str, name: &str| {
                let dir = self.work.join(format!("{name}-{}", self.calls));
                git(
                    &self.work,
                    &[
                        "clone",
                        "-q",
                        &self.mirror.display().to_string(),
                        &dir.display().to_string(),
                    ],
                );
                git(&dir, &["checkout", "-q", "--detach", rev]);
                dir
            };
            let accepted = checkout(&r.accepted, "accepted");
            let base = checkout(&r.base, "base");
            let mut out = Vec::new();
            for f in &r.test_files {
                let runs = [run(&accepted, f), run(&accepted, f), run(&accepted, f)];
                std::fs::create_dir_all(base.join(f).parent().unwrap()).unwrap();
                std::fs::copy(accepted.join(f), base.join(f)).unwrap();
                let base_passed = run(&base, f);
                out.push(crate::corpus::admit::CheckResult {
                    name: f.clone(),
                    fail_to_pass: !base_passed,
                    accepted_runs: runs,
                    base_passed,
                });
            }
            std::fs::remove_dir_all(&accepted).unwrap();
            std::fs::remove_dir_all(&base).unwrap();
            Ok(out)
        }
    }

    const NOW: i64 = 1_794_700_800_000_000;

    /// A mirror with a base and an accepted commit that adds a test, the lane's work directory, and the journal of
    /// one finished card whose replay case awaits its oracle.
    fn replay_fixture(root: &Path) -> (PathBuf, PathBuf, Rows) {
        let mirror = root.join("mirror");
        std::fs::create_dir_all(&mirror).unwrap();
        git(&mirror, &["init", "-q"]);
        std::fs::write(mirror.join("value.txt"), "1\n").unwrap();
        git(&mirror, &["add", "."]);
        git(&mirror, &["commit", "-qm", "base"]);
        let base = git(&mirror, &["rev-parse", "HEAD"]);
        std::fs::write(mirror.join("value.txt"), "2\n").unwrap();
        std::fs::create_dir_all(mirror.join("tests")).unwrap();
        std::fs::write(mirror.join("tests/check.sh"), "grep -q '^2$' value.txt\n").unwrap();
        git(&mirror, &["add", "."]);
        git(&mirror, &["commit", "-qm", "accepted"]);
        let accepted = git(&mirror, &["rev-parse", "HEAD"]);
        let work = root.join("lane");
        std::fs::create_dir_all(&work).unwrap();
        let closed = (NOW - 40 * 86_400_000_000) as f64 / 1e6;
        let run = serde_json::json!({"project": "demo", "idea": "Make the value two", "status": "completed",
            "created_at": closed - 7200.0, "completed_at": closed});
        let step = serde_json::json!({"run_id": "r1", "stage": "implement", "status": "succeeded", "cycle": 0,
            "started_at": closed - 3600.0, "completed_at": closed - 1800.0,
            "result": {"ok": true, "data": {"git": {"base_commit": base, "head": accepted,
                "changed_files": ["value.txt", "tests/check.sh"]}}}});
        let rows = Rows(vec![
            fields(1, "run", "r1", run, None),
            fields(2, "step", "s1", step, None),
        ]);
        (mirror, work, rows)
    }

    fn replay_state(o: &Observer) -> (String, Option<String>) {
        let c = o.store().cases("project:demo", crate::store::ALL_SPLITS).unwrap();
        let c = c.iter().find(|c| c.kind == "replay.implement").unwrap();
        (c.state.clone(), c.reason.clone())
    }

    #[test]
    fn the_observe_loop_moves_a_pending_case_to_admitted_after_measuring_its_oracle() {
        let tmp = tempfile::tempdir().unwrap();
        let (mirror, work, mut rows) = replay_fixture(tmp.path());
        let now = NOW;

        // Without a lane the case is pending.
        let dir = tmp.path().join("eval-a");
        let store = EvalStore::open(&dir, Custody::SharedUser, IsolationLevel::SandboxOnly).unwrap();
        let mut plain = Observer::new(store, Custody::SharedUser);
        plain.pass(&mut rows, now).unwrap();
        assert_eq!(replay_state(&plain).0, "pending");

        // With a lane whose first oracle run fails: unscored and still pending, then admitted on the retry.
        let dir = tmp.path().join("eval-b");
        let store = EvalStore::open(&dir, Custody::SharedUser, IsolationLevel::SandboxOnly).unwrap();
        let lane = SyntheticLane {
            mirror: mirror.clone(),
            work: work.clone(),
            fail: 1,
            calls: 0,
            ready: Arc::new(AtomicBool::new(true)),
        };
        let mut o = Observer::new(store, Custody::SharedUser).with_oracle_lane(Box::new(lane));
        o.pass(&mut rows, now).unwrap();
        let (state, reason) = replay_state(&o);
        assert_eq!(state, "pending", "a failed oracle run is unscored, never zero");
        assert!(reason.unwrap().starts_with("unscored: the toolchain is missing"));
        o.pass(&mut rows, now + 1).unwrap();
        assert_eq!(replay_state(&o), ("admitted".to_string(), None));
        // Measured once: a later pass does not run the oracle again.
        o.pass(&mut rows, now + 2).unwrap();
        assert_eq!(replay_state(&o).0, "admitted");
    }

    #[test]
    fn a_lane_that_cannot_measure_counts_no_attempt_and_a_pending_case_keeps_its_card_held() {
        let tmp = tempfile::tempdir().unwrap();
        let (mirror, work, mut rows) = replay_fixture(tmp.path());
        let dir = tmp.path().join("eval");
        let open = |lane: SyntheticLane| {
            let store = EvalStore::open(&dir, Custody::SharedUser, IsolationLevel::SandboxOnly).unwrap();
            Observer::new(store, Custody::SharedUser).with_oracle_lane(Box::new(lane))
        };
        let ready = Arc::new(AtomicBool::new(false));
        let mut o = open(SyntheticLane {
            mirror: mirror.clone(),
            work: work.clone(),
            fail: 0,
            calls: 0,
            ready: ready.clone(),
        });
        // A failed canary: many quiet passes later the case is still pending, no attempt was counted and the card
        // was not retired.
        for n in 0..(2 * i64::from(MAX_ORACLE_ATTEMPTS) + 2) {
            o.pass(&mut rows, NOW + n * QUIET_US).unwrap();
        }
        let (state, reason) = replay_state(&o);
        assert_eq!(state, "pending");
        assert!(reason.unwrap().contains("cannot measure yet"));
        assert!(o.unscored.is_empty(), "{:?}", o.unscored);
        assert!(!o.store().is_retired("r1") && o.cards.contains_key("r1"));
        // The canary passes again: the case is measured on the next pass, then the card is retired.
        ready.store(true, Ordering::SeqCst);
        o.pass(&mut rows, NOW + 20 * QUIET_US).unwrap();
        assert_eq!(replay_state(&o), ("admitted".to_string(), None));
        assert!(o.store().is_retired("r1"));

        // Oracle runs that really fail past the cap: still pending, and the card stays held, so a restart (which
        // resumes before its events) measures it again.
        let tmp = tempfile::tempdir().unwrap();
        let (mirror, work, mut rows) = replay_fixture(tmp.path());
        let dir = tmp.path().join("eval");
        let open = |lane: SyntheticLane| {
            let store = EvalStore::open(&dir, Custody::SharedUser, IsolationLevel::SandboxOnly).unwrap();
            Observer::new(store, Custody::SharedUser).with_oracle_lane(Box::new(lane))
        };
        let lane = |fail: u32| SyntheticLane {
            mirror: mirror.clone(),
            work: work.clone(),
            fail,
            calls: 0,
            ready: Arc::new(AtomicBool::new(true)),
        };
        let mut o = open(lane(u32::MAX));
        for n in 0..(2 * i64::from(MAX_ORACLE_ATTEMPTS)) {
            o.pass(&mut rows, NOW + n * QUIET_US).unwrap();
        }
        assert_eq!(o.unscored["r1"].0, MAX_ORACLE_ATTEMPTS);
        assert_eq!(replay_state(&o).0, "pending");
        assert!(
            !o.store().is_retired("r1"),
            "a card whose case is pending is never retired"
        );
        drop(o);
        let mut o = open(lane(0));
        o.pass(&mut rows, NOW + 20 * QUIET_US).unwrap();
        assert_eq!(replay_state(&o), ("admitted".to_string(), None));
    }

    /// A journal source that remembers the sequence of its first read.
    struct Recording {
        rows: Vec<JournalRow>,
        first_after: Option<i64>,
    }

    impl JournalSource for Recording {
        fn after(&mut self, seq: i64, limit: usize) -> Result<Vec<JournalRow>, String> {
            self.first_after.get_or_insert(seq);
            Ok(self.rows.iter().filter(|r| r.seq > seq).take(limit).cloned().collect())
        }
    }

    #[test]
    fn a_restart_resumes_from_the_persisted_cursor_and_final_cards_leave_memory() {
        let tmp = tempfile::tempdir().unwrap();
        let now = 1_794_700_800_000_000_i64;
        let old = 1_700_000_000.0;
        let done = |idea: &str| {
            serde_json::json!({"project": "demo", "idea": idea, "status": "failed",
                "created_at": old, "completed_at": old + 60.0})
        };
        let failed_step = |run: &str| {
            serde_json::json!({"run_id": run, "stage": "implement", "status": "failed", "cycle": 0,
                "started_at": old + 1.0, "completed_at": old + 30.0, "result": {"ok": false, "error": "tests_failed"}})
        };
        let open = |dir: &Path| {
            Observer::new(
                EvalStore::open(dir, Custody::SharedUser, IsolationLevel::SandboxOnly).unwrap(),
                Custody::SharedUser,
            )
        };
        let mut src = Recording {
            rows: vec![
                fields(1, "run", "r1", done("one"), None),
                fields(2, "step", "s1", failed_step("r1"), None),
                fields(
                    3,
                    "run",
                    "r2",
                    serde_json::json!({"project": "demo", "idea": "two", "status": "running"}),
                    None,
                ),
            ],
            first_after: None,
        };
        let mut o = open(tmp.path());
        o.pass(&mut src, now).unwrap();
        // The finished card is recorded and retired: nothing of it stays in memory; the running one stays.
        assert!(o.store().is_retired("r1"));
        assert!(o.cards.is_empty());
        assert_eq!(o.folded.runs.keys().collect::<Vec<_>>(), ["r2"]);
        assert!(o.folded.steps.is_empty());
        let weak = o.store().weaknesses("project:demo").unwrap();
        assert_eq!(
            weak[0].key, "failure:implement.tests_failed",
            "a retired card is still mined"
        );
        let observed_at = |o: &Observer| -> i64 {
            let text = o.store().meta("observed:project:demo").unwrap();
            serde_json::from_str::<Value>(&text).unwrap()["at_us"].as_i64().unwrap()
        };
        assert_eq!(observed_at(&o), now);
        // A later event for the retired card is dropped, not folded into a partial record.
        src.rows
            .push(fields(4, "run", "r1", serde_json::json!({"idea": "edited"}), None));
        o.pass(&mut src, now + 1).unwrap();
        assert!(!o.folded.runs.contains_key("r1"));
        let cases = o.store().cases("project:demo", crate::store::ALL_SPLITS).unwrap();
        assert!(cases.iter().all(|c| c.split != "dev" || c.doc["task"] == "one"));
        assert_eq!(observed_at(&o), now, "no case changed: the scope is not observed again");
        o.pass(&mut src, now + OBSERVE_ALL_US).unwrap();
        assert_eq!(observed_at(&o), now + OBSERVE_ALL_US, "every scope once an hour");
        drop(o);
        // A restart resumes just before the first event of the card still held, not from the start.
        let mut again = Recording {
            rows: src.rows.clone(),
            first_after: None,
        };
        let mut o = open(tmp.path());
        o.pass(&mut again, now + OBSERVE_ALL_US + 1).unwrap();
        assert_eq!(again.first_after, Some(2), "resumed after r1's events, at r2's");
        assert_eq!(o.folded.runs.keys().collect::<Vec<_>>(), ["r2"]);
        // The run finishes after the restart and is recorded with what was folded before it.
        again.rows.push(fields(5, "step", "s2", failed_step("r2"), None));
        again.rows.push(fields(
            6,
            "run",
            "r2",
            serde_json::json!({"status": "failed", "completed_at": old + 60.0}),
            None,
        ));
        o.pass(&mut again, now + OBSERVE_ALL_US + 2).unwrap();
        let cases = o.store().cases("project:demo", crate::store::ALL_SPLITS).unwrap();
        assert!(cases.iter().any(|c| c.card == "r2"), "{cases:?}");
        assert!(o.store().is_retired("r2"));
    }

    const PROVIDERS: &str = "[model_providers.hosted]\npreset = \"anthropic-api\"\n\
                             endpoint = \"https://api.example.com\"\nmodel = \"m\"\nkey_file = \"/keys/hosted.key\"\n\
                             account = \"lab\"\nroles_allowed = [\"improver\"]\n\n[model_providers.local]\n\
                             preset = \"openai-compatible\"\nendpoint = \"http://127.0.0.1:8080\"\nmodel = \"small\"\n\
                             loopback_unauthenticated = true\nroles_allowed = [\"consolidator\", \"improver\"]\n";

    // The role picks up the improver's model when the configuration names a provider allowed the role, and starts
    // without one otherwise; a name that is not a provider allowed the role, or a relative key file, is refused.
    // The custody and learning-mode gates are untouched: a shared host still never runs the improver.
    #[test]
    fn the_role_picks_up_the_improver_model_its_configuration_names() {
        let grant = kordlet_testkit::sut::test_grant();
        let cfg = parse_config(&format!("eval_dir = \"/x\"\nimprover = \"hosted\"\n{PROVIDERS}")).unwrap();
        let provider = cfg.improver.clone().expect("the improver's provider");
        assert_eq!((provider.id.as_str(), provider.model.as_str()), ("hosted", "m"));
        let model = improver_model(&cfg, &grant).unwrap().expect("a model");
        assert_eq!(model.id(), "hosted/m");
        let without = parse_config(&format!("eval_dir = \"/x\"\n{PROVIDERS}")).unwrap();
        assert!(without.improver.is_none());
        assert!(improver_model(&without, &grant).unwrap().is_none());
        let consolidator_only = PROVIDERS.replace("[\"consolidator\", \"improver\"]", "[\"consolidator\"]");
        assert!(
            parse_config(&format!("eval_dir = \"/x\"\nimprover = \"local\"\n{consolidator_only}"))
                .unwrap_err()
                .contains("not allowed that role")
        );
        // A metered improver names the account its spend is charged to; a local one needs none.
        assert_eq!(model.account(), crate::improver::ModelAccount::Named("lab".into()));
        let unnamed = PROVIDERS.replace("account = \"lab\"\n", "");
        assert!(
            parse_config(&format!("eval_dir = \"/x\"\nimprover = \"hosted\"\n{unnamed}"))
                .unwrap_err()
                .contains("model_providers.hosted.account")
        );
        let local = parse_config(&format!("eval_dir = \"/x\"\nimprover = \"local\"\n{PROVIDERS}")).unwrap();
        let local_model = improver_model(&local, &grant).unwrap().unwrap();
        assert_eq!(local_model.account(), crate::improver::ModelAccount::Local);
        assert!(
            parse_config(&format!("eval_dir = \"/x\"\nimprover = \"absent\"\n{PROVIDERS}"))
                .unwrap_err()
                .contains("no model provider")
        );
        let relative = PROVIDERS.replace("/keys/hosted.key", "keys/hosted.key");
        assert!(
            parse_config(&format!("eval_dir = \"/x\"\n{relative}"))
                .unwrap_err()
                .contains("absolute")
        );
        assert!(
            parse_config("eval_dir = \"/x\"\n[model_providers.p]\npreset = \"anthropic-api\"\n")
                .unwrap_err()
                .contains("model_providers.p")
        );
        // The custody gate is untouched: with the scope set to `shadow`, a shared host keeps it in `observe` whatever
        // model is configured, and an isolated host lets the improver act in `shadow`.
        let shadow = JournalRow {
            seq: 1,
            ts_us: 1,
            kind: "eval.mode_set".into(),
            stream: "eval:mode:project:demo".into(),
            cause: None,
            payload: serde_json::json!({"scope": "project:demo", "mode": "shadow", "previous": "observe",
                "custody": "isolated", "by": "owner", "at_us": 1}),
        };
        let now = 1_800_000_000_000_000;
        for (custody, level, expected) in [
            (Custody::SharedUser, IsolationLevel::SandboxOnly, Mode::Observe),
            (Custody::Isolated, IsolationLevel::OsUser, Mode::Shadow),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let store = EvalStore::open(tmp.path(), custody, level).unwrap();
            let mut o = Observer::new(store, custody).with_improver_model(local_model.clone());
            o.pass(&mut Rows(vec![shadow.clone()]), now).unwrap();
            assert_eq!(o.learning_mode("project:demo"), expected, "{custody:?}");
        }
    }

    // The account an improver session is charged to: a named account only, never another one that happens to share
    // the provider's id; a local model is not budgeted at all.
    #[test]
    fn the_improvers_spend_goes_to_the_named_account_only() {
        let now = 1_800_000_000_000_000;
        let tmp = tempfile::tempdir().unwrap();
        let store = EvalStore::open(tmp.path(), Custody::Isolated, IsolationLevel::OsUser).unwrap();
        let mut o = Observer::new(store, Custody::Isolated);
        // An account whose id equals a provider's id, and the account the owner named.
        let mut hosted = lab_account(now);
        hosted["id"] = serde_json::json!("hosted");
        o.pass(
            &mut Rows(vec![
                fields(1, "account", "hosted", hosted, None),
                fields(2, "account", "lab", lab_account(now), None),
            ]),
            now,
        )
        .unwrap();
        use crate::improver::ModelAccount;
        let (named, _) = o.eval_budget(&ModelAccount::Named("lab".into()), now).unwrap();
        assert_eq!(named.account, "lab");
        let missing = o.eval_budget(&ModelAccount::Named("nowhere".into()), now).unwrap_err();
        assert!(missing.contains("no account of nowhere"), "{missing}");
        assert!(o.eval_budget(&ModelAccount::Named(String::new()), now).is_err());
        assert!(
            o.eval_budget(&ModelAccount::Local, now).is_err(),
            "a local model is never budgeted"
        );
    }
}
