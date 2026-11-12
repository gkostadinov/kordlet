//! The conformance runner against a stub system under test, and the differential shim against v1.

use std::path::{Path, PathBuf};
use std::time::Duration;

use kordlet_testkit::scenario::{self, Fixture, RunEnv};
use kordlet_testkit::sut::{Endpoints, HttpRequest, HttpResponse, Sut, SutError};
use serde_json::{Value, json};

/// A system under test that answers from a closure and records clock moves.
struct Stub {
    answer: fn(&HttpRequest) -> Value,
    advanced: Vec<Duration>,
    requests: Vec<String>,
    state: PathBuf,
}

impl Stub {
    fn new(answer: fn(&HttpRequest) -> Value) -> Stub {
        Stub {
            answer,
            advanced: Vec::new(),
            requests: Vec::new(),
            state: PathBuf::new(),
        }
    }
}

impl Sut for Stub {
    fn name(&self) -> &str {
        "stub"
    }
    fn start(&mut self, fx: &Fixture) -> Result<Endpoints, SutError> {
        self.state = fx.runtime.workdir.join("state");
        std::fs::create_dir_all(&self.state)?;
        Ok(Endpoints::default())
    }
    fn http(&mut self, req: &HttpRequest) -> Result<HttpResponse, SutError> {
        self.requests.push(format!("{} {}", req.method, req.path));
        Ok(HttpResponse {
            status: 200,
            body_text: (self.answer)(req).to_string(),
            content_type: "application/json".into(),
        })
    }
    fn advance_clock(&mut self, by: Duration) -> Result<(), SutError> {
        self.advanced.push(by);
        Ok(())
    }
    fn now_us(&self) -> i64 {
        1_000_000_000_000_000
    }
    fn tick(&mut self) -> Result<(), SutError> {
        Ok(())
    }
    fn restart_controller(&mut self) -> Result<(), SutError> {
        Ok(())
    }
    fn kill_worker(&mut self, _id: &str) -> Result<(), SutError> {
        Ok(())
    }
    fn state_dirs(&self) -> Vec<PathBuf> {
        vec![self.state.clone()]
    }
    fn stop(&mut self) {}
}

fn env() -> RunEnv {
    RunEnv {
        repo_root: PathBuf::from("."),
        fake_claude: None,
        fake_codex: None,
        keep: false,
        work_root: None,
    }
}

fn parse(text: &str) -> scenario::Scenario {
    scenario::parse(text, Path::new("conformance/scenarios/core/stub-case.toml")).expect("parses")
}

const HEADER: &str = r#"
name = "stub-case"
area = "core"
description = "Runner check against a stub."
covers = ["tests/test_stub.py::test_stub"]
"#;

/// A controller with one running job whose lease ends far in the future, held by `worker-1`.
fn live_lease(req: &HttpRequest) -> Value {
    match req.path.as_str() {
        "/api/v1/snapshot" => json!({"queue": {"running": 1}, "runs": [{"id": "run-1"}]}),
        "/api/v1/runs/run-1" => json!({"jobs": [{"id": "job-1", "status": "running", "worker_id": "worker-1",
                                                  "lease_until": 2_000_000_000_000.0}]}),
        _ => json!({"ok": true}),
    }
}

fn idle(req: &HttpRequest) -> Value {
    match req.path.as_str() {
        "/api/v1/snapshot" => json!({"queue": {"running": 0}, "runs": []}),
        "/api/v1/leaky" => json!({"summary": "contains CANARY-0123456789 here"}),
        _ => json!({"status": "ok", "n": 3}),
    }
}

#[test]
fn a_jump_over_a_live_lease_is_refused() {
    let s = parse(&format!(
        "{HEADER}\n[[fixture.workers]]\nid = \"worker-1\"\nregister = false\n[[step]]\nadvance_clock = \"72h\"\n"
    ));
    let mut sut = Stub::new(live_lease);
    let report = scenario::run_scenario(&mut sut, &s, &env());
    assert!(!report.passed());
    let text = report.failures.join("\n");
    assert!(text.contains("live lease") && text.contains("job-1"), "{text}");
    assert!(sut.advanced.is_empty(), "the clock must not move");
}

#[test]
fn a_short_jump_over_a_live_lease_is_stepped_with_heartbeats() {
    let s = parse(&format!(
        "{HEADER}\n[[fixture.workers]]\nid = \"worker-1\"\nregister = false\n[[step]]\nas = \"worker:worker-1\"\npath = \"/api/v1/workers/worker-1/claim\"\nbody = {{}}\n[[step]]\nadvance_clock = \"95s\"\n"
    ));
    fn claimed(req: &HttpRequest) -> Value {
        if req.path.ends_with("/claim") {
            return json!({"job": {"id": "job-1", "run_id": "run-1", "lease_token": "token-1"}});
        }
        live_lease(req)
    }
    let mut sut = Stub::new(claimed);
    let report = scenario::run_scenario(&mut sut, &s, &env());
    assert!(report.passed(), "{:?}", report.failures);
    assert_eq!(
        sut.advanced,
        vec![
            Duration::from_secs(30),
            Duration::from_secs(30),
            Duration::from_secs(30),
            Duration::from_secs(5)
        ]
    );
    let beats = sut.requests.iter().filter(|r| r.ends_with("/heartbeat")).count();
    assert_eq!(beats, 5, "{:?}", sut.requests);
}

#[test]
fn workers_kept_fresh_poll_between_clock_steps() {
    let s = parse(&format!(
        "{HEADER}\n[[fixture.workers]]\nid = \"worker-1\"\nregister = false\n[[step]]\nadvance_clock = \"91s\"\nkeep_fresh = [\"worker-1\"]\n"
    ));
    let mut sut = Stub::new(idle);
    let report = scenario::run_scenario(&mut sut, &s, &env());
    assert!(report.passed(), "{:?}", report.failures);
    assert_eq!(
        sut.advanced,
        vec![
            Duration::from_secs(30),
            Duration::from_secs(30),
            Duration::from_secs(30),
            Duration::from_secs(1)
        ]
    );
    let polls = sut
        .requests
        .iter()
        .filter(|r| r.as_str() == "POST /api/v1/workers/worker-1/heartbeat")
        .count();
    assert_eq!(polls, 4, "{:?}", sut.requests);
}

#[test]
fn a_free_jump_moves_the_clock_at_once() {
    let s = parse(&format!("{HEADER}\n[[step]]\nadvance_clock = \"72h\"\n"));
    let mut sut = Stub::new(idle);
    let report = scenario::run_scenario(&mut sut, &s, &env());
    assert!(report.passed(), "{:?}", report.failures);
    assert_eq!(sut.advanced, vec![Duration::from_secs(72 * 3600)]);
}

#[test]
fn a_planted_forbidden_string_fails_the_scenario() {
    let s = parse(&format!(
        "{HEADER}\nforbidden_strings = [\"CANARY-0123456789\"]\n[[step]]\npath = \"/api/v1/leaky\"\n"
    ));
    let mut sut = Stub::new(idle);
    let report = scenario::run_scenario(&mut sut, &s, &env());
    let text = report.failures.join("\n");
    assert!(
        text.contains("forbidden string 1 appears in the response to GET /api/v1/leaky"),
        "{text}"
    );
    assert!(!text.contains("CANARY-0123456789"), "a report never repeats the canary");
}

#[test]
fn a_forbidden_string_in_a_state_file_fails_the_scenario() {
    let s = parse(&format!(
        "{HEADER}\nforbidden_strings = [\"CANARY-0123456789\"]\n[[step]]\npath = \"/api/v1/ok\"\n"
    ));
    struct Leaky(Stub);
    impl Sut for Leaky {
        fn name(&self) -> &str {
            "leaky"
        }
        fn start(&mut self, fx: &Fixture) -> Result<Endpoints, SutError> {
            let e = self.0.start(fx)?;
            std::fs::write(self.0.state.join("db"), b"xx CANARY-0123456789 xx")?;
            Ok(e)
        }
        fn http(&mut self, req: &HttpRequest) -> Result<HttpResponse, SutError> {
            self.0.http(req)
        }
        fn advance_clock(&mut self, by: Duration) -> Result<(), SutError> {
            self.0.advance_clock(by)
        }
        fn now_us(&self) -> i64 {
            self.0.now_us()
        }
        fn tick(&mut self) -> Result<(), SutError> {
            Ok(())
        }
        fn restart_controller(&mut self) -> Result<(), SutError> {
            Ok(())
        }
        fn kill_worker(&mut self, _id: &str) -> Result<(), SutError> {
            Ok(())
        }
        fn state_dirs(&self) -> Vec<PathBuf> {
            self.0.state_dirs()
        }
        fn stop(&mut self) {}
    }
    let mut sut = Leaky(Stub::new(idle));
    let report = scenario::run_scenario(&mut sut, &s, &env());
    assert!(
        report.failures.join("\n").contains("appears in state file"),
        "{:?}",
        report.failures
    );
}

#[test]
fn expectations_save_variables_and_report_differences() {
    let s = parse(&format!(
        "{HEADER}\n[[step]]\nid = \"first\"\npath = \"/api/v1/thing\"\nsave = {{ n = \"/n\" }}\nexpect = [{{ pointer = \"/status\", equals = \"ok\" }}]\n\
         [[expect]]\nstep = \"first\"\npointer = \"/n\"\nequals = \"${{n}}\"\n\
         [[expect]]\nget = \"/api/v1/thing\"\npointer = \"/status\"\nequals = \"other\"\n"
    ));
    let mut sut = Stub::new(idle);
    let report = scenario::run_scenario(&mut sut, &s, &env());
    assert_eq!(report.failures.len(), 1, "{:?}", report.failures);
    assert!(report.failures[0].starts_with("expect 2:"), "{:?}", report.failures);
}

#[test]
fn pyfunc_returns_v1_decision_for_a_recovery_input() {
    let Ok(mut shim) = kordlet_testkit::pyfunc::PyFunc::start(&kordlet_testkit::pyfunc::repo_root()) else {
        eprintln!("python3 is not available; skipping");
        return;
    };
    let job = json!({"id": "job-review", "stage": "review", "status": "failed", "attempt": 1,
                     "result": {"ok": false, "summary": "Login required",
                                "data": {"failure": {"category": "network", "reason": "transport_unavailable"}}}});
    let reply = match shim.call("recovery.classify_failure", json!([job]), json!({})) {
        Ok(reply) => reply,
        Err(e) => {
            eprintln!("python3 cannot run the shim ({e}); skipping");
            return;
        }
    };
    assert_eq!(reply["value"]["category"], "infrastructure", "{reply}");
    let code = shim
        .call(
            "recovery.classify_failure",
            json!([{"id": "j", "stage": "review", "result": {"ok": false, "summary": "x",
            "data": {"failure": {"category": "review", "reason": "findings"}}}}]),
            json!({}),
        )
        .expect("call");
    assert_eq!(code["value"]["category"], "code", "{code}");
    let raised = shim
        .call("controller.validate_plan", json!([{"tasks": []}, ["codex"]]), json!({}))
        .expect("call");
    assert_eq!(
        kordlet_testkit::pyfunc::decision(&raised),
        json!({"raises": "ValueError"})
    );
}

#[test]
fn differential_accepts_an_equal_port() {
    if kordlet_testkit::pyfunc::PyFunc::start(&kordlet_testkit::pyfunc::repo_root()).is_err() {
        return;
    }
    use proptest::prelude::*;
    // billed_cost: v1 counts only billed spend; an estimate alone counts as nothing.
    let strategy = (0u32..500, any::<bool>(), any::<bool>()).prop_map(|(cents, estimate, billed)| {
        let mut usage = json!({});
        if estimate {
            usage["total_cost_usd"] = json!(f64::from(cents) / 100.0);
        }
        if billed {
            usage["billed_cost_usd"] = json!(f64::from(cents) / 50.0);
        }
        json!({"args": [usage]})
    });
    let shim = std::cell::RefCell::new(
        kordlet_testkit::pyfunc::PyFunc::start(&kordlet_testkit::pyfunc::repo_root()).expect("shim"),
    );
    kordlet_testkit::pyfunc::differential("recovery.billed_cost", strategy, move |input| {
        // The reference "port" asks v1 itself, so the comparison exercises the harness and not a port.
        let reply = shim
            .borrow_mut()
            .call("recovery.billed_cost", input["args"].clone(), json!({}))
            .expect("call");
        kordlet_testkit::pyfunc::decision(&reply)
    });
}
