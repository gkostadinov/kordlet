//! `kordlet eval report`: what the eval plane decided, per scope: proposals, decisions, the median time from a
//! proposal to its decision, and the stored power curve. Read from the eval directory on this host.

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
    let store = match EvalStore::open(
        &dir,
        kordlet_eval::modes::Custody::SharedUser,
        kordlet_eval::isolation::IsolationLevel::SandboxOnly,
    ) {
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
        }];
        let text = render(&rows);
        assert!(text.contains("project:demo: 3 proposed, 2 decided, 1 passed; median 90 min to a decision"));
        assert!(text.contains("power: 20 cases: 50%"));
        assert_eq!(render(&[]), "No proposals yet.");
    }
}
