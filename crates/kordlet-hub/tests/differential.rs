//! The hub-v1 contract suite (`BUILD_PLAN` P9-01).
//!
//! * Golden reads of the synthetic tree in `fixtures/tree` against outputs the reference CLI produced
//!   (`fixtures/golden`), and behaviour tests of `kordlet hub` alone: always run.
//! * The differential suite runs the reference CLI and `kordlet hub` on identical temporary trees and compares exit
//!   codes, stdout, stderr and the files left behind, for every verb, plus concurrent senders and single-winner
//!   claims through both at once. It needs the reference script: `KORDLET_HUB_V1_REFERENCE=<path>`; otherwise it
//!   reports "skipped: reference not configured". The channel id the reference expects is read from the script at
//!   run time and never written into the repository. `KORDLET_HUB_DIFF_ROOT` puts the temporary trees under a
//!   directory of the caller's choosing (a scratch directory of a real share, for the orchestrator).
//!
//! The differences that are accepted are listed in `allowed_differences.toml`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kordlet_hub::cli::{HubConfig, Output, run};
use kordlet_hub::fs::layout::{Json, parse};

const FIXTURE_CHANNEL: &str = "example-hub-v1";

/// The crate's `tests/` directory, or `KORDLET_HUB_TESTS_DIR` when a cross-built suite runs on another machine.
fn tests_dir() -> PathBuf {
    std::env::var_os("KORDLET_HUB_TESTS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("tests"))
}

fn fixtures() -> PathBuf {
    tests_dir().join("fixtures")
}

fn scratch() -> tempfile::TempDir {
    match std::env::var_os("KORDLET_HUB_DIFF_ROOT") {
        Some(dir) => tempfile::tempdir_in(dir).expect("a scratch directory under KORDLET_HUB_DIFF_ROOT"),
        None => tempfile::tempdir().unwrap(),
    }
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let dest = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_tree(&e.path(), &dest);
        } else {
            std::fs::copy(e.path(), &dest).unwrap();
        }
    }
}

/// A hub tree: the fixture, or an empty one, with the five folders and the given channel id.
fn tree(dir: &Path, fixture: bool, channel: &str) -> PathBuf {
    let root = dir.join("hub");
    if fixture {
        copy_tree(&fixtures().join("tree"), &root);
    } else {
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("machines.json"),
            "{\"m1\": {\"machine\": \"m1\", \"hostname\": \"host-m1\"}}\n",
        )
        .unwrap();
        std::fs::write(root.join("AGENTS.md"), "# Example hub protocol\n").unwrap();
    }
    for d in ["registry", "tasks", "messages", "acks", "resources"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    std::fs::write(
        root.join("channel.json"),
        format!("{{\"channel_id\": \"{channel}\", \"version\": 1}}\n"),
    )
    .unwrap();
    root
}

fn config(channel: &str) -> HubConfig {
    HubConfig {
        channel_id: Some(channel.to_string()),
        ..HubConfig::default()
    }
}

fn hub(config: &HubConfig, root: &Path, args: &[&str]) -> Output {
    let argv: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    run(config, Some(&root.to_string_lossy()), Some("m1"), &argv)
}

fn json(out: &Output) -> Json {
    parse(&out.stdout).unwrap_or_else(|e| panic!("not JSON ({e}): {out:?}"))
}

/// Masks what differs between two runs: the root, ISO times, generated ids (numbered in order of appearance),
/// and heartbeat ages.
fn mask(text: &str, root: &str, ids: &mut Vec<String>) -> String {
    let text = text.replace(root, "<root>");
    let b: Vec<char> = text.chars().collect();
    let digits = |at: usize, n: usize| b.len() >= at + n && b[at..at + n].iter().all(char::is_ascii_digit);
    let hexes = |at: usize, n: usize| {
        b.len() >= at + n
            && b[at..at + n]
                .iter()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(c))
    };
    let mut out = String::new();
    let mut i = 0;
    let id = |s: String, ids: &mut Vec<String>| {
        let n = ids.iter().position(|x| *x == s).unwrap_or_else(|| {
            ids.push(s);
            ids.len() - 1
        });
        format!("<id{n}>")
    };
    while i < b.len() {
        // 20260101T100000000000Z-<32 hex>
        if digits(i, 8)
            && b.get(i + 8) == Some(&'T')
            && digits(i + 9, 12)
            && b.get(i + 21) == Some(&'Z')
            && b.get(i + 22) == Some(&'-')
            && hexes(i + 23, 32)
        {
            let found: String = b[i..i + 55].iter().collect();
            // Seeded ids (dated 2026-01-01) are the same on both sides; only generated ones are numbered.
            if found.starts_with("20260101T") {
                out.push_str(&found);
            } else {
                out.push_str(&id(found, ids));
            }
            i += 55;
            continue;
        }
        // m1-<12 hex>, a generated registration id.
        if b[i..].starts_with(&['m', '1', '-'])
            && hexes(i + 3, 12)
            && !b.get(i + 15).is_some_and(|c| c.is_ascii_hexdigit())
            && (i == 0 || !b[i - 1].is_ascii_alphanumeric())
        {
            out.push_str(&id(b[i..i + 15].iter().collect(), ids));
            i += 15;
            continue;
        }
        // 2026-01-01T00:00:00[.ffffff]+00:00
        if digits(i, 4)
            && b.get(i + 4) == Some(&'-')
            && digits(i + 5, 2)
            && b.get(i + 7) == Some(&'-')
            && digits(i + 8, 2)
            && b.get(i + 10) == Some(&'T')
            && digits(i + 11, 2)
            && b.get(i + 13) == Some(&':')
            && digits(i + 14, 2)
            && b.get(i + 16) == Some(&':')
            && digits(i + 17, 2)
        {
            let mut j = i + 19;
            if b.get(j) == Some(&'.') {
                j += 1;
                while b.get(j).is_some_and(char::is_ascii_digit) {
                    j += 1;
                }
            }
            if b[j..].starts_with(&['+', '0', '0', ':', '0', '0']) {
                out.push_str("<ts>");
                i = j + 6;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    let key = "\"heartbeat_age_seconds\": ";
    let mut masked = String::new();
    let mut rest = out.as_str();
    while let Some(at) = rest.find(key) {
        masked.push_str(&rest[..at + key.len()]);
        let tail = &rest[at + key.len()..];
        let end = tail
            .find(|c: char| !(c.is_ascii_digit() || c == '-'))
            .unwrap_or(tail.len());
        masked.push_str("\"<age>\"");
        rest = &tail[end..];
    }
    masked.push_str(rest);
    masked
}

#[test]
fn golden_reads_of_the_fixture_tree_match_the_reference() {
    let tmp = scratch();
    let root = tree(tmp.path(), true, FIXTURE_CHANNEL);
    let c = config(FIXTURE_CHANNEL);
    let t1 = "task-20260101T100000000000Z-11111111111111111111111111111111";
    let cases: &[(&str, &[&str])] = &[
        ("protocol", &["protocol"]),
        ("agents", &["agents"]),
        ("tasks", &["tasks"]),
        ("tasks-queued", &["tasks", "--status", "queued"]),
        ("task-show", &["task-show", "--task", t1]),
        ("inbox", &["inbox", "--agent", "agent-a"]),
        ("inbox-all", &["inbox", "--agent", "agent-a", "--all", "--limit", "1"]),
        ("unknown-task", &["task-show", "--task", "task-missing"]),
    ];
    let root_text = root.to_string_lossy().into_owned();
    for (name, args) in cases {
        let out = hub(&c, &root, args);
        let got = format!(
            "exit {}\n--- stdout\n{}--- stderr\n{}",
            out.code, out.stdout, out.stderr
        )
        .replace(&root_text, "<root>");
        let got = mask_age_only(&got);
        let want = std::fs::read_to_string(fixtures().join(format!("golden/{name}.out"))).unwrap();
        assert_eq!(got, want, "{name}");
    }
}

fn mask_age_only(text: &str) -> String {
    let key = "\"heartbeat_age_seconds\": ";
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find(key) {
        out.push_str(&rest[..at + key.len()]);
        let tail = &rest[at + key.len()..];
        let end = tail
            .find(|c: char| !(c.is_ascii_digit() || c == '-'))
            .unwrap_or(tail.len());
        out.push_str("\"<age>\"");
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

#[test]
fn a_task_lives_its_whole_life_through_the_verbs_and_no_temp_file_is_left() {
    let tmp = scratch();
    let root = tree(tmp.path(), false, FIXTURE_CHANNEL);
    let c = config(FIXTURE_CHANNEL);
    for a in ["a1", "b2"] {
        assert_eq!(hub(&c, &root, &["register", "--agent", a, "--tool", "codex"]).code, 0);
    }
    assert_eq!(
        hub(&c, &root, &["register", "--agent", "a1"]).code,
        2,
        "a duplicate id is refused"
    );
    let created = json(&hub(
        &c,
        &root,
        &[
            "task-create",
            "--agent",
            "a1",
            "--title",
            "T",
            "--project",
            "p",
            "--authorization",
            "owner said so",
        ],
    ));
    let task = created["id"].as_str().unwrap().to_string();
    assert!(created["status"].is("queued"));
    let claim = hub(&c, &root, &["claim", "--agent", "b2", "--task", &task]);
    assert_eq!(claim.code, 0, "{claim:?}");
    assert!(json(&claim)["claim"]["agent"].is("b2"));
    assert_eq!(
        hub(&c, &root, &["claim", "--agent", "a1", "--task", &task]).stderr,
        "{\"error\": \"Task is not queued\", \"command\": \"claim\"}\n"
    );
    assert_eq!(
        hub(
            &c,
            &root,
            &["complete", "--agent", "a1", "--task", &task, "--text", "x"]
        )
        .code,
        2,
        "owner only"
    );
    let hb = json(&hub(&c, &root, &["heartbeat", "--agent", "b2"]));
    assert_eq!(hb["skipped_tasks"], Json::Arr(vec![]));
    let blocked = json(&hub(
        &c,
        &root,
        &[
            "task-update",
            "--agent",
            "b2",
            "--task",
            &task,
            "--status",
            "blocked",
            "--text",
            "Stage: test",
        ],
    ));
    assert!(blocked["status"].is("blocked") && blocked["note"].is("Stage: test"));
    let released = json(&hub(
        &c,
        &root,
        &["release", "--agent", "b2", "--task", &task, "--text", "handoff"],
    ));
    assert!(released["status"].is("queued") && matches!(released["owner"], Json::Null));
    assert!(!root.join("tasks").join(&task).join("claim").exists());
    assert_eq!(hub(&c, &root, &["claim", "--agent", "a1", "--task", &task]).code, 0);
    assert!(
        json(&hub(
            &c,
            &root,
            &["complete", "--agent", "a1", "--task", &task, "--text", "done"]
        ))["status"]
            .is("done")
    );
    let shown = json(&hub(&c, &root, &["task-show", "--task", &task]));
    let kinds: Vec<&str> = match &shown["events"] {
        Json::Arr(e) => e.iter().map(|e| e["kind"].as_str().unwrap()).collect(),
        _ => vec![],
    };
    assert_eq!(
        kinds,
        ["created", "claimed", "task-update", "release", "claimed", "complete"]
    );
    // Messages and acks.
    let sent = json(&hub(
        &c,
        &root,
        &["send", "--agent", "a1", "--to", "b2", "--text", "hi"],
    ));
    let id = sent["id"].as_str().unwrap().to_string();
    assert_eq!(
        hub(&c, &root, &["send", "--agent", "a1", "--to", "zz", "--text", "x"]).code,
        2
    );
    assert_eq!(
        json(&hub(&c, &root, &["inbox", "--agent", "b2"])),
        Json::Arr(vec![sent.clone()])
    );
    assert_eq!(
        hub(&c, &root, &["ack", "--agent", "a1", "--message", &id]).code,
        2,
        "not addressed to a1"
    );
    assert_eq!(hub(&c, &root, &["ack", "--agent", "b2", "--message", &id]).code, 0);
    assert_eq!(json(&hub(&c, &root, &["inbox", "--agent", "b2"])), Json::Arr(vec![]));
    // Resource locks: a held one names its holder and is never taken over.
    assert_eq!(
        hub(
            &c,
            &root,
            &["resource-acquire", "--agent", "a1", "--resource", "proj:co"]
        )
        .code,
        0
    );
    let held = hub(
        &c,
        &root,
        &["resource-acquire", "--agent", "b2", "--resource", "proj:co"],
    );
    assert_eq!(held.code, 2);
    let err = parse(held.stderr.trim()).unwrap();
    assert!(err["error"].as_str().unwrap().starts_with("[Errno 17] File exists: "));
    assert!(err["holder"].is("a1") && err["stale"] == Json::Bool(false));
    assert_eq!(
        hub(
            &c,
            &root,
            &["resource-release", "--agent", "b2", "--resource", "proj:co"]
        )
        .code,
        2
    );
    assert_eq!(
        hub(
            &c,
            &root,
            &["resource-release", "--agent", "a1", "--resource", "proj:co"]
        )
        .code,
        0
    );
    let mut temps = Vec::new();
    walk(&root, &mut |p| {
        if p.file_name().is_some_and(|n| n.to_string_lossy().ends_with(".tmp")) {
            temps.push(p.to_path_buf());
        }
    });
    assert!(temps.is_empty(), "{temps:?}");
}

fn walk(dir: &Path, f: &mut dyn FnMut(&Path)) {
    let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        f(&p);
        if p.is_dir() && !p.is_symlink() {
            walk(&p, f);
        }
    }
}

#[test]
fn heartbeat_cost_is_independent_of_leftover_lock_folders_on_done_tasks() {
    let tmp = scratch();
    let root = tree(tmp.path(), false, FIXTURE_CHANNEL);
    let c = config(FIXTURE_CHANNEL);
    assert_eq!(hub(&c, &root, &["register", "--agent", "a1"]).code, 0);
    for n in 0..100 {
        let t = root.join(format!("tasks/task-20260101T0000000000{n:02}Z-{}", "a".repeat(32)));
        std::fs::create_dir_all(t.join(".mutation")).unwrap();
        std::fs::create_dir_all(t.join("claim")).unwrap();
        std::fs::write(t.join("task.json"), "{\"id\": \"t\", \"assigned_to\": null}\n").unwrap();
        std::fs::write(t.join("state.json"), "{\"status\": \"done\", \"owner\": \"a1\"}\n").unwrap();
        std::fs::write(t.join("claim/owner.json"), "{\"agent\": \"a1\"}\n").unwrap();
    }
    let started = Instant::now();
    let out = hub(&c, &root, &["heartbeat", "--agent", "a1"]);
    assert_eq!(out.code, 0, "{out:?}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "took {:?}",
        started.elapsed()
    );
    assert_eq!(json(&out)["skipped_tasks"], Json::Arr(vec![]));
    assert_eq!(
        std::fs::read_dir(root.join("tasks"))
            .unwrap()
            .flatten()
            .filter(|e| e.path().join(".mutation").is_dir())
            .count(),
        100,
        "nothing was deleted"
    );
}

#[test]
fn a_stale_index_entry_is_detected_and_rebuilt_and_the_index_lives_outside_the_tree() {
    let tmp = scratch();
    let root = tree(tmp.path(), true, FIXTURE_CHANNEL);
    // Kordlet's state directory is local storage, never the share, so the index stays off the scratch tree.
    let local = tempfile::tempdir().unwrap();
    let state = local.path().join("state");
    let c = HubConfig {
        state_dir: Some(state.clone()),
        ..config(FIXTURE_CHANNEL)
    };
    let t2 = root.join("tasks/task-20260102T100000000000Z-44444444444444444444444444444444/state.json");
    let past = std::time::SystemTime::now() - Duration::from_secs(600);
    std::fs::File::options()
        .write(true)
        .open(&t2)
        .unwrap()
        .set_modified(past)
        .unwrap();
    // On a CIFS share a file's change time moves once after it was written (the server's replaces the client's
    // cached one), so the first read cannot be kept; the second one is.
    let _ = hub(&c, &root, &["tasks", "--status", "queued"]);
    let before = json(&hub(&c, &root, &["tasks", "--status", "queued"]));
    assert!(matches!(&before, Json::Arr(a) if a.len() == 1));
    assert_eq!(
        std::fs::read_dir(&state).unwrap().count(),
        1,
        "the index is in the state directory"
    );
    // Changed behind the index.
    std::fs::write(&t2, "{\n  \"status\": \"blocked\",\n  \"owner\": \"agent-b\",\n  \"updated_at\": \"2026-01-02T11:00:00+00:00\"\n}\n").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&t2)
        .unwrap()
        .set_modified(past + Duration::from_secs(60))
        .unwrap();
    assert_eq!(
        json(&hub(&c, &root, &["tasks", "--status", "queued"])),
        Json::Arr(vec![])
    );
    assert!(matches!(json(&hub(&c, &root, &["tasks", "--status", "blocked"])), Json::Arr(a) if a.len() == 1));
    let mut stray = false;
    walk(&root, &mut |p| stray |= p.to_string_lossy().contains("hub-index"));
    assert!(!stray, "nothing of the index is in the hub tree");
}

#[test]
fn a_release_interrupted_after_its_state_write_leaves_a_claimable_task() {
    let tmp = scratch();
    let root = tree(tmp.path(), true, FIXTURE_CHANNEL);
    let c = config(FIXTURE_CHANNEL);
    let t2 = "task-20260102T100000000000Z-44444444444444444444444444444444";
    // What a crash between the state write and the claim removal leaves: queued, no owner, a claim folder.
    let dir = root.join("tasks").join(t2);
    std::fs::create_dir_all(dir.join("claim")).unwrap();
    std::fs::write(dir.join("claim/owner.json"), "{\"agent\": \"agent-b\"}\n").unwrap();
    let out = hub(&c, &root, &["claim", "--agent", "agent-a", "--task", t2]);
    assert_eq!(out.code, 0, "{out:?}");
    assert!(json(&out)["claim"]["agent"].is("agent-a"));
    let aside: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".claim-interrupted-"))
        .collect();
    assert_eq!(aside.len(), 1, "the leftover is kept for inspection");
    assert!(aside[0].path().join("owner.json").is_file());
    // An active task's claim is never set aside.
    let t1 = "task-20260101T100000000000Z-11111111111111111111111111111111";
    let claim_t1 = root.join("tasks").join(t1).join("claim/owner.json");
    let before = std::fs::read(&claim_t1).unwrap();
    assert_eq!(hub(&c, &root, &["claim", "--agent", "agent-b", "--task", t1]).code, 2);
    assert_eq!(
        std::fs::read(&claim_t1).unwrap(),
        before,
        "an active claim is untouched"
    );
    // A leftover that names a present session, or a state that still names an owner: never set aside.
    assert_eq!(hub(&c, &root, &["register", "--agent", "c3"]).code, 0);
    let make = |name: &str, owner: &str, holder: &str| {
        let d = root.join("tasks").join(name);
        std::fs::create_dir_all(d.join("claim")).unwrap();
        std::fs::write(
            d.join("task.json"),
            format!("{{\"id\": \"{name}\", \"assigned_to\": null}}\n"),
        )
        .unwrap();
        std::fs::write(
            d.join("state.json"),
            format!("{{\"status\": \"queued\", \"owner\": {owner}}}\n"),
        )
        .unwrap();
        std::fs::write(d.join("claim/owner.json"), format!("{{\"agent\": \"{holder}\"}}\n")).unwrap();
        d
    };
    for (name, owner, holder) in [("task-present", "null", "c3"), ("task-owned", "\"agent-b\"", "agent-b")] {
        let d = make(name, owner, holder);
        let out = hub(&c, &root, &["claim", "--agent", "agent-a", "--task", name]);
        assert_eq!(out.code, 2, "{name}: {out:?}");
        assert!(out.stderr.contains("File exists"), "{name}");
        assert!(d.join("claim/owner.json").is_file(), "{name}: left in place");
        assert_eq!(
            std::fs::read_dir(&d)
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with(".claim"))
                .count(),
            0
        );
    }
}

/// `n` concurrent calls; their outputs.
fn concurrently(calls: Vec<Box<dyn FnOnce() -> Output + Send>>) -> Vec<Output> {
    let barrier = Arc::new(std::sync::Barrier::new(calls.len()));
    let handles: Vec<_> = calls
        .into_iter()
        .map(|f| {
            let b = barrier.clone();
            std::thread::spawn(move || {
                b.wait();
                f()
            })
        })
        .collect();
    handles.into_iter().map(|h| h.join().unwrap()).collect()
}

fn index_ids(root: &Path) -> Vec<String> {
    let index = parse(&std::fs::read_to_string(root.join("messages/_published.index")).unwrap()).unwrap();
    match &index["ids"] {
        Json::Arr(a) => a.iter().map(|i| i.as_str().unwrap().to_string()).collect(),
        _ => vec![],
    }
}

fn message_files(root: &Path) -> usize {
    std::fs::read_dir(root.join("messages"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".json"))
        .count()
}

/// The reference CLI, when configured: its path and the channel id it expects.
fn reference() -> Option<(PathBuf, String)> {
    let path = PathBuf::from(std::env::var_os("KORDLET_HUB_V1_REFERENCE")?);
    let text = std::fs::read_to_string(&path).expect("the reference script is readable");
    let marker = "get(\"channel_id\") != \"";
    let at = text.find(marker).expect("the reference names its channel id") + marker.len();
    let end = text[at..].find('"').expect("a closing quote") + at;
    Some((path, text[at..end].to_string()))
}

fn py(reference: &Path, root: &Path, args: &[&str]) -> Output {
    let out = Command::new("python3")
        .arg("-I")
        .arg(reference)
        .args(["--root", &root.to_string_lossy(), "--machine", "m1"])
        .args(args)
        .output()
        .expect("python3 runs");
    Output {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

#[test]
fn concurrent_senders_are_all_kept_and_one_of_four_claimers_wins() {
    let tmp = scratch();
    let reference = reference();
    let channel = reference.as_ref().map_or(FIXTURE_CHANNEL.to_string(), |r| r.1.clone());
    let root = tree(tmp.path(), false, &channel);
    let c = config(&channel);
    for a in ["a1", "a2", "a3", "a4"] {
        assert_eq!(hub(&c, &root, &["register", "--agent", a]).code, 0);
    }
    // 24 senders: through both CLIs at once when the reference is configured, through `kordlet hub` otherwise.
    let mut calls: Vec<Box<dyn FnOnce() -> Output + Send>> = Vec::new();
    for n in 0..24 {
        let (c, root, reference) = (c.clone(), root.clone(), reference.clone());
        calls.push(Box::new(move || {
            let text = format!("message {n}");
            let args = ["send", "--agent", "a1", "--to", "all", "--text", text.as_str()];
            match reference {
                Some((r, _)) if n % 2 == 1 => py(&r, &root, &args),
                _ => hub(&c, &root, &args),
            }
        }));
    }
    let outs = concurrently(calls);
    assert!(outs.iter().all(|o| o.code == 0), "{outs:?}");
    assert_eq!(message_files(&root), 24, "every message is kept");
    let mut ids = index_ids(&root);
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 24, "and named by the publication hint");
    let task = json(&hub(
        &c,
        &root,
        &[
            "task-create",
            "--agent",
            "a1",
            "--title",
            "T",
            "--project",
            "p",
            "--authorization",
            "ok",
        ],
    ))["id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut calls: Vec<Box<dyn FnOnce() -> Output + Send>> = Vec::new();
    for (n, a) in ["a1", "a2", "a3", "a4"].into_iter().enumerate() {
        let (c, root, reference, task) = (c.clone(), root.clone(), reference.clone(), task.clone());
        calls.push(Box::new(move || {
            let args = ["claim", "--agent", a, "--task", task.as_str()];
            match reference {
                Some((r, _)) if n % 2 == 1 => py(&r, &root, &args),
                _ => hub(&c, &root, &args),
            }
        }));
    }
    let outs = concurrently(calls);
    let winners: Vec<&Output> = outs.iter().filter(|o| o.code == 0).collect();
    assert_eq!(winners.len(), 1, "{outs:?}");
    let owner = json(winners[0])["owner"].as_str().unwrap().to_string();
    let state = parse(&std::fs::read_to_string(root.join("tasks").join(&task).join("state.json")).unwrap()).unwrap();
    assert!(state["owner"].is(&owner));
    assert!(outs.iter().filter(|o| o.code != 0).all(|o| o.code == 2));
}

/// The accepted differences.
struct Allowed {
    fields: Vec<(String, String)>,
    /// (verb, field): kordlet's list must be part of the reference's; then both are removed.
    subsets: Vec<(String, String)>,
    usage: bool,
    tree: Vec<String>,
}

fn allowed() -> Allowed {
    let text = std::fs::read_to_string(tests_dir().join("allowed_differences.toml")).unwrap();
    let doc: toml::Table = text.parse().unwrap();
    let mut a = Allowed {
        fields: vec![],
        subsets: vec![],
        usage: false,
        tree: vec![],
    };
    for d in doc["difference"].as_array().unwrap() {
        let verb = d["verb"].as_str().unwrap().to_string();
        assert!(
            d.get("reason").and_then(|r| r.as_str()).is_some_and(|r| !r.is_empty()),
            "every difference says why"
        );
        match d["kind"].as_str().unwrap() {
            "field" => a.fields.push((verb, d["field"].as_str().unwrap().to_string())),
            "subset" => a.subsets.push((verb, d["field"].as_str().unwrap().to_string())),
            "usage" => a.usage = true,
            "tree" => a.tree.push(d["path"].as_str().unwrap().to_string()),
            other => panic!("unknown kind {other}"),
        }
    }
    a
}

/// One side's output with the allowed fields removed and everything run-specific masked.
fn comparable(out: &Output, verb: &str, allowed: &Allowed, root: &Path, ids: &mut Vec<String>) -> Comparable {
    let listed = |list: &[(String, String)], k: &str| list.iter().any(|(v, f)| (v == verb || v == "*") && f == k);
    let r = root.to_string_lossy().into_owned();
    let mut subset = Vec::new();
    if let Ok(Json::Obj(o)) = parse(&out.stdout) {
        for (k, v) in &o.0 {
            if let (true, Json::Arr(items)) = (listed(&allowed.subsets, k), v) {
                subset.extend(items.iter().map(|i| mask(&i.compact_ascii(), &r, ids)));
            }
        }
    }
    let strip = |doc: Json| -> Json {
        let Json::Obj(mut o) = doc else { return doc };
        o.0.retain(|(k, _)| !listed(&allowed.fields, k) && !listed(&allowed.subsets, k));
        Json::Obj(o)
    };
    let stdout = match parse(&out.stdout) {
        Ok(doc) if !out.stdout.is_empty() => format!("{}\n", strip(doc).pretty()),
        _ => out.stdout.clone(),
    };
    let mut stderr: String = out
        .stderr
        .lines()
        .map(|l| match parse(l) {
            Ok(doc @ Json::Obj(_)) => format!("{}\n", strip(doc).compact_ascii()),
            _ => format!("{l}\n"),
        })
        .collect();
    if allowed.usage && out.code == 2 && out.stderr.starts_with("usage:") {
        stderr = out
            .stderr
            .rsplit_once("error: ")
            .map_or(String::new(), |(_, e)| e.to_string());
    }
    let stderr = unquote_choices(&stderr);
    Comparable {
        out: (out.code, mask(&stdout, &r, ids), mask(&stderr, &r, ids)),
        subset,
    }
}

/// Argparse's "invalid choice" wording depends on the Python version (3.14 lists the choices bare, other versions
/// quote them), so the choice list is compared without its quotes.
fn unquote_choices(text: &str) -> String {
    text.lines()
        .map(|l| match l.split_once("(choose from ") {
            Some((head, list)) if l.contains("invalid choice: ") => {
                format!("{head}(choose from {})\n", list.replace('\'', ""))
            }
            _ => format!("{l}\n"),
        })
        .collect()
}

/// One side's output as compared, and the items of its subset-allowed lists.
#[derive(Debug)]
struct Comparable {
    out: (i32, String, String),
    subset: Vec<String>,
}

fn files(root: &Path, allowed: &Allowed, ids: &mut Vec<String>) -> Vec<(String, String)> {
    let r = root.to_string_lossy().into_owned();
    let mut out = Vec::new();
    walk(root, &mut |p| {
        let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
        if allowed.tree.iter().any(|t| rel.contains(t.as_str())) {
            return;
        }
        let content = if p.is_dir() {
            "<dir>".to_string()
        } else {
            String::from_utf8_lossy(&std::fs::read(p).unwrap()).into_owned()
        };
        out.push((mask(&rel, &r, ids), mask(&content, &r, ids)));
    });
    out
}

#[test]
fn every_verb_answers_and_writes_what_the_reference_does() {
    let Some((reference, channel)) = reference() else {
        eprintln!("skipped: reference not configured (KORDLET_HUB_V1_REFERENCE)");
        return;
    };
    let allowed = allowed();
    let tmp = scratch();
    let py_root = tree(&tmp.path().join("py"), false, &channel);
    let rs_root = tree(&tmp.path().join("rs"), false, &channel);
    // Unreadable and odd records, the same on both sides.
    for root in [&py_root, &rs_root] {
        std::fs::write(root.join("registry/zero.json"), "").unwrap();
        std::fs::write(
            root.join("registry/mismatch.json"),
            "{\"id\": \"other\", \"machine\": \"m1\"}",
        )
        .unwrap();
        std::fs::write(root.join("registry/naive.json"), "{\"id\": \"naive\", \"machine\": \"m1\", \"heartbeat_at\": \"2026-01-01T00:00:00\", \"status\": \"active\"}").unwrap();
        std::fs::create_dir_all(root.join("registry/dir.json")).unwrap();
        let bad = format!("20260101T000000000000Z-{}", "a".repeat(32));
        std::fs::write(root.join(format!("messages/{bad}.json")), "{\"id\": \"x\"}").unwrap();
        let done = root.join(format!("tasks/task-20260101T000000000000Z-{}", "d".repeat(32)));
        std::fs::create_dir_all(done.join("events")).unwrap();
        std::fs::create_dir_all(done.join(".mutation")).unwrap();
        std::fs::write(
            done.join("task.json"),
            "{\n  \"id\": \"old\",\n  \"title\": \"old\",\n  \"assigned_to\": null\n}\n",
        )
        .unwrap();
        std::fs::write(
            done.join("state.json"),
            "{\n  \"status\": \"done\",\n  \"owner\": \"q\"\n}\n",
        )
        .unwrap();
    }
    // Kordlet's side reads through its index, so the index paths are compared with the reference too.
    let c = HubConfig {
        state_dir: Some(tmp.path().join("state")),
        ..config(&channel)
    };
    type Step = (&'static [&'static str], Option<(&'static str, &'static str)>);
    let steps: &[Step] = &[
        (&["protocol"], None),
        (
            &[
                "register",
                "--agent",
                "a1",
                "--tool",
                "codex",
                "--project",
                "/p",
                "--capability",
                "x",
                "--capability",
                "y",
            ],
            None,
        ),
        (&["register", "--agent", "a1"], None),
        (&["register", "--agent", "b2", "--tool", "claude"], None),
        (&["register"], Some(("gen", "id"))),
        (&["register", "--agent", "bad id"], None),
        (&["agents"], None),
        (&["heartbeat", "--agent", "a1", "--status", "idle"], None),
        (&["heartbeat", "--agent", "zz"], None),
        (
            &[
                "send",
                "--agent",
                "a1",
                "--to",
                "b2",
                "--topic",
                "t",
                "--text",
                "hello é 😀",
            ],
            Some(("m1", "id")),
        ),
        (&["send", "--agent", "b2", "--to", "all", "--text", "to everyone"], None),
        (&["send", "--agent", "a1", "--to", "nobody", "--text", "x"], None),
        (&["inbox", "--agent", "b2"], None),
        (&["inbox", "--agent", "a1", "--limit", "0"], None),
        (&["ack", "--agent", "b2", "--message", "{m1}"], None),
        (&["ack", "--agent", "a1", "--message", "{m1}"], None),
        (&["inbox", "--agent", "b2", "--all", "--limit", "-1"], None),
        (
            &[
                "task-create",
                "--agent",
                "a1",
                "--title",
                "T",
                "--description",
                "D",
                "--project",
                "p",
                "--capability",
                "c",
                "--authorization",
                "owner said",
            ],
            Some(("t1", "id")),
        ),
        (
            &[
                "task-create",
                "--agent",
                "a1",
                "--title",
                "U",
                "--project",
                "p",
                "--assign",
                "b2",
                "--authorization",
                "ok",
            ],
            Some(("t2", "id")),
        ),
        (&["tasks"], None),
        (&["tasks", "--status", "queued"], None),
        (&["task-show", "--task", "{t1}"], None),
        (&["task-show", "--task", "nope"], None),
        (&["claim", "--agent", "a1", "--task", "{t2}"], None),
        (&["claim", "--agent", "b2", "--task", "{t1}"], None),
        (&["heartbeat", "--agent", "b2"], None),
        // A busy lock on a task b2 owns: both report it.
        (&["!plant", "{t1}"], None),
        (&["heartbeat", "--agent", "b2"], None),
        (&["!unplant", "{t1}"], None),
        (&["task-update", "--agent", "a1", "--task", "{t1}", "--text", "x"], None),
        (
            &[
                "task-update",
                "--agent",
                "b2",
                "--task",
                "{t1}",
                "--status",
                "blocked",
                "--text",
                "Stage: test\nwaiting",
            ],
            None,
        ),
        (
            &["release", "--agent", "b2", "--task", "{t1}", "--text", "handoff"],
            None,
        ),
        (&["claim", "--agent", "a1", "--task", "{t1}"], None),
        (
            &["complete", "--agent", "a1", "--task", "{t1}", "--text", "done!"],
            None,
        ),
        (
            &["complete", "--agent", "a1", "--task", "{t1}", "--text", "again"],
            None,
        ),
        (&["task-show", "--task", "{t1}"], None),
        (
            &[
                "resource-acquire",
                "--agent",
                "a1",
                "--resource",
                "café:été",
                "--task",
                "{t1}",
            ],
            None,
        ),
        (&["resource-acquire", "--agent", "b2", "--resource", "café:été"], None),
        (&["resource-release", "--agent", "b2", "--resource", "café:été"], None),
        (&["resource-release", "--agent", "a1", "--resource", "café:été"], None),
        (&["heartbeat", "--agent", "a1", "--status", "offline"], None),
        (&["agents"], None),
        (&["send", "--agent", "a1"], None),
        (&["nope"], None),
        (&["task-update", "--agent", "a1", "--t", "x"], None),
    ];
    let mut vars: [std::collections::BTreeMap<String, String>; 2] = Default::default();
    let mut ids: [Vec<String>; 2] = Default::default();
    let mut differences = Vec::new();
    for (args, capture) in steps {
        let mut seen = Vec::new();
        for side in 0..2 {
            let filled: Vec<String> = args
                .iter()
                .map(|a| match a.strip_prefix('{').and_then(|a| a.strip_suffix('}')) {
                    Some(var) => vars[side].get(var).cloned().unwrap_or_default(),
                    None => a.to_string(),
                })
                .collect();
            let argv: Vec<&str> = filled.iter().map(String::as_str).collect();
            let side_root = if side == 0 { &py_root } else { &rs_root };
            if let ["!plant" | "!unplant", task] = argv.as_slice() {
                let lock = side_root.join("tasks").join(task).join(".mutation");
                if argv[0] == "!plant" {
                    std::fs::create_dir(&lock).unwrap();
                } else {
                    std::fs::remove_dir(&lock).unwrap();
                }
                continue;
            }
            let (out, root) = if side == 0 {
                (py(&reference, &py_root, &argv), &py_root)
            } else {
                (hub(&c, &rs_root, &argv), &rs_root)
            };
            if let (Some((name, field)), Ok(doc)) = (capture, parse(&out.stdout))
                && let Some(v) = doc[field].as_str()
            {
                vars[side].insert(name.to_string(), v.to_string());
            }
            seen.push(comparable(&out, args[0], &allowed, root, &mut ids[side]));
        }
        if let [py_seen, rs_seen] = seen.as_slice() {
            if py_seen.out != rs_seen.out {
                differences.push(format!(
                    "{args:?}\nreference: {:?}\nkordlet:   {:?}",
                    py_seen.out, rs_seen.out
                ));
            }
            if let Some(extra) = rs_seen.subset.iter().find(|i| !py_seen.subset.contains(i)) {
                differences.push(format!("{args:?}\nkordlet lists {extra} that the reference does not"));
            }
        }
    }
    let py_files = files(&py_root, &allowed, &mut ids[0]);
    let rs_files = files(&rs_root, &allowed, &mut ids[1]);
    if py_files != rs_files {
        for (a, b) in py_files.iter().zip(&rs_files).filter(|(a, b)| a != b).take(5) {
            differences.push(format!("file\nreference: {a:?}\nkordlet:   {b:?}"));
        }
        if py_files.len() != rs_files.len() {
            differences.push(format!(
                "{} files in the reference tree, {} in kordlet's",
                py_files.len(),
                rs_files.len()
            ));
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n\n"));
}
