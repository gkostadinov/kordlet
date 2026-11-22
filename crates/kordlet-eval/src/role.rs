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
//! `loop:routing_replay:<scope>`. Observe level only: nothing is promoted and no kit command is sent. In the same
//! way the recovery choices and routed reviews of each finished card are kept per scope (`loop:decision_log:<scope>`)
//! and the decision-case evaluators' answers (`crate::decision::{recovery, review}`) are the loop fact
//! `loop:decision_replay:<scope>` ([`decision_fact`]).
//!
//! Every scope is observed here. The role never writes to the journal itself: with the
//! controller's run directory (`controller_run_dir`) it sends the loop's kit commands to the controller's eval
//! endpoint (`crate::kit_channel`), which journals them as `eval` and refuses any other kind. Through it the role
//! drives each scope in `auto`, and each scope with an open rollout, once per pass ([`crate::canary::drive`]): the
//! rollout counts the live cards that finished on its candidate, graduates, settles or rolls back, a scope that left
//! `auto` rolls back, and the sealed audit runs when due. A scope set to `off` is skipped. In a scope the journal set to `shadow` or `auto`, on a custody-isolated host, the role
//! also runs the improver (`crate::improver`) at most every six hours ([`Observer::learning_mode`]): with a model
//! ([`Observer::with_improver_model`]; the configuration's `improver` names one of its `model_providers`, which
//! [`improver_model`] carries over HTTP) its accepted proposals go to `eval.db`'s proposal store for the gate, and
//! without one the step is skipped and counted (`skipped_model_steps`, and the loop fact `loop:improver:<scope>`).
//! In `observe` and `off` the improver never runs. With `improver = "codex-login"` (and `controller_run_dir`) the
//! improver runs instead on an allowlisted worker's harness login ([`Observer::with_workspace_improver`],
//! `crate::model_calls`): each attempt is one workspace model call the controller queues within the owner's caps and
//! backoff for model calls, so it needs no account of the eval budget. An API improver session spends surplus only (`crate::budget`): the
//! account of its provider with the most surplus that no production step waits for, metered dollars only as far as
//! the owner's `metered_eval_usd` (zero by default) leaves in its window after every earlier session and replay
//! ([`METERED_LEDGER_FACT`]), and it yields the account between turns the moment a production step waits for it. A
//! scope the journal set to `shadow` or `auto` is refused on a
//! host without custody isolation (and stays `observe`, recorded as refused); `auto` is refused too while the
//! scope's stored power curve does not reach the target at its observed volume (`crate::modes::PowerEvidence`).
//!
//! **The gate pass.** With a kit channel and a replay configuration (`[replay]`, [`ReplaySettings`];
//! [`Observer::with_replays`]), each scope in `shadow` or `auto` gates the oldest proposal waiting in the proposal
//! store ([`Observer::gate_pass`]): the pre-registered case set is the scope's admitted gate replay cases whose hidden
//! material the role holds, the champion and the candidate each replay every case through the controller
//! (`queue-replay`, read back with `replay-result`), the records are held to the case budget and the ledger identity
//! (`crate::ledger`), and [`crate::gate::decide`] decides; the decision goes to the proposal store, the archive and
//! [`record_gate_decision`]. A replicate the cache already holds is not queued again (`crate::cache`). Nothing is
//! queued in `observe` or `off`, while the controller's custody fact for the mode is known not to be `isolated`, or
//! for a variant or scope the gate's one-shot rule and query budget would refuse anyway. The controller pays every
//! replay from a metered custody key, so a replay is metered spend whatever accounts its provider has: it reserves its
//! worst case in the metered ledger ([`METERED_LEDGER_FACT`]) before it is queued, nothing is queued past what
//! `metered_eval_usd` leaves in the window (nothing at all at zero), and it settles at what its custody sessions
//! settled. With `[replay] route = "codex-login"` ([`ReplayRoute::CodexLogin`]) each replay instead runs one Codex
//! session per replicate on an allowlisted model-call worker's own login with the same pinned model for both arms and
//! the arm's kit (named with its scope, `kit_scope`): no lease terms, no reservation, nothing settled in the metered
//! ledger (`crate::budget::ReplayCost::Subscription`), so it runs at a metered allowance of zero; the controller's caps
//! and backoff for model calls bound it. Each replay is queued under an idempotency key, so an answer the role lost
//! never queues it twice. A run
//! where an arm has no scored replicate is inconclusive without spending the variant's shot. In `auto`, with no
//! proposal waiting, the kits of the champion lineage are scored on the sealed set the same way, so the sealed audit
//! has scores to compare; those scores, every replay run's per-case results and the replicate cache stay in the
//! hidden directories, never in `eval.db`. A gate pass that fails is recorded on its scope and never keeps the canary
//! pass from running.
//!
//! A gate decision reaches the canary as the loop fact `loop:gate:<scope>` ([`record_gate_decision`]). A passing
//! decision in an `auto` scope is offered once: the candidate's files go to the controller's
//! content store first ([`crate::kit_channel::KitChannel::put_kit`]), then [`crate::canary::drive`] proposes the
//! promotion; a decision in a scope that is not `auto`, older than a day, gated against a champion that has since
//! moved, or for a kit the scope rolled back before is dropped, never kept for later.
//!
//! **G4, the incident regression set** (`conformance/incidents.toml`, `crate::decision::recovery::IncidentSet`).
//! Its kit cases are re-decided on the candidate's kit (the candidate's layer over the builtin kit, as G5 and the
//! gateability check take it) by the controller's own recovery ladder code, for nothing: no model call, no replay,
//! no metered spend. A candidate that fails one is failed before any replay is queued, without its shot or the
//! scope's query, and the decision names each failed incident in plain words; at the end of a gate run the set is
//! re-decided again and sets the gate's `incidents_passed`. The set's other incidents are controller, worker or
//! scorer behaviour no kit reaches: they are held by the build's tests, not replayed, and the decision says so. A
//! pass that says G4 passed ([`crate::decision::recovery::G4_PASSED`]) is offered to the canary as it is. A pass
//! on which G4 could not be evaluated (the store does not hold the candidate's files, or a decision made before the
//! set existed) records [`G4_NOT_EVALUATED`] and is dropped unless the owner set `waive_g4 = true` in the role's
//! configuration (false by default); the waiver never turns a failed incident into a pass. With a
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

use crate::corpus::admit::CheckResult;
use crate::corpus::oracle::{CardRecord, CaseKind, CaseState, Field, assess, build_cases, bundle, min_cases, scope_of};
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
    /// Dollars the eval plane may spend on metered keys per window (`metered_eval_usd`,
    /// `crate::ledger::METERED_WINDOW_US`): improver sessions on a metered account and every candidate replay (the
    /// controller pays replays from a metered custody key whatever accounts the provider also has), all together.
    /// Zero unless the owner raises it, and at zero no replay is queued. Subscriptions are spent from their surplus
    /// only (`crate::budget`).
    pub metered_eval_usd: f64,
    /// The owner's waiver of the gate's G4 (`waive_g4`, false by default): a passing gate decision on which the
    /// incident regression set could not be evaluated is offered to the canary only when the owner set this. A pass
    /// on which G4 was evaluated needs no waiver, and a failed incident is never waived.
    pub waive_g4: bool,
    /// The controller's run directory, where its eval endpoint takes the loop's kit commands
    /// (`crate::kit_channel`). Without it the role journals nothing and drives no canary.
    pub controller_run_dir: Option<PathBuf>,
    /// The improver's provider (`improver`, one of the configuration's `model_providers` allowed the `improver`
    /// role; `kordlet_exec::apiloop::transport`). Without it the improver is skipped for want of a model.
    pub improver: Option<kordlet_exec::apiloop::transport::ApiProvider>,
    /// `improver = "codex-login"`: the improver runs as workspace model calls on an allowlisted worker's harness login
    /// (`crate::model_calls`, through the controller's eval endpoint), with no provider key. Needs
    /// `controller_run_dir`.
    pub improver_login: bool,
    /// How long the improver waits for one model call (`[model_calls] wait_s`).
    pub model_call_wait: Duration,
    /// What candidate replays run with (`[replay]`). Without it no replay is queued and no proposal is gated.
    pub replay: Option<ReplaySettings>,
    /// The project a weakness no kit can address is filed on as a Backlog card (`source_card_project`, the Kordlet
    /// repository's project). Without it, or without `controller_run_dir`, nothing is filed.
    pub source_card_project: Option<String>,
}

/// What the gate pass runs candidate replays with (`[replay]` in the role's configuration).
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplaySettings {
    /// Where the replays run ([`ReplayRoute`]): on a custody-leased provider key (the default), or on an allowlisted
    /// worker's own Codex login (`route = "codex-login"`).
    #[serde(default)]
    pub route: ReplayRoute,
    /// The provider whose custody sessions the replays lease (`terms.provider`). The controller pays every replay from
    /// that provider's metered custody key, so replays spend only `metered_eval_usd` (the role's metered ledger),
    /// never a subscription's surplus. Not used on the login route.
    #[serde(default)]
    pub provider: String,
    /// The controller account the owner names for the replays' provider ([`ReplaySettings::charged`]). It names the
    /// account; it does not change what pays: replays are budgeted as metered spend whatever this account is.
    #[serde(default)]
    pub account: Option<String>,
    /// The session's wire (`anthropic` or `openai`; not used on the login route) and model (on the login route, the
    /// Codex model every arm's sessions are pinned to).
    #[serde(default)]
    pub wire: String,
    pub model: String,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u64,
    #[serde(default = "default_turn_timeout_s")]
    pub turn_timeout_s: u64,
    /// What one replicate of one case may spend (`crate::ledger::CaseBudget`): a run past it is unscored. On the login
    /// route a replay costs no dollar, so this bounds nothing there and may be left out.
    #[serde(default)]
    pub case_usd: f64,
    #[serde(default = "default_case_wall_s")]
    pub case_wall_s: f64,
    /// Replicates per case and arm.
    #[serde(default = "default_replicates")]
    pub replicates: u32,
    /// The most cases one replay run takes per arm (the scope's G0 minimum is the fewest).
    #[serde(default = "default_max_cases")]
    pub max_cases: usize,
    /// On the login route, the reasoning effort every arm's sessions are pinned to (required there; the custody route
    /// takes none).
    #[serde(default)]
    pub effort: Option<String>,
    /// On the login route, the most replays one run has queued and not finished at once (1 by default: the login's
    /// sessions are few, so the next is queued when one finishes and none waits out its deadline behind the others).
    #[serde(default = "default_in_flight")]
    pub max_in_flight: usize,
}

fn default_in_flight() -> usize {
    1
}

/// Where candidate replays run (`[replay] route`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
pub enum ReplayRoute {
    /// The API loop on a provider key the controller leases per attempt through its custody process: metered spend,
    /// reserved and settled in the role's metered ledger against `metered_eval_usd`.
    #[default]
    #[serde(rename = "custody")]
    Custody,
    /// One Codex session per replicate on an allowlisted model-call worker's own login (the owner's subscription):
    /// no lease, no key and no dollar; the controller's caps and backoff for model calls bound it
    /// (`kordlet_domain::model_call::replay_admits`), and the metered ledger is never touched.
    #[serde(rename = "codex-login")]
    CodexLogin,
}

fn default_max_tokens() -> u64 {
    8_192
}

fn default_turn_timeout_s() -> u64 {
    600
}

fn default_case_wall_s() -> f64 {
    3_600.0
}

fn default_replicates() -> u32 {
    crate::gate::REPLICATES
}

fn default_max_cases() -> usize {
    24
}

impl ReplaySettings {
    /// Refuses settings the controller would refuse on every replay, or a budget that is not a budget.
    pub fn check(&self) -> Result<(), String> {
        if self.model.is_empty() {
            return Err("replay.model is needed".into());
        }
        let replicates = u64::from(self.replicates);
        if !(1..=kordlet_domain::command::system::REPLAY_MAX_REPLICATES).contains(&replicates) {
            return Err("replay.replicates is 1 to 5".into());
        }
        if self.login() {
            // No key, no wire and no dollar: the controller's caps for model calls bound these replays.
            if !self.provider.is_empty() || !self.wire.is_empty() || self.account.is_some() {
                return Err(
                    "replay.provider, replay.wire and replay.account name a custody key, which a replay on \
                            a worker's login does not use"
                        .into(),
                );
            }
            if !self.case_usd.is_finite() || self.case_usd < 0.0 {
                return Err("replay.case_usd is a number of dollars".into());
            }
            if self
                .effort
                .as_deref()
                .is_none_or(|e| e.trim().is_empty() || e.len() > 32)
            {
                return Err("replay.effort pins the reasoning effort of every session on the login".into());
            }
            if !(1..=64).contains(&self.max_in_flight) {
                return Err("replay.max_in_flight is 1 to 64".into());
            }
            // Every replicate's session must fit the replay step's own bound.
            let sessions = u64::from(self.replicates) * kordlet_types::model_call::LOGIN_REPLAY_SESSION_S;
            if sessions > kordlet_domain::command::system::REPLAY_TIMEOUT_S {
                return Err("replay.replicates sessions on the login do not fit a replay step's bound".into());
            }
        } else {
            if self.effort.is_some() {
                return Err("replay.effort pins a session on the login; the custody route takes none".into());
            }
            if self.provider.is_empty() {
                return Err("replay.provider and replay.model are needed".into());
            }
            if !matches!(self.wire.as_str(), "anthropic" | "openai") {
                return Err("replay.wire is anthropic or openai".into());
            }
            if !(1..=65_536).contains(&self.max_tokens) || !(10..=3_600).contains(&self.turn_timeout_s) {
                return Err("replay.max_tokens is 1 to 65536 and replay.turn_timeout_s 10 to 3600".into());
            }
            let cap = self.case_usd * f64::from(self.replicates);
            if !self.case_usd.is_finite() || self.case_usd <= 0.0 || cap > 1_000.0 {
                return Err("replay.case_usd is a positive number of dollars, at most 1000 for all replicates".into());
            }
        }
        if !self.case_wall_s.is_finite() || self.case_wall_s <= 0.0 {
            return Err("replay.case_wall_s is a positive number of seconds".into());
        }
        if self.max_cases == 0 {
            return Err("replay.max_cases is at least 1".into());
        }
        Ok(())
    }

    /// One replicate's budget.
    pub fn case_budget(&self) -> crate::ledger::CaseBudget {
        crate::ledger::CaseBudget {
            usd: self.case_usd,
            wall_s: self.case_wall_s,
        }
    }

    /// The account the replays spend.
    pub fn charged(&self) -> crate::improver::ModelAccount {
        match &self.account {
            Some(a) => crate::improver::ModelAccount::Named(a.clone()),
            None => crate::improver::ModelAccount::Provider(self.provider.clone()),
        }
    }

    /// The dollars a run of `jobs` replays may spend at most.
    fn cost_of(&self, jobs: usize) -> f64 {
        jobs as f64 * f64::from(self.replicates) * self.case_usd
    }

    /// Whether the replays run on a worker's own login ([`ReplayRoute::CodexLogin`]): subscription use, never metered
    /// spend.
    pub fn login(&self) -> bool {
        self.route == ReplayRoute::CodexLogin
    }

    /// What a replay costs as the eval budget sees it (`crate::budget::ReplayCost`).
    pub fn cost_basis(&self) -> crate::budget::ReplayCost {
        if self.login() {
            crate::budget::ReplayCost::Subscription
        } else {
            crate::budget::ReplayCost::Metered
        }
    }
}

/// The oracle material of a replay case, for the controller: the accepted commit's test files and the project's
/// trusted checks, in the wire form of `kordlet_types::link::ReplayOracle` (`{files: [{path, hex}], checks: [{name,
/// argv}]}`). The binary reads them from the project's mirror (it holds the verifier lane's tools); the role hands
/// them only to the controller, which keeps them apart from the step.
pub trait ReplayMaterial: Send {
    /// The oracle of the case whose hidden bundle (`crate::corpus::oracle::OracleBundle`) is `bundle`, in `project`.
    fn oracle(&mut self, project: &str, bundle: &Value) -> Result<Value, String>;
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
    #[serde(default)]
    model_calls: Option<RawModelCalls>,
    #[serde(default)]
    replay: Option<ReplaySettings>,
    #[serde(default)]
    source_card_project: Option<String>,
    #[serde(default)]
    waive_g4: Option<bool>,
}

/// `[model_calls]` of the role's configuration.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawModelCalls {
    #[serde(default)]
    wait_s: Option<u64>,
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
    // `codex-login` is no provider: the improver runs on a worker's harness login through the controller.
    let improver_login = raw.improver.as_deref() == Some(crate::model_calls::CODEX_LOGIN);
    if improver_login && raw.controller_run_dir.is_none() {
        return Err("improver = \"codex-login\" needs controller_run_dir".into());
    }
    let improver = improver_of(
        raw.model_providers.as_ref(),
        raw.improver.as_deref().filter(|_| !improver_login),
    )?;
    let model_call_wait = match raw.model_calls.as_ref().and_then(|m| m.wait_s) {
        None => crate::model_calls::DEFAULT_WAIT,
        Some(s) if (60..=86_400).contains(&s) => Duration::from_secs(s),
        Some(_) => return Err("model_calls.wait_s must be from 60 to 86400".into()),
    };
    if let Some(r) = &raw.replay {
        r.check()?;
    }
    if raw.source_card_project.as_deref().is_some_and(|p| {
        p.is_empty() || p.len() > 160 || !p.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
    }) {
        return Err("source_card_project must be a project id".into());
    }
    Ok(EvalConfig {
        eval_dir: raw.eval_dir,
        custody: Custody::parse(raw.custody.as_deref().unwrap_or("")),
        worker_uid: raw.worker_uid,
        journal_dir: raw.journal_dir,
        poll: Duration::from_millis(raw.poll_ms.unwrap_or(DEFAULT_POLL_MS).clamp(50, 600_000)),
        oracles: raw.oracle,
        lane_dir: raw.lane_dir,
        metered_eval_usd,
        waive_g4: raw.waive_g4.unwrap_or(false),
        controller_run_dir: raw.controller_run_dir,
        improver,
        improver_login,
        model_call_wait,
        replay: raw.replay,
        source_card_project: raw.source_card_project,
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
    /// Per scope, the controller's custody fact its latest mode was set under (`eval.mode_set`'s `custody`).
    mode_custody: BTreeMap<String, String>,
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
                    match p.get("custody").and_then(Value::as_str) {
                        Some(c) => self.mode_custody.insert(scope.to_string(), c.to_string()),
                        None => self.mode_custody.remove(scope),
                    };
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

    /// The recovery choices and routed reviews of a folded, finished run, for the decision log
    /// (`crate::decision::{recovery, review}`).
    fn decision_entries(
        &self,
        run: &str,
        card: &CardRecord,
    ) -> (
        Vec<crate::decision::recovery::RecoveryEntry>,
        Vec<crate::decision::review::ReviewEntry>,
    ) {
        let steps: Vec<(String, Map<String, Value>)> = self
            .steps_of
            .get(run)
            .into_iter()
            .flatten()
            .filter_map(|id| Some((id.clone(), self.steps.get(id)?.clone())))
            .collect();
        let touches = u32::try_from(card.owner_touches.len()).unwrap_or(u32::MAX);
        (
            crate::decision::recovery::entries_of(&steps, card.status == "completed", touches, card.closed_us),
            crate::decision::review::entries_of(&steps, &card.status, card.closed_us),
        )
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

/// Fills what a card's accepted commit changed (its files, and its added lines for the leak scan when no diff was
/// recorded) from the lane's mirror, for a card with a replay case that recorded no changed files. A lane that reads
/// no mirror leaves the card as recorded; an error is the mirror not answering yet.
fn fill_accepted_change(lane: &mut dyn OracleLane, card: &mut CardRecord) -> Result<(), String> {
    if !card.changed_files.is_empty() || !build_cases(card).iter().any(|c| c.kind == CaseKind::ReplayImplement) {
        return Ok(());
    }
    let (Some(project), Some(base), Some(accepted)) = (card.project.known(), card.base.known(), card.accepted.known())
    else {
        return Ok(());
    };
    if let Some(change) = lane.accepted_change(project, base, accepted)? {
        card.changed_files = change.files;
        if card.accepted_diff.is_empty() {
            card.accepted_diff = change.added;
        }
    }
    Ok(())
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
    /// Cards whose accepted change the lane's mirror could not give, since when: held up to [`CHANGE_WAIT_US`].
    change_waits: BTreeMap<String, i64>,
    /// Per project, the oracle the lane measures with ([`oracle_fingerprint`]): kept measurements need the same one.
    oracle_fingerprints: BTreeMap<String, String>,
    /// When every scope was last observed (rates move with time even when no case changed).
    observed_all_us: Option<i64>,
    /// The improver's model; without one an improver step in `shadow` or `auto` is skipped and counted.
    improver: Option<Arc<dyn crate::improver::ImproverModel>>,
    /// The improver over a worker's harness login (`improver = "codex-login"`), when it has no API model.
    workspace_improver: Option<Arc<dyn crate::improver::WorkspaceModel>>,
    /// How long a workspace call may stay in flight.
    model_call_wait_us: i64,
    /// Dollars the eval plane may spend on metered keys per window (improver sessions and replays together, kept in
    /// [`METERED_LEDGER_FACT`]); zero unless the owner raised it.
    metered_eval_usd: f64,
    /// The owner waived the gate's G4 (`waive_g4`): a passing decision on which the incident set could not be
    /// evaluated is offered all the same.
    waive_g4: bool,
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
    /// What the gate pass replays with; without it no replay is queued.
    replays: Option<Replays>,
    /// Where weakness source cards are filed: the controller's run directory and the project.
    source_cards: Option<(PathBuf, String)>,
}

/// The gate pass's replay lane: its settings, the oracle material, and the cache that keeps a replicate from running
/// twice.
struct Replays {
    settings: ReplaySettings,
    material: Box<dyn ReplayMaterial>,
    cache: crate::cache::EvalCache,
}

/// Per scope, the controller's custody fact the scope's mode was set under.
pub const MODE_CUSTODY_FACT: &str = "loop:mode_custody:";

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

/// How long a card waits for the lane's mirror to hold its commits before it is unscored and retires: the mirror is
/// fetched every few minutes, so a commit missing for three days is one it will not get.
pub const CHANGE_WAIT_US: i64 = 3 * 86_400_000_000;

/// Per run, what the verifier lane measured for its card (`{"base", "accepted", "oracle", "changed_files",
/// "accepted_diff", "checks"}`), so a restart reuses it instead of measuring every held card again. The change read
/// from the mirror is reused while the card's commits are the same; the checks also need the project's oracle (its
/// checks' names and arguments) to be the one they were measured with. A retired card's fact is emptied.
pub const MEASURED_FACT: &str = "loop:measured:";

/// A project's oracle as the measurements depend on it: its checks' names and arguments, in order.
pub fn oracle_fingerprint(source: &OracleSource) -> String {
    let checks: Vec<Value> = source.checks.iter().map(|c| json!([c.name, c.argv])).collect();
    Value::Array(checks).to_string()
}

fn check_json(c: &CheckResult) -> Value {
    json!({"name": c.name, "fail_to_pass": c.fail_to_pass, "accepted_runs": c.accepted_runs, "base_passed": c.base_passed})
}

fn check_from(v: &Value) -> Option<CheckResult> {
    let runs = v.get("accepted_runs")?.as_array()?;
    let run = |i: usize| runs.get(i).and_then(Value::as_bool);
    (runs.len() == 3).then_some(())?;
    Some(CheckResult {
        name: v.get("name")?.as_str()?.to_string(),
        fail_to_pass: v.get("fail_to_pass")?.as_bool()?,
        accepted_runs: [run(0)?, run(1)?, run(2)?],
        base_passed: v.get("base_passed")?.as_bool()?,
    })
}

fn strings(v: Option<&Value>) -> Option<Vec<String>> {
    v?.as_array()?.iter().map(|s| s.as_str().map(str::to_string)).collect()
}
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

/// The recovery choices and routed reviews one pass found for a scope.
type DecisionEntries = (
    Vec<crate::decision::recovery::RecoveryEntry>,
    Vec<crate::decision::review::ReviewEntry>,
);

/// A scope's recorded recovery and review decisions, by step (`crate::decision::{recovery, review}`).
pub const DECISION_LOG_FACT: &str = "loop:decision_log:";
/// A scope's last decision-case evaluation ([`decision_fact`]), where the Learning API reads it.
pub const DECISION_REPLAY_FACT: &str = "loop:decision_replay:";

/// A scope's decision log: the recovery choices and routed reviews of its finished cards, each kept by step, the
/// newest `crate::decision::ope::LOG_LIMIT` of each.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DecisionLog {
    #[serde(default)]
    pub recovery: BTreeMap<String, crate::decision::recovery::RecoveryEntry>,
    #[serde(default)]
    pub review: BTreeMap<String, crate::decision::review::ReviewEntry>,
}

fn cap_by_time<T>(map: &mut BTreeMap<String, T>, at: impl Fn(&T) -> i64) {
    let limit = crate::decision::ope::LOG_LIMIT;
    if map.len() > limit {
        let mut by_time: Vec<(i64, String)> = map.iter().map(|(k, v)| (at(v), k.clone())).collect();
        by_time.sort();
        for (_, k) in by_time.into_iter().take(map.len() - limit) {
            map.remove(&k);
        }
    }
}

impl DecisionLog {
    /// A stored log; an unreadable one is empty (it is rebuilt from the cards the role still sees).
    pub fn parse(text: Option<&str>) -> DecisionLog {
        text.and_then(|t| serde_json::from_str(t).ok()).unwrap_or_default()
    }

    /// Merges a card's entries; answers whether the log changed.
    pub fn merge(
        &mut self,
        recovery: Vec<crate::decision::recovery::RecoveryEntry>,
        review: Vec<crate::decision::review::ReviewEntry>,
    ) -> bool {
        let before = self.clone();
        for e in recovery {
            self.recovery.insert(e.step.clone(), e);
        }
        for e in review {
            self.review.insert(e.decision.step.clone(), e);
        }
        cap_by_time(&mut self.recovery, |e| e.at_us);
        cap_by_time(&mut self.review, |e| e.decision.at_us);
        *self != before
    }
}

/// What the loop fact `loop:decision_replay:<scope>` records (P7-06, observe level): the recovery log's on-policy
/// baseline (`crate::decision::recovery::baseline`) and the builtin routing table's review hindsight
/// (`crate::decision::review::builtin_effect`), each with its counts of used, excluded (no logged propensities) and
/// unscored decisions. Needed-fact recall (`crate::decision::retrieval`) is not evaluated here: the facts a session
/// was shown live in the memory store, which this role does not read, and no retrieval setting logs propensities.
pub fn decision_fact(log: &DecisionLog, at_us: i64) -> Value {
    let recovery: Vec<_> = log.recovery.values().cloned().collect();
    let review: Vec<_> = log.review.values().cloned().collect();
    json!({
        "at_us": at_us,
        "recovery": crate::decision::recovery::baseline(&recovery),
        "review": crate::decision::review::builtin_effect(&review),
    })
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
        for (key, value) in store.facts(MODE_CUSTODY_FACT) {
            if let Some(scope) = key.strip_prefix(MODE_CUSTODY_FACT).filter(|_| !value.is_empty()) {
                folded.mode_custody.insert(scope.to_string(), value);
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
            change_waits: BTreeMap::new(),
            oracle_fingerprints: BTreeMap::new(),
            observed_all_us: None,
            improver: None,
            workspace_improver: None,
            model_call_wait_us: 0,
            metered_eval_usd: 0.0,
            waive_g4: false,
            eval_spent: Default::default(),
            kits: None,
            finished,
            canary_queued,
            replays: None,
            source_cards: None,
        }
    }

    /// The observer filing source cards: in `shadow` or `auto`, a weakness no kit can address becomes a Backlog card
    /// on `project` through the controller's eval endpoint in `run_dir` (once per weakness key, by the controller).
    pub fn with_source_cards(mut self, run_dir: &Path, project: &str) -> Observer {
        self.source_cards = Some((run_dir.to_path_buf(), project.to_string()));
        self
    }

    /// Files a source card for each weakness no kit can address, in `shadow` or `auto` only; answers the keys the
    /// controller filed or had filed in this call. A key it answered is kept in `eval.db` ([`SOURCE_CARDS_FACT`]) and
    /// not asked for again; a refusal or a controller that does not answer is tried again on the next pass (the
    /// controller files a weakness once).
    fn file_source_cards(&self, mode: Mode, weaknesses: &[WeaknessRow]) -> Vec<String> {
        let Some((run_dir, project)) = &self.source_cards else {
            return Vec::new();
        };
        if !matches!(mode, Mode::Shadow | Mode::Auto) {
            return Vec::new();
        }
        let fact = format!("{SOURCE_CARDS_FACT}{project}");
        let mut known: Vec<String> = self
            .store
            .meta(&fact)
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let filed: Vec<String> = weaknesses
            .iter()
            .filter(|w| w.source_card && !known.contains(&w.key))
            .filter_map(|w| {
                let card = crate::mine::SourceCard::of(
                    &crate::mine::Weakness {
                        key: w.key.clone(),
                        count: usize::try_from(w.count).unwrap_or(usize::MAX),
                        cost: w.cost,
                        score: w.score,
                        source_card: true,
                    },
                    project,
                    Vec::new(),
                );
                crate::mine::file_source_card(run_dir, &card)
                    .ok()
                    .map(|_| w.key.clone())
            })
            .collect();
        if !filed.is_empty() {
            known.extend(filed.iter().cloned());
            if known.len() > SOURCE_CARDS_KEPT {
                known.drain(..known.len() - SOURCE_CARDS_KEPT);
            }
            let _ = self.store.record_fact(&fact, &json!(known).to_string());
        }
        filed
    }

    /// The observer with a replay lane: each scope in `shadow` or `auto` gates its proposals on candidate replays
    /// queued through the kit channel ([`Observer::gate_pass`]), and in `auto` scores its champion lineage on the
    /// sealed set. Replicates are cached in memory unless [`Observer::with_replay_cache`] gives a cache on disk.
    pub fn with_replays(mut self, settings: ReplaySettings, material: Box<dyn ReplayMaterial>) -> Observer {
        self.replays = Some(Replays {
            settings,
            material,
            cache: crate::cache::EvalCache::in_memory(),
        });
        self
    }

    /// The replay lane's cache (`crate::cache::EvalCache::at` in the eval directory).
    pub fn with_replay_cache(mut self, cache: crate::cache::EvalCache) -> Observer {
        if let Some(r) = self.replays.as_mut() {
            r.cache = cache;
        }
        self
    }

    /// The observer with the controller's eval endpoint: in a scope in `auto` it drives the canary, the monitors
    /// and the sealed audit (`crate::canary::drive`), and in any mode it rolls back an open rollout once the scope
    /// leaves `auto`.
    pub fn with_kit_channel(mut self, kits: Box<dyn crate::kit_channel::KitChannel>) -> Observer {
        self.kits = Some(kits);
        self
    }

    /// The observer with the owner's allowance for metered eval spend per window (`metered_eval_usd`; zero by
    /// default): improver sessions on a metered account and candidate replays, together.
    pub fn with_metered_eval_usd(mut self, usd: f64) -> Observer {
        self.metered_eval_usd = if usd.is_finite() { usd.max(0.0) } else { 0.0 };
        self
    }

    /// The observer with the owner's G4 waiver (`waive_g4`; false by default).
    pub fn with_g4_waiver(mut self, waive: bool) -> Observer {
        self.waive_g4 = waive;
        self
    }

    /// The eval plane's metered spend ([`METERED_LEDGER_FACT`]). An unreadable record is an error, never an empty
    /// ledger: nothing metered is spent until it reads again.
    fn metered_ledger(&self) -> Result<crate::ledger::MeteredLedger, String> {
        match self.store.meta(METERED_LEDGER_FACT) {
            None => Ok(crate::ledger::MeteredLedger::default()),
            Some(text) => serde_json::from_str(&text).map_err(|_| "the metered eval ledger is unreadable".to_string()),
        }
    }

    fn save_metered(&self, ledger: &crate::ledger::MeteredLedger) -> Result<(), String> {
        let text = serde_json::to_string(ledger).map_err(|e| e.to_string())?;
        self.store
            .record_fact(METERED_LEDGER_FACT, &text)
            .map_err(|e| e.to_string())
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

    /// The observer with the improver on a worker's harness login (`crate::model_calls`): workspace model calls the
    /// controller queues on an allowlisted worker, within the owner's caps. It runs where the API model would (scopes
    /// in `shadow` or `auto` on a custody-isolated host) and only when no API model is set. A pass never waits for a
    /// call: it queues one and collects it on a later pass (`crate::improver::improve_workspace`), dropping one still
    /// in flight after `wait`.
    pub fn with_workspace_improver(
        mut self,
        model: Arc<dyn crate::improver::WorkspaceModel>,
        wait: Duration,
    ) -> Observer {
        self.workspace_improver = Some(model);
        self.model_call_wait_us = i64::try_from(wait.as_micros()).unwrap_or(i64::MAX);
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
        // A workspace call in flight is collected on every pass, whatever the interval; in `observe` or `off` it is
        // dropped and nothing is asked of the controller.
        let in_flight = self.workspace_improver.is_some() && crate::improver::pending(&self.store, scope).is_some();
        if !mode.needs_gate() {
            if in_flight {
                crate::improver::forget_pending(&self.store, scope)?;
            }
            return Ok(false);
        }
        let key = format!("loop:improver:{scope}");
        let mut fact: Map<String, Value> = self
            .store
            .meta(&key)
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let last = fact.get("at_us").and_then(Value::as_i64);
        if !in_flight && last.is_some_and(|t| now_us.saturating_sub(t) < IMPROVE_EVERY_US) {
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
            // On a worker's harness login: the subscription's spend is governed by the controller's caps and
            // backoff for model calls (`kordlet_domain::model_call`), not by an account of the eval budget. A pass
            // queues or collects one call and never waits for it.
            None if self.workspace_improver.is_some() => {
                use crate::improver::WorkspaceStep;
                fact.insert("account".into(), crate::model_calls::CODEX_LOGIN.into());
                fact.insert("mode".into(), mode.as_str().into());
                let model = self.workspace_improver.as_deref().ok_or("no workspace improver")?;
                let step = crate::improver::improve_workspace(
                    &self.store,
                    scope,
                    mode,
                    self.custody,
                    model,
                    seed,
                    now_us,
                    self.model_call_wait_us,
                );
                match step {
                    Ok(WorkspaceStep::Queued { job, attempt }) => {
                        fact.insert("last".into(), format!("queued: {job} (attempt {attempt})").into());
                        keep(fact)?;
                        return Ok(false);
                    }
                    Ok(WorkspaceStep::Waiting { job }) => {
                        fact.insert("last".into(), format!("waiting: {job}").into());
                        keep(fact)?;
                        return Ok(false);
                    }
                    Ok(WorkspaceStep::Abandoned(why)) => Err(why),
                    Ok(WorkspaceStep::NotAllowed) => Ok(Run::NotAllowed),
                    Ok(WorkspaceStep::Idle(why)) => Ok(Run::Idle(why)),
                    Ok(WorkspaceStep::Ran(run)) => Ok(run),
                    Err(e) => Err(e),
                }
            }
            None => improve(&self.store, scope, mode, self.custody, None, seed, now_us),
            // A local model spends no metered allowance and no subscription window: no account, no budget to keep.
            Some(model) if model.account() == crate::improver::ModelAccount::Local => {
                fact.insert("account".into(), Value::Null);
                improve(&self.store, scope, mode, self.custody, Some(model), seed, now_us)
            }
            Some(model) => {
                let waiting = |mut fact: Map<String, Value>, why: String| {
                    fact.insert("mode".into(), mode.as_str().into());
                    fact.insert("last".into(), format!("waiting: {why}").into());
                    keep(fact).map(|_| false)
                };
                let (mut budget, account) = match self.eval_budget(&model.account(), now_us) {
                    Ok(b) => b,
                    Err(why) => return waiting(fact, why),
                };
                // On a metered account the session gets what the window's allowance has left, not the whole
                // allowance again: every session and replay of the window shares `metered_eval_usd`.
                if budget.metered() {
                    let left = match self.metered_ledger() {
                        Ok(l) => l.remaining(self.metered_eval_usd, now_us),
                        Err(why) => return waiting(fact, why),
                    };
                    if left <= 0.0 {
                        return waiting(fact, crate::ledger::METERED_SPENT.to_string());
                    }
                    budget.metered_usd = budget.metered_usd.min(left);
                }
                let budgeted = crate::budget::Budgeted::new(
                    model,
                    budget.clone(),
                    production_probe(source, self.cursor, &account, &budget, &self.folded.steps),
                );
                let run = improve(&self.store, scope, mode, self.custody, Some(&budgeted), seed, now_us);
                let (spent_pct, spent_usd) = budgeted.spent();
                if budget.metered() {
                    let mut ledger = self.metered_ledger()?;
                    ledger.charge(spent_usd, now_us);
                    self.save_metered(&ledger)?;
                }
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
        // Held while the lane owes it something: a pending replay case it can measure, or a change it could not read.
        let awaiting_lane = self.lane.is_some()
            && (self.waiting.contains_key(run)
                || card.checks.is_empty()
                    && build_cases(card)
                        .iter()
                        .any(|c| matches!(assess(c, card), CaseState::Pending(_)) && bundle(c, card).is_some()));
        quiet && !awaiting_lane
    }

    /// The observer with a verifier lane: each pending replay case's oracle is measured against its accepted
    /// commit, moving the case to admitted, regression-only, `flaky` or refused.
    pub fn with_oracle_lane(mut self, lane: Box<dyn OracleLane + Send>) -> Observer {
        self.lane = Some(lane);
        self
    }

    /// The oracles the lane measures with, so a kept measurement is reused only under the oracle it was taken with.
    pub fn with_oracle_sources(mut self, sources: &[OracleSource]) -> Observer {
        self.oracle_fingerprints = sources
            .iter()
            .map(|s| (s.project.clone(), oracle_fingerprint(s)))
            .collect();
        self
    }

    fn oracle_of(&self, card: &CardRecord) -> String {
        card.project
            .known()
            .and_then(|p| self.oracle_fingerprints.get(p))
            .cloned()
            .unwrap_or_default()
    }

    /// Puts back what the lane measured for `card` before a restart ([`MEASURED_FACT`]): the change read from the
    /// mirror while the card's commits are the same, and the checks while its oracle is too. An unreadable fact is
    /// ignored (the card is measured again).
    fn restore_measured(&self, card: &mut CardRecord) {
        let Some(text) = self.store.meta(&format!("{MEASURED_FACT}{}", card.run_id)) else {
            return;
        };
        let Ok(kept) = serde_json::from_str::<Value>(&text) else {
            return;
        };
        let same = |key: &str, field: &Field<String>| {
            kept.get(key).and_then(Value::as_str) == field.known().map(String::as_str)
        };
        if !same("base", &card.base) || !same("accepted", &card.accepted) || card.accepted.known().is_none() {
            return;
        }
        if card.changed_files.is_empty()
            && let (Some(files), Some(diff)) = (strings(kept.get("changed_files")), strings(kept.get("accepted_diff")))
        {
            card.changed_files = files;
            if card.accepted_diff.is_empty() {
                card.accepted_diff = diff;
            }
        }
        if card.checks.is_empty() && kept.get("oracle").and_then(Value::as_str) == Some(self.oracle_of(card).as_str()) {
            let checks: Option<Vec<CheckResult>> = kept
                .get("checks")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(check_from).collect())
                .unwrap_or(Some(Vec::new()));
            if let Some(checks) = checks {
                card.checks = checks;
            }
        }
    }

    /// Keeps what the lane measured for `card` ([`MEASURED_FACT`]). A failed write is not fatal: the card is only
    /// measured again after a restart.
    fn keep_measured(&self, card: &CardRecord) {
        let Some(accepted) = card.accepted.known() else {
            return;
        };
        let fact = json!({
            "base": card.base.known(),
            "accepted": accepted,
            "oracle": self.oracle_of(card),
            "changed_files": card.changed_files,
            "accepted_diff": card.accepted_diff,
            "checks": card.checks.iter().map(check_json).collect::<Vec<_>>(),
        });
        if let Err(e) = self
            .store
            .record_fact(&format!("{MEASURED_FACT}{}", card.run_id), &fact.to_string())
        {
            eprintln!(
                "kordlet eval: what the lane measured for {} could not be kept: {e}",
                card.run_id
            );
        }
    }

    /// Fills `card.checks` from the verifier lane when one of its replay cases awaits it; answers why the oracle
    /// is unscored when its run failed.
    fn measure(&mut self, card: &mut CardRecord, now_us: i64) -> Option<String> {
        let lane = self.lane.as_mut()?;
        if let Some((_, reason)) = self
            .unscored
            .get(&card.run_id)
            .filter(|(n, _)| *n >= MAX_ORACLE_ATTEMPTS)
        {
            self.waiting.remove(&card.run_id);
            return Some(reason.clone());
        }
        // First, whatever the card holds: the leak scan needs the change too.
        match fill_accepted_change(lane.as_mut(), card) {
            Ok(()) => {
                self.change_waits.remove(&card.run_id);
                self.waiting.remove(&card.run_id);
            }
            Err(why) => {
                let since = *self.change_waits.entry(card.run_id.clone()).or_insert(now_us);
                let reason = format!("the verifier lane cannot read the accepted change ({why})");
                if now_us.saturating_sub(since) >= CHANGE_WAIT_US {
                    // The mirror never got the commits (a squashed or deleted head): unscored, and the card retires.
                    self.change_waits.remove(&card.run_id);
                    self.waiting.remove(&card.run_id);
                    self.unscored
                        .insert(card.run_id.clone(), (MAX_ORACLE_ATTEMPTS, reason.clone()));
                    return Some(reason);
                }
                // Not an oracle run: no attempt is counted, and the card is held and asked again once the lane is ready.
                self.waiting.insert(card.run_id.clone(), reason.clone());
                return Some(reason);
            }
        }
        if !card.checks.is_empty() {
            return None;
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
            // Served once the gate can run: a kit channel to queue replays through and a replay lane.
            Some(m) if self.kits.is_some() && self.replays.is_some() => (m, None),
            Some(m) => (
                Mode::Observe,
                Some(format!(
                    "{}: not served, no replay lane or controller channel is configured to gate with",
                    m.as_str()
                )),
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
                if self.waiting.contains_key(*run) {
                    lane_ready
                } else {
                    c.checks.is_empty() && self.unscored.get(*run).is_some_and(|(n, _)| *n < MAX_ORACLE_ATTEMPTS)
                }
            })
            .map(|(run, _)| run.clone())
            .collect();
        let mut work: BTreeSet<String> = dirty;
        work.extend(retry);
        let mut routes: BTreeMap<String, Vec<crate::decision::ope::RoutedEntry>> = BTreeMap::new();
        let mut decisions: BTreeMap<String, DecisionEntries> = BTreeMap::new();
        for run in work {
            let Some(mut card) = self.folded.record(&run) else {
                continue;
            };
            let scope = scope_of(&card);
            if self.effective_mode(&scope).0 == Mode::Off {
                continue;
            }
            let held = self.cards.contains_key(&run);
            if !held && self.lane.is_some() {
                // First seen by this process: what the lane measured before a restart stays with the card.
                self.restore_measured(&mut card);
            }
            if let Some((known, _)) = self.cards.get(&run) {
                // Measured before: the measurements stay with the card while its commits are the same (a reopened
                // card with a new head is measured again).
                let same_commits = card.accepted == known.accepted && card.base == known.base;
                if card.checks.is_empty() && !known.checks.is_empty() && same_commits {
                    card.checks = known.checks.clone();
                }
                // So does the change read from the mirror for a card that recorded none.
                if card.changed_files.is_empty() && card.accepted == known.accepted {
                    card.changed_files = known.changed_files.clone();
                    if card.accepted_diff.is_empty() {
                        card.accepted_diff = known.accepted_diff.clone();
                    }
                }
            }
            let before = (card.changed_files.len(), card.checks.len());
            let unscored = self.measure(&mut card, now_us);
            if (card.changed_files.len(), card.checks.len()) != before {
                self.keep_measured(&card);
            }
            let split = assign_split(&card.card_id, card.closed_us, now_us);
            report.cases += self.record_card(&card, split, now_us, unscored.as_deref())?;
            report.cards += 1;
            routes
                .entry(scope.clone())
                .or_default()
                .extend(self.folded.routed_entries(&run, card.closed_us));
            let (recovery, review) = self.folded.decision_entries(&run, &card);
            let entry = decisions.entry(scope.clone()).or_default();
            entry.0.extend(recovery);
            entry.1.extend(review);
            touched_scopes.insert(scope);
            self.cards.insert(run, (card, split));
        }
        self.log_routes(routes)?;
        self.log_decisions(decisions)?;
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
                let key = format!("{MEASURED_FACT}{run}");
                if self.store.meta(&key).is_some_and(|v| !v.is_empty()) {
                    // A retired card is never measured again: its kept measurements go (the store has no delete).
                    if let Err(e) = self.store.record_fact(&key, "") {
                        eprintln!("kordlet eval: the kept measurements of {run} could not be emptied: {e}");
                    }
                }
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
        let observed = scopes.clone();
        for scope in scopes {
            self.observe_scope(&scope, now_us, source)?;
        }
        // A workspace model call in flight is collected on every pass, also in a scope nothing changed in: one short
        // request each, never a wait (`crate::improver::improve_workspace`).
        if self.workspace_improver.is_some() {
            let in_flight: Vec<String> = self
                .store
                .facts("loop:improver_call:")
                .into_iter()
                .filter_map(|(key, _)| key.strip_prefix("loop:improver_call:").map(str::to_string))
                .filter(|scope| !observed.contains(scope) && crate::improver::pending(&self.store, scope).is_some())
                .collect();
            for scope in in_flight {
                let _ = self.improve_scope(&scope, now_us, source);
            }
        }
        if all_due {
            self.replay_routes(now_us)?;
            self.replay_decisions(now_us)?;
        }
        self.report_power(now_us);
        // A gate pass that fails is recorded per scope (`GATE_RUN_FACT`, with how many passes in a row failed) and
        // tried again next pass; it never keeps the canary from being monitored or rolled back.
        let _ = self.gate_pass(now_us);
        self.drive_kits(now_us)?;
        for scope in std::mem::take(&mut self.folded.modes_dirty) {
            if let Some(mode) = self.folded.modes.get(&scope) {
                self.store
                    .record_fact(&format!("loop:mode:{scope}"), mode.as_str())
                    .map_err(|e| e.to_string())?;
                let custody = self.folded.mode_custody.get(&scope).map_or("", String::as_str);
                self.store
                    .record_fact(&format!("{MODE_CUSTODY_FACT}{scope}"), custody)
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

    /// Keeps the recovery choices and routed reviews of the cards recorded this pass in their scope's decision log
    /// (`loop:decision_log:<scope>`). Written only when it changed.
    fn log_decisions(&self, decisions: BTreeMap<String, DecisionEntries>) -> Result<(), String> {
        for (scope, (recovery, review)) in decisions {
            if recovery.is_empty() && review.is_empty() {
                continue;
            }
            let key = format!("{DECISION_LOG_FACT}{scope}");
            let mut log = DecisionLog::parse(self.store.meta(&key).as_deref());
            if log.merge(recovery, review) {
                let text = serde_json::to_string(&log).map_err(|e| e.to_string())?;
                self.store.record_fact(&key, &text).map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    /// The decision-case evaluators at observe level ([`decision_fact`]): for each scope with a decision log, the
    /// loop fact `loop:decision_replay:<scope>`, at most once an hour per scope. It promotes nothing and sends no kit
    /// command.
    fn replay_decisions(&self, now_us: i64) -> Result<(), String> {
        for (key, text) in self.store.facts(DECISION_LOG_FACT) {
            let Some(scope) = key.strip_prefix(DECISION_LOG_FACT) else {
                continue;
            };
            let fact = format!("{DECISION_REPLAY_FACT}{scope}");
            let last = self
                .store
                .meta(&fact)
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                .and_then(|v| v.get("at_us").and_then(Value::as_i64));
            if last.is_some_and(|t| now_us.saturating_sub(t) < OBSERVE_ALL_US) {
                continue;
            }
            let answer = decision_fact(&DecisionLog::parse(Some(&text)), now_us);
            self.store
                .record_fact(&fact, &answer.to_string())
                .map_err(|e| e.to_string())?;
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
    /// baseline; in any other mode, or when it is stale (`Observer::offer_refused`), it is dropped. The gate pass
    /// ([`Observer::gate_pass`]) records the decisions. What each pass did is the loop fact `loop:kits:<scope>`.
    /// The sealed audit compares the lineage's sealed scores, read from the sealed directory ([`sealed_score`]).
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
            let mut lineage = crate::kit_channel::lineage_of(kits.doc(&scope).as_ref());
            for a in &mut lineage {
                a.sealed = sealed_score(&self.store, &a.kit);
            }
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
    /// back in the scope before; it passed without saying that G4 passed ([`crate::decision::recovery::G4_PASSED`]:
    /// the incident set could not be evaluated, or the decision predates it) and the owner has not waived G4
    /// (`waive_g4`); or it passed and the controller could not be given the candidate's content. `None`: offer it.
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
        let crate::gate::GateDecision::Pass { reasons } = &gate.decision else {
            return None;
        };
        // Fail closed: a pass is promoted as it is only when it says the incident regression set was evaluated on the
        // candidate and passed; any other pass needs the owner's G4 waiver.
        let g4_passed = reasons
            .iter()
            .any(|r| r.starts_with(crate::decision::recovery::G4_PASSED));
        if !g4_passed && !self.waive_g4 {
            return dropped(format!(
                "{G4_NOT_EVALUATED}, and the owner has not waived it (waive_g4)"
            ));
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
                // What a replay of a hidden case starts from (its brief is task text) stays with its oracle.
                if split != Split::Dev
                    && let Some(doc) = replay_case_doc(case, card, &b)
                {
                    self.store
                        .hide_oracle(split_name, &case_material_id(&case.id), &doc)
                        .map_err(|e| e.to_string())?;
                }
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
        // A weakness no kit can address is filed as a source card on the Kordlet repository: the hook point.
        let _ = self.file_source_cards(mode, &weaknesses);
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

// ---- The gate pass: candidate replays, the gate, and the sealed scores. ----

/// A scope's replay run as the Learning view may see it (`{at_us, mode, ...}`): what the gate pass did or waits
/// for, with counts only. A run's cases and per-case results stay in the hidden directories.
pub const GATE_RUN_FACT: &str = "loop:gate_run:";
/// The kits of a scope's lineage whose sealed scoring scored nothing, each with when (`{<kit>: at_us}`), so each kit
/// waits [`SEALED_RETRY_US`] before it is tried again and two unscorable kits do not take turns.
const SEALED_TRIED_FACT: &str = "loop:sealed_tried:";
/// The eval plane's metered spend and open replay reservations in the current window
/// (`crate::ledger::MeteredLedger`): every replay is paid from a metered custody key.
pub const METERED_LEDGER_FACT: &str = "loop:metered_ledger";
/// The weakness keys whose source card the controller filed (or had filed), per project (`<fact><project>`): not
/// asked for again.
const SOURCE_CARDS_FACT: &str = "loop:source_cards_filed:";
/// The most filed weakness keys a project remembers.
const SOURCE_CARDS_KEPT: usize = 2_000;
/// What a passing gate decision says when the incident regression set could not be evaluated on the candidate.
pub const G4_NOT_EVALUATED: &str =
    "G4 not evaluated: the incident regression set could not be run on the candidate's kit";
/// What a passing gate decision says when the owner waived G4 (`waive_g4`).
pub const G4_WAIVED: &str = "G4 waived by the owner (waive_g4)";

/// A gate decision's reasons when the incident regression set failed on the candidate: G4 (in the gate's words),
/// then each failed incident in plain words.
fn incident_reasons(report: &crate::decision::recovery::IncidentReport) -> Vec<String> {
    let mut reasons = vec!["G4: the incident regression set did not pass".to_string()];
    reasons.extend(report.failed.iter().cloned());
    reasons
}
/// How long a run may take: past it, a replay not queued or not finished is counted as unscored, and the run ends.
pub const REPLAY_RUN_MAX_US: i64 = 7 * DAY_US;
/// How long a sealed scoring that scored nothing waits before the same kit is tried again.
pub const SEALED_RETRY_US: i64 = DAY_US;

/// One replay of a run: one case on one kit, all its replicates.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
struct ReplayJob {
    case_id: String,
    card_id: String,
    stratum: String,
    /// `champion`, `candidate` or `sealed`.
    arm: String,
    kit: String,
    /// The controller's replay step, once queued.
    job_id: Option<String>,
    done: bool,
    /// Why it ended without records, when it did.
    note: Option<String>,
    /// The replicates' records (`crate::kit_channel::ReplayAnswer::records`).
    records: Vec<Value>,
    /// Answered from the cache, never queued.
    cached: bool,
}

/// A gate run (a candidate and its champion on the scope's gate cases) or a sealed scoring (one kit of the lineage
/// on the sealed cases). Kept in the split's hidden directory, never in `eval.db`.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
struct ReplayRun {
    proposal: Option<String>,
    candidate: Option<String>,
    /// The champion the candidate is gated against (`None`: the less specific layers).
    champion: Option<String>,
    /// The kit a sealed scoring scores.
    kit: Option<String>,
    planned_at_us: i64,
    jobs: Vec<ReplayJob>,
}

/// What planning a run came to.
enum Planned {
    Run(ReplayRun),
    Wait(String),
    Decided(Value),
}

/// The hidden file of a case's replay material (`<case>-case.json` beside its oracle).
fn case_material_id(case_id: &str) -> String {
    format!("{case_id}-case")
}

/// A short hex name for a hidden file named by free text (a scope, a kit).
fn hidden_name(prefix: &str, text: &str) -> String {
    format!("{prefix}-{}", &kordlet_types::hash::sha256_hex(text.as_bytes())[..32])
}

/// What a replay of a hidden case starts from: the controller's case (`kordlet_domain::command::system::replay_case`)
/// with the project and the stratum the gate judges it in. `None` when the project or the as-of time is unknown.
fn replay_case_doc(
    case: &crate::corpus::oracle::EvalCase,
    card: &CardRecord,
    b: &crate::corpus::oracle::OracleBundle,
) -> Option<Value> {
    if case.kind != CaseKind::ReplayImplement {
        return None;
    }
    let project = card.project.known()?;
    let as_of = case.base.as_of_us.known()?;
    Some(
        json!({"case_id": case.id, "card_id": card.card_id, "project": project, "base_commit": b.base,
        "accepted_commit": b.accepted, "brief": case.task, "base_time_us": as_of,
        "stratum": case.executor.known().cloned().unwrap_or_else(|| "unknown".into())}),
    )
}

/// A kit's success rate on the sealed set, as the role's sealed replays scored it; read from the sealed directory
/// (the score never enters `eval.db`). `None` when it was never scored.
pub fn sealed_score(store: &EvalStore, kit: &str) -> Option<f64> {
    let (_, sealed) = store.hidden()?;
    let path = sealed.join(format!("{}.json", hidden_name("score", kit)));
    let v: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    if v.get("kit")?.as_str()? != kit {
        return None;
    }
    v.get("success")?.as_f64().filter(|s| s.is_finite())
}

/// The always-on characters of the builtin kit with `kit`'s layer over it (the gate's G5 compares them).
fn always_on_chars(store: &EvalStore, kit: Option<&str>) -> usize {
    let mut tree = kordlet_kit::load::embedded_tree();
    if let Some(kit) = kit {
        for (path, file) in crate::improver::layer_tree(store, kit).iter() {
            tree.insert(path.to_string(), file.clone());
        }
    }
    kordlet_kit::format::ALWAYS_ON
        .iter()
        .filter_map(|p| tree.get(p))
        .filter_map(|f| f.as_str())
        .map(|t| t.chars().count())
        .sum()
}

/// What a candidate replay can measure of a candidate against its champion ([`replay_gateable`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gateable {
    /// The arms' kits are the same in everything the replay's session is given: replaying them measures noise.
    Same,
    /// They differ in what the session is given (`applied`); `unapplied` changed too but the replay cannot apply it.
    Differs {
        applied: Vec<String>,
        unapplied: Vec<String>,
    },
    /// They differ only in what the replay cannot apply (another stage's prompt, routing, recovery, memory, retrieval,
    /// review, hooks, or a surface the route has not): the proposal cannot be gated by a replay.
    NotApplied(Vec<String>),
    /// An arm's files are not held here, so what differs is not known: gated as before.
    Unknown,
}

/// The kit `kit` (a variant this store holds, or the builtin root) merged over the builtin kit, as a card's step runs
/// on it when it is its scope's champion; `None` when the store does not hold the variant's files.
fn merged_kit(store: &EvalStore, kit: &str) -> Option<kordlet_kit::ResolvedKit> {
    use kordlet_kit::format::{Layer, Manifest};
    let builtin = kordlet_kit::load::embedded_tree();
    let builtin_hash = kordlet_kit::hash::tree_hash(&builtin);
    if kit == crate::improver::builtin_root() {
        return Some(kordlet_kit::layers::merge(&[(Layer::L0, builtin_hash, &builtin)]));
    }
    let tree = crate::improver::layer_tree(store, kit);
    let layer = Manifest::of(&tree).ok()?.layer;
    Some(kordlet_kit::layers::merge(&[
        (Layer::L0, builtin_hash, &builtin),
        (layer, kit.to_string(), &tree),
    ]))
}

/// Whether a candidate replay on `route` gives its session the kit file `path`: the implementation prompt it renders
/// the task from and the always-on text (guardrails, playbook, tool notes) on every route; skills and subagents only
/// where a provider surface installs them (the login route's Codex sessions). Nothing else of a kit (another stage's
/// prompt, routing, recovery, memory, retrieval, review, hooks, schemas) reaches a replayed implementation session.
pub fn replay_applies(route: ReplayRoute, workflow: &str, path: &str) -> bool {
    let implement = kordlet_kit::format::prompt_path(workflow, kordlet_domain::prompts::PromptKey::ImplementTask);
    path == implement
        || kordlet_kit::format::ALWAYS_ON.contains(&path)
        || (route == ReplayRoute::CodexLogin && (path.starts_with("skills/") || path.starts_with("subagents/")))
}

/// What a replay on `route` can measure of `candidate` against `champion`: the files their merged kits differ in
/// (the manifest aside), split by [`replay_applies`].
pub fn replay_gateable(store: &EvalStore, route: ReplayRoute, champion: &str, candidate: &str) -> Gateable {
    let (Some(a), Some(b)) = (merged_kit(store, champion), merged_kit(store, candidate)) else {
        return Gateable::Unknown;
    };
    let workflow = kordlet_kit::format::Manifest::of(&b.tree)
        .map(|m| m.workflow)
        .unwrap_or_else(|_| kordlet_kit::format::DEFAULT_WORKFLOW.to_string());
    let paths: BTreeSet<&str> = a.tree.paths().chain(b.tree.paths()).collect();
    let changed: Vec<String> = paths
        .into_iter()
        .filter(|p| *p != kordlet_kit::format::MANIFEST)
        .filter(|p| a.tree.get(p).map(|f| f.bytes()) != b.tree.get(p).map(|f| f.bytes()))
        .map(str::to_string)
        .collect();
    let (applied, unapplied): (Vec<String>, Vec<String>) =
        changed.into_iter().partition(|p| replay_applies(route, &workflow, p));
    match (applied.is_empty(), unapplied.is_empty()) {
        (true, true) => Gateable::Same,
        (true, false) => Gateable::NotApplied(unapplied),
        (false, _) => Gateable::Differs { applied, unapplied },
    }
}

/// The first case of `run` whose arms' records name different settings: the model, the reasoning effort or the
/// harness version a session recorded (a record that names none of one counts as naming it unknown, which differs
/// from any named one).
fn arms_differ(run: &ReplayRun) -> Option<String> {
    let mut by_case: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for job in &run.jobs {
        for r in &job.records {
            let setting = ["model", "effort", "harness_version"]
                .map(|k| r.get(k).and_then(Value::as_str).unwrap_or_default().to_string())
                .join("\n");
            by_case.entry(job.case_id.as_str()).or_default().insert(setting);
        }
    }
    by_case
        .into_iter()
        .find(|(_, settings)| settings.len() > 1)
        .map(|(case, _)| case.to_string())
}

/// The ledger label of one replicate of a job.
fn label(job: &ReplayJob, replicate: u32) -> String {
    format!("{}:{}:{}:r{replicate}", job.case_id, job.arm, job.kit)
}

/// A replay record as the gate scores it: the role's case and card, each replicate held to its case budget. A cost
/// the custody process did not settle cannot be held to the budget, so that replicate is unscored.
fn run_record(job: &ReplayJob, r: &Value, budget: &crate::ledger::CaseBudget) -> crate::score::RunRecord {
    let cost = r.get("cost_usd").and_then(Value::as_f64).filter(|c| c.is_finite());
    let small = |k: &str| r.get(k).and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok());
    let mut run = crate::score::RunRecord {
        case_id: job.case_id.clone(),
        card_id: job.card_id.clone(),
        replicate: small("replicate").unwrap_or(u32::MAX),
        oracle_passed: r.get("oracle_passed").and_then(Value::as_bool),
        findings: small("findings").unwrap_or(0),
        cost_usd: cost.unwrap_or(0.0),
        wall_s: r.get("wall_s").and_then(Value::as_f64).unwrap_or(0.0),
        violations: r
            .get("violations")
            .and_then(Value::as_array)
            .map(|v| v.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
            .unwrap_or_default(),
        judge: r.get("judge").and_then(Value::as_str).unwrap_or_default().to_string(),
        model_version: r
            .get("model_version")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    };
    if cost.is_none() {
        run.oracle_passed = None;
    }
    crate::ledger::hold_to_budget(&mut run, budget);
    run
}

/// The cache key of one replicate of a case on a kit, as of the run's start (`crate::cache::session_key`'s parts:
/// the brief as the prompt, the base and its as-of time as the context tree).
fn replicate_key(
    settings: &ReplaySettings,
    case: &Value,
    kit: &str,
    replicate: u32,
    at_us: i64,
) -> crate::cache::CacheKey {
    let text = |k: &str| case.get(k).map(Value::to_string).unwrap_or_default();
    let sha = |s: &str| kordlet_types::hash::sha256_hex(s.as_bytes());
    // A replicate on a worker's login is its own class: never answered from a custody replicate, nor the other way.
    let (provider, class) = if settings.login() {
        ("codex-login".to_string(), "replay:codex-login".to_string())
    } else {
        (settings.provider.clone(), format!("replay:{}", settings.wire))
    };
    crate::cache::CacheKey {
        provider,
        account_class: class,
        model_version: crate::cache::model_version_key(&settings.model, None, at_us),
        prompt_sha256: sha(&text("brief")),
        context_tree_sha256: sha(&format!("{}\n{}", text("base_commit"), text("base_time_us"))),
        kit_hash: kit.to_string(),
        replicate,
    }
}

/// The idempotency key of one replay of a run (all its replicates): the split, the scope, the run (when it was
/// planned, its proposal or sealed kit), the case, the arm and the kit. The controller answers a replay queued under
/// it before with that replay's step, so an answer the role lost never queues the replay twice, and the metered
/// ledger holds the replay's reservation under it.
fn replay_idem_key(split: &str, scope: &str, run: &ReplayRun, job: &ReplayJob) -> String {
    let identity = [
        scope,
        &run.planned_at_us.to_string(),
        run.proposal.as_deref().unwrap_or(""),
        run.kit.as_deref().unwrap_or(""),
        &job.case_id,
        &job.arm,
        &job.kit,
    ]
    .join("\n");
    format!(
        "replay:{split}:{}",
        &kordlet_types::hash::sha256_hex(identity.as_bytes())[..48]
    )
}

/// Whether a refusal came from the controller itself (it answered and queued nothing), as opposed to a call that
/// did not get its answer (the replay may have been queued).
fn controller_refused(error: &str) -> bool {
    !(error.starts_with("the controller") || error.contains("in time"))
}

/// Whether a refused replay may be queued later: the controller is busy, out of reach, or not isolated right now.
fn retry_later(error: &str) -> bool {
    error.contains("Conflict")
        || error.contains("Forbidden")
        || error.contains("in time")
        || error.starts_with("the controller")
}

/// Keeps a finished replay's replicates in the cache: only one scored, within its budget, with no violation, on the
/// configured model (one that reports another model version than the key's is not cached).
fn cache_records(replays: &mut Replays, case: &Value, job: &ReplayJob, at_us: i64) {
    let budget = replays.settings.case_budget();
    for r in &job.records {
        let record = run_record(job, r, &budget);
        let on_model = record.model_version.is_empty() || record.model_version == replays.settings.model;
        if record.oracle_passed.is_none() || !record.violations.is_empty() || !on_model {
            continue;
        }
        let key = replicate_key(&replays.settings, case, &job.kit, record.replicate, at_us);
        let cost = record.cost_usd;
        let _ = replays.cache.get_or_run(&key, || {
            Ok(crate::cache::Cached {
                output: r.clone(),
                cost_usd: cost,
            })
        });
    }
}

/// The distinct cases of a run.
fn cases_of(run: &ReplayRun) -> usize {
    run.jobs
        .iter()
        .map(|j| j.case_id.as_str())
        .collect::<BTreeSet<_>>()
        .len()
}

/// A run in flight, in counts only.
fn progress(split: &str, run: &ReplayRun) -> Value {
    let count = |f: &dyn Fn(&ReplayJob) -> bool| run.jobs.iter().filter(|j| f(j)).count();
    let mut note = json!({"running": split, "cases": cases_of(run), "replays": run.jobs.len(),
        "queued": count(&|j| j.job_id.is_some()), "done": count(&|j| j.done), "cached": count(&|j| j.cached),
        "planned_at_us": run.planned_at_us});
    if let Some(p) = &run.proposal {
        note["proposal"] = json!(p);
    }
    if let Some(k) = &run.kit {
        note["kit"] = json!(crate::rollback::short(k));
    }
    note
}

impl Observer {
    /// The gate pass, once per pass with a kit channel and a replay lane: for each scope in `shadow` or `auto`, the
    /// gate run in flight goes on, or the oldest proposal waiting in the proposal store starts one; in `auto` with
    /// nothing to gate, the champion lineage is scored on the sealed set. What it did is the loop fact
    /// [`GATE_RUN_FACT`]. In `observe` and `off` nothing is queued, read or recorded.
    pub fn gate_pass(&mut self, now_us: i64) -> Result<(), String> {
        let Some(mut kits) = self.kits.take() else {
            return Ok(());
        };
        let Some(mut replays) = self.replays.take() else {
            self.kits = Some(kits);
            return Ok(());
        };
        let scopes: Vec<String> = self.folded.modes.keys().cloned().collect();
        let mut outcome = Ok(());
        for scope in scopes {
            let mode = self.learning_mode(&scope);
            if !mode.needs_gate() {
                continue;
            }
            let key = format!("{GATE_RUN_FACT}{scope}");
            let mut note = match self.gate_scope(&scope, mode, kits.as_mut(), &mut replays, now_us) {
                Ok(note) => note,
                Err(e) => {
                    outcome = Err(e.clone());
                    // How many passes in a row failed on this scope, so a stuck gate is visible in the status.
                    let before = self
                        .store
                        .meta(&key)
                        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                        .filter(|v| v.get("error").is_some())
                        .and_then(|v| v.get("errors").and_then(Value::as_u64))
                        .unwrap_or(0);
                    json!({"error": e, "errors": before + 1})
                }
            };
            if let Some(o) = note.as_object_mut() {
                o.insert("at_us".into(), json!(now_us));
                o.insert("mode".into(), json!(mode.as_str()));
            }
            if let Err(e) = self.store.record_fact(&key, &note.to_string()) {
                outcome = Err(e.to_string());
            }
        }
        self.kits = Some(kits);
        self.replays = Some(replays);
        outcome
    }

    fn gate_scope(
        &mut self,
        scope: &str,
        mode: Mode,
        kits: &mut dyn crate::kit_channel::KitChannel,
        replays: &mut Replays,
        now_us: i64,
    ) -> Result<Value, String> {
        // The controller took the mode under its custody fact; a mode set under anything but isolation runs nothing
        // (the controller refuses such a replay too, and demotes such a scope to `observe`).
        if let Some(custody) = self.folded.mode_custody.get(scope).filter(|c| *c != "isolated") {
            return Ok(json!({"waiting": format!("the mode was set under custody {custody}, not isolated")}));
        }
        let run = match self.load_run("gate", scope) {
            Some(run) => run,
            None => {
                let waiting = self.store.proposals(scope, "proposed").map_err(|e| e.to_string())?;
                let Some(proposal) = waiting.into_iter().next() else {
                    return self.sealed_scope(scope, mode, kits, replays, now_us);
                };
                match self.plan_gate(scope, &proposal, kits, replays, now_us)? {
                    Planned::Run(run) => run,
                    Planned::Wait(why) => return Ok(json!({"proposal": proposal.id, "waiting": why})),
                    Planned::Decided(note) => return Ok(note),
                }
            }
        };
        let run = self.advance(run, "gate", scope, kits, replays, now_us);
        if run.jobs.iter().all(|j| j.done) {
            return self.finish_gate(scope, &run, &replays.settings, now_us);
        }
        self.save_run("gate", scope, &run)?;
        Ok(progress("gate", &run))
    }

    /// Plans a gate run of `proposal`: the scope's gate cases, both arms. A variant that already took its shot this
    /// epoch is failed at once (G6) without a replay; anything else that would keep the gate from deciding waits,
    /// spending nothing.
    fn plan_gate(
        &self,
        scope: &str,
        proposal: &crate::store::ProposalRow,
        kits: &mut dyn crate::kit_channel::KitChannel,
        replays: &Replays,
        now_us: i64,
    ) -> Result<Planned, String> {
        let candidate = proposal.variant.as_str();
        if let Err(e) = kits.refresh(scope) {
            return Ok(Planned::Wait(format!("the kit document cannot be read: {e}")));
        }
        let champion = kits
            .doc(scope)
            .and_then(|d| d.get("champion").and_then(Value::as_str).map(str::to_string));
        let incidents = self.incidents(candidate);
        if crate::gate::shot_taken(&self.store, candidate, now_us) {
            let input = self.gate_input(
                scope,
                candidate,
                champion.as_deref(),
                BTreeMap::new(),
                incidents.as_ref(),
                now_us,
            );
            let decision =
                crate::gate::decide(&self.store, scope, &[], &[], &input, now_us).map_err(|e| e.to_string())?;
            return self
                .conclude(scope, &proposal.id, candidate, champion.as_deref(), &decision, now_us)
                .map(Planned::Decided);
        }
        // G4 first: re-deciding the incident set on the candidate's kit costs nothing, so a candidate that fails it is
        // failed before anything is replayed, without its shot or the scope's query. The set is public: nothing about
        // the gate cases is learned from it.
        if let Some(report) = incidents.as_ref().filter(|r| !r.passed()) {
            let decision = crate::gate::GateDecision::Fail {
                reasons: incident_reasons(report),
                quarantine: false,
            };
            return self
                .conclude(scope, &proposal.id, candidate, champion.as_deref(), &decision, now_us)
                .map(Planned::Decided);
        }
        // A replay measures only what its session is given: a candidate that changes nothing of that is not replayed.
        // One identical to its champion there is inconclusive (no shot, no query spent); one whose change no replay
        // can apply is rejected with the reason, never "passed" on noise.
        let baseline = champion.clone().unwrap_or_else(crate::improver::builtin_root);
        match replay_gateable(&self.store, replays.settings.route, &baseline, candidate) {
            Gateable::Same => {
                let decision = crate::gate::GateDecision::Inconclusive {
                    reasons: vec![
                        "the candidate gives a replayed session nothing its champion does not; no gate shot was spent"
                            .into(),
                    ],
                };
                return self
                    .conclude(scope, &proposal.id, candidate, champion.as_deref(), &decision, now_us)
                    .map(Planned::Decided);
            }
            Gateable::NotApplied(paths) => {
                return self
                    .reject_ungateable(scope, &proposal.id, candidate, champion.as_deref(), &paths, now_us)
                    .map(Planned::Decided);
            }
            Gateable::Differs { .. } | Gateable::Unknown => {}
        }
        if crate::gate::queries_left(&self.store, scope, now_us) == 0 {
            return Ok(Planned::Wait("the scope used its gate queries in this epoch".into()));
        }
        let settings = &replays.settings;
        let need = min_cases(scope) as usize;
        let mut cases = self.replay_cases(scope, "gate", settings.max_cases)?;
        if cases.len() < need {
            return Ok(Planned::Wait(format!(
                "{} gate cases can be replayed, {need} needed",
                cases.len()
            )));
        }
        // On a custody key the controller pays every replay as metered spend: the run must fit what the window's
        // metered allowance has left, whatever subscription the provider also has. On a worker's login the
        // subscription pays and the controller's caps bound the sessions: no dollar is planned.
        if settings.cost_basis().metered() {
            let left = match self.metered_left(now_us) {
                Ok(left) => left,
                Err(why) => return Ok(Planned::Wait(why)),
            };
            let fits = (left / settings.cost_of(2)).floor().max(0.0) as usize;
            if fits < need {
                return Ok(Planned::Wait(format!(
                    "a gate run of {need} cases may spend ${:.2} on the metered replay key, more than the ${left:.2} \
                     metered_eval_usd leaves in this window",
                    settings.cost_of(2 * need),
                )));
            }
            cases.truncate(fits);
        }
        let tree = crate::improver::layer_tree(&self.store, candidate);
        if tree.is_empty() {
            let decision = crate::gate::GateDecision::Inconclusive {
                reasons: vec!["the eval store does not hold the candidate's files".into()],
            };
            return self
                .conclude(scope, &proposal.id, candidate, champion.as_deref(), &decision, now_us)
                .map(Planned::Decided);
        }
        if let Err(e) = kits.put_kit(scope, candidate, &tree) {
            return Ok(Planned::Wait(format!(
                "the controller does not hold the candidate: {e}"
            )));
        }
        let champion_kit = champion.clone().unwrap_or_else(crate::improver::builtin_root);
        let mut jobs = Vec::new();
        for (case_id, card_id, stratum) in cases {
            for (arm, kit) in [("champion", champion_kit.as_str()), ("candidate", candidate)] {
                jobs.push(ReplayJob {
                    case_id: case_id.clone(),
                    card_id: card_id.clone(),
                    stratum: stratum.clone(),
                    arm: arm.into(),
                    kit: kit.into(),
                    ..ReplayJob::default()
                });
            }
        }
        Ok(Planned::Run(ReplayRun {
            proposal: Some(proposal.id.clone()),
            candidate: Some(candidate.to_string()),
            champion,
            kit: None,
            planned_at_us: now_us,
            jobs,
        }))
    }

    /// The incident regression set (G4) re-decided on `candidate`'s kit: the candidate's layer over the builtin kit,
    /// whose `recovery.toml` the set's kit cases run on (`crate::decision::recovery::replay_incidents`). `None` when
    /// G4 cannot be evaluated: the store does not hold the candidate's files, or the set the build carries does not
    /// parse.
    fn incidents(&self, candidate: &str) -> Option<crate::decision::recovery::IncidentReport> {
        let set = crate::decision::recovery::IncidentSet::builtin().ok()?;
        let kit = merged_kit(&self.store, candidate)?;
        let recovery = kit
            .tree
            .get(kordlet_domain::recovery::ladders::KIT_FILE)
            .and_then(|f| f.as_str());
        Some(crate::decision::recovery::replay_incidents(&set, recovery))
    }

    /// The gate's input for `candidate` against `champion` on cases of `strata`, with what the incident set came to on
    /// the candidate (`None`: G4 could not be evaluated, so it cannot fail here; a pass then records
    /// [`G4_NOT_EVALUATED`] and is offered to the canary only under the owner's waiver).
    fn gate_input(
        &self,
        scope: &str,
        candidate: &str,
        champion: Option<&str>,
        strata: BTreeMap<String, String>,
        incidents: Option<&crate::decision::recovery::IncidentReport>,
        planned_at_us: i64,
    ) -> crate::gate::GateInput {
        crate::gate::GateInput {
            min_cases: min_cases(scope) as usize,
            strata,
            incidents_passed: incidents.is_none_or(|r| r.passed()),
            context: (
                always_on_chars(&self.store, champion),
                always_on_chars(&self.store, Some(candidate)),
            ),
            evaluated: BTreeSet::new(),
            variant: candidate.to_string(),
            seed: crate::improver::seed_for(scope, planned_at_us),
        }
    }

    /// The scope's admitted replay cases of `split` whose hidden material the role holds, by case id (the
    /// pre-registered order), at most `max`: `(case, card, stratum)`.
    fn replay_cases(&self, scope: &str, split: &str, max: usize) -> Result<Vec<(String, String, String)>, String> {
        let mut rows = self.store.cases(scope, &[split]).map_err(|e| e.to_string())?;
        rows.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(rows
            .into_iter()
            .filter(|c| c.split == split && c.kind == CaseKind::ReplayImplement.as_str() && c.state == "admitted")
            .filter_map(|c| {
                let (case, _) = self.case_material(split, &c.id)?;
                let stratum = case
                    .get("stratum")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                Some((c.id, c.card, stratum))
            })
            .take(max)
            .collect())
    }

    fn hidden_path(&self, split: &str, id: &str) -> Option<PathBuf> {
        let (gate, sealed) = self.store.hidden()?;
        Some(if split == "gate" { gate } else { sealed }.join(format!("{id}.json")))
    }

    fn read_hidden(&self, split: &str, id: &str) -> Option<Value> {
        serde_json::from_slice(&std::fs::read(self.hidden_path(split, id)?).ok()?).ok()
    }

    /// A hidden case's replay material and its oracle bundle.
    fn case_material(&self, split: &str, case_id: &str) -> Option<(Value, Value)> {
        let case = self.read_hidden(split, &case_material_id(case_id))?;
        let bundle = self.read_hidden(split, case_id)?;
        Some((case, bundle))
    }

    fn load_run(&self, split: &str, scope: &str) -> Option<ReplayRun> {
        let run: ReplayRun = serde_json::from_value(self.read_hidden(split, &hidden_name("run", scope))?).ok()?;
        (!run.jobs.is_empty()).then_some(run)
    }

    fn save_run(&self, split: &str, scope: &str, run: &ReplayRun) -> Result<(), String> {
        let value = serde_json::to_value(run).map_err(|e| e.to_string())?;
        match self.store.hide_oracle(split, &hidden_name("run", scope), &value) {
            Ok(true) => Ok(()),
            Ok(false) => Err("this host holds no hidden material".into()),
            Err(e) => Err(e.to_string()),
        }
    }

    /// The kits of `scope`'s lineage whose sealed scoring scored nothing, with when ([`SEALED_TRIED_FACT`]); the
    /// one-kit form of earlier releases (`{kit, at_us}`) is read too.
    fn sealed_tried(&self, scope: &str) -> BTreeMap<String, i64> {
        let Some(v) = self
            .store
            .meta(&format!("{SEALED_TRIED_FACT}{scope}"))
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        else {
            return BTreeMap::new();
        };
        if let (Some(kit), Some(at)) = (
            v.get("kit").and_then(Value::as_str),
            v.get("at_us").and_then(Value::as_i64),
        ) {
            return [(kit.to_string(), at)].into();
        }
        v.as_object()
            .map(|o| o.iter().filter_map(|(k, t)| Some((k.clone(), t.as_i64()?))).collect())
            .unwrap_or_default()
    }

    /// Remembers that `kit`'s sealed scoring scored nothing at `now_us`, beside the other kits still waiting out
    /// their [`SEALED_RETRY_US`].
    fn record_sealed_tried(&self, scope: &str, kit: &str, now_us: i64) -> Result<(), String> {
        let mut tried = self.sealed_tried(scope);
        tried.retain(|_, t| now_us.saturating_sub(*t) < SEALED_RETRY_US);
        tried.insert(kit.to_string(), now_us);
        self.store
            .record_fact(&format!("{SEALED_TRIED_FACT}{scope}"), &json!(tried).to_string())
            .map_err(|e| e.to_string())
    }

    /// What the window's metered allowance has left for replays (`metered_eval_usd` less everything settled and
    /// reserved); `Err` says why nothing may be queued.
    fn metered_left(&self, now_us: i64) -> Result<f64, String> {
        if self.metered_eval_usd <= 0.0 {
            return Err("metered_eval_usd is 0: replays are paid from a metered custody key, so none is queued".into());
        }
        let left = self.metered_ledger()?.remaining(self.metered_eval_usd, now_us);
        if left <= 0.0 {
            return Err(crate::ledger::METERED_SPENT.into());
        }
        Ok(left)
    }

    /// Queues the run's replays not queued yet (from the cache where it holds every replicate) and reads back the
    /// ones queued. Every replay is paid from a metered custody key: it reserves its worst case
    /// ([`ReplaySettings::cost_of`] one job) in the metered ledger ([`METERED_LEDGER_FACT`]) before it is queued, and
    /// nothing is queued that does not fit what `metered_eval_usd` leaves in the window. A finished replay settles at
    /// what its custody sessions settled, or at its whole reservation when that is not known. Each replay is queued
    /// under its idempotency key ([`replay_idem_key`]) and the run is saved after each one queued, so a lost answer or
    /// a restart never queues it twice. Nothing new is queued while the controller is busy; past
    /// [`REPLAY_RUN_MAX_US`] a replay not queued or not finished is done with no record (unscored).
    fn advance(
        &self,
        mut run: ReplayRun,
        split: &str,
        scope: &str,
        kits: &mut dyn crate::kit_channel::KitChannel,
        replays: &mut Replays,
        now_us: i64,
    ) -> ReplayRun {
        let expired = now_us.saturating_sub(run.planned_at_us) > REPLAY_RUN_MAX_US;
        let replicates = replays.settings.replicates;
        let worst = replays.settings.cost_of(1);
        // A replay on a worker's login is subscription use: the metered ledger is neither read nor written for it.
        let metered = replays.settings.cost_basis().metered();
        let mut ledger = if metered {
            self.metered_ledger()
        } else {
            Err("a replay on a worker's login is not metered".to_string())
        };
        let mut blocked =
            if metered && self.metered_eval_usd <= 0.0 && run.jobs.iter().any(|j| !j.done && j.job_id.is_none()) {
                self.metered_left(now_us).err()
            } else {
                None
            };
        // A replay that is over settles its reservation: at its settled cost, or whole when that is unknown (a replay
        // that may still run, or one a lost answer may have queued, is never free). A key never reserved settles
        // nothing.
        let settle = |ledger: &mut Result<crate::ledger::MeteredLedger, String>, key: &str, actual: Option<f64>| {
            if let Ok(l) = ledger.as_mut()
                && l.reserved.contains_key(key)
            {
                l.settle(key, actual, now_us);
                let _ = self.save_metered(l);
            }
        };
        for i in 0..run.jobs.len() {
            if run.jobs[i].done {
                continue;
            }
            let key = replay_idem_key(split, scope, &run, &run.jobs[i]);
            let planned_at_us = run.planned_at_us;
            let material = self.case_material(split, &run.jobs[i].case_id);
            // The replays this run has queued and not seen finish: on the login, at most `max_in_flight` at once.
            let in_flight = run.jobs.iter().filter(|j| j.job_id.is_some() && !j.done).count();
            let job = &mut run.jobs[i];
            let Some(id) = job.job_id.clone() else {
                if expired {
                    job.done = true;
                    job.note = Some("it was not queued before the run's deadline".into());
                    settle(&mut ledger, &key, None);
                    continue;
                }
                let Some((case, bundle)) = material else {
                    job.done = true;
                    job.note = Some("its hidden material is gone".into());
                    settle(&mut ledger, &key, None);
                    continue;
                };
                let hits: Vec<Value> = (0..replicates)
                    .filter_map(|r| {
                        let key = replicate_key(&replays.settings, &case, &job.kit, r, planned_at_us);
                        replays
                            .cache
                            .get_or_run(&key, || Err(("not cached".into(), 0.0)))
                            .ok()
                            .map(|(v, _)| v)
                    })
                    .collect();
                if hits.len() == replicates as usize {
                    job.records = hits;
                    job.done = true;
                    job.cached = true;
                    settle(&mut ledger, &key, None);
                    continue;
                }
                // A replay that holds its reservation already (an earlier answer was lost) is asked for again even
                // while new ones wait: the controller answers the step it queued, and nothing new is spent.
                let reserved = ledger.as_ref().is_ok_and(|l| l.reserved.contains_key(&key));
                if blocked.is_some() && !reserved {
                    continue;
                }
                // On the login the next replay is queued only when one finishes: the login runs a session or two at a
                // time, and a replay queued behind many others would wait out its deadline with its caps spent.
                if !metered && in_flight >= replays.settings.max_in_flight {
                    continue;
                }
                let project = case
                    .get("project")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let oracle = match replays.material.oracle(&project, &bundle) {
                    Ok(o) => o,
                    Err(e) => {
                        job.done = true;
                        job.note = Some(format!("its oracle cannot be read: {e}"));
                        settle(&mut ledger, &key, None);
                        continue;
                    }
                };
                if metered {
                    match ledger.as_mut() {
                        Err(e) => {
                            blocked = Some(e.clone());
                            continue;
                        }
                        Ok(l) => match l.reserve(&key, worst, self.metered_eval_usd, now_us) {
                            Err(why) => {
                                blocked = Some(why.into());
                                continue;
                            }
                            Ok(true) => {
                                if let Err(e) = self.save_metered(l) {
                                    l.release(&key);
                                    blocked = Some(e);
                                    continue;
                                }
                            }
                            Ok(false) => {}
                        },
                    }
                }
                let s = &replays.settings;
                let mut controller_case = case.clone();
                if let Some(o) = controller_case.as_object_mut() {
                    o.remove("project");
                    o.remove("stratum");
                }
                let request = if metered {
                    json!({"project": project, "case": controller_case, "oracle": oracle,
                        "kit_hash": job.kit, "kit_scope": scope, "replicates": replicates,
                        "model": {"wire": s.wire, "model": s.model, "max_tokens": s.max_tokens,
                            "turn_timeout_s": s.turn_timeout_s},
                        "terms": {"provider": s.provider, "models": [s.model], "spend_cap_usd": worst},
                        "idempotency_key": key})
                } else {
                    // On a worker's login: the same pinned model and effort for both arms, no lease terms.
                    json!({"project": project, "case": controller_case, "oracle": oracle,
                        "kit_hash": job.kit, "kit_scope": scope, "replicates": replicates,
                        "route": kordlet_types::model_call::LOGIN_REPLAY_ROUTE,
                        "model": {"harness": "codex", "model": s.model, "effort": s.effort},
                        "idempotency_key": key})
                };
                match kits.queue_replay(&request) {
                    Ok(id) => {
                        job.job_id = Some(id);
                        // Saved at once: a crash before the pass ends must not lose the step the replay runs as.
                        let _ = self.save_run(split, scope, &run);
                    }
                    Err(e) => {
                        // The controller answered and queued nothing: the reservation goes. A call that lost its
                        // answer keeps it; the replay is asked for again under its key.
                        if controller_refused(&e)
                            && let Ok(l) = ledger.as_mut()
                        {
                            l.release(&key);
                            let _ = self.save_metered(l);
                        }
                        if retry_later(&e) {
                            blocked = Some(e);
                        } else {
                            job.done = true;
                            job.note = Some(format!("the controller refused the replay: {e}"));
                        }
                    }
                }
                continue;
            };
            match kits.replay_result(&id) {
                Ok(answer) if answer.done() => {
                    job.done = true;
                    if answer.records.is_empty() {
                        job.note = Some(format!("the replay ended {} with no record", answer.status));
                    }
                    job.records = answer.records;
                    if let Some((case, _)) = &material {
                        cache_records(replays, case, job, planned_at_us);
                    }
                    settle(&mut ledger, &key, answer.settled_usd);
                }
                Err(e) if e.contains("no replay step") => {
                    job.done = true;
                    job.note = Some(e);
                    settle(&mut ledger, &key, None);
                }
                _ if expired => {
                    job.done = true;
                    job.note = Some("it did not finish before the run's deadline".into());
                    settle(&mut ledger, &key, None);
                }
                _ => {}
            }
        }
        run
    }

    /// Decides a finished gate run: the records held to the case budget and the ledger identity, then the gate.
    fn finish_gate(
        &self,
        scope: &str,
        run: &ReplayRun,
        settings: &ReplaySettings,
        now_us: i64,
    ) -> Result<Value, String> {
        let candidate = run.candidate.clone().unwrap_or_default();
        let proposal = run.proposal.clone().unwrap_or_default();
        let budget = settings.case_budget();
        // Every planned replicate is a label; each produced one must be planned and produced at most once (one
        // that was never produced is a missing replicate, which the gate counts as unscored for the candidate).
        let mut planned = crate::ledger::Ledger::default();
        for job in &run.jobs {
            for r in 0..settings.replicates {
                planned.plan(&label(job, r));
            }
        }
        let mut once = crate::ledger::Ledger::default();
        let mut produced = Vec::new();
        let (mut champion, mut challenger) = (Vec::new(), Vec::new());
        let mut strata = BTreeMap::new();
        let mut broken = None;
        for job in &run.jobs {
            strata.insert(job.case_id.clone(), job.stratum.clone());
            for r in &job.records {
                let record = run_record(job, r, &budget);
                let l = label(job, record.replicate);
                if let Err(e) = planned.produced(&l) {
                    broken.get_or_insert(e.to_string());
                }
                once.plan(&l);
                produced.push(l);
                if job.arm == "candidate" {
                    challenger.push(record);
                } else {
                    champion.push(record);
                }
            }
        }
        for l in &produced {
            if let Err(e) = once.produced(l) {
                broken.get_or_insert(e.to_string());
            }
        }
        if let Err(e) = once.close() {
            broken.get_or_insert(e.to_string());
        }
        // Both arms of a case must have run under one setting: the model, the reasoning effort and the harness version
        // their sessions recorded. A case whose arms differ makes the comparison invalid: inconclusive, no shot spent.
        // The case is not named: case ids stay in the hidden directories.
        if arms_differ(run).is_some() {
            broken.get_or_insert(
                "the arms of a case ran under different settings (model, effort or harness version)".to_string(),
            );
        }
        // An arm with no scored replicate (every replay expired, failed or ran past its budget) says nothing about the
        // candidate: inconclusive, and neither the variant's shot nor the scope's query is spent on it.
        let scored = |runs: &[crate::score::RunRecord]| runs.iter().any(|r| r.oracle_passed.is_some());
        let unscorable = [("champion", scored(&champion)), ("candidate", scored(&challenger))]
            .into_iter()
            .find(|(_, s)| !s)
            .map(|(arm, _)| arm);
        // A replicate produced twice means one run overwrote another: the run fails, and no shot is spent on it.
        let decision = match (broken, unscorable) {
            (Some(why), _) => crate::gate::GateDecision::Inconclusive {
                reasons: vec![format!("ledger: {why}")],
            },
            (None, Some(arm)) => crate::gate::GateDecision::Inconclusive {
                reasons: vec![format!(
                    "nothing was scorable: the {arm} arm has no scored replicate; no gate shot was spent"
                )],
            },
            (None, None) => {
                let incidents = self.incidents(&candidate);
                let input = self.gate_input(
                    scope,
                    &candidate,
                    run.champion.as_deref(),
                    strata,
                    incidents.as_ref(),
                    run.planned_at_us,
                );
                match crate::gate::decide(&self.store, scope, &champion, &challenger, &input, now_us)
                    .map_err(|e| e.to_string())?
                {
                    // A pass says what G4 came to: passed on the candidate's kit (offered as it is), or not evaluated
                    // (offered to the canary only under the owner's waiver, `Observer::offer_refused`).
                    crate::gate::GateDecision::Pass { mut reasons } => {
                        match &incidents {
                            Some(report) => reasons.push(report.summary()),
                            None => {
                                reasons.push(G4_NOT_EVALUATED.into());
                                if self.waive_g4 {
                                    reasons.push(G4_WAIVED.into());
                                }
                            }
                        }
                        crate::gate::GateDecision::Pass { reasons }
                    }
                    // A failed incident is named in plain words, whatever rule failed first.
                    crate::gate::GateDecision::Fail {
                        mut reasons,
                        quarantine,
                    } => {
                        if let Some(report) = incidents.as_ref().filter(|r| !r.passed()) {
                            reasons.extend(report.failed.iter().cloned());
                        }
                        crate::gate::GateDecision::Fail { reasons, quarantine }
                    }
                    other => other,
                }
            }
        };
        let mut note = self.conclude(scope, &proposal, &candidate, run.champion.as_deref(), &decision, now_us)?;
        note["cases"] = json!(cases_of(run));
        note["replays"] = json!(run.jobs.iter().filter(|j| !j.cached).count());
        note["cached"] = json!(run.jobs.iter().filter(|j| j.cached).count());
        note["unrecorded"] = json!(run.jobs.iter().filter(|j| j.records.is_empty()).count());
        self.save_run("gate", scope, &ReplayRun::default())?;
        Ok(note)
    }

    /// Records a gate decision on a proposal: the proposal store, the archive (a quarantining failure quarantines the
    /// variant's clade) and the loop fact the canary reads ([`record_gate_decision`]).
    fn conclude(
        &self,
        scope: &str,
        proposal: &str,
        candidate: &str,
        champion: Option<&str>,
        decision: &crate::gate::GateDecision,
        now_us: i64,
    ) -> Result<Value, String> {
        use crate::archive::{Archive, Outcome};
        use crate::gate::GateDecision;
        let (verdict, reasons, outcome) = match decision {
            GateDecision::Pass { reasons } => ("pass", reasons, Outcome::Pass),
            GateDecision::Fail { reasons, .. } => ("fail", reasons, Outcome::Fail),
            GateDecision::Inconclusive { reasons } => ("inconclusive", reasons, Outcome::Inconclusive),
        };
        self.store
            .record_decision(&format!("dec-{proposal}-{now_us}"), proposal, verdict, reasons, now_us)
            .map_err(|e| e.to_string())?;
        let mut archive = Archive::load(&self.store, scope);
        archive.record(candidate, outcome);
        if matches!(decision, GateDecision::Fail { quarantine: true, .. }) {
            archive.quarantine(candidate);
        }
        archive.save(&self.store, scope)?;
        record_gate_decision(&self.store, scope, candidate, decision, champion, now_us)?;
        Ok(json!({"proposal": proposal, "candidate": candidate, "verdict": verdict, "reasons": reasons}))
    }

    /// Rejects a proposal no candidate replay can gate ([`Gateable::NotApplied`]): its status becomes `rejected` with
    /// the files the replay cannot apply, its loop fact says so (so the canary never offers it), and no shot or query
    /// is spent. The archive is not told: nothing was measured.
    fn reject_ungateable(
        &self,
        scope: &str,
        proposal: &str,
        candidate: &str,
        champion: Option<&str>,
        paths: &[String],
        now_us: i64,
    ) -> Result<Value, String> {
        let shown: Vec<&str> = paths.iter().take(8).map(String::as_str).collect();
        let reasons = vec![format!(
            "not gateable: a replayed implementation session is not given what the candidate changes ({})",
            shown.join(", ")
        )];
        self.store
            .record_decision(
                &format!("dec-{proposal}-{now_us}"),
                proposal,
                "rejected",
                &reasons,
                now_us,
            )
            .map_err(|e| e.to_string())?;
        let decision = crate::gate::GateDecision::Inconclusive {
            reasons: reasons.clone(),
        };
        record_gate_decision(&self.store, scope, candidate, &decision, champion, now_us)?;
        Ok(json!({"proposal": proposal, "candidate": candidate, "verdict": "rejected", "reasons": reasons}))
    }

    /// In `auto` with nothing to gate: the newest kit of the champion lineage without a sealed score is scored on
    /// the scope's sealed cases, so the monthly audit has scores to compare.
    fn sealed_scope(
        &mut self,
        scope: &str,
        mode: Mode,
        kits: &mut dyn crate::kit_channel::KitChannel,
        replays: &mut Replays,
        now_us: i64,
    ) -> Result<Value, String> {
        if mode != Mode::Auto {
            return Ok(json!({"idle": "no proposal waits for the gate"}));
        }
        let run = match self.load_run("sealed", scope) {
            Some(run) => run,
            None => match self.plan_sealed(scope, kits, replays, now_us)? {
                Planned::Run(run) => run,
                Planned::Wait(why) => return Ok(json!({"idle": why})),
                Planned::Decided(note) => return Ok(note),
            },
        };
        let run = self.advance(run, "sealed", scope, kits, replays, now_us);
        if !run.jobs.iter().all(|j| j.done) {
            self.save_run("sealed", scope, &run)?;
            return Ok(progress("sealed", &run));
        }
        let kit = run.kit.clone().unwrap_or_default();
        let budget = replays.settings.case_budget();
        let mut by_case: BTreeMap<&str, Vec<crate::score::RunRecord>> = BTreeMap::new();
        for job in &run.jobs {
            let records = by_case.entry(job.case_id.as_str()).or_default();
            records.extend(job.records.iter().map(|r| run_record(job, r, &budget)));
        }
        let scores: Vec<f64> = by_case
            .values()
            .filter_map(|rs| crate::score::case_success(&rs.iter().collect::<Vec<_>>()))
            .collect();
        let short = crate::rollback::short(&kit);
        let note = if scores.is_empty() {
            self.record_sealed_tried(scope, &kit, now_us)?;
            json!({"sealed": format!("kit {short} scored no sealed case; it is tried again later")})
        } else {
            let success = scores.iter().sum::<f64>() / scores.len() as f64;
            let score = json!({"kit": kit, "success": success, "cases": scores.len(), "at_us": now_us});
            let written = self
                .store
                .hide_oracle("sealed", &hidden_name("score", &kit), &score)
                .map_err(|e| e.to_string())?;
            if !written {
                return Err("this host holds no hidden material".into());
            }
            json!({"sealed": format!("kit {short} is scored on {} sealed cases", scores.len())})
        };
        self.save_run("sealed", scope, &ReplayRun::default())?;
        Ok(note)
    }

    fn plan_sealed(
        &self,
        scope: &str,
        kits: &mut dyn crate::kit_channel::KitChannel,
        replays: &Replays,
        now_us: i64,
    ) -> Result<Planned, String> {
        if let Err(e) = kits.refresh(scope) {
            return Ok(Planned::Wait(format!("the kit document cannot be read: {e}")));
        }
        let tried = self.sealed_tried(scope);
        let recently_tried = |kit: &str| {
            tried
                .get(kit)
                .is_some_and(|t| now_us.saturating_sub(*t) < SEALED_RETRY_US)
        };
        let lineage = crate::kit_channel::lineage_of(kits.doc(scope).as_ref());
        let Some(kit) = lineage
            .iter()
            .rev()
            .map(|a| a.kit.clone())
            .find(|k| sealed_score(&self.store, k).is_none() && !recently_tried(k))
        else {
            return Ok(Planned::Wait(
                "every kit of the champion lineage has a sealed score".into(),
            ));
        };
        let settings = &replays.settings;
        let mut cases = self.replay_cases(scope, "sealed", settings.max_cases)?;
        if cases.is_empty() {
            return Ok(Planned::Wait("no sealed case can be replayed".into()));
        }
        // On a worker's login no dollar is planned: the controller's caps bound the sessions.
        if settings.cost_basis().metered() {
            let left = match self.metered_left(now_us) {
                Ok(left) => left,
                Err(why) => return Ok(Planned::Wait(why)),
            };
            cases.truncate((left / settings.cost_of(1)).floor().max(0.0) as usize);
            if cases.is_empty() {
                return Ok(Planned::Wait(format!(
                    "a sealed replay may spend ${:.2} on the metered replay key, more than the ${left:.2} \
                     metered_eval_usd leaves in this window",
                    settings.cost_of(1)
                )));
            }
        }
        let jobs = cases
            .into_iter()
            .map(|(case_id, card_id, stratum)| ReplayJob {
                case_id,
                card_id,
                stratum,
                arm: "sealed".into(),
                kit: kit.clone(),
                ..ReplayJob::default()
            })
            .collect();
        Ok(Planned::Run(ReplayRun {
            kit: Some(kit),
            planned_at_us: now_us,
            jobs,
            ..ReplayRun::default()
        }))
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

/// Builds what reads a replay case's oracle material, from the role's configuration; `None` queues no replay.
pub type MaterialFactory<'a> = &'a dyn Fn(&EvalConfig) -> Result<Option<Box<dyn ReplayMaterial>>, String>;

/// Runs the eval role with a grant issued by the binary; `lane` builds the verifier lane (the binary wires the
/// worker's, which this crate cannot depend on). No replay is queued.
pub fn run_with_lane(grant: LiveGrant, config: &Path, lane: LaneFactory<'_>) -> ExitCode {
    run_with(grant, config, lane, &|_| Ok(None))
}

/// Where the replay lane caches replicates: `replay-cache` in the hidden gate directory (`<eval_dir>/gate/`), never
/// beside `eval.db`, since a cached replicate is a result on a hidden case. `None` on a host without hidden material.
pub fn replay_cache_dir(store: &EvalStore) -> Option<PathBuf> {
    store.hidden().map(|(gate, _)| gate.join("replay-cache"))
}

/// Runs the eval role with a grant issued by the binary: `lane` builds the verifier lane and `material` what reads
/// replay cases' oracles from the projects' mirrors. With a `[replay]` section, a kit channel and the material, the
/// gate pass queues candidate replays ([`Observer::gate_pass`]), caching replicates in [`replay_cache_dir`].
pub fn run_with(grant: LiveGrant, config: &Path, lane: LaneFactory<'_>, material: MaterialFactory<'_>) -> ExitCode {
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
    let mut observer = Observer::new(store, parsed.custody)
        .with_metered_eval_usd(parsed.metered_eval_usd)
        .with_g4_waiver(parsed.waive_g4);
    if let Some(run_dir) = parsed.controller_run_dir.as_deref() {
        observer = observer.with_kit_channel(Box::new(crate::kit_channel::ControllerKits::new(run_dir)));
        if let Some(project) = parsed.source_card_project.as_deref() {
            observer = observer.with_source_cards(run_dir, project);
        }
    }
    if parsed.improver_login
        && let Some(run_dir) = parsed.controller_run_dir.as_deref()
    {
        let channel = Arc::new(crate::model_calls::ControllerModelCalls::new(run_dir));
        observer = observer.with_workspace_improver(
            Arc::new(crate::model_calls::WorkspaceImprover::new(channel)),
            parsed.model_call_wait,
        );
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
        Ok(Some(l)) => observer = observer.with_oracle_lane(l).with_oracle_sources(&parsed.oracles),
        Ok(None) => {}
        Err(e) => {
            eprintln!("kordlet eval: the verifier lane cannot start: {e}");
            return ExitCode::FAILURE;
        }
    }
    if let Some(settings) = parsed.replay.clone() {
        match material(&parsed) {
            Ok(Some(m)) => {
                // The cache holds each replicate's result on a hidden case: it lives in the hidden gate directory
                // (`replay_cache_dir`). A host without hidden material gates nothing, so it keeps no cache on disk.
                observer = observer.with_replays(settings, m);
                if let Some(dir) = replay_cache_dir(observer.store()) {
                    match crate::cache::EvalCache::at(&dir) {
                        Ok(cache) => observer = observer.with_replay_cache(cache),
                        Err(e) => {
                            eprintln!("kordlet eval: the replay cache cannot be made ({:?})", e.kind());
                            return ExitCode::FAILURE;
                        }
                    }
                }
            }
            Ok(None) => eprintln!("kordlet eval: [replay] is set but no oracle source can read a replay's oracle"),
            Err(e) => {
                eprintln!("kordlet eval: the replay material cannot start: {e}");
                return ExitCode::FAILURE;
            }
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

    // A weakness no kit can address is filed as a source card only in `shadow` or `auto`, once per pass call, on the
    // configured project; `observe` and `off` file nothing, and a kit-addressable weakness is never filed.
    #[test]
    fn source_cards_are_filed_only_in_shadow_or_auto() {
        let tmp = tempfile::tempdir().unwrap();
        let run = tempfile::tempdir().unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let endpoint = kordlet_net::ipc::Endpoint::in_dir(run.path(), crate::kit_channel::ENDPOINT_NAME);
        let listener = kordlet_net::ipc::bind(&endpoint).unwrap();
        let stopper = listener.stopper();
        let seen = calls.clone();
        std::thread::spawn(move || {
            kordlet_net::ipc::serve(
                listener,
                kordlet_net::ipc::PeerRule::same_user(),
                move |_: &kordlet_proc::PeerCred, req: Value| {
                    seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    assert_eq!(req["op"], "file-source-card");
                    assert_eq!(req["card"]["project"], "kordlet");
                    serde_json::json!({"ok": true, "card_id": "card-1", "filed": true})
                },
            )
        });
        let o = Observer::new(auto_store(&tmp.path().join("eval"), "global"), Custody::Isolated)
            .with_source_cards(run.path(), "kordlet");
        let row = |key: &str, source_card: bool| WeaknessRow {
            key: key.into(),
            count: 3,
            cost: 9.0,
            score: 9.0,
            source_card,
        };
        let rows = [row("failure:code.panic", true), row("failure:prompt.vague", false)];
        assert!(o.file_source_cards(Mode::Observe, &rows).is_empty());
        assert!(o.file_source_cards(Mode::Off, &rows).is_empty());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(o.file_source_cards(Mode::Shadow, &rows), ["failure:code.panic"]);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        // A key the controller answered is remembered: the next observation does not ask again.
        assert!(o.file_source_cards(Mode::Auto, &rows).is_empty());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let unconfigured = Observer::new(auto_store(&tmp.path().join("eval2"), "global"), Custody::Isolated);
        assert!(unconfigured.file_source_cards(Mode::Auto, &rows).is_empty());
        assert!(parse_config("eval_dir = \"/x\"\nsource_card_project = \"bad project\"\n").is_err());
        let c = parse_config("eval_dir = \"/x\"\nsource_card_project = \"kordlet\"\n").unwrap();
        assert_eq!(c.source_card_project.as_deref(), Some("kordlet"));
        assert!(!c.waive_g4, "G4 is waived only by the owner");
        assert!(parse_config("eval_dir = \"/x\"\nwaive_g4 = true\n").unwrap().waive_g4);
        stopper.stop();
    }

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
            // The implementation prompt: what a replayed session is given, so the candidate can be gated.
            (
                "prompts/code-change/implement.md".to_string(),
                format!("{{{{task}}}}\n\n{rubric}\n"),
            ),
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
            reasons: vec!["G2a".into(), G4_NOT_EVALUATED.into()],
        };
        // A pass on which G4 was not evaluated: without the owner's G4 waiver it is dropped, nothing put or promoted.
        let unwaived = stored_candidate(o.store(), "Name the failing test.");
        assert!(record_gate_decision(o.store(), scope, &unwaived, &pass, None, now).unwrap());
        o.pass(&mut rows, now + 1).unwrap();
        assert_eq!(kits.lock().unwrap().pointer(scope).champion, None);
        assert!(
            kordlet_kit::store::KitStore::new(cas.clone())
                .get(&unwaived)
                .unwrap()
                .is_none()
        );
        let gate: Value = serde_json::from_str(&o.store().meta(&format!("{GATE_FACT}{scope}")).unwrap()).unwrap();
        assert!(
            gate["outcome"].as_str().unwrap().contains(G4_NOT_EVALUATED)
                && gate["outcome"].as_str().unwrap().contains("waive_g4"),
            "{gate}"
        );

        let mut o = o.with_g4_waiver(true);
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

    // Runs, steps and projects carry the ids Kordlet mints (`run-` and `job-` with 32 lower hex characters, `repo-`
    // with a slug and 8). The view's masking once took those for credentials, so every run folded into one
    // `[redacted]` run of no project and the corpus held one card, in the global scope.
    #[test]
    fn runs_with_real_ids_are_folded_apart() {
        let tmp = tempfile::tempdir().unwrap();
        let store = EvalStore::open(tmp.path(), Custody::SharedUser, IsolationLevel::SandboxOnly).unwrap();
        let mut o = Observer::new(store, Custody::SharedUser);
        let now = 1_800_000_000_000_000;
        let closed = (now - 2 * DAY_US) as f64 / 1e6;
        let mut rows = Vec::new();
        for (i, hex) in ["0a1b2c3d4e5f60718293a4b5c6d7e8f9", "f9e8d7c6b5a4938271605f4e3d2c1b0a"]
            .iter()
            .enumerate()
        {
            let (run, step) = (format!("run-{hex}"), format!("job-{hex}"));
            let seq = 2 * i as i64;
            rows.push(fields(
                seq + 1,
                "run",
                &run,
                serde_json::json!({"project": "repo-owner-some-longer-app-0123abcd", "idea": format!("task {i}"), "status": "completed",
                    "created_at": closed - 3_600.0, "completed_at": closed}),
                None,
            ));
            rows.push(fields(
                seq + 2,
                "step",
                &step,
                serde_json::json!({"run_id": run, "stage": "implement", "status": "succeeded",
                    "result": {"ok": true, "data": {"git": {"base_commit": "c".repeat(40), "head": format!("{i}").repeat(40),
                        "changed_files": ["src/a.rs", format!("tests/a{i}_test.rs")]}}}}),
                None,
            ));
        }
        o.pass(&mut Rows(rows), now).unwrap();
        assert_eq!(o.folded.steps.len(), 2, "the steps are folded apart too");
        for (i, hex) in ["0a1b2c3d4e5f60718293a4b5c6d7e8f9", "f9e8d7c6b5a4938271605f4e3d2c1b0a"]
            .iter()
            .enumerate()
        {
            let card = o.folded.record(&format!("run-{hex}")).expect("a finished card");
            assert_eq!(
                card.accepted.known().cloned(),
                Some(format!("{i}").repeat(40)),
                "each card keeps its own step"
            );
        }
        let cases = o
            .store()
            .cases("project:repo-owner-some-longer-app-0123abcd", crate::store::ALL_SPLITS)
            .unwrap();
        let cards: BTreeSet<&str> = cases
            .iter()
            .filter(|c| c.kind == "replay.implement")
            .map(|c| c.card.as_str())
            .collect();
        assert_eq!(
            cards,
            BTreeSet::from([
                "run-0a1b2c3d4e5f60718293a4b5c6d7e8f9",
                "run-f9e8d7c6b5a4938271605f4e3d2c1b0a"
            ]),
            "{cases:?}"
        );
    }

    // No worker records an implement step's changed files, so the role reads what the accepted commit changed from
    // the lane's mirror: its test files become the oracle, and its added lines feed the leak scan.
    #[test]
    fn a_card_with_no_recorded_files_takes_its_change_from_the_mirror() {
        use crate::corpus::admit::CheckResult;
        use crate::replay::runner::{AcceptedChange, OracleRequest};
        struct ChangeLane {
            mirror_has: Arc<std::sync::atomic::AtomicBool>,
        }
        impl OracleLane for ChangeLane {
            fn measure(&mut self, r: &OracleRequest) -> Result<Vec<CheckResult>, String> {
                assert_eq!(
                    r.test_files,
                    ["tests/a_test.rs"],
                    "the mirror's test files are the oracle"
                );
                Ok(vec![CheckResult {
                    name: "unit".into(),
                    fail_to_pass: true,
                    accepted_runs: [true; 3],
                    base_passed: false,
                }])
            }
            fn accepted_change(
                &mut self,
                project: &str,
                base: &str,
                accepted: &str,
            ) -> Result<Option<AcceptedChange>, String> {
                assert_eq!((project, base.len(), accepted.len()), ("demo", 40, 40));
                if !self.mirror_has.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err("the mirror does not hold the commits".into());
                }
                Ok(Some(AcceptedChange {
                    files: vec!["src/a.rs".into(), "tests/a_test.rs".into()],
                    added: vec!["    let answer = compute_the_answer(42);".into()],
                }))
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let store = EvalStore::open(tmp.path(), Custody::SharedUser, IsolationLevel::SandboxOnly).unwrap();
        let mirror_has = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let lane = ChangeLane {
            mirror_has: mirror_has.clone(),
        };
        let mut o = Observer::new(store, Custody::SharedUser).with_oracle_lane(Box::new(lane));
        let now = 1_800_000_000_000_000;
        let closed = (now - 2 * DAY_US) as f64 / 1e6;
        let mut rows = Vec::new();
        for (i, idea) in [
            "Make the answer right.",
            "Write let answer = compute_the_answer(42); in a.rs.",
        ]
        .iter()
        .enumerate()
        {
            let (run, seq) = (format!("r{i}"), 2 * i as i64);
            rows.push(fields(
                seq + 1,
                "run",
                &run,
                serde_json::json!({"project": "demo", "idea": idea, "status": "completed",
                    "created_at": closed - 3_600.0, "completed_at": closed}),
                None,
            ));
            rows.push(fields(
                seq + 2,
                "step",
                &format!("s{i}"),
                serde_json::json!({"run_id": run, "stage": "implement", "status": "succeeded", "started_at": closed - 1_800.0,
                    "result": {"ok": true, "data": {"git": {"base_commit": "c".repeat(40), "head": "d".repeat(40)}}}}),
                None,
            ));
        }
        let mut rows = Rows(rows);
        // The mirror has not fetched the commits yet: the cards wait, held, with no attempt counted.
        o.pass(&mut rows, now).unwrap();
        let waiting = o.store().cases("project:demo", crate::store::ALL_SPLITS).unwrap();
        assert!(
            waiting.iter().filter(|c| c.kind == "replay.implement").all(|c| c
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("cannot read the accepted change"))),
            "{waiting:?}"
        );
        assert!(o.cards.contains_key("r0") && o.unscored.is_empty());
        // A mirror that never gets them: past the wait, the card is unscored and no longer held.
        let gone = tempfile::tempdir().unwrap();
        let store = EvalStore::open(gone.path(), Custody::SharedUser, IsolationLevel::SandboxOnly).unwrap();
        let never = ChangeLane {
            mirror_has: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        let mut g = Observer::new(store, Custody::SharedUser).with_oracle_lane(Box::new(never));
        g.pass(&mut rows, now).unwrap();
        g.pass(&mut rows, now + CHANGE_WAIT_US).unwrap();
        assert!(g.waiting.is_empty() && g.change_waits.is_empty());
        assert_eq!(g.unscored.get("r0").map(|(n, _)| *n), Some(MAX_ORACLE_ATTEMPTS));
        // Once it has, the next pass reads the change and measures, and nothing is held any more.
        mirror_has.store(true, std::sync::atomic::Ordering::SeqCst);
        o.pass(&mut rows, now + 1).unwrap();
        assert!(o.waiting.is_empty() && o.change_waits.is_empty(), "{:?}", o.waiting);
        let cases = o.store().cases("project:demo", crate::store::ALL_SPLITS).unwrap();
        let replay = |card: &str| {
            cases
                .iter()
                .find(|c| c.card == card && c.kind == "replay.implement")
                .map(|c| (c.state.clone(), c.reason.clone()))
        };
        assert_eq!(replay("r0"), Some(("admitted".to_string(), None)), "{cases:?}");
        assert_eq!(
            replay("r1"),
            Some((
                "refused".to_string(),
                Some("the task text contains the accepted diff".to_string())
            )),
            "{cases:?}"
        );
    }

    // What the lane measured is kept in `eval.db`: a restart reuses it rather than measuring every held card again
    // (each costs the lane minutes). The change read from the mirror is reused while the commits are the same, the
    // checks only under the oracle they were measured with; a retired card's kept measurements are emptied.
    #[test]
    fn what_the_lane_measured_survives_a_restart() {
        use crate::corpus::admit::CheckResult;
        use crate::replay::runner::{AcceptedChange, OracleRequest};
        #[derive(Default)]
        struct Calls {
            measured: std::sync::atomic::AtomicUsize,
            changes: std::sync::atomic::AtomicUsize,
        }
        struct CountingLane(Arc<Calls>);
        impl OracleLane for CountingLane {
            fn measure(&mut self, _: &OracleRequest) -> Result<Vec<CheckResult>, String> {
                self.0.measured.fetch_add(1, Ordering::SeqCst);
                Ok(vec![CheckResult {
                    name: "unit".into(),
                    fail_to_pass: true,
                    accepted_runs: [true; 3],
                    base_passed: false,
                }])
            }
            fn accepted_change(&mut self, _: &str, _: &str, _: &str) -> Result<Option<AcceptedChange>, String> {
                self.0.changes.fetch_add(1, Ordering::SeqCst);
                Ok(Some(AcceptedChange {
                    files: vec!["src/a.rs".into(), "tests/a_test.rs".into()],
                    added: vec!["    let answer = compute_the_answer(42);".into()],
                }))
            }
        }
        let source = |argv: &str| OracleSource {
            project: "demo".into(),
            mirror: PathBuf::from("/nonexistent"),
            checks: vec![OracleCheckSpec {
                name: "unit".into(),
                argv: vec![argv.into()],
            }],
        };
        let now = 1_800_000_000_000_000;
        let card = |run: &str, seq: i64, closed_us: i64| {
            let closed = closed_us as f64 / 1e6;
            vec![
                fields(
                    seq + 1,
                    "run",
                    run,
                    serde_json::json!({"project": "demo", "idea": "Make the answer right.",
                    "status": "completed", "created_at": closed - 3_600.0, "completed_at": closed}),
                    None,
                ),
                fields(
                    seq + 2,
                    "step",
                    &format!("s-{run}"),
                    serde_json::json!({"run_id": run, "stage": "implement",
                    "status": "succeeded", "started_at": closed - 1_800.0, "result": {"ok": true, "data": {"git":
                    {"base_commit": "c".repeat(40), "head": "d".repeat(40)}}}}),
                    None,
                ),
            ]
        };
        // A card in its gate window (held for 28 days), and one long closed (final once measured).
        let mut rows = card("held", 0, now - 2 * DAY_US);
        rows.extend(card("old", 2, now - 60 * DAY_US));
        let tmp = tempfile::tempdir().unwrap();
        let observer = |calls: &Arc<Calls>, argv: &str| {
            let store = EvalStore::open(tmp.path(), Custody::SharedUser, IsolationLevel::SandboxOnly).unwrap();
            Observer::new(store, Custody::SharedUser)
                .with_oracle_lane(Box::new(CountingLane(calls.clone())))
                .with_oracle_sources(&[source(argv)])
        };
        let admitted = |o: &Observer| {
            o.store()
                .cases("project:demo", crate::store::ALL_SPLITS)
                .unwrap()
                .into_iter()
                .filter(|c| c.card == "held" && c.kind == "replay.implement")
                .map(|c| c.state)
                .collect::<Vec<_>>()
        };
        let first = Arc::new(Calls::default());
        let mut o = observer(&first, "check");
        o.pass(&mut Rows(rows.clone()), now).unwrap();
        assert!(o.cards.contains_key("held"), "the gate card stays held");
        assert_eq!(admitted(&o), ["admitted"]);
        assert_eq!(first.measured.load(Ordering::SeqCst), 2);
        assert!(o.store().is_retired("old"));
        assert_eq!(
            o.store().meta(&format!("{MEASURED_FACT}old")).as_deref(),
            Some(""),
            "emptied once retired"
        );
        drop(o);
        // A restart folds the journal again from the start: the held card is not measured again, nor its change read.
        let again = Arc::new(Calls::default());
        let mut o = observer(&again, "check");
        o.pass(&mut Rows(rows.clone()), now + 1).unwrap();
        assert_eq!(
            (
                again.measured.load(Ordering::SeqCst),
                again.changes.load(Ordering::SeqCst)
            ),
            (0, 0)
        );
        assert_eq!(admitted(&o), ["admitted"]);
        assert_eq!(o.cards["held"].0.changed_files, ["src/a.rs", "tests/a_test.rs"]);
        drop(o);
        // Under another oracle the checks are measured again; the change, read from the same commits, is not.
        let changed = Arc::new(Calls::default());
        let mut o = observer(&changed, "check --strict");
        o.pass(&mut Rows(rows.clone()), now + 2).unwrap();
        assert_eq!(
            (
                changed.measured.load(Ordering::SeqCst),
                changed.changes.load(Ordering::SeqCst)
            ),
            (1, 0)
        );
        assert_eq!(admitted(&o), ["admitted"]);
        // The card is reopened with a new head: what was measured for the old one is not carried to it, in memory
        // or after a restart; the new head's change and checks are measured and kept.
        let mut reopened = Rows(vec![fields(
            10,
            "step",
            "s-held",
            serde_json::json!({"result": {"ok": true,
            "data": {"git": {"base_commit": "c".repeat(40), "head": "e".repeat(40)}}}}),
            None,
        )]);
        o.cursor = 9;
        o.pass(&mut reopened, now + 3).unwrap();
        assert_eq!(
            (
                changed.measured.load(Ordering::SeqCst),
                changed.changes.load(Ordering::SeqCst)
            ),
            (2, 1)
        );
        let kept: Value = serde_json::from_str(&o.store().meta(&format!("{MEASURED_FACT}held")).unwrap()).unwrap();
        assert_eq!(kept["accepted"], "e".repeat(40));
        drop(o);
        let mut all = rows;
        all.extend(reopened.0);
        let restarted = Arc::new(Calls::default());
        let mut o = observer(&restarted, "check --strict");
        o.pass(&mut Rows(all), now + 4).unwrap();
        assert_eq!(
            (
                restarted.measured.load(Ordering::SeqCst),
                restarted.changes.load(Ordering::SeqCst)
            ),
            (0, 0),
            "the new head's measurements are reused"
        );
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

    // The role keeps a finished card's recovery choices and routed reviews per scope and records the decision-case
    // evaluators' answers as a loop fact, at most hourly: the unlogged recovery choice is excluded and counted, the
    // review is estimated with its logged propensities.
    #[test]
    fn the_role_records_the_decision_cases_per_scope_at_most_hourly() {
        let tmp = tempfile::tempdir().unwrap();
        let store = EvalStore::open(tmp.path(), Custody::SharedUser, IsolationLevel::SandboxOnly).unwrap();
        let mut o = Observer::new(store, Custody::SharedUser);
        let cand = |id: &str, provider: &str| {
            serde_json::json!({"id": id, "executor": id, "provider": provider, "model": "unknown",
                "account": "unknown", "node": "unknown"})
        };
        let route = serde_json::json!({"role": "reviewer", "pinned": false, "explored": false,
            "decision": {"candidates": [cand("codex", "codex"), cand("claude", "claude-code")],
                "propensities": [0.975, 0.025], "chosen": 0, "policy_version": "builtin-1"},
            "outcomes": [{"attempt": 1, "outcome": "succeeded", "route": "codex"}]});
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
                "s-test",
                serde_json::json!({"run_id": "r1", "stage": "test", "status": "succeeded",
                    "recovery_action": "retry", "recovery_failure_id": "tests_failed",
                    "started_at": 1_699_999_000}),
                None,
            ),
            fields(
                3,
                "step",
                "s-review",
                serde_json::json!({"run_id": "r1", "stage": "review", "status": "succeeded",
                    "result": {"ok": true, "approved": true}, "role_route": route,
                    "started_at": 1_699_999_500}),
                None,
            ),
        ]);
        let now = 1_800_000_000_000_000;
        o.pass(&mut rows, now).unwrap();
        let fact = |o: &Observer| -> Value {
            serde_json::from_str(&o.store().meta("loop:decision_replay:project:demo").unwrap()).unwrap()
        };
        let first = fact(&o);
        assert_eq!(first["at_us"], now);
        assert_eq!(
            (
                first["recovery"]["used"].as_u64(),
                first["recovery"]["excluded"].as_u64()
            ),
            (Some(0), Some(1)),
            "the deterministic ladder logged no propensities"
        );
        assert_eq!(first["review"]["used"], 1);
        assert_eq!(first["review"]["logged_value"], 1.0, "approved, nothing escaped");
        o.pass(&mut rows, now + 60_000_000).unwrap();
        assert_eq!(fact(&o)["at_us"], now, "not repeated within the hour");
        let log = DecisionLog::parse(o.store().meta("loop:decision_log:project:demo").as_deref());
        assert_eq!((log.recovery.len(), log.review.len()), (1, 1));
        assert!(
            o.store().facts("loop:kits:").is_empty(),
            "observe level: no kit command"
        );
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

    // On a metered account the improver shares the window's `metered_eval_usd` with the replays: a session's spend is
    // charged to the metered ledger, and a second scope's session in the same window finds it spent.
    #[test]
    fn metered_improver_sessions_share_the_windows_allowance() {
        let now = 1_800_000_000_000_000;
        let tmp = tempfile::tempdir().unwrap();
        let store = EvalStore::open(tmp.path(), Custody::Isolated, IsolationLevel::OsUser).unwrap();
        let mut rows = vec![fields(
            1,
            "account",
            "meter",
            json!({"id": "meter", "provider": "fake", "harness": "fake", "cost_basis": "metered"}),
            None,
        )];
        for (n, scope) in ["project:a", "project:b"].into_iter().enumerate() {
            let mut row = mode_row(2 + n as i64, scope, "shadow");
            row.payload["previous"] = json!("observe");
            rows.push(row);
            let (run, project) = (format!("r{n}"), &scope["project:".len()..]);
            rows.push(fields(
                10 + 2 * n as i64,
                "run",
                &run,
                json!({"project": project, "idea": "x", "status": "failed", "updated_at": 1_700_000_000}),
                None,
            ));
            rows.push(fields(
                11 + 2 * n as i64,
                "step",
                &format!("{run}-s"),
                json!({"run_id": run, "stage": "implement", "status": "failed",
                    "result": {"ok": false, "error": "tests_failed"}}),
                None,
            ));
        }
        rows.sort_by_key(|r| r.seq);
        let model = Arc::new(Hungry {
            turns: Default::default(),
        });
        let mut o = Observer::new(store, Custody::Isolated)
            .with_improver_model(model.clone())
            .with_metered_eval_usd(5.0);
        o.pass(&mut Rows(rows), now).unwrap();
        assert_eq!(model.turns.load(Ordering::SeqCst), 1, "one session, one turn");
        let ledger: crate::ledger::MeteredLedger =
            serde_json::from_str(&o.store().meta(METERED_LEDGER_FACT).unwrap()).unwrap();
        assert!(ledger.settled_usd >= 5.0, "{ledger:?}");
        let b: Value = serde_json::from_str(&o.store().meta("loop:improver:project:b").unwrap()).unwrap();
        assert!(
            b["last"].as_str().unwrap().contains(crate::ledger::METERED_SPENT),
            "{b}"
        );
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

    // On a worker's harness login (`improver = "codex-login"`): observe issues no model call at all; shadow on an
    // isolated host issues one workspace call, needs no eval account, and records the proposal it returns.
    #[test]
    fn the_codex_login_improver_issues_nothing_in_observe_and_proposes_in_shadow() {
        use crate::improver::tests::{GUARD, ScriptedWorkspace};
        let mode = |seq: i64, scope: &str, m: &str| JournalRow {
            seq,
            ts_us: seq,
            kind: "eval.mode_set".into(),
            stream: format!("eval:mode:{scope}"),
            cause: None,
            payload: serde_json::json!({"scope": scope, "mode": m, "previous": "observe", "custody": "isolated",
                "by": "owner", "at_us": seq}),
        };
        let failed = |seq: i64, run: &str| {
            vec![
                fields(
                    seq,
                    "run",
                    run,
                    serde_json::json!({"project": "demo", "idea": "x", "status": "failed",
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
        let root = crate::improver::builtin_root();
        let model = Arc::new(ScriptedWorkspace::new(vec![serde_json::json!({"action": "propose",
            "parent": root, "operator": "guardrail.add", "patch": [{"path": "guardrails.md", "content": GUARD}],
            "hypothesis": "Checking the test command first avoids tests_failed.",
            "weakness": "failure:implement.tests_failed"})]));
        let tmp = tempfile::tempdir().unwrap();
        let store = EvalStore::open(tmp.path(), Custody::Isolated, IsolationLevel::OsUser).unwrap();
        let mut o =
            Observer::new(store, Custody::Isolated).with_workspace_improver(model.clone(), Duration::from_secs(3_600));
        o.pass(&mut Rows(failed(1, "r1")), now).unwrap();
        assert_eq!(o.learning_mode("project:demo"), Mode::Observe);
        assert!(model.seen.lock().unwrap().is_empty(), "observe issues no model call");
        // Shadow: the call is queued and the pass goes on; a later pass, with nothing new in the journal, collects it.
        let mut rows = failed(3, "r2");
        rows.push(mode(5, "project:demo", "shadow"));
        model.running.store(true, std::sync::atomic::Ordering::SeqCst);
        o.pass(&mut Rows(rows), now + 1).unwrap();
        assert_eq!(model.seen.lock().unwrap().len(), 1);
        assert_eq!(o.store().proposal_count().unwrap(), 0, "the pass did not wait");
        o.pass(&mut Rows(Vec::new()), now + 2).unwrap();
        assert_eq!(o.store().proposal_count().unwrap(), 0, "still running");
        model.running.store(false, std::sync::atomic::Ordering::SeqCst);
        o.pass(&mut Rows(Vec::new()), now + 3).unwrap();
        assert_eq!(model.seen.lock().unwrap().len(), 1, "collected, not queued again");
        assert_eq!(o.store().proposal_count().unwrap(), 1);
        let fact: Value = serde_json::from_str(&o.store().meta("loop:improver:project:demo").unwrap()).unwrap();
        assert_eq!(fact["account"], crate::model_calls::CODEX_LOGIN);
        assert_eq!(fact["proposals"], 1, "{fact}");
        // The configuration names the route, which needs the controller's run directory.
        assert!(parse_config("eval_dir = \"/x\"\nimprover = \"codex-login\"\n").is_err());
        let cfg = parse_config(
            "eval_dir = \"/x\"\ncontroller_run_dir = \"/run\"\nimprover = \"codex-login\"\n[model_calls]\nwait_s = 600\n",
        )
        .unwrap();
        assert!(cfg.improver_login && cfg.improver.is_none());
        assert_eq!(cfg.model_call_wait, Duration::from_secs(600));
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

    // ---- The gate pass. ----

    /// The replay lane behind a fake channel: each replay is checked as the controller checks it and has finished by
    /// its first read, one record per replicate, settled at a tenth of a dollar. The builtin passes the cases whose id
    /// ends in an even digit, every other kit all of them.
    #[derive(Default)]
    struct UnitLane {
        jobs: Vec<Value>,
        /// Refused as a busy controller refuses once this many are queued.
        busy_at: Option<usize>,
        /// Every replicate is answered twice.
        duplicate: bool,
        /// This many replays are queued but their answer is lost, as a call that gave up before the writer answered.
        lose: usize,
        /// Every replicate ends without an oracle result.
        unscored: bool,
        /// Each arm records the harness version its kit ran on (so the arms of a case differ).
        versions: bool,
    }

    impl UnitLane {
        fn queue(&mut self, replay: &Value) -> Result<String, String> {
            // As the controller does: a replay queued under its key before answers that replay's step.
            let key = kordlet_domain::command::system::replay_idem_key(&replay["idempotency_key"])
                .map_err(|e| format!("rejected: {e:?}"))?;
            if let Some(n) = self.jobs.iter().position(|j| j["idempotency_key"] == key.as_str()) {
                return Ok(format!("job-{n}"));
            }
            if self.busy_at.is_some_and(|n| self.jobs.len() >= n) {
                return Err("rejected: Conflict(\"As many replays are queued as may be\")".into());
            }
            kordlet_types::link::ReplayOracle::from_json(&replay["oracle"])?;
            kordlet_domain::command::system::replay_case(&replay["case"]).map_err(|e| format!("rejected: {e:?}"))?;
            assert!(replay["case"].get("project").is_none() && replay["case"].get("stratum").is_none());
            self.jobs.push(replay.clone());
            if self.lose > 0 {
                self.lose -= 1;
                return Err("the controller: the answer did not arrive in time".into());
            }
            Ok(format!("job-{}", self.jobs.len() - 1))
        }

        fn result(&mut self, id: &str) -> Result<crate::kit_channel::ReplayAnswer, String> {
            let n: usize = id
                .trim_start_matches("job-")
                .parse()
                .map_err(|_| "no replay step has that id")?;
            let replay = self.jobs.get(n).ok_or("no replay step has that id")?;
            let case = replay["case"]["case_id"].as_str().unwrap();
            let passed = replay["kit_hash"] != crate::improver::builtin_root().as_str()
                || case.ends_with(['0', '2', '4', '6', '8']);
            let mut records = Vec::new();
            let passed = if self.unscored { Value::Null } else { json!(passed) };
            for r in 0..replay["replicates"].as_u64().unwrap() {
                let record = json!({"replicate": r, "oracle_passed": passed, "findings": 0, "cost_usd": 0.1,
                    "wall_s": 30.0, "violations": [], "judge": "oracle", "model_version": ""});
                if self.duplicate {
                    records.push(record.clone());
                }
                records.push(record);
            }
            // On a worker's login the controller answers every record at no cost, settled as subscription use.
            let each = if replay["route"] == "codex-login" { 0.0 } else { 0.1 };
            for r in &mut records {
                r["cost_usd"] = json!(each);
                if self.versions {
                    r["harness_version"] = json!(format!("codex {}", &replay["kit_hash"].as_str().unwrap()[..6]));
                }
            }
            let settled_usd = Some(each * replay["replicates"].as_u64().unwrap() as f64);
            Ok(crate::kit_channel::ReplayAnswer {
                status: "succeeded".into(),
                finished: true,
                settled: true,
                records,
                settled_usd,
            })
        }
    }

    struct LaneKits {
        kits: FakeKits,
        lane: Arc<std::sync::Mutex<UnitLane>>,
    }

    impl crate::canary::KitJournal for LaneKits {
        fn doc(&self, scope: &str) -> Option<Value> {
            self.kits.doc(scope)
        }
        fn submit(&mut self, cmd: kordlet_domain::command::kit::Cmd) -> Result<(), String> {
            self.kits.submit(cmd)
        }
    }

    impl crate::kit_channel::KitChannel for LaneKits {
        fn refresh(&mut self, scope: &str) -> Result<(), String> {
            self.kits.refresh(scope)
        }
        fn put_kit(&mut self, scope: &str, variant: &str, tree: &kordlet_kit::format::KitTree) -> Result<(), String> {
            self.kits.put_kit(scope, variant, tree)
        }
        fn queue_replay(&mut self, replay: &Value) -> Result<String, String> {
            self.lane.lock().unwrap().queue(replay)
        }
        fn replay_result(&mut self, job_id: &str) -> Result<crate::kit_channel::ReplayAnswer, String> {
            self.lane.lock().unwrap().result(job_id)
        }
    }

    struct UnitOracle;

    impl ReplayMaterial for UnitOracle {
        fn oracle(&mut self, project: &str, bundle: &Value) -> Result<Value, String> {
            assert_eq!(project, "demo");
            assert_eq!(bundle["accepted"], "d".repeat(40));
            Ok(json!({"files": [], "checks": [{"name": "t", "argv": ["true"]}]}))
        }
    }

    fn unit_settings() -> ReplaySettings {
        ReplaySettings {
            route: ReplayRoute::Custody,
            provider: "fake".into(),
            account: None,
            wire: "openai".into(),
            model: "small".into(),
            max_tokens: 4096,
            turn_timeout_s: 60,
            case_usd: 0.5,
            case_wall_s: 600.0,
            replicates: 2,
            max_cases: 12,
            effort: None,
            max_in_flight: 1,
        }
    }

    /// `n` admitted gate replay cases of `scope`, each of its own card, with their hidden material as the role
    /// writes it.
    fn plant_gate_cases(store: &EvalStore, scope: &str, n: usize) {
        for i in 0..n {
            let id = format!("case{i:02}");
            let row = CaseRow {
                id: id.clone(),
                scope: scope.into(),
                card: format!("card-{i}"),
                kind: "replay.implement".into(),
                split: "gate".into(),
                state: "admitted".into(),
                reason: None,
                kit: "k".into(),
                closed_us: 1,
                doc: json!({}),
            };
            store.record_case(&row, 1).unwrap();
            let bundle = json!({"case_id": id, "base": "b".repeat(40), "accepted": "d".repeat(40),
                "test_files": ["tests/a.rs"], "checks": [], "sha256": "x"});
            assert!(store.hide_oracle("gate", &id, &bundle).unwrap());
            let case = json!({"case_id": id, "card_id": format!("card-{i}"), "project": "demo",
                "base_commit": "b".repeat(40), "accepted_commit": "d".repeat(40), "brief": format!("Do task {i}."),
                "base_time_us": 5, "stratum": "codex"});
            assert!(store.hide_oracle("gate", &case_material_id(&id), &case).unwrap());
        }
    }

    struct GateWorld {
        _tmp: tempfile::TempDir,
        kits: Arc<std::sync::Mutex<crate::rollback::journal::Kits>>,
        lane: Arc<std::sync::Mutex<UnitLane>>,
        candidates: Vec<String>,
    }

    /// An isolated store with twelve gate cases of `scope` and two proposals waiting, and the role over it with a
    /// replay lane.
    fn gate_world(scope: &str, now: i64) -> (GateWorld, Observer) {
        gate_world_with(scope, now, unit_settings())
    }

    /// [`gate_world`] with the replay lane's `settings`.
    fn gate_world_with(scope: &str, now: i64, settings: ReplaySettings) -> (GateWorld, Observer) {
        gate_world_of(scope, now, settings, |store| {
            vec![
                stored_candidate(store, "Check the tests twice."),
                stored_candidate(store, "Name the failing test."),
            ]
        })
    }

    /// [`gate_world_with`] whose proposals are the variants `candidates` stores, oldest first.
    fn gate_world_of(
        scope: &str,
        now: i64,
        settings: ReplaySettings,
        candidates: impl FnOnce(&EvalStore) -> Vec<String>,
    ) -> (GateWorld, Observer) {
        let tmp = tempfile::tempdir().unwrap();
        let store = EvalStore::open(&tmp.path().join("eval"), Custody::Isolated, IsolationLevel::OsUser).unwrap();
        plant_gate_cases(&store, scope, 12);
        let candidates = candidates(&store);
        for (n, c) in candidates.iter().enumerate() {
            store
                .record_proposal(&format!("p{}", n + 1), scope, c, None, n as i64 + 1)
                .unwrap();
        }
        let cas = kordlet_journal::Cas::open(&tmp.path().join("cas")).unwrap();
        let kits = Arc::new(std::sync::Mutex::new(crate::rollback::journal::Kits::new()));
        let lane = Arc::new(std::sync::Mutex::new(UnitLane::default()));
        let channel = LaneKits {
            kits: FakeKits {
                kits: kits.clone(),
                now,
                down: false,
                cas: Some(cas),
                refuse: false,
            },
            lane: lane.clone(),
        };
        let o = Observer::new(store, Custody::Isolated)
            .with_kit_channel(Box::new(channel))
            .with_replays(settings, Box::new(UnitOracle))
            .with_metered_eval_usd(1_000.0);
        let world = GateWorld {
            _tmp: tmp,
            kits,
            lane,
            candidates,
        };
        (world, o)
    }

    fn gate_run(o: &Observer, scope: &str) -> Value {
        serde_json::from_str(&o.store().meta(&format!("{GATE_RUN_FACT}{scope}")).unwrap_or_default())
            .unwrap_or(Value::Null)
    }

    const MINUTE: i64 = 60_000_000;

    // In `shadow` a proposal is gated on replays of both arms through the channel: queued in one pass, read back and
    // decided in the next, the decision in the proposal store, and dropped by the canary pass (only `auto` serves).
    // The next proposal the same day reuses the champion's replicates from the cache.
    #[test]
    fn in_shadow_a_proposal_is_gated_on_replays_and_the_next_reuses_the_cached_champion() {
        let now = 1_800_000_000_000_000;
        let scope = "project:demo";
        let (w, mut o) = gate_world(scope, now);
        let mut rows = Rows(vec![
            mode_row(1, scope, "shadow"),
            fields(2, "account", "lab", lab_account(now), None),
        ]);
        o.pass(&mut rows, now).unwrap();
        assert_eq!(o.learning_mode(scope), Mode::Shadow);
        let run = gate_run(&o, scope);
        assert_eq!(
            (run["running"].clone(), run["queued"].clone()),
            (json!("gate"), json!(24)),
            "{run}"
        );
        assert_eq!(w.lane.lock().unwrap().jobs.len(), 24);
        assert_eq!(
            o.store().proposals(scope, "proposed").unwrap().len(),
            2,
            "nothing decided yet"
        );

        o.pass(&mut rows, now + MINUTE).unwrap();
        let run = gate_run(&o, scope);
        assert_eq!(
            (run["proposal"].clone(), run["verdict"].clone()),
            (json!("p1"), json!("pass")),
            "{run}"
        );
        let passed = o.store().proposals(scope, "pass").unwrap();
        assert_eq!(passed.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["p1"]);
        // G4 was evaluated on the candidate's kit: the pass says so, and needs no waiver.
        assert!(
            run["reasons"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r.as_str().unwrap().starts_with(crate::decision::recovery::G4_PASSED)),
            "{run}"
        );
        let gate: Value = serde_json::from_str(&o.store().meta(&format!("{GATE_FACT}{scope}")).unwrap()).unwrap();
        assert_eq!(gate["verdict"], "pass");
        assert!(gate["outcome"].as_str().unwrap().contains("not auto"), "{gate}");
        assert_eq!(
            w.kits.lock().unwrap().pointer(scope).champion,
            None,
            "shadow never serves"
        );
        assert!(crate::gate::shot_taken(o.store(), &w.candidates[0], now));

        // The second proposal: the champion's replicates are the cache's, only the candidate's are queued.
        o.pass(&mut rows, now + 2 * MINUTE).unwrap();
        let run = gate_run(&o, scope);
        assert_eq!(
            (run["cached"].clone(), run["queued"].clone()),
            (json!(12), json!(12)),
            "{run}"
        );
        assert_eq!(w.lane.lock().unwrap().jobs.len(), 36);
        o.pass(&mut rows, now + 3 * MINUTE).unwrap();
        let run = gate_run(&o, scope);
        assert_eq!(
            (run["proposal"].clone(), run["verdict"].clone()),
            (json!("p2"), json!("pass")),
            "{run}"
        );
        assert_eq!(
            (run["replays"].clone(), run["cached"].clone()),
            (json!(12), json!(12)),
            "{run}"
        );
        assert!(o.store().proposals(scope, "proposed").unwrap().is_empty());
        // Nothing waits: the next pass queues nothing (shadow scores no sealed lineage).
        o.pass(&mut rows, now + 4 * MINUTE).unwrap();
        assert_eq!(w.lane.lock().unwrap().jobs.len(), 36);
        assert!(gate_run(&o, scope)["idle"].is_string());
    }

    // Replays are paid from the metered custody key whatever subscription the provider has: at a metered allowance of
    // zero nothing is queued, spending nothing; a busy controller takes the rest on a later pass.
    #[test]
    fn a_gate_run_waits_for_a_metered_allowance_and_queues_the_rest_once_the_controller_has_room() {
        let now = 1_800_000_000_000_000;
        let scope = "project:demo";
        let (w, o) = gate_world(scope, now);
        let mut o = o.with_metered_eval_usd(0.0);
        // The provider's subscription account has surplus: it pays for no replay.
        let mut rows = Rows(vec![
            mode_row(1, scope, "shadow"),
            fields(2, "account", "lab", lab_account(now), None),
        ]);
        o.pass(&mut rows, now).unwrap();
        let run = gate_run(&o, scope);
        assert!(
            run["waiting"].as_str().unwrap().contains("metered_eval_usd is 0"),
            "{run}"
        );
        assert!(w.lane.lock().unwrap().jobs.is_empty());
        assert!(o.store().meta(METERED_LEDGER_FACT).is_none(), "nothing reserved");
        assert!(
            !crate::gate::shot_taken(o.store(), &w.candidates[0], now),
            "no shot spent waiting"
        );

        let mut o = o.with_metered_eval_usd(1_000.0);
        w.lane.lock().unwrap().busy_at = Some(5);
        o.pass(&mut rows, now + MINUTE).unwrap();
        assert_eq!(gate_run(&o, scope)["queued"], 5);
        w.lane.lock().unwrap().busy_at = None;
        o.pass(&mut rows, now + 2 * MINUTE).unwrap();
        let run = gate_run(&o, scope);
        assert_eq!(
            (run["queued"].clone(), run["done"].clone()),
            (json!(24), json!(5)),
            "{run}"
        );
        o.pass(&mut rows, now + 3 * MINUTE).unwrap();
        assert_eq!(gate_run(&o, scope)["verdict"], "pass");
        assert_eq!(w.lane.lock().unwrap().jobs.len(), 24, "each replay queued once");
        // A busy controller's refusal released its reservation; every replay settled at its settled cost.
        let ledger = metered(&o);
        assert!(ledger.reserved.is_empty(), "{ledger:?}");
        assert!((ledger.settled_usd - 24.0 * 0.2).abs() < 1e-9, "{ledger:?}");
    }

    fn metered(o: &Observer) -> crate::ledger::MeteredLedger {
        serde_json::from_str(&o.store().meta(METERED_LEDGER_FACT).unwrap()).unwrap()
    }

    // `metered_eval_usd` caps the window's total, not each run: each replay reserves its worst case before it is
    // queued, a second run that would pass what the window has left waits (also across a restart), and the next window
    // starts over.
    #[test]
    fn metered_replays_are_capped_per_window_across_runs_and_restarts() {
        let now = 1_800_000_000_000_000;
        let scope = "project:demo";
        let (w, o) = gate_world(scope, now);
        // A gate run of 12 cases is 24 replays of at most $1: $26 fits one run, not two.
        let mut o = o.with_metered_eval_usd(26.0);
        let mut rows = Rows(vec![mode_row(1, scope, "shadow")]);
        o.pass(&mut rows, now).unwrap();
        let run = gate_run(&o, scope);
        assert_eq!(run["queued"], 24, "{run}");
        let ledger = metered(&o);
        assert_eq!(ledger.reserved.len(), 24);
        assert!((ledger.committed(now) - 24.0).abs() < 1e-9, "{ledger:?}");
        o.pass(&mut rows, now + MINUTE).unwrap();
        assert_eq!(gate_run(&o, scope)["verdict"], "pass");
        assert!((metered(&o).committed(now) - 4.8).abs() < 1e-9);

        // A restart keeps the window's spend: the second proposal's run would pass what is left ($21.20), and waits.
        let GateWorld { _tmp: tmp, lane, .. } = w;
        let store = EvalStore::open(&tmp.path().join("eval"), Custody::Isolated, IsolationLevel::OsUser).unwrap();
        drop(o);
        let cas = kordlet_journal::Cas::open(&tmp.path().join("cas")).unwrap();
        let channel = LaneKits {
            kits: FakeKits {
                kits: Arc::new(std::sync::Mutex::new(crate::rollback::journal::Kits::new())),
                now,
                down: false,
                cas: Some(cas),
                refuse: false,
            },
            lane: lane.clone(),
        };
        let mut o = Observer::new(store, Custody::Isolated)
            .with_kit_channel(Box::new(channel))
            .with_replays(unit_settings(), Box::new(UnitOracle))
            .with_metered_eval_usd(26.0);
        o.pass(&mut rows, now + 2 * MINUTE).unwrap();
        let run = gate_run(&o, scope);
        assert!(
            run["waiting"].as_str().unwrap().contains("metered_eval_usd leaves"),
            "{run}"
        );
        assert_eq!(lane.lock().unwrap().jobs.len(), 24, "nothing more queued");

        // The next window starts over.
        o.pass(&mut rows, now + crate::ledger::METERED_WINDOW_US).unwrap();
        assert_eq!(gate_run(&o, scope)["running"], "gate");
        assert!(lane.lock().unwrap().jobs.len() > 24);
    }

    // A call that gives up before the controller answers keeps the replay's reservation and asks again under the same
    // idempotency key: the controller answers the step it queued, so no replay is queued twice.
    #[test]
    fn a_lost_queue_answer_never_queues_a_replay_twice() {
        let now = 1_800_000_000_000_000;
        let scope = "project:demo";
        let (w, mut o) = gate_world(scope, now);
        w.lane.lock().unwrap().lose = 1;
        let mut rows = Rows(vec![mode_row(1, scope, "shadow")]);
        o.pass(&mut rows, now).unwrap();
        let run = gate_run(&o, scope);
        assert_eq!(run["queued"], 0, "{run}");
        assert_eq!(
            w.lane.lock().unwrap().jobs.len(),
            1,
            "queued, though its answer was lost"
        );
        assert_eq!(metered(&o).reserved.len(), 1, "its reservation is kept");
        o.pass(&mut rows, now + MINUTE).unwrap();
        let run = gate_run(&o, scope);
        assert_eq!(run["queued"], 24, "{run}");
        let lane = w.lane.lock().unwrap();
        assert_eq!(lane.jobs.len(), 24, "the lost one was answered again, not queued again");
        let keys: BTreeSet<&str> = lane
            .jobs
            .iter()
            .map(|j| j["idempotency_key"].as_str().unwrap())
            .collect();
        assert_eq!(keys.len(), 24, "one key per replay");
        drop(lane);
        o.pass(&mut rows, now + 2 * MINUTE).unwrap();
        assert_eq!(gate_run(&o, scope)["verdict"], "pass");
        assert!(metered(&o).reserved.is_empty());
    }

    // A run where an arm has no scored replicate is inconclusive without spending the variant's shot or a query.
    #[test]
    fn a_run_with_nothing_scorable_is_inconclusive_without_spending_the_shot() {
        let now = 1_800_000_000_000_000;
        let scope = "project:demo";
        let (w, mut o) = gate_world(scope, now);
        w.lane.lock().unwrap().unscored = true;
        let mut rows = Rows(vec![mode_row(1, scope, "shadow")]);
        let left = crate::gate::queries_left(o.store(), scope, now);
        o.pass(&mut rows, now).unwrap();
        o.pass(&mut rows, now + MINUTE).unwrap();
        let run = gate_run(&o, scope);
        assert_eq!(run["verdict"], "inconclusive", "{run}");
        assert!(
            run["reasons"][0].as_str().unwrap().contains("nothing was scorable"),
            "{run}"
        );
        assert!(!crate::gate::shot_taken(o.store(), &w.candidates[0], now));
        assert_eq!(crate::gate::queries_left(o.store(), scope, now), left);
    }

    // A gate pass that fails is recorded on its scope, counted, and never keeps the canary pass from running.
    #[cfg(unix)]
    #[test]
    fn a_failing_gate_pass_is_recorded_and_the_canary_is_still_driven() {
        use std::os::unix::fs::PermissionsExt;
        let now = 1_800_000_000_000_000;
        let scope = "project:demo";
        let (w, mut o) = gate_world(scope, now);
        // A decision waiting for the canary pass, which drives the scope whatever the gate does.
        record_gate_decision(
            o.store(),
            scope,
            &w.candidates[1],
            &crate::gate::GateDecision::Inconclusive {
                reasons: vec!["earlier".into()],
            },
            None,
            now,
        )
        .unwrap();
        // The hidden gate directory cannot be written: the run cannot be saved.
        let (gate_dir, _) = o.store().hidden().unwrap();
        std::fs::set_permissions(&gate_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let mut rows = Rows(vec![mode_row(1, scope, "shadow")]);
        let first = o.pass(&mut rows, now);
        let second = o.pass(&mut rows, now + MINUTE);
        std::fs::set_permissions(&gate_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        first.unwrap();
        second.unwrap();
        let run = gate_run(&o, scope);
        assert!(run["error"].is_string(), "{run}");
        assert_eq!(run["errors"], 2, "{run}");
        let kits: Value = serde_json::from_str(&o.store().meta(&format!("loop:kits:{scope}")).unwrap()).unwrap();
        assert_eq!(kits["at_us"], now, "the canary pass ran: {kits}");
        let gate: Value = serde_json::from_str(&o.store().meta(&format!("{GATE_FACT}{scope}")).unwrap()).unwrap();
        assert!(gate["offered_us"].is_i64(), "{gate}");
    }

    // A sealed scoring that scored nothing waits a day per kit: two unscorable kits of the lineage do not take turns.
    #[test]
    fn each_unscorable_kit_waits_its_own_day_before_sealed_scoring_tries_it_again() {
        struct DocKits(Value);
        impl crate::canary::KitJournal for DocKits {
            fn doc(&self, _: &str) -> Option<Value> {
                Some(self.0.clone())
            }
            fn submit(&mut self, _: kordlet_domain::command::kit::Cmd) -> Result<(), String> {
                Err("read only".into())
            }
        }
        impl crate::kit_channel::KitChannel for DocKits {
            fn refresh(&mut self, _: &str) -> Result<(), String> {
                Ok(())
            }
            fn put_kit(&mut self, _: &str, _: &str, _: &kordlet_kit::format::KitTree) -> Result<(), String> {
                Err("read only".into())
            }
        }
        let now = 1_800_000_000_000_000;
        let scope = "project:demo";
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let (_w, o) = gate_world(scope, now);
        let mut kits = DocKits(json!({"history": [{"variant": a, "at_us": 1}, {"variant": b, "at_us": 2}]}));
        let replays = Replays {
            settings: unit_settings(),
            material: Box::new(UnitOracle),
            cache: crate::cache::EvalCache::in_memory(),
        };
        let plan = |o: &Observer, kits: &mut DocKits, at: i64| match o.plan_sealed(scope, kits, &replays, at).unwrap() {
            Planned::Wait(why) => why,
            _ => panic!("no sealed case is planted"),
        };
        // Nothing tried: the newest kit is picked (and waits for want of sealed cases).
        assert_eq!(plan(&o, &mut kits, now), "no sealed case can be replayed");
        o.record_sealed_tried(scope, &b, now).unwrap();
        assert_eq!(plan(&o, &mut kits, now), "no sealed case can be replayed", "a is next");
        o.record_sealed_tried(scope, &a, now + 1).unwrap();
        assert!(
            plan(&o, &mut kits, now + 2).starts_with("every kit"),
            "b is still remembered"
        );
        assert_eq!(o.sealed_tried(scope).len(), 2);
        assert_eq!(
            plan(&o, &mut kits, now + SEALED_RETRY_US),
            "no sealed case can be replayed",
            "b's day is over"
        );
        // The one-kit record of an earlier release is read too.
        o.store()
            .record_fact(
                &format!("{SEALED_TRIED_FACT}{scope}"),
                &json!({"kit": b, "at_us": now}).to_string(),
            )
            .unwrap();
        assert_eq!(o.sealed_tried(scope), [(b.clone(), now)].into());
        assert!(
            replay_cache_dir(o.store())
                .unwrap()
                .starts_with(o.store().hidden().unwrap().0)
        );
    }

    // A replicate answered twice breaks the ledger identity: the run is inconclusive and the variant's shot is not
    // spent on it.
    #[test]
    fn a_replicate_produced_twice_makes_the_run_inconclusive_without_spending_the_shot() {
        let now = 1_800_000_000_000_000;
        let scope = "project:demo";
        let (w, mut o) = gate_world(scope, now);
        w.lane.lock().unwrap().duplicate = true;
        let mut rows = Rows(vec![
            mode_row(1, scope, "shadow"),
            fields(2, "account", "lab", lab_account(now), None),
        ]);
        o.pass(&mut rows, now).unwrap();
        o.pass(&mut rows, now + MINUTE).unwrap();
        let run = gate_run(&o, scope);
        assert_eq!(run["verdict"], "inconclusive", "{run}");
        assert!(run["reasons"][0].as_str().unwrap().starts_with("ledger:"), "{run}");
        assert_eq!(o.store().proposals(scope, "inconclusive").unwrap().len(), 1);
        assert!(!crate::gate::shot_taken(o.store(), &w.candidates[0], now));
    }

    // A mode the controller took under any custody but isolation queues nothing, and neither does `observe`.
    #[test]
    fn no_replay_runs_under_a_shared_custody_fact_or_in_observe() {
        let now = 1_800_000_000_000_000;
        let scope = "project:demo";
        let (w, mut o) = gate_world(scope, now);
        let mut shared = mode_row(1, scope, "shadow");
        shared.payload["custody"] = json!("shared_user");
        let mut rows = Rows(vec![shared, fields(2, "account", "lab", lab_account(now), None)]);
        o.pass(&mut rows, now).unwrap();
        let run = gate_run(&o, scope);
        assert!(run["waiting"].as_str().unwrap().contains("shared_user"), "{run}");
        assert!(w.lane.lock().unwrap().jobs.is_empty());
        assert_eq!(
            o.store().meta(&format!("{MODE_CUSTODY_FACT}{scope}")).as_deref(),
            Some("shared_user"),
            "kept for a restart"
        );
        rows.0.push(mode_row(3, scope, "observe"));
        o.pass(&mut rows, now + MINUTE).unwrap();
        assert_eq!(o.learning_mode(scope), Mode::Observe);
        assert_eq!(gate_run(&o, scope)["at_us"], now, "observe records nothing");
        assert!(w.lane.lock().unwrap().jobs.is_empty());
        assert_eq!(o.store().proposals(scope, "proposed").unwrap().len(), 2);
    }

    #[test]
    fn the_replay_section_is_read_and_checked() {
        let base = "eval_dir = \"/x\"\n[replay]\nprovider = \"p\"\nwire = \"openai\"\nmodel = \"small\"\n";
        let cfg = parse_config(&format!("{base}case_usd = 0.5\n")).unwrap();
        let replay = cfg.replay.expect("the replay settings");
        assert_eq!((replay.replicates, replay.max_cases), (crate::gate::REPLICATES, 24));
        assert_eq!(replay.charged(), crate::improver::ModelAccount::Provider("p".into()));
        let named = parse_config(&format!("{base}case_usd = 0.5\naccount = \"lab\"\n")).unwrap();
        assert_eq!(
            named.replay.unwrap().charged(),
            crate::improver::ModelAccount::Named("lab".into())
        );
        assert!(parse_config("eval_dir = \"/x\"\n").unwrap().replay.is_none());
        for bad in [
            format!("{base}case_usd = 0.0\n"),
            format!("{base}case_usd = 0.5\nreplicates = 9\n"),
            format!("{base}case_usd = 0.5\nmax_cases = 0\n"),
            format!("{base}case_usd = 0.5\nturn_timeout_s = 1\n"),
            format!("{base}case_usd = 0.5\nsecret = 1\n"),
            base.replace("openai", "grpc") + "case_usd = 0.5\n",
            base.replace("provider = \"p\"\n", "") + "case_usd = 0.5\n",
        ] {
            assert!(parse_config(&bad).is_err(), "{bad}");
        }
    }

    // MC-02: `route = "codex-login"` selects replays on a worker's login: a model and no key, wire or dollar budget;
    // naming a custody key there is refused, and the custody route stays the default.
    #[test]
    fn the_replay_route_is_chosen_by_configuration() {
        let login = parse_config(
            "eval_dir = \"/x\"\n[replay]\nroute = \"codex-login\"\nmodel = \"gpt-codex\"\neffort = \"medium\"\n",
        )
        .unwrap()
        .replay
        .expect("the replay settings");
        assert!(login.login());
        assert_eq!(login.cost_basis(), crate::budget::ReplayCost::Subscription);
        let custody = parse_config(
            "eval_dir = \"/x\"\n[replay]\nprovider = \"p\"\nwire = \"openai\"\nmodel = \"m\"\ncase_usd = 1.0\n",
        )
        .unwrap()
        .replay
        .unwrap();
        assert_eq!(custody.route, ReplayRoute::Custody);
        assert!(custody.cost_basis().metered());
        for bad in [
            "route = \"codex-login\"\n",
            "route = \"codex-login\"\nmodel = \"m\"\nprovider = \"p\"\n",
            "route = \"codex-login\"\nmodel = \"m\"\nwire = \"openai\"\n",
            "route = \"api-key\"\nmodel = \"m\"\n",
            // The effort is pinned on the login route, and only there.
            "route = \"codex-login\"\nmodel = \"m\"\n",
            "route = \"codex-login\"\nmodel = \"m\"\nmax_in_flight = 0\neffort = \"high\"\n",
            "provider = \"p\"\nwire = \"openai\"\nmodel = \"m\"\ncase_usd = 1.0\neffort = \"high\"\n",
        ] {
            assert!(
                parse_config(&format!("eval_dir = \"/x\"\n[replay]\n{bad}")).is_err(),
                "{bad}"
            );
        }
    }

    /// The replay lane's settings on a worker's login.
    fn login_settings() -> ReplaySettings {
        ReplaySettings {
            route: ReplayRoute::CodexLogin,
            provider: String::new(),
            account: None,
            wire: String::new(),
            model: "gpt-codex".into(),
            max_tokens: 4096,
            turn_timeout_s: 60,
            case_usd: 0.0,
            case_wall_s: 600.0,
            replicates: 2,
            max_cases: 12,
            effort: Some("medium".into()),
            max_in_flight: 24,
        }
    }

    // MC-02: on a worker's login every replay is queued with the route, the same pinned model for both arms, the kit's
    // scope and no lease terms, also at a metered allowance of zero; the metered ledger is never read or written; the
    // gate decides from the records as before and spends the variant's shot.
    #[test]
    fn replays_on_a_workers_login_spend_no_metered_allowance_and_are_gated_as_before() {
        let now = 1_800_000_000_000_000;
        let scope = "project:demo";
        let (w, o) = gate_world_with(scope, now, login_settings());
        let mut o = o.with_metered_eval_usd(0.0);
        let mut rows = Rows(vec![mode_row(1, scope, "shadow")]);
        o.pass(&mut rows, now).unwrap();
        let run = gate_run(&o, scope);
        assert_eq!(run["queued"], 24, "{run}");
        let jobs = w.lane.lock().unwrap().jobs.clone();
        for job in &jobs {
            assert_eq!(job["route"], "codex-login", "{job}");
            assert_eq!(
                job["model"],
                json!({"harness": "codex", "model": "gpt-codex", "effort": "medium"}),
                "{job}"
            );
            assert_eq!(job["kit_scope"], scope);
            assert!(job.get("terms").is_none(), "no lease terms: {job}");
        }
        let arms: BTreeSet<&str> = jobs.iter().filter_map(|j| j["kit_hash"].as_str()).collect();
        assert!(arms.contains(w.candidates[0].as_str()) && arms.contains(crate::improver::builtin_root().as_str()));
        assert!(o.store().meta(METERED_LEDGER_FACT).is_none(), "nothing reserved");
        o.pass(&mut rows, now + MINUTE).unwrap();
        let run = gate_run(&o, scope);
        assert_eq!(run["verdict"], "pass", "{run}");
        assert!(crate::gate::shot_taken(o.store(), &w.candidates[0], now));
        assert!(o.store().meta(METERED_LEDGER_FACT).is_none(), "nothing settled");
    }

    // MC-02: on a worker's login, an arm whose replays all came back unscored (a usage limit stopped them) makes the
    // run inconclusive without spending the variant's shot, and `observe` queues nothing.
    #[test]
    fn unscored_login_replays_are_inconclusive_and_observe_queues_none() {
        let now = 1_800_000_000_000_000;
        let scope = "project:demo";
        let (w, mut o) = gate_world_with(scope, now, login_settings());
        let mut rows = Rows(vec![mode_row(1, scope, "observe")]);
        o.pass(&mut rows, now).unwrap();
        assert!(w.lane.lock().unwrap().jobs.is_empty(), "observe queues nothing");
        w.lane.lock().unwrap().unscored = true;
        rows.0.push(mode_row(2, scope, "shadow"));
        o.pass(&mut rows, now + MINUTE).unwrap();
        o.pass(&mut rows, now + 2 * MINUTE).unwrap();
        let run = gate_run(&o, scope);
        assert_eq!(run["verdict"], "inconclusive", "{run}");
        assert!(!crate::gate::shot_taken(o.store(), &w.candidates[0], now));
        assert!(o.store().meta(METERED_LEDGER_FACT).is_none());
    }

    /// A variant of layer L3 holding `files` over a fresh manifest, kept in the store as the improver keeps one.
    fn stored_variant(store: &EvalStore, files: &[(&str, &str)]) -> String {
        let mut layer: BTreeMap<String, String> = files.iter().map(|(p, t)| (p.to_string(), t.to_string())).collect();
        // The manifest declares the always-on text's measured cost, as the validator requires.
        let cost: usize = files
            .iter()
            .filter(|(p, _)| kordlet_kit::format::ALWAYS_ON.contains(p))
            .map(|(_, t)| t.chars().count())
            .sum();
        layer.insert(
            "kit.toml".into(),
            format!(
                "id = \"learned\"\nlayer = \"L3\"\nparent = \"{}\"\ncontext_cost = {cost}\n",
                "a".repeat(64)
            ),
        );
        let mut tree = kordlet_kit::format::KitTree::new();
        for (path, text) in &layer {
            tree.insert(path.clone(), kordlet_kit::format::KitFile::text(text.clone()));
        }
        let hash = kordlet_kit::hash::tree_hash(&tree);
        store
            .record_fact(
                &crate::improver::variant_key(&hash),
                &json!({"layer": layer}).to_string(),
            )
            .unwrap();
        hash
    }

    // A replay measures only what its session is given: the implementation prompt and the always-on text on every
    // route, skills and subagents only on the login route's Codex surface. Another stage's prompt, the review rubric,
    // routing, recovery, memory, retrieval and hooks are not applied; a variant that changes nothing applied is the
    // same as its champion there.
    #[test]
    fn what_a_replay_can_gate_follows_what_its_route_applies() {
        let tmp = tempfile::tempdir().unwrap();
        let store = EvalStore::open(&tmp.path().join("eval"), Custody::Isolated, IsolationLevel::OsUser).unwrap();
        let builtin = crate::improver::builtin_root();
        let guardrail = stored_variant(
            &store,
            &[("guardrails.md", "- [G-1] Run the tests before finishing.\n")],
        );
        let implement = stored_variant(
            &store,
            &[("prompts/code-change/implement.md", "{{task}}\n\nCheck it.\n")],
        );
        let skill = stored_variant(
            &store,
            &[(
                "skills/notes/SKILL.md",
                "---\nname: notes\ndescription: Notes\n---\nRead them.\n",
            )],
        );
        let plan = stored_variant(&store, &[("prompts/code-change/plan.md", "{{idea}}\n")]);
        let rubric = stored_variant(&store, &[("review/rubric.md", "Check the tests.\n")]);
        let hook = stored_variant(&store, &[("hooks/hooks.toml", "[[hook]]\nevent = \"stop\"\n")]);
        let same = stored_variant(&store, &[]);
        let gate = |route, kit: &str| replay_gateable(&store, route, &builtin, kit);
        for route in [ReplayRoute::Custody, ReplayRoute::CodexLogin] {
            for kit in [&guardrail, &implement] {
                assert!(matches!(gate(route, kit), Gateable::Differs { .. }), "{route:?}");
            }
            for kit in [&plan, &rubric, &hook] {
                assert!(matches!(gate(route, kit), Gateable::NotApplied(_)), "{route:?}");
            }
            assert_eq!(gate(route, &same), Gateable::Same);
            assert_eq!(gate(route, &builtin), Gateable::Same);
        }
        assert!(matches!(
            gate(ReplayRoute::CodexLogin, &skill),
            Gateable::Differs { .. }
        ));
        assert!(matches!(gate(ReplayRoute::Custody, &skill), Gateable::NotApplied(_)));
        assert_eq!(gate(ReplayRoute::Custody, &"9".repeat(64)), Gateable::Unknown);
    }

    // A candidate the same as its champion in everything a replay applies ends inconclusive and one that changes only
    // what no replay applies is rejected with its reason; neither queues a replay or spends the variant's shot or a
    // query; the next proposal is gated as before.
    #[test]
    fn an_identical_candidate_is_inconclusive_and_an_ungateable_one_rejected_without_a_shot() {
        let now = 1_800_000_000_000_000;
        let scope = "project:demo";
        let (w, mut o) = gate_world_of(scope, now, login_settings(), |store| {
            vec![
                stored_variant(store, &[]),
                stored_variant(store, &[("review/rubric.md", "Check the tests.\n")]),
                stored_variant(store, &[("guardrails.md", "- [G-1] Run the tests before finishing.\n")]),
            ]
        });
        let queries = crate::gate::queries_left(o.store(), scope, now);
        let mut rows = Rows(vec![mode_row(1, scope, "shadow")]);
        o.pass(&mut rows, now).unwrap();
        let run = gate_run(&o, scope);
        assert_eq!(
            (run["proposal"].clone(), run["verdict"].clone()),
            (json!("p1"), json!("inconclusive")),
            "{run}"
        );
        o.pass(&mut rows, now + MINUTE).unwrap();
        let run = gate_run(&o, scope);
        assert_eq!(
            (run["proposal"].clone(), run["verdict"].clone()),
            (json!("p2"), json!("rejected")),
            "{run}"
        );
        assert!(
            run["reasons"][0].as_str().unwrap().contains("review/rubric.md"),
            "{run}"
        );
        assert_eq!(o.store().proposals(scope, "rejected").unwrap().len(), 1);
        assert!(w.lane.lock().unwrap().jobs.is_empty(), "nothing was replayed");
        for c in &w.candidates[..2] {
            assert!(!crate::gate::shot_taken(o.store(), c, now));
        }
        assert_eq!(
            crate::gate::queries_left(o.store(), scope, now),
            queries,
            "no query spent"
        );
        // The guardrail is what a replayed session is given: it is gated.
        o.pass(&mut rows, now + 2 * MINUTE).unwrap();
        let run = gate_run(&o, scope);
        assert_eq!(run["queued"], 24, "{run}");
    }

    // G4: a candidate whose kit breaks an incident (its recovery ladder stops a moved destination for the owner) is
    // failed before anything is replayed, without its shot or a query, and the decision names the incident in plain
    // words; the gate fact the canary reads says fail. The next proposal is gated as before.
    #[test]
    fn a_candidate_that_breaks_an_incident_fails_g4_before_any_replay_with_the_incident_named() {
        let now = 1_800_000_000_000_000;
        let scope = "project:demo";
        let stops = "[[ladder]]\ncode = \"destination.moved\"\nremedies = [\"owner_item:owner.decision\"]\n\
                     budget = \"quick\"\ndefault = \"landing_iteration\"\ndefault_after_s = 3600\n";
        let guardrail = "- [G-1] Run the tests before finishing.\n";
        let (w, mut o) = gate_world_of(scope, now, unit_settings(), |store| {
            vec![
                stored_variant(store, &[("guardrails.md", guardrail), ("recovery.toml", stops)]),
                stored_variant(store, &[("guardrails.md", guardrail)]),
            ]
        });
        let queries = crate::gate::queries_left(o.store(), scope, now);
        let mut rows = Rows(vec![
            mode_row(1, scope, "shadow"),
            fields(2, "account", "lab", lab_account(now), None),
        ]);
        o.pass(&mut rows, now).unwrap();
        let run = gate_run(&o, scope);
        assert_eq!(
            (run["proposal"].clone(), run["verdict"].clone()),
            (json!("p1"), json!("fail")),
            "{run}"
        );
        let reasons: Vec<&str> = run["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r.as_str().unwrap())
            .collect();
        assert_eq!(reasons[0], "G4: the incident regression set did not pass");
        assert!(
            reasons[1].starts_with(
                "incident moved-destination-integrated: A merge found its destination branch moved and the card was \
                 reported as failed."
            ),
            "{run}"
        );
        assert_eq!(reasons.len(), 3, "both moved-destination cases: {run}");
        assert!(w.lane.lock().unwrap().jobs.is_empty(), "nothing was replayed");
        assert!(!crate::gate::shot_taken(o.store(), &w.candidates[0], now));
        assert_eq!(crate::gate::queries_left(o.store(), scope, now), queries);
        assert_eq!(o.store().proposals(scope, "fail").unwrap().len(), 1);
        let gate: Value = serde_json::from_str(&o.store().meta(&format!("{GATE_FACT}{scope}")).unwrap()).unwrap();
        assert_eq!(gate["verdict"], "fail");
        // The next proposal keeps the builtin ladder: it is gated on replays, and its pass says G4 passed.
        o.pass(&mut rows, now + MINUTE).unwrap();
        assert_eq!(gate_run(&o, scope)["queued"], 24);
        o.pass(&mut rows, now + 2 * MINUTE).unwrap();
        let run = gate_run(&o, scope);
        assert_eq!(
            (run["proposal"].clone(), run["verdict"].clone()),
            (json!("p2"), json!("pass")),
            "{run}"
        );
        let reasons = run["reasons"].as_array().unwrap();
        assert!(
            reasons
                .iter()
                .any(|r| r.as_str().unwrap().starts_with(crate::decision::recovery::G4_PASSED)),
            "{run}"
        );
        assert!(!reasons.iter().any(|r| r == G4_NOT_EVALUATED), "{run}");
    }

    // A pass that says G4 passed on the candidate's kit is offered to the canary without the owner's waiver; G4
    // cannot be evaluated for a candidate whose files the store does not hold.
    #[test]
    fn a_pass_on_which_g4_passed_is_promoted_without_the_waiver() {
        let now = 1_800_000_000_000_000;
        let scope = "project:demo";
        let tmp = tempfile::tempdir().unwrap();
        let store = auto_store(&tmp.path().join("eval"), scope);
        let cas = kordlet_journal::Cas::open(&tmp.path().join("cas")).unwrap();
        let candidate = stored_candidate(&store, "Check the tests twice.");
        let kits = Arc::new(std::sync::Mutex::new(crate::rollback::journal::Kits::new()));
        let mut o = Observer::new(store, Custody::Isolated).with_kit_channel(Box::new(FakeKits {
            kits: kits.clone(),
            now,
            down: false,
            cas: Some(cas),
            refuse: false,
        }));
        let mut rows = Rows(vec![mode_row(1, scope, "auto")]);
        o.pass(&mut rows, now).unwrap();
        serve_auto(o.store(), scope);
        assert!(o.incidents(&"e".repeat(64)).is_none(), "files not held: not evaluated");
        let report = o.incidents(&candidate).expect("the store holds the candidate's files");
        assert!(report.passed(), "{:?}", report.failed);
        let pass = crate::gate::GateDecision::Pass {
            reasons: vec!["G2a".into(), report.summary()],
        };
        assert!(record_gate_decision(o.store(), scope, &candidate, &pass, None, now).unwrap());
        o.pass(&mut rows, now + 1).unwrap();
        assert_eq!(
            kits.lock().unwrap().pointer(scope).champion.as_deref(),
            Some(candidate.as_str()),
            "promoted without waive_g4"
        );
    }

    // The gate replays only admitted cases, whose base fails at least one of their checks: a session that hands back
    // its base unchanged (a sandbox denial with no edits, a blocked session) fails the oracle, never scores. A
    // regression-only case, whose base passes, is never replayed.
    #[test]
    fn only_admitted_cases_are_replayed_so_an_unchanged_base_never_scores() {
        let tmp = tempfile::tempdir().unwrap();
        let scope = "project:demo";
        let store = EvalStore::open(&tmp.path().join("eval"), Custody::Isolated, IsolationLevel::OsUser).unwrap();
        plant_gate_cases(&store, scope, 2);
        for (id, state) in [
            ("case90", "regression_only"),
            ("case91", "pending"),
            ("case92", "flaky"),
        ] {
            let row = CaseRow {
                id: id.into(),
                scope: scope.into(),
                card: format!("card-{id}"),
                kind: "replay.implement".into(),
                split: "gate".into(),
                state: state.into(),
                reason: None,
                kit: "k".into(),
                closed_us: 1,
                doc: json!({}),
            };
            store.record_case(&row, 1).unwrap();
            let case = json!({"case_id": id, "card_id": format!("card-{id}"), "project": "demo",
                "base_commit": "b".repeat(40), "accepted_commit": "d".repeat(40), "brief": "Do it.",
                "base_time_us": 5, "stratum": "codex"});
            assert!(store.hide_oracle("gate", &case_material_id(id), &case).unwrap());
        }
        let o = Observer::new(store, Custody::Isolated);
        let ids: Vec<String> = o
            .replay_cases(scope, "gate", 100)
            .unwrap()
            .into_iter()
            .map(|(id, _, _)| id)
            .collect();
        assert_eq!(ids, ["case00", "case01"]);
    }

    // On the login the run keeps at most `max_in_flight` replays queued and unfinished: the next is queued once one
    // finishes, so none waits out its deadline behind the others.
    #[test]
    fn on_the_login_a_run_queues_its_next_replay_only_when_one_finishes() {
        let now = 1_800_000_000_000_000;
        let scope = "project:demo";
        let settings = ReplaySettings {
            max_in_flight: 1,
            ..login_settings()
        };
        let (w, mut o) = gate_world_with(scope, now, settings);
        let mut rows = Rows(vec![mode_row(1, scope, "shadow")]);
        o.pass(&mut rows, now).unwrap();
        assert_eq!(w.lane.lock().unwrap().jobs.len(), 1);
        o.pass(&mut rows, now + MINUTE).unwrap();
        let run = gate_run(&o, scope);
        assert_eq!(
            (run["queued"].clone(), run["done"].clone()),
            (json!(2), json!(1)),
            "{run}"
        );
        assert_eq!(w.lane.lock().unwrap().jobs.len(), 2);
    }

    // Both arms of a case must have run under one setting: a run whose arms recorded different harness versions is
    // inconclusive, and the variant's shot is not spent on it.
    #[test]
    fn arms_that_ran_under_different_settings_make_the_run_inconclusive() {
        let now = 1_800_000_000_000_000;
        let scope = "project:demo";
        let (w, mut o) = gate_world_with(scope, now, login_settings());
        w.lane.lock().unwrap().versions = true;
        let mut rows = Rows(vec![mode_row(1, scope, "shadow")]);
        o.pass(&mut rows, now).unwrap();
        o.pass(&mut rows, now + MINUTE).unwrap();
        let run = gate_run(&o, scope);
        assert_eq!(run["verdict"], "inconclusive", "{run}");
        assert!(run["reasons"].to_string().contains("different settings"), "{run}");
        assert!(!crate::gate::shot_taken(o.store(), &w.candidates[0], now));
    }
}
