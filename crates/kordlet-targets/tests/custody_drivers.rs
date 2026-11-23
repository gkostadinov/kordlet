//! The custody drivers the effect executor performs through (P8-02, P8-06): a push to a git remote, a pull request
//! opened and merged on the code forge, a deploy through an enrolled command, and a command inside a hypervisor guest,
//! each under a signed permit, once, with a signed receipt and a lost answer proven by reading the target back. Only
//! fakes: a local bare repository as the remote, the test kit's fake forge and health address, a fake deploy command
//! and the fake hypervisor. An integration test, because the fakes live in the test kit, which depends on this crate.

#![cfg(unix)]

use std::ffi::OsString;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use kordlet_proc::run::{BoundedCommand, OutputSink, RunError, RunResult, Runner, SystemRunner};
use kordlet_secrets::SecretStore as _;
use kordlet_secrets::sign::{PERMIT, Signer};
use kordlet_targets::driver::{
    EffectRequest, ForgeProfile, ForgeRepo, GitRemote, GitRemoteProfile, TargetDriver, TargetSpec,
};
use kordlet_targets::effects::executor::{Custody, PerformError, perform};
use kordlet_targets::effects::intent::IntentStore;
use kordlet_types::receipt::{EvidenceReceipt, Permit, permit_signing_bytes};
use serde_json::{Value, json};

const REMOTE: &str = "git:lab:project";
const FORGE: &str = "forge:lab:project";
const TOKEN: &str = "custody-forge-token-0123456789";

fn now_us() -> i64 {
    kordlet_proc::clock::wall_us().0
}

fn block<T>(f: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f)
}

/// The custody process's state under `dir`: the controller's permit key (seed 1), its own receipt key (seed 2).
fn custody(dir: &Path, fences: &[(&str, u64)]) -> Custody {
    Custody {
        permit_key: Signer::from_seed(&[1; 32]).public_key(),
        signer: Signer::from_seed(&[2; 32]),
        intents: IntentStore::open(&dir.join("intents")).unwrap(),
        receipts_dir: dir.join("receipts"),
        fences: fences.iter().map(|(r, f)| (r.to_string(), *f)).collect(),
        epoch: 7,
        produced_by: serde_json::Map::new(),
    }
}

/// Performs `payload` as the custody process does: the request built from the payload alone, under a permit from
/// `source` the controller signed, fenced on its target at 1.
fn run(
    c: &Custody,
    driver: &dyn TargetDriver,
    payload: &Value,
    source: &str,
    nonce: &str,
) -> Result<EvidenceReceipt, PerformError> {
    let target = payload["targets"][0].as_str().unwrap().to_string();
    let params = payload.get("params").cloned().unwrap_or(Value::Null);
    let permit = Permit {
        effect: payload["effect_type"].as_str().unwrap().into(),
        payload_sha256: kordlet_targets::effects::permit::payload_sha256(payload),
        attempt: 1,
        fences: [(target.clone(), 1)].into(),
        source: source.into(),
        not_before_us: 0,
        expires_at_us: now_us() + 600_000_000,
        nonce: nonce.into(),
        epoch: 7,
    };
    let signature = Signer::from_seed(&[1; 32])
        .sign(PERMIT, &permit_signing_bytes(&permit))
        .to_hex();
    let request = EffectRequest {
        effect_type: permit.effect.clone(),
        target: target.clone(),
        argv: params
            .get("argv")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default(),
        params,
        expect: serde_json::from_value(payload.get("expect").cloned().unwrap_or(json!([]))).unwrap(),
        protected_baseline: Default::default(),
        now_us: now_us(),
        boot_id: String::new(),
        dry_run: payload.get("dry_run").and_then(Value::as_bool).unwrap_or(false),
    };
    let grant = kordlet_testkit::sut::test_grant();
    block(perform(
        c,
        &grant,
        driver,
        &TargetSpec { uri: target },
        &permit,
        &signature,
        payload,
        &request,
        &now_us,
    ))
}

fn observe(driver: &dyn TargetDriver, uri: &str) -> kordlet_targets::facts::Facts {
    let grant = kordlet_testkit::sut::test_grant();
    block(driver.observe(&grant, &TargetSpec { uri: uri.into() })).unwrap()
}

/// Real git, for the fixtures.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@localhost",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
        ])
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn commit(work: &Path, file: &str) -> String {
    std::fs::write(work.join(file), file).unwrap();
    git(work, &["add", file]);
    git(work, &["commit", "-q", "-m", file]);
    git(work, &["rev-parse", "HEAD"])
}

/// A child the runner started: its argv and the environment it was given.
type Child = (Vec<String>, Vec<(OsString, OsString)>);

/// The system runner, recording each child; with `lose` set, a push runs and its answer is lost. `redirect` is git
/// configuration (`insteadOf` rules) added to each child's environment: the custody user's own configuration standing
/// in for a real remote's address.
struct Recording {
    children: Mutex<Vec<Child>>,
    lose: AtomicBool,
    redirect: Mutex<Vec<(String, String)>>,
}

impl Recording {
    fn new() -> Arc<Recording> {
        Arc::new(Recording {
            children: Mutex::new(Vec::new()),
            lose: AtomicBool::new(false),
            redirect: Mutex::new(Vec::new()),
        })
    }

    /// Sends `url` to `to` in every later child's git (`url.<to>.insteadOf=<url>`).
    fn redirect(&self, url: &str, to: &str) {
        *self.redirect.lock().unwrap() = vec![
            ("GIT_CONFIG_COUNT".into(), "1".into()),
            ("GIT_CONFIG_KEY_0".into(), format!("url.{to}.insteadOf")),
            ("GIT_CONFIG_VALUE_0".into(), url.into()),
        ];
    }

    fn pushes(&self) -> usize {
        self.children
            .lock()
            .unwrap()
            .iter()
            .filter(|(argv, _)| argv.iter().any(|a| a == "push"))
            .count()
    }
}

impl Runner for Recording {
    fn run(
        &self,
        cmd: &BoundedCommand,
        sink: &mut dyn OutputSink,
        cancel: &kordlet_proc::CancelToken,
    ) -> Result<RunResult, RunError> {
        let argv: Vec<String> = cmd.argv.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        let mut cmd = cmd.clone();
        let redirect = self.redirect.lock().unwrap().clone();
        if !redirect.is_empty() {
            cmd.env = kordlet_proc::EnvSpec::WithJob {
                base: Box::new(cmd.env.clone()),
                job: kordlet_proc::env::JobVars {
                    metadata: redirect,
                    ..Default::default()
                },
            };
        }
        let env = kordlet_proc::env::build_env(&cmd.env, std::env::vars_os(), &Default::default());
        self.children.lock().unwrap().push((argv.clone(), env));
        let result = SystemRunner.run(&cmd, sink, cancel);
        if self.lose.load(Ordering::SeqCst) && argv.iter().any(|a| a == "push") {
            return Err(RunError::Cancelled { clean: false });
        }
        result
    }
}

fn store(dir: &Path) -> Arc<kordlet_secrets::file::FileStore> {
    let store = kordlet_secrets::file::FileStore::new(dir.join("store"));
    let grant = kordlet_testkit::sut::test_grant();
    let slot = "forge/token".parse().unwrap();
    // Written once; a later target of the same test reads the same store.
    let _ = store.write(&grant, &slot, &kordlet_secrets::Secret::from_string(TOKEN.into()));
    assert!(store.read(&grant, &slot).is_ok());
    Arc::new(store)
}

fn interpreter_runs() {
    let python = kordlet_testkit::scenario::python_executable();
    assert!(
        std::process::Command::new(&python)
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success()),
        "the fakes need a Python 3 interpreter; `{python}` does not run (set KORDLET_PYTHON to one that does)"
    );
}

/// The address the remote is enrolled at in these tests; each runner sends it to the fake's smart HTTP server.
const REMOTE_URL: &str = "https://git.test/remote.git";

// A revision is pushed to an enrolled branch of a bare repository standing in for the remote (served over smart HTTP,
// never as a local repository, which the driver refuses), then opened as a pull
// request and merged on the fake forge, each once under its permit, each receipt passed on its read-back rule (the
// remote ref, the pull request's state and head). A lost push answer is unknown, never sent again, and is proven by
// the remote's ref; a protected branch, a revision the source lacks, a payload without its read-back rule and a second
// pull request for the same branches are refused or not sent. The forge token comes from the custody store and reaches
// only the gh children's environment, never an argv.
#[test]
fn a_push_a_pull_request_and_its_merge_run_once_and_a_lost_push_is_proven_by_the_remote_ref() {
    interpreter_runs();
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().join("work");
    std::fs::create_dir(&work).unwrap();
    git(&work, &["init", "-q"]);
    let main = commit(&work, "base.txt");
    let bare = tmp.path().join("remote.git");
    git(tmp.path(), &["init", "-q", "--bare", &bare.to_string_lossy()]);
    git(&work, &["push", "-q", &bare.to_string_lossy(), "main"]);
    git(&work, &["checkout", "-q", "-b", "kordlet/x"]);
    let feature = commit(&work, "feature.txt");
    git(&work, &["checkout", "-q", "-b", "kordlet/y"]);
    let other = commit(&work, "other.txt");

    let server =
        kordlet_testkit::fake_endpoint::GitHttpServer::start(&tmp.path().join("git-http"), tmp.path()).unwrap();
    let runner = Recording::new();
    runner.redirect(REMOTE_URL, &format!("{}remote.git", server.url()));
    let secrets = store(tmp.path());
    let remote = GitRemote::new(
        GitRemoteProfile {
            uri: REMOTE.into(),
            remote: REMOTE_URL.into(),
            source: work.clone(),
            branches: vec!["kordlet/".into()],
            protected: vec!["main".into()],
            token_slot: None,
            username: "x-access-token".into(),
        },
        runner.clone(),
        secrets.clone(),
    )
    .unwrap();
    let c = custody(tmp.path(), &[(REMOTE, 1), (FORGE, 1)]);
    let push = |branch: &str, revision: &str| {
        json!({"effect_type": "git.push", "targets": [REMOTE], "params": {"branch": branch, "revision": revision},
            "expect": [{"key": format!("ref:{branch}"), "equals": revision}]})
    };
    let r = run(&c, &remote, &push("kordlet/x", &feature), "grant:g-1", "n-push-1").unwrap();
    assert_eq!(r.status, "passed", "{:?}", r.observed);
    assert_eq!(git(&bare, &["rev-parse", "refs/heads/kordlet/x"]), feature);
    assert_eq!(
        run(&c, &remote, &push("kordlet/x", &feature), "grant:g-1", "n-push-1"),
        Err(PerformError::InspectExisting),
        "a replayed permit is never pushed again"
    );
    assert_eq!(runner.pushes(), 1);

    // Refused before anything is sent: the protected branch, no read-back rule, below the tier.
    let mut bare_rule = push("kordlet/z", &feature);
    bare_rule["expect"] = json!([]);
    for (i, (payload, source)) in [
        (push("main", &feature), "grant:g-1"),
        (bare_rule, "grant:g-1"),
        (push("kordlet/z", &feature), "enrollment"),
    ]
    .into_iter()
    .enumerate()
    {
        assert!(
            matches!(
                run(&c, &remote, &payload, source, &format!("n-refused-{i}")),
                Err(PerformError::Refused(_) | PerformError::Tier { .. })
            ),
            "{payload}"
        );
    }
    // A revision the source does not hold is never sent.
    let missing = "e".repeat(40);
    let r = run(&c, &remote, &push("kordlet/z", &missing), "grant:g-1", "n-push-missing").unwrap();
    assert_eq!(
        (r.status.as_str(), &r.observed["steps"][0]["sent"]),
        ("failed", &json!(false))
    );
    assert_eq!(runner.pushes(), 1, "nothing else was pushed");

    // The push runs but its answer is lost: unknown, never sent again, proven by the remote's ref.
    runner.lose.store(true, Ordering::SeqCst);
    let r = run(&c, &remote, &push("kordlet/y", &other), "grant:g-1", "n-push-lost").unwrap();
    runner.lose.store(false, Ordering::SeqCst);
    assert_eq!(r.status, "unknown");
    assert_eq!(
        run(&c, &remote, &push("kordlet/y", &other), "grant:g-1", "n-push-lost"),
        Err(PerformError::InspectExisting)
    );
    assert_eq!(runner.pushes(), 2);
    let rule = kordlet_targets::driver::read_back_rule("git.push", &push("kordlet/y", &other)["params"]).unwrap();
    assert!(
        rule.holds(&observe(&remote, REMOTE)),
        "the read-back proves the lost push"
    );

    // The pull request, on the fake forge whose branches follow the bare repository.
    let mut spec = kordlet_testkit::fake_endpoint::basic_spec("owner/repo", "main", &main);
    spec["repos"]["owner/repo"]["bare"] = json!(bare.to_string_lossy());
    let fake = kordlet_testkit::fake_endpoint::ForgeServer::start(&tmp.path().join("forge"), &spec).unwrap();
    let forge = ForgeRepo::new(
        ForgeProfile {
            uri: FORGE.into(),
            repo: "owner/repo".into(),
            host: "github.com".into(),
            program: fake.gh().to_string_lossy().into_owned(),
            token_slot: "forge/token".parse().unwrap(),
            bases: vec!["main".into()],
            heads: vec!["kordlet/".into()],
            merge_methods: vec!["merge".into()],
        },
        runner.clone(),
        secrets,
    )
    .unwrap();
    let pr = |effect: &str, state: &str| {
        let mut params = json!({"base": "main", "head": "kordlet/x", "revision": feature});
        if effect == "forge.pr_open" {
            params["title"] = json!("Add the feature");
        }
        json!({"effect_type": effect, "targets": [FORGE], "params": params,
            "expect": [{"key": "pr:main:kordlet/x", "equals": format!("{state}@{feature}")}]})
    };
    let r = run(&c, &forge, &pr("forge.pr_open", "open"), "grant:g-2", "n-pr-open").unwrap();
    assert_eq!(r.status, "passed", "{:?}", r.observed);
    assert!(
        matches!(
            run(&c, &forge, &pr("forge.pr_open", "open"), "grant:g-2", "n-pr-open-2"),
            Err(PerformError::Refused(_))
        ),
        "one open pull request per branch pair"
    );
    let r = run(&c, &forge, &pr("forge.pr_merge", "merged"), "grant:g-2", "n-pr-merge").unwrap();
    assert_eq!(r.status, "passed", "{:?}", r.observed);
    let mutations: Vec<String> = fake
        .mutations()
        .iter()
        .map(|m| format!("{} {}", m.method, m.path))
        .collect();
    assert_eq!(
        mutations,
        ["POST /repos/owner/repo/pulls", "PUT /repos/owner/repo/pulls/1/merge"]
    );
    assert_eq!(
        fake.mutations()[1].body["sha"],
        json!(feature),
        "the merge names the head it merges"
    );

    // The token: in the gh children's environment only, never in any argv.
    let children = runner.children.lock().unwrap().clone();
    let has_token = |env: &[(OsString, OsString)]| env.iter().any(|(_, v)| v.to_string_lossy().contains(TOKEN));
    assert!(children.iter().all(|(argv, _)| argv.iter().all(|a| !a.contains(TOKEN))));
    let gh = fake.gh().to_string_lossy().into_owned();
    for (argv, env) in &children {
        let from_gh = argv[0] == gh;
        assert_eq!(has_token(env), from_gh, "{argv:?}");
        if from_gh {
            assert!(env.iter().any(|(k, v)| k == "GH_TOKEN" && v == TOKEN));
        }
    }
}

// A local repository is never a remote: git starts its `receive-pack` without the push's own configuration, so the
// repository's hooks would run as the custody user. A `file://` URL or a path is refused at enrollment, and an
// `https://` remote that the custody user's configuration rewrites to a local repository is not pushed to: its planted
// hooks never run and its branches stay as they were.
#[test]
fn a_local_remote_is_refused_and_its_planted_hooks_never_run() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().join("work");
    std::fs::create_dir(&work).unwrap();
    git(&work, &["init", "-q"]);
    commit(&work, "base.txt");
    git(&work, &["checkout", "-q", "-b", "kordlet/x"]);
    let feature = commit(&work, "feature.txt");
    let bare = tmp.path().join("local.git");
    git(tmp.path(), &["init", "-q", "--bare", &bare.to_string_lossy()]);
    let marker = tmp.path().join("hook-ran");
    for hook in ["pre-receive", "update", "post-receive"] {
        let path = bare.join("hooks").join(hook);
        std::fs::write(&path, format!("#!/bin/sh\necho {hook} >> '{}'\n", marker.display())).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let runner = Recording::new();
    let secrets = store(tmp.path());
    let profile = |remote: String| GitRemoteProfile {
        uri: REMOTE.into(),
        remote,
        source: work.clone(),
        branches: vec!["kordlet/".into()],
        protected: vec![],
        token_slot: None,
        username: "x-access-token".into(),
    };
    for local in [
        bare.to_string_lossy().into_owned(),
        format!("file://{}", bare.display()),
        "ssh:///srv/remote.git".to_string(),
    ] {
        let why = GitRemote::new(profile(local.clone()), runner.clone(), secrets.clone())
            .err()
            .unwrap_or_else(|| panic!("{local} was enrolled"));
        assert!(why.contains("local repository"), "{why}");
    }
    // An enrolled https remote the custody user's own configuration rewrites to the local repository.
    runner.redirect(REMOTE_URL, &bare.to_string_lossy());
    let remote = GitRemote::new(profile(REMOTE_URL.into()), runner.clone(), secrets).unwrap();
    let c = custody(tmp.path(), &[(REMOTE, 1)]);
    let payload = json!({"effect_type": "git.push", "targets": [REMOTE],
        "params": {"branch": "kordlet/x", "revision": feature},
        "expect": [{"key": "ref:kordlet/x", "equals": feature}]});
    if let Ok(r) = run(&c, &remote, &payload, "grant:g-1", "n-push-local") {
        assert_ne!(r.status, "passed", "{:?}", r.observed);
    }
    assert!(
        !marker.exists(),
        "a planted hook ran: {:?}",
        std::fs::read_to_string(&marker)
    );
    assert_eq!(
        git(&bare, &["for-each-ref"]),
        "",
        "nothing reached the local repository"
    );
}

/// A deploy target whose command is a fake that checks its credential, records the revision where the fake health
/// address reads it, and, for the environment `slow`, outlives its deadline.
fn deploy_target(
    dir: &Path,
    health: &kordlet_testkit::fake_endpoint::HealthServer,
    environment: &str,
    production: bool,
) -> kordlet_targets::deploy::DeployTarget {
    let script = dir.join("deploy.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n[ \"$DEPLOY_TOKEN\" = \"{TOKEN}\" ] || exit 9\nprintf '%s' \"$1\" > '{}'\n\
             [ \"$2\" = slow ] && sleep 5\nexit 0\n",
            health.revision_file().display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    kordlet_targets::deploy::DeployTarget::new(
        kordlet_targets::deploy::DeployProfile {
            uri: format!("deploy:lab:{environment}"),
            environment: environment.into(),
            command: vec![
                script.to_string_lossy().into_owned(),
                "{revision}".into(),
                "{environment}".into(),
            ],
            cwd: Some(dir.to_path_buf()),
            deadline_s: 1,
            settle_s: 5,
            production,
            token_slot: Some("forge/token".parse().unwrap()),
            token_env: Some("DEPLOY_TOKEN".into()),
        },
        Arc::new(SystemRunner),
        Arc::new(kordlet_targets::deploy::HttpRevision::new(&health.url(), None).unwrap()),
        store(dir),
    )
    .unwrap()
}

fn deploy(effect: &str, environment: &str, revision: &str) -> Value {
    json!({"effect_type": effect, "targets": [format!("deploy:lab:{environment}")], "params": {"revision": revision},
        "expect": [{"key": "deployed_revision", "equals": revision}]})
}

// A deploy runs its enrolled command once, with its credential from the custody store in the command's environment,
// and passes on the revision the health address reports; a dry run sends nothing; a deploy whose answer is lost (the
// command outlived its deadline) is unknown and proven by the deployed revision; a production deploy needs a tier 3
// approval, and a payload without its read-back rule is never planned.
#[test]
fn a_deploy_runs_its_enrolled_command_once_and_a_lost_answer_is_proven_by_the_health_address() {
    interpreter_runs();
    let tmp = tempfile::tempdir().unwrap();
    let health = kordlet_testkit::fake_endpoint::HealthServer::start(&tmp.path().join("health")).unwrap();
    let staging = deploy_target(tmp.path(), &health, "staging", false);
    let c = custody(
        tmp.path(),
        &[
            ("deploy:lab:staging", 1),
            ("deploy:lab:slow", 1),
            ("deploy:lab:prod", 1),
        ],
    );
    let rev = "a".repeat(40);
    let mut dry = deploy("deploy.run", "staging", &rev);
    dry["dry_run"] = json!(true);
    assert_eq!(run(&c, &staging, &dry, "grant:g", "n-dry").unwrap().status, "not_sent");
    assert_eq!(
        std::fs::read_to_string(health.revision_file()).unwrap(),
        "",
        "a dry run deploys nothing"
    );
    let r = run(
        &c,
        &staging,
        &deploy("deploy.run", "staging", &rev),
        "grant:g",
        "n-deploy",
    )
    .unwrap();
    assert_eq!(r.status, "passed", "{:?}", r.observed);
    assert_eq!(std::fs::read_to_string(health.revision_file()).unwrap(), rev);
    let mut unproven = deploy("deploy.run", "staging", &rev);
    unproven["expect"] = json!([]);
    assert!(matches!(
        run(&c, &staging, &unproven, "grant:g", "n-unproven"),
        Err(PerformError::Refused(_))
    ));

    let slow = deploy_target(tmp.path(), &health, "slow", false);
    let rev2 = "b".repeat(40);
    let r = run(&c, &slow, &deploy("deploy.run", "slow", &rev2), "grant:g", "n-slow").unwrap();
    assert_eq!(r.status, "unknown", "{:?}", r.observed);
    assert_eq!(
        run(&c, &slow, &deploy("deploy.run", "slow", &rev2), "grant:g", "n-slow"),
        Err(PerformError::InspectExisting)
    );
    let rule = kordlet_targets::driver::read_back_rule("deploy.run", &json!({"revision": rev2})).unwrap();
    assert!(
        rule.holds(&observe(&slow, "deploy:lab:slow")),
        "the read-back proves the lost deploy"
    );

    let prod = deploy_target(tmp.path(), &health, "prod", true);
    let rev3 = "c".repeat(40);
    assert!(matches!(
        run(
            &c,
            &prod,
            &deploy("deploy.production", "prod", &rev3),
            "grant:g",
            "n-prod-grant"
        ),
        Err(PerformError::Tier { tier: 3, .. })
    ));
    assert!(matches!(
        run(
            &c,
            &prod,
            &deploy("deploy.run", "prod", &rev3),
            "approval:t3:ap-1",
            "n-prod-run"
        ),
        Err(PerformError::Refused(_))
    ));
    assert_eq!(
        std::fs::read_to_string(health.revision_file()).unwrap(),
        rev2,
        "nothing was deployed"
    );
    let r = run(
        &c,
        &prod,
        &deploy("deploy.production", "prod", &rev3),
        "approval:t3:ap-1",
        "n-prod",
    )
    .unwrap();
    assert_eq!(r.status, "passed");
}

fn guest() -> kordlet_targets::hv::guest::HvGuest {
    let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    kordlet_targets::hv::guest::HvGuest {
        node_uri: "hv:lab:node:n1".into(),
        vmid: 101,
        profile: kordlet_targets::ssh::SshProfile {
            host: String::new(),
            uri: "hv:lab:node:n1/vm/101".into(),
            read_only: vec![
                v(&["cat", "/proc/sys/kernel/random/boot_id"]),
                v(&["systemctl", "is-active"]),
            ],
            mutating: vec![v(&["systemctl", "restart"])],
            mutating_tier: 2,
            highest_tier: 3,
            protected_children: vec![],
            blast_radius: "vm".into(),
            observe: vec![
                ("boot_id".into(), v(&["cat", "/proc/sys/kernel/random/boot_id"])),
                ("service:app".into(), v(&["systemctl", "is-active", "app"])),
            ],
            facts_ttl_s: 60,
        },
    }
}

// A command inside a guest runs once through the node's tool under a grant for its tier (the guest profile's mutating
// prefix), and passes on the payload's expect rule over the guest's own observations; a command the profile does not
// declare is the highest tier, which a grant does not reach; a lost answer is unknown and never sent again; with the
// guest agent dead nothing plans and nothing is sent.
#[test]
fn a_guest_command_runs_once_through_the_node_and_a_lost_answer_is_never_resent() {
    use kordlet_testkit::fake_hv::FakeHv;
    let tmp = tempfile::tempdir().unwrap();
    let hv = Arc::new(FakeHv::new(&[(101, "running", "ok")]));
    hv.answer_guest("cat", 0, "boot-1\n");
    hv.answer_guest("systemctl", 0, "active\n");
    let t = kordlet_targets::hv::guest::GuestTarget::new(guest(), hv.clone()).unwrap();
    let uri = "hv:lab:node:n1/vm/101";
    let c = custody(tmp.path(), &[(uri, 1)]);
    let exec = |argv: &[&str]| {
        json!({"effect_type": "vm.guest_exec", "targets": [uri], "params": {"argv": argv},
            "expect": [{"key": "service:app", "equals": "active"}]})
    };
    let restarts = || hv.calls().iter().filter(|c| c.contains("systemctl restart")).count();
    let r = run(&c, &t, &exec(&["systemctl", "restart", "app"]), "grant:g", "n-guest").unwrap();
    assert_eq!(r.status, "passed", "{:?}", r.observed);
    assert_eq!(restarts(), 1);
    assert!(matches!(
        run(
            &c,
            &t,
            &exec(&["systemctl", "restart", "app"]),
            "enrollment",
            "n-guest-t1"
        ),
        Err(PerformError::Tier { tier: 2, .. })
    ));
    assert!(matches!(
        run(&c, &t, &exec(&["reboot"]), "grant:g", "n-guest-reboot"),
        Err(PerformError::Tier { tier: 3, .. })
    ));
    hv.lose_guest_answers("systemctl restart");
    let r = run(
        &c,
        &t,
        &exec(&["systemctl", "restart", "app"]),
        "grant:g",
        "n-guest-lost",
    )
    .unwrap();
    assert_eq!(r.status, "unknown");
    assert_eq!(
        run(
            &c,
            &t,
            &exec(&["systemctl", "restart", "app"]),
            "grant:g",
            "n-guest-lost"
        ),
        Err(PerformError::InspectExisting)
    );
    assert_eq!(restarts(), 2, "each permit's command once");
    hv.kill_agent(101);
    assert!(matches!(
        run(
            &c,
            &t,
            &exec(&["systemctl", "restart", "app"]),
            "grant:g",
            "n-guest-dead"
        ),
        Err(PerformError::Refused(_))
    ));
    assert_eq!(restarts(), 2, "nothing is sent to a guest whose agent is dead");
}
