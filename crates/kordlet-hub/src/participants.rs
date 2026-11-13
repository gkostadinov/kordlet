//! The read-only indexer of a hub-v1 tree for mission control (`BUILD_PLAN` P9-02, stage H0).
//!
//! [`scan`] reads a tree and writes nothing to it: no registration is refreshed, no lock directory is created, no
//! file is touched (the reads go through the advisory index, which lives in Kordlet's own state directory). It
//! derives:
//!
//! * participants from the registrations, with the free-text tool name normalised and presence by the 600 s rule
//!   (a heartbeat under ten minutes old and a status other than `offline`), never by editing a registration;
//! * tasks with their `Stage:` line and whether Kordlet created or owns them (excluded from intake, as in v1, so a
//!   task never loops back);
//! * locks with holder and age: resource locks, the claims of live tasks and every `.mutation` folder;
//! * the most recent messages;
//! * the owner's one report item: stale locks, leftover lock folders and old registrations, with ages. Nothing is
//!   released or removed.
//!
//! [`Indexer`] runs passes and, while the share does not answer, backs off exponentially to at most 15 minutes
//! instead of failing every pass; the next pass catches up.

use std::path::Path;

use kordlet_types::api::hub::{HubLock, HubMessage, HubSnapshot, HubTask, OldRegistration, Participant, StaleReport};

use crate::fs::index::Index;
use crate::fs::layout::{HubError, Json, age_seconds, glob_json, identifier_json, py_round, read_json, stem};

/// Presence: a heartbeat younger than this and a status other than `offline`.
pub const PRESENT_S: f64 = 600.0;
/// A lock older than this is stale.
pub const STALE_LOCK_S: i64 = 24 * 3600;
/// A `.mutation` folder older than this is a leftover (a live one is held for milliseconds).
pub const LEFTOVER_MUTATION_S: i64 = 3600;
/// A registration not heard from for this long is old.
pub const OLD_REGISTRATION_S: i64 = 30 * 86_400;
/// The messages a snapshot keeps (the most recent).
pub const MESSAGES_KEPT: usize = 500;
/// The first wait after a failed pass, doubling to [`BACKOFF_MAX_US`].
pub const BACKOFF_BASE_US: i64 = 30_000_000;
/// The longest wait between passes while the share does not answer.
pub const BACKOFF_MAX_US: i64 = 15 * 60 * 1_000_000;

/// The tool family of a free-text tool name.
pub fn normalise_tool(raw: &str) -> &'static str {
    let t = raw.trim().to_lowercase();
    if t.starts_with("swarmhub") || t.starts_with("kordlet") {
        "kordlet"
    } else if t.contains("codex") {
        "codex"
    } else if t.contains("claude") {
        "claude"
    } else if t.contains("gemini") {
        "gemini"
    } else {
        "other"
    }
}

/// Whether a task came from Kordlet (v1's intake rule): created or owned by a Kordlet session, in a Kordlet project,
/// or marked with a Kordlet origin.
pub fn kordlet_origin(task: &Json, tool_of: &dyn Fn(&str) -> String) -> bool {
    let kordlet = |s: &str| {
        let s = s.to_lowercase();
        s.starts_with("swarmhub") || s.starts_with("kordlet")
    };
    let creator = task["created_by"].as_str().unwrap_or_default();
    let owner = task["owner"].as_str().filter(|o| !o.is_empty()).unwrap_or(creator);
    let source = match &task["origin"] {
        Json::Obj(o) => o.get("source").and_then(Json::as_str).unwrap_or_default().to_string(),
        Json::Str(s) => s.clone(),
        _ => String::new(),
    };
    let project = task["project"].as_str().unwrap_or_default().to_lowercase();
    kordlet(&tool_of(creator))
        || creator.starts_with("kordlet-")
        || kordlet(&tool_of(owner))
        || owner.starts_with("kordlet-")
        || project == "swarmhub"
        || project == "kordlet"
        || source == "swarmhub"
        || source == "kordlet"
}

/// The stage named by the first line of a note (`Stage: plan|implement|test|review`).
pub fn stage(note: &str) -> Option<String> {
    let first = note.lines().next()?;
    let s = first.strip_prefix("Stage: ")?;
    matches!(s, "plan" | "implement" | "test" | "review").then(|| s.to_string())
}

fn text(v: &Json) -> String {
    v.as_str().unwrap_or_default().to_string()
}

fn opt_text(v: &Json) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

fn age_of(v: &Json, now: i64) -> Option<i64> {
    age_seconds(v, now).ok().map(py_round)
}

fn dir_age(path: &Path, now: i64) -> Option<i64> {
    let t = std::fs::metadata(path).ok()?.modified().ok()?;
    let us = i64::try_from(t.duration_since(std::time::UNIX_EPOCH).ok()?.as_micros()).ok()?;
    Some((now - us) / 1_000_000)
}

/// Checks the channel gate without writing anything.
fn gate(root: &Path, channel_id: &str) -> Result<(), HubError> {
    let marker = root.join("channel.json");
    let ok = marker.is_file() && read_json(&marker)?["channel_id"].is(channel_id);
    if ok {
        Ok(())
    } else {
        Err(HubError::value(crate::backend::NOT_THE_CHANNEL))
    }
}

/// One read-only pass over the tree at `root`.
pub fn scan(root: &Path, channel_id: &str, index: &mut Index, now: i64) -> Result<HubSnapshot, HubError> {
    gate(root, channel_id)?;
    let mut snap = HubSnapshot {
        scanned_at_us: now,
        ..HubSnapshot::default()
    };
    let mut report = StaleReport::default();
    // Participants.
    for p in glob_json(&root.join("registry")) {
        let Ok(item) = index.read(&p) else {
            snap.unreadable += 1;
            continue;
        };
        if !matches!(item, Json::Obj(_)) || !item["id"].is(&stem(&p)) || identifier_json(&item["machine"]).is_err() {
            snap.unreadable += 1;
            continue;
        }
        let age = age_seconds(&item["heartbeat_at"], now).ok();
        let status = text(&item["status"]);
        let present = age.is_some_and(|a| a < PRESENT_S) && status != "offline";
        let age_s = age.map(py_round);
        if let Some(a) = age_s
            && a > OLD_REGISTRATION_S
        {
            report.old_registrations.push(OldRegistration {
                id: text(&item["id"]),
                status: status.clone(),
                age_s: a,
            });
        }
        let raw = text(&item["tool"]);
        snap.agents.push(Participant {
            id: text(&item["id"]),
            machine: text(&item["machine"]),
            tool: normalise_tool(&raw).to_string(),
            tool_raw: raw,
            project: text(&item["project"]),
            thread: text(&item["thread"]),
            status,
            heartbeat_at: opt_text(&item["heartbeat_at"]),
            heartbeat_age_s: age_s,
            present,
            account: opt_text(&item["account"]),
        });
    }
    let tools: std::collections::BTreeMap<String, String> =
        snap.agents.iter().map(|a| (a.id.clone(), a.tool_raw.clone())).collect();
    let present: std::collections::BTreeSet<String> =
        snap.agents.iter().filter(|a| a.present).map(|a| a.id.clone()).collect();
    let tool_of = |id: &str| tools.get(id).cloned().unwrap_or_default();
    // Tasks, claims and task locks.
    let mut dirs: Vec<_> = std::fs::read_dir(root.join("tasks"))
        .map_err(|e| HubError::io(&e, &root.join("tasks")))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir() && p.join("task.json").is_file())
        .collect();
    dirs.sort();
    for dir in dirs {
        let id = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let (Ok(def), Ok(state)) = (index.read(&dir.join("task.json")), index.read(&dir.join("state.json"))) else {
            snap.unreadable += 1;
            continue;
        };
        let mut merged = def.clone();
        if let (Some(m), Json::Obj(st)) = (merged.as_obj_mut(), &state) {
            m.update(st);
        }
        let status = text(&merged["status"]);
        let terminal = matches!(status.as_str(), "done" | "cancelled" | "completed");
        snap.tasks.push(HubTask {
            id: id.clone(),
            title: text(&merged["title"]),
            project: text(&merged["project"]),
            status: status.clone(),
            owner: opt_text(&merged["owner"]),
            created_by: opt_text(&merged["created_by"]),
            assigned_to: opt_text(&merged["assigned_to"]),
            stage: stage(merged["note"].as_str().unwrap_or_default()),
            kordlet_origin: kordlet_origin(&merged, &tool_of),
            updated_at: opt_text(&merged["updated_at"]).or_else(|| opt_text(&merged["created_at"])),
        });
        if !terminal && let Ok(claim) = index.read(&dir.join("claim/owner.json")) {
            let holder = opt_text(&claim["agent"]);
            let age = age_of(&claim["heartbeat_at"], now).or_else(|| age_of(&claim["claimed_at"], now));
            let stale = holder.as_ref().is_none_or(|h| !present.contains(h)) && age.is_some_and(|a| a > STALE_LOCK_S);
            let lock = HubLock {
                kind: "claim".into(),
                name: id.clone(),
                holder,
                since: opt_text(&claim["claimed_at"]),
                age_s: age,
                stale,
            };
            if stale {
                report.stale_locks.push(lock.clone());
            }
            snap.locks.push(lock);
        }
        let mutation = dir.join(".mutation");
        if mutation.is_dir() {
            let age = dir_age(&mutation, now);
            let leftover = terminal || age.is_some_and(|a| a > LEFTOVER_MUTATION_S);
            let lock = HubLock {
                kind: "mutation".into(),
                name: id.clone(),
                holder: None,
                since: None,
                age_s: age,
                stale: leftover,
            };
            if leftover {
                report.leftover_mutations.push(lock.clone());
            }
            snap.locks.push(lock);
        }
    }
    // Resource locks.
    let mut resources: Vec<_> = std::fs::read_dir(root.join("resources"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    resources.sort();
    for dir in resources {
        let owner = index.read(&dir.join("owner.json")).ok();
        let holder = owner.as_ref().and_then(|o| opt_text(&o["agent"]));
        let age = owner
            .as_ref()
            .and_then(|o| age_of(&o["at"], now))
            .or_else(|| dir_age(&dir, now));
        let absent = holder.as_ref().is_none_or(|h| !present.contains(h));
        let stale = age.is_some_and(|a| a > STALE_LOCK_S) || (absent && holder.is_some());
        let lock = HubLock {
            kind: "resource".into(),
            name: owner
                .as_ref()
                .and_then(|o| opt_text(&o["resource"]))
                .unwrap_or_else(|| {
                    dir.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                }),
            holder,
            since: owner.as_ref().and_then(|o| opt_text(&o["at"])),
            age_s: age,
            stale,
        };
        if stale {
            report.stale_locks.push(lock.clone());
        }
        snap.locks.push(lock);
    }
    // The most recent messages (ids sort by time).
    let files = glob_json(&root.join("messages"));
    for p in files.iter().skip(files.len().saturating_sub(MESSAGES_KEPT)) {
        let Ok(m) = index.read(p) else {
            snap.unreadable += 1;
            continue;
        };
        if !m["id"].is(&stem(p)) {
            snap.unreadable += 1;
            continue;
        }
        snap.messages.push(HubMessage {
            id: text(&m["id"]),
            at: opt_text(&m["at"]),
            sender: text(&m["sender"]),
            recipient: text(&m["recipient"]),
            topic: text(&m["topic"]),
            task: opt_text(&m["task"]),
            text: m["text"].as_str().map(|t| t.chars().take(4000).collect()),
        });
    }
    snap.report = report;
    index.save();
    Ok(snap)
}

/// What one indexer tick did.
#[derive(Debug, Clone, PartialEq)]
pub enum Tick {
    /// Not due yet.
    Waiting { until_us: i64 },
    /// A pass completed.
    Indexed(Box<HubSnapshot>),
    /// The share did not answer: the next try is at `retry_at_us`.
    Unavailable {
        error: String,
        failures: u32,
        retry_at_us: i64,
    },
}

/// The indexer of one tree: passes, and backoff while the share does not answer.
#[derive(Debug, Default)]
pub struct Indexer {
    pub failures: u32,
    pub next_at_us: i64,
    /// Passes attempted.
    pub attempts: u64,
}

impl Indexer {
    /// The wait after `failures` consecutive failed passes.
    pub fn backoff(failures: u32) -> i64 {
        let doubled = BACKOFF_BASE_US.saturating_mul(1i64 << failures.saturating_sub(1).min(20));
        doubled.min(BACKOFF_MAX_US)
    }

    /// Whether a pass is due.
    pub fn due(&self, now: i64) -> bool {
        now >= self.next_at_us
    }

    /// Records the outcome of a pass started at `now`.
    pub fn record(&mut self, now: i64, outcome: Result<HubSnapshot, HubError>) -> Tick {
        self.attempts += 1;
        match outcome {
            Ok(snap) => {
                self.failures = 0;
                self.next_at_us = now;
                Tick::Indexed(Box::new(snap))
            }
            Err(e) => {
                self.failures += 1;
                self.next_at_us = now + Self::backoff(self.failures);
                Tick::Unavailable {
                    error: e.to_string(),
                    failures: self.failures,
                    retry_at_us: self.next_at_us,
                }
            }
        }
    }

    /// Runs a pass when one is due; `pass` is the scan (the real one, or a fake share in tests).
    pub fn tick(&mut self, now: i64, pass: &mut dyn FnMut() -> Result<HubSnapshot, HubError>) -> Tick {
        if !self.due(now) {
            return Tick::Waiting {
                until_us: self.next_at_us,
            };
        }
        let outcome = pass();
        self.record(now, outcome)
    }
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::layout::now_us;

    fn fixture(dir: &Path) -> std::path::PathBuf {
        let root = dir.join("hub");
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tree");
        copy(&src, &root);
        for d in ["registry", "tasks", "messages", "acks", "resources"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        root
    }

    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for e in std::fs::read_dir(from).unwrap().flatten() {
            let dest = to.join(e.file_name());
            if e.file_type().unwrap().is_dir() {
                copy(&e.path(), &dest);
            } else {
                std::fs::copy(e.path(), &dest).unwrap();
            }
        }
    }

    fn listing(root: &Path) -> Vec<(String, u64, std::time::SystemTime)> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                let m = e.metadata().unwrap();
                out.push((e.path().to_string_lossy().into_owned(), m.len(), m.modified().unwrap()));
                if m.is_dir() {
                    stack.push(e.path());
                }
            }
        }
        out.sort();
        out
    }

    #[test]
    fn a_pass_derives_participants_tasks_locks_and_the_report_and_writes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fixture(tmp.path());
        // A leftover lock folder on a done task, a stale resource lock, a Kordlet-created task.
        let t1 = root.join("tasks/task-20260101T100000000000Z-11111111111111111111111111111111");
        std::fs::write(
            t1.join("state.json"),
            "{\"status\": \"done\", \"owner\": \"agent-a\"}\n",
        )
        .unwrap();
        std::fs::create_dir(t1.join(".mutation")).unwrap();
        let res = root
            .join("resources")
            .join(crate::fs::layout::resource_dir("example:checkout"));
        std::fs::create_dir(&res).unwrap();
        std::fs::write(
            res.join("owner.json"),
            "{\"resource\": \"example:checkout\", \"agent\": \"agent-b\", \"at\": \"2026-01-01T00:00:00+00:00\"}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("registry/kordlet-w1.json"),
            "{\"id\": \"kordlet-w1\", \"machine\": \"m1\", \"tool\": \"kordlet-worker\", \"heartbeat_at\": \"2026-01-01T00:00:00+00:00\", \"status\": \"active\"}\n",
        )
        .unwrap();
        let k = root.join("tasks/task-20260105T000000000000Z-99999999999999999999999999999999");
        std::fs::create_dir_all(&k).unwrap();
        std::fs::write(
            k.join("task.json"),
            "{\"id\": \"k\", \"title\": \"from kordlet\", \"created_by\": \"kordlet-w1\", \"project\": \"example\"}\n",
        )
        .unwrap();
        std::fs::write(
            k.join("state.json"),
            "{\"status\": \"active\", \"owner\": \"kordlet-w1\", \"note\": \"Stage: review\\nlooking\"}\n",
        )
        .unwrap();
        // The tree is read-only for this pass: nothing may be written.
        let before = listing(&root);
        #[cfg(unix)]
        let lock = |mode| {
            use std::os::unix::fs::PermissionsExt;
            let mut stack = vec![root.clone()];
            while let Some(d) = stack.pop() {
                for e in std::fs::read_dir(&d).unwrap().flatten() {
                    if e.file_type().unwrap().is_dir() {
                        stack.push(e.path());
                    }
                }
                std::fs::set_permissions(&d, std::fs::Permissions::from_mode(mode)).unwrap();
            }
        };
        #[cfg(unix)]
        lock(0o555);
        let mut index = Index::open(&root, Some(&tmp.path().join("state")));
        let snap = scan(&root, "example-hub-v1", &mut index, now_us());
        #[cfg(unix)]
        lock(0o755);
        let snap = snap.unwrap();
        assert_eq!(listing(&root), before, "a pass writes nothing to the tree");
        assert_eq!(snap.unreadable, 1, "the zero-byte registration");
        let a = snap.agents.iter().find(|a| a.id == "agent-a").unwrap();
        assert_eq!((a.tool.as_str(), a.present), ("codex", false));
        assert_eq!(
            snap.agents.iter().find(|a| a.id == "kordlet-w1").unwrap().tool,
            "kordlet"
        );
        let kt = snap.tasks.iter().find(|t| t.title == "from kordlet").unwrap();
        assert!(kt.kordlet_origin, "excluded from intake");
        assert_eq!(kt.stage.as_deref(), Some("review"));
        assert!(
            !snap
                .tasks
                .iter()
                .find(|t| t.title.starts_with("Caf"))
                .unwrap()
                .kordlet_origin
        );
        assert_eq!(snap.report.leftover_mutations.len(), 1);
        assert_eq!(
            snap.report.leftover_mutations[0].name,
            t1.file_name().unwrap().to_string_lossy()
        );
        assert_eq!(
            snap.report.stale_locks.iter().filter(|l| l.kind == "resource").count(),
            1
        );
        assert_eq!(snap.report.stale_locks[0].holder.as_deref(), Some("agent-b"));
        assert!(snap.report.old_registrations.iter().any(|r| r.id == "agent-b"));
        assert_eq!(snap.messages.len(), 2);
        assert!(
            scan(&root, "another-channel", &mut index, now_us()).is_err(),
            "the channel gate"
        );
    }

    #[test]
    fn the_index_answers_what_a_full_scan_answers_even_after_changes_behind_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fixture(tmp.path());
        let state = tmp.path().join("state");
        let now = now_us();
        let mut warm = Index::open(&root, Some(&state));
        scan(&root, "example-hub-v1", &mut warm, now).unwrap();
        let t2 = root.join("tasks/task-20260102T100000000000Z-44444444444444444444444444444444/state.json");
        std::fs::write(&t2, "{\"status\": \"blocked\", \"owner\": \"agent-a\"}\n").unwrap();
        let mut warm = Index::open(&root, Some(&state));
        let indexed = scan(&root, "example-hub-v1", &mut warm, now).unwrap();
        let full = scan(&root, "example-hub-v1", &mut Index::open(&root, None), now).unwrap();
        assert_eq!(indexed, full);
        assert!(indexed.tasks.iter().any(|t| t.status == "blocked"));
    }

    #[test]
    fn an_unavailable_share_is_retried_with_backoff_and_caught_up_when_it_returns() {
        let mut ix = Indexer::default();
        let start = 0i64;
        let hour = 3600 * 1_000_000;
        let mut attempts_while_down = 0;
        let mut now = start;
        let mut last_wait = 0;
        while now < start + hour {
            match ix.tick(now, &mut || Err(HubError::value("the share did not answer"))) {
                Tick::Unavailable { retry_at_us, .. } => {
                    attempts_while_down += 1;
                    assert!(
                        retry_at_us - now >= last_wait,
                        "the wait never shrinks while it is down"
                    );
                    last_wait = retry_at_us - now;
                }
                Tick::Waiting { .. } => {}
                Tick::Indexed(_) => panic!("the share is down"),
            }
            now += 5 * 1_000_000;
        }
        assert!(attempts_while_down <= 10, "{attempts_while_down} attempts in an hour");
        assert_eq!(Indexer::backoff(40), BACKOFF_MAX_US, "at most 15 minutes");
        // The share returns: the next due tick indexes and the backoff resets.
        now = ix.next_at_us;
        assert!(matches!(
            ix.tick(now, &mut || Ok(HubSnapshot::default())),
            Tick::Indexed(_)
        ));
        assert_eq!(ix.failures, 0);
    }
}
