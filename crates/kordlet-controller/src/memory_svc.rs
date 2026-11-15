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
//! With the flag off, or when `memory.db` does not open, the service does not run, [`attach_brief`] changes nothing,
//! nothing is consolidated and every prompt is exactly what it was.

use std::sync::{Arc, Mutex};

use kordlet_domain::View;
use kordlet_memory::acl::Principal;
use kordlet_memory::asof::AsOf;
use kordlet_memory::compile::{Settings, compile};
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
}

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
        }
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
        let compiled = compile(
            &self.memory(),
            &principal,
            &settings,
            &query_of(map),
            AsOf::now(self.clock.now().0),
            &credit::session_key(&step, attempt),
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
/// `consolidator` role; without one it runs its deterministic steps only and says why.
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
    // A provider the owner configured for the `consolidator` role (`model_providers`); without one, as before, the
    // deterministic steps only. Its turns block on this runtime from the consolidator's blocking task.
    let model = crate::consolidator::configured_model(
        &deps.config.domain,
        &deps.grant,
        Some(tokio::runtime::Handle::current()),
    );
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
    let briefs = Arc::new(Briefs::new(memory, settings, deps.clock.clone()).with_prompts(deps.prompts.clone()));
    let handle = deps.handle.clone();
    let state = briefs.clone();
    let cards = consolidation(deps, &path);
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
}
