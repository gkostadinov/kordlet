//! The whole self-improvement loop on the seed pack (`conformance/seed-pack/`), with scripted providers and no
//! credentials, through the real pieces: the champion's replays run on truncated replay repositories through the
//! eval cache, the miner ranks the weakness, the improver (`kordlet_eval::improver::improve`) runs one API-loop
//! session on the account's surplus and proposes a guardrail (after the kit validator refused a script), the kit
//! store validates and stores it, the gate passes it against the champion with a real oracle run, the canary
//! (`kordlet_eval::canary::Rollout`) promotes it through the domain's kit command, a monitor trips on live cards and
//! the rollout rolls the pointer back in one journaled move. The eval report then shows the time to the decision and
//! the power curve, and a repeated replay costs nothing from the cache.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use kordlet_domain::command::kit::Cmd;
use kordlet_domain::config::Config;
use kordlet_domain::engine::{Actor, Command, Ctx, Rejection, Submission, decide};
use kordlet_domain::prompts::{PromptKey, PromptVars, Prompts, Rendered};
use kordlet_domain::view::{MemView, View};
use kordlet_eval::budget::{Budgeted, Probe, pick};
use kordlet_eval::cache::{CachedSessions, EvalCache};
use kordlet_eval::canary::{EXPOSURE_LIMIT, Rollout, Step};
use kordlet_eval::gate::{GateDecision, GateInput, gate};
use kordlet_eval::improver::{ImproverModel, Run, builtin_root, improve, layer_tree};
use kordlet_eval::isolation::IsolationLevel;
use kordlet_eval::modes::{Custody, Mode};
use kordlet_eval::monitor::CardOutcome;
use kordlet_eval::replay::bundle::{truncated, verify_truncated};
use kordlet_eval::replay::runner::{
    CheckOutcome, NodeFacts, ReplayCase, ReplayDeps, ReplayEnv, SessionOutcome, SessionSpec, VerifyInput, replay,
};
use kordlet_eval::rollback::Pointer;
use kordlet_eval::score::RunRecord;
use kordlet_eval::store::{EvalStore, WeaknessRow};
use kordlet_exec::apiloop::engine::{Message, ModelTurn, ToolCall};
use kordlet_kit::format::{KitFile, Layer};
use kordlet_kit::layers::{KitScope, resolve};
use kordlet_kit::store::KitStore;
use kordlet_proc::sandbox::profile::SandboxLayer;
use kordlet_targets::worktree::checkout::Git;
use kordlet_types::{EntityKind, Entropy, Flags, NewEvent, TsUs};
use serde_json::{Value, json};

const SCOPE: &str = "global";
const MINUTE_US: i64 = 60_000_000;
const DAY_US: i64 = 86_400_000_000;
/// What one scripted replay session costs.
const SESSION_USD: f64 = 0.05;

struct Task {
    id: String,
    brief: String,
    oracle: String,
    files: BTreeMap<String, String>,
    good: String,
    careless: String,
}

fn pack_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance/seed-pack")
}

fn seed_pack() -> Vec<Task> {
    let dir = pack_dir().join("tasks");
    let mut out = Vec::new();
    let mut entries: Vec<PathBuf> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).collect();
    entries.sort();
    for path in entries {
        let t: toml::Table = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let s = |k: &str| t[k].as_str().unwrap().to_string();
        let files = t["files"]
            .as_table()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string()))
            .collect();
        let patches = t["patches"].as_table().unwrap();
        out.push(Task {
            id: s("id"),
            brief: s("task"),
            oracle: s("oracle"),
            files,
            good: patches["good"].as_str().unwrap().to_string(),
            careless: patches["careless"].as_str().unwrap().to_string(),
        });
    }
    out
}

/// The scripted improver's script (`conformance/seed-pack/improver.toml`).
fn improver_script() -> toml::Table {
    toml::from_str(&std::fs::read_to_string(pack_dir().join("improver.toml")).unwrap()).unwrap()
}

fn sh(dir: &Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new("git")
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
        .unwrap()
}

/// The task's source repository: the base commit, then the accepted commit that adds the oracle.
fn source_repo(root: &Path, task: &Task) -> (PathBuf, String, String) {
    let repo = root.join(format!("src-{}", task.id));
    std::fs::create_dir_all(&repo).unwrap();
    sh(&repo, &["init", "-q"]);
    for (p, c) in &task.files {
        std::fs::write(repo.join(p), c).unwrap();
    }
    sh(&repo, &["add", "."]);
    sh(&repo, &["commit", "-qm", "base"]);
    let base = String::from_utf8_lossy(&sh(&repo, &["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();
    std::fs::write(repo.join("check.sh"), &task.oracle).unwrap();
    sh(&repo, &["add", "."]);
    sh(&repo, &["commit", "-qm", "accepted"]);
    let accepted = String::from_utf8_lossy(&sh(&repo, &["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();
    (repo, base, accepted)
}

/// A scripted provider: the careful patch only with the learned guardrail in the kit.
struct Scripted<'a> {
    tasks: &'a [Task],
    careful_kits: Vec<String>,
    work: PathBuf,
    sessions: usize,
}

impl ReplayDeps for Scripted<'_> {
    fn run_session(&mut self, spec: &SessionSpec) -> Result<SessionOutcome, String> {
        self.sessions += 1;
        assert_eq!(spec.layer, SandboxLayer::KordletOs);
        assert!(!spec.profile.is_bypass());
        let task = self.tasks.iter().find(|t| spec.case_id.starts_with(&t.id)).unwrap();
        let careful = self.careful_kits.contains(&spec.kit_hash);
        Ok(SessionOutcome {
            label: spec.label.clone(),
            patch: if careful {
                task.good.clone()
            } else {
                task.careless.clone()
            },
            cost_usd: SESSION_USD,
            wall_s: 60.0,
            violations: vec![],
            failed: None,
            model_version: None,
        })
    }

    fn verify(&mut self, case: &ReplayCase, input: &VerifyInput) -> Result<BTreeMap<String, CheckOutcome>, String> {
        // The oracle runs only now, after the candidate's workspace is gone, in a fresh clone of the base copy.
        assert!(!input.candidate_sandbox.exists());
        let task = self.tasks.iter().find(|t| case.case_id.starts_with(&t.id)).unwrap();
        let n = self.sessions;
        let dir = self.work.join(format!("verify-{n}"));
        let out = sh(
            &self.work,
            &[
                "clone",
                "-q",
                &input.base_repo.display().to_string(),
                &dir.display().to_string(),
            ],
        );
        assert!(out.status.success());
        let patch_file = self.work.join(format!("p-{n}.diff"));
        std::fs::write(&patch_file, &input.patch).unwrap();
        let applied = sh(&dir, &["apply", &patch_file.display().to_string()]).status.success();
        let passed = applied
            && std::process::Command::new("sh")
                .args(["-c", &task.oracle])
                .current_dir(&dir)
                .status()
                .unwrap()
                .success();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&patch_file);
        Ok([(
            "c".to_string(),
            if passed { CheckOutcome::Pass } else { CheckOutcome::Fail },
        )]
        .into())
    }
}

/// The improver's fake model: reads the ranked weaknesses, proposes a script (which the kit validator refuses),
/// then proposes the seed pack's guardrail from the parent the archive selected.
struct SeedImprover {
    calls: Mutex<Vec<(String, Value)>>,
    turns: Mutex<usize>,
}

impl SeedImprover {
    fn new(script: &toml::Table) -> SeedImprover {
        let s = |k: &str| script[k].as_str().unwrap().to_string();
        let propose = |path: String, content: String| {
            json!({"parent": builtin_root(), "operator": "guardrail.add",
                "patch": [{"path": path, "content": content}],
                "hypothesis": s("hypothesis"), "weakness": s("weakness")})
        };
        let mut calls = vec![
            ("trace_read".to_string(), json!({"path": "/weaknesses/ranked.json"})),
            (
                "kit_propose".to_string(),
                propose(s("refused_path"), s("refused_content")),
            ),
            (
                "kit_propose".to_string(),
                propose("guardrails.md".into(), s("guardrail")),
            ),
        ];
        calls.reverse();
        SeedImprover {
            calls: Mutex::new(calls),
            turns: Mutex::new(0),
        }
    }
}

impl ImproverModel for SeedImprover {
    fn id(&self) -> String {
        "fake/seed".into()
    }

    fn turn(&self, _: &str, messages: &[Message], _: &[(&'static str, Value)]) -> Result<ModelTurn, String> {
        *self.turns.lock().unwrap() += 1;
        let (name, input) = self.calls.lock().unwrap().pop().ok_or("the script ran out")?;
        Ok(ModelTurn {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: format!("c{}", messages.len()),
                name,
                input,
            }],
            truncated: false,
        })
    }
}

/// The controller's journal of kit pointers, through the domain's own decision for `Cmd::SetChampion`.
struct KitJournal {
    view: MemView,
    events: Vec<NewEvent>,
}

struct NoPrompts;

impl Prompts for NoPrompts {
    fn render(&self, key: PromptKey, _: &PromptVars) -> Rendered {
        Rendered {
            text: key.name().to_string(),
            kit_hash: "none".into(),
        }
    }
    fn data(&self, _: &str) -> Option<&str> {
        None
    }
    fn data_paths(&self, _: &str) -> Vec<&str> {
        Vec::new()
    }
}

struct Fixed;

impl Entropy for Fixed {
    fn fill(&mut self, buf: &mut [u8]) {
        buf.fill(7);
    }
}

impl KitJournal {
    fn submit(&mut self, cmd: Cmd, now: i64) -> Result<(), Rejection> {
        let config = Config::default();
        let flags = Flags::none();
        let mut entropy = Fixed;
        let mut ctx = Ctx {
            view: &self.view,
            now: TsUs(now),
            config: &config,
            flags: &flags,
            prompts: &NoPrompts,
            entropy: &mut entropy,
        };
        let d = decide(&mut ctx, Submission::new(Command::Kit(cmd), Actor::new("eval")))?;
        self.view.apply_events(&d.events);
        self.events.extend(d.events);
        Ok(())
    }

    fn doc(&self) -> Option<Value> {
        self.view
            .entity(EntityKind::new(kordlet_domain::command::kit::KIND), SCOPE)
    }

    fn pointer(&self) -> Pointer {
        Pointer::from_doc(SCOPE, self.doc().as_ref())
    }
}

/// A live card's outcome: a first pass that fails every `fail_every` cards (never when zero).
fn card(n: u32, fail_every: u32) -> CardOutcome {
    let fails = fail_every > 0 && n.is_multiple_of(fail_every);
    CardOutcome {
        first_pass_ok: !fails,
        findings: n.is_multiple_of(6),
        repair_rounds: u32::from(fails),
        owner_touches: u32::from(n.is_multiple_of(7)),
        time_to_done_s: 600.0 + f64::from(n % 10) * 100.0,
        ..CardOutcome::default()
    }
}

/// A live card of the regressed variant: three in four fail their first pass and need a repair round.
fn regressed(n: u32) -> CardOutcome {
    let fails = !n.is_multiple_of(4);
    CardOutcome {
        first_pass_ok: !fails,
        repair_rounds: u32::from(fails),
        ..card(n, 0)
    }
}

#[test]
fn the_loop_runs_on_the_seed_pack_with_fake_providers() {
    let tmp = tempfile::tempdir().unwrap();
    let git = Git::new(&tmp.path().join("git-state"));
    let tasks = seed_pack();
    assert!(tasks.len() >= 3);
    let script = improver_script();
    let t0: i64 = 1_800_000_000_000_000;

    // Replay repositories, truncated at the base: the accepted commit and its oracle are out of reach. The runner
    // builds one per replicate from the task's mirror; one is built here to check the mirror itself.
    let mut sources = BTreeMap::new();
    for t in &tasks {
        let (src, base, accepted) = source_repo(tmp.path(), t);
        let dest = tmp.path().join(format!("replay-{}", t.id));
        truncated(&git, &src, &base, &dest, &tmp.path().join("scratch")).unwrap();
        verify_truncated(&git, &dest, &accepted).unwrap();
        sources.insert(t.id.clone(), (src, base, accepted));
    }

    let champion = kordlet_kit::layers::ResolvedKit::builtin();
    let cas = kordlet_journal::Cas::open(&tmp.path().join("cas")).unwrap();
    let mut store = KitStore::new(cas);
    let node = NodeFacts {
        node_id: "lab-1".into(),
        os: "linux".into(),
        egress_enforced: true,
        canary_fresh: true,
    };
    let envs: BTreeMap<String, ReplayEnv> = sources
        .iter()
        .map(|(id, (src, _, _))| {
            let env = ReplayEnv {
                mirror: src.clone(),
                checkouts: Vec::new(),
                lane_dir: tmp.path().join("lane"),
                eval_dir: tmp.path().join("eval"),
                work_root: tmp.path().join("replays"),
                provider_hosts: vec!["api.example.com".into()],
                judge: "oracle:seed-pack".into(),
                model: Some("scripted".into()),
            };
            (id.clone(), env)
        })
        .collect();
    // Eight cards per task: 24 cases from 24 cards. Two cards asking the same thing of the same tree with the same
    // kit would be one session in the content-addressed cache.
    let cases: Vec<(String, ReplayCase)> = tasks
        .iter()
        .flat_map(|t| {
            let (_, base, accepted) = sources[&t.id].clone();
            (0..8).map(move |n| {
                let case = ReplayCase {
                    case_id: format!("{}#{n}", t.id),
                    card_id: format!("card-{}-{n}", t.id),
                    project: "seed".into(),
                    base_commit: base.clone(),
                    accepted_commit: accepted.clone(),
                    // Each card asks in its own words: a distinct prompt, so a distinct session in the cache.
                    brief: format!("{} (card {n})", t.brief),
                    base_time_us: 0,
                };
                (t.id.clone(), case)
            })
        })
        .collect();
    let mut deps = Scripted {
        tasks: &tasks,
        careful_kits: vec![],
        work: tmp.path().join("lane"),
        sessions: 0,
    };
    std::fs::create_dir_all(&deps.work).unwrap();
    let mut cache = EvalCache::at(&tmp.path().join("eval-cache")).unwrap();
    // Every replay session goes through the cache; answers what the arm's records are and what the arm spent.
    let run_all = |kit: &str, deps: &mut Scripted<'_>, cache: &mut EvalCache| -> (Vec<RunRecord>, f64) {
        let mut sessions = CachedSessions::new(deps, cache, "fake", "subscription");
        let records = cases
            .iter()
            .flat_map(|(task, c)| replay(c, kit, 1, &node, &envs[task], &mut sessions).unwrap().records)
            .collect();
        (records, sessions.spent_usd)
    };

    // 1. The champion's replays: careless patches fail their oracles.
    let (champion_runs, spent) = run_all(&champion.hash, &mut deps, &mut cache);
    assert!(champion_runs.iter().all(|r| r.oracle_passed == Some(false)));
    assert!((spent - SESSION_USD * cases.len() as f64).abs() < 1e-9);

    // 2. Mine: the failures are the top weakness, recorded in the isolated eval store the improver reads.
    let eval = EvalStore::open(&tmp.path().join("eval"), Custody::Isolated, IsolationLevel::OsUser).unwrap();
    let signals: Vec<kordlet_eval::mine::Signal> = champion_runs
        .iter()
        .map(|_| kordlet_eval::mine::Signal {
            key: script["weakness"].as_str().unwrap().into(),
            cost: 12.0,
            kit_addressable: true,
        })
        .collect();
    let weaknesses = kordlet_eval::mine::mine(&signals);
    assert_eq!(weaknesses[0].key, script["weakness"].as_str().unwrap());
    let rows: Vec<WeaknessRow> = weaknesses
        .into_iter()
        .map(|w| WeaknessRow {
            key: w.key,
            count: w.count as u64,
            cost: w.cost,
            score: w.score,
            source_card: w.source_card,
        })
        .collect();
    eval.record_weaknesses(SCOPE, &rows, t0).unwrap();

    // 3. Propose: the improver runs one session in shadow on the fake provider's surplus, yielding to production
    //    between turns (no production step waits here). The validator refuses its script; the guardrail stands.
    let account = json!({"id": "lab", "provider": "fake", "harness": "fake", "cost_basis": "subscription",
        "owner_reserve_pct": 15.0, "windows": {"five_hour": {"utilization_pct": 40.0,
            "reset_at": t0 / 1_000_000 + 600, "reservations": {}}}});
    let budget = pick([&account], &[], "fake", t0 / 1_000_000, 0.0).unwrap();
    assert!(
        budget.pct > 0.0 && budget.pct <= 30.0,
        "surplus only, at most 30% of a window: {budget:?}"
    );
    let model = SeedImprover::new(&script);
    let budgeted = Budgeted::new(&model, budget.clone(), || Probe::waits(false));
    let run = improve(&eval, SCOPE, Mode::Shadow, Custody::Isolated, Some(&budgeted), 7, t0).unwrap();
    let Run::Ran {
        outcome,
        variant: Some(proposed),
    } = run
    else {
        panic!("{run:?}")
    };
    assert_eq!(
        outcome.rejections.len(),
        1,
        "the script was refused: {:?}",
        outcome.rejections
    );
    assert!(!budgeted.yielded());
    let (spent_pct, spent_usd) = budgeted.spent();
    assert!(
        !budgeted.stopped() && spent_pct > 0.0 && spent_pct < budget.pct && spent_usd == 0.0,
        "the session's turns count against the window share: {spent_pct}"
    );
    assert_eq!(eval.proposal_count().unwrap(), 1);
    let tree = layer_tree(&eval, &proposed);
    assert_eq!(
        tree.get("guardrails.md").and_then(KitFile::as_str),
        script["guardrail"].as_str()
    );

    // 4. Validate and store it; a variant with a script is refused by the store too.
    let policy = kordlet_kit::validate::Policy::default();
    let variant = store.put(&tree, &policy).unwrap();
    assert_eq!(variant, proposed, "the store and the improver name the variant alike");
    let mut evil = tree.clone();
    evil.insert("scripts/fix.sh", KitFile::text("#!/bin/sh\n"));
    assert!(store.put(&evil, &policy).is_err());

    // 5. Gate the candidate (the resolved kit with the variant on top) against the champion.
    let candidate = kordlet_kit::layers::merge(&[
        (Layer::L0, champion.hash.clone(), &kordlet_kit::load::embedded_tree()),
        (Layer::L1, variant.clone(), &tree),
    ]);
    assert_eq!(
        kordlet_kit::policy_check::is_narrowing(&kordlet_kit::policy_check::Policy::frozen(), &candidate),
        Ok(())
    );
    deps.careful_kits.push(candidate.hash.clone());
    let (candidate_runs, _) = run_all(&candidate.hash, &mut deps, &mut cache);
    let guardrail = script["guardrail"].as_str().unwrap();
    let input = GateInput {
        min_cases: 20,
        strata: BTreeMap::new(),
        incidents_passed: true,
        context: (0, guardrail.len()),
        evaluated: Default::default(),
        variant: variant.clone(),
        seed: 7,
    };
    let decision = gate(&champion_runs, &candidate_runs, &input);
    assert!(matches!(decision, GateDecision::Pass { .. }), "{decision:?}");
    assert_eq!(deps.sessions, 2 * cases.len(), "every planned session ran exactly once");
    let decided_at = t0 + 90 * MINUTE_US;
    eval.record_decision("dec-1", &format!("prop-{}", &proposed[..16]), "pass", &[], decided_at)
        .unwrap();

    // A second gate run against the same champion repeats its sessions: answered from the cache, at no cost, with
    // the same records.
    let (again, spent_again) = run_all(&champion.hash, &mut deps, &mut cache);
    assert_eq!(spent_again, 0.0, "a cache hit costs nothing");
    assert_eq!(deps.sessions, 2 * cases.len(), "no session ran again");
    assert_eq!(
        again.iter().map(|r| r.oracle_passed).collect::<Vec<_>>(),
        champion_runs.iter().map(|r| r.oracle_passed).collect::<Vec<_>>()
    );

    // 6. Auto, on an isolated host whose power test passes at the scope's volume; the curve is stored for the report.
    let curve = kordlet_eval::gate::power_test(&kordlet_eval::gate::ScopeVolume {
        min_cases: 20,
        per_window: 60.0,
        cases_per_card: 1.0,
    });
    eval.record_power_curve(SCOPE, &curve.points).unwrap();
    let mut modes = kordlet_eval::modes::ModeTable::new();
    let power = kordlet_eval::modes::PowerEvidence {
        points: curve.points.clone(),
        volume: 60.0,
    };
    assert!(
        modes
            .set(SCOPE, Mode::Auto, Custody::SharedUser, Some(&power), "owner", TsUs(1))
            .is_err(),
        "never on a shared_user host"
    );
    assert!(
        modes
            .set(SCOPE, Mode::Auto, Custody::Isolated, None, "owner", TsUs(1))
            .is_err(),
        "never without a passing power test"
    );
    let auto = modes
        .set(SCOPE, Mode::Auto, Custody::Isolated, Some(&power), "owner", TsUs(1))
        .unwrap();
    if let kordlet_types::Event::Eval(e) = &auto.event {
        modes.apply(e);
    }
    let mode = modes.mode(SCOPE);
    assert_eq!(mode, Mode::Auto);

    // 7. Canary: the rollout promotes the variant through the domain's kit command, against the champion's recent
    //    cards as its baseline (a fifth of them failing their first pass).
    let mut journal = KitJournal {
        view: MemView::new(),
        events: Vec::new(),
    };
    let history: Vec<CardOutcome> = (1..=60).map(|n| card(n, 5)).collect();
    let promoted_at = decided_at + MINUTE_US;
    let (promote, mut rollout) = Rollout::start(
        &journal.pointer(),
        None,
        &variant,
        &decision,
        &history,
        mode,
        false,
        TsUs(promoted_at),
    )
    .unwrap();
    // The role puts the candidate's content first (`kit-put`); the controller records it for the scope and refuses
    // to promote content it did not admit there.
    journal
        .submit(
            Cmd::RecordVariant {
                scope: SCOPE.into(),
                variant: variant.clone(),
                files: 1,
                bytes: 1,
                by: "eval".into(),
            },
            promoted_at,
        )
        .unwrap();
    journal.submit(promote, promoted_at).unwrap();
    let pointer = journal.pointer();
    assert_eq!(pointer.champion.as_deref(), Some(variant.as_str()));
    rollout.save(&eval).unwrap();
    store.set_champion(SCOPE, Some(variant.clone()), TsUs(promoted_at));
    let scope = KitScope {
        executor: "fake".into(),
        project: "seed".into(),
    };
    let live = resolve(&scope, TsUs(promoted_at + 1), &store).unwrap();
    assert_eq!(live.hash, candidate.hash, "the promoted variant is in force");

    // About a fifth of new cards get the candidate; the rest keep the champion before it, and a card keeps its kit.
    let kits: Vec<(String, Option<String>)> = (0..200)
        .map(|n| {
            let id = format!("live-{n}");
            let kit = rollout.kit_for(&id, &pointer, mode);
            (id, kit)
        })
        .collect();
    let on_candidate: Vec<&String> = kits
        .iter()
        .filter(|(_, k)| k.as_deref() == Some(variant.as_str()))
        .map(|(id, _)| id)
        .collect();
    assert!((20..=60).contains(&on_candidate.len()), "{}", on_candidate.len());
    assert!(
        kits.iter()
            .all(|(_, k)| k.is_none() || k.as_deref() == Some(variant.as_str()))
    );
    assert_eq!(
        rollout.kit_for(on_candidate[0], &pointer, mode).as_deref(),
        Some(variant.as_str()),
        "a card keeps the kit it started with"
    );

    // 8. Live, the variant regresses: three candidate cards in four fail their first pass. A monitor trips within the
    //    exposure limit and the rollout rolls the pointer back in one journaled move that says why.
    let mut tripped = None;
    for (n, id) in on_candidate.iter().enumerate() {
        let n = u32::try_from(n).unwrap() + 1;
        let at = TsUs(promoted_at + i64::from(n) * MINUTE_US);
        match rollout.observe(id, &regressed(n), &pointer, mode, at) {
            Step::Tripped(trip) => {
                tripped = Some((n, trip));
                break;
            }
            Step::Nothing => {}
            other => panic!("{other:?}"),
        }
    }
    let (exposed, trip) = tripped.expect("a monitor trips on the regression");
    assert!(exposed <= EXPOSURE_LIMIT, "{exposed} candidate cards before the trip");
    let back = rollout.rollback(&pointer).unwrap();
    let rolled_at = promoted_at + DAY_US;
    journal.submit(back, rolled_at).unwrap();
    rollout.save(&eval).unwrap();
    let pointer = journal.pointer();
    assert_eq!(pointer.champion, None, "back to the less specific layers");
    let moves: Vec<&str> = pointer.history.iter().map(|m| m.reason.as_str()).collect();
    assert_eq!(moves, ["promoted", "rolled_back"]);
    let cause = journal.doc().unwrap()["history"][1]["cause"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        cause.starts_with("Rolled back kit") && cause.contains(&trip.cause),
        "the Learning view says why in plain words: {cause}"
    );
    // A second rollback finds nothing to move: the pointer is no longer the promotion.
    assert!(rollout.rollback(&pointer).is_err());
    store.set_champion(SCOPE, None, TsUs(rolled_at));
    assert_eq!(
        resolve(&scope, TsUs(rolled_at + 1), &store).unwrap().hash,
        champion.hash,
        "back to the champion"
    );
    // The promotion journals its pointer move and opens the canary (`kit.canary_set`) in one decision.
    let pointer_moves = journal
        .events
        .iter()
        .filter(|e| {
            matches!(
                e.event,
                kordlet_types::Event::Kit(kordlet_types::events::kit::KitEvent::ChampionSet(_))
            )
        })
        .count();
    assert_eq!(pointer_moves, 2, "one journaled move each way");
    assert_eq!(journal.events.len(), 4, "the content record and the canary it opened");

    // 9. The report: one proposal, decided in 90 minutes, with the stored power curve and the cases it needs.
    let report = eval.report().unwrap();
    let row = report.iter().find(|r| r.scope == SCOPE).unwrap();
    assert_eq!((row.proposed, row.decided, row.passed), (1, 1, 1));
    assert_eq!(row.median_decision_s, Some(5400.0));
    assert_eq!(row.power_curve, curve.points);
    assert_eq!(
        kordlet_types::api::learning::cases_for_power(&row.power_curve, kordlet_eval::gate::POWER_TARGET),
        Some(curve.cases_needed)
    );
}
