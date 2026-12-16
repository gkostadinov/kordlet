//! `kordlet admin handover`: the owner's hand on the worker handover (`ARCHITECTURE.md` 11.5, BUILD_PLAN O-4).
//!
//! A Python worker hands over to the Rust worker only when the owner names it here, one machine at a time:
//!
//! - `build --worker <id>...` pins the channel's current signed release for those workers, builds the bridge from
//!   the pinned v1 tree of the flip and publishes it. It offers the bridge to nobody, and withdraws an earlier offer.
//! - `select <id>...` offers the published bridge to those workers; each must be one its pins name.
//! - `clear` offers it to nobody; `status` shows the bridge, its pins and who it is offered to.
//!
//! Each is one request to the controller's handover socket (`kordlet_compat_v1::bridge`), which the controller serves
//! in its private run directory to a peer running as its own OS user only; nothing else selects a worker. The socket
//! builds only from the flip's pinned v1 tree, while it still has the digest recorded when it was pinned.
//!
//! Two subcommands never reach the controller:
//!
//! - `build --v1-root <dir> --pins <file> --out <file>` builds a bridge from another tree offline and writes the
//!   bundle; it is not published.
//! - `record-pin` records the digest of the pinned tree, for a data directory pinned before `admin flip --pin`
//!   recorded it. Check the tree first: the digest is what every later bridge build is compared with.

use std::path::Path;
use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};
use serde_json::{Value, json};

use crate::config::{self, Failure};

/// Sends one request to the handover socket in `run_dir`; an answer that says `ok: false` is an error with the
/// controller's reason.
pub fn call(run_dir: &Path, request: &Value) -> Result<Value, Failure> {
    let answer = kordlet_compat_v1::bridge::call(run_dir, request).map_err(|e| {
        Failure(format!(
            "the controller did not answer on its handover socket in {} ({e}); is it running with this run directory?",
            run_dir.display()
        ))
    })?;
    if answer.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(answer)
    } else {
        let reason = answer
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("the controller refused the request");
        Err(Failure(reason.to_string()))
    }
}

/// The request a subcommand sends.
pub fn request(matches: &ArgMatches) -> Result<Value, Failure> {
    let workers =
        |m: &ArgMatches, id: &str| -> Vec<String> { m.get_many::<String>(id).into_iter().flatten().cloned().collect() };
    match matches.subcommand() {
        Some(("status", _)) => Ok(json!({"op": "status"})),
        Some(("clear", _)) => Ok(json!({"op": "clear"})),
        Some(("select", m)) => Ok(json!({"op": "select", "workers": workers(m, "worker")})),
        Some(("build", m)) => {
            let mut req = json!({"op": "build", "workers": workers(m, "worker")});
            if let Some(channel) = m.get_one::<String>("channel") {
                req["channel"] = json!(channel);
            }
            Ok(req)
        }
        _ => Err(Failure("name a subcommand: status, build, select or clear".into())),
    }
}

/// The `handover` command.
pub fn command() -> Command {
    let target = |c: Command| config::target_args(c);
    Command::new("handover")
        .about("Hand Python workers over to the Rust worker, one owner-selected worker at a time")
        .subcommand_required(true)
        .subcommand(
            target(Command::new("status")).about("Show the published bridge, its pins and who it is offered to"),
        )
        .subcommand(
            target(Command::new("build"))
                .about("Build and publish a bridge for these workers; it is offered to nobody until selected")
                .arg(
                    Arg::new("worker")
                        .long("worker")
                        .value_name("ID")
                        .required_unless_present("v1-root")
                        .conflicts_with("v1-root")
                        .action(ArgAction::Append)
                        .help("A worker the bridge pins (repeat for more)"),
                )
                .arg(
                    Arg::new("channel")
                        .long("channel")
                        .value_name("CHANNEL")
                        .value_parser(["staging", "fleet"])
                        .help("The release channel whose binaries are pinned (default fleet)"),
                )
                .arg(
                    Arg::new("v1-root")
                        .long("v1-root")
                        .value_name("DIR")
                        .requires_all(["pins", "out"])
                        .help("Build offline from this v1 tree and write the bundle; nothing is published"),
                )
                .arg(
                    Arg::new("pins")
                        .long("pins")
                        .value_name("FILE")
                        .requires("v1-root")
                        .help("Offline: the pins (JSON: workers, version, binaries, channel)"),
                )
                .arg(
                    Arg::new("out")
                        .long("out")
                        .value_name("FILE")
                        .requires("v1-root")
                        .help("Offline: where the bundle is written"),
                ),
        )
        .subcommand(
            target(Command::new("record-pin"))
                .about("Record the digest of the flip's pinned v1 tree, after checking the tree (offline)"),
        )
        .subcommand(
            target(Command::new("select"))
                .about("Offer the published bridge to these workers (replaces the selection)")
                .arg(Arg::new("worker").value_name("ID").required(true).num_args(1..)),
        )
        .subcommand(target(Command::new("clear")).about("Offer the bridge to nobody"))
}

/// Builds a bridge offline from `--v1-root` with `--pins`, writes the bundle to `--out` and answers its description.
fn build_offline(m: &ArgMatches) -> Result<Value, Failure> {
    let arg = |id: &str| {
        m.get_one::<String>(id)
            .map(std::path::PathBuf::from)
            .unwrap_or_default()
    };
    let pins: kordlet_compat_v1::bridge::Pins =
        serde_json::from_slice(&std::fs::read(arg("pins")).map_err(|e| Failure(format!("--pins: {e}")))?)
            .map_err(|e| Failure(format!("--pins: {e}")))?;
    let bridge = kordlet_compat_v1::bridge::build(&arg("v1-root"), &pins).map_err(|e| Failure(e.to_string()))?;
    std::fs::write(arg("out"), &bridge.bytes).map_err(|e| Failure(format!("--out: {e}")))?;
    Ok(json!({"ok": true, "bridge": bridge.info, "pins": bridge.pins, "published": false}))
}

fn handover(matches: &ArgMatches) -> Result<(), Failure> {
    let sub = matches.subcommand().map(|(_, m)| m).unwrap_or(matches);
    let answer = match matches.subcommand() {
        Some(("build", m)) if m.get_one::<String>("v1-root").is_some() => build_offline(m)?,
        Some(("record-pin", m)) => {
            let target = config::target(m)?;
            let digest = kordlet_compat_v1::bridge::record_pinned_digest(&target.data_dir)
                .map_err(|e| Failure(format!("cannot record the pinned tree's digest: {e}")))?;
            json!({"ok": true, "pinned_digest": digest})
        }
        _ => {
            let target = config::target(sub)?;
            call(&target.run_dir, &request(matches)?)?
        }
    };
    println!("{}", serde_json::to_string_pretty(&answer)?);
    Ok(())
}

/// Runs the `handover` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    config::finish("handover", handover(matches))
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::path::PathBuf;
    #[cfg(unix)]
    use std::sync::Arc;

    #[cfg(unix)]
    use kordlet_controller::{Config, Extensions, Handle};
    #[cfg(unix)]
    use kordlet_types::Clock;

    use super::*;

    /// A controller that serves the handover socket in `run_dir`, with `worker-1` enrolled and a fleet release.
    #[cfg(unix)]
    fn start(dir: &Path, run_dir: &Path) -> Handle {
        let clock: Arc<dyn Clock> = Arc::new(kordlet_proc::clock::SystemClock);
        let journal = crate::controller::test_support::journal(dir, clock.clone());
        let manifest = json!({"manifest": {"version": "2.1.0", "sequence": 1,
            "targets": {"x86_64-unknown-linux-musl": {"sha256": "ab".repeat(32), "size": 7}},
            "min_launcher": "2.0.0", "protocols": [1]}, "signature": "00".repeat(64)});
        let worker = kordlet_types::EntityDoc {
            kind: kordlet_domain::entities::worker::KIND,
            id: "worker-1".into(),
            rev: 1,
            status: None,
            doc: json!({"id": "worker-1", "projects": ["demo"]}),
        };
        journal
            .writer()
            .submit(move |tx| {
                tx.put_setting(&kordlet_controller::release::channel_key("fleet"), &manifest)?;
                tx.put_entity(&worker)
            })
            .wait()
            .expect("seeded");
        kordlet_proc::private_dir(run_dir).expect("the run directory");
        let mut config = Config::new(kordlet_domain::config::Config::default());
        config.run_dir = Some(run_dir.to_path_buf());
        config.limits.disk_check_interval = std::time::Duration::ZERO;
        config.limits.disk_floor_bytes = 0;
        config.limits.free_bytes = |_| Ok(u64::MAX / 2);
        let extensions = Extensions {
            services: vec![kordlet_compat_v1::bridge::service],
            ..Extensions::default()
        };
        kordlet_controller::start(
            config,
            journal,
            kordlet_kit::Kit::load_embedded(),
            clock,
            kordlet_testkit::sut::test_grant(),
            extensions,
        )
    }

    fn matches(args: &[&str]) -> ArgMatches {
        command()
            .try_get_matches_from(std::iter::once("handover").chain(args.iter().copied()))
            .expect("parsed")
    }

    #[cfg(unix)]
    async fn ask(run_dir: &Path, args: &[&str]) -> Result<Value, Failure> {
        let request = request(&matches(args))?;
        let run_dir: PathBuf = run_dir.to_path_buf();
        tokio::task::spawn_blocking(move || call(&run_dir, &request))
            .await
            .expect("joined")
    }

    /// A minimal v1 tree: v1's handover hook, a placeholder entry point and a `pyproject.toml`, shared with the
    /// bridge tests of `kordlet-compat-v1`.
    #[cfg(unix)]
    fn repo() -> String {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../kordlet-compat-v1/tests/fixtures/v1_tree")
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .to_string()
    }

    // The owner builds a bridge for an enrolled worker (offered to nobody), selects it, and clears it; a worker the
    // pins do not name, or one not enrolled, is refused; a new bridge withdraws the offer.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_owner_builds_selects_and_clears_over_the_handover_socket() {
        let dir = tempfile::tempdir().expect("temp dir");
        let run_dir = dir.path().join("run");
        let data = dir.path().join("data");
        // The flip pinned the v1 tree and recorded its digest: the socket builds from it, never from a named tree.
        kordlet_proc::private_dir(&data).expect("data dir");
        kordlet_compat_v1::flip::pin_v1_tree(Path::new(&repo()), &data).expect("pinned");
        let digest = kordlet_compat_v1::bridge::record_pinned_digest(&data).expect("recorded");
        let handle = start(&data, &run_dir);
        let status = ask(&run_dir, &["status"]).await.expect("status");
        assert_eq!(status["bridge"], Value::Null);
        assert_eq!(status["selected"], json!([]));
        let refused = ask(&run_dir, &["build", "--worker", "worker-9"]).await.unwrap_err();
        assert!(refused.0.contains("not an enrolled worker"), "{}", refused.0);
        let refused = ask(&run_dir, &["select", "worker-1"]).await.unwrap_err();
        assert!(refused.0.contains("no bridge is published"), "{}", refused.0);
        let built = ask(&run_dir, &["build", "--worker", "worker-1"]).await.expect("built");
        assert_eq!(built["bridge"]["version"].as_str().map(str::len), Some(64));
        assert_ne!(
            built["bridge"]["version"],
            json!(digest),
            "the pins file changes the digest"
        );
        assert_eq!(built["selected"], json!([]), "publishing offers it to nobody");
        assert_eq!(built["pins"]["workers"], json!(["worker-1"]));
        assert_eq!(built["pins"]["version"], "2.1.0", "the fleet release is pinned");
        assert_eq!(
            built["pins"]["binaries"]["x86_64-unknown-linux-musl"]["sha256"],
            "ab".repeat(32)
        );
        let journal = handle.journal().clone();
        assert_eq!(kordlet_compat_v1::bridge::offer(&journal, "worker-1"), None);
        let refused = ask(&run_dir, &["select", "worker-2"]).await.unwrap_err();
        assert!(refused.0.contains("does not pin worker worker-2"), "{}", refused.0);
        let selected = ask(&run_dir, &["select", "worker-1"]).await.expect("selected");
        assert_eq!(selected["selected"], json!(["worker-1"]));
        let offered = kordlet_compat_v1::bridge::offer(&journal, "worker-1").expect("offered");
        assert_eq!(offered, serde_json::from_value(built["bridge"].clone()).unwrap());
        // A new bridge is offered to nobody until the owner selects again.
        ask(&run_dir, &["build", "--worker", "worker-1"])
            .await
            .expect("rebuilt");
        assert_eq!(kordlet_compat_v1::bridge::offer(&journal, "worker-1"), None);
        ask(&run_dir, &["select", "worker-1"]).await.expect("selected");
        let cleared = ask(&run_dir, &["clear"]).await.expect("cleared");
        assert_eq!(cleared["selected"], json!([]));
        assert_eq!(kordlet_compat_v1::bridge::offer(&journal, "worker-1"), None);
        handle.shutdown().await;
    }

    // An offline build from another tree writes the bundle and publishes nothing; it never reaches a controller.
    #[cfg(unix)]
    #[test]
    fn an_offline_build_writes_the_bundle_and_publishes_nothing() {
        let dir = tempfile::tempdir().expect("temp dir");
        let pins = dir.path().join("pins.json");
        std::fs::write(
            &pins,
            json!({"workers": ["worker-1"], "version": "2.1.0",
                "binaries": {"x86_64-unknown-linux-musl": {"sha256": "ab".repeat(32), "size": 7}}})
            .to_string(),
        )
        .unwrap();
        let out = dir.path().join("bridge.tar.gz");
        let m = matches(&[
            "build",
            "--v1-root",
            &repo(),
            "--pins",
            &pins.to_string_lossy(),
            "--out",
            &out.to_string_lossy(),
        ]);
        let (_, sub) = m.subcommand().unwrap();
        let answer = build_offline(sub).expect("built");
        assert_eq!(answer["published"], false);
        assert_eq!(
            std::fs::metadata(&out).unwrap().len(),
            answer["bridge"]["size"].as_u64().unwrap()
        );
        assert!(
            command()
                .try_get_matches_from(["handover", "build", "--v1-root", "x"])
                .is_err(),
            "an offline build names its pins and its output"
        );
        assert!(
            command()
                .try_get_matches_from([
                    "handover",
                    "build",
                    "--worker",
                    "w",
                    "--v1-root",
                    "x",
                    "--pins",
                    "p",
                    "--out",
                    "o"
                ])
                .is_err(),
            "and is never a published build"
        );
    }

    #[test]
    fn a_controller_that_is_not_there_is_named_by_its_run_directory() {
        let dir = tempfile::tempdir().expect("temp dir");
        let error = call(dir.path(), &json!({"op": "status"})).unwrap_err();
        assert!(error.0.contains("handover socket"), "{}", error.0);
    }

    #[test]
    fn select_needs_a_worker_and_build_needs_one_too() {
        assert!(command().try_get_matches_from(["handover", "select"]).is_err());
        assert!(command().try_get_matches_from(["handover", "build"]).is_err());
        assert!(command().try_get_matches_from(["handover"]).is_err());
        let req = request(&matches(&["select", "a", "b"])).unwrap();
        assert_eq!(req, json!({"op": "select", "workers": ["a", "b"]}));
    }
}
