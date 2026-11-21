//! The concierge and estimates (`ARCHITECTURE.md` 4.11, P5-05).
//!
//! T1 answers a question the T0 card cannot: an API-loop session on a controller-held key, with a live digest under
//! 3,000 tokens ordered stable to volatile (so a provider's prompt cache keeps the stable part), and read-only tools
//! only: typed state queries, a card's timeline, a wait's explanation, transcript search. What it proposes comes back
//! as chips the owner may press; it never acts. Its tool list is closed: nothing that changes state can be called.
//! T1 needs a controller-held key, which exists only where custody isolation is `isolated`; with no API account, or on
//! a `shared_user` host, T1 is skipped and a question that needs more goes to a T2 evidence-only answer with v1's
//! isolation.
//!
//! The duration model gives quantile estimates per (project, work type, phase, provider), falling back to coarser
//! keys when a fine one has too few samples. It needs no key: [`samples`] reads the succeeded steps of live state,
//! and `GET /api/v2/ask` (the T0 card, and so the T2 path) gives each running step its [`step_estimate`].

use std::collections::BTreeMap;

use serde_json::Value;

/// The digest's budget, in tokens (about four characters each).
pub const DIGEST_TOKENS: usize = 3000;
/// The fewest samples a key needs before its own quantiles are used.
pub const MIN_SAMPLES: usize = 5;

/// The tools a T1 session may call: read-only, a closed list.
pub const TOOLS: [&str; 4] = ["state_query", "card_timeline", "explain_wait", "transcript_search"];

/// Whether the concierge may call a tool: only one of [`TOOLS`].
pub fn may_call(tool: &str) -> bool {
    TOOLS.contains(&tool)
}

/// Which tier answers a question that T0 cannot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    /// An API-loop session on a controller-held key.
    T1,
    /// An evidence-only answer with v1's isolation.
    T2,
}

/// T1 only with an API account and custody isolation `isolated`.
pub fn tier(has_api_account: bool, custody_isolated: bool) -> Tier {
    if has_api_account && custody_isolated {
        Tier::T1
    } else {
        Tier::T2
    }
}

/// The live digest a T1 session starts from: projects (stable), then cards in flight, then running steps, then waits
/// (volatile), cut to [`DIGEST_TOKENS`].
pub fn digest(projects: &[Value], cards: &[Value], running: &[Value], waits: &[Value]) -> String {
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let mut lines = vec!["# Projects".to_string()];
    let mut ps: Vec<String> = projects.iter().map(|p| format!("- {}", s(p, "id"))).collect();
    ps.sort();
    lines.extend(ps);
    lines.push("# Cards in flight".into());
    let mut cs: Vec<String> = cards
        .iter()
        .map(|c| format!("- {} [{}] {}", s(c, "id"), s(c, "lane"), s(c, "title")))
        .collect();
    cs.sort();
    lines.extend(cs);
    lines.push("# Running".into());
    lines.extend(
        running
            .iter()
            .map(|r| format!("- {} {} on {}", s(r, "id"), s(r, "stage"), s(r, "worker_id"))),
    );
    lines.push("# Waiting".into());
    lines.extend(waits.iter().map(|w| format!("- {} {}", s(w, "run_id"), s(w, "kind"))));
    let mut out = String::new();
    for line in lines {
        if (out.len() + line.len() + 1) / 4 > DIGEST_TOKENS {
            out.push_str("[digest cut at its budget]\n");
            break;
        }
        out.push_str(&line);
        out.push('\n');
    }
    out
}

/// A finished step's duration.
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub project: String,
    pub work_type: String,
    pub phase: String,
    pub provider: String,
    pub seconds: f64,
}

/// Quantile estimates by key, with coarser fallbacks.
#[derive(Debug, Clone, Default)]
pub struct DurationModel {
    by_key: BTreeMap<Vec<String>, Vec<f64>>,
}

fn quantile(sorted: &[f64], q: f64) -> f64 {
    let i = ((sorted.len() as f64 - 1.0) * q).round() as usize;
    sorted[i.min(sorted.len() - 1)]
}

impl DurationModel {
    /// Fits the model from samples.
    pub fn fit(samples: &[Sample]) -> DurationModel {
        let mut by_key: BTreeMap<Vec<String>, Vec<f64>> = BTreeMap::new();
        for s in samples.iter().filter(|s| s.seconds.is_finite() && s.seconds >= 0.0) {
            for key in [
                vec![
                    s.project.clone(),
                    s.work_type.clone(),
                    s.phase.clone(),
                    s.provider.clone(),
                ],
                vec![s.project.clone(), s.phase.clone()],
                vec![s.phase.clone()],
            ] {
                by_key.entry(key).or_default().push(s.seconds);
            }
        }
        for v in by_key.values_mut() {
            v.sort_by(f64::total_cmp);
        }
        DurationModel { by_key }
    }

    /// The median and 90th percentile, in seconds, from the finest key with enough samples.
    pub fn estimate(&self, project: &str, work_type: &str, phase: &str, provider: &str) -> Option<(f64, f64)> {
        let keys = [
            vec![
                project.to_string(),
                work_type.to_string(),
                phase.to_string(),
                provider.to_string(),
            ],
            vec![project.to_string(), phase.to_string()],
            vec![phase.to_string()],
        ];
        keys.iter()
            .filter_map(|k| self.by_key.get(k))
            .find(|v| v.len() >= MIN_SAMPLES)
            .map(|v| (quantile(v, 0.5), quantile(v, 0.9)))
    }
}

/// The most recent finished steps the duration model is fitted on.
pub const MAX_SAMPLES: usize = 2000;

/// A timestamp field: ISO text, or epoch seconds as v1 writes a few.
fn at_us(doc: &Value, key: &str) -> Option<i64> {
    match doc.get(key)? {
        Value::String(s) => kordlet_types::parse_rfc3339(s).map(|t| t.0),
        Value::Number(n) => n.as_f64().map(|s| (s * 1_000_000.0).round() as i64),
        _ => None,
    }
}

fn text<'v>(doc: &'v Value, key: &str) -> &'v str {
    doc.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// A run's work type for the duration model: its `kind`, or `code` for an ordinary card's run.
pub fn work_type(run: Option<&Value>) -> String {
    run.map(|r| text(r, "kind"))
        .filter(|k| !k.is_empty())
        .unwrap_or("code")
        .to_string()
}

/// The duration samples of the steps the view holds that succeeded: from `started_at` to `updated_at`, keyed by the
/// step's project, its run's work type, its stage and its harness (the provider); the newest [`MAX_SAMPLES`] by end.
/// Read from live state only, so it needs no key and no model: the T2 path's estimates.
pub fn samples(view: &dyn kordlet_domain::View) -> Vec<Sample> {
    let mut found: Vec<(i64, Sample)> = view
        .query("step_status", &[kordlet_types::IndexArg::from("succeeded")])
        .into_iter()
        .filter_map(|d| {
            let s = &d.doc;
            let (begin, end) = (at_us(s, "started_at")?, at_us(s, "updated_at")?);
            if end < begin || text(s, "stage").is_empty() {
                return None;
            }
            let run = view.run(text(s, "run_id")).map(|r| r.to_v1());
            Some((
                end,
                Sample {
                    project: text(s, "project").to_string(),
                    work_type: work_type(run.as_ref()),
                    phase: text(s, "stage").to_string(),
                    provider: text(s, "harness").to_string(),
                    seconds: (end - begin) as f64 / 1_000_000.0,
                },
            ))
        })
        .collect();
    found.sort_by_key(|(end, _)| std::cmp::Reverse(*end));
    found.truncate(MAX_SAMPLES);
    found.into_iter().map(|(_, s)| s).collect()
}

/// A running step's estimate from the model: the median and 90th percentile of its key (or a coarser one), and the
/// median time left after `elapsed_s` (zero once past it). `None` while no key has enough samples.
pub fn step_estimate(model: &DurationModel, step: &Value, work_type: &str, elapsed_s: Option<i64>) -> Option<Value> {
    let (median, p90) = model.estimate(
        text(step, "project"),
        work_type,
        text(step, "stage"),
        text(step, "harness"),
    )?;
    let left = elapsed_s.map(|e| (median - e as f64).max(0.0).round());
    Some(serde_json::json!({"median_s": median.round(), "p90_s": p90.round(), "remaining_s": left}))
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: starts this module's service, or returns `None` when it has nothing to run. The concierge has
/// no service of its own: a T1 answer runs per question.
pub fn service(deps: &crate::ServiceDeps) -> Option<crate::ServiceHandle> {
    let _ = deps;
    None
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_tool_list_is_closed_and_t1_needs_isolation_and_a_key() {
        assert!(may_call("card_timeline"));
        for mutating in ["move_card", "approve", "cancel_run", "POST /api/v1/cards", ""] {
            assert!(!may_call(mutating), "{mutating}");
        }
        assert_eq!(tier(true, true), Tier::T1);
        assert_eq!(
            tier(true, false),
            Tier::T2,
            "a shared_user host has no controller-held key"
        );
        assert_eq!(tier(false, true), Tier::T2);
    }

    #[test]
    fn the_digest_is_ordered_stable_to_volatile_and_bounded() {
        let d = digest(
            &[json!({"id": "demo"})],
            &[json!({"id": "card-1", "lane": "implement", "title": "Add CSV export"})],
            &[json!({"id": "s1", "stage": "test", "worker_id": "w1"})],
            &[json!({"run_id": "run-1", "kind": "external"})],
        );
        let pos = |t: &str| d.find(t).unwrap();
        assert!(
            pos("# Projects") < pos("# Cards")
                && pos("# Cards") < pos("# Running")
                && pos("# Running") < pos("# Waiting")
        );
        let many: Vec<Value> = (0..5000)
            .map(|n| json!({"id": format!("card-{n}"), "title": "x".repeat(40)}))
            .collect();
        let big = digest(&[], &many, &[], &[]);
        assert!(big.len() / 4 <= DIGEST_TOKENS + 10);
        assert!(big.contains("[digest cut at its budget]"));
    }

    #[test]
    fn estimates_fall_back_to_coarser_keys_until_a_key_has_samples() {
        let mut samples: Vec<Sample> = (1..=10)
            .map(|n| Sample {
                project: "demo".into(),
                work_type: "feature".into(),
                phase: "implement".into(),
                provider: "claude-code".into(),
                seconds: f64::from(n) * 60.0,
            })
            .collect();
        samples.push(Sample {
            project: "other".into(),
            work_type: "fix".into(),
            phase: "implement".into(),
            provider: "codex".into(),
            seconds: 30.0,
        });
        let m = DurationModel::fit(&samples);
        let (p50, p90) = m.estimate("demo", "feature", "implement", "claude-code").unwrap();
        assert!(p50 <= p90 && (300.0..=360.0).contains(&p50), "{p50}");
        assert!(
            m.estimate("other", "fix", "implement", "codex").is_some(),
            "falls back to the phase"
        );
        assert!(m.estimate("x", "y", "deploy", "z").is_none());
    }

    fn put(view: &mut kordlet_domain::view::MemView, kind: kordlet_types::EntityKind, id: &str, doc: Value) {
        view.put_doc(kordlet_types::EntityDoc {
            kind,
            id: id.into(),
            rev: 1,
            status: doc.get("status").and_then(Value::as_str).map(str::to_string),
            doc,
        });
    }

    #[test]
    fn samples_come_from_succeeded_steps_and_give_a_running_step_its_time_left() {
        let mut view = kordlet_domain::view::MemView::new();
        let step = kordlet_domain::entities::step::KIND;
        for n in 0..6 {
            let begin = format!("2026-01-01T00:{:02}:00+00:00", n);
            let end = format!("2026-01-01T00:{:02}:00+00:00", n + 10);
            put(
                &mut view,
                step.clone(),
                &format!("s{n}"),
                json!({"id": format!("s{n}"), "run_id": "run-1", "project": "demo", "stage": "implement",
                    "harness": "codex", "status": "succeeded", "started_at": begin, "updated_at": end}),
            );
        }
        // A failed step and a step with no start are not samples.
        put(
            &mut view,
            step.clone(),
            "f1",
            json!({"id": "f1", "run_id": "run-1", "project": "demo", "stage": "implement", "harness": "codex",
                "status": "failed", "started_at": "2026-01-01T00:00:00+00:00", "updated_at": "2026-01-01T09:00:00+00:00"}),
        );
        put(
            &mut view,
            step,
            "n1",
            json!({"id": "n1", "run_id": "run-1", "project": "demo", "stage": "implement", "harness": "codex",
                "status": "succeeded", "updated_at": "2026-01-01T09:00:00+00:00"}),
        );
        let found = samples(&view);
        assert_eq!(found.len(), 6);
        assert!(found.iter().all(|s| s.seconds == 600.0 && s.work_type == "code"));
        let model = DurationModel::fit(&found);
        let running = json!({"project": "demo", "stage": "implement", "harness": "codex"});
        let e = step_estimate(&model, &running, "code", Some(240)).unwrap();
        assert_eq!(e, json!({"median_s": 600.0, "p90_s": 600.0, "remaining_s": 360.0}));
        assert_eq!(
            step_estimate(&model, &running, "code", Some(900)).unwrap()["remaining_s"],
            0.0
        );
        assert!(step_estimate(&model, &json!({"stage": "deploy"}), "code", None).is_none());
    }
}
