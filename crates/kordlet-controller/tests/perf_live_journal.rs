//! A load benchmark on a copy of a real journal (ignored: it needs one).
//!
//! `KORDLET_PERF_JOURNAL=<path to a journal.db> cargo test -p kordlet-controller --release --test perf_live_journal \
//!  -- --ignored --nocapture`
//!
//! The journal is copied into a temporary directory first (set `KORDLET_PERF_TMP` to choose its parent); the
//! original is never opened. A controller with the production decider is started on the copy, then the benchmark
//! measures the process CPU time per command (the clock's pass with its tick, a worker heartbeat, an idle claim) and
//! the steady state of two workers polling once a second with the clock ticking every two seconds: CPU share and
//! resident memory. It prints counts and timings only, never a document.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kordlet_controller::Config;
use kordlet_controller::startup::{Extensions, StartOptions, try_start_with};
use kordlet_domain::command::worker::Cmd as WorkerCmd;
use kordlet_domain::{Actor, Command, Submission};
use kordlet_journal::{Journal, OpenOpts};
use kordlet_types::{Clock, EntityKind};
use serde_json::{Map, json};

/// Process resident set (KiB) and CPU time (seconds), from `ps`.
fn usage() -> (u64, f64) {
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=,cputime=", "-p", &std::process::id().to_string()])
        .output()
        .expect("ps runs");
    let text = String::from_utf8_lossy(&out.stdout);
    let mut parts = text.split_whitespace();
    let rss = parts.next().and_then(|r| r.parse().ok()).unwrap_or(0);
    let cpu = parts.next().map(parse_cputime).unwrap_or(0.0);
    (rss, cpu)
}

/// `[[dd-]hh:]mm:ss[.ff]` as seconds.
fn parse_cputime(text: &str) -> f64 {
    let (days, rest) = match text.split_once('-') {
        Some((d, r)) => (d.parse::<f64>().unwrap_or(0.0), r),
        None => (0.0, text),
    };
    let mut secs = 0.0;
    for part in rest.split(':') {
        secs = secs * 60.0 + part.parse::<f64>().unwrap_or(0.0);
    }
    days * 86_400.0 + secs
}

fn copy_journal(src: &Path) -> (tempfile::TempDir, PathBuf) {
    let parent = std::env::var_os("KORDLET_PERF_TMP").map(PathBuf::from);
    let tmp = match parent {
        Some(p) => tempfile::tempdir_in(p),
        None => tempfile::tempdir(),
    }
    .expect("a temporary directory");
    let dir = tmp.path().join("data");
    std::fs::create_dir(&dir).expect("data dir");
    std::fs::copy(src, dir.join("journal.db")).expect("the journal copies");
    (tmp, dir)
}

fn heartbeat(worker: &str) -> Submission {
    let mut body = Map::new();
    body.insert("active_jobs".into(), json!(0));
    Submission::new(
        Command::Worker(WorkerCmd::Heartbeat {
            worker_id: worker.to_string(),
            body,
        }),
        Actor::new(&format!("node:{worker}")),
    )
}

fn claim(worker: &str) -> Submission {
    Submission::new(
        Command::Worker(WorkerCmd::Claim {
            worker_id: worker.to_string(),
            interactive: false,
            ticket: None,
        }),
        Actor::new(&format!("node:{worker}")),
    )
}

#[test]
#[ignore = "needs KORDLET_PERF_JOURNAL, a copy of a real journal"]
fn live_journal_load() {
    let Some(src) = std::env::var_os("KORDLET_PERF_JOURNAL").map(PathBuf::from) else {
        eprintln!("KORDLET_PERF_JOURNAL is not set");
        return;
    };
    let rounds: usize = std::env::var("KORDLET_PERF_ROUNDS")
        .ok()
        .and_then(|r| r.parse().ok())
        .unwrap_or(40);
    let steady_s: u64 = std::env::var("KORDLET_PERF_STEADY_S")
        .ok()
        .and_then(|r| r.parse().ok())
        .unwrap_or(30);
    let (_tmp, dir) = copy_journal(&src);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("a runtime");
    rt.block_on(async move {
        let (rss0, _) = usage();
        let clock: Arc<dyn Clock> = Arc::new(kordlet_proc::clock::SystemClock);
        let mut opts = OpenOpts::new(clock.clone());
        opts.indexes = kordlet_domain::indexes();
        opts.min_free_bytes = 0;
        opts.reserve_bytes = 4096;
        let t = Instant::now();
        let journal = Journal::open(&dir, opts).expect("the journal opens");
        let mut cfg = Config::default();
        cfg.limits.clock_driver = false;
        let handle = try_start_with(
            cfg,
            journal,
            kordlet_kit::Kit::load_embedded(),
            clock,
            kordlet_testkit::sut::test_grant(),
            Extensions::default(),
            StartOptions::default(),
        )
        .expect("the controller starts");
        // The first pass waits behind `System::Started`.
        let _ = kordlet_controller::clock_driver::pass(&handle).await;
        let (rss1, cpu1) = usage();
        println!(
            "start: {:.2}s wall, {:.2}s cpu, rss {} MiB -> {} MiB",
            t.elapsed().as_secs_f64(),
            cpu1,
            rss0 / 1024,
            rss1 / 1024
        );
        let workers: Vec<String> = handle
            .journal()
            .readers()
            .entities_of(EntityKind::new("worker"))
            .expect("workers")
            .into_iter()
            .map(|d| d.id)
            .take(2)
            .collect();
        println!("workers in the journal used: {}", workers.len());
        assert!(!workers.is_empty(), "the journal has no worker");

        let measure = |name: &str, n: usize, cpu0: f64, wall: Duration| {
            let (rss, cpu) = usage();
            println!(
                "{name:>10}: {:7.2} ms cpu/op, {:7.2} ms wall/op, rss {} MiB",
                (cpu - cpu0) * 1000.0 / n as f64,
                wall.as_secs_f64() * 1000.0 / n as f64,
                rss / 1024
            );
        };

        let (_, cpu0) = usage();
        let t = Instant::now();
        for _ in 0..rounds {
            let p = kordlet_controller::clock_driver::pass(&handle).await;
            assert!(p.tick.is_ok(), "the tick failed: {:?}", p.tick);
        }
        measure("tick", rounds, cpu0, t.elapsed());

        let (_, cpu0) = usage();
        let t = Instant::now();
        for i in 0..rounds {
            let r = handle.submit(heartbeat(&workers[i % workers.len()])).await;
            assert!(r.is_ok(), "heartbeat refused: {r:?}");
        }
        measure("heartbeat", rounds, cpu0, t.elapsed());

        let (_, cpu0) = usage();
        let t = Instant::now();
        let mut claimed = 0;
        for i in 0..rounds {
            let r = handle.submit(claim(&workers[i % workers.len()])).await;
            if let Ok(kordlet_domain::Reply::Claim { job: Some(_) }) = &r {
                claimed += 1;
            }
        }
        measure("claim", rounds, cpu0, t.elapsed());
        println!("claims that returned a job: {claimed}");

        // Steady state: two workers polling every second, the clock every two seconds.
        let (_, cpu0) = usage();
        let t = Instant::now();
        let mut tasks = Vec::new();
        for w in workers.clone() {
            let h = handle.clone();
            tasks.push(tokio::spawn(async move {
                let end = Instant::now() + Duration::from_secs(steady_s);
                while Instant::now() < end {
                    let _ = h.submit(heartbeat(&w)).await;
                    let _ = h.submit(claim(&w)).await;
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }));
        }
        let h = handle.clone();
        tasks.push(tokio::spawn(async move {
            let end = Instant::now() + Duration::from_secs(steady_s);
            while Instant::now() < end {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let _ = kordlet_controller::clock_driver::pass(&h).await;
            }
        }));
        let mut peak = 0;
        while tasks.iter().any(|t| !t.is_finished()) {
            tokio::time::sleep(Duration::from_millis(500)).await;
            peak = peak.max(usage().0);
        }
        let (rss, cpu) = usage();
        let wall = t.elapsed().as_secs_f64();
        println!(
            "steady: {:.1}% of a core over {:.0}s, rss {} MiB (peak {} MiB)",
            (cpu - cpu0) * 100.0 / wall,
            wall,
            rss / 1024,
            peak / 1024
        );
        let wal = std::fs::metadata(dir.join("journal.db-wal"))
            .map(|m| m.len())
            .unwrap_or(0);
        println!("wal: {} KiB", wal / 1024);
        handle.shutdown().await;
    });
}
