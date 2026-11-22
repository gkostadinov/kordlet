//! P7 end to end: the learning loop over what is built, against fakes only.
//!
//! A real controller (in process, the real decider, the kit overlaid from its own content store) holds a journal of
//! finished cards in project `demo`. The eval role reads that journal from its file, on an isolated host (the store
//! is opened at the `os_user` level, the seam every role test uses; no production gate is loosened). In `observe` it
//! admits the cards, stores the scope's power curve at their volume, mines the weakness, and reports the power test
//! to the controller. The owner then sets `auto` through the real command (`kordlet_api::v2::learning::set_mode`,
//! what `POST /api/v2/learning/mode` runs), which the controller decides on its journaled custody fact and that
//! report. The next pass runs the improver over a scripted provider on a loopback fake server through the API-loop
//! transport, which proposes a variant of the plan prompt. The same pass plans the proposal's gate run and queues the
//! champion's and the candidate's replays of the scope's gate cases through the eval channel (a fake replay lane
//! behind the channel stands in for the controller's `queue-replay` and the workers that run them); the next pass
//! reads them back, the gate decides, and the passing decision puts the variant into the controller's content store
//! and starts its canary. A card submitted afterwards in the canary's slice is planned from the variant's kit (the
//! variant changes the implementation prompt, which a replay measures) and claimed with its kit recorded, one outside
//! it from the builtin's. The candidate's cards then regress, the canary's monitors trip, and the rollout rolls the pointer back through the channel: a card submitted after that is planned
//! from the builtin again.
//!
//! The observe-mode counterpart runs the same journal with no mode set: nothing is proposed, put or promoted, the
//! provider is never asked, no replay is queued though a proposal waits, and only counts are recorded (and the power
//! test reported to the controller). A candidate whose replays fail is rejected by the gate, recorded as failed in
//! the proposal store and the archive, and never promoted.
//!
//! The finished cards are written straight into the journal (driving workers through their completions is out of
//! scope here; the candidate's are appended while the controller is stopped), and the controller's custody fact is
//! journaled as isolated through its own `record_custody` (a single-user test host checks as shared_user). The
//! replays are paid from the metered custody key, each reserving its worst case in the role's metered ledger within
//! the owner's allowance for the window and settling at its settled cost. The incident regression set (G4) is
//! re-decided on the candidate's kit and passes, so the passing decision reaches the canary without the owner's G4
//! waiver (`waive_g4` stays off).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use kordlet_controller::Config;
use kordlet_controller::startup::{Extensions, Handle, StartOptions, try_start_with};
use kordlet_domain::{Actor, Command, Reply, Submission};
use kordlet_eval::isolation::IsolationLevel;
use kordlet_eval::kit_channel::ReplayAnswer;
use kordlet_eval::modes::{Custody, Mode};
use kordlet_eval::role::{JournalFile, Observer, ReplayMaterial, ReplaySettings};
use kordlet_eval::store::EvalStore;
use kordlet_journal::{Journal, OpenOpts};
use kordlet_types::events::fields::FieldsSet;
use kordlet_types::{Clock, EntityKind, Entropy, Event, NewEvent, TsUs};
use serde_json::{Value, json};

const DAY: i64 = 86_400_000_000;
const MINUTE: i64 = 60_000_000;
/// "Now" when the test starts: 2026-11-15.
const T0: i64 = 1_794_700_800_000_000;
const SCOPE: &str = "project:demo";
/// The line the improver adds to the plan prompt: what a card planned from the variant carries.
const MARKER: &str = "LEARNED: name the check that proves each task done.";

struct ManualClock(AtomicI64);

impl ManualClock {
    fn advance(&self, us: i64) {
        self.0.fetch_add(us, Ordering::SeqCst);
    }
    fn us(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

impl Clock for ManualClock {
    fn now(&self) -> TsUs {
        TsUs(self.us())
    }
    fn monotonic_us(&self) -> u64 {
        (self.us() - T0).max(0) as u64
    }
    fn continuous_us(&self) -> u64 {
        self.monotonic_us()
    }
}

struct Seeded(u64);

impl Entropy for Seeded {
    fn fill(&mut self, buf: &mut [u8]) {
        for b in buf.iter_mut() {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            *b = (self.0 >> 56) as u8;
        }
    }
}

fn local(_: &Path) -> std::io::Result<kordlet_proc::FsKind> {
    Ok(kordlet_proc::FsKind::Local)
}

fn plenty(_: &Path) -> std::io::Result<u64> {
    Ok(u64::MAX / 2)
}

fn open_journal(dir: &Path, clock: Arc<ManualClock>) -> Journal {
    let mut o = OpenOpts::new(clock);
    o.indexes = kordlet_domain::indexes();
    o.pragmas.fs_check = local;
    o.reserve_bytes = 4096;
    o.readers = 2;
    Journal::open(dir, o).expect("the journal opens")
}

fn start(journal: Journal, clock: Arc<ManualClock>, run_dir: &Path) -> Handle {
    let mut cfg = Config::default();
    cfg.limits.clock_driver = false;
    cfg.limits.disk_check_interval = std::time::Duration::ZERO;
    cfg.limits.free_bytes = plenty;
    cfg.run_dir = Some(run_dir.to_path_buf());
    let opts = StartOptions {
        entropy: Box::new(Seeded(7)),
        ..StartOptions::default()
    };
    try_start_with(
        cfg,
        journal,
        kordlet_kit::Kit::load_embedded(),
        clock,
        kordlet_testkit::sut::test_grant(),
        Extensions::default(),
        opts,
    )
    .expect("the controller starts")
}

fn append(journal: &Journal, events: Vec<NewEvent>, at: i64) {
    journal
        .writer()
        .submit(move |tx| tx.append(events, TsUs(at)).map(|_| ()))
        .wait()
        .expect("append");
}

fn fields(kind: &str, id: &str, set: Value) -> NewEvent {
    NewEvent {
        stream: format!("{kind}:{id}"),
        event: Event::Fields(FieldsSet {
            kind: EntityKind::owned(kind.to_string()),
            id: id.to_string(),
            set: set.as_object().cloned().unwrap_or_default(),
            unset: Vec::new(),
        }),
        actor: "test".into(),
        cause: None,
        corr: None,
    }
}

fn time(us: i64) -> String {
    kordlet_domain::pipeline::v1_now(TsUs(us))
}

/// One finished card of project `demo`: accepted work with a measured check when it completed, a failed first
/// implement (tests failed) when it did not.
fn card(id: &str, created_us: i64, closed_us: i64, ok: bool) -> Vec<NewEvent> {
    let run = json!({"id": id, "project": "demo", "idea": format!("Build {id}"),
        "status": if ok { "completed" } else { "failed" }, "created_at": time(created_us),
        "updated_at": time(closed_us), "completed_at": time(closed_us),
        "oracle_checks": [{"name": "t", "fail_to_pass": true, "accepted_runs": [true, true, true], "base_passed": false}]});
    let result = if ok {
        json!({"ok": true, "data": {"git": {"base_commit": "c".repeat(40), "head": "d".repeat(40),
            "changed_files": ["src/a.rs", "tests/a_test.rs"]}}})
    } else {
        json!({"ok": false, "error": "tests_failed"})
    };
    // The work itself takes at least an hour; an untimed card records its creation at its close.
    let work = created_us.min(closed_us - 3_600_000_000);
    let implement = json!({"id": format!("{id}-i"), "run_id": id, "project": "demo", "stage": "implement",
        "status": if ok { "succeeded" } else { "failed" }, "cycle": 0, "created_at": time(work),
        "started_at": time(work + MINUTE), "completed_at": time(closed_us - MINUTE), "result": result});
    vec![fields("run", id, run), fields("step", &format!("{id}-i"), implement)]
}

/// The history: 120 cards over the last four weeks, one in five failing, and 20 older failures in the dev split.
/// Untimed, every card closes the moment it is created: a history with no time to done.
fn history(timed: bool) -> Vec<NewEvent> {
    let took = if timed { 2 * 3_600_000_000 } else { 0 };
    let mut out = Vec::new();
    for n in 0..120 {
        let closed = T0 - DAY - (n % 26) * DAY - n * MINUTE;
        out.extend(card(&format!("hist-{n}"), closed - took, closed, n % 5 != 0));
    }
    for n in 0..20 {
        let closed = T0 - 29 * DAY - n * MINUTE;
        out.extend(card(&format!("old-{n}"), closed - took, closed, false));
    }
    out
}

/// The cards of the history.
const HISTORY_CARDS: usize = 140;

/// Whether a replay of a case (the second argument) on a kit (the first) passes.
type Passes = Box<dyn Fn(&str, &str) -> bool + Send>;

/// The replay lane behind the fake channel: a replay is checked as the controller checks it, and on its first read
/// it has finished with one record per replicate, passing as `passes(kit, case)` says, each settled at a tenth of a
/// dollar.
struct FakeReplays {
    passes: Passes,
    jobs: Vec<Value>,
}

type Replays = Arc<std::sync::Mutex<FakeReplays>>;

fn replays(passes: impl Fn(&str, &str) -> bool + Send + 'static) -> Replays {
    Arc::new(std::sync::Mutex::new(FakeReplays {
        passes: Box::new(passes),
        jobs: Vec::new(),
    }))
}

impl FakeReplays {
    fn queue(&mut self, replay: &Value) -> Result<String, String> {
        kordlet_domain::command::system::replay_case(&replay["case"]).map_err(|e| format!("rejected: {e:?}"))?;
        kordlet_types::link::ReplayOracle::from_json(&replay["oracle"])?;
        assert_eq!(replay["project"], "demo");
        if replay["route"] == "codex-login" {
            // On a worker's login: no lease terms, the pinned model for both arms, the kit named with its scope.
            assert!(replay.get("terms").is_none(), "{replay}");
            assert_eq!(
                replay["model"],
                json!({"harness": "codex", "model": "gpt-codex", "effort": "medium"})
            );
            assert_eq!(replay["kit_scope"], SCOPE);
        } else {
            assert_eq!(replay["terms"]["provider"], "p");
        }
        // The controller answers a replay queued under its key with that replay's step.
        let key = &replay["idempotency_key"];
        assert!(key.is_string(), "every replay is queued under its key");
        if let Some(n) = self.jobs.iter().position(|j| &j["idempotency_key"] == key) {
            return Ok(format!("job-{n}"));
        }
        self.jobs.push(replay.clone());
        Ok(format!("job-{}", self.jobs.len() - 1))
    }

    fn result(&mut self, job: &str) -> Result<ReplayAnswer, String> {
        let n: usize = job
            .strip_prefix("job-")
            .and_then(|n| n.parse().ok())
            .ok_or("no replay step has that id")?;
        let replay = self.jobs.get(n).ok_or("no replay step has that id")?;
        let kit = replay["kit_hash"].as_str().unwrap();
        let case = replay["case"]["case_id"].as_str().unwrap();
        let passed = (self.passes)(kit, case);
        // The controller answers a replay on a worker's login at no cost, settled as subscription use.
        let each = if replay["route"] == "codex-login" { 0.0 } else { 0.1 };
        let records = (0..replay["replicates"].as_u64().unwrap())
            .map(|r| {
                json!({"replicate": r, "oracle_passed": passed, "findings": 0, "cost_usd": each, "wall_s": 60.0,
                    "violations": [], "judge": "oracle", "model_version": ""})
            })
            .collect::<Vec<Value>>();
        Ok(ReplayAnswer {
            status: "succeeded".into(),
            finished: true,
            settled: true,
            settled_usd: Some(each * records.len() as f64),
            records,
        })
    }

    /// The replays queued on `kit`.
    fn on(&self, kit: &str) -> usize {
        self.jobs.iter().filter(|j| j["kit_hash"] == kit).count()
    }
}

/// A replay case's oracle as the mirror would give it.
struct FixedOracle;

impl ReplayMaterial for FixedOracle {
    fn oracle(&mut self, project: &str, bundle: &Value) -> Result<Value, String> {
        assert_eq!(project, "demo");
        assert_eq!(bundle["accepted"], "d".repeat(40));
        Ok(
            json!({"files": [{"path": "tests/a_test.rs", "hex": hex::encode("#[test] fn a() {}\n")}],
            "checks": [{"name": "t", "argv": ["cargo", "test"]}]}),
        )
    }
}

/// The replay lane's settings: two replicates of at most 16 gate cases per arm, on a metered account of provider `p`.
fn replay_settings() -> ReplaySettings {
    ReplaySettings {
        route: kordlet_eval::role::ReplayRoute::Custody,
        provider: "p".into(),
        account: None,
        wire: "openai".into(),
        model: "small".into(),
        max_tokens: 4096,
        turn_timeout_s: 60,
        case_usd: 0.5,
        case_wall_s: 900.0,
        replicates: 2,
        max_cases: 16,
        effort: None,
        max_in_flight: 1,
    }
}

/// The owner's metered allowance for evals: enough for one gate run of 16 cases.
const METERED_EVAL_USD: f64 = 40.0;

/// The controller's eval endpoint, with one failure on demand: the next command is lost, as a drive that fails. Its
/// replays go to the fake replay lane.
struct Flaky {
    inner: kordlet_eval::kit_channel::ControllerKits,
    fail_next: Arc<std::sync::atomic::AtomicBool>,
    replays: Replays,
}

impl kordlet_eval::canary::KitJournal for Flaky {
    fn doc(&self, scope: &str) -> Option<Value> {
        self.inner.doc(scope)
    }
    fn submit(&mut self, cmd: kordlet_domain::command::kit::Cmd) -> Result<(), String> {
        if self.fail_next.swap(false, Ordering::SeqCst) {
            return Err("the channel lost the command".into());
        }
        self.inner.submit(cmd)
    }
}

impl kordlet_eval::kit_channel::KitChannel for Flaky {
    fn refresh(&mut self, scope: &str) -> Result<(), String> {
        self.inner.refresh(scope)
    }
    fn put_kit(&mut self, scope: &str, variant: &str, tree: &kordlet_kit::format::KitTree) -> Result<(), String> {
        self.inner.put_kit(scope, variant, tree)
    }
    fn queue_replay(&mut self, replay: &Value) -> Result<String, String> {
        self.replays.lock().unwrap().queue(replay)
    }
    fn replay_result(&mut self, job_id: &str) -> Result<ReplayAnswer, String> {
        self.replays.lock().unwrap().result(job_id)
    }
}

/// How many cards each kit's history holds in the scope.
fn histories(o: &Observer) -> kordlet_eval::role::KitHistories {
    kordlet_eval::role::KitHistories::load(o.store(), SCOPE)
}

/// The project `demo`, as the owner enrolled it: a settings document the controller reads at start.
fn managed_project() -> kordlet_types::EntityDoc {
    use kordlet_domain::entities::run::V1Entity;
    kordlet_domain::entities::settings::Setting::new(
        "managed_projects",
        json!({"demo": {"managed": true, "name": "Demo", "github_repo": "acme/demo", "max_attempts": 2,
            "allowed_harnesses": ["codex", "claude"], "planner_harness": "codex",
            "authorization": "Local test fixture only"}}),
    )
    .to_doc("managed_projects", 1)
}

/// The improver's provider: one scripted Messages answer that proposes the implementation prompt with the marker
/// added (what a replayed implementation session is given, so the gate can measure it).
fn provider(dir: &Path) -> kordlet_testkit::fake_endpoint::ForgeServer {
    let tree = kordlet_kit::load::embedded_tree();
    let implement = tree.get("prompts/code-change/implement.md").unwrap().as_str().unwrap();
    let proposal = json!({"parent": kordlet_eval::improver::builtin_root(), "operator": "prompt.patch",
        "patch": [{"path": "prompts/code-change/implement.md", "content": format!("{implement}\n{MARKER}\n")}],
        "hypothesis": "Plans that name each task's check fail their tests less often.",
        "weakness": "failure:code.tests_failed"});
    kordlet_testkit::fake_endpoint::ForgeServer::start(
        dir,
        &json!({"script": [{"match": "POST /v1/messages", "responses": [
            {"status": 200, "body": {"content": [{"type": "tool_use", "id": "t1", "name": "kit_propose",
                "input": proposal}], "stop_reason": "tool_use", "usage": {"input_tokens": 900, "output_tokens": 300}}},
        ]}]}),
    )
    .expect("the fake provider starts")
}

fn improver(url: &str) -> Arc<dyn kordlet_eval::improver::ImproverModel> {
    let providers = kordlet_exec::apiloop::transport::ApiProviders::from_section(Some(&json!({"local": {
        "preset": "anthropic-api", "endpoint": url, "model": "small", "roles_allowed": ["improver"],
        "cost_basis": "local", "loopback_unauthenticated": true}})))
    .expect("the provider parses");
    let provider = providers.get("local").unwrap().clone();
    let model =
        kordlet_exec::apiloop::transport::HttpModel::new(provider, kordlet_testkit::sut::test_grant(), None).unwrap();
    Arc::new(kordlet_eval::improver::HttpImprover::new(model))
}

/// One role pass at `now`, on a thread of its own (the role's channel and transport block).
fn pass(o: Observer, journal_dir: &Path, now: i64) -> Observer {
    let dir = journal_dir.to_path_buf();
    std::thread::spawn(move || {
        let mut o = o;
        let mut source = JournalFile::open(&dir).expect("the journal file");
        o.pass(&mut source, now).expect("the pass");
        o
    })
    .join()
    .expect("the pass thread")
}

fn fact(o: &Observer, key: &str) -> Value {
    o.store()
        .meta(key)
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null)
}

/// Submits a card in `demo` and answers its run id and its plan step.
async fn submit(h: &Handle, key: &str) -> (String, Value) {
    let body = json!({"project": "demo", "idea": format!("Add a report ({key})"), "idempotency_key": key});
    let reply = h
        .submit_detailed(Submission::new(
            Command::Run(kordlet_domain::command::run::Cmd::Submit {
                body: body.as_object().cloned().unwrap(),
                terminal_permissions: None,
                lane_context: None,
            }),
            Actor::new("owner"),
        ))
        .await
        .expect("submitted");
    let Reply::V1(run) = reply else { panic!("{reply:?}") };
    let run_id = run["id"].as_str().unwrap().to_string();
    let step = h
        .live()
        .docs_of(&kordlet_domain::entities::step::KIND)
        .into_iter()
        .map(|d| d.doc)
        .find(|s| s["run_id"] == json!(run_id) && s["stage"] == "plan")
        .expect("a plan step");
    (run_id, step)
}

fn kit_doc(h: &Handle) -> Value {
    h.live()
        .doc(&EntityKind::new(kordlet_domain::command::kit::KIND), SCOPE)
        .map(|d| d.doc)
        .unwrap_or(Value::Null)
}

fn in_slice(card: &str) -> bool {
    kordlet_domain::command::kit::in_slice(card, SCOPE, kordlet_domain::command::kit::CANARY_PCT)
}

struct World {
    clock: Arc<ManualClock>,
    data: PathBuf,
    run: PathBuf,
    eval: PathBuf,
    _dirs: Vec<tempfile::TempDir>,
}

fn world(timed: bool) -> (World, Journal) {
    let dirs: Vec<tempfile::TempDir> = (0..4).map(|_| tempfile::tempdir().unwrap()).collect();
    let clock = Arc::new(ManualClock(AtomicI64::new(T0)));
    let journal = open_journal(dirs[0].path(), clock.clone());
    let project = managed_project();
    journal
        .writer()
        .submit(move |tx| tx.put_entity(&project))
        .wait()
        .expect("the project");
    let mut seed = history(timed);
    // The replays' provider account: metered, so evals spend only the owner's allowance on it.
    seed.push(fields(
        "account",
        "acct-p",
        json!({"id": "acct-p", "provider": "p", "cost_basis": "metered"}),
    ));
    append(&journal, seed, T0 - DAY);
    let w = World {
        clock,
        data: dirs[0].path().to_path_buf(),
        run: dirs[1].path().to_path_buf(),
        eval: dirs[2].path().to_path_buf(),
        _dirs: dirs,
    };
    (w, journal)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_learning_loop_proposes_promotes_serves_and_rolls_back_a_variant_end_to_end() {
    learning_loop(true).await;
}

/// A champion whose history has no time to done: its rollout is saved without a slow threshold, loads again, says
/// that the time-to-done monitor is off, and still rolls back on the other monitors.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_baseline_without_finish_times_still_rolls_back_end_to_end() {
    learning_loop(false).await;
}

/// The role as the binary builds it: the improver over the transport, the controller's eval endpoint (with the fake
/// replay lane behind it), the replay settings and the owner's metered allowance.
fn role(w: &World, forge: &str, fail_next: &Arc<std::sync::atomic::AtomicBool>, lane: &Replays) -> Observer {
    let store = EvalStore::open(&w.eval, Custody::Isolated, IsolationLevel::OsUser).unwrap();
    Observer::new(store, Custody::Isolated)
        .with_improver_model(improver(forge))
        .with_kit_channel(Box::new(Flaky {
            inner: kordlet_eval::kit_channel::ControllerKits::new(&w.run),
            fail_next: fail_next.clone(),
            replays: lane.clone(),
        }))
        .with_replays(replay_settings(), Box::new(FixedOracle))
        .with_metered_eval_usd(METERED_EVAL_USD)
}

/// Steps 1 and 2 of the loop: the role observes, the owner sets `auto`, and the improver proposes a variant. Answers
/// the role and the candidate.
async fn to_auto(
    w: &World,
    h: &Handle,
    forge: &kordlet_testkit::fake_endpoint::ForgeServer,
    o: Observer,
) -> (Observer, String) {
    let mut o = o;
    // 1. The role admits the cards in `observe` and reports the scope's power test to the controller. The owner
    //    sets `auto` through the real command, which the controller decides on its custody fact and that report.
    o = pass(o, &w.data, T0);
    assert_eq!(o.learning_mode(SCOPE), Mode::Observe);
    assert!(forge.requests().is_empty(), "no improver in observe");
    let refused = kordlet_api::v2::learning::set_mode(h, SCOPE, "auto").await.unwrap_err();
    assert!(
        refused.message().contains("has not checked custody"),
        "{}",
        refused.message()
    );
    // The controller's custody fact, through the path its periodic check takes; a single-user test host checks as
    // shared_user, so the test hands it the isolated answer.
    h.record_custody(kordlet_secrets::custody::CustodyCheck {
        isolation: kordlet_secrets::custody::CustodyIsolation::Isolated,
        reason: None,
    })
    .await;
    let modes = kordlet_api::v2::learning::modes_answer(h);
    assert_eq!(modes["scopes"][0]["power"]["passes"], true, "{modes}");
    let set = kordlet_api::v2::learning::set_mode(h, SCOPE, "auto").await.unwrap();
    assert_eq!(set, json!({"scope": SCOPE, "mode": "auto", "previous": "observe"}));
    let last = h.journal().readers().event(h.live().last_seq()).unwrap().unwrap();
    assert_eq!(
        (last.actor.as_str(), last.kind.as_str()),
        ("owner", "learning_mode.fields_set")
    );

    // 2. The role reads the journaled mode, serves `auto` and the improver proposes over the transport.
    w.clock.advance(MINUTE);
    o = pass(o, &w.data, w.clock.us());
    assert_eq!(
        o.learning_mode(SCOPE),
        Mode::Auto,
        "{}",
        fact(&o, &format!("observed:{SCOPE}"))
    );
    assert_eq!(
        forge.requests().len(),
        1,
        "one improver turn over HTTP: {} {}",
        fact(&o, &format!("loop:improver:{SCOPE}")),
        fact(&o, &format!("observed:{SCOPE}"))
    );
    assert_eq!(
        o.store().proposal_count().unwrap(),
        1,
        "{}",
        fact(&o, &format!("loop:improver:{SCOPE}"))
    );
    let variants = o.store().facts("loop:variant:");
    assert_eq!(variants.len(), 1);
    let candidate = variants[0].0.trim_start_matches("loop:variant:").to_string();
    let proposal: Value = serde_json::from_str(&variants[0].1).unwrap();
    assert_eq!(proposal["model"], "local/small", "the transport's provider proposed it");
    let tree = kordlet_eval::improver::layer_tree(o.store(), &candidate);
    assert!(
        tree.get("prompts/code-change/implement.md")
            .and_then(|f| f.as_str())
            .is_some_and(|t| t.contains(MARKER))
    );
    assert_eq!(kit_doc(h), Value::Null, "nothing promoted without a gate decision");
    (o, candidate)
}

/// The proposals of the scope with `status`.
fn proposals(o: &Observer, status: &str) -> Vec<kordlet_eval::store::ProposalRow> {
    o.store().proposals(SCOPE, status).unwrap()
}

async fn learning_loop(timed: bool) {
    let (w, journal) = world(timed);
    let forge_dir = tempfile::tempdir().unwrap();
    let forge = provider(forge_dir.path());
    let h = start(journal, w.clock.clone(), &w.run);
    let fail_next = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // The champion (the builtin) passes about half of the cases, the candidate every one.
    let builtin = kordlet_eval::improver::builtin_root();
    let lane = replays(move |kit, case| kit != builtin || case.ends_with(['0', '2', '4', '6', '8', 'a', 'c', 'e']));
    let o = role(&w, &forge.url(), &fail_next, &lane);
    let (mut o, candidate) = to_auto(&w, &h, &forge, o).await;

    // 3. The pass that proposed it planned its gate run: both arms of the scope's gate cases are queued through the
    //    channel, nothing decided yet. The next pass reads them back, the gate passes it, the decision goes to the
    //    proposal store, and the canary pass puts the variant and starts its canary.
    let run = fact(&o, &format!("{}{SCOPE}", kordlet_eval::role::GATE_RUN_FACT));
    assert_eq!(run["running"], "gate", "{run}");
    assert_eq!(
        (run["cases"].clone(), run["queued"].clone()),
        (json!(16), json!(32)),
        "{run}"
    );
    {
        let lane = lane.lock().unwrap();
        assert_eq!((lane.on(&candidate), lane.jobs.len()), (16, 32));
        assert!(
            lane.jobs
                .iter()
                .all(|j| j["replicates"] == 2 && j["terms"]["spend_cap_usd"] == 1.0)
        );
    }
    assert!(
        !run.to_string()
            .contains(&lane.lock().unwrap().jobs[0]["case"]["case_id"].as_str().unwrap()[..12]),
        "the run's cases stay hidden: {run}"
    );
    assert_eq!(proposals(&o, "proposed").len(), 1);
    w.clock.advance(10 * MINUTE);
    o = pass(o, &w.data, w.clock.us());
    let run = fact(&o, &format!("{}{SCOPE}", kordlet_eval::role::GATE_RUN_FACT));
    assert_eq!(run["verdict"], "pass", "{run}");
    assert_eq!(
        (run["replays"].clone(), run["unrecorded"].clone()),
        (json!(32), json!(0)),
        "{run}"
    );
    assert!(proposals(&o, "proposed").is_empty());
    assert_eq!(proposals(&o, "pass").len(), 1);
    let gate = fact(&o, &format!("{}{SCOPE}", kordlet_eval::role::GATE_FACT));
    assert_eq!(
        (gate["candidate"].clone(), gate["verdict"].clone()),
        (json!(candidate), json!("pass")),
        "{gate}"
    );
    let reasons = gate["reasons"].to_string();
    assert!(
        reasons.contains(kordlet_eval::decision::recovery::G4_PASSED)
            && !reasons.contains(kordlet_eval::role::G4_NOT_EVALUATED)
            && !reasons.contains(kordlet_eval::role::G4_WAIVED),
        "{gate}"
    );
    // Every replay reserved its worst case ($1) before it was queued and settled at what it settled ($0.20).
    let ledger = fact(&o, kordlet_eval::role::METERED_LEDGER_FACT);
    assert_eq!(ledger["reserved"], json!({}), "{ledger}");
    assert!(
        (ledger["settled_usd"].as_f64().unwrap() - 32.0 * 0.2).abs() < 1e-9,
        "{ledger}"
    );
    assert_eq!(
        kordlet_eval::archive::Archive::load(o.store(), SCOPE)
            .node(&candidate)
            .unwrap()
            .passes,
        1
    );
    let doc = kit_doc(&h);
    assert_eq!(doc["champion"], json!(candidate), "{doc}");
    assert_eq!(doc["canary"]["phase"], "canary", "{doc}");
    let variant_doc = h
        .live()
        .doc(&EntityKind::new(kordlet_domain::command::kit::VARIANT_KIND), &candidate)
        .expect("the controller records that it holds the variant");
    assert_eq!(variant_doc.doc["by"], "eval");
    assert!(
        kordlet_kit::store::KitStore::new(h.journal().cas())
            .get(&candidate)
            .unwrap()
            .is_some()
    );
    // The monitors' baseline is the builtin's history: every finished card once, under the kit that served it.
    assert_eq!(histories(&o).of(None).len(), HISTORY_CARDS);
    let rollout = fact(&o, &format!("loop:rollout:{SCOPE}"));
    assert_eq!(rollout["phase"], "Canary", "{rollout}");
    let baseline = &rollout["monitors"]["baseline"];
    assert!(baseline["first_pass_failure"].as_f64().unwrap() > 0.0, "{baseline}");
    if timed {
        assert!(baseline["slow_s"].is_number(), "{baseline}");
        assert_eq!(kordlet_eval::role::disarmed(o.store(), SCOPE), None);
    } else {
        assert!(baseline["slow_s"].is_null(), "{baseline}");
        assert_eq!(
            kordlet_eval::role::disarmed(o.store(), SCOPE),
            Some(vec!["time_to_done"]),
            "said, not silent"
        );
    }

    // 4. Cards submitted now: those in the canary's slice are planned from the variant, the others from the builtin.
    w.clock.advance(MINUTE);
    let mut slice = None;
    let mut outside = None;
    for n in 0..40 {
        let (run, step) = submit(&h, &format!("after-promotion-{n}")).await;
        // The variant changes the implementation prompt; a plan is rendered from the variant's kit (it records the
        // kit's executor) exactly when its card is in the canary's slice.
        let marked = step.get(kordlet_domain::prompts::KIT_EXECUTOR).is_some();
        if in_slice(&run) {
            assert!(marked, "{run} is in the slice: {step}");
            slice.get_or_insert((run, step));
        } else {
            assert!(!marked, "{run} is outside the slice");
            outside.get_or_insert(run);
        }
        if slice.is_some() && outside.is_some() {
            break;
        }
    }
    let (slice_run, _) = slice.expect("a card in the slice");
    assert!(outside.is_some());
    // Workers claim the queued plans; the slice card's claim carries the variant's prompt and records its kit.
    let mut claimed = None;
    'workers: for w in 1..=6 {
        let id = format!("worker-{w}");
        let actor = Actor::new(&format!("node:{id}"));
        let registration = json!({"id": id, "machine": "host-a", "harnesses": ["codex", "claude"],
            "projects": ["demo"], "capacity": 8, "version": "release-a"});
        h.submit_detailed(Submission::new(
            Command::Worker(kordlet_domain::command::worker::Cmd::Register {
                worker_id: id.clone(),
                body: registration.as_object().cloned().unwrap(),
            }),
            actor.clone(),
        ))
        .await
        .expect("registered");
        for _ in 0..8 {
            let reply = h
                .submit_detailed(Submission::new(
                    Command::Worker(kordlet_domain::command::worker::Cmd::Claim {
                        worker_id: id.clone(),
                        interactive: false,
                        ticket: None,
                    }),
                    actor.clone(),
                ))
                .await
                .expect("a claim");
            let Reply::Claim { job: Some(job) } = reply else {
                panic!("{reply:?}")
            };
            if job["run_id"] == json!(slice_run) {
                claimed = Some(job);
                break 'workers;
            }
        }
    }
    let job = claimed.expect("the slice card's plan is claimed");
    assert_eq!(job["kit_layers"], json!(["L0", format!("L3:{candidate}")]), "{job}");
    assert!(job["kit_hash"].as_str().is_some_and(|k| k.len() == 64));

    // 5. The candidate's cards regress: ten cards in the slice, each failing its first pass. They are journaled
    //    while the controller is down (a worker's completions are out of scope), the role counts them as they go
    //    quiet, a monitor trips and the rollout rolls the pointer back through the channel, as `eval`.
    let promoted_at = doc["history"][0]["at_us"].as_i64().unwrap();
    let mut regressed = Vec::new();
    let mut cards = 0;
    for n in 0.. {
        let id = format!("live-{n}");
        if !in_slice(&id) {
            continue;
        }
        let created = promoted_at + MINUTE * (2 + n);
        regressed.extend(card(&id, created, created + 30 * MINUTE, false));
        cards += 1;
        if cards == 10 {
            break;
        }
    }
    h.shutdown().await;
    drop(h);
    let journal = open_journal(&w.data, w.clock.clone());
    append(&journal, regressed, w.clock.us());
    let h = start(journal, w.clock.clone(), &w.run);
    w.clock.advance(3 * 3_600_000_000);
    // The rollback's command is lost once: the drive fails and the cards wait, counted nowhere yet.
    fail_next.store(true, Ordering::SeqCst);
    o = pass(o, &w.data, w.clock.us());
    let kits = fact(&o, &format!("loop:kits:{SCOPE}"));
    assert!(kits["error"].is_string(), "{kits}");
    assert!(histories(&o).of(Some(&candidate)).is_empty());
    assert_eq!(kit_doc(&h)["champion"], json!(candidate));
    // The next pass repeats it.
    o = pass(o, &w.data, w.clock.us() + 1);
    let kits = fact(&o, &format!("loop:kits:{SCOPE}"));
    assert_eq!(kits["counted"], 10, "{kits}");
    let doc = kit_doc(&h);
    let moves: Vec<&str> = doc["history"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["reason"].as_str().unwrap())
        .collect();
    assert_eq!(moves, ["promoted", "rolled_back"], "{doc}");
    assert_eq!(doc["champion"], Value::Null);
    let cause = doc["history"][1]["cause"].as_str().unwrap();
    assert!(
        cause.starts_with("Rolled back kit") && cause.contains("in its canary"),
        "{doc}"
    );
    let last = h.journal().readers().event(h.live().last_seq()).unwrap().unwrap();
    assert_eq!(last.actor, "eval");
    // Each card counted once, under the kit that served it, the failed drive notwithstanding; the builtin's history
    // is whole after the rollback.
    assert_eq!(histories(&o).of(Some(&candidate)).len(), 10);
    assert_eq!(histories(&o).of(None).len(), HISTORY_CARDS);
    // With nothing left to gate, the champion was scored on the sealed set over those two passes (queued, then read
    // back), so the monthly audit has its score; the score stays in the sealed directory, never in eval.db.
    let sealed = kordlet_eval::role::sealed_score(o.store(), &candidate).expect("the champion has a sealed score");
    assert_eq!(sealed, 1.0, "the candidate passes every replay");
    assert!(
        lane.lock().unwrap().on(&candidate) > 16,
        "sealed replays of the champion"
    );
    // A restart over the same eval directory queues no held card again and counts none twice.
    let rollout_before = fact(&o, &format!("loop:rollout:{SCOPE}"));
    let queued_before = lane.lock().unwrap().jobs.len();
    release(o);
    let mut o = role(&w, &forge.url(), &fail_next, &lane);
    o = pass(o, &w.data, w.clock.us() + 2);
    assert_eq!(lane.lock().unwrap().jobs.len(), queued_before, "nothing left to replay");
    assert_eq!(histories(&o).of(Some(&candidate)).len(), 10);
    assert_eq!(histories(&o).of(None).len(), HISTORY_CARDS);
    assert_eq!(
        kit_doc(&h)["history"].as_array().unwrap().len(),
        2,
        "nothing journaled again"
    );
    let rollout = fact(&o, &format!("loop:rollout:{SCOPE}"));
    assert_eq!(rollout, rollout_before, "the restart changed nothing in the rollout");
    let ids: std::collections::BTreeSet<&str> = rollout["counted"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c[0].as_str().unwrap())
        .collect();
    assert_eq!(
        ids.len(),
        rollout["counted"].as_array().unwrap().len(),
        "each card counted once"
    );
    assert!(
        !ids.is_empty(),
        "the monitors counted the candidate's cards until they tripped"
    );

    // 6. After the rollback every new card, the old slice's too, is planned from the builtin again.
    w.clock.advance(MINUTE);
    let mut in_old_slice = false;
    for n in 0..40 {
        let (run, step) = submit(&h, &format!("after-rollback-{n}")).await;
        assert!(
            step.get(kordlet_domain::prompts::KIT_EXECUTOR).is_none(),
            "{run} after the rollback"
        );
        if in_slice(&run) {
            in_old_slice = true;
            break;
        }
    }
    assert!(in_old_slice);
    release(o);
    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn in_observe_the_loop_only_counts() {
    let (w, journal) = world(true);
    let forge_dir = tempfile::tempdir().unwrap();
    let forge = provider(forge_dir.path());
    let h = start(journal, w.clock.clone(), &w.run);
    let fail_next = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let lane = replays(|_, _| true);
    let mut o = role(&w, &forge.url(), &fail_next, &lane);
    // A proposal waits in the store (one made in `shadow` before the owner went back to `observe`, say).
    o.store()
        .record_proposal("prop-waiting", SCOPE, &"e".repeat(64), None, T0 - DAY)
        .unwrap();
    let before = h.live().last_seq();
    o = pass(o, &w.data, T0);
    o = pass(o, &w.data, T0 + 7 * 3_600_000_000);
    assert_eq!(o.learning_mode(SCOPE), Mode::Observe);
    assert!(forge.requests().is_empty(), "the provider is never asked");
    assert!(lane.lock().unwrap().jobs.is_empty(), "no replay is queued in observe");
    assert_eq!(proposals(&o, "proposed").len(), 1, "the proposal waits, ungated");
    assert!(o.store().facts(kordlet_eval::role::GATE_RUN_FACT).is_empty());
    assert_eq!(o.store().proposal_count().unwrap(), 1);
    assert!(o.store().facts("loop:variant:").is_empty());
    let observed = fact(&o, &format!("observed:{SCOPE}"));
    assert_eq!(observed["mode"], "observe");
    assert!(observed["cases"].as_u64().unwrap() > 100, "{observed}");
    let kits = fact(&o, &format!("loop:kits:{SCOPE}"));
    assert_eq!(kits["journaled"], 0, "{kits}");
    assert_eq!(kits["mode"], "observe", "{kits}");
    assert!(
        kits["counted"].as_u64().unwrap() > 0,
        "the finished cards are counted: {kits}"
    );
    assert!(o.store().facts(kordlet_eval::role::GATE_FACT).is_empty());
    // The controller journaled only the power report: no kit move, no variant, no mode.
    let journaled: Vec<String> = h
        .journal()
        .readers()
        .events_after(before, 100)
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert_eq!(
        journaled,
        ["settings.fields_set", "learning_power.fields_set"],
        "the power report and the bounded list of scopes with one: {journaled:?}"
    );
    assert_eq!(kit_doc(&h), Value::Null);
    assert_eq!(
        kordlet_api::v2::learning::modes_answer(&h)["scopes"][0]["mode"],
        "observe"
    );
    release(o);
    h.shutdown().await;
}

/// A candidate that fails its replays where the champion passes them is rejected by the gate: recorded as failed in
/// the proposal store and the archive, offered to the canary pass, and never promoted. It is never gated again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_candidate_that_fails_its_replays_is_rejected_and_recorded() {
    let (w, journal) = world(true);
    let forge_dir = tempfile::tempdir().unwrap();
    let forge = provider(forge_dir.path());
    let h = start(journal, w.clock.clone(), &w.run);
    let fail_next = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let builtin = kordlet_eval::improver::builtin_root();
    let lane = replays(move |kit, _| kit == builtin);
    let o = role(&w, &forge.url(), &fail_next, &lane);
    let (mut o, candidate) = to_auto(&w, &h, &forge, o).await;
    assert_eq!(
        lane.lock().unwrap().on(&candidate),
        16,
        "the candidate's replays are queued"
    );
    w.clock.advance(10 * MINUTE);
    o = pass(o, &w.data, w.clock.us());
    let run = fact(&o, &format!("{}{SCOPE}", kordlet_eval::role::GATE_RUN_FACT));
    assert_eq!(run["verdict"], "fail", "{run}");
    assert!(run["reasons"][0].as_str().unwrap().starts_with("G2"), "{run}");
    assert_eq!(proposals(&o, "fail").len(), 1);
    assert!(proposals(&o, "proposed").is_empty());
    let node = kordlet_eval::archive::Archive::load(o.store(), SCOPE)
        .node(&candidate)
        .cloned()
        .unwrap();
    assert_eq!((node.passes, node.fails, node.quarantined), (0, 1, false));
    let gate = fact(&o, &format!("{}{SCOPE}", kordlet_eval::role::GATE_FACT));
    assert_eq!(gate["verdict"], "fail", "{gate}");
    assert!(
        gate["offered_us"].is_i64(),
        "the canary pass took the decision once: {gate}"
    );
    assert!(kit_doc(&h)["champion"].is_null(), "nothing promoted: {}", kit_doc(&h));
    // Later passes gate nothing again: the proposal is decided.
    let queued = lane.lock().unwrap().jobs.len();
    w.clock.advance(MINUTE);
    o = pass(o, &w.data, w.clock.us());
    assert_eq!(lane.lock().unwrap().jobs.len(), queued);
    assert!(kit_doc(&h)["champion"].is_null());
    release(o);
    h.shutdown().await;
}

/// MC-02: the same loop with `[replay] route = "codex-login"` and no metered allowance at all: the improver proposes,
/// every replay of both arms goes to an allowlisted worker's own Codex login (the fake lane checks each request: the
/// route, the same pinned model, the kit's scope, no lease terms), the gate passes the candidate on the records, the
/// incident regression set passes on the candidate's kit (G4, no waiver), and the canary starts in `auto`; the
/// metered ledger is never written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_learning_loop_gates_on_replays_on_a_workers_login_end_to_end() {
    let (w, journal) = world(true);
    let forge_dir = tempfile::tempdir().unwrap();
    let forge = provider(forge_dir.path());
    let h = start(journal, w.clock.clone(), &w.run);
    let fail_next = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let builtin = kordlet_eval::improver::builtin_root();
    let lane = replays(move |kit, case| kit != builtin || case.ends_with(['0', '2', '4', '6', '8', 'a', 'c', 'e']));
    let settings = ReplaySettings {
        route: kordlet_eval::role::ReplayRoute::CodexLogin,
        provider: String::new(),
        wire: String::new(),
        model: "gpt-codex".into(),
        case_usd: 0.0,
        effort: Some("medium".into()),
        // The fake lane finishes every replay at once: the whole run may be in flight.
        max_in_flight: 32,
        ..replay_settings()
    };
    settings.check().expect("login replay settings");
    let o = role(&w, &forge.url(), &fail_next, &lane)
        .with_replays(settings, Box::new(FixedOracle))
        .with_metered_eval_usd(0.0);
    let (mut o, candidate) = to_auto(&w, &h, &forge, o).await;

    let run = fact(&o, &format!("{}{SCOPE}", kordlet_eval::role::GATE_RUN_FACT));
    assert_eq!(
        (run["running"].clone(), run["queued"].clone()),
        (json!("gate"), json!(32)),
        "{run}"
    );
    {
        let lane = lane.lock().unwrap();
        assert_eq!(lane.on(&candidate), 16);
        assert!(
            lane.jobs
                .iter()
                .all(|j| j["route"] == "codex-login" && j.get("terms").is_none())
        );
    }
    w.clock.advance(10 * MINUTE);
    o = pass(o, &w.data, w.clock.us());
    let run = fact(&o, &format!("{}{SCOPE}", kordlet_eval::role::GATE_RUN_FACT));
    assert_eq!(run["verdict"], "pass", "{run}");
    assert_eq!(proposals(&o, "pass").len(), 1);
    let gate = fact(&o, &format!("{}{SCOPE}", kordlet_eval::role::GATE_FACT));
    assert!(
        gate["reasons"]
            .to_string()
            .contains(kordlet_eval::decision::recovery::G4_PASSED),
        "{gate}"
    );
    assert_eq!(
        fact(&o, kordlet_eval::role::METERED_LEDGER_FACT),
        Value::Null,
        "replays on the login never touch the metered ledger"
    );
    let doc = kit_doc(&h);
    assert_eq!(doc["champion"], json!(candidate), "{doc}");
    assert_eq!(doc["canary"]["phase"], "canary", "{doc}");
    release(o);
    h.shutdown().await;
}

/// Drops the role off the async threads: its transport owns a runtime.
fn release(o: Observer) {
    std::thread::spawn(move || drop(o)).join().unwrap();
}
