//! A simulated soak (`BUILD_PLAN` P11-04): a journal driven through many hours of a fleet's work on a simulated
//! clock, measured against memory and disk budgets.
//!
//! [`run_soak`] keeps `slots` steps in flight for `hours` of simulated time. Each step journals what a real one does
//! (`run.created` for a new run, `job.started`, the commands it ran, `job.succeeded` with its usage) and runs for
//! `step_minutes`; time moves only on the simulated clock, so 72 hours take seconds to minutes. The report holds
//! the event count, the journal's size on disk and the process's resident memory before and after. The test that
//! runs it with the plan's numbers (72 hours, 16 slots) is ignored by default: `cargo test -p kordlet-testkit load::
//! -- --ignored`.

use std::path::Path;
use std::sync::Arc;

use kordlet_journal::{Journal, OpenOpts};
use kordlet_types::TsUs;
use serde_json::json;

/// The shape of a soak.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SoakConfig {
    pub slots: u32,
    pub hours: u32,
    pub step_minutes: u32,
    /// Commands journaled per step.
    pub messages_per_step: u32,
}

impl SoakConfig {
    /// The plan's soak: 72 hours with 16 slots.
    pub fn plan() -> SoakConfig {
        SoakConfig {
            slots: 16,
            hours: 72,
            step_minutes: 20,
            messages_per_step: 12,
        }
    }
}

/// What a soak measured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoakReport {
    pub steps: u64,
    pub events: u64,
    pub journal_bytes: u64,
    pub rss_before_kib: Option<u64>,
    pub rss_after_kib: Option<u64>,
}

/// The journal may grow at most this much over the plan's soak.
pub const DISK_BUDGET_BYTES: u64 = 512 * 1024 * 1024;
/// The process may grow at most this much over the plan's soak.
pub const MEMORY_BUDGET_KIB: u64 = 256 * 1024;

/// The resident memory of this process, when the platform says it.
pub fn rss_kib() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
        let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
        Some(pages * 4)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let out = std::process::Command::new("/bin/ps")
            .args(["-o", "rss=", "-p", &std::process::id().to_string()])
            .output()
            .ok()?;
        String::from_utf8_lossy(&out.stdout).trim().parse().ok()
    }
}

fn file_size(dir: &Path) -> u64 {
    ["journal.db", "journal.db-wal"]
        .iter()
        .filter_map(|f| std::fs::metadata(dir.join(f)).ok())
        .map(|m| m.len())
        .sum()
}

/// Runs a soak in `dir` (a fresh, local directory).
pub fn run_soak(dir: &Path, cfg: SoakConfig) -> SoakReport {
    let start = TsUs(1_800_000_000 * TsUs::SECOND);
    let clock = Arc::new(kordlet_sim::clock::SimClock::new(start));
    let mut opts = OpenOpts::new(clock.clone());
    opts.indexes = kordlet_domain::indexes();
    let journal = Journal::open(dir, opts).expect("the soak's journal opens");
    let rss_before_kib = rss_kib();
    let step_us = i64::from(cfg.step_minutes) * 60 * TsUs::SECOND;
    let end_us = start.0 + i64::from(cfg.hours) * 3600 * TsUs::SECOND;
    let (mut steps, mut events) = (0u64, 0u64);
    let mut now = start.0;
    let mut wave = 0u64;
    while now < end_us {
        // One wave: every slot runs one step from now to now + step_us.
        let mut batch = Vec::new();
        for slot in 0..cfg.slots {
            let run = format!("run-{wave}-{slot}");
            let job = format!("job-{wave}-{slot}");
            let ev = |kind: &str, data: serde_json::Value| {
                let mut e =
                    kordlet_domain::view::v1_event(kind, data.as_object().cloned().unwrap_or_default(), Some(&run))
                        .expect("a v1 kind");
                e.actor = "system".to_string();
                e
            };
            batch.push(ev(
                "run.created",
                json!({"project": "demo", "idea": format!("Soak card {wave}/{slot}")}),
            ));
            batch.push(ev(
                "job.started",
                json!({"job_id": job, "worker_id": format!("worker-{}", slot % 4), "stage": "implement", "attempt": 1}),
            ));
            for n in 0..cfg.messages_per_step {
                batch.push(ev(
                    "worker.command.completed",
                    json!({"job_id": job, "argv": ["cargo", "test", format!("case-{n}")], "returncode": 0, "duration_s": 1.5, "stdout_tail": "x".repeat(120)}),
                ));
            }
            batch.push(ev(
                "job.succeeded",
                json!({"job_id": job, "stage": "implement", "summary": "done",
                "usage": {"input_tokens": 12_000, "output_tokens": 3_000}}),
            ));
            steps += 1;
        }
        events += batch.len() as u64;
        let at = TsUs(now + step_us);
        journal
            .writer()
            .submit(move |tx| tx.append(batch, at).map(|_| ()))
            .wait()
            .expect("the soak's events are journaled");
        now += step_us;
        clock.step_wall(step_us);
        wave += 1;
    }
    drop(journal);
    SoakReport {
        steps,
        events,
        journal_bytes: file_size(dir),
        rss_before_kib,
        rss_after_kib: rss_kib(),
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

    #[test]
    fn a_short_soak_counts_what_it_journaled() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = SoakConfig {
            slots: 2,
            hours: 1,
            step_minutes: 30,
            messages_per_step: 3,
        };
        let r = run_soak(dir.path(), cfg);
        assert_eq!(r.steps, 4, "two waves of two slots");
        assert_eq!(r.events, 4 * (3 + 3));
        assert!(r.journal_bytes > 0);
    }

    #[test]
    #[ignore = "the plan's 72-hour soak; run with --ignored"]
    fn the_plans_soak_stays_within_its_memory_and_disk_budgets() {
        let dir = tempfile::tempdir().unwrap();
        let r = run_soak(dir.path(), SoakConfig::plan());
        assert_eq!(r.steps, 16 * 72 * 3);
        assert!(r.journal_bytes <= DISK_BUDGET_BYTES, "{r:?}");
        if let (Some(before), Some(after)) = (r.rss_before_kib, r.rss_after_kib) {
            assert!(after.saturating_sub(before) <= MEMORY_BUDGET_KIB, "{r:?}");
        }
        eprintln!("soak: {r:?}");
    }
}
