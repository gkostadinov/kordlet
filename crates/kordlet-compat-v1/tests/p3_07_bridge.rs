//! P3-07: the bridge bundle and the Python half of the worker handover (v1's `handover.py`, from a recorded v1 tree).
#![cfg(unix)]

mod p1_13_support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use kordlet_compat_v1::bridge::{self, PinnedBinary, Pins};
use serde_json::{Value, json};

/// A v1 tree as a v1 installation holds it, reduced to what the bridge and the handover read: v1's `handover.py`
/// (recorded from v1's last release), a placeholder entry point and a `pyproject.toml`.
fn v1_tree() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/v1_tree")
}

fn python() -> String {
    std::env::var("KORDLET_PYTHON").unwrap_or_else(|_| "python3".to_string())
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    hex::encode(sha2::Sha256::digest(bytes))
}

fn pins(workers: &[&str], binary: &[u8]) -> Pins {
    Pins {
        workers: workers.iter().map(|s| s.to_string()).collect(),
        version: "2.1.0".into(),
        binaries: BTreeMap::from([(
            triple(),
            PinnedBinary {
                sha256: sha256_hex(binary),
                size: binary.len() as u64,
            },
        )]),
        channel: "fleet".into(),
    }
}

fn triple() -> String {
    let arch = std::env::consts::ARCH;
    if cfg!(target_os = "macos") {
        format!("{arch}-apple-darwin")
    } else {
        format!("{arch}-unknown-linux-musl")
    }
}

/// Extracts a bundle with tar and returns the directory.
fn extract(bytes: &[u8]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let bundle = dir.path().join("bundle.tar.gz");
    std::fs::write(&bundle, bytes).unwrap();
    let tree = dir.path().join("tree");
    std::fs::create_dir_all(&tree).unwrap();
    let ok = Command::new("tar")
        .args(["-xzf"])
        .arg(&bundle)
        .arg("-C")
        .arg(&tree)
        .status()
        .unwrap();
    assert!(ok.success());
    dir
}

/// A fake `kordlet` that logs its arguments and behaves as `mode` says for the trial.
fn fake_binary(dir: &Path, mode: &str) -> Vec<u8> {
    let log = dir.join("calls.log");
    let script = format!(
        r#"#!/bin/sh
echo "$@" >> "{log}"
case "$1 $2" in
  "worker import-v1") echo '{{"config": "{dir}/v2/worker.toml"}}' ;;
  "worker run")
    case "{mode}" in
      hang) sleep 30 ;;
      fail) exit 3 ;;
      ok) exit 86 ;;
    esac ;;
  "service install") exit 0 ;;
  "service switch") exit 0 ;;
esac
"#,
        log = log.display(),
        dir = dir.display(),
    );
    script.into_bytes()
}

/// A bridge tree with pins, a worker config and the fake binary already in place; returns the tree root.
fn setup(dir: &Path, workers: &[&str], mode: &str, with_pins: bool) -> (PathBuf, PathBuf) {
    let tree = dir.join("tree");
    std::fs::create_dir_all(tree.join("swarmhub")).unwrap();
    std::fs::copy(
        v1_tree().join("swarmhub/handover.py"),
        tree.join("swarmhub/handover.py"),
    )
    .unwrap();
    std::fs::write(tree.join("swarmhub/__init__.py"), "").unwrap();
    let binary = fake_binary(dir, mode);
    if with_pins {
        let mut p = serde_json::to_value(pins(workers, &binary)).unwrap();
        p["trial_seconds"] = json!(2);
        p["switch_seconds"] = json!(1);
        std::fs::write(tree.join(bridge::PINS_FILE), serde_json::to_vec(&p).unwrap()).unwrap();
    }
    let state = dir.join("state");
    std::fs::create_dir_all(state.join("handover")).unwrap();
    let placed = state.join("handover").join("kordlet-2.1.0");
    std::fs::write(&placed, &binary).unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&placed, std::fs::Permissions::from_mode(0o755)).unwrap();
    let config = dir.join("worker.json");
    std::fs::write(
        &config,
        serde_json::to_vec(
            &json!({"id": "worker-1", "state_dir": state, "controller": "https://ctl.example.com",
            "token_file": dir.join("worker.key")}),
        )
        .unwrap(),
    )
    .unwrap();
    (tree, config)
}

fn maybe_run(tree: &Path, config: &Path) {
    let code = "import json, sys; from swarmhub import handover; \
                handover.maybe_run(json.load(open(sys.argv[1])), sys.argv[1])";
    let out = Command::new(python())
        .args(["-c", code])
        .arg(config)
        .env("PYTHONPATH", tree)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "maybe_run raised: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn state(dir: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(dir.join("state/handover.json")).unwrap_or_default()).unwrap_or(Value::Null)
}

fn calls(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("calls.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

mod tests {
    mod bridge {
        use super::super::*;

        #[test]
        fn the_bridge_digest_is_what_v1_computes_for_the_tree_it_extracts() {
            // The digest covers the pins file, which names a target triple: pin the one the digest was recorded
            // with, whatever host runs the test.
            let mut p = pins(&["worker-1"], b"binary");
            let binary = p.binaries.pop_first().expect("one pinned binary").1;
            p.binaries.insert("aarch64-apple-darwin".to_string(), binary);
            let built = bridge::build(&v1_tree(), &p).unwrap();
            assert_eq!(built.info.bundle_sha256, sha256_hex(&built.bytes));
            let dir = extract(&built.bytes);
            let tree = dir.path().join("tree");
            // v1's `swarmhub.release.compute_version` of this tree, recorded before v1 left the repository.
            assert_eq!(
                built.info.version,
                "6fcd4ea59c4404a5b3be17576c5a621ceff76d35471cc08f98e9f97c95b1dc0e"
            );
            // The pins inside are the ones given, and the bundle carries the handover script.
            let inside: Pins = serde_json::from_slice(&std::fs::read(tree.join(bridge::PINS_FILE)).unwrap()).unwrap();
            assert_eq!(inside, p);
            assert!(tree.join(bridge::HANDOVER_FILE).is_file());
            // Building twice gives the same bytes.
            assert_eq!(bridge::build(&v1_tree(), &p).unwrap().bytes, built.bytes);
        }

        #[test]
        fn without_pins_or_without_this_worker_the_hook_does_nothing() {
            let dir = tempfile::tempdir().unwrap();
            let (tree, config) = setup(dir.path(), &["worker-1"], "ok", false);
            maybe_run(&tree, &config);
            assert!(calls(dir.path()).is_empty());
            assert_eq!(state(dir.path()), Value::Null);
            let other = tempfile::tempdir().unwrap();
            let (tree, config) = setup(other.path(), &["worker-2"], "ok", true);
            maybe_run(&tree, &config);
            assert!(calls(other.path()).is_empty());
        }

        #[test]
        fn a_trial_that_hangs_or_fails_returns_to_the_python_loop_and_is_not_retried() {
            for mode in ["hang", "fail"] {
                let dir = tempfile::tempdir().unwrap();
                let (tree, config) = setup(dir.path(), &["worker-1"], mode, true);
                let started = std::time::Instant::now();
                maybe_run(&tree, &config);
                assert!(
                    started.elapsed() < std::time::Duration::from_secs(20),
                    "{mode}: the hang was cut at the deadline"
                );
                assert_eq!(state(dir.path())["status"], "failed", "{mode}");
                let after_first = calls(dir.path()).len();
                assert!(
                    !calls(dir.path()).iter().any(|c| c.starts_with("service")),
                    "{mode}: no service was touched"
                );
                maybe_run(&tree, &config);
                assert_eq!(
                    calls(dir.path()).len(),
                    after_first,
                    "{mode}: the failed version is not tried again"
                );
            }
        }

        #[test]
        fn a_confirmed_trial_installs_beside_the_old_service_and_starts_the_switch() {
            let dir = tempfile::tempdir().unwrap();
            let (tree, config) = setup(dir.path(), &["worker-1"], "ok", true);
            maybe_run(&tree, &config);
            let log = calls(dir.path());
            let install = log
                .iter()
                .find(|c| c.starts_with("service install"))
                .expect("installed");
            assert!(install.contains("--adopt-from kordlet-worker") && install.contains("--name kordlet-worker-v2"));
            assert!(install.contains("--apply"));
            assert!(
                log.iter()
                    .any(|c| c == "service switch --from kordlet-worker --to kordlet-worker-v2")
            );
            // The switch never stopped this process (the fake does nothing), so the handover counts as failed and the
            // Python loop resumes.
            assert_eq!(state(dir.path())["status"], "failed");
            assert!(dir.path().join("state/handover/install/current.json").is_file());
        }

        #[test]
        fn only_a_selected_worker_is_offered_the_published_bridge() {
            let dir = tempfile::tempdir().unwrap();
            let j = p1_13_support::journal(dir.path());
            let built = bridge::build(&v1_tree(), &pins(&["worker-1"], b"binary")).unwrap();
            bridge::publish(&j, &built).unwrap();
            assert_eq!(bridge::offer(&j, "worker-1"), None, "nobody is selected yet");
            bridge::select(&j, &["worker-1".to_string()]).unwrap();
            let offered = bridge::offer(&j, "worker-1").unwrap();
            assert_eq!(offered, built.info);
            assert_eq!(bridge::bundle_bytes(&j, &offered).unwrap(), built.bytes);
            assert_eq!(bridge::offer(&j, "worker-2"), None);
            bridge::select(&j, &[]).unwrap();
            assert_eq!(bridge::offer(&j, "worker-1"), None);
        }

        // The owner's handover ops: a bridge is built only for enrolled workers and pins the channel's signed release; it is
        // offered to nobody until selected, only workers its pins name can be selected, and a new bridge withdraws the offer.
        #[test]
        fn a_bridge_is_offered_only_to_workers_the_owner_selects_from_its_pins() {
            let dir = tempfile::tempdir().unwrap();
            let j = p1_13_support::journal(dir.path());
            let enrolled = |w: &str| w == "worker-1" || w == "worker-2";
            let op = |req: Value| bridge::admin_op(&j, &enrolled, &req);
            let build = |workers: Value| json!({"op": "build", "workers": workers});
            // Only the flip's pinned tree, and only with the digest recorded when it was pinned.
            let data = j.dir().to_path_buf();
            let refused = op(build(json!(["worker-1"])));
            assert!(refused["error"].as_str().unwrap().contains("no digest"), "{refused}");
            kordlet_compat_v1::flip::pin_v1_tree(&v1_tree(), &data).unwrap();
            bridge::record_pinned_digest(&data).unwrap();
            let elsewhere = op(json!({"op": "build", "workers": ["worker-1"], "v1_root": v1_tree().to_string_lossy()}));
            assert!(
                elsewhere["error"]
                    .as_str()
                    .unwrap()
                    .contains("only from the flip's pinned"),
                "a request names no tree: {elsewhere}"
            );
            let readme = bridge::default_root(&data).join("pyproject.toml");
            let original = std::fs::read(&readme).unwrap();
            std::fs::write(&readme, b"[project]\nname = \"changed\"\n").unwrap();
            let changed = op(build(json!(["worker-1"])));
            assert!(
                changed["error"]
                    .as_str()
                    .unwrap()
                    .contains("changed since it was pinned"),
                "{changed}"
            );
            std::fs::write(&readme, original).unwrap();
            let refused = op(build(json!(["worker-1"])));
            assert_eq!(refused["ok"], false);
            assert!(
                refused["error"].as_str().unwrap().contains("no fleet release"),
                "{refused}"
            );
            let manifest = json!({"manifest": {"version": "2.1.0", "sequence": 1,
        "targets": {"aarch64-apple-darwin": {"sha256": "cd".repeat(32), "size": 9}},
        "min_launcher": "2.0.0", "protocols": [1]}, "signature": "00".repeat(64)});
            j.writer()
                .submit(move |tx| tx.put_setting(&kordlet_controller::release::channel_key("fleet"), &manifest))
                .wait()
                .unwrap();
            let refused = op(build(json!(["worker-9"])));
            assert!(
                refused["error"].as_str().unwrap().contains("not an enrolled worker"),
                "{refused}"
            );
            assert_eq!(op(build(json!([])))["ok"], false, "a bridge names its workers");
            let refused = op(json!({"op": "select", "workers": ["worker-1"]}));
            assert!(
                refused["error"].as_str().unwrap().contains("no bridge is published"),
                "{refused}"
            );
            let built = op(build(json!(["worker-1"])));
            assert_eq!(built["ok"], true, "{built}");
            assert_eq!(built["pins"]["version"], "2.1.0");
            assert_eq!(built["pins"]["binaries"]["aarch64-apple-darwin"]["size"], 9);
            assert_eq!(built["selected"], json!([]));
            assert_eq!(bridge::offer(&j, "worker-1"), None, "publishing offers it to nobody");
            let refused = op(json!({"op": "select", "workers": ["worker-2"]}));
            assert!(
                refused["error"]
                    .as_str()
                    .unwrap()
                    .contains("does not pin worker worker-2"),
                "{refused}"
            );
            assert_eq!(
                op(json!({"op": "select", "workers": ["worker-1"]}))["selected"],
                json!(["worker-1"])
            );
            assert!(bridge::offer(&j, "worker-1").is_some());
            assert_eq!(bridge::offer(&j, "worker-2"), None);
            assert_eq!(op(build(json!(["worker-1", "worker-2"])))["ok"], true);
            assert_eq!(bridge::offer(&j, "worker-1"), None, "a new bridge withdraws the offer");
            assert_eq!(op(json!({"op": "select", "workers": ["worker-2"]}))["ok"], true);
            assert_eq!(op(json!({"op": "clear"}))["selected"], json!([]));
            assert_eq!(bridge::offer(&j, "worker-2"), None);
            assert_eq!(
                op(json!({"op": "status"}))["pins"]["workers"],
                json!(["worker-1", "worker-2"])
            );
            assert_eq!(op(json!({"op": "nope"}))["ok"], false);
        }
    }
}
