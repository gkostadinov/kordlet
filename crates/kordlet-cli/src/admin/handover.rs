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
//! in its private run directory to a peer running as its own OS user only; nothing else selects a worker.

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
            if let Some(root) = m.get_one::<String>("v1-root") {
                let root = std::path::absolute(root).map_err(|e| Failure(format!("--v1-root: {e}")))?;
                req["v1_root"] = json!(root.to_string_lossy());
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
                        .required(true)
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
                        .help("The v1 tree to build from (default: the pinned copy of the flip)"),
                ),
        )
        .subcommand(
            target(Command::new("select"))
                .about("Offer the published bridge to these workers (replaces the selection)")
                .arg(Arg::new("worker").value_name("ID").required(true).num_args(1..)),
        )
        .subcommand(target(Command::new("clear")).about("Offer the bridge to nobody"))
}

fn handover(matches: &ArgMatches) -> Result<(), Failure> {
    let sub = matches.subcommand().map(|(_, m)| m).unwrap_or(matches);
    let target = config::target(sub)?;
    let answer = call(&target.run_dir, &request(matches)?)?;
    println!("{}", serde_json::to_string_pretty(&answer)?);
    Ok(())
}

/// Runs the `handover` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    config::finish("handover", handover(matches))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use kordlet_controller::{Config, Extensions, Handle};
    use kordlet_types::Clock;

    use super::*;

    /// A controller that serves the handover socket in `run_dir`, with `worker-1` enrolled and a fleet release.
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

    async fn ask(run_dir: &Path, args: &[&str]) -> Result<Value, Failure> {
        let request = request(&matches(args))?;
        let run_dir: PathBuf = run_dir.to_path_buf();
        tokio::task::spawn_blocking(move || call(&run_dir, &request))
            .await
            .expect("joined")
    }

    fn repo() -> String {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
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
        let handle = start(&data, &run_dir);
        let status = ask(&run_dir, &["status"]).await.expect("status");
        assert_eq!(status["bridge"], Value::Null);
        assert_eq!(status["selected"], json!([]));
        let refused = ask(&run_dir, &["build", "--worker", "worker-9", "--v1-root", &repo()])
            .await
            .unwrap_err();
        assert!(refused.0.contains("not an enrolled worker"), "{}", refused.0);
        let refused = ask(&run_dir, &["select", "worker-1"]).await.unwrap_err();
        assert!(refused.0.contains("no bridge is published"), "{}", refused.0);
        let built = ask(&run_dir, &["build", "--worker", "worker-1", "--v1-root", &repo()])
            .await
            .expect("built");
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
        ask(&run_dir, &["build", "--worker", "worker-1", "--v1-root", &repo()])
            .await
            .expect("rebuilt");
        assert_eq!(kordlet_compat_v1::bridge::offer(&journal, "worker-1"), None);
        ask(&run_dir, &["select", "worker-1"]).await.expect("selected");
        let cleared = ask(&run_dir, &["clear"]).await.expect("cleared");
        assert_eq!(cleared["selected"], json!([]));
        assert_eq!(kordlet_compat_v1::bridge::offer(&journal, "worker-1"), None);
        handle.shutdown().await;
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
