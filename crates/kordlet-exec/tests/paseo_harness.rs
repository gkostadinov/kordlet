//! Paseo and the screen guard: the daemon exposes no per-session screen controls and runs the agent outside the
//! worker's process tree, so a step granted computer use is refused before any process starts, and a session not
//! granted computer use is not refused for the screen. The bridge protocol is exercised by private unit fixtures.

use std::sync::Arc;

use kordlet_exec::contract::{Executor, InstanceView, Readiness, SandboxMode, SessionSpec};
use kordlet_exec::paseo::driver::{PaseoBridge, PaseoOptions};
use kordlet_exec::registry::ExecutorConfig;
use kordlet_proc::run::{Scripted, ScriptedRunner};
use kordlet_proc::sandbox::profile::SandboxLayer;
use kordlet_testkit::sut::test_grant;
use serde_json::json;

#[tokio::test]
async fn a_paseo_step_granted_computer_use_is_refused_and_one_without_it_is_not() {
    let scratch = tempfile::tempdir().unwrap();
    let runner = Arc::new(ScriptedRunner::new(Vec::<Scripted>::new()));
    let mut config = ExecutorConfig::new("paseo");
    config.driver_settings = json!({"package_dir": scratch.path()}).as_object().unwrap().clone();
    let mut opts = PaseoOptions::system(config, SandboxLayer::None);
    opts.runner = runner.clone();
    opts.scratch = scratch.path().to_path_buf();
    let mut exec = PaseoBridge::new(opts);
    let readiness = exec.readiness(&InstanceView {
        provider: "paseo".into(),
        enabled: true,
        installed: true,
        attested: Some(true),
        active_sessions: 0,
        max_sessions: 1,
    });
    assert!(matches!(readiness, Readiness::Ready), "{readiness:?}");
    for stage in ["implement", "plan", "review", "answer", "brainstorm"] {
        let spec = |granted: bool| {
            let mut spec = SessionSpec::new(stage, scratch.path(), "fixture prompt");
            spec.sandbox = SandboxMode::Bypass;
            spec.machine_bypass = true;
            spec.computer_use = granted;
            spec
        };
        let why = exec
            .refusal(&spec(true))
            .expect("a granted step cannot hold the screen lease");
        assert!(why.reason.contains("screen lease"), "{stage}: {why:?}");
        let failure = exec
            .start(&test_grant(), spec(true))
            .await
            .expect_err("refused before spawning");
        assert_eq!(failure.full_code(), "env.preflight_failed");
        if let Some(why) = exec.refusal(&spec(false)) {
            assert!(
                !why.reason.contains("screen"),
                "{stage}: not refused for the screen: {why:?}"
            );
        }
    }
    assert!(runner.calls().is_empty(), "no bridge process was started");
    assert!(
        std::fs::read_dir(scratch.path()).unwrap().next().is_none(),
        "no bridge was written"
    );
}
