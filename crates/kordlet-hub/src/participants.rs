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
//! * locks with holder and age: resource locks, the claims of live tasks and every `.mutation` folder; a lock is
//!   stale when it is old and its holder is not present;
//! * the most recent messages;
//! * the owner's one report item: stale locks, leftover lock folders (`.mutation` folders left on tasks or on
//!   `messages/`, claim folders an interrupted claim or release left, `.claim-interrupted-*` folders set aside) and
//!   old registrations, with ages. Nothing is released or removed.
//!
//! A listing that fails (anything but a folder that does not exist) fails the pass: a partial listing would make
//! every holder look absent. A pass that runs past its deadline saves what its index learned and fails, so the next
//! one goes faster. Reads do not wait: an unreadable record is counted and left as it is.
//!
//! [`Indexer`] runs passes and, while the share does not answer, backs off exponentially to at most 15 minutes
//! instead of failing every pass; the next pass catches up.

use std::path::Path;

use kordlet_types::api::hub::{HubLock, HubMessage, HubSnapshot, HubTask, OldRegistration, Participant, StaleReport};

use crate::fs::index::Index;
use std::path::PathBuf;
use std::time::Instant;

use crate::fs::layout::{HubError, Json, age_seconds, identifier_json, py_round, read_json, stem};

/// Presence: a heartbeat younger than this and a status other than `offline`.
pub const PRESENT_S: f64 = 600.0;
/// A lock older than this is stale.
pub const STALE_LOCK_S: i64 = 24 * 3600;
/// A `.mutation` folder older than this is a leftover (a live one is held for milliseconds).
pub const LEFTOVER_MUTATION_S: i64 = 3600;
/// On a terminal task, or on `messages/`, a lock folder older than this is a leftover.
pub const LEFTOVER_TERMINAL_S: i64 = 60;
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
    // v1 partitions on the newline and matches the whole first line: a trailing `\r` is not a stage.
    let first = note.split('\n').next()?;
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

/// The entries of a folder, sorted; a folder that does not exist is empty, any other error fails the pass.
fn list(dir: &Path, keep: &dyn Fn(&Path) -> bool) -> Result<Vec<PathBuf>, HubError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(HubError::io(&e, dir)),
    };
    let mut out = Vec::new();
    for e in entries {
        let p = e.map_err(|e| HubError::io(&e, dir))?.path();
        if keep(&p) {
            out.push(p);
        }
    }
    out.sort();
    Ok(out)
}

fn json_file(p: &Path) -> bool {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .is_some_and(|n| n.ends_with(".json") && !n.starts_with('.'))
}

fn leftover(kind: &str, name: String, age_s: Option<i64>) -> HubLock {
    HubLock {
        kind: kind.into(),
        name,
        holder: None,
        since: None,
        age_s,
        stale: true,
    }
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

/// One read-only pass over the tree at `root`; past `deadline` it saves its index and fails.
pub fn scan(
    root: &Path,
    channel_id: &str,
    index: &mut Index,
    now: i64,
    deadline: Option<Instant>,
) -> Result<HubSnapshot, HubError> {
    gate(root, channel_id)?;
    let late = |index: &mut Index| -> Result<(), HubError> {
        if deadline.is_some_and(|d| Instant::now() > d) {
            index.save();
            return Err(HubError::value("the pass ran past its deadline"));
        }
        Ok(())
    };
    let mut snap = HubSnapshot {
        scanned_at_us: now,
        ..HubSnapshot::default()
    };
    let mut report = StaleReport::default();
    // Participants.
    for p in list(&root.join("registry"), &json_file)? {
        late(index)?;
        let Ok(item) = index.read_once(&p) else {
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
    let tasks_dir = root.join("tasks");
    std::fs::read_dir(&tasks_dir).map_err(|e| HubError::io(&e, &tasks_dir))?;
    for dir in list(&tasks_dir, &|p: &Path| p.is_dir() && p.join("task.json").is_file())? {
        late(index)?;
        let id = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let interrupted = |p: &Path| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(".claim-interrupted-"))
        };
        for aside in list(&dir, &interrupted)? {
            let leaf = aside
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            report.leftover_mutations.push(leftover(
                "claim-interrupted",
                format!("{id}/{leaf}"),
                dir_age(&aside, now),
            ));
        }
        let (Ok(def), Ok(state)) = (
            index.read_once(&dir.join("task.json")),
            index.read_once(&dir.join("state.json")),
        ) else {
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
        let claim_dir = dir.join("claim");
        let owner_file = claim_dir.join("owner.json");
        if status == "queued" && claim_dir.is_dir() && !owner_file.is_file() {
            // A claim folder without its record on a queued task: an interrupted claim or release.
            report
                .leftover_mutations
                .push(leftover("claim", id.clone(), dir_age(&claim_dir, now)));
        }
        if !terminal
            && owner_file.is_file()
            && let Ok(claim) = index.read_once(&owner_file)
        {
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
            let limit = if terminal {
                LEFTOVER_TERMINAL_S
            } else {
                LEFTOVER_MUTATION_S
            };
            let leftover = age.is_some_and(|a| a > limit);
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
    for dir in list(&root.join("resources"), &|p: &Path| p.is_dir())? {
        late(index)?;
        let file = dir.join("owner.json");
        let owner = if file.is_file() {
            index.read_once(&file).ok()
        } else {
            None
        };
        let holder = owner.as_ref().and_then(|o| opt_text(&o["agent"]));
        let age = owner
            .as_ref()
            .and_then(|o| age_of(&o["at"], now))
            .or_else(|| dir_age(&dir, now));
        let absent = holder.as_ref().is_none_or(|h| !present.contains(h));
        let stale = absent && age.is_some_and(|a| a > STALE_LOCK_S);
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
    // The most recent messages (ids sort by time), and a lock folder left on `messages/`.
    let messages_lock = root.join("messages/.mutation");
    if messages_lock.is_dir() && dir_age(&messages_lock, now).is_some_and(|a| a > LEFTOVER_TERMINAL_S) {
        report
            .leftover_mutations
            .push(leftover("mutation", "messages".into(), dir_age(&messages_lock, now)));
    }
    let files = list(&root.join("messages"), &json_file)?;
    for p in files.iter().skip(files.len().saturating_sub(MESSAGES_KEPT)) {
        late(index)?;
        let Ok(m) = index.read_once(p) else {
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
        // Left there long ago (a live one is held for milliseconds).
        std::fs::File::open(t1.join(".mutation"))
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(7200))
            .unwrap();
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
        let snap = scan(&root, "example-hub-v1", &mut index, now_us(), None);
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
            scan(&root, "another-channel", &mut index, now_us(), None).is_err(),
            "the channel gate"
        );
        // A listing that fails fails the pass: a partial one would make every holder look absent.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let registry = root.join("registry");
            std::fs::set_permissions(&registry, std::fs::Permissions::from_mode(0o000)).unwrap();
            let unreadable = std::fs::read_dir(&registry).is_err();
            let pass = scan(&root, "example-hub-v1", &mut Index::open(&root, None), now_us(), None);
            std::fs::set_permissions(&registry, std::fs::Permissions::from_mode(0o755)).unwrap();
            if unreadable {
                assert!(pass.is_err(), "an unreadable registry is not an empty one");
            }
        }
    }

    fn backdate(root: &Path) {
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let mut stack = vec![root.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                if e.file_type().unwrap().is_dir() {
                    stack.push(e.path());
                } else {
                    std::fs::File::options()
                        .write(true)
                        .open(e.path())
                        .unwrap()
                        .set_modified(past)
                        .unwrap();
                }
            }
        }
    }

    #[test]
    fn the_index_answers_what_a_full_scan_answers_even_after_changes_behind_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fixture(tmp.path());
        backdate(&root);
        let state = tmp.path().join("state");
        let now = now_us();
        let mut warm = Index::open(&root, Some(&state));
        scan(&root, "example-hub-v1", &mut warm, now, None).unwrap();
        let mut warm = Index::open(&root, Some(&state));
        let first = scan(&root, "example-hub-v1", &mut warm, now, None).unwrap();
        assert!(
            warm.hits > 5 && warm.misses == 1,
            "served from the index but the unreadable registration: {} hits, {} misses",
            warm.hits,
            warm.misses
        );
        assert_eq!(
            first,
            scan(&root, "example-hub-v1", &mut Index::open(&root, None), now, None).unwrap()
        );
        // Changed behind the index, and aged so the time alone would not give it away.
        let t2 = root.join("tasks/task-20260102T100000000000Z-44444444444444444444444444444444/state.json");
        std::fs::write(&t2, "{\"status\": \"blocked\", \"owner\": \"agent-a\"}\n").unwrap();
        backdate(&root);
        let mut warm = Index::open(&root, Some(&state));
        let indexed = scan(&root, "example-hub-v1", &mut warm, now, None).unwrap();
        assert!(warm.misses >= 1, "the changed file was read again");
        let full = scan(&root, "example-hub-v1", &mut Index::open(&root, None), now, None).unwrap();
        assert_eq!(indexed, full);
        assert!(indexed.tasks.iter().any(|t| t.status == "blocked"));
        // A pass past its deadline keeps what it learned and fails.
        let mut late = Index::open(&root, Some(&tmp.path().join("late")));
        let past = Instant::now() - std::time::Duration::from_secs(1);
        assert!(scan(&root, "example-hub-v1", &mut late, now, Some(past)).is_err());
    }

    #[test]
    fn kordlet_origin_follows_every_clause_of_v1s_rule() {
        let tools = |id: &str| match id {
            "w1" => "kordlet-worker".to_string(),
            "s1" => "SwarmHub".to_string(),
            "c1" => "codex".to_string(),
            _ => String::new(),
        };
        let task = |v: &str| crate::fs::layout::parse(v).unwrap();
        for (doc, origin) in [
            (r#"{"created_by": "w1"}"#, true),
            (r#"{"created_by": "c1", "owner": "s1"}"#, true),
            (r#"{"created_by": "kordlet-x"}"#, true),
            (r#"{"created_by": "c1", "owner": "kordlet-y"}"#, true),
            (r#"{"created_by": "c1", "project": "Kordlet"}"#, true),
            (r#"{"created_by": "c1", "origin": {"source": "swarmhub"}}"#, true),
            (r#"{"created_by": "c1", "origin": "kordlet"}"#, true),
            (r#"{"created_by": "c1"}"#, false),
            (
                r#"{"created_by": "c1", "project": "kordlet-site", "owner": "c1"}"#,
                false,
            ),
            (r#"{"created_by": "my-kordlet"}"#, false),
        ] {
            assert_eq!(kordlet_origin(&task(doc), &tools), origin, "{doc}");
        }
        assert_eq!(stage("Stage: plan\nnext"), Some("plan".into()));
        assert_eq!(
            stage("Stage: plan\r\nnext"),
            None,
            "v1 does not strip a carriage return"
        );
        assert_eq!(stage("Stage: ship"), None);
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
