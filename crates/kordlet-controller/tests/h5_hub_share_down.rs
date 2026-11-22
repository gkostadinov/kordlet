//! Hub stage H5 rehearsed on temporary trees: the controller holding the hub keeps answering every verb while the
//! share is down (renamed away as an unmount leaves it, made unreadable, or missing the folder that holds the locks),
//! writes nothing where the share was, reports each failed sync pass without importing or releasing anything and
//! backs off; once the share is back, one pass mirrors everything the journal gained and the tree reads back through
//! the file backend, and through the hub-v1 reference CLI when `KORDLET_HUB_V1_REFERENCE` names it.

mod p1_20_support;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use kordlet_controller::hub_svc::{HubAuthority, SHARE_RETRY_FIRST, VerbRequest};
use kordlet_domain::View;
use kordlet_domain::command::hub::{KIND, SHARE, hub_state};
use kordlet_hub::cli::{HubConfig, Output, run};
use kordlet_hub::fs::layout::resource_dir;
use p1_20_support::*;
use serde_json::{Value, json};

const CHANNEL: &str = "example-v1";

/// The reference CLI and the channel id it expects, when configured (the id is read from the script, never kept here).
fn reference() -> Option<(PathBuf, String)> {
    let path = PathBuf::from(std::env::var_os("KORDLET_HUB_V1_REFERENCE")?);
    let text = std::fs::read_to_string(&path).ok()?;
    let marker = "get(\"channel_id\") != \"";
    let at = text.find(marker)? + marker.len();
    let end = text[at..].find('"')? + at;
    Some((path, text[at..end].to_string()))
}

fn share(root: &Path, channel: &str) {
    for d in ["registry", "tasks", "messages", "acks", "resources"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    std::fs::write(
        root.join("channel.json"),
        format!("{{\"channel_id\": \"{channel}\", \"version\": 1}}\n"),
    )
    .unwrap();
    std::fs::write(
        root.join("machines.json"),
        "{\"m1\": {\"machine\": \"m1\", \"hostname\": \"host-m1\"}}\n",
    )
    .unwrap();
    std::fs::write(root.join("AGENTS.md"), "# Example hub protocol\n").unwrap();
}

fn argv(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| a.to_string()).collect()
}

/// A verb run by the file backend on the tree, as a legacy reader would see it.
fn file_backend(root: &Path, channel: &str, machine: &str, args: &[&str]) -> Output {
    let config = HubConfig {
        channel_id: Some(channel.into()),
        ..HubConfig::default()
    };
    run(&config, Some(&root.to_string_lossy()), Some(machine), &argv(args))
}

fn json_of(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("{e}: {text}"))
}

struct Rehearsal {
    _dir: tempfile::TempDir,
    mount: PathBuf,
    root: PathBuf,
    away: PathBuf,
    channel: String,
    reference: Option<PathBuf>,
    handle: kordlet_controller::Handle,
    authority: Arc<HubAuthority>,
}

impl Rehearsal {
    fn new() -> Rehearsal {
        let dir = tempfile::tempdir().unwrap();
        let reference = reference();
        let channel = reference.as_ref().map_or(CHANNEL.to_string(), |r| r.1.clone());
        let mount = dir.path().join("mount");
        let root = mount.join("hub");
        share(&root, &channel);
        let clock = ManualClock::at(T0);
        let journal = open_journal(&dir.path().join("journal"), clock.clone());
        let handle = start(journal, clock, json!({}));
        let authority = Arc::new(
            HubAuthority::new(handle.clone(), root.clone(), channel.clone(), dir.path().join("state"))
                .with_grace(Duration::ZERO),
        );
        Rehearsal {
            away: dir.path().join("away"),
            _dir: dir,
            mount,
            root,
            channel,
            reference: reference.map(|r| r.0),
            handle,
            authority,
        }
    }

    async fn verb(&self, machine: &str, args: &[&str]) -> kordlet_controller::hub_svc::VerbAnswer {
        let req = VerbRequest {
            machine: machine.into(),
            root: self.root.to_string_lossy().into_owned(),
            host: "client-host".into(),
            argv: argv(args),
        };
        self.authority.verb(req, "worker:w1").await
    }

    /// A verb that must answer 0; its stdout as JSON.
    async fn ok(&self, machine: &str, args: &[&str]) -> Value {
        let a = self.verb(machine, args).await;
        assert_eq!(a.code, 0, "{args:?}: {a:?}");
        json_of(&a.stdout)
    }

    fn share_entity(&self) -> Value {
        self.handle.live().entity(KIND, SHARE).unwrap_or_default()
    }

    /// A verb run by the file backend as the machine of the agent it names (b2 is on m2).
    fn file_backend(&self, args: &[&str]) -> Output {
        let machine = if args.contains(&"b2") { "m2" } else { "m1" };
        file_backend(&self.root, &self.channel, machine, args)
    }

    /// A read through the file backend that must answer 0; its stdout as JSON.
    fn read(&self, args: &[&str]) -> Value {
        let out = self.file_backend(args);
        assert_eq!(out.code, 0, "{args:?}: {out:?}");
        json_of(&out.stdout)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn h5_the_hub_keeps_answering_while_the_share_is_down_and_the_mirror_catches_up() {
    let h = Rehearsal::new();

    // Stage H4 as it runs today: the share up, the window closed by the first exclusive verb.
    assert_eq!(h.authority.sync_once().await.error, None);
    h.ok("m1", &["register", "--agent", "a1", "--tool", "codex"]).await;
    h.ok("m2", &["register", "--agent", "b2", "--tool", "claude"]).await;
    let create = |title: &'static str| {
        [
            "task-create",
            "--agent",
            "a1",
            "--title",
            title,
            "--project",
            "demo",
            "--authorization",
            "owner",
        ]
    };
    let t1 = h.ok("m1", &create("first")).await["id"].as_str().unwrap().to_string();
    let t2 = h.ok("m1", &create("second")).await["id"].as_str().unwrap().to_string();
    h.ok("m2", &["claim", "--agent", "b2", "--task", &t1]).await;
    for resource in ["demo:main", "demo:old"] {
        h.ok("m1", &["resource-acquire", "--agent", "a1", "--resource", resource])
            .await;
    }
    let up = h.authority.sync_once().await;
    assert_eq!((up.error.clone(), up.failures), (None, 0), "{up:?}");
    let old_lock = h.root.join("resources").join(resource_dir("demo:old"));
    assert!(old_lock.is_dir() && h.root.join("tasks").join(&t1).join("claim").is_dir());

    // The share goes away as an unmount leaves it: nothing at the path.
    std::fs::rename(&h.mount, &h.away).unwrap();

    // Reads.
    let protocol = h.verb("m1", &["protocol"]).await;
    assert!(
        protocol.code == 0 && protocol.stdout.contains("Example hub protocol"),
        "{protocol:?}"
    );
    assert_eq!(h.ok("m1", &["agents"]).await.as_array().unwrap().len(), 2);
    assert_eq!(h.ok("m1", &["tasks"]).await.as_array().unwrap().len(), 2);
    // Appends.
    h.ok("m2", &["heartbeat", "--agent", "b2", "--status", "active"]).await;
    let sent = h
        .ok(
            "m1",
            &[
                "send",
                "--agent",
                "a1",
                "--to",
                "b2",
                "--text",
                "while the share is down",
            ],
        )
        .await;
    h.ok("m1", &["register", "--agent", "c3", "--tool", "gemini"]).await;
    let t3 = h.ok("m1", &create("third")).await["id"].as_str().unwrap().to_string();
    // Exclusive verbs: claims, completion, locks, and a held lock still refused.
    h.ok("m1", &["claim", "--agent", "a1", "--task", &t2]).await;
    h.ok(
        "m2",
        &["complete", "--agent", "b2", "--task", &t1, "--text", "done offline"],
    )
    .await;
    h.ok("m1", &["resource-release", "--agent", "a1", "--resource", "demo:old"])
        .await;
    h.ok("m2", &["resource-acquire", "--agent", "b2", "--resource", "demo:new"])
        .await;
    let held = h
        .verb("m2", &["resource-acquire", "--agent", "b2", "--resource", "demo:main"])
        .await;
    assert_eq!(held.code, 2, "{held:?}");
    assert!(held.stderr.contains("\"holder\": \"a1\""), "{held:?}");
    let inbox = h.ok("m2", &["inbox", "--agent", "b2"]).await;
    assert_eq!(inbox[0]["id"], sent["id"]);
    assert!(!h.mount.exists(), "no verb wrote where the share was");

    // Sync passes: the share reported unavailable, nothing imported or released, the waits growing.
    let records = hub_state(&*h.handle.live());
    let first = h.authority.sync_once().await;
    assert_eq!(first.error.as_deref(), Some("the share is unavailable"), "{first:?}");
    assert!(first.share_down);
    assert_eq!(
        (first.failures, first.retry_after, first.mirrored, first.imported),
        (1, Some(SHARE_RETRY_FIRST), 0, 0)
    );
    let second = h.authority.sync_once().await;
    assert_eq!((second.failures, second.retry_after), (2, Some(SHARE_RETRY_FIRST * 2)));
    assert_eq!(
        hub_state(&*h.handle.live()),
        records,
        "a share that is down changed no record"
    );
    assert!(!h.mount.exists(), "the mirror wrote nothing where the share was");
    let down = h.share_entity();
    assert_eq!(
        (down["available"].clone(), down["failures"].clone()),
        (json!(false), json!(2))
    );

    // The share returns: one pass catches up, the next has nothing to do.
    std::fs::rename(&h.away, &h.mount).unwrap();
    let back = h.authority.sync_once().await;
    assert_eq!(
        (back.error.clone(), back.failures, back.retry_after),
        (None, 0, None),
        "{back:?}"
    );
    assert!(
        back.mirrored > 0 && back.conflicts == 0 && back.imported == 0,
        "{back:?}"
    );
    assert_eq!(h.share_entity()["available"], json!(true));
    let again = h.authority.sync_once().await;
    assert_eq!(
        (again.error.clone(), again.mirrored, again.imported, again.conflicts),
        (None, 0, 0, 0),
        "{again:?}"
    );

    // The tree holds what the journal gained while the share was down, as a legacy reader sees it.
    let tasks = h.read(&["tasks"]);
    let by_id = |id: &str| {
        tasks
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == id)
            .cloned()
            .unwrap()
    };
    assert_eq!(
        (by_id(&t1)["status"].clone(), by_id(&t1)["owner"].clone()),
        (json!("done"), json!("b2"))
    );
    assert_eq!(
        (by_id(&t2)["status"].clone(), by_id(&t2)["owner"].clone()),
        (json!("active"), json!("a1"))
    );
    assert_eq!(by_id(&t3)["status"], json!("queued"));
    let agents = h.read(&["agents"]);
    assert_eq!(agents.as_array().unwrap().len(), 3);
    let inbox = h.read(&["inbox", "--agent", "b2"]);
    assert_eq!(inbox[0]["text"], json!("while the share is down"));
    assert!(
        !old_lock.exists(),
        "the release made while the share was down is mirrored"
    );
    assert!(
        h.root
            .join("resources")
            .join(resource_dir("demo:new"))
            .join("owner.json")
            .is_file(),
        "and the new lock"
    );
    let refused = h.file_backend(&["resource-acquire", "--agent", "a1", "--resource", "demo:new"]);
    assert_eq!(refused.code, 2, "the mirrored lock holds on the share: {refused:?}");

    if let Some(script) = &h.reference {
        let no_age = |t: &str| {
            t.lines()
                .filter(|l| !l.contains("heartbeat_age_seconds"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        for args in [
            &["tasks"][..],
            &["agents"],
            &["task-show", "--task", &t2],
            &["inbox", "--agent", "b2", "--all"],
        ] {
            let out = std::process::Command::new("python3")
                .arg(script)
                .arg("--root")
                .arg(&h.root)
                .args(["--machine", if args.contains(&"b2") { "m2" } else { "m1" }])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                no_age(&String::from_utf8_lossy(&out.stdout)),
                no_age(&h.file_backend(args).stdout),
                "the reference reads the caught-up tree as the file backend does: {args:?}"
            );
        }
    } else {
        eprintln!("reference not configured (KORDLET_HUB_V1_REFERENCE): read back through the file backend only");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn h5_a_share_half_there_or_unreadable_releases_nothing_and_the_verbs_go_on() {
    let h = Rehearsal::new();
    assert_eq!(h.authority.sync_once().await.error, None);
    h.ok("m1", &["register", "--agent", "a1"]).await;
    h.ok("m1", &["resource-acquire", "--agent", "a1", "--resource", "demo:main"])
        .await;
    assert_eq!(h.authority.sync_once().await.error, None);
    let records = hub_state(&*h.handle.live());
    assert_eq!(records.locks.len(), 1);

    // The marker is there but the folder that holds the locks is not: the pass fails, the lock stays held.
    let resources = h.root.join("resources");
    let aside = h.away.with_extension("resources");
    std::fs::rename(&resources, &aside).unwrap();
    let pass = h.authority.sync_once().await;
    assert!(pass.error.is_some() && pass.share_down, "{pass:?}");
    assert_eq!(
        hub_state(&*h.handle.live()).locks,
        records.locks,
        "nothing was released"
    );
    let held = h
        .verb("m1", &["resource-acquire", "--agent", "a1", "--resource", "demo:main"])
        .await;
    assert_eq!(held.code, 2, "still held by its holder: {held:?}");
    std::fs::rename(&aside, &resources).unwrap();
    let back = h.authority.sync_once().await;
    assert_eq!((back.error.clone(), back.imported), (None, 0), "{back:?}");
    assert_eq!(hub_state(&*h.handle.live()).locks, records.locks);

    // An unreadable share (where permissions apply to this user).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&h.root, std::fs::Permissions::from_mode(0o000)).unwrap();
        let blocked = std::fs::read_to_string(h.root.join("channel.json")).is_err();
        if blocked {
            let pass = h.authority.sync_once().await;
            assert_eq!(pass.error.as_deref(), Some("the share is unavailable"), "{pass:?}");
            h.ok("m1", &["heartbeat", "--agent", "a1"]).await;
            h.ok("m1", &["resource-release", "--agent", "a1", "--resource", "demo:main"])
                .await;
        }
        std::fs::set_permissions(&h.root, std::fs::Permissions::from_mode(0o755)).unwrap();
        if blocked {
            let back = h.authority.sync_once().await;
            assert_eq!(back.error, None, "{back:?}");
            assert!(
                !resources.join(resource_dir("demo:main")).exists(),
                "the release made while the share was unreadable is mirrored"
            );
        } else {
            eprintln!("skipped the unreadable share: this user reads through permissions");
        }
    }
}
