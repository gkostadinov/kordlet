//! Admission of a case (`ARCHITECTURE.md` 7.6, P7-03). This file is a frozen safety surface.
//!
//! A replay case's oracle is the accepted commit's tests, split into fail-to-pass and pass-to-pass. It is valid only
//! when the accepted output passes every check and the base fails at least one fail-to-pass check; otherwise the case
//! is regression-only. A check whose three runs on the accepted output disagree is flaky and removed. The task text
//! must not contain the accepted diff (a leak), and the case's as-of time must precede the card's completion.

/// One check of an oracle, with its results.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckResult {
    pub name: String,
    pub fail_to_pass: bool,
    /// Three runs on the accepted output.
    pub accepted_runs: [bool; 3],
    pub base_passed: bool,
}

/// What admission decided.
#[derive(Debug, Clone, PartialEq)]
pub enum Admission {
    Admitted { checks: Vec<String> },
    RegressionOnly { checks: Vec<String> },
    Refused(String),
}

/// Admits a replay case.
pub fn admit(
    checks: &[CheckResult],
    task_text: &str,
    accepted_diff_lines: &[String],
    as_of_us: i64,
    completed_us: i64,
) -> Admission {
    if as_of_us >= completed_us {
        return Admission::Refused("the as-of time does not precede completion".into());
    }
    if accepted_diff_lines
        .iter()
        .any(|l| l.trim().len() >= 20 && task_text.contains(l.trim()))
    {
        return Admission::Refused("the task text contains the accepted diff".into());
    }
    let stable: Vec<&CheckResult> = checks
        .iter()
        .filter(|c| c.accepted_runs.iter().all(|r| *r == c.accepted_runs[0]))
        .collect();
    if stable.iter().any(|c| !c.accepted_runs[0]) {
        return Admission::Refused("the accepted output fails its own oracle".into());
    }
    let names: Vec<String> = stable.iter().map(|c| c.name.clone()).collect();
    if names.is_empty() {
        return Admission::Refused("no stable check".into());
    }
    if stable.iter().any(|c| c.fail_to_pass && !c.base_passed) {
        Admission::Admitted { checks: names }
    } else {
        Admission::RegressionOnly { checks: names }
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

    fn check(name: &str, f2p: bool, runs: [bool; 3], base: bool) -> CheckResult {
        CheckResult {
            name: name.into(),
            fail_to_pass: f2p,
            accepted_runs: runs,
            base_passed: base,
        }
    }

    #[test]
    fn oracles_are_valid_flaky_checks_are_removed_and_leaks_refused() {
        let checks = [
            check("t_new", true, [true; 3], false),
            check("t_old", false, [true; 3], true),
            check("t_flaky", false, [true, false, true], true),
        ];
        match admit(&checks, "Add a CSV export", &[], 1, 2) {
            Admission::Admitted { checks } => assert_eq!(checks, ["t_new", "t_old"], "the flaky check is gone"),
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            admit(&[check("t", true, [true; 3], true)], "x", &[], 1, 2),
            Admission::RegressionOnly { .. }
        ));
        let diff = vec!["+    return csv.writer(stream).writerows(rows)".to_string()];
        let leaky = "Add export; hint: +    return csv.writer(stream).writerows(rows)";
        assert!(matches!(admit(&checks, leaky, &diff, 1, 2), Admission::Refused(_)));
        assert!(matches!(admit(&checks, "x", &[], 3, 2), Admission::Refused(_)));
    }
}
