//! A workflow's effect phases run end to end through the controller's custody service and the custody process
//! (`fx`), against a fake hypervisor node: the controller issues each permit (the domain's automatic authority for a
//! tier 1 snapshot, the owner's passkey-asserted approval of exactly the payload for a tier 3 start), `fx` checks it
//! and performs the effect once through the node's driver, and its signed receipt records the phase. On a host whose
//! custody isolation is `shared_user` a tier 3 effect stops naming the owner action; an effect whose answer was lost
//! is read back from `fx`, never sent again; a target `fx` does not have blocks the phase before anything is sent.

#![cfg(unix)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use kordlet_controller::approvals_svc::{
    ApprovalsService, CustodyDriver, CustodyFx, FxEffects, FxPermitSigner, custody_read_back, fx_call,
};
use kordlet_domain::approval::{AssertionProof, Channel, Principal, t3_challenge};
use kordlet_domain::command::approval::Cmd as ApprovalCmd;
use kordlet_domain::engine::{Ctx, Decision, Rejection};
use kordlet_domain::{Actor, Command, Submission, View as _};
use kordlet_journal::{Journal, OpenOpts};
use kordlet_secrets::custody::CustodyIsolation;
use kordlet_targets::driver::{TargetSpec, Targets};
use kordlet_testkit::fake_hv::FakeHv;
use kordlet_worker::fx::{BrokerHost, EffectHost, FxControl, SealedLeases, SigningKeys, SpentFrames, serve_control};
use serde_json::{Value, json};

const NODE: &str = "hv:lab:node:n1";

fn short_dir() -> tempfile::TempDir {
    tempfile::Builder::new().prefix("kce").tempdir_in("/tmp").unwrap()
}

fn journal(dir: &std::path::Path) -> Journal {
    let mut o = OpenOpts::new(Arc::new(kordlet_proc::clock::SystemClock));
    o.indexes = kordlet_domain::indexes();
    o.pragmas.fs_check = |_| Ok(kordlet_proc::FsKind::Local);
    o.reserve_bytes = 64 * 1024;
    Journal::open(dir, o).unwrap()
}

/// `fx` serving effects on the fake node `hv` from a custody store under `dir`, with its permit key made, to this test
/// process as the controller.
fn fx(dir: &std::path::Path, hv: Arc<FakeHv>, epoch: u64) -> (kordlet_net::ipc::Endpoint, kordlet_net::ipc::Stopper) {
    let grant = kordlet_testkit::sut::test_grant();
    let node = kordlet_targets::hv::node::HvNode::new(
        kordlet_targets::hv::node::HvProfile {
            uri: NODE.into(),
            resettable: vec![],
            controller_host: false,
        },
        hv,
        dir.join("stage"),
    );
    let mut targets = Targets::new();
    targets.add(Arc::new(node), TargetSpec { uri: NODE.into() }).unwrap();
    let described = vec![json!({"uri": NODE, "kind": "hv_node",
        "effects": kordlet_targets::hv::node::NODE_EFFECTS})];
    let store = || kordlet_secrets::file::FileStore::new(dir.join("store"));
    let effects = EffectHost::new(
        targets,
        described,
        kordlet_targets::effects::intent::IntentStore::open(&dir.join("intents")).unwrap(),
        dir.join("receipts"),
        store(),
        grant.clone(),
        epoch,
    )
    .unwrap();
    let control = FxControl::new(
        BrokerHost::new(),
        Box::new(SealedLeases::new(kordlet_secrets::seal::OpenKey::generate(
            &mut kordlet_secrets::sign::OsEntropy,
        ))),
        Box::new(|_| None),
        kordlet_proc::tree::current().unwrap(),
        SpentFrames::open(&dir.join("spent")).unwrap(),
    )
    .with_keys(SigningKeys::new(store(), grant, epoch))
    .with_effects(effects);
    kordlet_proc::private_dir(&dir.join("run")).unwrap();
    let endpoint = kordlet_net::ipc::Endpoint::Unix(dir.join("run/fx.sock"));
    let listener = kordlet_net::ipc::bind(&endpoint).unwrap();
    let stopper = listener.stopper();
    let control = Arc::new(control);
    std::thread::spawn(move || serve_control(listener, control));
    fx_call(&endpoint, &json!({"op": "key-init", "key": "permit"})).unwrap();
    (endpoint, stopper)
}

/// The domain's decider, and a test command that completes a step as a worker's completion does.
fn decider(ctx: &mut Ctx<'_>, sub: Submission) -> Result<Decision, Rejection> {
    if let Command::System(kordlet_domain::command::system::Cmd::PollerSetting { key, data }) = &sub.command
        && key == "test:finish"
    {
        let step_id = data["step_id"].as_str().unwrap_or_default().to_string();
        let step = ctx.view.step(&step_id).ok_or(Rejection::NotFound)?;
        let mut row = kordlet_domain::pipeline::Row::of_step(&step);
        row.set("status", json!("succeeded"));
        row.set("result", data["result"].clone());
        row.set("attempt", json!(step.attempt() + 1));
        row.set("worker_id", json!("alpha"));
        row.set("completed_at", json!(kordlet_domain::pipeline::v1_now(ctx.now)));
        let mut out = Vec::new();
        row.put(&mut out);
        let advanced = kordlet_domain::engine::on_top(ctx, &out, |ctx| {
            let step = ctx.view.step(&step_id).ok_or(Rejection::NotFound)?;
            let run = ctx.view.run(step.run_id()).ok_or(Rejection::NotFound)?;
            kordlet_domain::pipeline::try_advance(ctx, &run, &step)
        })?;
        out.extend(advanced);
        return Ok(Decision::events(out));
    }
    kordlet_domain::decide(ctx, sub)
}

struct World {
    rt: tokio::runtime::Runtime,
    handle: kordlet_controller::Handle,
    _dir: tempfile::TempDir,
}

impl World {
    /// A controller with workflow templates on, the `demo` project enrolling the ops change's snapshot on the node,
    /// and its custody socket at `fx_socket`.
    fn start(dir: tempfile::TempDir, fx_socket: std::path::PathBuf) -> World {
        World::start_on(dir, fx_socket, NODE)
    }

    /// [`World::start`] with the snapshot enrolled on `snapshot_target`.
    fn start_on(dir: tempfile::TempDir, fx_socket: std::path::PathBuf, snapshot_target: &str) -> World {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut cfg = kordlet_controller::Config {
            flags: kordlet_types::Flags::from_iter([kordlet_types::Flag::WorkflowTemplates]),
            fx_socket: Some(fx_socket),
            ..Default::default()
        };
        cfg.domain.projects.insert(
            "demo".into(),
            json!({"authorization": "Operate the lab fixture", "allowed_harnesses": ["codex"],
                "observe_commands": [["@adapter:status"]], "max_attempts": 1,
                "workflow_effects": {"ops-change/snapshot": [{"effect_type": "vm.snapshot", "target": snapshot_target,
                    "params": {"vmid": 102, "name": "before"}}]}}),
        );
        // A second project whose snapshot is enrolled on a node fx was never given.
        cfg.domain.projects.insert(
            "elsewhere".into(),
            json!({"authorization": "Operate the lab fixture", "allowed_harnesses": ["codex"],
                "observe_commands": [["@adapter:status"]], "max_attempts": 1,
                "workflow_effects": {"ops-change/snapshot": [{"effect_type": "vm.snapshot",
                    "target": "hv:lab:node:n9", "params": {"vmid": 102, "name": "before"}}]}}),
        );
        let handle = {
            let _inside = rt.enter();
            kordlet_controller::startup::try_start_with(
                cfg,
                journal(&dir.path().join("data")),
                kordlet_kit::Kit::load_embedded(),
                Arc::new(kordlet_proc::clock::SystemClock),
                kordlet_testkit::sut::test_grant(),
                kordlet_controller::Extensions::default(),
                kordlet_controller::startup::StartOptions {
                    decider,
                    ..Default::default()
                },
            )
            .unwrap()
        };
        World { rt, handle, _dir: dir }
    }

    fn submit(&self, command: Command, actor: &str) -> Result<kordlet_domain::Reply, String> {
        self.rt
            .block_on(self.handle.submit(Submission::new(command, Actor::new(actor))))
            .map_err(|e| format!("{e:?}"))
    }

    fn run(&self, run_id: &str) -> Value {
        self.handle.live().run(run_id).unwrap().to_v1()
    }

    fn phase(&self, run_id: &str, phase: &str) -> Value {
        self.run(run_id)["workflow"]["phases"][phase].clone()
    }

    fn finish(&self, run_id: &str, stage: &str, result: Value) {
        let step = self
            .handle
            .live()
            .steps_of_run(run_id)
            .into_iter()
            .rfind(|s| s.stage() == stage)
            .unwrap();
        let key = "test:finish".to_string();
        let data = json!({"step_id": step.id(), "result": result});
        self.submit(
            Command::System(kordlet_domain::command::system::Cmd::PollerSetting { key, data }),
            "owner",
        )
        .unwrap();
    }

    /// An ops change on the demo project, observed and planned: its plan starts VM 102, expecting it running.
    fn ops_change(&self) -> String {
        self.ops_change_on("demo")
    }

    /// [`World::ops_change`] on `project`.
    fn ops_change_on(&self, project: &str) -> String {
        let body = json!({"project": project, "idea": "Start the lab VM", "template": "ops-change",
            "idempotency_key": format!("one-{project}")});
        let reply = self
            .submit(
                Command::Run(kordlet_domain::command::run::Cmd::Submit {
                    body: body.as_object().cloned().unwrap(),
                    terminal_permissions: None,
                    lane_context: None,
                }),
                "owner",
            )
            .unwrap();
        let kordlet_domain::Reply::V1(v) = reply else {
            panic!("{reply:?}")
        };
        let run_id = v["id"].as_str().unwrap().to_string();
        let now = kordlet_proc::clock::wall_us().0;
        self.finish(
            &run_id,
            "observe",
            json!({"ok": true, "summary": "Observed", "data": {"commands": [{"argv": ["@adapter:status"],
                "returncode": 0}], "observation": {"observed_at_us": now, "facts": [{"index": 1,
                "sha256": "ab".repeat(32), "bytes": 9, "tail": "vm 102 stopped"}]}}}),
        );
        let plan = json!({"summary": "Start VM 102", "effects": [{"effect_type": "vm.start", "target": NODE,
            "params": {"vmid": 102}, "expect": [{"key": "vm:102", "equals": "running"}]}],
            "rollback": "Stop it again"});
        self.finish(&run_id, "answer", json!({"ok": true, "summary": plan.to_string()}));
        run_id
    }

    /// The owner accepts approval `id` with a passkey assertion bound to it.
    fn tap(&self, id: &str) -> Result<kordlet_domain::Reply, String> {
        let doc = self
            .handle
            .live()
            .entity(kordlet_domain::entities::approval::KIND, id)
            .unwrap();
        let payload_sha = doc["payload_sha256"].as_str().unwrap().to_string();
        let nonce = format!("ceremony-{}", &id[id.len().saturating_sub(12)..]);
        self.submit(
            Command::Approval(ApprovalCmd::Decide {
                id: id.into(),
                accepted: true,
                principal: Principal::Owner(Channel::Web),
                assertion: Some(AssertionProof {
                    challenge: t3_challenge(id, &payload_sha, &nonce),
                    nonce,
                    started_us: kordlet_proc::clock::wall_us().0,
                }),
            }),
            "owner",
        )
    }

    /// Waits until `done` holds of the run, polling.
    fn until(&self, run_id: &str, what: &str, done: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let run = self.run(run_id);
            if done(&run) {
                return run;
            }
            assert!(Instant::now() < deadline, "{what}: {run}");
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

/// [`CustodyFx`] that loses the answer to the next effect it carries (after `fx` performed it).
struct Losing {
    inner: FxEffects,
    lose: AtomicBool,
}

impl CustodyFx for Losing {
    fn targets(&self) -> Result<(Vec<Value>, kordlet_secrets::PublicKey), String> {
        self.inner.targets()
    }
    fn effect(&self, req: &Value) -> Result<Value, String> {
        let answer = self.inner.effect(req);
        if self.lose.swap(false, Ordering::SeqCst) {
            return Err("the connection was lost".into());
        }
        answer
    }
    fn status(&self, nonce: &str) -> Result<Value, String> {
        self.inner.status(nonce)
    }
}

// The controller's own custody service runs the ops change's tier 1 snapshot through fx with the domain's automatic
// authority, records its signed receipt and moves on; once the owner passed the change's gate, the tier 3 start of
// its plan stops on this host, whose custody isolation is `shared_user`, naming the owner action, and nothing is sent.
#[test]
fn the_custody_service_runs_a_snapshot_and_a_tier_3_effect_stops_on_a_shared_host() {
    let dir = short_dir();
    let hv = Arc::new(FakeHv::new(&[(102, "stopped", "none")]));
    let (endpoint, stopper) = fx(dir.path(), hv.clone(), 0);
    let kordlet_net::ipc::Endpoint::Unix(socket) = endpoint.clone() else {
        unreachable!()
    };
    let w = World::start(dir, socket);
    let run_id = w.ops_change();
    let run = w.until(&run_id, "the snapshot is recorded", |r| {
        r["workflow"]["phases"]["snapshot"]["status"] == "done"
    });
    let snapshot = &run["workflow"]["phases"]["snapshot"];
    let receipt = &snapshot["custody"]["effects"][0]["receipt"];
    assert_eq!(
        (&receipt["kind"], &receipt["status"]),
        (&json!("effect"), &json!("passed"))
    );
    let key = FxEffects { endpoint }.targets().unwrap().1;
    let sealed: kordlet_types::receipt::EvidenceReceipt = serde_json::from_value(receipt.clone()).unwrap();
    assert!(kordlet_targets::effects::receipt::intact(&key, &sealed), "signed by fx");
    assert_eq!(hv.calls(), ["snapshot 102 before"]);
    assert!(run["workflow"]["receipts"].get("rollback_point").is_some());

    let gate = w.phase(&run_id, "approve")["approval_id"].as_str().unwrap().to_string();
    w.tap(&gate).unwrap();
    let run = w.until(&run_id, "the start stops", |r| r["status"] == "blocked");
    let apply = &run["workflow"]["phases"]["apply"];
    assert_eq!(apply["status"], "blocked");
    assert!(
        apply["reason"].as_str().unwrap().contains("shared_user")
            && run["summary"].as_str().unwrap().contains("Owner action"),
        "{run}"
    );
    assert_eq!(hv.calls(), ["snapshot 102 before"], "nothing else was sent");
    stopper.stop();
}

// On an isolated host a tier 3 effect waits for the owner's approval of exactly its payload, which only a passkey
// assertion decides; once tapped, fx performs it once. Its answer is lost on the way back: the effect is `unknown`,
// the read-back finds fx's passed receipt, the effect ledger confirms it, and the phase is recorded from that receipt
// without the start ever being sent again; the read-back phase then observes the VM running and the change is done.
#[test]
fn a_tier_3_effect_runs_once_on_the_owners_passkey_and_a_lost_answer_is_read_back() {
    let dir = short_dir();
    let hv = Arc::new(FakeHv::new(&[(102, "stopped", "none")]));
    let (endpoint, stopper) = fx(dir.path(), hv.clone(), 0);
    // The controller's own service is pointed at a socket nobody serves: only the driver below acts.
    let nowhere = dir.path().join("run/none.sock");
    let w = World::start(dir, nowhere);
    let service = Arc::new(ApprovalsService::new(
        Box::new(FxPermitSigner {
            endpoint: endpoint.clone(),
            isolation: Box::new(|| CustodyIsolation::Isolated),
        }),
        w.handle.clone(),
        w.rt.handle().clone(),
    ));
    let driver = CustodyDriver::new(
        service.clone(),
        Box::new(Losing {
            inner: FxEffects {
                endpoint: endpoint.clone(),
            },
            lose: AtomicBool::new(false),
        }),
    );
    let run_id = w.ops_change();
    driver.pass();
    assert_eq!(w.phase(&run_id, "snapshot")["status"], "done");
    let gate = w.phase(&run_id, "approve")["approval_id"].as_str().unwrap().to_string();
    w.tap(&gate).unwrap();
    // The gate's decision resumes the run in the controller's reaction to it.
    w.until(&run_id, "the apply phase starts", |r| {
        r["workflow"]["phases"]["apply"]["status"] == "running"
    });

    driver.pass();
    let apply = w.phase(&run_id, "apply");
    let effect = &apply["custody"]["effects"][0];
    assert_eq!(effect["state"], "approval", "{apply}");
    let ask = effect["approval_id"].as_str().unwrap().to_string();
    let asked = w
        .handle
        .live()
        .entity(kordlet_domain::entities::approval::KIND, &ask)
        .unwrap();
    assert_eq!((&asked["tier"], &asked["payload"]), (&json!("T3"), &effect["payload"]));
    let untapped = w.submit(
        Command::Approval(ApprovalCmd::Decide {
            id: ask.clone(),
            accepted: true,
            principal: Principal::Owner(Channel::Web),
            assertion: None,
        }),
        "owner",
    );
    assert!(untapped.is_err(), "a tier 3 approval needs the passkey");
    driver.pass();
    assert_eq!(hv.calls(), ["snapshot 102 before"], "nothing is sent before the tap");

    w.tap(&ask).unwrap();
    let losing = CustodyDriver::new(
        service.clone(),
        Box::new(Losing {
            inner: FxEffects {
                endpoint: endpoint.clone(),
            },
            lose: AtomicBool::new(true),
        }),
    );
    losing.pass();
    assert_eq!(hv.calls(), ["snapshot 102 before", "start 102"]);
    let effect_id = w.phase(&run_id, "apply")["custody"]["effects"][0]["effect_id"]
        .as_str()
        .unwrap()
        .to_string();
    let ledger = |w: &World| {
        w.handle
            .live()
            .entity(kordlet_domain::entities::effect::KIND, &effect_id)
            .unwrap()
    };
    assert_eq!(ledger(&w)["state"], "unknown");
    // The start may still be running in fx: its lease on the node is kept until the ledger settles it.
    let held = |w: &World| {
        w.handle
            .live()
            .entity(kordlet_domain::entities::resource::KIND, NODE)
            .map(|doc| {
                kordlet_domain::resource::leases_of(&doc)
                    .into_iter()
                    .filter(|l| l.state == "active" && l.holder.starts_with("kordlet:custody-"))
                    .count()
            })
            .unwrap_or(0)
    };
    assert_eq!(held(&w), 1, "the lease is kept while the outcome is unknown");
    let pinned = w
        .handle
        .live()
        .setting(kordlet_domain::command::system::RECEIPT_KEY_SETTING);
    assert_eq!(
        pinned,
        Some(json!(
            FxEffects {
                endpoint: endpoint.clone()
            }
            .targets()
            .unwrap()
            .1
            .to_hex()
        )),
        "the receipt key is pinned in the journal"
    );
    let consumed = w
        .handle
        .live()
        .entity(kordlet_domain::entities::approval::KIND, &ask)
        .unwrap();
    assert_eq!(consumed["status"], "consumed");
    losing.pass();
    assert_eq!(
        w.phase(&run_id, "apply")["status"],
        "running",
        "an unknown effect waits"
    );

    // The probe service's read-back, as its sweep runs it.
    let expect: kordlet_types::events::effect::Expect = serde_json::from_value(ledger(&w)["expect"].clone()).unwrap();
    let fx = FxEffects {
        endpoint: endpoint.clone(),
    };
    let seen = custody_read_back(&service, &fx, &expect);
    assert!(
        matches!(&seen, kordlet_types::events::effect::Observation::Custody { intent: true,
            receipt_status: Some(s), .. } if s == "passed"),
        "{seen:?}"
    );
    w.submit(
        Command::Effect(kordlet_domain::command::effect::Cmd::Observe {
            effect_id: effect_id.clone(),
            observation: seen,
        }),
        "system",
    )
    .unwrap();
    assert_eq!(ledger(&w)["state"], "confirmed");
    driver.pass();
    assert_eq!(w.phase(&run_id, "apply")["status"], "done");
    assert_eq!(held(&w), 0, "the lease is released once the ledger settled the start");
    driver.pass();
    let run = w.run(&run_id);
    assert_eq!(run["status"], "completed", "{run}");
    let read_back = &run["workflow"]["phases"]["read_back"]["custody"]["effects"][0];
    assert_eq!(read_back["payload"]["effect_type"], "probe.observe");
    assert_eq!(read_back["receipt"]["observed"]["expect"][0]["holds"], true);
    assert_eq!(
        hv.calls(),
        ["snapshot 102 before", "start 102"],
        "the start was sent once"
    );
    stopper.stop();
}

// A target the custody process does not have blocks the phase naming the owner action, before any permit is issued
// or anything sent.
#[test]
fn a_target_fx_does_not_have_blocks_the_phase_naming_the_owner_action() {
    let dir = short_dir();
    let hv = Arc::new(FakeHv::new(&[(102, "stopped", "none")]));
    let (endpoint, stopper) = fx(dir.path(), hv.clone(), 0);
    let nowhere = dir.path().join("run/none.sock");
    // The snapshot is enrolled on a node fx was never given.
    let w = World::start_on(dir, nowhere, "hv:lab:node:n9");
    let service = Arc::new(ApprovalsService::new(
        Box::new(FxPermitSigner {
            endpoint: endpoint.clone(),
            isolation: Box::new(|| CustodyIsolation::Isolated),
        }),
        w.handle.clone(),
        w.rt.handle().clone(),
    ));
    let driver = CustodyDriver::new(service, Box::new(FxEffects { endpoint }));
    let run_id = w.ops_change();
    driver.pass();
    let run = w.run(&run_id);
    assert_eq!(run["status"], "blocked", "{run}");
    let reason = w.phase(&run_id, "snapshot")["reason"].as_str().unwrap().to_string();
    assert!(
        reason.contains("has no target hv:lab:node:n9") && reason.contains("[[custody.targets]]"),
        "{reason}"
    );
    assert!(hv.calls().is_empty());
    assert!(
        w.handle
            .live()
            .query(
                kordlet_domain::entities::effect::STATE_INDEX,
                &[kordlet_types::IndexArg::from("intended")]
            )
            .is_empty(),
        "no effect was written down"
    );
    stopper.stop();
}

/// [`CustodyFx`] whose first effect waits until `go` is set before it reaches fx, as an effect that takes long does.
struct Slow {
    inner: FxEffects,
    entered: Arc<AtomicBool>,
    go: Arc<AtomicBool>,
}

impl CustodyFx for Slow {
    fn targets(&self) -> Result<(Vec<Value>, kordlet_secrets::PublicKey), String> {
        self.inner.targets()
    }
    fn effect(&self, req: &Value) -> Result<Value, String> {
        if !self.entered.swap(true, Ordering::SeqCst) {
            let deadline = Instant::now() + Duration::from_secs(120);
            while !self.go.load(Ordering::SeqCst) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        self.inner.effect(req)
    }
    fn status(&self, nonce: &str) -> Result<Value, String> {
        self.inner.status(nonce)
    }
}

// The custody service moves each effect on in its own task: while one run's snapshot is still out in fx, a pass starts
// nothing more for it (nor for its target) and returns at once, and another run's custody work goes on meanwhile;
// once the slow effect answers, its phase is recorded.
#[test]
fn a_slow_effect_holds_only_its_own_task() {
    let dir = short_dir();
    let hv = Arc::new(FakeHv::new(&[(102, "stopped", "none")]));
    let (endpoint, stopper) = fx(dir.path(), hv.clone(), 0);
    let nowhere = dir.path().join("run/none.sock");
    let w = World::start(dir, nowhere);
    let service = Arc::new(ApprovalsService::new(
        Box::new(FxPermitSigner {
            endpoint: endpoint.clone(),
            isolation: Box::new(|| CustodyIsolation::Isolated),
        }),
        w.handle.clone(),
        w.rt.handle().clone(),
    ));
    let (entered, go) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
    let driver = Arc::new(CustodyDriver::new(
        service,
        Box::new(Slow {
            inner: FxEffects { endpoint },
            entered: entered.clone(),
            go: go.clone(),
        }),
    ));
    let slots = Arc::new(tokio::sync::Semaphore::new(8));
    let slow = w.ops_change();
    assert_eq!(driver.dispatch(w.rt.handle(), &slots), 1);
    let deadline = Instant::now() + Duration::from_secs(120);
    while !entered.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "the snapshot was never sent");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        driver.dispatch(w.rt.handle(), &slots),
        0,
        "the effect in flight is left to its task"
    );
    let other = w.ops_change_on("elsewhere");
    assert_eq!(
        driver.dispatch(w.rt.handle(), &slots),
        1,
        "the other run's work starts at once"
    );
    let run = w.until(&other, "the other run blocks", |r| r["status"] == "blocked");
    assert!(
        run["summary"]
            .as_str()
            .unwrap()
            .contains("has no target hv:lab:node:n9"),
        "{run}"
    );
    assert_eq!(
        w.phase(&slow, "snapshot")["status"],
        "running",
        "the slow one is still out"
    );
    assert!(hv.calls().is_empty());
    go.store(true, Ordering::SeqCst);
    w.until(&slow, "the slow snapshot is recorded", |r| {
        r["workflow"]["phases"]["snapshot"]["status"] == "done"
    });
    assert_eq!(hv.calls(), ["snapshot 102 before"]);
    stopper.stop();
}
