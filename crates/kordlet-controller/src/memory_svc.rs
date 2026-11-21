//! The memory service (P6-02, `ARCHITECTURE.md` 6.4). Flag `MemoryBriefs`.
//!
//! The context compiler runs here, on the controller, when a step is claimed and before its job goes to the worker:
//! `memory.db` lives beside the journal on the controller's private storage and never leaves it, the scope check
//! (`kordlet_memory::acl`) needs the step's project, machine and card, which the controller knows, and only the
//! rendered, scope-checked text travels to the worker inside the job, as `memory: {retrieval_id, text}`. The worker
//! puts the text into the session's prompt as labelled data and the id into the session's start record
//! (`SessionStart.retrieval_id`). Every compilation writes a `retrievals` row keyed by step and attempt.
//!
//! When a step finishes, the service credits the facts its retrievals showed from the journal's outcome event
//! (`kordlet_memory::credit::outcome_of`): helpful on success, harmful on failure, neutral on a block or a
//! cancellation, each retrieval once.
//!
//! When a card completes, the service hands it to the consolidator (P6-03, `crate::consolidator`), which runs in the
//! background lane on its own connection and never holds up or fails the card.
//!
//! The service also writes the episodes (P6-01) and the repo atlas (P6-04) from the journal ([`write_episodes`]): an
//! episode per closed step, run and card, with references and no text, scoped to its project; and the atlas from the
//! repository structure a worker observed at a step's head (`data.atlas`), summarised structurally. When model calls
//! on a worker's harness login are set up (`[policy.model_calls]`), the atlas reader ([`read_atlas`]) then replaces a
//! structural summary with the reader role's: one model call per subtree, a worker job on that login (no API key on
//! the controller), and only when that harness is on the project's privacy list ([`atlas_privacy`]); otherwise no
//! provider reads the project's material for the atlas.
//!
//! With the flag off, or when `memory.db` does not open, the service does not run, [`attach_brief`] changes nothing,
//! nothing is consolidated, no episode or atlas entry is written and every prompt is exactly what it was.

use std::sync::{Arc, Mutex};

use kordlet_domain::View;
use kordlet_memory::acl::Principal;
use kordlet_memory::asof::AsOf;
use kordlet_memory::compile::{Settings, compile_with};
use kordlet_memory::credit;
use kordlet_memory::facts::Memory;
use kordlet_types::{Clock, Flag};
use serde_json::{Map, Value, json};

use crate::bus::StreamItem;

/// The service's name, under which [`Briefs`] is its shared state.
pub const SERVICE: &str = "memory";

/// The stages whose job runs an agent session and so gets a brief.
pub const STAGES: [&str; 4] = ["plan", "implement", "review", "answer"];

/// The most characters of a step's title and prompt the brief's query reads.
pub const QUERY_CHARS: usize = 4_000;

/// The compiler over the controller's `memory.db`.
pub struct Briefs {
    memory: Mutex<Memory>,
    settings: Settings,
    clock: Arc<dyn Clock>,
    /// The engine's prompts, for the memory settings of a job on a kit above the builtin ([`Briefs::settings_for`]).
    prompts: Option<Arc<dyn kordlet_domain::Prompts + Send + Sync>>,
    /// The tier 0 probe a fact past its time to live is re-verified through (`kordlet_memory::compile::compile_with`).
    probe: Option<Probe>,
}

/// Reads what an evidence locator points at now.
pub type Probe = Arc<dyn Fn(&str) -> Option<Vec<u8>> + Send + Sync>;

/// The layers above L0 a claimed job's attempt records (`kit_layers`: `L0`, then `L<n>:<variant>`), or `None` when
/// it records none (the builtin kit alone) or anything malformed.
pub fn job_layers(job: &Map<String, Value>) -> Option<Vec<(u8, String)>> {
    let layers = job.get("kit_layers")?.as_array()?;
    let mut out = Vec::new();
    for label in layers {
        let label = label.as_str()?;
        if label == "L0" {
            continue;
        }
        let (layer, variant) = label.split_once(':')?;
        let n: u8 = layer.strip_prefix('L')?.parse().ok()?;
        if !(1..=4).contains(&n) || variant.is_empty() {
            return None;
        }
        out.push((n, variant.to_string()));
    }
    (!out.is_empty()).then_some(out)
}

fn text<'a>(job: &'a Map<String, Value>, key: &str) -> &'a str {
    job.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// Who a claimed job's session reads memory as: its project, machine, target (the project's base ref) and task (the
/// card, or the run when it has none). `None` when the job names no project.
pub fn principal_of(job: &Map<String, Value>, card: Option<&str>) -> Option<Principal> {
    let project = text(job, "project");
    if project.is_empty() {
        return None;
    }
    let base = job
        .get("project_config")
        .and_then(|c| c.get("base_ref"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let task = card.filter(|c| !c.is_empty()).unwrap_or(text(job, "run_id"));
    Some(Principal::Session {
        project: project.to_string(),
        machine: text(job, "machine").to_string(),
        target: if base.is_empty() {
            project.to_string()
        } else {
            format!("{project}#{base}")
        },
        task: task.to_string(),
        grants: Vec::new(),
    })
}

/// The brief's query: the step's stage, title and prompt, bounded.
pub fn query_of(job: &Map<String, Value>) -> String {
    format!(
        "{}\n{}\n{}",
        text(job, "stage"),
        text(job, "title"),
        text(job, "prompt")
    )
    .chars()
    .take(QUERY_CHARS)
    .collect()
}

impl Briefs {
    pub fn new(memory: Memory, settings: Settings, clock: Arc<dyn Clock>) -> Briefs {
        Briefs {
            memory: Mutex::new(memory),
            settings,
            clock,
            prompts: None,
            probe: None,
        }
    }

    /// Re-verifies a fact past its time to live through `probe` before it is rendered: the service's probe reads the
    /// journal's messages, the evidence the consolidator records (`crate::consolidator::LiveSource`).
    pub fn with_probe(mut self, probe: Probe) -> Briefs {
        self.probe = Some(probe);
        self
    }

    /// Reads a job's memory settings from the kit its attempt runs on through `prompts` (P7-01, P7-07).
    pub fn with_prompts(mut self, prompts: Arc<dyn kordlet_domain::Prompts + Send + Sync>) -> Briefs {
        self.prompts = Some(prompts);
        self
    }

    /// The memory settings of a claimed job: `retrieval.toml` and `memory/core.toml` of the kit its attempt records
    /// (`kit_layers`), read through the same layers as its prompt (`Prompts::data_layered`, which falls back to the
    /// builtin files). A job on the builtin kit alone, or whose kit's files do not parse, uses the service's settings.
    pub fn settings_for(&self, job: &Map<String, Value>) -> std::borrow::Cow<'_, Settings> {
        let layered = self
            .prompts
            .as_ref()
            .zip(job_layers(job))
            .and_then(|(prompts, layers)| {
                let mut tree = kordlet_kit::format::KitTree::new();
                for path in [Settings::RETRIEVAL, Settings::CORE] {
                    tree.insert(
                        path,
                        kordlet_kit::format::KitFile::text(prompts.data_layered(&layers, path)?.into_owned()),
                    );
                }
                Settings::from_tree(&tree).ok()
            });
        match layered {
            Some(settings) => std::borrow::Cow::Owned(settings),
            None => std::borrow::Cow::Borrowed(&self.settings),
        }
    }

    fn memory(&self) -> std::sync::MutexGuard<'_, Memory> {
        self.memory.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Compiles the memory of a claimed job and attaches it as `memory: {retrieval_id, text}`. A job that runs no
    /// agent session, is a context-only answer, or names no project is left as it is. Blocking.
    pub fn attach(&self, job: &mut Value, card: Option<&str>) {
        let Some(map) = job.as_object_mut() else { return };
        if !STAGES.contains(&text(map, "stage")) || map.get("evidence_only") == Some(&Value::Bool(true)) {
            return;
        }
        let Some(principal) = principal_of(map, card) else {
            return;
        };
        let step = text(map, "id").to_string();
        let attempt = map.get("attempt").and_then(Value::as_i64).unwrap_or(0);
        let settings = self.settings_for(map);
        let probe = self.probe.as_deref().map(|p| p as &dyn Fn(&str) -> Option<Vec<u8>>);
        let compiled = compile_with(
            &self.memory(),
            &principal,
            &settings,
            &query_of(map),
            AsOf::now(self.clock.now().0),
            &credit::session_key(&step, attempt),
            probe,
        );
        map.insert(
            "memory".into(),
            json!({"retrieval_id": compiled.retrieval_id, "text": compiled.prompt_block()}),
        );
    }

    /// Credits the retrievals of the step a journal event finished; answers how many were credited. Blocking.
    pub fn credit(&self, kind: &str, payload: &Value) -> usize {
        let Some(outcome) = credit::outcome_of(kind) else {
            return 0;
        };
        let step = payload
            .get("data")
            .and_then(|d| d.get("job_id"))
            .or_else(|| payload.get("job_id"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        if step.is_empty() {
            return 0;
        }
        credit::apply_step(&self.memory(), step, outcome)
    }
}

/// Attaches the memory brief to a job the claim granted, when the memory service runs; otherwise leaves the job
/// exactly as it is. The claim route calls it after the claim commits and before it answers the worker.
pub async fn attach_brief(handle: &crate::Handle, job: &mut Value) {
    let Some(briefs) = handle.service_state(SERVICE).and_then(|s| s.downcast::<Briefs>().ok()) else {
        return;
    };
    let card = job
        .get("run_id")
        .and_then(Value::as_str)
        .and_then(|run| handle.live().entity(kordlet_domain::entities::run::KIND, run))
        .and_then(|run| run.get("card_id").and_then(Value::as_str).map(str::to_string));
    let mut owned = std::mem::take(job);
    let before = owned.clone();
    *job = tokio::task::spawn_blocking(move || {
        briefs.attach(&mut owned, card.as_deref());
        owned
    })
    .await
    .unwrap_or(before);
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Starts the consolidator (P6-03) beside the briefs on its own connection to `memory.db`; answers where finished
/// cards go, or `None` when it does not run. Its model is the cheapest `model_providers` entry allowed the
/// `consolidator` role; without one, model calls on a worker's harness login when `[policy.model_calls]` is set
/// (`crate::model_calls::ModelCallModel`); without either it runs its deterministic steps only and says why.
fn consolidation(
    deps: &crate::ServiceDeps,
    path: &std::path::Path,
) -> Option<tokio::sync::mpsc::UnboundedSender<String>> {
    if !crate::consolidator::enabled(&deps.config.flags) {
        return None;
    }
    let memory = match kordlet_memory::schema::open(path) {
        Ok(conn) => Memory::new(conn),
        Err(e) => {
            tracing::warn!(target: "kordlet::memory", error = %e, "memory consolidation is off: memory.db does not open");
            return None;
        }
    };
    let model = consolidation_model(&deps.handle, &deps.grant, tokio::runtime::Handle::current());
    if let Err(why) = &model {
        tracing::info!(target: "kordlet::memory", reason = %why, "memory consolidation runs its deterministic steps only");
    }
    let source = Arc::new(crate::consolidator::LiveSource(deps.handle.live()));
    let consolidator = Arc::new(crate::consolidator::Consolidator::new(
        memory,
        model,
        source,
        deps.clock.clone(),
    ));
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(crate::consolidator::run(consolidator, rx));
    Some(tx)
}

/// The consolidator's model: a provider the owner configured for the `consolidator` role (`model_providers`), its
/// turns blocking on `runtime` from the consolidator's blocking task; without one, model calls on an allowlisted
/// worker's harness login when the owner set them up (`[policy.model_calls]`, `crate::model_calls`); without either,
/// why there is none (the deterministic steps only).
pub fn consolidation_model(
    handle: &crate::Handle,
    grant: &kordlet_net::LiveGrant,
    runtime: tokio::runtime::Handle,
) -> Result<Arc<dyn kordlet_memory::consolidate::Model>, String> {
    let config = handle.config();
    crate::consolidator::configured_model(&config.domain, grant, Some(runtime.clone())).or_else(|why| {
        crate::model_calls::ModelCallModel::new(handle.clone(), runtime, "consolidate")
            .map(|m| Arc::new(m) as Arc<dyn kordlet_memory::consolidate::Model>)
            .ok_or(why)
    })
}

/// The most events one episode batch holds, and how long the writer waits for more before it writes one.
const EPISODE_BATCH: usize = 256;
/// See [`EPISODE_BATCH`].
const EPISODE_LINGER: std::time::Duration = std::time::Duration::from_millis(200);

/// The project of what a journal event closes, from the live state: the run's for a step or a run, the card's for a
/// card. `None` when that run or card is unknown.
pub fn project_of(view: &dyn View, what: &kordlet_memory::episodes::Closes) -> Option<String> {
    use kordlet_memory::episodes::Closes;
    let doc = match what {
        Closes::Step { run_id, .. } | Closes::Run { run_id } => {
            view.entity(kordlet_domain::entities::run::KIND, run_id)
        }
        Closes::Card { card_id, .. } => view.entity(kordlet_domain::entities::card::KIND, card_id),
    }?;
    doc.get("project")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
        .map(str::to_string)
}

/// The atlas observation a journal event brings, if any: the `data.atlas` of a succeeded test step. Only the trusted
/// test stage writes it, from Git, when its claim asked (`claim::ATLAS_KEY`); an agent stage's result is never read
/// for it, so no agent output can feed the atlas.
pub fn atlas_of(view: &dyn View, e: &kordlet_types::Envelope) -> Option<(String, kordlet_memory::atlas::Observation)> {
    if e.kind != "job.succeeded" {
        return None;
    }
    let step_id = e.payload.get("data")?.get("job_id")?.as_str()?;
    let step = view.entity(kordlet_domain::entities::step::KIND, step_id)?;
    if step.get("stage").and_then(Value::as_str) != Some("test") {
        return None;
    }
    let project = step
        .get("project")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())?
        .to_string();
    let seen = step
        .get("result")?
        .get("data")?
        .get("atlas")
        .and_then(kordlet_memory::atlas::observation)?;
    Some((project, seen))
}

/// Writes one batch in one transaction (`kordlet_memory::episodes::ingest`): the episodes it closes, the atlas
/// observations of the test steps it saw succeed (`kordlet_memory::atlas::observe`, structural summaries only, so no
/// provider reads the project's material), and the writer's watermark. Any failure rolls all of it back, and the
/// caller reads the batch again from the stored watermark. Answers the episodes written. Blocking.
pub fn write_batch(memory: &Memory, view: &dyn View, batch: &[kordlet_types::Envelope]) -> Result<usize, String> {
    kordlet_memory::episodes::ingest(
        memory.conn(),
        batch,
        &|what| project_of(view, what),
        &mut |conn, e| match atlas_of(view, e) {
            Some((project, seen)) => kordlet_memory::atlas::observe(conn, &project, &seen, None, e.ts.0).map(|_| ()),
            None => Ok(()),
        },
    )
}

/// The reader role of the atlas (P6-04): the model that summarises a subtree. In the controller it is a model call on
/// an allowlisted worker's harness login (`crate::model_calls::ModelCallModel`: a worker job, no API key on the
/// controller).
pub trait AtlasModel: Send + Sync {
    /// The provider that reads the names: the harness the calls run on, checked against the project's privacy list.
    fn provider(&self) -> String;
    /// Answers `prompt` with a JSON object of `schema`.
    fn ask(&self, prompt: &str, schema: Value) -> Result<Value, String>;
}

impl AtlasModel for crate::model_calls::ModelCallModel {
    fn provider(&self) -> String {
        self.harness().to_string()
    }

    fn ask(&self, prompt: &str, schema: Value) -> Result<Value, String> {
        crate::model_calls::ModelCallModel::ask(self, prompt, Some(schema))
    }
}

/// The providers that may read `project`'s material: its privacy list as the archive import keeps it (the owner's
/// `archive_privacy`, else the harnesses that ran the project's work, never one it does not allow). Empty when the
/// project is unknown or its list is malformed, so nothing is read.
pub fn atlas_privacy(view: &dyn View, config: &kordlet_domain::config::Config, project: &str) -> Vec<String> {
    kordlet_domain::pipeline::project_policy(view, config, project)
        .ok()
        .and_then(|policy| kordlet_domain::command::system::archive_privacy(view, project, &policy).ok())
        .map(|(list, _)| list)
        .unwrap_or_default()
}

/// Has the reader summarise the subtrees of an observation that still hold their structural summary, one model call
/// each, when the model's provider is on the project's privacy list (`privacy`); otherwise nothing is read and the
/// structural summaries stay (`kordlet_memory::atlas::read`). The first call that fails ends the pass for this
/// observation: the caps and the backoff of model calls are the domain's, and the next observation of the project
/// brings its unread subtrees again. Answers how many summaries were stored. Blocking.
pub fn read_atlas(
    memory: &Memory,
    project: &str,
    privacy: &[String],
    seen: &kordlet_memory::atlas::Observation,
    model: &dyn AtlasModel,
    now_us: &dyn Fn() -> i64,
) -> Result<usize, String> {
    let read = kordlet_memory::atlas::read(
        memory.conn(),
        project,
        privacy,
        seen,
        &model.provider(),
        &mut |prompt, schema| model.ask(prompt, schema),
        now_us,
    )?;
    if let Some(why) = &read.failed {
        tracing::info!(target: "kordlet::memory", project, error = %why,
            "the atlas reader did not answer; the structural summaries stay");
    }
    Ok(read.stored)
}

/// The observations the reader has waiting at most; more are dropped (the next observation of a project brings its
/// unread subtrees again).
pub const ATLAS_QUEUE: usize = 64;

/// Starts the atlas reader on its own thread and connection to `memory.db`: it takes the observations the episode
/// writer stored ([`LiveSink::with_reader`]) and reads them ([`read_atlas`]) with the project's privacy list from the
/// live state. `None` when model calls are not set up (`[policy.model_calls]`) or `memory.db` does not open: the atlas
/// then keeps its structural summaries.
fn atlas_reader(
    handle: &crate::Handle,
    path: &std::path::Path,
) -> Option<std::sync::mpsc::SyncSender<(String, kordlet_memory::atlas::Observation)>> {
    let model = crate::model_calls::ModelCallModel::new(
        handle.clone(),
        tokio::runtime::Handle::current(),
        kordlet_memory::atlas::READER_PURPOSE,
    )?;
    let memory = match kordlet_memory::schema::open(path) {
        Ok(conn) => Memory::new(conn),
        Err(e) => {
            tracing::warn!(target: "kordlet::memory", error = %e, "the atlas reader is off: memory.db does not open");
            return None;
        }
    };
    let (tx, rx) = std::sync::mpsc::sync_channel::<(String, kordlet_memory::atlas::Observation)>(ATLAS_QUEUE);
    let handle = handle.clone();
    std::thread::spawn(move || {
        while let Ok((project, seen)) = rx.recv() {
            let privacy = atlas_privacy(&*handle.live(), &handle.config().domain, &project);
            let now = || handle.now().0;
            if let Err(e) = read_atlas(&memory, &project, &privacy, &seen, &model, &now) {
                tracing::warn!(target: "kordlet::memory", project, error = %e, "the atlas reader could not store");
            }
        }
    });
    Some(tx)
}

/// How the episode writer reads and writes, so its loop runs the same against the controller and in tests.
pub trait EpisodeSink: Send + Sync + 'static {
    /// The stored watermark; on first enable, set to `head` first (no backfill).
    fn watermark(&self, head: i64) -> Result<i64, String>;
    /// Writes one batch (`write_batch`).
    fn write(&self, batch: &[kordlet_types::Envelope]) -> Result<usize, String>;
    /// Moves the watermark to `seq` (past a batch given up on, or back to the head when it is ahead of it).
    fn set_watermark(&self, seq: i64) -> Result<i64, String>;
}

/// The controller's sink: `memory.db` on its own connection and the live state.
pub struct LiveSink {
    memory: Mutex<Memory>,
    live: Arc<dyn View + Send + Sync>,
    /// The atlas reader ([`atlas_reader`]), given every atlas observation a written batch stored.
    reader: Option<std::sync::mpsc::SyncSender<(String, kordlet_memory::atlas::Observation)>>,
}

impl LiveSink {
    pub fn new(memory: Memory, live: Arc<dyn View + Send + Sync>) -> LiveSink {
        LiveSink {
            memory: Mutex::new(memory),
            live,
            reader: None,
        }
    }

    /// The sink that hands each atlas observation it stored to `reader`, after its batch committed. A full queue drops
    /// the observation: the structural summaries stay until the project's next one.
    pub fn with_reader(
        mut self,
        reader: Option<std::sync::mpsc::SyncSender<(String, kordlet_memory::atlas::Observation)>>,
    ) -> LiveSink {
        self.reader = reader;
        self
    }

    fn memory(&self) -> std::sync::MutexGuard<'_, Memory> {
        self.memory.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl EpisodeSink for LiveSink {
    fn watermark(&self, head: i64) -> Result<i64, String> {
        kordlet_memory::episodes::start_at(self.memory().conn(), head)
    }

    fn write(&self, batch: &[kordlet_types::Envelope]) -> Result<usize, String> {
        let written = write_batch(&self.memory(), &*self.live, batch)?;
        if let Some(reader) = &self.reader {
            for seen in batch.iter().filter_map(|e| atlas_of(&*self.live, e)) {
                if reader.try_send(seen).is_err() {
                    tracing::info!(target: "kordlet::memory", "the atlas reader is busy; an observation waits for the next");
                }
            }
        }
        Ok(written)
    }

    fn set_watermark(&self, seq: i64) -> Result<i64, String> {
        kordlet_memory::episodes::set_watermark(self.memory().conn(), seq)
    }
}

/// How many times in a row the same batch may fail before the writer moves past it.
pub const MAX_BATCH_FAILURES: u32 = 5;

/// What the writer reports when it gave up on a batch: the journal's `memory.episodes_skipped` event.
pub fn skipped_event(from: i64, to: i64, reason: &str) -> kordlet_types::NewEvent {
    kordlet_types::NewEvent {
        stream: kordlet_types::events::memory::EPISODES_STREAM.to_string(),
        event: kordlet_types::Event::Memory(kordlet_types::events::memory::MemoryEvent::EpisodesSkipped(
            kordlet_types::events::memory::EpisodesSkipped {
                from,
                to,
                reason: reason.chars().take(500).collect(),
            },
        )),
        actor: "system".into(),
        cause: None,
        corr: None,
    }
}

/// One batch's outcome in the writer's loop.
enum Wrote {
    Done,
    Failed(String),
}

/// The episode writer (P6-01) and the atlas's (P6-04). It follows the journal from the watermark stored in
/// `memory.db` (set to the journal's head on first enable), so a restart resumes where it stopped and nothing written
/// meanwhile is missed. It writes in batches of [`EPISODE_BATCH`], or what came within [`EPISODE_LINGER`]. A batch
/// that fails, or whose blocking task panics, and a subscription that lagged or ended, all end the pass: the next one
/// subscribes again from the stored watermark, so a failed batch is read again. When the same batch has failed
/// [`MAX_BATCH_FAILURES`] times in a row, the writer moves the watermark past it, reports it once through `skipped`
/// (the controller journals `memory.episodes_skipped` and logs an error) and carries on. A watermark ahead of the
/// journal's head is set back to the head, with a warning. `subscribe` answers `None` to stop (tests); the
/// controller's never does.
pub async fn follow<S, F>(
    sink: Arc<dyn EpisodeSink>,
    head: impl Fn() -> i64,
    mut subscribe: F,
    skipped: impl Fn(i64, i64, &str),
    pause: std::time::Duration,
) where
    S: futures_util::Stream<Item = StreamItem> + Unpin,
    F: FnMut(i64) -> Option<S>,
{
    use futures_util::StreamExt;
    let write = |batch: &[kordlet_types::Envelope]| {
        let (sink, batch) = (sink.clone(), batch.to_vec());
        async move {
            if batch.is_empty() {
                return Wrote::Done;
            }
            match tokio::task::spawn_blocking(move || sink.write(&batch)).await {
                Ok(Ok(_)) => Wrote::Done,
                Ok(Err(e)) => Wrote::Failed(e),
                Err(_) => Wrote::Failed("the batch's task failed".into()),
            }
        }
    };
    // The first sequence of the batch that failed last, and how many times in a row it did.
    let mut failing: Option<(i64, u32)> = None;
    loop {
        let head_now = head();
        let start = {
            let sink = sink.clone();
            tokio::task::spawn_blocking(move || sink.watermark(head_now)).await
        };
        let Ok(Ok(mut from)) = start else {
            tokio::time::sleep(pause).await;
            continue;
        };
        if from > head_now {
            tracing::warn!(target: "kordlet::memory", watermark = from, head = head_now,
                "the episode watermark is ahead of the journal; it is set back to the head");
            let sink = sink.clone();
            match tokio::task::spawn_blocking(move || sink.set_watermark(head_now)).await {
                Ok(Ok(at)) => from = at,
                _ => {
                    tokio::time::sleep(pause).await;
                    continue;
                }
            }
        }
        let Some(mut stream) = subscribe(from) else {
            return;
        };
        let mut batch: Vec<kordlet_types::Envelope> = Vec::new();
        loop {
            let (flush, last) = match tokio::time::timeout(EPISODE_LINGER, stream.next()).await {
                Ok(Some(StreamItem::Event(e))) => {
                    batch.push((*e).clone());
                    (batch.len() >= EPISODE_BATCH, false)
                }
                Err(_) => (true, false),
                // Lagged (`Resync`) or ended: write what came, then subscribe again from the stored watermark.
                Ok(_) => (true, true),
            };
            if !flush {
                continue;
            }
            let wrote = write(&batch).await;
            let (first, end) = (batch.first().map(|e| e.seq), batch.last().map(|e| e.seq));
            batch.clear();
            match (wrote, first, end) {
                (Wrote::Done, ..) => {
                    if first.is_some() {
                        failing = None;
                    }
                    if last {
                        break;
                    }
                }
                (Wrote::Failed(why), Some(first), Some(end)) => {
                    let count = match failing {
                        Some((f, n)) if f == first => n + 1,
                        _ => 1,
                    };
                    failing = Some((first, count));
                    if count >= MAX_BATCH_FAILURES {
                        let sink = sink.clone();
                        if let Ok(Ok(_)) = tokio::task::spawn_blocking(move || sink.set_watermark(end)).await {
                            tracing::error!(target: "kordlet::memory", from = first, to = end, error = %why,
                                "an episode batch failed {MAX_BATCH_FAILURES} times; its episodes are skipped");
                            skipped(first, end, &why);
                            failing = None;
                        }
                    } else {
                        tracing::warn!(target: "kordlet::memory", error = %why, "an episode batch failed; it is read again");
                    }
                    break;
                }
                (Wrote::Failed(_), ..) => break,
            }
        }
        tokio::time::sleep(pause).await;
    }
}

/// Starts the writer against the controller.
async fn write_episodes(handle: crate::Handle, path: std::path::PathBuf) {
    let db = path.clone();
    let opened = tokio::task::spawn_blocking(move || kordlet_memory::schema::open(&db)).await;
    let memory = match opened {
        Ok(Ok(conn)) => Memory::new(conn),
        Ok(Err(e)) => {
            tracing::warn!(target: "kordlet::memory", error = %e, "episodes are off: memory.db does not open");
            return;
        }
        Err(_) => return,
    };
    let live: Arc<dyn View + Send + Sync> = handle.live();
    let reader = atlas_reader(&handle, &path);
    let sink: Arc<dyn EpisodeSink> = Arc::new(LiveSink::new(memory, live).with_reader(reader));
    let head = {
        let handle = handle.clone();
        move || handle.live().last_seq()
    };
    let journal = handle.clone();
    let skipped = move |from: i64, to: i64, reason: &str| {
        let sub = kordlet_domain::Submission::new(
            kordlet_domain::Command::System(kordlet_domain::command::system::Cmd::Record {
                events: vec![skipped_event(from, to, reason)],
            }),
            kordlet_domain::Actor::new("system"),
        );
        let submit = journal.submit(sub);
        tokio::spawn(async move {
            if let Err(e) = submit.await {
                tracing::error!(target: "kordlet::memory", error = ?e, "the skipped episode batch could not be journaled");
            }
        });
    };
    follow(
        sink,
        head,
        |from| Some(handle.subscribe(from)),
        skipped,
        std::time::Duration::from_secs(1),
    )
    .await;
}

/// Registration point: starts this module's service, or returns `None` when it has nothing to run.
pub fn service(deps: &crate::ServiceDeps) -> Option<crate::ServiceHandle> {
    if !deps.config.flags.on(Flag::MemoryBriefs) {
        return None;
    }
    let path = deps.handle.journal().dir().join("memory.db");
    let memory = match kordlet_memory::schema::open(&path) {
        Ok(conn) => Memory::new(conn),
        Err(e) => {
            tracing::warn!(target: "kordlet::memory", error = %e, "memory briefs are off: memory.db does not open");
            return None;
        }
    };
    let settings = Settings::from_tree(deps.kit.tree()).unwrap_or_else(|e| {
        tracing::warn!(target: "kordlet::memory", error = %e, "the kit's memory settings do not parse; using defaults");
        Settings::builtin()
    });
    let source = crate::consolidator::LiveSource(deps.handle.live());
    let probe: Probe = Arc::new(move |locator: &str| crate::consolidator::CardSource::resolve(&source, locator));
    let briefs = Arc::new(
        Briefs::new(memory, settings, deps.clock.clone())
            .with_prompts(deps.prompts.clone())
            .with_probe(probe),
    );
    let handle = deps.handle.clone();
    let state = briefs.clone();
    let cards = consolidation(deps, &path);
    tokio::spawn(write_episodes(deps.handle.clone(), path.clone()));
    let task = tokio::spawn(async move {
        let mut after = handle.live().last_seq();
        loop {
            let mut stream = handle.subscribe(after);
            while let Some(item) = stream.next().await {
                match item {
                    StreamItem::Event(e) => {
                        after = e.seq;
                        if let (Some(tx), Some(card)) = (&cards, crate::consolidator::card_of(&e.kind, &e.payload)) {
                            let _ = tx.send(card);
                        }
                        if credit::outcome_of(&e.kind).is_some() {
                            let briefs = briefs.clone();
                            let _ = tokio::task::spawn_blocking(move || briefs.credit(&e.kind, &e.payload)).await;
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
        state: Some(state),
        task,
    })
}

#[cfg(test)]
mod tests {
    use kordlet_memory::acl::Scope;
    use kordlet_memory::evidence::EvidenceLink;
    use kordlet_memory::facts::{FactCandidate, Trust};
    use kordlet_types::TsUs;

    use super::*;

    struct Fixed;
    impl Clock for Fixed {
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

    fn briefs(dir: &std::path::Path) -> Briefs {
        let memory = Memory::new(kordlet_memory::schema::open(&dir.join("memory.db")).unwrap());
        let ev = vec![EvidenceLink {
            locator: "l".into(),
            sha256: kordlet_types::hash::sha256_hex(b"x"),
        }];
        for (scope, subject, statement) in [
            (
                Scope::Project("demo".into()),
                "build",
                "the demo builds with cargo xtask ci",
            ),
            (Scope::Project("demo".into()), "export", "the CSV exporter streams rows"),
            (
                Scope::Project("other".into()),
                "export",
                "the other CSV exporter is private",
            ),
        ] {
            memory
                .assert(
                    &FactCandidate {
                        scope,
                        subject: subject.into(),
                        statement: statement.into(),
                        trust: Trust::Verified,
                        sensitivity: "normal".into(),
                        world_from: Some(0),
                    },
                    &ev,
                    &|_: &str| Some(b"x".to_vec()),
                    1,
                )
                .unwrap();
        }
        Briefs::new(memory, Settings::builtin(), Arc::new(Fixed))
    }

    fn job(stage: &str) -> Value {
        json!({"id": "job-1", "run_id": "run-1", "project": "demo", "stage": stage, "title": "CSV export",
               "prompt": "Make the CSV exporter faster", "attempt": 1, "machine": "mac",
               "project_config": {"base_ref": "main"}, "context": []})
    }

    #[test]
    fn a_claimed_agent_job_gets_a_scoped_labelled_brief_and_its_retrieval_is_credited() {
        let dir = tempfile::tempdir().unwrap();
        let b = briefs(dir.path());
        let mut j = job("implement");
        b.attach(&mut j, Some("card-1"));
        let memory = &j["memory"];
        let id = memory["retrieval_id"].as_str().unwrap().to_string();
        let text = memory["text"].as_str().unwrap();
        assert!(id.starts_with("R-") && text.starts_with(&format!("Kordlet memory {id} (retrieved data")));
        assert!(
            text.contains("cargo xtask ci") && text.contains("streams rows"),
            "{text}"
        );
        assert!(!text.contains("private"), "another project never reaches the prompt");
        let again = {
            let mut k = job("implement");
            b.attach(&mut k, Some("card-1"));
            k
        };
        assert_eq!(again, j, "deterministic for a fixed store and clock");
        let payload = json!({"run_id": "run-1", "data": {"job_id": "job-1", "stage": "implement"}});
        assert_eq!(b.credit("job.started", &payload), 0);
        assert_eq!(b.credit("job.succeeded", &payload), 1);
        assert_eq!(b.credit("job.succeeded", &payload), 0, "a retrieval is credited once");
        let helpful: f64 = b
            .memory()
            .conn()
            .query_row("SELECT sum(helpful) FROM facts", [], |r| r.get(0))
            .unwrap();
        assert!(helpful > 0.0);
    }

    // P6-02: a fact past its time to live is re-verified through the service's probe before it is rendered; without
    // a probe, or when the evidence changed, it is marked unverified.
    #[test]
    fn a_stale_fact_is_reverified_through_the_probe_before_the_brief() {
        let dir = tempfile::tempdir().unwrap();
        let stale = |b: &Briefs| {
            b.memory()
                .conn()
                .execute("UPDATE facts SET verified_us = 1, ttl_s = 60", [])
                .unwrap();
        };
        let text = |b: &Briefs| {
            let mut j = job("implement");
            b.attach(&mut j, Some("card-1"));
            j["memory"]["text"].as_str().unwrap().to_string()
        };
        let b = briefs(dir.path());
        stale(&b);
        assert!(text(&b).contains("unverified since"), "no probe: marked");
        let changed: Probe = Arc::new(|_: &str| Some(b"changed".to_vec()));
        let b = briefs(tempfile::tempdir().unwrap().path()).with_probe(changed);
        stale(&b);
        assert!(
            text(&b).contains("unverified since"),
            "the evidence changed: still marked"
        );
        let holds: Probe = Arc::new(|_: &str| Some(b"x".to_vec()));
        let b = briefs(tempfile::tempdir().unwrap().path()).with_probe(holds);
        stale(&b);
        let t = text(&b);
        assert!(!t.contains("unverified") && t.contains("verified 2026-01-01"), "{t}");
    }

    // P7-01, P7-07: a job on a kit above the builtin compiles its brief with that kit's memory settings, read through
    // the layers its attempt records; a job on the builtin kit alone, or with malformed layers, uses the service's.
    #[test]
    fn a_job_on_a_promoted_kit_reads_its_memory_settings_from_that_kit() {
        use kordlet_domain::prompts::{Layers, PromptKey, PromptVars, Rendered};
        struct Layered(kordlet_kit::Kit);
        impl kordlet_domain::Prompts for Layered {
            fn render(&self, key: PromptKey, vars: &PromptVars) -> Rendered {
                self.0.render(key, vars)
            }
            fn data(&self, path: &str) -> Option<&str> {
                self.0.data(path)
            }
            fn data_paths(&self, prefix: &str) -> Vec<&str> {
                self.0.data_paths(prefix)
            }
            fn data_layered(&self, layers: &Layers, path: &str) -> Option<std::borrow::Cow<'_, str>> {
                let text = self.0.data(path)?;
                Some(match path {
                    Settings::RETRIEVAL if layers == [(3, "v".repeat(64))] => {
                        std::borrow::Cow::Owned(text.replace("search_limit = 64", "search_limit = 3"))
                    }
                    _ => std::borrow::Cow::Borrowed(text),
                })
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let b = briefs(dir.path()).with_prompts(Arc::new(Layered(kordlet_kit::Kit::load_embedded())));
        let builtin = Settings::builtin();
        let plain = job("implement");
        assert_eq!(*b.settings_for(plain.as_object().unwrap()), builtin);
        assert!(matches!(
            b.settings_for(plain.as_object().unwrap()),
            std::borrow::Cow::Borrowed(_)
        ));
        let mut on_kit = job("implement");
        on_kit["kit_layers"] = json!(["L0", format!("L3:{}", "v".repeat(64))]);
        let settings = b.settings_for(on_kit.as_object().unwrap());
        assert_eq!(settings.search_limit, 3);
        assert_eq!(
            Settings {
                search_limit: builtin.search_limit,
                ..settings.into_owned()
            },
            builtin
        );
        for bad in [
            json!(["L0"]),
            json!(["L0", "L9:x"]),
            json!(["L3"]),
            json!("L3:x"),
            json!([3]),
        ] {
            let mut j = job("implement");
            j["kit_layers"] = bad.clone();
            assert_eq!(*b.settings_for(j.as_object().unwrap()), builtin, "{bad}");
        }
    }

    #[test]
    fn jobs_without_an_agent_session_or_a_project_are_left_exactly_as_they_were() {
        let dir = tempfile::tempdir().unwrap();
        let b = briefs(dir.path());
        for stage in ["test", "merge", "deploy"] {
            let mut j = job(stage);
            b.attach(&mut j, None);
            assert_eq!(j, job(stage), "{stage}");
        }
        let mut evidence = job("answer");
        evidence["evidence_only"] = json!(true);
        let before = evidence.clone();
        b.attach(&mut evidence, None);
        assert_eq!(evidence, before, "a context-only answer carries no memory");
        let mut nameless = job("plan");
        nameless["project"] = json!("");
        let before = nameless.clone();
        b.attach(&mut nameless, None);
        assert_eq!(nameless, before);
    }

    #[test]
    fn the_principal_is_the_jobs_own_scope() {
        let j = job("plan");
        let p = principal_of(j.as_object().unwrap(), None).unwrap();
        assert_eq!(
            p,
            Principal::Session {
                project: "demo".into(),
                machine: "mac".into(),
                target: "demo#main".into(),
                task: "run-1".into(),
                grants: vec![],
            }
        );
        let carded = principal_of(j.as_object().unwrap(), Some("card-9")).unwrap();
        assert!(matches!(carded, Principal::Session { task, .. } if task == "card-9"));
        assert!(query_of(j.as_object().unwrap()).starts_with("plan\nCSV export\nMake"));
    }

    fn envelope(seq: i64, kind: &str, run_id: Option<&str>, data: Value) -> kordlet_types::Envelope {
        kordlet_types::Envelope {
            seq,
            v1_cursor: Some(seq),
            id: format!("e{seq}"),
            ts: TsUs(seq * 1_000_000),
            stream: "run:run-1".into(),
            stream_rev: seq,
            kind: kind.into(),
            ver: 1,
            actor: "system".into(),
            cause: None,
            corr: None,
            epoch: 1,
            payload: json!({"run_id": run_id, "data": data}),
            payload_sha256: [0; 32],
            prev_hash: [0; 32],
            hash: [0; 32],
        }
    }

    #[test]
    fn the_journals_closed_phases_become_scoped_episodes_and_a_workers_observation_populates_the_atlas_once() {
        use kordlet_domain::entities::{card, run, step};
        let dir = tempfile::tempdir().unwrap();
        let memory = Memory::new(kordlet_memory::schema::open(&dir.path().join("memory.db")).unwrap());
        let mut view = kordlet_domain::view::MemView::new();
        view.put(&run::Run::from_v1(&json!({"id": "run-1", "project": "demo", "status": "completed"})).unwrap());
        view.put(&card::Card::from_v1(&json!({"id": "card-1", "project": "demo", "lane": "done"})).unwrap());
        let (root, src) = ("a".repeat(40), "b".repeat(40));
        view.put(
            &step::Step::from_v1(
                &json!({"id": "s1", "run_id": "run-1", "project": "demo", "stage": "test",
                "status": "succeeded", "result": {"ok": true, "summary": "private test output",
                    "data": {"atlas": {"head": "1".repeat(40), "subtrees": [
                        {"path": ".", "tree": root, "entries": ["src/", "README.md"]},
                        {"path": "src", "tree": src, "entries": ["lib.rs"]}]}}}}),
            )
            .unwrap(),
        );
        let batch = vec![
            envelope(
                10,
                "job.succeeded",
                Some("run-1"),
                json!({"job_id": "s1", "stage": "test", "summary": "private"}),
            ),
            envelope(
                11,
                "run.completed",
                Some("run-1"),
                json!({"summary": "private run summary"}),
            ),
            envelope(12, "card.completed", Some("run-1"), json!({"card_id": "card-1"})),
            envelope(13, "run.failed", Some("run-unknown"), json!({})),
        ];
        // An implement step's result never feeds the atlas, whatever its data says.
        view.put(
            &step::Step::from_v1(
                &json!({"id": "s0", "run_id": "run-1", "project": "demo", "stage": "implement",
                "status": "succeeded", "result": {"ok": true, "data": {"atlas": {"head": "2".repeat(40),
                    "subtrees": [{"path": "evil", "tree": "c".repeat(40), "entries": ["injected"]}]}}}}),
            )
            .unwrap(),
        );
        let mut batch = batch;
        batch.insert(
            0,
            envelope(
                9,
                "job.succeeded",
                Some("run-1"),
                json!({"job_id": "s0", "stage": "implement"}),
            ),
        );
        assert_eq!(write_batch(&memory, &view, &batch).unwrap(), 4);
        assert_eq!(
            write_batch(&memory, &view, &batch).unwrap(),
            0,
            "a batch read again writes nothing twice"
        );
        assert!(kordlet_memory::atlas::lookup(memory.conn(), "demo", "evil", &"c".repeat(40)).is_none());
        let conn = memory.conn();
        let (n, texts): (i64, String) = conn
            .query_row(
                "SELECT count(*), group_concat(summary || refs) FROM episodes WHERE project = 'demo'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(n, 4);
        assert!(!texts.contains("private"), "{texts}");
        assert_eq!(kordlet_memory::episodes::watermark(conn).unwrap(), 13);
        assert_eq!(
            kordlet_memory::atlas::lookup(conn, "demo", "src", &src).as_deref(),
            Some("src: files lib.rs")
        );
        assert_eq!(
            kordlet_memory::atlas::lookup(conn, "demo", ".", &root).as_deref(),
            Some(".: directories src/; files README.md")
        );
    }

    /// A sink over a real `memory.db` whose writes fail while `fail` is set, recording the events it wrote.
    struct Flaky {
        inner: LiveSink,
        fail: std::sync::atomic::AtomicUsize,
    }

    impl EpisodeSink for Flaky {
        fn watermark(&self, head: i64) -> Result<i64, String> {
            self.inner.watermark(head)
        }
        fn write(&self, batch: &[kordlet_types::Envelope]) -> Result<usize, String> {
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                self.fail.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                return Err("disk full".into());
            }
            self.inner.write(batch)
        }
        fn set_watermark(&self, seq: i64) -> Result<i64, String> {
            self.inner.set_watermark(seq)
        }
    }

    fn journal(n: i64) -> Vec<kordlet_types::Envelope> {
        (1..=n)
            .map(|seq| envelope(seq, "run.completed", Some(&format!("run-{seq}")), json!({})))
            .collect()
    }

    fn sink(dir: &std::path::Path, n: i64, fail: usize) -> Arc<Flaky> {
        let mut view = kordlet_domain::view::MemView::new();
        for seq in 1..=n {
            let run = json!({"id": format!("run-{seq}"), "project": "demo", "status": "completed"});
            view.put(&kordlet_domain::entities::run::Run::from_v1(&run).unwrap());
        }
        let memory = Memory::new(kordlet_memory::schema::open(&dir.join("memory.db")).unwrap());
        Arc::new(Flaky {
            inner: LiveSink::new(memory, Arc::new(view)),
            fail: std::sync::atomic::AtomicUsize::new(fail),
        })
    }

    fn episodes(dir: &std::path::Path) -> Vec<String> {
        let conn = kordlet_memory::schema::open(&dir.join("memory.db")).unwrap();
        let mut stmt = conn.prepare("SELECT id FROM episodes ORDER BY at_us").unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// How a pass's subscription ends after its events.
    #[derive(Clone, Copy)]
    enum End {
        /// The stream ends at once.
        Ends,
        /// The bus says the subscriber lagged.
        Lags,
        /// Nothing comes for longer than the writer lingers, then the stream lags.
        Lingers,
    }

    type Items = std::pin::Pin<Box<dyn futures_util::Stream<Item = StreamItem> + Send>>;

    /// Runs the writer over `passes`: each subscription answers the journal after its `from`, cut at the pass's end,
    /// then ends as the pass says; `None` once the passes are used. Answers the `from`s it was asked and the batches
    /// reported skipped.
    async fn run(
        sink: Arc<Flaky>,
        head: i64,
        passes: Vec<(i64, End)>,
        all: Vec<kordlet_types::Envelope>,
    ) -> (Vec<i64>, Vec<(i64, i64)>) {
        use futures_util::StreamExt;
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = asked.clone();
        let mut passes = passes.into_iter();
        // The journal's head: `head` when the writer first looks (its first enable), the last event after that.
        let last = all.last().map_or(0, |e| e.seq).max(head);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let subscribe = move |from: i64| -> Option<Items> {
            seen.lock().unwrap().push(from);
            let (upto, end) = passes.next()?;
            let items: Vec<StreamItem> = all
                .iter()
                .filter(|e| e.seq > from && e.seq <= upto)
                .map(|e| StreamItem::Event(Arc::new(e.clone())))
                .collect();
            let head = futures_util::stream::iter(items);
            Some(match end {
                End::Ends => head.boxed(),
                End::Lags => head
                    .chain(futures_util::stream::iter([StreamItem::Resync { last_seq: upto }]))
                    .boxed(),
                End::Lingers => head
                    .chain(futures_util::stream::once(async move {
                        tokio::time::sleep(EPISODE_LINGER * 3).await;
                        StreamItem::Resync { last_seq: upto }
                    }))
                    .boxed(),
            })
        };
        let skipped = Arc::new(Mutex::new(Vec::new()));
        let noted = skipped.clone();
        let sink: Arc<dyn EpisodeSink> = sink;
        follow(
            sink,
            move || {
                if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    head
                } else {
                    last
                }
            },
            subscribe,
            move |from, to, _: &str| noted.lock().unwrap().push((from, to)),
            std::time::Duration::from_millis(1),
        )
        .await;
        let asked = asked.lock().unwrap().clone();
        let skipped = skipped.lock().unwrap().clone();
        (asked, skipped)
    }

    #[tokio::test]
    async fn a_failed_batch_is_read_again_from_the_stored_watermark_and_nothing_is_lost() {
        let dir = tempfile::tempdir().unwrap();
        let all = journal(6);
        // The first write fails: the pass ends, the next subscribes again from the stored watermark (0), not after it.
        let passes = vec![(3, End::Ends), (6, End::Ends), (6, End::Ends)];
        let (asked, skipped) = run(sink(dir.path(), 6, 1), 0, passes, all).await;
        assert_eq!(asked, [0, 0, 6, 6]);
        assert!(skipped.is_empty());
        assert_eq!(episodes(dir.path()), ["E-1", "E-2", "E-3", "E-4", "E-5", "E-6"]);
    }

    #[tokio::test]
    async fn a_lagged_subscription_resumes_from_the_watermark_and_first_enable_starts_at_the_head() {
        let dir = tempfile::tempdir().unwrap();
        let all = journal(8);
        // First enable with the journal at 2: the history before is not backfilled.
        let (asked, _) = run(sink(dir.path(), 8, 0), 2, vec![(5, End::Lags), (8, End::Ends)], all).await;
        assert_eq!(asked, [2, 5, 8]);
        assert_eq!(episodes(dir.path()), ["E-3", "E-4", "E-5", "E-6", "E-7", "E-8"]);
    }

    #[tokio::test]
    async fn a_batch_that_keeps_failing_is_skipped_once_reported_and_the_writer_goes_on() {
        let dir = tempfile::tempdir().unwrap();
        let all = journal(6);
        let mut passes = vec![(3, End::Ends); MAX_BATCH_FAILURES as usize];
        passes.extend([(6, End::Ends), (6, End::Ends)]);
        let (asked, skipped) = run(sink(dir.path(), 6, MAX_BATCH_FAILURES as usize), 0, passes, all).await;
        assert_eq!(asked, [0, 0, 0, 0, 0, 3, 6, 6]);
        assert_eq!(skipped, [(1, 3)], "reported once, with the batch's sequences");
        assert_eq!(episodes(dir.path()), ["E-4", "E-5", "E-6"]);
        let e = skipped_event(1, 3, "disk full");
        assert_eq!(e.event.kind_name(), "memory.episodes_skipped");
    }

    #[tokio::test]
    async fn a_watermark_ahead_of_the_journal_is_set_back_to_the_head() {
        let dir = tempfile::tempdir().unwrap();
        let s = sink(dir.path(), 4, 0);
        s.set_watermark(9).unwrap();
        let (asked, _) = run(s, 2, vec![(4, End::Ends)], journal(4)).await;
        assert_eq!(asked, [2, 4], "subscribed from the head, not from 9");
        assert_eq!(episodes(dir.path()), ["E-3", "E-4"]);
    }

    #[tokio::test]
    async fn a_full_batch_is_written_at_once_and_a_quiet_stream_after_the_linger() {
        let dir = tempfile::tempdir().unwrap();
        let n = EPISODE_BATCH as i64 + 4;
        let (asked, _) = run(sink(dir.path(), n, 0), 0, vec![(n, End::Lingers)], journal(n)).await;
        assert_eq!(asked, [0, n]);
        assert_eq!(episodes(dir.path()).len(), n as usize);
    }

    /// A reader model on a fixed provider that records what it was asked.
    struct Reader {
        provider: &'static str,
        asked: Mutex<Vec<String>>,
        fail_after: usize,
    }

    impl AtlasModel for Reader {
        fn provider(&self) -> String {
            self.provider.to_string()
        }
        fn ask(&self, prompt: &str, schema: Value) -> Result<Value, String> {
            assert_eq!(schema, kordlet_memory::atlas::reader_schema());
            let mut asked = self.asked.lock().unwrap();
            asked.push(prompt.to_string());
            if asked.len() > self.fail_after {
                return Err("the model call x failed (runtime)".into());
            }
            Ok(json!({"summary": format!("Summary {}", asked.len())}))
        }
    }

    // P6-04 with model calls on a worker's login: the reader summarises the structural entries of an observation, one
    // call each, only with a provider on the project's privacy list; a failed call ends the pass and leaves the rest
    // structural, and the next observation reads only what is still structural. An unknown project has an empty list.
    #[test]
    fn the_atlas_reader_reads_only_on_the_privacy_list_and_only_what_is_still_structural() {
        let dir = tempfile::tempdir().unwrap();
        let memory = Memory::new(kordlet_memory::schema::open(&dir.path().join("memory.db")).unwrap());
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        let seen = kordlet_memory::atlas::observation(&json!({"head": "1".repeat(40), "subtrees": [
            {"path": ".", "tree": a, "entries": ["src/", "README.md"]},
            {"path": "src", "tree": b, "entries": ["lib.rs"]}]}))
        .unwrap();
        kordlet_memory::atlas::observe(memory.conn(), "demo", &seen, None, 1).unwrap();
        let now = || 2;
        let reader = |provider, fail_after| Reader {
            provider,
            asked: Mutex::new(Vec::new()),
            fail_after,
        };
        let off_list = reader("codex", usize::MAX);
        let privacy = vec!["claude".to_string()];
        assert_eq!(
            read_atlas(&memory, "demo", &privacy, &seen, &off_list, &now).unwrap(),
            0
        );
        assert!(
            off_list.asked.lock().unwrap().is_empty(),
            "a provider off the list reads nothing"
        );
        let flaky = reader("claude", 1);
        assert_eq!(read_atlas(&memory, "demo", &privacy, &seen, &flaky, &now).unwrap(), 1);
        assert_eq!(flaky.asked.lock().unwrap().len(), 2, "the failed call ended the pass");
        assert!(flaky.asked.lock().unwrap()[0].contains("<<<NAMES\nsrc/\nREADME.md\nNAMES>>>"));
        let lookup = |path: &str, tree: &str| kordlet_memory::atlas::lookup(memory.conn(), "demo", path, tree);
        assert_eq!(lookup(".", &a).as_deref(), Some("Summary 1"));
        assert_eq!(lookup("src", &b).as_deref(), Some("src: files lib.rs"));
        let steady = reader("claude", usize::MAX);
        assert_eq!(read_atlas(&memory, "demo", &privacy, &seen, &steady, &now).unwrap(), 1);
        assert_eq!(steady.asked.lock().unwrap().len(), 1, "only what was still structural");
        assert_eq!(lookup("src", &b).as_deref(), Some("Summary 1"));
        let empty = kordlet_domain::view::MemView::new();
        assert!(atlas_privacy(&empty, &kordlet_domain::config::Config::default(), "demo").is_empty());
    }
}
