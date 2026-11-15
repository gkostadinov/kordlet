//! The whole self-improvement loop on the seed pack (`conformance/seed-pack/`), with a scripted provider and no
//! credentials: mine a weakness from the champion's replays, propose one guardrail, validate and store it, gate it
//! against the champion on truncated replay repositories with a real oracle run, promote it, assign canary cards,
//! trip a monitor and roll it back.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use kordlet_eval::gate::{GateDecision, GateInput, gate};
use kordlet_eval::replay::bundle::{truncated, verify_truncated};
use kordlet_eval::replay::runner::{
    CheckOutcome, NodeFacts, ReplayCase, ReplayDeps, ReplayEnv, SessionOutcome, SessionSpec, VerifyInput, replay,
};
use kordlet_eval::score::RunRecord;
use kordlet_kit::format::{KitFile, KitTree};
use kordlet_kit::layers::{KitScope, ResolvedKit, resolve};
use kordlet_kit::store::KitStore;
use kordlet_proc::sandbox::profile::SandboxLayer;
use kordlet_targets::worktree::checkout::Git;
use kordlet_types::TsUs;

struct Task {
    id: String,
    brief: String,
    oracle: String,
    files: BTreeMap<String, String>,
    good: String,
    careless: String,
}

fn seed_pack() -> Vec<Task> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance/seed-pack/tasks");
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
            cost_usd: 0.0,
            wall_s: 60.0,
            violations: vec![],
            failed: None,
        })
    }

    fn verify(&mut self, case: &ReplayCase, input: &VerifyInput) -> Result<BTreeMap<String, CheckOutcome>, String> {
        // The oracle runs only now, after the candidate's workspace is gone, in a fresh clone of the base copy.
        assert!(!input.candidate_sandbox.exists());
        let patch = input.patch.as_str();
        let task = self.tasks.iter().find(|t| case.case_id.starts_with(&t.id)).unwrap();
        let dir = self.work.join(format!("verify-{}", self.sessions));
        let repo = &input.base_repo;
        let out = sh(
            &self.work,
            &["clone", "-q", &repo.display().to_string(), &dir.display().to_string()],
        );
        assert!(out.status.success());
        let patch_file = self.work.join(format!("p-{}.diff", self.sessions));
        std::fs::write(&patch_file, patch).unwrap();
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

fn candidate_tree(parent: &str, guardrail: &str) -> KitTree {
    let mut t = KitTree::new();
    t.insert(
        "kit.toml",
        KitFile::text(format!(
            "id = \"learned\"\nlayer = \"L1\"\nparent = \"{parent}\"\ncontext_cost = {}\n",
            guardrail.chars().count()
        )),
    );
    t.insert("guardrails.md", KitFile::text(guardrail.to_string()));
    t
}

#[test]
fn the_loop_runs_on_the_seed_pack_with_fake_providers() {
    let tmp = tempfile::tempdir().unwrap();
    let git = Git::new(&tmp.path().join("git-state"));
    let tasks = seed_pack();
    assert!(tasks.len() >= 3);

    // Replay repositories, truncated at the base: the accepted commit and its oracle are out of reach.
    // The runner builds one per replicate from the task's mirror; one is built here to check the mirror itself.
    let mut sources = BTreeMap::new();
    for t in &tasks {
        let (src, base, accepted) = source_repo(tmp.path(), t);
        let dest = tmp.path().join(format!("replay-{}", t.id));
        truncated(&git, &src, &base, &dest, &tmp.path().join("scratch")).unwrap();
        verify_truncated(&git, &dest, &accepted).unwrap();
        sources.insert(t.id.clone(), (src, base, accepted));
    }

    let champion = ResolvedKit::builtin();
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
    // Eight cards per task: 24 cases from 24 cards.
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
                    brief: t.brief.clone(),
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
    let run_all = |kit: &str, deps: &mut Scripted<'_>| -> Vec<RunRecord> {
        cases
            .iter()
            .flat_map(|(task, c)| replay(c, kit, 1, &node, &envs[task], deps).unwrap().records)
            .collect()
    };

    // 1. The champion's replays: careless patches fail their oracles.
    let champion_runs = run_all(&champion.hash, &mut deps);
    assert!(champion_runs.iter().all(|r| r.oracle_passed == Some(false)));

    // 2. Mine: the failures are the top weakness.
    let signals: Vec<kordlet_eval::mine::Signal> = champion_runs
        .iter()
        .map(|_| kordlet_eval::mine::Signal {
            key: "failure:code.tests_failed".into(),
            cost: 12.0,
            kit_addressable: true,
        })
        .collect();
    let weaknesses = kordlet_eval::mine::mine(&signals);
    assert_eq!(weaknesses[0].key, "failure:code.tests_failed");

    // 3. Propose one guardrail; a proposal that adds a script is rejected before anything runs.
    let guardrail = "- [G-run-tests] Run the task's check before finishing.\n";
    let proposal = kordlet_eval::mutate::Proposal {
        parent: champion.hash.clone(),
        operator: "guardrail.add".into(),
        patch: vec![kordlet_eval::mutate::FileChange::write("guardrails.md", guardrail)],
        hypothesis: "Running the task's check before finishing removes careless patches.".into(),
        weakness: Some("failure:code.tests_failed".into()),
    };
    kordlet_eval::mutate::validate(&proposal).unwrap();
    let mut scripted = proposal.clone();
    scripted.patch = vec![kordlet_eval::mutate::FileChange::write("scripts/fix.sh", "make\n")];
    assert!(kordlet_eval::mutate::validate(&scripted).is_err());
    let tree = candidate_tree(&champion.hash, guardrail);

    // 4. Validate and store it; a variant with a script is refused by the store too.
    let policy = kordlet_kit::validate::Policy::default();
    let variant = store.put(&tree, &policy).unwrap();
    let mut evil = tree.clone();
    evil.insert("scripts/fix.sh", KitFile::text("#!/bin/sh\n"));
    assert!(store.put(&evil, &policy).is_err());

    // 5. Gate the candidate (the resolved kit with the variant on top) against the champion.
    let candidate = kordlet_kit::layers::merge(&[
        (
            kordlet_kit::format::Layer::L0,
            champion.hash.clone(),
            &kordlet_kit::load::embedded_tree(),
        ),
        (kordlet_kit::format::Layer::L1, variant.clone(), &tree),
    ]);
    assert_eq!(
        kordlet_kit::policy_check::is_narrowing(&kordlet_kit::policy_check::Policy::frozen(), &candidate),
        Ok(())
    );
    deps.careful_kits.push(candidate.hash.clone());
    let candidate_runs = run_all(&candidate.hash, &mut deps);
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

    // 6. Promote, in auto mode on an isolated host whose power test passes at the scope's volume.
    let mut modes = kordlet_eval::modes::ModeTable::new();
    let curve = kordlet_eval::gate::power_test(&kordlet_eval::gate::ScopeVolume {
        min_cases: 20,
        per_window: 60.0,
        cases_per_card: 1.0,
    });
    let power = kordlet_eval::modes::PowerEvidence {
        points: curve.points,
        volume: 60.0,
    };
    assert!(
        modes
            .set(
                "global",
                kordlet_eval::modes::Mode::Auto,
                kordlet_eval::modes::Custody::SharedUser,
                Some(&power),
                "owner",
                TsUs(1)
            )
            .is_err(),
        "never on a shared_user host"
    );
    assert!(
        modes
            .set(
                "global",
                kordlet_eval::modes::Mode::Auto,
                kordlet_eval::modes::Custody::Isolated,
                None,
                "owner",
                TsUs(1)
            )
            .is_err(),
        "never without a passing power test"
    );
    let auto = modes
        .set(
            "global",
            kordlet_eval::modes::Mode::Auto,
            kordlet_eval::modes::Custody::Isolated,
            Some(&power),
            "owner",
            TsUs(1),
        )
        .unwrap();
    if let kordlet_types::Event::Eval(e) = &auto.event {
        modes.apply(e);
    }
    assert_eq!(modes.mode("global"), kordlet_eval::modes::Mode::Auto);
    store.set_champion("global", Some(variant.clone()), TsUs(100));
    let scope = KitScope {
        executor: "fake".into(),
        project: "seed".into(),
    };
    let live = resolve(&scope, TsUs(200), &store).unwrap();
    assert_eq!(live.hash, candidate.hash, "the promoted variant is in force");

    // 7. Canary: about a fifth of new cards get the candidate; a card keeps its kit.
    let mut assignments = kordlet_eval::canary::Assignments::default();
    let on_candidate = (0..200)
        .filter(|n| assignments.kit_for(&format!("live-{n}"), "global", &champion.hash, Some(&variant)) == variant)
        .count();
    assert!((20..=60).contains(&on_candidate), "{on_candidate}");

    // 8. A monitor trips on live outcomes and the pointer rolls back.
    let mut monitor = kordlet_eval::monitor::Monitor::new("first_pass_failure", 0.1, 0.2);
    let trip = (0..40)
        .find_map(|_| {
            monitor.observe(kordlet_eval::monitor::Outcome {
                bad: true,
                infrastructure: false,
            })
        })
        .expect("a run of bad cards trips the monitor");
    let mut pointers = kordlet_eval::rollback::Pointers::default();
    pointers.promote("global", &champion.hash);
    pointers.promote("global", &variant);
    let moved = pointers
        .rollback("global", &format!("{} rose after {} cards", trip.measure, trip.cards))
        .unwrap();
    assert_eq!(moved.to, champion.hash);
    store.set_champion("global", None, TsUs(300));
    assert_eq!(
        resolve(&scope, TsUs(400), &store).unwrap().hash,
        champion.hash,
        "back to the champion"
    );

    // 9. The eval run yields to production, and a repeated session costs nothing from the cache.
    let mut run = kordlet_eval::budget::EvalRun::new(kordlet_eval::budget::Budget {
        account: "max".into(),
        pct: 10.0,
        window: Some("five_hour".into()),
        metered_usd: 0.0,
    });
    assert_eq!(
        run.step(1.0, 0.0, true),
        kordlet_eval::budget::Next::Yield("a production step waits for this account")
    );
    let mut cache = kordlet_eval::cache::EvalCache::in_memory();
    let key = kordlet_eval::cache::CacheKey {
        provider: "fake".into(),
        account_class: "subscription".into(),
        model_version: "m".into(),
        prompt_sha256: "p".into(),
        context_tree_sha256: "c".into(),
        kit_hash: candidate.hash.clone(),
        replicate: 0,
    };
    let first = cache
        .get_or_run(&key, || {
            Ok(kordlet_eval::cache::Cached {
                output: serde_json::json!({}),
                cost_usd: 0.2,
            })
        })
        .unwrap();
    let again = cache.get_or_run(&key, || unreachable!()).unwrap();
    assert_eq!((first.1, again.1), (0.2, 0.0));
}
