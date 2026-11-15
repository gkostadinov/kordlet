//! `kordlet eval report`: what the eval plane decided, per scope: proposals, decisions, the median time from a
//! proposal to its decision, the stored power curve with the cases at which it reaches the power target, and the
//! cases the gate needs before it decides (with the days until the gate window holds them). Read from the eval
//! directory on this host.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::ArgMatches;
use kordlet_eval::store::{EvalStore, ScopeReport};

/// The report as text.
pub fn render(rows: &[ScopeReport]) -> String {
    if rows.is_empty() {
        return "No proposals yet.".to_string();
    }
    let mut out = String::new();
    for r in rows {
        let wait = r.median_decision_s.map_or_else(
            || "no decision yet".to_string(),
            |s| format!("median {:.0} min to a decision", s / 60.0),
        );
        out.push_str(&format!(
            "{}: {} proposed, {} decided, {} passed; {wait}\n",
            r.scope, r.proposed, r.decided, r.passed
        ));
        if !r.power_curve.is_empty() {
            let points: Vec<String> = r
                .power_curve
                .iter()
                .map(|(n, p)| format!("{n} cases: {:.0}%", p * 100.0))
                .collect();
            out.push_str(&format!("  power: {}\n", points.join(", ")));
            let d = kordlet_api::v2::learning::decision_report(r);
            let target = kordlet_eval::gate::POWER_TARGET * 100.0;
            out.push_str(&match d.cases_for_power {
                Some(n) => format!("  {target:.0}% power at {n} cases\n"),
                None => format!("  no stored point reaches {target:.0}% power\n"),
            });
        }
        if let Some(o) = &r.observed {
            out.push_str(&format!(
                "  {}: {} cases ({} dev, {} gate, {} sealed)\n",
                o.mode, o.cases, o.dev, o.gate, o.sealed
            ));
            let when = match o.est_days_to_decision {
                Some(d) if d <= 0.0 => "enough for a decision now".to_string(),
                Some(d) => format!("about {d:.0} days to a decision"),
                None => "more than the window holds".to_string(),
            };
            out.push_str(&format!(
                "  {:.1} replay cases per 28 days; the gate needs {}, {when}\n",
                o.replay_per_window, o.min_cases
            ));
        }
    }
    out
}

/// Runs `kordlet eval report`.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let dir = matches
        .get_one::<PathBuf>("eval-dir")
        .cloned()
        .or_else(|| std::env::var_os("KORDLET_EVAL_DIR").map(PathBuf::from));
    let Some(dir) = dir else {
        eprintln!("kordlet eval report: pass --eval-dir or set KORDLET_EVAL_DIR");
        return ExitCode::from(2);
    };
    if !dir.join(kordlet_eval::store::DB_FILE).exists() {
        eprintln!("kordlet eval report: no eval.db in that directory");
        return ExitCode::FAILURE;
    }
    let store = match EvalStore::open_read_only(&dir) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("kordlet eval report: {e}");
            return ExitCode::FAILURE;
        }
    };
    match store.report() {
        Ok(rows) if matches.get_flag("json") => {
            println!("{}", serde_json::to_string_pretty(&rows).unwrap_or_default());
            ExitCode::SUCCESS
        }
        Ok(rows) => {
            print!("{}", render(&rows));
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("kordlet eval report: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_report_reads_naturally() {
        let rows = vec![ScopeReport {
            scope: "project:demo".into(),
            proposed: 3,
            decided: 2,
            passed: 1,
            median_decision_s: Some(5400.0),
            power_curve: vec![(20, 0.5)],
            observed: None,
        }];
        let text = render(&rows);
        assert!(text.contains("project:demo: 3 proposed, 2 decided, 1 passed; median 90 min to a decision"));
        assert!(text.contains("power: 20 cases: 50%"));
        assert!(text.contains("no stored point reaches 80% power"), "{text}");
        let mut reaching = rows[0].clone();
        reaching.power_curve = vec![(20, 0.5), (60, 0.9)];
        assert!(render(&[reaching]).contains("80% power at 60 cases"));
        assert_eq!(render(&[]), "No proposals yet.");
        let observed = vec![ScopeReport {
            scope: "project:demo".into(),
            proposed: 0,
            decided: 0,
            passed: 0,
            median_decision_s: None,
            power_curve: Vec::new(),
            observed: Some(kordlet_eval::store::Observed {
                mode: "observe".into(),
                cases: 12,
                dev: 9,
                gate: 2,
                sealed: 1,
                replay_per_window: 4.0,
                min_cases: 12,
                est_days_to_decision: None,
                ..Default::default()
            }),
        }];
        let text = render(&observed);
        assert!(text.contains("observe: 12 cases (9 dev, 2 gate, 1 sealed)"), "{text}");
        assert!(text.contains("4.0 replay cases per 28 days; the gate needs 12, more than the window holds"));
    }
}
