//! Corpus cases and their oracles (`ARCHITECTURE.md` 7.6, P7-03). This file is a frozen safety surface.
//!
//! A finished card becomes a [`CardRecord`] (its redacted, folded facts: task, base and accepted commits, the steps
//! and their verdicts) and [`build_cases`] turns it into [`EvalCase`]s: a `replay.implement` case for accepted work
//! with a known base and accepted commit, one `review.hindsight` case per review verdict, and a `decision.recovery`
//! case when the card needed a retry or a repair. [`assess`] decides admission: the leak scan and the as-of rule of
//! [`super::admit::admit`] run for every replay case; the oracle itself is valid only once the verifier lane
//! (P7-04) has measured it (three runs on the accepted output, one on the base) and written those measurements as
//! the card's `oracle_checks`; until then a replay case is `pending`, never admitted on trust.
//!
//! The oracle of a replay case is an [`OracleBundle`]: the accepted commit's test files (from the files the accepted
//! work changed) and its checks under opaque ids, so a check result never names the test it came from. A bundle is
//! hidden material: the caller stores a dev case's bundle where the improver may read it and a gate or sealed
//! case's only in the hidden directories (`crate::store::EvalStore::hide_oracle`); [`EvalCase`] itself never
//! carries the oracle.

use serde::Serialize;
use serde_json::{Value, json};

use super::admit::{Admission, CheckResult, admit};

/// A value v1 (or an older record) may not have: never guessed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Field<T> {
    Known(T),
    #[serde(serialize_with = "unknown")]
    Unknown,
}

fn unknown<S: serde::Serializer>(s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str("unknown")
}

impl<T> Field<T> {
    pub fn from_option(v: Option<T>) -> Field<T> {
        v.map_or(Field::Unknown, Field::Known)
    }

    pub fn known(&self) -> Option<&T> {
        match self {
            Field::Known(v) => Some(v),
            Field::Unknown => None,
        }
    }
}

/// One step of a finished card, as the corpus needs it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StepRecord {
    pub id: String,
    pub stage: String,
    pub status: String,
    /// A review that asked for changes: `findings`, never a failure.
    pub findings: bool,
    /// A review that approved.
    pub approved: bool,
    /// The failure code of a failed step, if it names one.
    pub failure: Option<String>,
    pub cycle: u64,
    pub started_us: Option<i64>,
    pub minutes: Option<f64>,
}

/// The facts of one finished card, from the redacted journal view.
#[derive(Debug, Clone, PartialEq)]
pub struct CardRecord {
    pub card_id: String,
    pub run_id: String,
    pub project: Field<String>,
    pub executor: Field<String>,
    /// `completed`, `failed`, `cancelled` or `blocked`.
    pub status: String,
    pub task: String,
    pub created_us: Field<i64>,
    pub closed_us: i64,
    pub base: Field<String>,
    pub accepted: Field<String>,
    pub changed_files: Vec<String>,
    /// Lines of the accepted diff, when the record kept them (the leak scan's input).
    pub accepted_diff: Vec<String>,
    /// The verifier lane's measurements of the oracle, empty until it ran.
    pub checks: Vec<CheckResult>,
    pub steps: Vec<StepRecord>,
    /// The kit the card ran under: `v1-builtin` for imported history.
    pub kit: String,
    pub imported: bool,
    /// Owner actions on the card (`retry`, `repair`).
    pub owner_touches: Vec<String>,
}

/// What kind of case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum CaseKind {
    #[serde(rename = "replay.implement")]
    ReplayImplement,
    #[serde(rename = "review.hindsight")]
    ReviewHindsight,
    #[serde(rename = "decision.recovery")]
    DecisionRecovery,
}

impl CaseKind {
    pub fn as_str(self) -> &'static str {
        match self {
            CaseKind::ReplayImplement => "replay.implement",
            CaseKind::ReviewHindsight => "review.hindsight",
            CaseKind::DecisionRecovery => "decision.recovery",
        }
    }
}

/// Where a case came from.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Origin {
    pub card: String,
    pub run: String,
    pub step: Option<String>,
}

/// Where a replay starts.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Base {
    pub commit: Field<String>,
    pub as_of_us: Field<i64>,
    pub toolchain: Field<String>,
}

/// What is known about the outcome.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Labels {
    /// The card's end: `completed`, `failed`, ...; for a review case `findings` or `approved`.
    pub outcome: String,
    pub kit: String,
    /// Evidence tier of the label (`E1` machine-verified, `E2` owner action).
    pub tier: String,
}

/// One past unit of work made replayable or re-decidable (`ARCHITECTURE.md` 7.6). Never carries its oracle.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EvalCase {
    pub id: String,
    pub scope: String,
    pub kind: CaseKind,
    pub origin: Origin,
    pub base: Base,
    pub task: String,
    pub labels: Labels,
    pub executor: Field<String>,
    pub closed_us: i64,
}

/// What admission decided for a case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaseState {
    Admitted,
    RegressionOnly,
    /// Its oracle awaits the verifier lane.
    Pending(String),
    Refused(String),
}

impl CaseState {
    pub fn as_str(&self) -> &'static str {
        match self {
            CaseState::Admitted => "admitted",
            CaseState::RegressionOnly => "regression_only",
            CaseState::Pending(_) => "pending",
            CaseState::Refused(_) => "refused",
        }
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            CaseState::Pending(r) | CaseState::Refused(r) => Some(r),
            _ => None,
        }
    }
}

/// The kit scope of a card: `project:<id>` when the project name is a valid scope name, else `global`.
pub fn scope_of(card: &CardRecord) -> String {
    match card.project.known() {
        Some(p) => {
            let s = format!("project:{p}");
            if kordlet_domain::command::kit::scope_layer(&s).is_some() {
                s
            } else {
                "global".to_string()
            }
        }
        None => "global".to_string(),
    }
}

/// Paired cases the gate needs in a scope (G0): 20 for layers 1 and 2, 12 for layers 3 and 4.
pub fn min_cases(scope: &str) -> u64 {
    match kordlet_domain::command::kit::scope_layer(scope) {
        Some(3 | 4) => 12,
        _ => 20,
    }
}

fn case_id(kind: CaseKind, card: &str, step: Option<&str>) -> String {
    let text = format!("{}\0{card}\0{}", kind.as_str(), step.unwrap_or(""));
    hex::encode(&kordlet_types::sha256(text.as_bytes())[..12])
}

/// The cases of one finished card.
pub fn build_cases(card: &CardRecord) -> Vec<EvalCase> {
    let scope = scope_of(card);
    let first_implement = card
        .steps
        .iter()
        .filter(|s| s.stage == "implement")
        .filter_map(|s| s.started_us)
        .min();
    let as_of = first_implement.or(card.created_us.known().copied());
    let make = |kind: CaseKind, step: Option<&StepRecord>, outcome: &str, tier: &str| EvalCase {
        id: case_id(kind, &card.card_id, step.map(|s| s.id.as_str())),
        scope: scope.clone(),
        kind,
        origin: Origin {
            card: card.card_id.clone(),
            run: card.run_id.clone(),
            step: step.map(|s| s.id.clone()),
        },
        base: Base {
            commit: card.base.clone(),
            as_of_us: Field::from_option(match step {
                Some(s) => s.started_us.or(as_of),
                None => as_of,
            }),
            toolchain: Field::Unknown,
        },
        task: card.task.clone(),
        labels: Labels {
            outcome: outcome.to_string(),
            kit: card.kit.clone(),
            tier: tier.to_string(),
        },
        executor: card.executor.clone(),
        closed_us: card.closed_us,
    };
    let mut out = Vec::new();
    let implemented = card
        .steps
        .iter()
        .any(|s| s.stage == "implement" && s.status == "succeeded");
    if card.status == "completed" && implemented && card.base.known().is_some() && card.accepted.known().is_some() {
        out.push(make(CaseKind::ReplayImplement, None, "completed", "E1"));
    }
    for s in card.steps.iter().filter(|s| s.stage == "review") {
        if s.findings || s.approved {
            let outcome = if s.findings { "findings" } else { "approved" };
            out.push(make(CaseKind::ReviewHindsight, Some(s), outcome, "E1"));
        }
    }
    let retried = card
        .steps
        .iter()
        .any(|s| matches!(s.status.as_str(), "failed" | "blocked") || s.cycle > 0);
    if retried || !card.owner_touches.is_empty() {
        let tier = if card.owner_touches.is_empty() { "E1" } else { "E2" };
        out.push(make(CaseKind::DecisionRecovery, None, &card.status, tier));
    }
    out
}

/// Admission of one case of `card`.
pub fn assess(case: &EvalCase, card: &CardRecord) -> CaseState {
    match case.kind {
        CaseKind::ReplayImplement => {
            let Some(as_of) = case.base.as_of_us.known().copied() else {
                return CaseState::Refused("the as-of time is unknown".into());
            };
            if card.checks.is_empty() {
                // The leak scan and the as-of rule do not need the measurements: run them on a stand-in check so a
                // leaking case is refused now rather than when the verifier lane gets to it.
                let stand_in = CheckResult {
                    name: "stand-in".into(),
                    fail_to_pass: true,
                    accepted_runs: [true; 3],
                    base_passed: false,
                };
                return match admit(&[stand_in], &case.task, &card.accepted_diff, as_of, card.closed_us) {
                    Admission::Refused(r) => CaseState::Refused(r),
                    _ => CaseState::Pending("the verifier lane has not measured the oracle".into()),
                };
            }
            match admit(&card.checks, &case.task, &card.accepted_diff, as_of, card.closed_us) {
                Admission::Admitted { .. } => CaseState::Admitted,
                Admission::RegressionOnly { .. } => CaseState::RegressionOnly,
                Admission::Refused(r) => CaseState::Refused(r),
            }
        }
        CaseKind::ReviewHindsight | CaseKind::DecisionRecovery => match case.base.as_of_us.known() {
            Some(t) if *t >= card.closed_us => CaseState::Refused("the as-of time does not precede completion".into()),
            _ => CaseState::Admitted,
        },
    }
}

/// Whether a path is a test file: under a test directory, or named like a test in the common ecosystems.
pub fn is_test_file(path: &str) -> bool {
    let p = path.replace('\\', "/");
    let mut parts: Vec<&str> = p.split('/').filter(|s| !s.is_empty()).collect();
    let Some(name) = parts.pop() else {
        return false;
    };
    if parts
        .iter()
        .any(|d| matches!(*d, "tests" | "test" | "__tests__" | "spec" | "specs"))
    {
        return true;
    }
    let (stem, ext) = name.rsplit_once('.').unwrap_or((name, ""));
    match ext {
        "py" => stem.starts_with("test_") || stem.ends_with("_test"),
        "go" | "rs" | "rb" | "exs" => stem.ends_with("_test") || stem.ends_with("_spec"),
        "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" => stem.ends_with(".test") || stem.ends_with(".spec"),
        "java" | "kt" | "swift" | "cs" => stem.ends_with("Test") || stem.ends_with("Tests"),
        _ => false,
    }
}

/// An oracle check under an opaque id.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OracleCheck {
    pub id: String,
    pub name: String,
    pub fail_to_pass: bool,
}

/// The hidden oracle of a replay case: what the verifier lane runs against a candidate's output.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OracleBundle {
    pub case_id: String,
    pub base: String,
    pub accepted: String,
    pub test_files: Vec<String>,
    pub checks: Vec<OracleCheck>,
    /// SHA-256 over the bundle's other fields.
    pub sha256: String,
}

impl OracleBundle {
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// The opaque id of a check: results keyed by it never name the test.
pub fn opaque_id(case_id: &str, check: &str) -> String {
    let text = format!("oracle-check\0{case_id}\0{check}");
    hex::encode(&kordlet_types::sha256(text.as_bytes())[..8])
}

/// The oracle bundle of a replay case: `None` for any other case, or when the base or accepted commit is unknown or
/// the accepted work changed no test file and no check was measured (nothing to run).
pub fn bundle(case: &EvalCase, card: &CardRecord) -> Option<OracleBundle> {
    if case.kind != CaseKind::ReplayImplement {
        return None;
    }
    let base = card.base.known()?.clone();
    let accepted = card.accepted.known()?.clone();
    let mut test_files: Vec<String> = card.changed_files.iter().filter(|f| is_test_file(f)).cloned().collect();
    test_files.sort();
    test_files.dedup();
    let stable = |c: &&CheckResult| c.accepted_runs.iter().all(|r| *r == c.accepted_runs[0]);
    let checks: Vec<OracleCheck> = card
        .checks
        .iter()
        .filter(stable)
        .map(|c| OracleCheck {
            id: opaque_id(&case.id, &c.name),
            name: c.name.clone(),
            fail_to_pass: c.fail_to_pass,
        })
        .collect();
    if test_files.is_empty() && checks.is_empty() {
        return None;
    }
    let body =
        json!({"case_id": case.id, "base": base, "accepted": accepted, "test_files": test_files, "checks": checks});
    let sha256 = hex::encode(kordlet_types::sha256(body.to_string().as_bytes()));
    Some(OracleBundle {
        case_id: case.id.clone(),
        base,
        accepted,
        test_files,
        checks,
        sha256,
    })
}

/// The verifier lane's measurements, as written on a card (`oracle_checks`): `[{name, fail_to_pass,
/// accepted_runs: [bool; 3], base_passed}]`. A malformed entry is skipped, never guessed.
pub fn checks_from(value: Option<&Value>) -> Vec<CheckResult> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|c| {
            let runs = c.get("accepted_runs")?.as_array()?;
            if runs.len() != 3 {
                return None;
            }
            let r = |i: usize| runs[i].as_bool();
            Some(CheckResult {
                name: c.get("name")?.as_str()?.to_string(),
                fail_to_pass: c.get("fail_to_pass")?.as_bool()?,
                accepted_runs: [r(0)?, r(1)?, r(2)?],
                base_passed: c.get("base_passed")?.as_bool()?,
            })
        })
        .collect()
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

    const DAY: i64 = 86_400_000_000;

    fn step(id: &str, stage: &str, status: &str) -> StepRecord {
        StepRecord {
            id: id.into(),
            stage: stage.into(),
            status: status.into(),
            findings: false,
            approved: false,
            failure: None,
            cycle: 0,
            started_us: Some(10 * DAY),
            minutes: Some(9.0),
        }
    }

    fn card(id: &str) -> CardRecord {
        let mut review = step(&format!("{id}-r"), "review", "succeeded");
        review.approved = true;
        CardRecord {
            card_id: id.into(),
            run_id: id.into(),
            project: Field::Known("demo".into()),
            executor: Field::Known("codex".into()),
            status: "completed".into(),
            task: "Add a CSV export to the report page".into(),
            created_us: Field::Known(9 * DAY),
            closed_us: 11 * DAY,
            base: Field::Known("a".repeat(40)),
            accepted: Field::Known("b".repeat(40)),
            changed_files: vec!["src/report.py".into(), "tests/test_report.py".into()],
            accepted_diff: vec!["+    return csv.writer(stream).writerows(rows)".into()],
            checks: Vec::new(),
            steps: vec![step(&format!("{id}-i"), "implement", "succeeded"), review],
            kit: "v1-builtin".into(),
            imported: true,
            owner_touches: Vec::new(),
        }
    }

    #[test]
    fn oracles_are_built_from_accepted_work_and_valid_only_once_measured() {
        let mut c = card("run-1");
        let cases = build_cases(&c);
        let kinds: Vec<CaseKind> = cases.iter().map(|x| x.kind).collect();
        assert_eq!(kinds, [CaseKind::ReplayImplement, CaseKind::ReviewHindsight]);
        let replay = &cases[0];
        assert_eq!(replay.scope, "project:demo");
        assert_eq!(min_cases(&replay.scope), 12);
        assert!(
            matches!(assess(replay, &c), CaseState::Pending(_)),
            "unmeasured is never admitted"
        );
        let b = bundle(replay, &c).unwrap();
        assert_eq!(
            b.test_files,
            ["tests/test_report.py"],
            "only the accepted commit's test files"
        );
        assert!(b.checks.is_empty());
        c.checks = checks_from(Some(&json!([
            {"name": "t_new", "fail_to_pass": true, "accepted_runs": [true, true, true], "base_passed": false},
            {"name": "t_old", "fail_to_pass": false, "accepted_runs": [true, true, true], "base_passed": true},
            {"name": "t_flaky", "fail_to_pass": false, "accepted_runs": [true, false, true], "base_passed": true},
            {"name": "bad", "fail_to_pass": true}
        ])));
        assert_eq!(c.checks.len(), 3, "a malformed measurement is skipped");
        assert_eq!(assess(replay, &c), CaseState::Admitted);
        let b = bundle(replay, &c).unwrap();
        let names: Vec<&str> = b.checks.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(names, ["t_new", "t_old"], "the flaky check is removed");
        assert!(
            b.checks.iter().all(|x| x.id.len() == 16 && !x.id.contains("t_")),
            "ids are opaque"
        );
        assert_eq!(b.sha256, bundle(replay, &c).unwrap().sha256, "deterministic");
        let case_json = serde_json::to_string(replay).unwrap();
        assert!(
            !case_json.contains("t_new") && !case_json.contains("test_report"),
            "a case never carries its oracle"
        );
        // A base that already passes every fail-to-pass check is regression-only.
        c.checks = checks_from(Some(&json!([
            {"name": "t", "fail_to_pass": true, "accepted_runs": [true, true, true], "base_passed": true}
        ])));
        assert_eq!(assess(replay, &c), CaseState::RegressionOnly);
    }

    #[test]
    fn no_task_text_contains_its_solution_and_as_of_precedes_completion() {
        let mut c = card("run-2");
        c.task = "Add export; hint: +    return csv.writer(stream).writerows(rows)".into();
        let replay = build_cases(&c).remove(0);
        assert!(
            matches!(assess(&replay, &c), CaseState::Refused(r) if r.contains("diff")),
            "leak refused unmeasured"
        );
        let mut late = card("run-3");
        late.steps[0].started_us = Some(12 * DAY);
        let replay = build_cases(&late).remove(0);
        assert!(
            matches!(assess(&replay, &late), CaseState::Refused(_)),
            "as-of after completion"
        );
        let mut unknown = card("run-4");
        unknown.base = Field::Unknown;
        assert!(
            build_cases(&unknown)
                .iter()
                .all(|x| x.kind != CaseKind::ReplayImplement),
            "no replay without a known base"
        );
        assert_eq!(serde_json::to_value(Field::<String>::Unknown).unwrap(), "unknown");
        for (path, test) in [
            ("tests/test_x.py", true),
            ("pkg/foo_test.go", true),
            ("web/a.spec.ts", true),
            ("src/FooTest.java", true),
            ("src/lib.rs", false),
            ("docs/testing.md", false),
        ] {
            assert_eq!(is_test_file(path), test, "{path}");
        }
    }
}
