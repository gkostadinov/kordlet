//! Public Paseo startup fails closed: the daemon exposes no per-session screen controls. The bridge protocol is
//! exercised by private unit fixtures; no production caller can opt out of this screen policy.

use std::sync::Arc;

use kordlet_exec::contract::{Executor, InstanceView, Readiness, SandboxMode, SessionSpec};
use kordlet_exec::paseo::driver::{PaseoBridge, PaseoOptions};
use kordlet_exec::registry::ExecutorConfig;
use kordlet_proc::run::{Scripted, ScriptedRunner};
use kordlet_proc::sandbox::profile::SandboxLayer;
use kordlet_testkit::sut::test_grant;
use serde_json::json;

#[tokio::test]
async fn every_paseo_session_is_refused_when_the_daemon_cannot_enforce_screen_controls() {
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
    assert!(matches!(readiness, Readiness::NotReady(why) if why.contains("screen")));
    let attestation = exec
        .attest(&test_grant(), kordlet_exec::attest::AttestProbe)
        .await
        .expect_err("an unenforceable route cannot be attested");
    assert_eq!(attestation.full_code(), "env.preflight_failed");
    for stage in ["implement", "plan", "review", "answer", "brainstorm"] {
        for granted in [false, true] {
            let mut spec = SessionSpec::new(stage, scratch.path(), "fixture prompt");
            spec.sandbox = SandboxMode::Bypass;
            spec.machine_bypass = true;
            spec.computer_use = granted;
            let why = exec.refusal(&spec).expect("screen controls cannot be enforced");
            assert!(why.reason.contains("screen"), "{stage}, granted={granted}: {why:?}");
            let failure = exec
                .start(&test_grant(), spec)
                .await
                .expect_err("refused before spawning");
            assert_eq!(failure.full_code(), "env.preflight_failed");
        }
    }
    assert!(runner.calls().is_empty(), "no bridge process was started");
    assert!(
        std::fs::read_dir(scratch.path()).unwrap().next().is_none(),
        "no bridge was written"
    );
}
