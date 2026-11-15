//! P7 end to end: the learning loop over what is built, against fakes only.
//!
//! A real controller (in process, the real decider, the kit overlaid from its own content store) holds a journal of
//! finished cards in project `demo`. The eval role reads that journal from its file, on an isolated host (the store
//! is opened at the `os_user` level, the seam every role test uses; no production gate is loosened). In `observe` it
//! admits the cards, stores the scope's power curve at their volume, mines the weakness, and reports the power test
//! to the controller. The owner then sets `auto` through the real command (`kordlet_api::v2::learning::set_mode`,
//! what `POST /api/v2/learning/mode` runs), which the controller decides on its journaled custody fact and that
//! report. The next pass runs the improver over a scripted provider on a loopback fake server through the API-loop
//! transport, which proposes a variant of the plan prompt. A passing gate decision is recorded by hand (candidate
//! replays are not wired); the next pass puts the variant into the controller's content store over the eval channel
//! and starts its canary. A card submitted afterwards in the canary's slice is planned from the variant's prompt and
//! claimed with its kit recorded, one outside it from the builtin's. The candidate's cards then regress, the canary's
//! monitors trip, and the rollout rolls the pointer back through the channel: a card submitted after that is planned
//! from the builtin again.
//!
//! The observe-mode counterpart runs the same journal with no mode set: nothing is proposed, put or promoted, the
//! provider is never asked, and only counts are recorded (and the power test reported to the controller).
//!
//! The finished cards are written straight into the journal (driving workers through their completions is out of
//! scope here; the candidate's are appended while the controller is stopped), and the controller's custody fact is
//! journaled as isolated through its own `record_custody` (a single-user test host checks as shared_user). The
//! gate's decision is recorded with `record_gate_decision`, which is what the replay lane will call.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use kordlet_controller::Config;
use kordlet_controller::startup::{Extensions, Handle, StartOptions, try_start_with};
use kordlet_domain::{Actor, Command, Reply, Submission};
use kordlet_eval::isolation::IsolationLevel;
use kordlet_eval::modes::{Custody, Mode};
use kordlet_eval::role::{JournalFile, Observer, record_gate_decision};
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

/// The controller's eval endpoint, with one failure on demand: the next command is lost, as a drive that fails.
struct Flaky {
    inner: kordlet_eval::kit_channel::ControllerKits,
    fail_next: Arc<std::sync::atomic::AtomicBool>,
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

/// The improver's provider: one scripted Messages answer that proposes the plan prompt with the marker added.
fn provider(dir: &Path) -> kordlet_testkit::fake_endpoint::ForgeServer {
    let tree = kordlet_kit::load::embedded_tree();
    let plan = tree.get("prompts/code-change/plan.md").unwrap().as_str().unwrap();
    let proposal = json!({"parent": kordlet_eval::improver::builtin_root(), "operator": "prompt.patch",
        "patch": [{"path": "prompts/code-change/plan.md", "content": format!("{plan}\n{MARKER}\n")}],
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
    let seed = history(timed);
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

async fn learning_loop(timed: bool) {
    let (w, journal) = world(timed);
    let forge_dir = tempfile::tempdir().unwrap();
    let forge = provider(forge_dir.path());
    let h = start(journal, w.clock.clone(), &w.run);
    let store = EvalStore::open(&w.eval, Custody::Isolated, IsolationLevel::OsUser).unwrap();
    let fail_next = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let channel = || {
        Box::new(Flaky {
            inner: kordlet_eval::kit_channel::ControllerKits::new(&w.run),
            fail_next: fail_next.clone(),
        })
    };
    let mut o = Observer::new(store, Custody::Isolated)
        .with_improver_model(improver(&forge.url()))
        .with_kit_channel(channel());

    // 1. The role admits the cards in `observe` and reports the scope's power test to the controller. The owner
    //    sets `auto` through the real command, which the controller decides on its custody fact and that report.
    o = pass(o, &w.data, T0);
    assert_eq!(o.learning_mode(SCOPE), Mode::Observe);
    assert!(forge.requests().is_empty(), "no improver in observe");
    let refused = kordlet_api::v2::learning::set_mode(&h, SCOPE, "auto")
        .await
        .unwrap_err();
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
    let modes = kordlet_api::v2::learning::modes_answer(&h);
    assert_eq!(modes["scopes"][0]["power"]["passes"], true, "{modes}");
    let set = kordlet_api::v2::learning::set_mode(&h, SCOPE, "auto").await.unwrap();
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
        tree.get("prompts/code-change/plan.md")
            .and_then(|f| f.as_str())
            .is_some_and(|t| t.contains(MARKER))
    );
    assert_eq!(kit_doc(&h), Value::Null, "nothing promoted without a gate decision");

    // 3. The gate passes it (by hand: replays are not wired); the next pass puts it and starts its canary.
    w.clock.advance(10 * MINUTE);
    let gated = kordlet_eval::gate::GateDecision::Pass {
        reasons: vec!["G2a: the candidate passed more replays".into()],
    };
    assert!(record_gate_decision(o.store(), SCOPE, &candidate, &gated, None, w.clock.us()).unwrap());
    o = pass(o, &w.data, w.clock.us());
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
        let prompt = step["prompt"].as_str().unwrap_or_default().to_string();
        if in_slice(&run) {
            assert!(prompt.contains(MARKER), "{run} is in the slice: {prompt}");
            slice.get_or_insert((run, step));
        } else {
            assert!(!prompt.contains(MARKER), "{run} is outside the slice");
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
    assert!(job["prompt"].as_str().unwrap().contains(MARKER));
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
    // A restart over the same eval directory queues no held card again and counts none twice.
    let rollout_before = fact(&o, &format!("loop:rollout:{SCOPE}"));
    release(o);
    let store = EvalStore::open(&w.eval, Custody::Isolated, IsolationLevel::OsUser).unwrap();
    let mut o = Observer::new(store, Custody::Isolated)
        .with_improver_model(improver(&forge.url()))
        .with_kit_channel(channel());
    o = pass(o, &w.data, w.clock.us() + 2);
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
            !step["prompt"].as_str().unwrap_or_default().contains(MARKER),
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
    let store = EvalStore::open(&w.eval, Custody::Isolated, IsolationLevel::OsUser).unwrap();
    let mut o = Observer::new(store, Custody::Isolated)
        .with_improver_model(improver(&forge.url()))
        .with_kit_channel(Box::new(kordlet_eval::kit_channel::ControllerKits::new(&w.run)));
    let before = h.live().last_seq();
    o = pass(o, &w.data, T0);
    o = pass(o, &w.data, T0 + 7 * 3_600_000_000);
    assert_eq!(o.learning_mode(SCOPE), Mode::Observe);
    assert!(forge.requests().is_empty(), "the provider is never asked");
    assert_eq!(o.store().proposal_count().unwrap(), 0);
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

/// Drops the role off the async threads: its transport owns a runtime.
fn release(o: Observer) {
    std::thread::spawn(move || drop(o)).join().unwrap();
}
