//! P1-07: publication authority, validation, pending PRs, owner reconciliation and merge follow-ups.
//!
//! Table tests port the behaviours of v1's `tests/test_publication_policy.py`, `test_publication_pending.py`,
//! `test_publication_wait.py`, `test_publication_reconcile.py` and `test_protected_merge.py` that the controller
//! decides. The collaborators other packages own (scheduler, workspace, plan extraction, finishing a run, verified
//! source, child creation) are fakes here, so each decider is checked on its own; the integration package checks
//! the composition. The `differential_publication_*` tests compare the pure policies with v1's own functions.

mod publication {
    use std::cell::RefCell;

    use kordlet_domain::Decision;
    use kordlet_domain::config::Config;
    use kordlet_domain::engine::{Ctx, Rejection};
    use kordlet_domain::entities::run::{BlockCause, Run, RunStatus};
    use kordlet_domain::entities::step::Step;
    use kordlet_domain::entities::worker::Worker;
    use kordlet_domain::prompts::{PromptKey, PromptVars, Prompts, Rendered};
    use kordlet_domain::publication::authority::{
        authority_with, branch_name, completion_action, direct_push_allowed, direct_push_allowed_json, is_normal_repo,
        merge_proof_verified, merge_proof_verified_json, node_allows, publication_scope, publication_scopes,
    };
    use kordlet_domain::publication::followups::{
        Prepare, existing, finish_merge_followup, integration_prompt, merge_readiness_with,
        prepare_merge_followup_with, start_merge_followup_with, start_task_followup_with,
    };
    use kordlet_domain::publication::pending::{EXHAUSTED_SUMMARY, WaitOutcome, stop_with, wait_with};
    use kordlet_domain::publication::reconcile::{READ_REPLY_KEY, quote, reconcile_with};
    use kordlet_domain::publication::state::{
        ARTIFACT_KIND, ChildSpec, POLLING_KEY, PyError, Seams, check_test_evidence, polling, reconcile_receipt,
        verify_bundle_metadata,
    };
    use kordlet_domain::publication::validate::validate_with;
    use kordlet_domain::reply::Reply;
    use kordlet_domain::sched::workspace::WorkspaceDecision;
    use kordlet_domain::view::{MemView, View, fields_set};
    use kordlet_types::{EntityDoc, Entropy, Flags, NewEvent, TsUs};
    use proptest::prelude::*;
    use serde_json::{Map, Value, json};

    const NOW_S: i64 = 1_700_000_000;
    const NOW: TsUs = TsUs(NOW_S * 1_000_000);

    fn head() -> String {
        "b".repeat(40)
    }
    fn base() -> String {
        "a".repeat(40)
    }

    struct NoKit;

    impl Prompts for NoKit {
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

    struct Counter(u8);

    impl Entropy for Counter {
        fn fill(&mut self, buf: &mut [u8]) {
            for b in buf {
                self.0 = self.0.wrapping_add(1);
                *b = self.0;
            }
        }
    }

    /// The collaborators, as configurable fakes.
    struct Fake {
        /// The workspace's expected head.
        expected_commit: RefCell<Value>,
        /// What `eligible` saw: (worker last contact in the view, admission run's ci root id).
        eligible_calls: RefCell<Vec<(Option<TsUs>, Option<Value>)>>,
        /// Refuse an admission run that still names a CI recovery root.
        refuse_ci_root: bool,
        finished: RefCell<Vec<(RunStatus, String, Option<BlockCause>)>>,
        verified_source: RefCell<Result<Value, Rejection>>,
        merged: RefCell<Result<Option<Value>, Rejection>>,
        children: RefCell<Vec<ChildSpec>>,
    }

    impl Default for Fake {
        fn default() -> Self {
            Fake {
                expected_commit: RefCell::new(json!(head())),
                eligible_calls: RefCell::new(Vec::new()),
                refuse_ci_root: false,
                finished: RefCell::new(Vec::new()),
                verified_source: RefCell::new(Ok(json!({"head": head(), "base_commit": base(),
                    "bundle": {"id": "bundle-1"}, "test_job_id": "job-test", "review_job_id": "job-review"}))),
                merged: RefCell::new(Ok(None)),
                children: RefCell::new(Vec::new()),
            }
        }
    }

    impl Seams for Fake {
        fn eligible(&self, view: &dyn View, step: &Step, worker: &Worker, _: &Config, now: TsUs) -> bool {
            let run = view.run(step.run_id());
            let root = run
                .as_ref()
                .and_then(|r| r.to_v1().get("ci_recovery_root_run_id").cloned());
            let seen = view.worker_seen(worker.id());
            self.eligible_calls.borrow_mut().push((seen, root.clone()));
            if self.refuse_ci_root && root.is_some() {
                return false;
            }
            let fresh = seen.is_some_and(|s| now.0 - s.0 <= 45_000_000);
            fresh
                && worker
                    .projects
                    .get()
                    .is_some_and(|p| p.iter().any(|x| Some(x.as_str()) == step.to_v1()["project"].as_str()))
        }
        fn workspace(&self, _: &dyn View, _: &Config, _: &Step) -> WorkspaceDecision {
            WorkspaceDecision::Ready(json!({"expected_commit": self.expected_commit.borrow().clone()}))
        }
        fn structured(&self, result: &Map<String, Value>) -> Result<Map<String, Value>, Rejection> {
            match result.get("data") {
                Some(Value::Object(d)) if d.contains_key("approved") || d.contains_key("tasks") => Ok(d.clone()),
                _ => Err(Rejection::BadRequest("Expected a JSON object from the agent".into())),
            }
        }
        fn check_evidence(
            &self,
            view: &dyn View,
            config: &Config,
            step: &Step,
            result: &Value,
        ) -> Result<(), Rejection> {
            check_test_evidence(view, config, step, result)
        }
        fn verify_bundle(
            &self,
            view: &dyn View,
            run: &Run,
            owner: &Step,
            bundle: Option<&Value>,
        ) -> Result<(), Rejection> {
            verify_bundle_metadata(view, run, owner, bundle)
        }
        fn finish_run(
            &self,
            _: &mut Ctx<'_>,
            run: &Run,
            status: RunStatus,
            summary: &str,
            cause: Option<BlockCause>,
        ) -> Vec<NewEvent> {
            self.finished.borrow_mut().push((status, summary.to_string(), cause));
            vec![fields_set(
                kordlet_domain::entities::run::KIND,
                run.id(),
                obj(json!({"status": status.as_str(), "summary": summary})),
                Vec::new(),
            )]
        }
        fn verified_source(&self, _: &dyn View, _: &Config, _: &Run, _: bool) -> Result<Value, Rejection> {
            self.verified_source.borrow().clone()
        }
        fn merged_publication(
            &self,
            _: &dyn View,
            _: &Config,
            _: &Run,
            _: &Value,
            _: &str,
        ) -> Result<Option<Value>, Rejection> {
            self.merged.borrow().clone()
        }
        fn create_child(&self, _: &mut Ctx<'_>, spec: &ChildSpec) -> Result<(Value, Vec<NewEvent>), Rejection> {
            self.children.borrow_mut().push(spec.clone());
            let child = json!({"id": "run-child", "project": "demo", "status": "planning", "card_id": "card-child",
                "target_branch": spec.target_branch,
                "continuation": {"source_run_id": spec.parent_id, "source_head": spec.source_head,
                                 "seed_mode": spec.seed_mode}});
            let events = vec![fields_set(
                kordlet_domain::entities::run::KIND,
                "run-child",
                obj(child),
                Vec::new(),
            )];
            Ok((json!({"run_id": "run-child", "card_id": "card-child"}), events))
        }
    }

    /// A change to a v1 result or row.
    type Mutation = Box<dyn Fn(&mut Value)>;
    /// A named change to a PR row.
    type NamedMutation = (&'static str, fn(&mut Value));

    fn obj(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    fn project() -> Value {
        json!({"github_repo": "acme/demo", "merge_enabled": true, "merge_policy": "pull_request",
            "merge_commands": [["@adapter:github-merge"]], "merge_branches": ["main"],
            "test_commands": [["make", "test"]], "merge_worker": "worker-1", "completion_action": "merge",
            "source_sync": {"branches": ["main"]}})
    }

    fn put_v1(view: &mut MemView, kind: kordlet_types::EntityKind, value: Value) {
        let id = value["id"].as_str().unwrap().to_string();
        let status = value.get("status").and_then(Value::as_str).map(str::to_string);
        view.put_doc(EntityDoc {
            kind,
            id,
            rev: 1,
            status,
            doc: value,
        });
    }

    struct World {
        view: MemView,
        config: Config,
        flags: Flags,
        entropy: Counter,
    }

    impl World {
        /// A run whose exact Test and Review receipts are stored and whose merge step is running on the enrolled
        /// publisher.
        fn new() -> World {
            let config = Config::from_v1(&json!({"projects": {"demo": project()}}));
            let mut view = MemView::new();
            put_v1(
                &mut view,
                kordlet_domain::entities::run::KIND,
                json!({"id": "run-1", "project": "demo",
                "status": "merging", "cycle": 0, "completion_action": "merge", "target_branch": "main",
                "verified_commit": head(), "base_commit": base(), "tested_job_id": "job-test",
                "review_job_id": "job-review", "idea": "Fix the parser\nwith details"}),
            );
            let git = json!({"head": head(), "base_commit": base(),
                "bundle": {"id": "bundle-1", "sha256": "c".repeat(64), "base_commit": base(), "head": head()}});
            put_v1(
                &mut view,
                kordlet_domain::entities::step::KIND,
                json!({"id": "job-test", "run_id": "run-1",
                "project": "demo", "stage": "test", "status": "succeeded", "cycle": 0, "depends_on": ["job-impl"],
                "attempt": 1, "result": {"ok": true, "summary": "tests passed",
                    "data": {"git": git, "commands": [{"argv": ["make", "test"], "returncode": 0}]}}}),
            );
            put_v1(
                &mut view,
                kordlet_domain::entities::step::KIND,
                json!({"id": "job-review", "run_id": "run-1",
                "project": "demo", "stage": "review", "status": "succeeded", "cycle": 0,
                "depends_on": ["job-test"], "attempt": 1,
                "result": {"ok": true, "summary": "approved",
                    "data": {"approved": true, "git": {"head": head(), "base_commit": base()}}}}),
            );
            put_v1(
                &mut view,
                kordlet_domain::entities::step::KIND,
                json!({"id": "job-merge", "run_id": "run-1",
                "project": "demo", "stage": "merge", "status": "running", "cycle": 0, "target_branch": "main",
                "depends_on": ["job-review"], "worker_id": "worker-1", "attempt": 1, "harness": "codex",
                "machine": "host-a", "lease_token": null, "lease_until": 1700000090.5, "result_hash": "r1",
                "started_at": "2023-11-14T22:10:00+00:00"}),
            );
            put_v1(
                &mut view,
                kordlet_domain::entities::worker::KIND,
                json!({"id": "worker-1", "machine": "host-a",
                "harnesses": ["codex"], "projects": ["demo"], "capacity": 1,
                "capabilities": ["github-pr-merge-v1"],
                "publication_scopes": [{"repo": "acme/demo", "branches": ["main"], "policy": "pull_request"}]}),
            );
            view.seen.insert("worker-1".into(), TsUs(NOW.0 - 5_000_000));
            put_v1(
                &mut view,
                ARTIFACT_KIND,
                json!({"id": "bundle-1", "run_id": "run-1", "project": "demo",
                "job_id": "job-test", "kind": "git_bundle", "suffix": ".bundle", "sha256": "c".repeat(64),
                "size": 2048}),
            );
            World {
                view,
                config,
                flags: Flags::none(),
                entropy: Counter(0),
            }
        }

        fn ctx(&mut self) -> Ctx<'_> {
            Ctx {
                view: &self.view,
                now: NOW,
                config: &self.config,
                flags: &self.flags,
                prompts: &NoKit,
                entropy: &mut self.entropy,
            }
        }

        fn run(&self) -> Run {
            self.view.run("run-1").unwrap()
        }

        fn step(&self, id: &str) -> Step {
            self.view.step(id).unwrap()
        }

        fn patch(&mut self, kind: kordlet_types::EntityKind, id: &str, patch: Value) {
            self.view.apply_events(&[fields_set(kind, id, obj(patch), Vec::new())]);
        }

        fn patch_run(&mut self, patch: Value) {
            self.patch(kordlet_domain::entities::run::KIND, "run-1", patch);
        }

        fn patch_step(&mut self, id: &str, patch: Value) {
            self.patch(kordlet_domain::entities::step::KIND, id, patch);
        }

        fn authority(&self, fake: &Fake, require_available: bool, completed: bool) -> Result<Value, Rejection> {
            authority_with(
                fake,
                &self.view,
                &self.config,
                &self.run(),
                &self.step("job-merge"),
                require_available,
                completed,
                NOW,
            )
        }

        fn apply(&mut self, decision: &Decision) {
            self.view.apply_events(&decision.events);
            for op in &decision.volatile {
                let key = (op.kind.as_str().to_string(), op.id.clone(), op.key.clone());
                match &op.value {
                    Some(v) => {
                        self.view.volatile.insert(key, v.clone());
                    }
                    None => {
                        self.view.volatile.remove(&key);
                    }
                }
            }
        }
    }

    fn pending_result() -> Map<String, Value> {
        obj(json!({"ok": false, "error": "publication_pending",
            "summary": "Pull request is waiting for normal repository checks or reviews",
            "data": {"git": {"head": head(), "base_commit": base()},
                "commands": [{"argv": ["@adapter:github-merge"], "returncode": 0, "error": null}],
                "publication_pending": {"pending": true, "pr_number": 7,
                    "pr_url": "https://github.com/acme/demo/pull/7", "head": head(), "target_branch": "main",
                    "phase": "waiting_checks"}}}))
    }

    fn operator_result(confirmed: bool) -> Map<String, Value> {
        let mut result = pending_result();
        let pending = result["data"]["publication_pending"].as_object().cloned().unwrap();
        let mut pending = pending;
        pending.insert("phase".into(), json!("reconciling"));
        pending.insert("reconciled_via".into(), json!("github_api"));
        pending.insert("confirmed_merged".into(), json!(confirmed));
        result["data"]["publication_pending"] = Value::Object(pending);
        result["data"].as_object_mut().unwrap().remove("commands");
        result
    }

    fn kinds(events: &[NewEvent]) -> Vec<String> {
        events.iter().map(|e| e.event.kind_name().to_string()).collect()
    }

    fn v1_data(events: &[NewEvent], kind: &str) -> Value {
        events
            .iter()
            .find(|e| e.event.kind_name() == kind)
            .map(|e| e.event.payload()["data"].clone())
            .unwrap_or(Value::Null)
    }

    fn bad(text: &str) -> Rejection {
        Rejection::BadRequest(text.to_string())
    }

    // -----------------------------------------------------------------------------------------------------------
    // Direct push, merge proof, scopes (publication.py:11-27, management.py:18-51).

    #[test]
    fn direct_push_is_only_for_enrolled_non_default_branches() {
        // test_publication_policy.py::test_direct_push_for_non_default_branches_is_an_owner_switch_allowed_mid_run
        let p = json!({"direct_push": true, "default_branch": "main", "merge_branches": ["main", "release"]});
        assert!(direct_push_allowed(&p, "release"));
        assert!(
            !direct_push_allowed(&p, "main"),
            "the default branch always merges through a PR"
        );
        assert!(
            !direct_push_allowed(&p, "other"),
            "an unenrolled branch is never pushed"
        );
        for off in [json!({"direct_push": "yes"}), json!({"direct_push": 1}), json!({})] {
            let mut q = p.clone();
            q.as_object_mut().unwrap().extend(off.as_object().cloned().unwrap());
            if off.as_object().unwrap().is_empty() {
                q.as_object_mut().unwrap().remove("direct_push");
            }
            assert!(!direct_push_allowed(&q, "release"), "{off}");
        }
        let no_default = json!({"direct_push": true, "default_branch": "", "merge_branches": ["release"]});
        assert!(!direct_push_allowed(&no_default, "release"));
        assert_eq!(
            direct_push_allowed_json(&json!([]), &json!("x")),
            Err(PyError::Attribute)
        );
        let odd = json!({"direct_push": true, "default_branch": "main", "merge_branches": null});
        assert_eq!(direct_push_allowed_json(&odd, &json!("release")), Err(PyError::Type));
        let text = json!({"direct_push": true, "default_branch": "main", "merge_branches": "releases"});
        assert_eq!(
            direct_push_allowed_json(&text, &json!("release")),
            Ok(true),
            "Python substring"
        );
    }

    #[test]
    fn a_protected_merge_needs_a_live_exact_pr_receipt() {
        // test_protected_merge.py: live exact PR verification, missing PR number, wrong URL.
        let p = json!({"github_repo": "acme/demo", "direct_push": true, "default_branch": "main",
            "merge_branches": ["main", "release"]});
        let proof = json!({"verified_via": "github_api", "merged": true, "pr_number": 7,
            "pr_url": "https://github.com/acme/demo/pull/7", "head": head(), "target_branch": "main"});
        assert!(merge_proof_verified(&p, &proof));
        let mut missing = proof.clone();
        missing.as_object_mut().unwrap().remove("pr_number");
        assert!(!merge_proof_verified(&p, &missing));
        for (key, value) in [
            ("verified_via", json!("worker")),
            ("pr_url", json!("https://github.com/other/demo/pull/7")),
            ("pr_number", json!(0)),
            ("pr_number", json!(true)),
            ("pr_number", json!(7.0)),
            ("pr_number", json!("7")),
        ] {
            let mut forged = proof.clone();
            forged[key] = value.clone();
            assert!(!merge_proof_verified(&p, &forged), "{key}={value}");
        }
        assert!(!merge_proof_verified(&p, &json!("merged")));
        let direct = json!({"verified_via": "github_api", "method": "direct_push", "target_branch": "release",
            "head": head(), "merge_commit": head()});
        assert!(merge_proof_verified(&p, &direct));
        let mut to_default = direct.clone();
        to_default["target_branch"] = json!("main");
        assert!(!merge_proof_verified(&p, &to_default));
        let mut other_commit = direct.clone();
        other_commit["merge_commit"] = json!(base());
        assert!(!merge_proof_verified(&p, &other_commit));
        let mut with_pr = direct.clone();
        with_pr["pr_number"] = json!(7);
        assert!(!merge_proof_verified(&p, &with_pr));
        assert_eq!(merge_proof_verified_json(&json!(null), &proof), Err(PyError::Attribute));
        let repo_none = json!({"github_repo": null});
        let proof_none =
            json!({"verified_via": "github_api", "pr_number": 3, "pr_url": "https://github.com/None/pull/3"});
        assert_eq!(
            merge_proof_verified_json(&repo_none, &proof_none),
            Ok(true),
            "Python str(None)"
        );
    }

    #[test]
    fn publication_scopes_are_strict_bounded_metadata() {
        // test_publication_policy.py::test_registration_stores_only_strict_bounded_metadata_and_replaces_revoked_scope
        let scopes = publication_scopes(&json!([{"repo": "Acme/Demo", "branches": ["main", "main", "release"],
            "policy": "protected_pr"}]))
        .unwrap();
        assert_eq!(
            scopes,
            vec![json!({"repo": "acme/demo", "branches": ["main", "release"], "policy": "protected_pr"})]
        );
        for invalid in [
            json!([{"repo": "acme/demo", "branches": ["main"], "policy": "pull_request", "command": "x"}]),
            json!([{"repo": "https://github.com/acme/demo", "branches": ["main"], "policy": "pull_request"}]),
            json!([{"repo": "acme/demo.git", "branches": ["main"], "policy": "pull_request"}]),
            json!([{"repo": "acme/demo", "branches": [], "policy": "pull_request"}]),
            json!([{"repo": "acme/demo", "branches": ["-x"], "policy": "pull_request"}]),
            json!([{"repo": "acme/demo", "branches": ["main"], "policy": "direct"}]),
            json!([{"repo": "acme/demo", "branches": ["main"], "policy": "pull_request"},
                   {"repo": "ACME/demo", "branches": ["main"], "policy": "pull_request"}]),
            json!({"repo": "acme/demo"}),
        ] {
            assert_eq!(publication_scopes(&invalid), None, "{invalid}");
        }
        assert!(is_normal_repo("a/b") && !is_normal_repo("a") && !is_normal_repo("a/b/c") && !is_normal_repo(".a/b"));
        for name in ["main", "release/1.2", "feature-x"] {
            assert!(branch_name(&json!(name)).is_ok(), "{name}");
        }
        for name in ["", "-x", "a..b", "a.lock", "a//b", "@", "a b", "x/.y", "a~1", "a@{1"] {
            assert!(branch_name(&json!(name)).is_err(), "{name}");
        }
    }

    #[test]
    fn a_global_capability_or_another_repository_never_authorizes() {
        // test_publication_policy.py::test_global_capability_and_another_repository_never_authorize_new_project
        let worker = json!({"capabilities": ["github-pr-merge-v1"],
            "publication_scopes": [{"repo": "acme/demo", "branches": ["main"], "policy": "pull_request"}]});
        assert!(publication_scope(&worker, &json!("ACME/demo"), None).is_some());
        assert!(publication_scope(&worker, &json!("acme/demo"), Some(&json!("pull_request"))).is_some());
        assert!(publication_scope(&worker, &json!("acme/demo"), Some(&json!("protected_pr"))).is_none());
        assert!(publication_scope(&worker, &json!("acme/other"), None).is_none());
        let global = json!({"capabilities": ["github-pr-merge-v1"]});
        assert!(publication_scope(&global, &json!("acme/demo"), None).is_none());
        let mut no_capability = worker.clone();
        no_capability["capabilities"] = json!([]);
        assert!(publication_scope(&no_capability, &json!("acme/demo"), None).is_none());
    }

    #[test]
    fn completion_action_and_node_policy_follow_v1() {
        assert_eq!(completion_action(&json!({})).unwrap(), "merge");
        assert_eq!(completion_action(&json!({"auto_deploy": true})).unwrap(), "deploy");
        assert_eq!(
            completion_action(&json!({"completion_action": "verify"})).unwrap(),
            "verify"
        );
        assert_eq!(
            completion_action(&json!({"completion_action": "ship"})),
            Err(bad("completion_action must be verify, merge or deploy"))
        );
        let mut w = World::new();
        assert!(
            node_allows(&w.view, &w.config, "worker-1", Some("demo")),
            "no node row allows"
        );
        put_v1(
            &mut w.view,
            kordlet_domain::entities::node::KIND,
            json!({"id": "worker-1", "projects": ["other"]}),
        );
        assert!(!node_allows(&w.view, &w.config, "worker-1", Some("demo")));
        assert!(node_allows(&w.view, &w.config, "worker-1", None));
        put_v1(
            &mut w.view,
            kordlet_domain::entities::node::KIND,
            json!({"id": "worker-1"}),
        );
        assert!(
            node_allows(&w.view, &w.config, "worker-1", Some("demo")),
            "configured projects by default"
        );
        assert!(!node_allows(&w.view, &w.config, "worker-1", Some("nowhere")));
        put_v1(
            &mut w.view,
            kordlet_domain::entities::node::KIND,
            json!({"id": "worker-1", "enabled": false}),
        );
        assert!(!node_allows(&w.view, &w.config, "worker-1", None));
    }

    // -----------------------------------------------------------------------------------------------------------
    // Authority (controller.py:1109-1160).

    #[test]
    fn authority_answers_the_exact_expected_publication() {
        let w = World::new();
        let fake = Fake::default();
        assert_eq!(
            w.authority(&fake, true, false),
            Ok(json!({"head": head(), "base_commit": base(), "target_branch": "main", "repo": "acme/demo"}))
        );
    }

    #[test]
    fn anything_outside_owner_authorization_refuses() {
        let outside = bad("Publication is outside current owner authorization");
        let run_cases = [
            json!({"status": "cancelled"}),
            json!({"cycle": 1}),
            json!({"completion_action": "verify"}),
            json!({"terminal_permissions": {"merge": false}}),
            json!({"terminal_permissions": {"merge": 1}}),
            json!({"target_branch": "release"}),
        ];
        for patch in run_cases {
            let mut w = World::new();
            w.patch_run(patch.clone());
            assert_eq!(
                w.authority(&Fake::default(), true, false),
                Err(outside.clone()),
                "run {patch}"
            );
        }
        let step_cases = [
            json!({"stage": "deploy"}),
            json!({"run_id": "run-2"}),
            json!({"target_branch": null}),
        ];
        for patch in step_cases {
            let mut w = World::new();
            w.patch_step("job-merge", patch.clone());
            assert_eq!(
                w.authority(&Fake::default(), true, false),
                Err(outside.clone()),
                "step {patch}"
            );
        }
        let project_cases = [
            json!({"merge_enabled": "true"}),
            json!({"merge_policy": "never"}),
            json!({"merge_commands": []}),
            json!({"merge_branches": ["release"]}),
            json!({"completion_action": "verify"}),
        ];
        for patch in project_cases {
            let mut w = World::new();
            let mut p = project();
            p.as_object_mut().unwrap().extend(obj(patch.clone()));
            w.config = Config::from_v1(&json!({"projects": {"demo": p}}));
            assert_eq!(
                w.authority(&Fake::default(), true, false),
                Err(outside.clone()),
                "project {patch}"
            );
        }
        let mut w = World::new();
        w.config = Config::default();
        assert_eq!(
            w.authority(&Fake::default(), true, false),
            Err(bad("Project is not enrolled"))
        );
    }

    #[test]
    fn authority_requires_exact_successful_test_and_review_receipts() {
        let receipts = bad("Exact successful Test and Review receipts are required");
        let mut w = World::new();
        w.patch_run(json!({"verified_commit": "B".repeat(40)}));
        assert_eq!(
            w.authority(&Fake::default(), true, false),
            Err(bad("Exact publication revisions are unavailable"))
        );
        let cases: [(&str, Value); 6] = [
            ("job-test", json!({"status": "failed"})),
            ("job-test", json!({"cycle": 1})),
            ("job-review", json!({"stage": "test"})),
            ("job-review", json!({"project": "other"})),
            (
                "job-test",
                json!({"result": {"ok": true, "data": {"git": {"head": base(), "base_commit": base()}}}}),
            ),
            (
                "job-review",
                json!({"result": {"ok": false, "data": {"git": {"head": head(), "base_commit": base()}}}}),
            ),
        ];
        for (id, patch) in cases {
            let mut w = World::new();
            w.patch_step(id, patch.clone());
            assert_eq!(
                w.authority(&Fake::default(), true, false),
                Err(receipts.clone()),
                "{id} {patch}"
            );
        }
        let mut w = World::new();
        w.patch_run(json!({"tested_job_id": "job-missing"}));
        assert_eq!(w.authority(&Fake::default(), true, false), Err(receipts));
    }

    #[test]
    fn authority_requires_the_approved_prerequisite_chain_evidence_and_snapshot() {
        let chain = bad("Publication prerequisite chain is not approved");
        let mut w = World::new();
        w.patch_step("job-review", json!({"depends_on": []}));
        assert_eq!(w.authority(&Fake::default(), true, false), Err(chain.clone()));
        let mut w = World::new();
        w.patch_step("job-merge", json!({"depends_on": ["job-test"]}));
        assert_eq!(w.authority(&Fake::default(), true, false), Err(chain.clone()));
        let mut w = World::new();
        w.patch_step(
            "job-review",
            json!({"result": {"ok": true, "data": {"approved": false,
            "git": {"head": head(), "base_commit": base()}}}}),
        );
        assert_eq!(w.authority(&Fake::default(), true, false), Err(chain));
        // A test result whose command evidence does not match the enrolled test commands.
        let mut w = World::new();
        let mut test = w.step("job-test").to_v1();
        test["result"]["data"]["commands"][0]["returncode"] = json!(1);
        w.patch_step("job-test", json!({"result": test["result"]}));
        assert_eq!(
            w.authority(&Fake::default(), true, false),
            Err(bad("Successful commands require matching exit-code evidence"))
        );
        // The source checkpoint must belong to this run's test.
        let mut w = World::new();
        w.patch(ARTIFACT_KIND, "bundle-1", json!({"job_id": "job-other"}));
        assert_eq!(
            w.authority(&Fake::default(), true, false),
            Err(bad("Source checkpoint integrity differs"))
        );
        // The size must be present and within 1 byte to 20 MiB.
        for size in [json!(0), json!(20 * 1024 * 1024 + 1), json!(true), json!("2048")] {
            let mut w = World::new();
            w.patch(ARTIFACT_KIND, "bundle-1", json!({"size": size}));
            assert_eq!(
                w.authority(&Fake::default(), true, false),
                Err(bad("Source checkpoint integrity differs")),
                "size {size}"
            );
        }
        let mut w = World::new();
        w.view
            .apply_events(&[fields_set(ARTIFACT_KIND, "bundle-1", Map::new(), vec!["size".into()])]);
        assert_eq!(
            w.authority(&Fake::default(), true, false),
            Err(bad("Source checkpoint integrity differs")),
            "a missing size"
        );
        // No checkpoint is needed when nothing changed.
        let mut w = World::new();
        w.patch_run(json!({"verified_commit": base()}));
        for id in ["job-test", "job-review"] {
            let mut doc = w.step(id).to_v1();
            doc["result"]["data"]["git"]["head"] = json!(base());
            doc["result"]["data"]["git"].as_object_mut().unwrap().remove("bundle");
            w.patch_step(id, json!({"result": doc["result"]}));
        }
        let fake = Fake::default();
        *fake.expected_commit.borrow_mut() = json!(base());
        assert!(w.authority(&fake, true, false).is_ok());
        // The dispatch snapshot must still be the verified head.
        let w = World::new();
        let fake = Fake::default();
        *fake.expected_commit.borrow_mut() = json!(base());
        assert_eq!(
            w.authority(&fake, true, false),
            Err(bad("Publication source no longer matches the verified snapshot"))
        );
    }

    #[test]
    fn only_the_exact_healthy_enrolled_publisher_is_authorized() {
        // test_publication_policy.py::test_publisher_selection_skips_global_only_or_wrong_repository_worker and
        // ::test_stale_disabled_or_revoked_publisher_cannot_be_selected
        let unhealthy = bad("The exact publication worker is not currently authorized and healthy");
        let worker_cases = [
            json!({"publication_scopes": []}),
            json!({"publication_scopes": [{"repo": "acme/other", "branches": ["main"], "policy": "pull_request"}]}),
            json!({"publication_scopes": [{"repo": "acme/demo", "branches": ["release"], "policy": "pull_request"}]}),
            json!({"publication_scopes": [{"repo": "acme/demo", "branches": ["main"], "policy": "protected_pr"}]}),
            json!({"capabilities": []}),
        ];
        for patch in worker_cases {
            let mut w = World::new();
            w.patch(kordlet_domain::entities::worker::KIND, "worker-1", patch.clone());
            assert_eq!(
                w.authority(&Fake::default(), true, false),
                Err(unhealthy.clone()),
                "{patch}"
            );
        }
        let mut w = World::new();
        w.patch_step("job-merge", json!({"worker_id": "worker-2"}));
        assert_eq!(
            w.authority(&Fake::default(), true, false),
            Err(unhealthy.clone()),
            "another worker's lease"
        );
        // A stale publisher: refused when availability is required, admitted as fresh at `now` otherwise.
        let mut w = World::new();
        w.view.seen.insert("worker-1".into(), TsUs(NOW.0 - 46_000_000));
        let fake = Fake::default();
        assert_eq!(w.authority(&fake, true, false), Err(unhealthy.clone()));
        assert!(w.authority(&fake, false, false).is_ok());
        assert_eq!(fake.eligible_calls.borrow().last().unwrap().0, Some(NOW));
        // No merge worker in the project: the step's required worker, then its leased worker, is the publisher.
        let mut w = World::new();
        let mut p = project();
        p.as_object_mut().unwrap().remove("merge_worker");
        w.config = Config::from_v1(&json!({"projects": {"demo": p}}));
        assert!(w.authority(&Fake::default(), true, false).is_ok());
        // PUBLISHER-ANY-01: with neither, any qualifying worker publishes; without one, none does.
        w.patch_step("job-merge", json!({"worker_id": null}));
        assert!(w.authority(&Fake::default(), true, false).is_ok());
        w.patch(
            kordlet_domain::entities::worker::KIND,
            "worker-1",
            json!({"publication_scopes": []}),
        );
        assert_eq!(w.authority(&Fake::default(), true, false), Err(unhealthy));
    }

    // PUBLISHER-ANY-01: a project that lets any available machine publish admits the qualifying worker that holds the
    // merge step, whichever it is, and still refuses one outside the publication scope; a pinned project admits only
    // its publisher.
    #[test]
    fn any_qualifying_worker_publishes_for_a_project_without_a_pinned_publisher() {
        let any = || {
            let mut w = World::new();
            let mut p = project();
            p.as_object_mut().unwrap().remove("merge_worker");
            w.config = Config::from_v1(&json!({"projects": {"demo": p}}));
            put_v1(
                &mut w.view,
                kordlet_domain::entities::worker::KIND,
                json!({"id": "worker-2", "machine": "host-b",
                "harnesses": ["codex"], "projects": ["demo"], "capacity": 1,
                "capabilities": ["github-pr-merge-v1"],
                "publication_scopes": [{"repo": "acme/demo", "branches": ["main"], "policy": "pull_request"}]}),
            );
            w.view.seen.insert("worker-2".into(), TsUs(NOW.0 - 5_000_000));
            w.patch_step("job-merge", json!({"worker_id": "worker-2", "machine": "host-b"}));
            w
        };
        let w = any();
        assert!(w.authority(&Fake::default(), true, false).is_ok());
        let unhealthy =
            Rejection::BadRequest("The exact publication worker is not currently authorized and healthy".into());
        // The holder must itself qualify: another worker that could publish does not stand in for it.
        let mut w = any();
        w.patch(
            kordlet_domain::entities::worker::KIND,
            "worker-2",
            json!({"publication_scopes": [{"repo": "acme/demo", "branches": ["release"], "policy": "pull_request"}]}),
        );
        assert_eq!(w.authority(&Fake::default(), true, false), Err(unhealthy.clone()));
        // A pinned publisher admits only itself.
        let mut w = any();
        w.config = Config::from_v1(&json!({"projects": {"demo": project()}}));
        assert_eq!(w.authority(&Fake::default(), true, false), Err(unhealthy));
    }

    // EMPTY-TARGET-PR-01: a run that only opens a pull request publishes into the branch its source came from, which
    // need not be a merge branch, by a worker whose scope covers the repository and policy; the run and its step must
    // agree on the mode, and another destination is refused.
    #[test]
    fn a_pull_request_only_run_publishes_into_its_source_branch() {
        let pr_world = || {
            let mut w = World::new();
            let mut p = project();
            p["merge_branches"] = json!(["release"]);
            p["source_sync"] = json!({"branches": ["main", "release"], "default_branch": "main"});
            w.config = Config::from_v1(&json!({"projects": {"demo": p}}));
            w.patch(
                kordlet_domain::entities::worker::KIND,
                "worker-1",
                json!({"publication_scopes": [{"repo": "acme/demo", "branches": ["release"], "policy": "pull_request"}],
                       "capabilities": ["github-pr-merge-v1", "github-pr-open-v1"]}),
            );
            w.patch_run(json!({"publish_mode": "pull_request_only", "publication_branch": "kordlet/fix-the-parser"}));
            w.patch_step("job-merge", json!({"publish_mode": "pull_request_only"}));
            w
        };
        let w = pr_world();
        assert!(w.authority(&Fake::default(), true, false).is_ok());
        let outside = Rejection::BadRequest("Publication is outside current owner authorization".into());
        // The step and the run must agree on the mode.
        let mut w = pr_world();
        w.patch_step("job-merge", json!({"publish_mode": null}));
        assert_eq!(w.authority(&Fake::default(), true, false), Err(outside.clone()));
        let mut w = pr_world();
        w.patch_run(json!({"publish_mode": null}));
        assert_eq!(w.authority(&Fake::default(), true, false), Err(outside.clone()));
        // Only into the branch the run's source came from.
        let mut w = pr_world();
        w.patch_run(json!({"target_branch": "release"}));
        w.patch_step("job-merge", json!({"target_branch": "release"}));
        assert_eq!(w.authority(&Fake::default(), true, false), Err(outside));
        // A worker without a scope for the repository does not publish.
        let mut w = pr_world();
        w.patch(
            kordlet_domain::entities::worker::KIND,
            "worker-1",
            json!({"publication_scopes": [{"repo": "acme/other", "branches": ["main"], "policy": "pull_request"}]}),
        );
        assert!(w.authority(&Fake::default(), true, false).is_err());
    }

    // PR-OPEN-CAPABILITY-01: at claim time, a worker that advertises only the merge capability (built before
    // pull-request-only publication, or v1) is not admitted to a step that only opens a pull request; it still is to a
    // merge.
    #[test]
    fn only_a_worker_that_can_open_a_pull_request_without_merging_publishes_one() {
        let pr_world = |capabilities: Value| {
            let mut w = World::new();
            let mut p = project();
            p["source_sync"] = json!({"branches": ["main"], "default_branch": "main"});
            w.config = Config::from_v1(&json!({"projects": {"demo": p}}));
            w.patch(
                kordlet_domain::entities::worker::KIND,
                "worker-1",
                json!({"capabilities": capabilities}),
            );
            w.patch_run(json!({"publish_mode": "pull_request_only", "publication_branch": "kordlet/fix-the-parser"}));
            w.patch_step("job-merge", json!({"publish_mode": "pull_request_only"}));
            w
        };
        let unhealthy =
            Rejection::BadRequest("The exact publication worker is not currently authorized and healthy".into());
        let w = pr_world(json!(["github-pr-merge-v1"]));
        assert_eq!(w.authority(&Fake::default(), true, false), Err(unhealthy.clone()));
        let w = pr_world(json!(["github-pr-open-v1"]));
        assert_eq!(w.authority(&Fake::default(), true, false), Err(unhealthy));
        let w = pr_world(json!(["github-pr-merge-v1", "github-pr-open-v1"]));
        assert!(w.authority(&Fake::default(), true, false).is_ok());
        // A merge needs only the merge capability.
        let mut w = World::new();
        w.patch(
            kordlet_domain::entities::worker::KIND,
            "worker-1",
            json!({"capabilities": ["github-pr-merge-v1"]}),
        );
        assert!(w.authority(&Fake::default(), true, false).is_ok());
    }

    #[test]
    fn a_completed_receipt_is_admitted_without_the_ci_recovery_root() {
        let mut w = World::new();
        w.patch_run(json!({"ci_recovery_root_run_id": "run-root", "ci_recovery_root_card_id": "card-root"}));
        let fake = Fake {
            refuse_ci_root: true,
            ..Fake::default()
        };
        assert!(
            w.authority(&fake, true, false).is_err(),
            "a new lease stays fenced by the CI gates"
        );
        assert!(w.authority(&fake, true, true).is_ok());
        assert_eq!(fake.eligible_calls.borrow().last().unwrap().1, None);
    }

    // -----------------------------------------------------------------------------------------------------------
    // Validation (controller.py:1162-1195).

    fn validate(w: &World, result: &Map<String, Value>, operator: bool) -> Result<Value, Rejection> {
        validate_with(
            &Fake::default(),
            &w.view,
            &w.config,
            &w.run(),
            &w.step("job-merge"),
            result,
            operator,
            NOW,
        )
    }

    #[test]
    fn a_pending_answer_yields_exactly_the_anchor() {
        let w = World::new();
        assert_eq!(
            validate(&w, &pending_result(), false),
            Ok(
                json!({"pending": true, "pr_number": 7, "pr_url": "https://github.com/acme/demo/pull/7",
                "head": head(), "target_branch": "main", "phase": "waiting_checks"})
            )
        );
        assert!(validate(&w, &operator_result(false), true).is_ok());
    }

    #[test]
    fn a_pending_answer_with_wrong_source_or_identity_is_refused() {
        // test_publication_wait.py::test_pending_with_wrong_source_is_blocked and
        // ::test_substituted_pending_pr_and_worker_reconciliation_claim_are_rejected
        let mismatch = bad("Pending publication does not match the exact authorized PR and source");
        let w = World::new();
        let mutations: Vec<Mutation> = vec![
            Box::new(|r| r["ok"] = json!(true)),
            Box::new(|r| r["error"] = json!("merge_failed")),
            Box::new(|r| r["data"]["publication_pending"]["pending"] = json!(1)),
            Box::new(|r| r["data"]["publication_pending"]["pr_number"] = json!(true)),
            Box::new(|r| r["data"]["publication_pending"]["pr_number"] = json!(0)),
            Box::new(|r| r["data"]["publication_pending"]["pr_number"] = json!(2_147_483_648_i64)),
            Box::new(|r| r["data"]["publication_pending"]["phase"] = json!("reconciling")),
            Box::new(|r| r["data"]["publication_pending"]["head"] = json!(base())),
            Box::new(|r| r["data"]["publication_pending"]["target_branch"] = json!("release")),
            Box::new(|r| r["data"]["publication_pending"]["pr_url"] = json!("https://example.com/pull/7")),
            Box::new(|r| r["data"]["git"]["head"] = json!(base())),
            Box::new(|r| r["data"]["git"]["base_commit"] = json!(head())),
            Box::new(|r| r["data"]["publication_pending"] = json!("pending")),
            Box::new(|r| r["data"] = json!([])),
        ];
        for (i, mutate) in mutations.iter().enumerate() {
            let mut result = Value::Object(pending_result());
            mutate(&mut result);
            assert_eq!(validate(&w, &obj(result), false), Err(mismatch.clone()), "mutation {i}");
        }
        let mut w = World::new();
        w.patch_step(
            "job-merge",
            json!({"publication_pending": {"pending": true, "pr_number": 6,
            "pr_url": "https://github.com/acme/demo/pull/6", "head": head(), "target_branch": "main",
            "phase": "waiting_checks"}}),
        );
        assert_eq!(
            validate(&w, &pending_result(), false),
            Err(bad("The original publication identity cannot be replaced"))
        );
    }

    #[test]
    fn workers_cannot_assert_owner_reconciliation_and_need_enrolled_evidence() {
        // test_publication_wait.py::test_worker_cannot_assert_owner_preflight and
        // ::test_pending_with_nonzero_command_is_blocked
        let w = World::new();
        for key in ["reconciled_via", "confirmed_merged"] {
            let mut result = pending_result();
            result["data"]["publication_pending"][key] = json!("github_api");
            assert_eq!(
                validate(&w, &result, false),
                Err(bad("Workers cannot assert owner reconciliation"))
            );
        }
        let evidence = bad("Pending publication requires successful enrolled command evidence");
        for commands in [
            json!([{"argv": ["@adapter:github-merge"], "returncode": 1}]),
            json!([{"argv": ["gh", "pr", "merge"], "returncode": 0}]),
            json!([{"argv": ["@adapter:github-merge"], "returncode": 0, "error": "timeout"}]),
            json!([{"argv": ["@adapter:github-merge"], "returncode": 0, "error": false}]),
            json!([]),
            json!(null),
        ] {
            let mut result = pending_result();
            result["data"]["commands"] = commands.clone();
            assert_eq!(validate(&w, &result, false), Err(evidence.clone()), "{commands}");
        }
        let mut result = pending_result();
        result["data"]["commands"][0]["error"] = json!("");
        assert!(validate(&w, &result, false).is_ok());
        let mut owner = operator_result(false);
        owner["data"]["publication_pending"]["reconciled_via"] = json!("worker");
        assert_eq!(
            validate(&w, &owner, true),
            Err(bad(
                "Operator publication recovery requires the independent GitHub preflight"
            ))
        );
        let mut owner = operator_result(false);
        owner["data"]["publication_pending"]["confirmed_merged"] = json!("yes");
        assert_eq!(
            validate(&w, &owner, true),
            Err(bad("Invalid independent merged-state observation"))
        );
    }

    // -----------------------------------------------------------------------------------------------------------
    // Waiting and stopping (controller.py:1197-1255).

    fn wait(
        w: &mut World,
        fake: &Fake,
        result: Option<&Map<String, Value>>,
        operator: bool,
    ) -> Result<WaitOutcome, Rejection> {
        let run = w.run();
        let step = w.step("job-merge");
        let mut ctx = w.ctx();
        wait_with(fake, &mut ctx, &run, &step, result, operator)
    }

    #[test]
    fn a_pending_answer_requeues_the_same_step_for_the_same_pr() {
        // test_publication_wait.py::test_pending_requeues_same_job_and_duplicate_completion_is_durable
        let mut w = World::new();
        let fake = Fake::default();
        let outcome = wait(&mut w, &fake, Some(&pending_result()), false).unwrap();
        let WaitOutcome::Waiting(decision) = outcome else {
            panic!("not waiting: {outcome:?}");
        };
        assert_eq!(
            kinds(&decision.events),
            ["step.fields_set", "run.fields_set", "publication.waiting"]
        );
        assert_eq!(
            v1_data(&decision.events, "publication.waiting"),
            json!({"job_id": "job-merge", "pr_number": 7, "not_before": (NOW_S as f64) + 120.0, "poll": 1,
                "limit": 90, "operator": false, "verification_only": false})
        );
        w.apply(&decision);
        let step = w.step("job-merge").to_v1();
        assert_eq!(step["status"], "queued");
        assert_eq!(step["worker_id"], Value::Null);
        assert_eq!(step["lease_token"], Value::Null);
        assert_eq!(step["lease_until"], Value::Null);
        assert_eq!(step["routing"], json!({}));
        assert_eq!(step["attempt"], 1, "a poll is a new attempt only when it is leased");
        for gone in [
            "result_hash",
            "started_at",
            "routing_pending",
            "completed_at",
            POLLING_KEY,
        ] {
            assert!(step.get(gone).is_none(), "{gone}");
        }
        assert_eq!(step["publication_pending"]["pr_number"], 7);
        assert_eq!(step["publication_not_before"], json!((NOW_S as f64) + 120.0));
        let history = step["attempt_history"].as_array().unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0]["reason"], "publication_pending");
        assert_eq!(history[0]["worker_id"], "worker-1");
        let counters = polling(&w.view, &w.step("job-merge")).unwrap();
        assert_eq!(
            counters,
            json!({"first_pending_at": NOW_S as f64, "deadline": NOW_S as f64 + 10_800.0, "polls": 1})
        );
        let run = w.run().to_v1();
        assert_eq!(run["status"], "merging");
        assert_eq!(run["summary"], "Waiting for GitHub checks on the existing PR");
        assert_eq!(
            run["publication_wait"],
            json!({"status": "waiting", "job_id": "job-merge", "pr_number": 7,
                "summary": "Waiting for GitHub checks on the existing PR", "not_before": NOW_S as f64 + 120.0,
                "attempt": 1, "limit": 90, "updated_at": "2023-11-14T22:13:20+00:00"})
        );
    }

    /// `EffectReconcile` (P4-03): the merge attempt's effect, recorded at its claim, made uncertain by a failed
    /// attempt (v1 blocks the run), then read back. Answers the effect's id.
    fn uncertain_merge(w: &mut World) -> String {
        use kordlet_domain::command::effect::{Cmd, effect_of_attempt, record_claim};
        use kordlet_domain::engine::{Actor, Command, Submission, decide};
        w.flags.set(kordlet_types::Flag::EffectReconcile, true);
        let run = w.run();
        let step = w.step("job-merge").to_v1();
        let events = record_claim(&mut w.ctx(), &run, step.as_object().unwrap(), 1, &head(), "worker-1");
        w.view.apply_events(&events);
        let id = effect_of_attempt(&w.view, "job-merge", 1).unwrap().id;
        w.patch_step(
            "job-merge",
            json!({"status": "failed", "result": {"ok": false, "summary": "the merge helper was cut off"}}),
        );
        w.patch_run(json!({"status": "blocked"}));
        let mark = Cmd::Mark {
            effect_id: id.clone(),
            to: kordlet_domain::effect::EffectState::Unknown,
            reason: kordlet_domain::command::effect::WORKER_REPORTED.into(),
        };
        let d = decide(
            &mut w.ctx(),
            Submission::new(Command::Effect(mark), Actor::new("system")),
        )
        .unwrap();
        w.apply(&d);
        id
    }

    fn read_back(w: &mut World, id: &str, observation: kordlet_types::events::effect::Observation) {
        use kordlet_domain::command::effect::Cmd;
        use kordlet_domain::engine::{Actor, Command, Submission, decide};
        let observe = Cmd::Observe {
            effect_id: id.into(),
            observation,
        };
        let d = decide(
            &mut w.ctx(),
            Submission::new(Command::Effect(observe), Actor::new("system")),
        )
        .unwrap();
        w.apply(&d);
    }

    // A read-back that finds the exact pull request merged from the verified head does what the owner's
    // reconciliation of that pull request does: the same merge step is queued once more to verify it and write its
    // proof, through the operator path of `_publication_wait` with the controller's own forge read.
    #[test]
    fn a_read_back_that_finds_the_merged_pull_request_verifies_it_as_the_owner_would() {
        use kordlet_domain::command::effect::settle_with;
        use kordlet_types::events::effect::Observation;
        let mut w = World::new();
        let fake = Fake::default();
        let id = uncertain_merge(&mut w);
        read_back(
            &mut w,
            &id,
            Observation::Pr {
                found: true,
                merged: true,
                merge_commit: Some("c".repeat(40)),
                number: Some(7),
                head: Some(head()),
            },
        );
        let decision = settle_with(&fake, &mut w.ctx(), &id).unwrap();
        assert!(
            kinds(&decision.events).contains(&"publication.reconciled".to_string()),
            "{:?}",
            kinds(&decision.events)
        );
        assert_eq!(
            v1_data(&decision.events, "publication.waiting")["operator"],
            json!(true)
        );
        w.apply(&decision);
        let step = w.step("job-merge").to_v1();
        assert_eq!(step["status"], "queued");
        assert_eq!(step["publication_pending"]["pr_number"], 7);
        assert_eq!(step["publication_pending"]["phase"], "reconciling");
        assert_eq!(step["publication_pending"]["head"], json!(head()));
        let run = w.run().to_v1();
        assert_eq!(run["status"], "merging");
        assert_eq!(run["summary"], "Verifying the known GitHub PR");
        // The run moved on: the same verdict, settled again, changes nothing.
        assert!(settle_with(&fake, &mut w.ctx(), &id).unwrap().events.is_empty());
    }

    // A read-back of a merged pull request of another head, or one still open, never verifies anything: the blocked
    // run stays the owner's.
    #[test]
    fn a_read_back_of_another_head_or_an_open_pull_request_leaves_the_run_to_the_owner() {
        use kordlet_domain::command::effect::settle_with;
        use kordlet_types::events::effect::Observation;
        for (merged, seen_head) in [(true, "d".repeat(40)), (false, head())] {
            let mut w = World::new();
            let fake = Fake::default();
            let id = uncertain_merge(&mut w);
            read_back(
                &mut w,
                &id,
                Observation::Pr {
                    found: true,
                    merged,
                    merge_commit: merged.then(|| "c".repeat(40)),
                    number: Some(7),
                    head: Some(seen_head),
                },
            );
            assert!(settle_with(&fake, &mut w.ctx(), &id).unwrap().events.is_empty());
            assert_eq!(w.step("job-merge").to_v1()["status"], "failed");
            assert_eq!(w.run().to_v1()["status"], "blocked");
        }
    }

    #[test]
    fn the_poll_budget_is_kept_across_polls_and_never_reset() {
        // test_publication_wait.py::test_poll_budget_is_not_reset_by_another_successful_pending_command
        let mut w = World::new();
        w.view.volatile.insert(
            ("step".into(), "job-merge".into(), POLLING_KEY.into()),
            json!({"first_pending_at": NOW_S as f64 - 600.0, "deadline": NOW_S as f64 + 100.0, "polls": 4}),
        );
        w.patch_step(
            "job-merge",
            json!({"publication_pending": pending_result()["data"]["publication_pending"]}),
        );
        let decision = wait(&mut w, &Fake::default(), Some(&pending_result()), false)
            .unwrap()
            .into_decision();
        w.apply(&decision);
        assert_eq!(
            polling(&w.view, &w.step("job-merge")).unwrap(),
            json!({"first_pending_at": NOW_S as f64 - 600.0, "deadline": NOW_S as f64 + 100.0, "polls": 5})
        );
        // An imported v1 document keeps its counters in the step until the first v2 poll moves them.
        let mut w = World::new();
        w.patch_step(
            "job-merge",
            json!({"publication_polling": {"first_pending_at": 1.5, "deadline": 2e9, "polls": 2.0}}),
        );
        let decision = wait(&mut w, &Fake::default(), Some(&pending_result()), false)
            .unwrap()
            .into_decision();
        w.apply(&decision);
        assert!(w.step("job-merge").to_v1().get(POLLING_KEY).is_none());
        assert_eq!(polling(&w.view, &w.step("job-merge")).unwrap()["polls"], json!(3.0));
    }

    #[test]
    fn a_spent_budget_stops_for_the_owner() {
        // test_publication_wait.py::test_deadline_bounds_queued_poll_even_without_worker
        let budgets = [
            json!({"first_pending_at": NOW_S as f64 - 60.0, "deadline": NOW_S as f64 + 60.0, "polls": 90}),
            json!({"first_pending_at": NOW_S as f64 - 10_800.0, "deadline": NOW_S as f64, "polls": 3}),
        ];
        for counters in budgets {
            let mut w = World::new();
            w.view.volatile.insert(
                ("step".into(), "job-merge".into(), POLLING_KEY.into()),
                counters.clone(),
            );
            let fake = Fake::default();
            let outcome = wait(&mut w, &fake, Some(&pending_result()), false).unwrap();
            let WaitOutcome::Stopped(decision) = outcome else {
                panic!("not stopped: {counters}");
            };
            assert_eq!(
                kinds(&decision.events),
                [
                    "step.fields_set",
                    "run.fields_set",
                    "run.fields_set",
                    "publication.wait_stopped"
                ]
            );
            assert_eq!(
                fake.finished.borrow().as_slice(),
                &[(
                    RunStatus::Blocked,
                    EXHAUSTED_SUMMARY.to_string(),
                    Some(BlockCause::PublicationStopped)
                )]
            );
            w.apply(&decision);
            let step = w.step("job-merge").to_v1();
            assert_eq!(step["status"], "blocked");
            assert_eq!(
                step["publication_pending"]["pr_number"], 7,
                "the anchor is recorded before stopping"
            );
            assert_eq!(step["completed_at"], "2023-11-14T22:13:20+00:00");
            let run = w.run().to_v1();
            assert_eq!(run["publication_wait"]["status"], "needs_owner");
            assert_eq!(run["publication_wait"]["pr_number"], 7);
            assert_eq!(run["status"], "blocked");
            assert_eq!(
                v1_data(&decision.events, "publication.wait_stopped"),
                json!({"job_id": "job-merge", "reason": EXHAUSTED_SUMMARY})
            );
            // The owner cannot restart automatic polling past the budget.
            let mut w = World::new();
            w.view
                .volatile
                .insert(("step".into(), "job-merge".into(), POLLING_KEY.into()), counters);
            assert_eq!(
                wait(&mut w, &Fake::default(), Some(&operator_result(false)), true),
                Ok(WaitOutcome::NotResumed)
            );
        }
        let mut w = World::new();
        w.patch_step("job-merge", json!({"attempt": 100}));
        assert!(matches!(
            wait(&mut w, &Fake::default(), Some(&pending_result()), false),
            Ok(WaitOutcome::Stopped(_))
        ));
    }

    #[test]
    fn the_owner_may_verify_an_already_merged_pr_once_past_the_budget() {
        let mut w = World::new();
        let counters = json!({"first_pending_at": 1.0, "deadline": 2.0, "polls": 90});
        w.view
            .volatile
            .insert(("step".into(), "job-merge".into(), POLLING_KEY.into()), counters);
        let decision = wait(&mut w, &Fake::default(), Some(&operator_result(true)), true)
            .unwrap()
            .into_decision();
        assert_eq!(
            v1_data(&decision.events, "publication.waiting")["verification_only"],
            json!(true)
        );
        assert_eq!(
            v1_data(&decision.events, "publication.waiting")["not_before"],
            json!(NOW_S as f64)
        );
        w.apply(&decision);
        let step = w.step("job-merge").to_v1();
        assert_eq!(step["publication_verification_only"], json!(true));
        assert_eq!(step["operator_verification_used"], json!(true));
        assert_eq!(step["operator_verification_until"], json!(NOW_S as f64 + 300.0));
        assert_eq!(step["attempt_history"][0]["reason"], "operator_publication_reconcile");
        assert_eq!(
            polling(&w.view, &w.step("job-merge")).unwrap()["polls"],
            json!(90),
            "not counted as a poll"
        );
        assert_eq!(w.run().to_v1()["summary"], "Verifying the known GitHub PR");
        // Used once: a second verification is refused, and a verification-only step never polls again.
        assert_eq!(
            wait(&mut w, &Fake::default(), Some(&operator_result(true)), true),
            Ok(WaitOutcome::NotResumed)
        );
        w.patch_step("job-merge", json!({"status": "running", "worker_id": "worker-1"}));
        assert!(matches!(
            wait(&mut w, &Fake::default(), Some(&pending_result()), false),
            Ok(WaitOutcome::Stopped(_))
        ));
    }

    #[test]
    fn invalid_or_cancelled_waits_never_reopen_the_publication() {
        // test_publication_wait.py::test_pause_and_cancel_never_reopen_pending_publication
        let mut w = World::new();
        let mut wrong = pending_result();
        wrong["data"]["publication_pending"]["head"] = json!(base());
        assert!(wait(&mut w, &Fake::default(), Some(&wrong), false).is_err());
        assert_eq!(
            wait(&mut w, &Fake::default(), Some(&wrong), true),
            Ok(WaitOutcome::NotResumed)
        );
        w.patch_run(json!({"status": "cancelled"}));
        assert_eq!(
            wait(&mut w, &Fake::default(), Some(&pending_result()), false),
            Err(bad("Publication is outside current owner authorization"))
        );
        let mut w = World::new();
        w.patch_step("job-merge", json!({"result": pending_result()}));
        assert!(
            matches!(wait(&mut w, &Fake::default(), None, false), Ok(WaitOutcome::Waiting(_))),
            "the stored result"
        );
    }

    #[test]
    fn waiting_clears_only_this_failures_owner_recovery_notice() {
        let mut w = World::new();
        w.patch_run(json!({"recovery": {"job_id": "job-merge", "action": "wait"}}));
        put_v1(
            &mut w.view,
            kordlet_domain::entities::settings::KIND,
            json!({"id": "recovery:run-1", "key": "recovery:run-1",
                "data": {"waiting": {"job-merge": {"since": 1}, "job-other": {"since": 2}}, "spent": 3}}),
        );
        let decision = wait(&mut w, &Fake::default(), Some(&pending_result()), false)
            .unwrap()
            .into_decision();
        w.apply(&decision);
        assert!(w.run().to_v1().get("recovery").is_none());
        assert_eq!(
            w.view.setting("recovery:run-1"),
            Some(json!({"waiting": {"job-other": {"since": 2}}, "spent": 3}))
        );
        let mut w = World::new();
        w.patch_run(json!({"recovery": {"job_id": "job-other"}}));
        let decision = wait(&mut w, &Fake::default(), Some(&pending_result()), false)
            .unwrap()
            .into_decision();
        w.apply(&decision);
        assert_eq!(w.run().to_v1()["recovery"], json!({"job_id": "job-other"}));
    }

    #[test]
    fn stopping_blocks_the_step_and_finishes_the_run_once() {
        // test_publication_wait.py::test_resumed_command_failure_stops_known_pr_without_stale_waiting_status
        let mut w = World::new();
        w.patch_step("job-merge", json!({"routing_pending": {"ticket": "t"}}));
        let fake = Fake::default();
        let run = w.run();
        let step = w.step("job-merge");
        let events = {
            let mut ctx = w.ctx();
            stop_with(
                &fake,
                &mut ctx,
                &run,
                &step,
                &step,
                "Publication stopped on the existing PR: failed",
            )
        };
        assert_eq!(fake.finished.borrow().len(), 1);
        w.view.apply_events(&events);
        let step = w.step("job-merge").to_v1();
        assert_eq!(step["status"], "blocked");
        assert!(step.get("routing_pending").is_none());
        assert_eq!(
            w.run().to_v1()["publication_wait"]["pr_number"],
            Value::Null,
            "no anchor, no number"
        );
    }

    // -----------------------------------------------------------------------------------------------------------
    // Owner reconciliation (publication.py:30-118).

    fn reconcile_world() -> World {
        let mut w = World::new();
        w.patch_run(json!({"status": "blocked"}));
        w.patch_step(
            "job-merge",
            json!({"status": "failed", "result": {"ok": false, "summary": "merge failed",
            "data": {"commands": [{"returncode": 1}]}}}),
        );
        w
    }

    fn body() -> Map<String, Value> {
        obj(json!({"job_id": "job-merge", "pr_number": 7, "idempotency_key": "reconcile-known-pr"}))
    }

    fn pull_row() -> Value {
        json!({"number": 7, "html_url": "https://github.com/acme/demo/pull/7", "merged": false, "state": "open",
            "draft": false, "head": {"sha": head(), "ref": "codex/kordlet/run-1", "repo": {"full_name": "acme/demo"}},
            "base": {"ref": "main", "repo": {"full_name": "Acme/Demo"}}})
    }

    /// The test's own key for the facade's trusted read; the domain takes it as a separate parameter.
    const OBSERVATION_KEY: &str = "observation";

    /// Submits as the facade does: the client body alone, and the trusted read (if any) beside it.
    fn reconcile(w: &mut World, fake: &Fake, body: &Map<String, Value>) -> Result<Decision, Rejection> {
        let mut client = body.clone();
        let observation = match client.remove(OBSERVATION_KEY) {
            Some(Value::Object(map)) => Some(map),
            None => None,
            Some(other) => panic!("not an observation: {other}"),
        };
        let mut ctx = w.ctx();
        reconcile_with(fake, &mut ctx, "run-1", &client, observation.as_ref())
    }

    /// The first submission's read request.
    fn read_request(w: &mut World, fake: &Fake) -> Value {
        let decision = reconcile(w, fake, &body()).unwrap();
        assert!(decision.events.is_empty(), "the first submission writes nothing");
        let Reply::V1(reply) = decision.reply else {
            panic!("no read request");
        };
        reply[READ_REPLY_KEY].clone()
    }

    fn observed(request: &Value, pull: Value, branch: Option<Value>, age_s: f64) -> Map<String, Value> {
        let mut b = body();
        let mut observation =
            json!({"observed_at": NOW_S as f64 - age_s, "expected": request["expected"], "pull": pull});
        if let Some(branch) = branch {
            observation["branch"] = branch;
        }
        b.insert(OBSERVATION_KEY.into(), observation);
        b
    }

    fn branch_at(sha: String) -> Value {
        json!({"name": "main", "commit": {"sha": sha}})
    }

    #[test]
    fn a_known_open_pr_is_read_first_then_queued_for_one_verification() {
        // test_publication_reconcile.py::test_known_open_pr_uses_trusted_read_and_keeps_original_failed_command_evidence
        let mut w = reconcile_world();
        let fake = Fake::default();
        let request = read_request(&mut w, &fake);
        assert_eq!(request["pull_path"], "/pulls/7");
        assert_eq!(request["branch_path"], "/branches/main");
        assert_eq!(request["expected"]["head"], json!(head()));
        assert_eq!(request["expected"]["base"], json!(base()));
        let decision = reconcile(
            &mut w,
            &fake,
            &observed(&request, pull_row(), Some(branch_at(base())), 2.0),
        )
        .unwrap();
        let response = json!({"ok": true, "run_id": "run-1", "job_id": "job-merge", "pr_number": 7,
            "status": "merging", "next_attempt": 2});
        assert_eq!(decision.reply, Reply::V1(response.clone()));
        assert_eq!(
            kinds(&decision.events),
            [
                "step.fields_set",
                "run.fields_set",
                "publication.waiting",
                "settings.fields_set",
                "publication.reconciled"
            ]
        );
        assert_eq!(
            v1_data(&decision.events, "publication.reconciled"),
            json!({"job_id": "job-merge", "pr_number": 7, "actor": "operator"})
        );
        w.apply(&decision);
        let step = w.step("job-merge").to_v1();
        assert_eq!(step["publication_pending"]["phase"], "reconciling");
        assert_eq!(step["publication_not_before"], json!(NOW_S as f64));
        assert_eq!(
            step["result"]["data"]["commands"],
            json!([{"returncode": 1}]),
            "reconciliation never invents passed commands"
        );
        // A lost response is answered again from the durable receipt, with no read.
        assert_eq!(reconcile(&mut w, &fake, &body()).unwrap().reply, Reply::V1(response));
        let mut other = body();
        other.insert("pr_number".into(), json!(8));
        assert_eq!(
            reconcile(&mut w, &fake, &other).map(|d| d.reply),
            Err(Rejection::Conflict(
                "Reconciliation key was already used for another publication".into()
            ))
        );
        let (key, _) = reconcile_receipt("run-1", "job-merge", 7, "reconcile-known-pr");
        assert_eq!(w.view.setting(&key).unwrap()["response"]["next_attempt"], 2);
    }

    // A run whose automatic recovery stopped because a publication needs reconciling is `parked` (v2): the owner
    // reconciles its known PR exactly as for a blocked run, and the run goes back to merging.
    #[test]
    fn a_parked_run_reconciles_its_known_pr_like_a_blocked_one() {
        let mut w = reconcile_world();
        w.patch_run(json!({"status": "parked"}));
        let fake = Fake::default();
        let request = read_request(&mut w, &fake);
        let decision = reconcile(
            &mut w,
            &fake,
            &observed(&request, pull_row(), Some(branch_at(base())), 2.0),
        )
        .unwrap();
        let Reply::V1(reply) = decision.reply else {
            panic!("no reply");
        };
        assert_eq!((&reply["ok"], &reply["status"]), (&json!(true), &json!("merging")));
    }

    #[test]
    fn a_changed_destination_requires_integration_and_fresh_tests() {
        let mut w = reconcile_world();
        let fake = Fake::default();
        let request = read_request(&mut w, &fake);
        let result = reconcile(
            &mut w,
            &fake,
            &observed(&request, pull_row(), Some(branch_at("c".repeat(40))), 1.0),
        );
        assert_eq!(
            result.map(|d| d.reply),
            Err(Rejection::Conflict(
                "Destination changed; integrate and retest before publication".into()
            ))
        );
    }

    #[test]
    fn retargeted_foreign_closed_or_unknown_prs_never_schedule_publication() {
        // test_publication_reconcile.py::test_retarged_fork_closed_and_unknown_pr_never_schedule_publication
        let mutations: [NamedMutation; 7] = [
            ("target", |r| r["base"]["ref"] = json!("release")),
            ("source", |r| r["head"]["ref"] = json!("another-run")),
            ("fork", |r| r["head"]["repo"]["full_name"] = json!("foreign/demo")),
            ("closed", |r| r["state"] = json!("closed")),
            ("unknown", |r| r["merged"] = json!(null)),
            ("url", |r| r["html_url"] = json!("https://untrusted.example.com/pr/7")),
            ("draft", |r| r["draft"] = json!(true)),
        ];
        for (name, mutate) in mutations {
            let mut w = reconcile_world();
            let fake = Fake::default();
            let request = read_request(&mut w, &fake);
            let mut row = pull_row();
            mutate(&mut row);
            let result = reconcile(&mut w, &fake, &observed(&request, row, Some(branch_at(base())), 1.0));
            assert!(matches!(result, Err(Rejection::Conflict(_))), "{name}: {result:?}");
        }
    }

    #[test]
    fn a_source_change_or_a_stale_read_does_not_replay_publication() {
        // test_publication_reconcile.py::test_source_changes_while_reading_do_not_replay_publication
        let changed = Err(Rejection::Conflict(
            "Publication changed during reconciliation; inspect it again".into(),
        ));
        let mut w = reconcile_world();
        let fake = Fake::default();
        let request = read_request(&mut w, &fake);
        w.patch_step("job-merge", json!({"result_hash": "new-result"}));
        let result = reconcile(
            &mut w,
            &fake,
            &observed(&request, pull_row(), Some(branch_at(base())), 1.0),
        );
        assert_eq!(result.map(|d| d.reply), changed.clone());
        let mut w = reconcile_world();
        let request = read_request(&mut w, &fake);
        for age in [61.0, -1.0] {
            let result = reconcile(
                &mut w,
                &fake,
                &observed(&request, pull_row(), Some(branch_at(base())), age),
            );
            assert_eq!(result.map(|d| d.reply), changed.clone(), "age {age}");
        }
    }

    #[test]
    fn an_actually_merged_pr_queues_verification_without_claiming_done() {
        // test_publication_reconcile.py::test_actual_merged_pr_queues_independent_tree_verification_without_claiming_done
        let mut w = reconcile_world();
        let fake = Fake::default();
        let request = read_request(&mut w, &fake);
        let mut row = pull_row();
        row["merged"] = json!(true);
        row["state"] = json!("closed");
        row["merge_commit_sha"] = json!("d".repeat(40));
        let decision = reconcile(&mut w, &fake, &observed(&request, row.clone(), None, 1.0)).unwrap();
        w.apply(&decision);
        let step = w.step("job-merge").to_v1();
        assert_eq!(step["status"], "queued");
        assert!(step["result"]["data"].get("merge").is_none());
        assert_eq!(w.run().to_v1()["status"], "merging", "verifying, not completed");
        let mut w = reconcile_world();
        let request = read_request(&mut w, &fake);
        row["merge_commit_sha"] = json!("short");
        assert_eq!(
            reconcile(&mut w, &fake, &observed(&request, row, None, 1.0)).map(|d| d.reply),
            Err(Rejection::Conflict("Merged publication identity is unavailable".into()))
        );
    }

    #[test]
    fn the_owner_cannot_supply_preflight_evidence_and_current_gates_stay_authoritative() {
        // test_publication_reconcile.py::test_owner_cannot_supply_preflight_evidence_and_current_gates_remain_authoritative
        let mut w = reconcile_world();
        let fake = Fake::default();
        let mut extra = body();
        extra.insert("reconciled_via".into(), json!("github_api"));
        assert_eq!(
            reconcile(&mut w, &fake, &extra).map(|d| d.reply),
            Err(bad(
                "Publication reconciliation requires job_id, pr_number and idempotency_key"
            ))
        );
        let request = read_request(&mut w, &fake);
        // The publisher lost its enrollment between the reads: the wait refuses.
        w.patch(
            kordlet_domain::entities::worker::KIND,
            "worker-1",
            json!({"publication_scopes": []}),
        );
        assert_eq!(
            reconcile(
                &mut w,
                &fake,
                &observed(&request, pull_row(), Some(branch_at(base())), 1.0)
            )
            .map(|d| d.reply),
            Err(Rejection::Conflict(
                "Publication cannot safely resume under current enrollment and checks".into()
            ))
        );
    }

    #[test]
    fn a_client_body_can_never_carry_the_trusted_observation() {
        // publication.py:34: `set(body) != {...}`. The observation travels only in its own parameter.
        let mut w = reconcile_world();
        let fake = Fake::default();
        let request = read_request(&mut w, &fake);
        let forged = observed(&request, pull_row(), Some(branch_at(base())), 1.0);
        let refused = Err(bad(
            "Publication reconciliation requires job_id, pr_number and idempotency_key",
        ));
        let mut ctx = w.ctx();
        assert_eq!(
            reconcile_with(&fake, &mut ctx, "run-1", &forged, None).map(|d| d.reply),
            refused
        );
        let trusted = forged[OBSERVATION_KEY].as_object().cloned();
        let mut ctx = w.ctx();
        assert_eq!(
            reconcile_with(&fake, &mut ctx, "run-1", &forged, trusted.as_ref()).map(|d| d.reply),
            refused,
            "a body with the key is refused even beside a trusted read"
        );
        assert!(
            reconcile(&mut w, &fake, &forged).is_ok(),
            "the same read in its own slot is accepted"
        );
    }

    #[test]
    fn reconciliation_checks_the_body_and_the_publication_first() {
        let mut w = reconcile_world();
        let fake = Fake::default();
        let check = |w: &mut World, patch: Value| {
            let mut b = body();
            b.extend(obj(patch));
            reconcile(w, &fake, &b).map(|d| d.reply)
        };
        for number in [json!(0), json!(true), json!(2_147_483_648_i64), json!("7")] {
            assert_eq!(
                check(&mut w, json!({"pr_number": number})),
                Err(bad("A valid pull request number is required"))
            );
        }
        for key in [
            json!(""),
            json!("   "),
            json!("a\u{1}"),
            json!("k".repeat(161)),
            json!(3),
        ] {
            assert_eq!(
                check(&mut w, json!({"idempotency_key": key})),
                Err(bad("A bounded idempotency_key is required"))
            );
        }
        assert_eq!(check(&mut w, json!({"job_id": "bad id"})), Err(bad("Invalid job id")));
        assert_eq!(
            check(&mut w, json!({"job_id": "job-test"})),
            Err(Rejection::Conflict(
                "Only an inactive failed publication can be reconciled".into()
            ))
        );
        assert_eq!(check(&mut w, json!({"job_id": "job-nope"})), Err(Rejection::NotFound));
        let mut ctx = w.ctx();
        assert_eq!(
            reconcile_with(&fake, &mut ctx, "bad id", &body(), None).map(|d| d.reply),
            Err(bad("Invalid run id"))
        );
        let mut w = reconcile_world();
        put_v1(
            &mut w.view,
            kordlet_domain::entities::step::KIND,
            json!({"id": "job-other", "run_id": "run-1",
            "stage": "implement", "status": "queued"}),
        );
        assert!(
            matches!(reconcile(&mut w, &fake, &body()), Err(Rejection::Conflict(_))),
            "an active step"
        );
        let mut w = reconcile_world();
        let fake = Fake::default();
        *fake.expected_commit.borrow_mut() = json!(null);
        assert_eq!(
            reconcile(&mut w, &fake, &body()).map(|d| d.reply),
            Err(Rejection::Conflict(
                "Exact verified publication source is unavailable".into()
            ))
        );
        assert_eq!(quote("release/1.2 x"), "release%2F1.2%20x");
    }

    // -----------------------------------------------------------------------------------------------------------
    // Merge readiness and follow-ups (publication.py:121-249).

    fn verified_world() -> World {
        let mut w = World::new();
        w.patch_run(json!({"status": "verified"}));
        w
    }

    fn readiness(w: &World, fake: &Fake, allow_existing: bool) -> Result<Value, Rejection> {
        merge_readiness_with(fake, &w.view, &w.config, &w.run(), NOW, allow_existing)
    }

    #[test]
    fn merge_readiness_names_the_first_reason_a_verified_run_cannot_publish() {
        let w = verified_world();
        let fake = Fake::default();
        assert_eq!(
            readiness(&w, &fake, false),
            Ok(json!({"available": true, "source_head": head(), "target_branch": "main"}))
        );
        *fake.merged.borrow_mut() = Err(bad("x"));
        assert_eq!(
            readiness(&w, &fake, false).unwrap()["reason"],
            "Recorded publication could not be verified; reconcile it before another merge"
        );
        *fake.merged.borrow_mut() = Ok(Some(json!({"run_id": "run-0", "head": head()})));
        let merged = readiness(&w, &fake, false).unwrap();
        assert_eq!(
            merged["reason"],
            "This exact verified result is already merged into main"
        );
        assert_eq!(merged["already_merged"], true);
        assert_eq!(
            readiness(&w, &fake, true).unwrap()["available"],
            true,
            "a task may build on a merged result"
        );
        *fake.merged.borrow_mut() = Ok(None);
        let cases = [
            (
                json!({"merge_commands": [["gh", "pr", "merge"]]}),
                "Verified only; enable Merge into task branch in project settings to publish results",
            ),
            (
                json!({"merge_branches": []}),
                "Choose an enrolled destination branch before merging",
            ),
            (
                json!({"source_sync": {"branches": []}}),
                "The destination branch is outside enrolled source synchronization",
            ),
            (
                json!({"merge_worker": "worker-9"}),
                "Waiting for the enrolled GitHub publication worker",
            ),
        ];
        for (patch, reason) in cases {
            let mut w = verified_world();
            let mut p = project();
            p.as_object_mut().unwrap().extend(obj(patch.clone()));
            w.config = Config::from_v1(&json!({"projects": {"demo": p}}));
            assert_eq!(readiness(&w, &fake, false).unwrap()["reason"], reason, "{patch}");
        }
        let mut w = verified_world();
        w.view.seen.insert("worker-1".into(), TsUs(NOW.0 - 46_000_000));
        assert_eq!(
            readiness(&w, &fake, false).unwrap()["reason"],
            "Waiting for the enrolled GitHub publication worker"
        );
        *fake.verified_source.borrow_mut() = Err(bad(
            "The parent task must finish trusted tests and independent review first",
        ));
        assert_eq!(
            readiness(&w, &fake, false),
            Err(bad(
                "The parent task must finish trusted tests and independent review first"
            ))
        );
    }

    // PUBLISHER-ANY-01: without a pinned publisher, a verified run can publish when any fresh worker that serves the
    // project, may publish its repository into the destination and has the merge capability is online.
    #[test]
    fn merge_readiness_takes_any_qualifying_publisher_when_none_is_pinned() {
        let fake = Fake::default();
        let unpinned = || {
            let mut w = verified_world();
            let mut p = project();
            p.as_object_mut().unwrap().remove("merge_worker");
            w.config = Config::from_v1(&json!({"projects": {"demo": p}}));
            w
        };
        let w = unpinned();
        assert_eq!(readiness(&w, &fake, false).unwrap()["available"], true);
        let waiting = "Waiting for the enrolled GitHub publication worker";
        let refusals = [
            json!({"publication_scopes": [{"repo": "acme/demo", "branches": ["release"], "policy": "pull_request"}]}),
            json!({"capabilities": []}),
            json!({"projects": []}),
        ];
        for patch in refusals {
            let mut w = unpinned();
            w.patch(kordlet_domain::entities::worker::KIND, "worker-1", patch.clone());
            assert_eq!(readiness(&w, &fake, false).unwrap()["reason"], waiting, "{patch}");
        }
        let mut w = unpinned();
        w.view.seen.insert("worker-1".into(), TsUs(NOW.0 - 46_000_000));
        assert_eq!(readiness(&w, &fake, false).unwrap()["reason"], waiting);
        // Another fresh worker that qualifies stands in for a stale one.
        put_v1(
            &mut w.view,
            kordlet_domain::entities::worker::KIND,
            json!({"id": "worker-2", "machine": "host-b", "harnesses": ["codex"], "projects": ["demo"],
            "capacity": 1, "capabilities": ["github-pr-merge-v1"],
            "publication_scopes": [{"repo": "acme/demo", "branches": ["main"], "policy": "pull_request"}]}),
        );
        w.view.seen.insert("worker-2".into(), TsUs(NOW.0 - 5_000_000));
        assert_eq!(readiness(&w, &fake, false).unwrap()["available"], true);
    }

    fn child_run(id: &str, status: &str, kind: Option<&str>, digest: Option<&str>) -> Value {
        let mut continuation = json!({"source_run_id": "run-1", "source_head": head(), "seed_mode": "integration"});
        if let Some(kind) = kind {
            continuation["action_kind"] = json!(kind);
        }
        if let Some(digest) = digest {
            continuation["task_digest"] = json!(digest);
        }
        json!({"id": id, "project": "demo", "status": status, "target_branch": "main", "card_id": format!("card-{id}"),
            "continuation": continuation})
    }

    #[test]
    fn the_existing_follow_up_is_the_newest_live_child_of_the_same_kind() {
        let mut w = verified_world();
        for child in [
            child_run("run-a", "completed", None, None),
            child_run("run-b", "testing", None, None),
            child_run("run-c", "failed", None, None),
            child_run("run-d", "testing", Some("task"), Some(&hex_digest("Add a flag"))),
        ] {
            put_v1(&mut w.view, kordlet_domain::entities::run::KIND, child);
        }
        let run = w.run();
        let found = existing(&w.view, &run, &json!("main"), &json!(head()), None).unwrap();
        assert_eq!(found["id"], "run-b");
        let task = json!({"kind": "task", "text": "Add a flag"});
        assert_eq!(
            existing(&w.view, &run, &json!("main"), &json!(head()), Some(&task)).unwrap()["id"],
            "run-d"
        );
        let other = json!({"kind": "task", "text": "Something else"});
        assert!(existing(&w.view, &run, &json!("main"), &json!(head()), Some(&other)).is_none());
        assert!(existing(&w.view, &run, &json!("release"), &json!(head()), None).is_none());
        assert!(existing(&w.view, &run, &json!("main"), &json!(base()), None).is_none());
        assert_eq!(
            readiness(&w, &Fake::default(), false).unwrap()["existing_run_id"],
            "run-b"
        );
    }

    fn hex_digest(text: &str) -> String {
        kordlet_types::sha256(text.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    #[test]
    fn preparing_a_merge_reads_the_destination_outside_any_transaction() {
        let w = verified_world();
        let fake = Fake::default();
        let request = json!({"kind": "merge", "text": "merge"});
        let run = w.run();
        assert_eq!(
            prepare_merge_followup_with(&fake, &w.view, &w.config, &run, &request, &json!({}), NOW),
            Err(Rejection::Forbidden("Merge authority is required".into()))
        );
        *fake.merged.borrow_mut() = Ok(Some(json!({"head": "e".repeat(40)})));
        let context = json!({"merge": true});
        // Already merged: a merge is refused, a task proceeds and compares against the stored publication.
        assert!(prepare_merge_followup_with(&fake, &w.view, &w.config, &run, &request, &context, NOW).is_err());
        let task = json!({"kind": "task", "text": "Add a flag"});
        let Ok(Prepare::Read(read)) =
            prepare_merge_followup_with(&fake, &w.view, &w.config, &run, &task, &context, NOW)
        else {
            panic!("no read");
        };
        assert_eq!(read.branch_path(), "/branches/main");
        let branch = branch_at("f".repeat(40));
        assert_eq!(
            read.compare_path(&branch),
            Some(format!("/compare/{}...{}", "e".repeat(40), "f".repeat(40)))
        );
        let compare = json!({"status": "ahead", "merge_base_commit": {"sha": "e".repeat(40)}});
        let prepared = finish_merge_followup(&read, &branch, Some(&compare), NOW_S as f64).unwrap();
        assert_eq!(
            prepared,
            json!({"parent_id": "run-1", "source_head": head(), "target_branch": "main", "base_commit": "f".repeat(40),
                "already_integrated": true, "observed_at": NOW_S as f64})
        );
        let diverged = json!({"status": "diverged", "merge_base_commit": {"sha": "e".repeat(40)}});
        assert_eq!(
            finish_merge_followup(&read, &branch, Some(&diverged), 1.0).unwrap()["already_integrated"],
            false
        );
        for wrong in [
            json!({"name": "release", "commit": {"sha": "f".repeat(40)}}),
            json!({"name": "main"}),
            json!([]),
        ] {
            assert_eq!(
                finish_merge_followup(&read, &wrong, None, 1.0),
                Err(bad("The current destination revision could not be verified"))
            );
        }
        // An existing child answers at once.
        let mut w = verified_world();
        put_v1(
            &mut w.view,
            kordlet_domain::entities::run::KIND,
            child_run("run-b", "testing", None, None),
        );
        let fake = Fake::default();
        let run = w.run();
        let Ok(Prepare::Ready(ready)) =
            prepare_merge_followup_with(&fake, &w.view, &w.config, &run, &request, &context, NOW)
        else {
            panic!("not ready");
        };
        assert_eq!(ready["existing_run_id"], "run-b");
    }

    #[test]
    fn starting_a_merge_follow_up_creates_one_integration_child() {
        let mut w = verified_world();
        let fake = Fake::default();
        let run = w.run();
        let request = json!({"kind": "merge", "text": "merge"});
        let prepared = json!({"parent_id": "run-1", "source_head": head(), "target_branch": "main",
            "base_commit": "f".repeat(40), "already_integrated": true, "observed_at": NOW_S as f64 - 5.0});
        let context = json!({"merge": true, "_publication_preflight": prepared});
        let decision = {
            let mut ctx = w.ctx();
            start_merge_followup_with(&fake, &mut ctx, &run, &request, &context).unwrap()
        };
        assert_eq!(
            decision.reply,
            Reply::V1(json!({"run_id": "run-child", "card_id": "card-child", "status": "queued"}))
        );
        let spec = fake.children.borrow()[0].clone();
        assert_eq!(spec.base_commit, json!("f".repeat(40)));
        assert_eq!(spec.seed_mode, "integration");
        assert_eq!(spec.completion_action, "merge");
        assert_eq!(
            spec.source_context,
            json!({"github_repo": "acme/demo", "branch": "main"})
        );
        assert_eq!(
            spec.request["text"],
            "Merge verified results into main.\n\nFix the parser\nwith details"
        );
        assert_eq!(spec.external_plan["summary"], "Integrate verified results into main");
        assert_eq!(spec.external_plan["tasks"][0]["harness"], "codex");
        w.view.apply_events(&decision.events);
        let child = w.view.run("run-child").unwrap().to_v1();
        assert_eq!(child["publication_requested"], true);
        assert_eq!(child["publication_title"], "Fix the parser");
        assert_eq!(child["continuation"]["action_kind"], "merge");
        assert_eq!(child["continuation"]["already_integrated"], true);
        // A stale or foreign preparation is refused; a task needs task text.
        for stale in [
            json!({"merge": true, "_publication_preflight": {"parent_id": "run-1", "source_head": head(),
                "target_branch": "main", "base_commit": "f".repeat(40), "observed_at": NOW_S as f64 - 61.0}}),
            json!({"merge": true, "_publication_preflight": {"parent_id": "run-2", "source_head": head(),
                "target_branch": "main", "observed_at": NOW_S as f64}}),
            json!({"merge": true}),
        ] {
            let mut ctx = w.ctx();
            assert_eq!(
                start_merge_followup_with(&Fake::default(), &mut ctx, &run, &request, &stale).map(|d| d.reply),
                Err(bad(
                    "Merge preparation changed; prepare the exact source and destination again"
                ))
            );
        }
        let mut ctx = w.ctx();
        assert_eq!(
            start_task_followup_with(&Fake::default(), &mut ctx, &run, &request, &context).map(|d| d.reply),
            Err(bad("A new task is required"))
        );
        let task = json!({"kind": "task", "text": "Add a flag\nand docs"});
        let decision = start_task_followup_with(&fake, &mut ctx, &run, &task, &context).unwrap();
        let spec = fake.children.borrow()[1].clone();
        assert!(
            spec.external_plan["tasks"][0]["prompt"]
                .as_str()
                .unwrap()
                .ends_with("follow-up within its project scope:\nAdd a flag\nand docs")
        );
        assert_eq!(spec.request, task);
        w.view.apply_events(&decision.events);
        let child = w.view.run("run-child").unwrap().to_v1();
        assert_eq!(child["publication_title"], "Add a flag");
        assert_eq!(child["continuation"]["task_digest"], hex_digest("Add a flag\nand docs"));
    }

    #[test]
    fn the_compare_path_refuses_a_head_that_is_not_a_full_commit_id() {
        let w = verified_world();
        let fake = Fake::default();
        *fake.merged.borrow_mut() = Ok(Some(json!({"head": "e".repeat(40)})));
        let task = json!({"kind": "task", "text": "Add a flag"});
        let Ok(Prepare::Read(read)) =
            prepare_merge_followup_with(&fake, &w.view, &w.config, &w.run(), &task, &json!({"merge": true}), NOW)
        else {
            panic!("no read");
        };
        // v1 checks the head with re.fullmatch before it reads the compare (publication.py:187-188).
        for sha in [
            json!("F".repeat(40)),
            json!("f".repeat(39)),
            json!(format!("{}/../../x", "f".repeat(40))),
            json!("../../repos/other/compare/a...b"),
            json!(40),
            Value::Null,
        ] {
            let branch = json!({"name": "main", "commit": {"sha": sha}});
            assert_eq!(read.compare_path(&branch), None, "{branch}");
        }
        assert!(read.compare_path(&branch_at("f".repeat(40))).is_some());
    }

    #[test]
    fn the_clockless_seams_fail_closed_instead_of_panicking() {
        use kordlet_domain::publication::authority::{UNCLOCKED_AUTHORITY, authority};
        use kordlet_domain::publication::validate::{UNCLOCKED_VALIDATE, validate};
        let w = World::new();
        let step = w.step("job-merge");
        assert_eq!(
            authority(&w.view, &w.config, &w.run(), &step, true, true),
            Err(Rejection::Forbidden(UNCLOCKED_AUTHORITY.into()))
        );
        assert_eq!(
            validate(&w.view, &w.config, &w.run(), &step, &pending_result(), false),
            Err(Rejection::Forbidden(UNCLOCKED_VALIDATE.into()))
        );
    }

    #[test]
    fn the_integration_prompt_clips_like_v1() {
        let long = "x".repeat(10_000);
        let prompt = integration_prompt(&long, &json!({"kind": "merge"}));
        assert!(prompt.ends_with(&"x".repeat(9000)) && !prompt.ends_with(&"x".repeat(9001)));
        let task = integration_prompt("idea", &json!({"kind": "task", "text": "y".repeat(13_000)}));
        assert!(task.ends_with(&"y".repeat(12_000)) && !task.ends_with(&"y".repeat(12_001)));
    }

    // The two collaborators P1-12 wired (formerly tripwires): they answer what P1-06's `board::deps` answers, in v1's
    // dict shape.
    #[test]
    fn the_wired_verified_source_is_the_boards_in_v1_shape() {
        use kordlet_domain::publication::state::{DomainSeams, source_value};
        let w = verified_world();
        let doc = w.run().to_v1().as_object().cloned().unwrap_or_default();
        let expected = kordlet_domain::board::deps::verified_source(&w.view, &w.config, &doc).map(|s| source_value(&s));
        assert_eq!(
            DomainSeams.verified_source(&w.view, &w.config, &w.run(), false),
            expected
        );
        assert_eq!(
            DomainSeams.verified_source(&w.view, &w.config, &w.run(), true),
            expected
        );
    }

    #[test]
    fn the_wired_merged_publication_refuses_a_value_that_is_not_a_verified_source() {
        use kordlet_domain::publication::state::{DomainSeams, source_of, source_value};
        let w = verified_world();
        let _ = NoKit.data("x");
        assert!(matches!(
            DomainSeams.merged_publication(&w.view, &w.config, &w.run(), &json!({}), "main"),
            Err(Rejection::BadRequest(_))
        ));
        let source = json!({"base_commit": base(), "head": head(), "bundle": null, "source_context": null,
            "test_job_id": "job-test", "review_job_id": "job-review"});
        let typed = source_of(&source).expect("a verified source");
        assert_eq!(source_value(&typed), source);
        let doc = w.run().to_v1().as_object().cloned().unwrap_or_default();
        assert_eq!(
            DomainSeams.merged_publication(&w.view, &w.config, &w.run(), &source, "main"),
            kordlet_domain::board::deps::merged_publication(&w.view, &w.config, &doc, &typed, "main")
        );
    }

    // -----------------------------------------------------------------------------------------------------------
    // Properties.

    fn corruption() -> impl Strategy<Value = (usize, Value)> {
        (
            0usize..9,
            prop_oneof![
                Just(json!(null)),
                Just(json!(true)),
                Just(json!(0)),
                Just(json!(-7)),
                Just(json!(8)),
                Just(json!("")),
                Just(json!("merged")),
                Just(json!(base())),
                Just(json!("release")),
                Just(json!({})),
            ],
        )
    }

    fn corrupt(result: &mut Value, which: usize, value: Value) {
        let pending = &mut result["data"]["publication_pending"];
        match which {
            0 => result["ok"] = value,
            1 => result["error"] = value,
            2 => pending["pending"] = value,
            3 => pending["pr_number"] = value,
            4 => pending["head"] = value,
            5 => pending["pr_url"] = value,
            6 => pending["target_branch"] = value,
            7 => result["data"]["git"]["head"] = value,
            _ => result["data"]["commands"][0]["returncode"] = value,
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 64, failure_persistence: None, ..ProptestConfig::default() })]

        /// An attempted merge whose outcome is not an exact pending receipt (unknown, failed, substituted) is never
        /// queued again: the only answers that requeue a merge step are exact pending receipts.
        ///
        /// Scope: `wait_with` calls `validate_with` itself, so the equality below mostly restates that; what this
        /// adds is that a requeue keeps the exact anchor identity. The end-to-end property, through v1's whole
        /// receipt chain (`_check_evidence`'s merge branch and its anchor-substitution check), belongs to P1-12.
        #[test]
        fn an_attempted_merge_with_an_unknown_outcome_is_never_requeued(
            corruptions in prop::collection::vec(corruption(), 1..4),
            operator in any::<bool>(),
        ) {
            let mut w = World::new();
            let mut result = Value::Object(if operator { operator_result(false) } else { pending_result() });
            if operator {
                result["data"]["commands"] = json!([{"argv": ["@adapter:github-merge"], "returncode": 0}]);
            }
            let original = result.clone();
            for (which, value) in corruptions {
                corrupt(&mut result, which, value);
            }
            let fake = Fake::default();
            let valid = validate_with(&fake, &w.view, &w.config, &w.run(), &w.step("job-merge"), &obj(result.clone()), operator, NOW).is_ok();
            let outcome = wait(&mut w, &fake, Some(&obj(result.clone())), operator);
            let requeued = matches!(outcome, Ok(WaitOutcome::Waiting(_)));
            prop_assert_eq!(requeued, valid);
            if requeued {
                let anchor = &result["data"]["publication_pending"];
                let exact = &original["data"]["publication_pending"];
                for key in ["pr_number", "pr_url", "head", "target_branch"] {
                    prop_assert!(kordlet_domain::publication::state::py_eq(&anchor[key], &exact[key]), "{}", key);
                }
            }
        }

        /// A forged, pending or wrong-head merge receipt never passes the merge proof.
        ///
        /// Scope: this exercises `merge_proof_verified` only; the rest of the receipt chain is P1-12's sweep.
        #[test]
        fn a_forged_pending_or_wrong_head_receipt_never_reaches_done(
            corruptions in prop::collection::vec((0usize..6, any::<u8>()), 1..4),
        ) {
            let p = json!({"github_repo": "acme/demo", "direct_push": true, "default_branch": "main",
                "merge_branches": ["main", "release"]});
            let exact = json!({"verified_via": "github_api", "merged": true, "pr_number": 7,
                "pr_url": "https://github.com/acme/demo/pull/7", "head": head(), "target_branch": "main"});
            let mut proof = exact.clone();
            for (which, n) in corruptions {
                match which {
                    0 => proof["verified_via"] = json!(["worker", "", "github"][usize::from(n) % 3]),
                    1 => proof["pr_url"] = json!(format!("https://github.com/acme/other/pull/{n}")),
                    2 => proof["pr_number"] = [json!(0), json!(true), json!("7"), json!(-1)][usize::from(n) % 4].clone(),
                    3 => { proof.as_object_mut().unwrap().remove("pr_number"); }
                    4 => { proof["method"] = json!("direct_push"); proof["merge_commit"] = json!(base()); }
                    _ => { proof["method"] = json!("direct_push"); proof["target_branch"] = json!("main");
                           proof.as_object_mut().unwrap().remove("pr_number"); proof["merge_commit"] = json!(head()); }
                }
            }
            prop_assert!(!merge_proof_verified(&p, &proof), "{}", proof);
        }
    }

    // -----------------------------------------------------------------------------------------------------------
    // Differential tests against v1's own functions (`cargo xtask conformance --pure publication`).

    fn scalar() -> impl Strategy<Value = Value> {
        prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::Bool),
            (-3i64..10).prop_map(|n| json!(n)),
            prop_oneof![Just("main"), Just("release"), Just(""), Just("ma"), Just("acme/demo")].prop_map(|s| json!(s)),
        ]
    }

    fn branches() -> impl Strategy<Value = Value> {
        prop_oneof![
            prop::collection::vec(scalar(), 0..3).prop_map(Value::Array),
            prop_oneof![Just("main"), Just("releases"), Just("")].prop_map(|s| json!(s)),
            Just(json!({"release": 1})),
            Just(Value::Null),
            Just(json!(3)),
        ]
    }

    fn project_strategy() -> impl Strategy<Value = Value> {
        let field = |s: BoxedStrategy<Value>| prop::option::of(s);
        (
            field(prop_oneof![Just(json!(true)), scalar()].boxed()),
            field(scalar().boxed()),
            field(branches().boxed()),
            field(prop_oneof![Just(json!("acme/demo")), Just(json!("Acme/Demo")), scalar()].boxed()),
            prop_oneof![9 => Just(false), 1 => Just(true)],
        )
            .prop_map(|(direct, default, merge_branches, repo, not_a_dict)| {
                if not_a_dict {
                    return json!(["not", "a", "dict"]);
                }
                let mut p = Map::new();
                for (key, value) in [
                    ("direct_push", direct),
                    ("default_branch", default),
                    ("merge_branches", merge_branches),
                    ("github_repo", repo),
                ] {
                    if let Some(value) = value {
                        p.insert(key.to_string(), value);
                    }
                }
                Value::Object(p)
            })
    }

    fn proof_strategy() -> impl Strategy<Value = Value> {
        let field = |s: BoxedStrategy<Value>| prop::option::of(s);
        (
            field(prop_oneof![4 => Just(json!("github_api")), 1 => scalar()].boxed()),
            field(prop_oneof![Just(json!("direct_push")), Just(json!("pull_request")), scalar()].boxed()),
            field(
                prop_oneof![
                    Just(json!(7)),
                    Just(json!(0)),
                    Just(json!(true)),
                    Just(json!(7.5)),
                    scalar()
                ]
                .boxed(),
            ),
            field(
                prop_oneof![
                    Just(json!("https://github.com/acme/demo/pull/7")),
                    Just(json!("https://github.com/Acme/Demo/pull/7")),
                    Just(json!("https://github.com/None/pull/7")),
                    scalar()
                ]
                .boxed(),
            ),
            field(prop_oneof![Just(json!(head())), scalar()].boxed()),
            field(prop_oneof![Just(json!(head())), Just(json!(base())), scalar()].boxed()),
            field(scalar().boxed()),
            prop_oneof![9 => Just(false), 1 => Just(true)],
        )
            .prop_map(|(via, method, number, url, h, merge_commit, target, not_a_dict)| {
                if not_a_dict {
                    return json!("proof");
                }
                let mut proof = Map::new();
                for (key, value) in [
                    ("verified_via", via),
                    ("method", method),
                    ("pr_number", number),
                    ("pr_url", url),
                    ("head", h),
                    ("merge_commit", merge_commit),
                    ("target_branch", target),
                ] {
                    if let Some(value) = value {
                        proof.insert(key.to_string(), value);
                    }
                }
                Value::Object(proof)
            })
    }

    fn decision(result: Result<bool, PyError>) -> Value {
        match result {
            Ok(v) => json!({"value": v}),
            Err(e) => json!({"raises": e.class()}),
        }
    }

    #[test]
    fn differential_publication_direct_push_allowed() {
        let strategy = (project_strategy(), scalar()).prop_map(|(p, t)| json!({"args": [p, t], "kwargs": {}}));
        kordlet_testkit::pyfunc::differential("publication.direct_push_allowed", strategy, |input| {
            decision(direct_push_allowed_json(&input["args"][0], &input["args"][1]))
        });
    }

    #[test]
    fn differential_publication_merge_proof_verified() {
        let strategy =
            (project_strategy(), proof_strategy()).prop_map(|(p, proof)| json!({"args": [p, proof], "kwargs": {}}));
        kordlet_testkit::pyfunc::differential("publication.merge_proof_verified", strategy, |input| {
            decision(merge_proof_verified_json(&input["args"][0], &input["args"][1]))
        });
    }
}
