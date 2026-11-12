//! Usage: how a worker's account-limit observations merge, and the owner's usage totals (`swarmhub/usage.py:237-293`,
//! `swarmhub/management.py:240-275`).
//!
//! Collecting the observations (a quota helper, the Codex app server, the Claude rate-limit stream) is the worker's
//! I/O and is not here. The totals are read from the `job.succeeded` and `job.failed` events, which a `View` does not
//! hold, so [`usage`] takes their data from the caller.

use std::collections::BTreeSet;

use kordlet_types::TsUs;
use serde_json::{Map, Value, json};

use crate::config::Config;
use crate::projects::support::{parse_iso, strings, v1_timestamp};
use crate::view::View;

/// v1 `ACCOUNT_FRESHNESS_S`: an observation is current for fifteen minutes.
pub const ACCOUNT_FRESHNESS_S: f64 = 900.0;

/// The providers a quota observation can name, in the order v1 lists them.
const PROVIDERS: [&str; 2] = ["codex", "claude"];

fn seconds(ts: TsUs) -> f64 {
    ts.0 as f64 / 1_000_000.0
}

fn from_seconds(value: f64) -> TsUs {
    TsUs((value * 1_000_000.0).round() as i64)
}

fn parse_stamp(value: &Value) -> Option<f64> {
    let text = value.as_str()?;
    parse_iso(text).map(seconds)
}

fn is_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        _ => None,
    }
}

/// `usage._unavailable`: an observation that says why there is none.
fn unavailable(provider: &str, reason: &str, now: TsUs) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("provider".to_string(), json!(provider));
    out.insert("observed_at".to_string(), json!(v1_timestamp(now)));
    out.insert("availability".to_string(), json!("unavailable"));
    out.insert("reason".to_string(), json!(reason));
    out
}

/// One stored or incoming observation, checked and given its freshness; `None` when it is malformed or from the
/// future. An available reading that has expired, or whose window has reset, becomes an unavailable one that keeps
/// when it was last observed.
fn parsed(item: &Value, now: TsUs, freshness_s: f64) -> Option<Map<String, Value>> {
    let map = item.as_object()?;
    let provider = map.get("provider")?.as_str().filter(|p| PROVIDERS.contains(p))?;
    let availability = map
        .get("availability")?
        .as_str()
        .filter(|a| matches!(*a, "available" | "unavailable"))?;
    let mut result = map.clone();
    let observed = parse_stamp(map.get("observed_at")?)?;
    let current = seconds(now);
    if observed > current + 60.0 {
        return None;
    }
    let mut expiry = observed + freshness_s;
    if availability == "available" {
        let limits = map.get("limits")?.as_array().filter(|l| !l.is_empty())?;
        for limit in limits {
            let limit = limit.as_object()?;
            if let Some(reset) = limit.get("reset_at").filter(|r| !r.is_boolean()).and_then(is_number) {
                expiry = expiry.min(reset);
            }
        }
        if current >= expiry {
            let mut expired = unavailable(provider, "cached_account_observation_expired", now);
            expired.insert("observed_at".to_string(), json!(v1_timestamp(from_seconds(current))));
            expired.insert("last_observed_at".to_string(), map.get("observed_at")?.clone());
            expired.insert(
                "source".to_string(),
                map.get("source").cloned().unwrap_or_else(|| json!("supported_reader")),
            );
            return Some(expired);
        }
        result.insert("fresh_until".to_string(), json!(v1_timestamp(from_seconds(expiry))));
    }
    Some(result)
}

/// `usage.merge_account_observations`: keeps a genuine fresh reading when an idle collector cannot read one.
///
/// A read failure never refreshes the age of an earlier success. Cached limits expire after fifteen minutes, or at
/// their reported reset, whichever is first. Both lists hold at most eight entries. The result lists Codex, then
/// Claude, at most one observation each.
pub fn merge_account_observations(previous: &Value, incoming: &Value, now: TsUs) -> Vec<Value> {
    merge_account_observations_for(previous, incoming, now, ACCOUNT_FRESHNESS_S)
}

/// [`merge_account_observations`] with another freshness window.
pub fn merge_account_observations_for(previous: &Value, incoming: &Value, now: TsUs, freshness_s: f64) -> Vec<Value> {
    let mut merged: Vec<(String, Map<String, Value>)> = Vec::new();
    let put = |merged: &mut Vec<(String, Map<String, Value>)>, provider: String, value: Map<String, Value>| match merged
        .iter_mut()
        .find(|(p, _)| *p == provider)
    {
        Some(slot) => slot.1 = value,
        None => merged.push((provider, value)),
    };
    let list = |value: &Value| -> Vec<Value> {
        value
            .as_array()
            .map(|a| a.iter().take(8).cloned().collect())
            .unwrap_or_default()
    };
    for item in list(previous) {
        if let Some(value) = parsed(&item, now, freshness_s) {
            let provider = value["provider"].as_str().unwrap_or_default().to_string();
            put(&mut merged, provider, value);
        }
    }
    for item in list(incoming) {
        let Some(value) = parsed(&item, now, freshness_s) else {
            continue;
        };
        let provider = value["provider"].as_str().unwrap_or_default().to_string();
        let old = merged.iter().find(|(p, _)| *p == provider).map(|(_, v)| v.clone());
        let status = |v: &Map<String, Value>| {
            v.get("availability")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        if let Some(old) = &old {
            let permanent = matches!(
                value.get("reason").and_then(Value::as_str),
                Some("collection_disabled" | "login_required" | "executor_disabled")
            );
            if status(&value) == "unavailable" && status(old) == "available" && !permanent {
                continue;
            }
            if status(old) == "available" && status(&value) == "available" {
                let newer = value.get("observed_at").and_then(parse_stamp);
                let older = old.get("observed_at").and_then(parse_stamp);
                if let (Some(newer), Some(older)) = (newer, older)
                    && newer < older
                {
                    continue;
                }
            }
        }
        put(&mut merged, provider, value);
    }
    PROVIDERS
        .iter()
        .filter_map(|name| {
            merged
                .iter()
                .find(|(p, _)| p == name)
                .map(|(_, v)| Value::Object(v.clone()))
        })
        .collect()
}

/// `int(value)` of a reported token count: a non-negative finite number (a bool is not one), a float cut toward zero.
/// A count past `i64` is clamped to its largest value; Python's integers do not end, and no job reports that many.
fn token_count(value: &Value) -> Option<i64> {
    let number = value.as_number()?;
    if let Some(n) = number.as_i64() {
        return (n >= 0).then_some(n);
    }
    let float = number.as_f64().filter(|f| f.is_finite() && *f >= 0.0)?;
    Some(if float >= i64::MAX as f64 {
        i64::MAX
    } else {
        float as i64
    })
}

/// The running sum of reported costs as Python keeps it: `total.get("cost_usd", 0) + cost` stays an `int` while every
/// cost was one (`3`, not `3.0`) and becomes a `float` with the first float. An integer sum that would leave `i64`
/// continues as a float, where Python would grow its integer.
#[derive(Debug, Clone, Copy)]
enum Cost {
    Int(i64),
    Float(f64),
}

impl Cost {
    fn plus(self, cost: &serde_json::Number) -> Cost {
        let as_float = cost.as_f64().unwrap_or(0.0);
        match (self, cost.as_i64()) {
            (Cost::Int(sum), Some(n)) => sum.checked_add(n).map_or(Cost::Float(sum as f64 + n as f64), Cost::Int),
            (Cost::Int(sum), None) => Cost::Float(sum as f64 + as_float),
            (Cost::Float(sum), _) => Cost::Float(sum + as_float),
        }
    }

    fn to_value(self) -> Value {
        match self {
            Cost::Int(n) => json!(n),
            Cost::Float(f) => json!(f),
        }
    }
}

/// `Management.usage(projects)`: the owner's account observations per worker, and task token totals per harness.
///
/// `projects` limits the answer to workers and jobs of those projects (a brain's scope). `completions` is the `data`
/// of every `job.succeeded` and `job.failed` event, each counted once: they are immutable, so a retried job appears
/// once per attempt. Tokens and provider-reported costs are observations, not subscription limits.
pub fn usage(
    view: &dyn View,
    _config: &Config,
    now: TsUs,
    projects: Option<&[String]>,
    completions: &[Map<String, Value>],
) -> Value {
    let allowed: Option<BTreeSet<&String>> = projects.map(|p| p.iter().collect());
    let mut accounts: Vec<Value> = Vec::new();
    for worker in view.workers() {
        let doc = worker.to_v1();
        let worker_id = worker.id().to_string();
        let advertised = doc.get("projects").map(strings).unwrap_or_default();
        if let Some(allowed) = &allowed
            && !advertised.iter().all(|p| allowed.contains(p))
        {
            continue;
        }
        let saved = view
            .setting(&format!("accounts:{worker_id}"))
            .unwrap_or_else(|| json!([]));
        let mut merged: Vec<Value> = merge_account_observations(&saved, &json!([]), now);
        for item in &mut merged {
            if let Value::Object(map) = item {
                map.insert("worker_id".to_string(), json!(worker_id));
            }
        }
        if merged.is_empty() {
            let harnesses = doc.get("harnesses").map(strings).unwrap_or_default();
            merged = harnesses
                .into_iter()
                .map(|h| {
                    json!({"provider": h, "worker_id": worker_id, "observed_at": null, "availability": "unavailable",
                        "limits": [], "reason": "No supported account-limit observation has been received"})
                })
                .collect();
        }
        accounts.extend(merged);
    }
    let mut totals: Vec<(String, Map<String, Value>, Option<Cost>)> = PROVIDERS
        .iter()
        .map(|h| {
            let mut m = Map::new();
            m.insert("harness".to_string(), json!(h));
            for key in ["input_tokens", "output_tokens", "jobs", "observed_jobs"] {
                m.insert(key.to_string(), json!(0));
            }
            (h.to_string(), m, None)
        })
        .collect();
    for event in completions {
        let job = event.get("job_id").and_then(Value::as_str).and_then(|id| view.step(id));
        if let Some(allowed) = &allowed {
            let project = job.as_ref().and_then(|j| j.project.as_deref().map(str::to_string));
            if !project.as_ref().is_some_and(|p| allowed.contains(p)) {
                continue;
            }
        }
        // v1: `event.get("harness") or job.get("harness")`. A truthy event harness is the one used, and an event whose
        // harness is not a name in the totals is skipped; the job's harness is not a fallback for it.
        let harness = match event.get("harness").filter(|h| crate::entities::run::truthy(h)) {
            Some(Value::String(name)) => Some(name.clone()),
            Some(_) => None,
            None => job.as_ref().and_then(|j| j.harness.as_deref().map(str::to_string)),
        };
        let Some(slot) = harness.and_then(|h| totals.iter_mut().find(|(name, ..)| *name == h)) else {
            continue;
        };
        // Counts do not wrap: a total past `i64` stays at its largest value.
        let bump = |m: &mut Map<String, Value>, key: &str, by: i64| {
            let now = m.get(key).and_then(Value::as_i64).unwrap_or(0);
            m.insert(key.to_string(), json!(now.saturating_add(by)));
        };
        bump(&mut slot.1, "jobs", 1);
        let Some(usage) = event.get("usage").and_then(Value::as_object) else {
            continue;
        };
        if usage.contains_key("input_tokens") || usage.contains_key("output_tokens") {
            bump(&mut slot.1, "observed_jobs", 1);
            for key in ["input_tokens", "output_tokens"] {
                if let Some(n) = usage.get(key).and_then(token_count) {
                    bump(&mut slot.1, key, n);
                }
            }
            if let Some(cost) = usage
                .get("cost_usd")
                .and_then(Value::as_number)
                .filter(|n| n.as_f64().is_some_and(|f| f.is_finite() && f >= 0.0))
            {
                slot.2 = Some(slot.2.unwrap_or(Cost::Int(0)).plus(cost));
            }
        }
    }
    let totals: Vec<Value> = totals
        .into_iter()
        .map(|(_, mut m, cost)| {
            if let Some(cost) = cost {
                m.insert("cost_usd".to_string(), cost.to_value());
            }
            Value::Object(m)
        })
        .collect();
    json!({"accounts": accounts, "totals": totals, "observed_at": v1_timestamp(now),
        "note": "Task tokens and provider-reported costs are observations, not subscription remaining limits."})
}

#[cfg(test)]
mod tests {
    use kordlet_types::TsUs;
    use serde_json::json;

    use super::*;
    use crate::entities::step::Step;
    use crate::projects::testing::{START, World, obj};

    fn at(seconds: i64) -> TsUs {
        TsUs(START + seconds * 1_000_000)
    }

    fn stamp(seconds: i64) -> String {
        v1_timestamp(at(seconds))
    }

    fn reading(observed: i64, reset: Option<i64>) -> Value {
        let reset = reset.map_or(Value::Null, |r| json!(at(r).0 / 1_000_000));
        json!({"provider": "claude", "availability": "available", "observed_at": stamp(observed),
            "source": "harness_stream", "limits": [{"name": "five_hour", "used_percent": 82, "reset_at": reset}]})
    }

    fn poll(observed: i64, reason: &str) -> Value {
        json!({"provider": "claude", "availability": "unavailable", "observed_at": stamp(observed), "reason": reason})
    }

    #[test]
    fn an_unavailable_poll_does_not_erase_or_refresh_a_stream_observation() {
        let held = reading(-100, Some(5000));
        let merged = merge_account_observations(
            &json!([held.clone()]),
            &json!([poll(0, "no_supported_account_reader_configured")]),
            at(0),
        );
        assert_eq!(merged[0]["availability"], json!("available"));
        assert_eq!(merged[0]["observed_at"], held["observed_at"]);
        assert_eq!(merged[0]["fresh_until"], json!(stamp(800)));
        let expired = merge_account_observations(&json!([held.clone()]), &json!([]), at(801));
        assert_eq!(expired[0]["availability"], json!("unavailable"));
        assert_eq!(expired[0]["last_observed_at"], held["observed_at"]);
        assert_eq!(expired[0]["reason"], json!("cached_account_observation_expired"));
        assert_eq!(expired[0]["source"], json!("harness_stream"));
        assert!(expired[0].get("limits").is_none());
        // A window that has already reset is not current, whatever its age.
        let reset = reading(-100, Some(-1));
        assert_eq!(
            merge_account_observations(&json!([reset]), &json!([]), at(0))[0]["availability"],
            json!("unavailable")
        );
    }

    #[test]
    fn a_permanent_reason_replaces_a_reading_and_a_newer_reading_wins() {
        let held = json!([reading(-100, Some(5000))]);
        for reason in ["collection_disabled", "login_required", "executor_disabled"] {
            let merged = merge_account_observations(&held, &json!([poll(0, reason)]), at(0));
            assert_eq!(merged[0]["availability"], json!("unavailable"), "{reason}");
            assert_eq!(merged[0]["reason"], json!(reason));
        }
        let older = merge_account_observations(&held, &json!([reading(-200, Some(5000))]), at(0));
        assert_eq!(older[0]["observed_at"], json!(stamp(-100)));
        let newer = merge_account_observations(&held, &json!([reading(-50, Some(5000))]), at(0));
        assert_eq!(newer[0]["observed_at"], json!(stamp(-50)));
        // An observation from the future, an unknown provider and a reading without limits are dropped.
        let junk = json!([reading(500, None), {"provider": "other", "availability": "unavailable", "observed_at": stamp(0)},
            {"provider": "codex", "availability": "available", "observed_at": stamp(0), "limits": []}, "x"]);
        assert_eq!(
            merge_account_observations(&json!([]), &junk, at(0)),
            Vec::<Value>::new()
        );
    }

    #[test]
    fn the_merged_list_is_codex_then_claude_one_each_and_bounded() {
        let codex = json!({"provider": "codex", "availability": "available", "observed_at": stamp(-1),
            "limits": [{"name": "week", "used_percent": 1}]});
        let many: Vec<Value> = std::iter::repeat_n(reading(-1, None), 8)
            .chain([codex.clone()])
            .collect();
        // The ninth entry is past the bound of eight.
        let merged = merge_account_observations(&json!([]), &Value::Array(many), at(0));
        assert_eq!(merged.len(), 1);
        let both = merge_account_observations(&json!([reading(-1, None)]), &json!([codex]), at(0));
        let providers: Vec<&str> = both.iter().filter_map(|v| v["provider"].as_str()).collect();
        assert_eq!(providers, ["codex", "claude"]);
        assert_eq!(
            merge_account_observations(&json!(null), &json!(null), at(0)),
            Vec::<Value>::new()
        );
    }

    fn totals_of(completions: &[Map<String, Value>]) -> Vec<Value> {
        let mut world = World::new(json!({"projects": {}}));
        let step = Step::from_v1(
            &json!({"id": "j1", "run_id": "r", "project": "demo", "harness": "codex", "status": "succeeded"}),
        )
        .expect("a step");
        world.view.put(&step);
        usage(&world.view, &world.config, world.now, None, completions)["totals"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    #[test]
    fn a_cost_total_is_an_integer_until_a_cost_is_a_float_as_python_sums_it() {
        let cost = |c: Value| obj(json!({"job_id": "j1", "usage": {"input_tokens": 1, "cost_usd": c}}));
        let first = totals_of(&[cost(json!(1)), cost(json!(2))]);
        assert_eq!(first[0]["cost_usd"].to_string(), "3");
        let mixed = totals_of(&[cost(json!(1)), cost(json!(0.5)), cost(json!(2))]);
        assert_eq!(mixed[0]["cost_usd"].to_string(), "3.5");
        // A float with no fraction is still a float.
        let whole = totals_of(&[cost(json!(1.0)), cost(json!(2))]);
        assert_eq!(whole[0]["cost_usd"].to_string(), "3.0");
        // A zero cost still reports the key; a refused one (negative, bool, text) does not.
        assert_eq!(totals_of(&[cost(json!(0))])[0]["cost_usd"].to_string(), "0");
        for refused in [json!(-1), json!(true), json!("1"), json!(null)] {
            assert_eq!(
                totals_of(&[cost(refused.clone())])[0].get("cost_usd"),
                None,
                "{refused}"
            );
        }
        // An integer sum that would leave i64 goes on as a float rather than wrapping.
        let huge = totals_of(&[cost(json!(i64::MAX)), cost(json!(i64::MAX))]);
        assert!(huge[0]["cost_usd"].as_f64().is_some_and(|f| f > 1.0e19));
    }

    #[test]
    fn an_event_harness_that_is_set_is_the_one_used_and_never_falls_back_to_the_job() {
        let event = |harness: Value| obj(json!({"job_id": "j1", "harness": harness, "usage": {"input_tokens": 5}}));
        // The job ran as codex. A truthy harness that is not a name in the totals skips the event, as v1 does.
        for skipped in [
            json!(7),
            json!(["codex"]),
            json!({"codex": 1}),
            json!("Codex"),
            json!("gemini"),
        ] {
            let totals = totals_of(&[event(skipped.clone())]);
            assert_eq!(
                (totals[0]["jobs"].clone(), totals[1]["jobs"].clone()),
                (json!(0), json!(0)),
                "{skipped}"
            );
        }
        // A falsy one, or none, takes the job's.
        for unset in [json!(null), json!(""), json!(0), json!(false)] {
            assert_eq!(totals_of(&[event(unset.clone())])[0]["jobs"], json!(1), "{unset}");
        }
        assert_eq!(totals_of(&[event(json!("claude"))])[1]["jobs"], json!(1));
    }

    #[test]
    fn huge_token_counts_clamp_instead_of_wrapping() {
        let big = |n: Value| obj(json!({"job_id": "j1", "usage": {"input_tokens": n, "output_tokens": 1}}));
        let totals = totals_of(&[big(json!(u64::MAX)), big(json!(1.0e30)), big(json!(5))]);
        assert_eq!(totals[0]["input_tokens"], json!(i64::MAX));
        assert_eq!(totals[0]["output_tokens"], json!(3));
        // Exact below the float limit: an integer count keeps every digit, a float is cut toward zero.
        let exact = totals_of(&[big(json!(9_007_199_254_740_993_i64)), big(json!(2.9))]);
        assert_eq!(exact[0]["input_tokens"], json!(9_007_199_254_740_995_i64));
    }

    #[test]
    fn usage_lists_accounts_per_worker_and_totals_what_completed_jobs_report() {
        let mut world = World::new(json!({"projects": {}}));
        world.worker("w1", &["demo"], &["codex", "claude"]);
        world.worker("w2", &["other"], &["codex"]);
        world.view.put_setting("accounts:w1", json!([reading(-10, None)]));
        for (id, project, harness) in [
            ("j1", "demo", "codex"),
            ("j2", "demo", "claude"),
            ("j3", "other", "codex"),
        ] {
            let step = Step::from_v1(
                &json!({"id": id, "run_id": "r", "project": project, "harness": harness, "status": "succeeded"}),
            )
            .expect("a step");
            world.view.put(&step);
        }
        let completions = vec![
            obj(json!({"job_id": "j1", "usage": {"input_tokens": 100, "output_tokens": 20.9, "cost_usd": 0.5}})),
            obj(json!({"job_id": "j1", "harness": "claude", "usage": {"input_tokens": 7}})),
            obj(json!({"job_id": "j2", "usage": {"input_tokens": -5, "output_tokens": true, "cost_usd": -1}})),
            obj(json!({"job_id": "j3", "usage": {"input_tokens": 1000}})),
            obj(json!({"job_id": "j1"})),
            obj(json!({"job_id": "missing", "harness": "codex", "usage": {"output_tokens": 3}})),
            obj(json!({"job_id": "j1", "harness": "other", "usage": {"input_tokens": 1}})),
        ];
        let all = usage(&world.view, &world.config, world.now, None, &completions);
        let accounts = all["accounts"].as_array().cloned().unwrap_or_default();
        assert_eq!(accounts.len(), 2);
        assert_eq!(accounts[0]["worker_id"], json!("w1"));
        assert_eq!(accounts[0]["availability"], json!("available"));
        assert_eq!(
            accounts[1]["reason"],
            json!("No supported account-limit observation has been received")
        );
        assert_eq!(accounts[1]["observed_at"], json!(null));
        let totals = all["totals"].as_array().cloned().unwrap_or_default();
        assert_eq!(
            totals[0],
            json!({"harness": "codex", "input_tokens": 1100, "output_tokens": 23, "jobs": 4,
            "observed_jobs": 3, "cost_usd": 0.5})
        );
        assert_eq!(
            totals[1],
            json!({"harness": "claude", "input_tokens": 7, "output_tokens": 0, "jobs": 2,
            "observed_jobs": 2})
        );
        assert_eq!(all["observed_at"], json!(stamp(0)));
        assert!(
            all["note"]
                .as_str()
                .unwrap_or_default()
                .contains("not subscription remaining limits")
        );
        // A brain's scope: only workers all of whose projects it may see, and jobs of those projects.
        let scoped = usage(
            &world.view,
            &world.config,
            world.now,
            Some(&["demo".to_string()]),
            &completions,
        );
        let workers: Vec<&str> = scoped["accounts"]
            .as_array()
            .map(|a| a.iter().filter_map(|v| v["worker_id"].as_str()).collect())
            .unwrap_or_default();
        assert_eq!(workers, ["w1"]);
        assert_eq!(scoped["totals"][0]["input_tokens"], json!(100));
        assert_eq!(scoped["totals"][0]["jobs"], json!(2));
        let none = usage(&world.view, &world.config, world.now, Some(&[]), &completions);
        assert_eq!(none["accounts"], json!([]));
        assert_eq!(none["totals"][0]["jobs"], json!(0));
    }
}

#[cfg(test)]
mod property_tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;
    use crate::projects::testing::START;

    fn arb_observation() -> impl Strategy<Value = Value> {
        (
            prop::sample::select(vec!["codex", "claude", "gemini"]),
            prop::sample::select(vec!["available", "unavailable"]),
            -4000i64..400,
            prop::option::of(-4000i64..8000),
            prop::sample::select(vec!["", "collection_disabled", "login_required", "no_reader"]),
        )
            .prop_map(|(provider, availability, observed, reset, reason)| {
                let stamp = v1_timestamp(TsUs(START + observed * 1_000_000));
                let reset = reset.map_or(Value::Null, |r| json!(START / 1_000_000 + r));
                json!({"provider": provider, "availability": availability, "observed_at": stamp, "reason": reason,
                    "limits": [{"name": "w", "used_percent": 5, "reset_at": reset}]})
            })
    }

    proptest! {
        #[test]
        fn a_merge_lists_codex_then_claude_once_each_and_only_current_readings_as_available(
            previous in prop::collection::vec(arb_observation(), 0..6),
            incoming in prop::collection::vec(arb_observation(), 0..6),
        ) {
            let now = TsUs(START);
            let merged = merge_account_observations(&json!(previous), &json!(incoming), now);
            let providers: Vec<&str> = merged.iter().filter_map(|v| v["provider"].as_str()).collect();
            prop_assert!(providers == ["codex"] || providers == ["claude"] || providers == ["codex", "claude"] || providers.is_empty());
            for item in &merged {
                if item["availability"] == json!("available") {
                    let until = item["fresh_until"].as_str().and_then(parse_iso).expect("a freshness time");
                    prop_assert!(until.0 > now.0, "an available reading must still be current");
                    let observed = item["observed_at"].as_str().and_then(parse_iso).expect("an observation time");
                    prop_assert!(until.0 - observed.0 <= 900_000_000 + 1);
                }
            }
        }

        #[test]
        fn any_json_is_merged_without_panicking(a in crate::projects::testing::arb_json(), b in crate::projects::testing::arb_json()) {
            let merged = merge_account_observations(&a, &b, TsUs(START));
            prop_assert!(merged.len() <= 2);
        }
    }
}
