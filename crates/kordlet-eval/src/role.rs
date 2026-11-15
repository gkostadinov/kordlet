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
//! records, per scope, what it observed: case volume per gate window (the power test's input) and the time to the
//! gate's first decision at that volume.
//!
//! Every scope runs in `observe` here: the role never proposes, never gates, never touches a kit and never writes
//! to the journal. A scope set to `off` is skipped. A scope the journal set to `shadow` or `auto` is refused on a
//! host without custody isolation (and stays `observe`, recorded as refused); on an isolated host it is recorded as
//! not served yet, since candidate replays and the gate (P7-04, P7-05) are not wired into this loop. With a verifier
//! lane ([`Observer::with_oracle_lane`], built by the binary from the `[[oracle]]` sources of the configuration) the
//! loop measures each pending replay case's oracle against its accepted commit, with no candidate session, and moves
//! the case to admitted, regression-only, `flaky` or refused by the corpus rules; a failed oracle run leaves it
//! pending as unscored, never zero, and is retried a bounded number of times. A model-backed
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
use serde_json::{Map, Value};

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
    if raw
        .lane_dir
        .as_deref()
        .is_some_and(|lane| !lane.is_absolute() || lane.starts_with(&raw.eval_dir))
    {
        return Err("lane_dir must be an absolute path outside eval_dir".into());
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
    Ok(EvalConfig {
        eval_dir: raw.eval_dir,
        custody: Custody::parse(raw.custody.as_deref().unwrap_or("")),
        worker_uid: raw.worker_uid,
        journal_dir: raw.journal_dir,
        poll: Duration::from_millis(raw.poll_ms.unwrap_or(DEFAULT_POLL_MS).clamp(50, 600_000)),
        oracles: raw.oracle,
        lane_dir: raw.lane_dir,
    })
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

/// Where the role reads the journal from.
pub trait JournalSource {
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
    imported: BTreeSet<String>,
    touches: BTreeMap<String, Vec<String>>,
    last_ts: BTreeMap<String, i64>,
    modes: BTreeMap<String, Mode>,
    dirty: BTreeSet<String>,
}

impl Folded {
    fn fold(&mut self, view: &crate::views::EventView, ts_us: i64, cause: Option<&str>) {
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
                    self.dirty.insert(id.to_string());
                }
                "step" => {
                    let doc = self.steps.entry(id.to_string()).or_default();
                    apply(doc);
                    if let Some(run) = doc.get("run_id").and_then(Value::as_str).map(str::to_string) {
                        self.steps_of.entry(run.clone()).or_default().insert(id.to_string());
                        self.dirty.insert(run);
                    }
                }
                _ => {}
            }
            return;
        }
        match view.kind.as_str() {
            "run.retry_requested" | "run.repair_requested" => {
                if let Some(run) = p.get("run_id").and_then(Value::as_str) {
                    let touch = view.kind.trim_start_matches("run.").trim_end_matches("_requested");
                    self.touches.entry(run.to_string()).or_default().push(touch.to_string());
                    self.dirty.insert(run.to_string());
                }
            }
            "eval.mode_set" => {
                let scope = p.get("scope").and_then(Value::as_str);
                let mode = p.get("mode").and_then(Value::as_str).and_then(Mode::parse);
                if let (Some(scope), Some(mode)) = (scope, mode) {
                    self.modes.insert(scope.to_string(), mode);
                }
            }
            _ => {}
        }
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
}

/// Oracle runs of one card that may fail before the role stops retrying it (it stays pending, unscored).
pub const MAX_ORACLE_ATTEMPTS: u32 = 3;

impl Observer {
    pub fn new(store: EvalStore, custody: Custody) -> Observer {
        Observer {
            store,
            custody,
            folded: Folded::default(),
            cards: BTreeMap::new(),
            cursor: 0,
            lane: None,
            unscored: BTreeMap::new(),
        }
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
                    return None;
                }
                Measured::Unscored(reason) => {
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
                    self.folded.fold(v, row.ts_us, row.cause.as_deref());
                }
            }
            report.events += n;
            if n < BATCH {
                report.caught_up = true;
                break;
            }
        }
        let dirty = std::mem::take(&mut self.folded.dirty);
        let mut touched_scopes = BTreeSet::new();
        // A card whose oracle run failed is retried on later passes, up to the attempt cap.
        let retry: Vec<String> = self
            .cards
            .iter()
            .filter(|(run, (c, _))| {
                c.checks.is_empty() && self.unscored.get(*run).is_some_and(|(n, _)| *n < MAX_ORACLE_ATTEMPTS)
            })
            .map(|(run, _)| run.clone())
            .collect();
        let mut work: BTreeSet<String> = dirty;
        work.extend(retry);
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
            touched_scopes.insert(scope);
            self.cards.insert(run, (card, split));
        }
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
                let unscored = self.unscored.get(&run).map(|(_, r)| r.clone());
                self.record_card(&card, split, now_us, unscored.as_deref())?;
                touched_scopes.insert(scope_of(&card));
                self.cards.insert(run, (card, split));
            }
        }
        let scopes: BTreeSet<String> = self
            .cards
            .values()
            .map(|(c, _)| scope_of(c))
            .chain(touched_scopes)
            .collect();
        for scope in scopes {
            self.observe_scope(&scope, now_us)?;
        }
        self.store
            .record_fact("loop:journal_seq", &self.cursor.to_string())
            .map_err(|e| e.to_string())?;
        Ok(report)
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

    fn observe_scope(&self, scope: &str, now_us: i64) -> Result<(), String> {
        let (mode, requested) = self.effective_mode(scope);
        let cases = self.store.cases(scope).map_err(|e| e.to_string())?;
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
        let recent = replay
            .iter()
            .filter(|c| c.closed_us >= now_us - span_days * DAY_US)
            .count();
        o.replay_per_window = recent as f64 * GATE_DAYS as f64 / span_days as f64;
        let in_gate = replay.iter().filter(|c| c.split == "gate").count() as u64;
        o.est_days_to_decision = if in_gate >= o.min_cases {
            Some(0.0)
        } else if o.replay_per_window < o.min_cases as f64 {
            None
        } else {
            Some((o.min_cases - in_gate) as f64 * GATE_DAYS as f64 / o.replay_per_window)
        };
        // The miner reads the dev split only: what it finds is what the improver may see.
        let signals: Vec<crate::mine::Signal> = self
            .cards
            .values()
            .filter(|(c, s)| *s == Split::Dev && scope_of(c) == scope)
            .flat_map(|(c, _)| crate::mine::signals(c))
            .collect();
        let weaknesses: Vec<WeaknessRow> = crate::mine::mine(&signals)
            .into_iter()
            .map(|w| WeaknessRow {
                key: w.key,
                count: w.count as u64,
                cost: w.cost,
                score: w.score,
                source_card: w.source_card,
            })
            .collect();
        o.weaknesses = weaknesses.len() as u64;
        // Describing a weakness in plain words is a model step: with no model configured it is skipped, not failed.
        o.skipped_model_steps = o.weaknesses;
        self.store
            .record_weaknesses(scope, &weaknesses, now_us)
            .map_err(|e| e.to_string())?;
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
    let mut observer = Observer::new(store, parsed.custody);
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
            o.store().cases("project:quiet").unwrap().is_empty(),
            "an off scope is skipped"
        );
        assert!(!tmp.path().join("gate").exists() && !tmp.path().join("sealed").exists());
        assert_eq!(o.store().proposal_count().unwrap(), 0);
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
    }

    impl OracleLane for SyntheticLane {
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

    #[test]
    fn the_observe_loop_moves_a_pending_case_to_admitted_after_measuring_its_oracle() {
        let tmp = tempfile::tempdir().unwrap();
        let mirror = tmp.path().join("mirror");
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
        let work = tmp.path().join("lane");
        std::fs::create_dir_all(&work).unwrap();

        let now = 1_794_700_800_000_000_i64;
        let closed = (now - 40 * 86_400_000_000) as f64 / 1e6;
        let run = serde_json::json!({"project": "demo", "idea": "Make the value two", "status": "completed",
            "created_at": closed - 7200.0, "completed_at": closed});
        let step = serde_json::json!({"run_id": "r1", "stage": "implement", "status": "succeeded", "cycle": 0,
            "started_at": closed - 3600.0, "completed_at": closed - 1800.0,
            "result": {"ok": true, "data": {"git": {"base_commit": base, "head": accepted,
                "changed_files": ["value.txt", "tests/check.sh"]}}}});
        let mut rows = Rows(vec![
            fields(1, "run", "r1", run, None),
            fields(2, "step", "s1", step, None),
        ]);
        let replay_state = |o: &Observer| {
            let c = o.store().cases("project:demo").unwrap();
            let c = c.iter().find(|c| c.kind == "replay.implement").unwrap();
            (c.state.clone(), c.reason.clone())
        };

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
}
