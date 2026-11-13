//! The duplicate check of proposals (`ARCHITECTURE.md` 4.6, P4-12). Flag `PlanDedupe`.
//!
//! A brainstorm commit or a plan proposes items; each must say what was searched on the destination branch at its
//! current head. [`check`] then compares the proposal with the open and recently landed cards on the same target, by
//! normalised title and touch set. An explain record (`plan.dedupe{checked_head, searched, overlaps}`) is written
//! either way. A likely duplicate is created held, with its evidence and one owner action (start anyway, or
//! discard): Kordlet never discards anything itself.

use std::collections::BTreeSet;

use serde_json::{Value, json};

use crate::view::View;

/// How recently landed a card must be to count, in days.
pub const RECENT_DAYS: i64 = 30;
/// The title similarity (word overlap) at which two titles are a likely duplicate.
pub const TITLE_THRESHOLD: f64 = 0.6;
/// The weaker title similarity that, with most of the proposal's files already touched by the card, also holds it:
/// the same change under another name.
pub const TOUCH_TITLE_THRESHOLD: f64 = 0.25;

/// One proposed item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposal {
    pub project: String,
    pub target_branch: String,
    pub title: String,
    pub touch_set: Vec<String>,
    /// The destination head the proposer searched, and what it searched.
    pub checked_head: String,
    pub searched: Vec<String>,
}

/// A card the proposal overlaps.
#[derive(Debug, Clone, PartialEq)]
pub struct Overlap {
    pub card_id: String,
    pub title_similarity: f64,
    pub shared_files: Vec<String>,
}

/// What to do with the proposal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Start,
    /// Created held with the evidence and one owner action; never discarded by Kordlet.
    Hold,
}

fn words(title: &str) -> BTreeSet<String> {
    title
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 2)
        .map(str::to_string)
        .collect()
}

/// Word-overlap similarity of two titles (Jaccard on words longer than two letters).
pub fn similarity(a: &str, b: &str) -> f64 {
    let (a, b) = (words(a), words(b));
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    a.intersection(&b).count() as f64 / a.union(&b).count() as f64
}

fn s<'v>(v: &'v Value, key: &str) -> &'v str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

/// The open and recently landed cards on the proposal's target that it overlaps, by title or touch set.
pub fn check(view: &dyn View, proposal: &Proposal, now: kordlet_types::TsUs) -> Vec<Overlap> {
    let recent = now.0 - RECENT_DAYS * 86_400 * kordlet_types::TsUs::SECOND;
    let touch: BTreeSet<&str> = proposal.touch_set.iter().map(String::as_str).collect();
    let mut out = Vec::new();
    for d in view.query(
        "card_project",
        &[kordlet_types::IndexArg::from(proposal.project.as_str())],
    ) {
        let card = &d.doc;
        if !s(card, "deleted_at").is_empty() {
            continue;
        }
        let target = s(card, "target_branch");
        if !target.is_empty() && !proposal.target_branch.is_empty() && target != proposal.target_branch {
            continue;
        }
        if s(card, "lane") == "done" {
            let landed = kordlet_types::parse_rfc3339(s(card, "updated_at")).map_or(0, |t| t.0);
            if landed < recent {
                continue;
            }
        }
        let title_similarity = similarity(&proposal.title, s(card, "title"));
        let theirs: BTreeSet<&str> = card
            .get("touch_set")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let shared_files: Vec<String> = touch.intersection(&theirs).map(|f| f.to_string()).collect();
        if title_similarity >= TITLE_THRESHOLD || !shared_files.is_empty() {
            out.push(Overlap {
                card_id: d.id.clone(),
                title_similarity,
                shared_files,
            });
        }
    }
    out
}

/// The verdict and the explain record, written whether or not anything overlaps.
pub fn decide(proposal: &Proposal, overlaps: &[Overlap]) -> (Verdict, Value) {
    let files = proposal.touch_set.len().max(1);
    let likely = |o: &Overlap| {
        o.title_similarity >= TITLE_THRESHOLD
            || (o.title_similarity >= TOUCH_TITLE_THRESHOLD && o.shared_files.len() * 2 >= files)
    };
    let verdict = if overlaps.iter().any(likely) {
        Verdict::Hold
    } else {
        Verdict::Start
    };
    let explain = json!({"kind": "plan.dedupe", "checked_head": proposal.checked_head, "searched": proposal.searched,
        "overlaps": overlaps.iter().map(|o| json!({"card_id": o.card_id, "title_similarity": o.title_similarity,
            "shared_files": o.shared_files})).collect::<Vec<_>>(),
        "verdict": if verdict == Verdict::Hold { "hold" } else { "start" },
        "owner_actions": if verdict == Verdict::Hold { json!(["start_anyway", "discard"]) } else { json!([]) }});
    (verdict, explain)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sched::eligible::fixture;

    fn proposal(title: &str, touch: &[&str]) -> Proposal {
        Proposal {
            project: "demo".into(),
            target_branch: "main".into(),
            title: title.into(),
            touch_set: touch.iter().map(|s| s.to_string()).collect(),
            checked_head: "abc1234".into(),
            searched: vec!["git log --oneline -50".into(), "rg export".into()],
        }
    }

    fn view() -> crate::view::MemView {
        let landed = kordlet_types::rfc3339(kordlet_types::TsUs::from_secs(fixture::NOW - 86_400));
        fixture::view(&json!({"cards": [
            {"id": "card-old", "project": "demo", "title": "Add CSV export to reports", "lane": "done",
             "target_branch": "main", "updated_at": landed, "touch_set": ["src/export.py"]},
            {"id": "card-other", "project": "demo", "title": "Fix login timeout", "lane": "implement",
             "target_branch": "main", "touch_set": ["src/auth.py"]}
        ]}))
    }

    #[test]
    fn a_proposal_that_repeats_a_landed_card_is_held_with_its_evidence_and_never_discarded() {
        let p = proposal("Add a CSV export for reports", &["src/export.py"]);
        let overlaps = check(&view(), &p, fixture::now());
        assert_eq!(overlaps.len(), 1);
        assert_eq!(overlaps[0].card_id, "card-old");
        assert_eq!(overlaps[0].shared_files, ["src/export.py"]);
        let (verdict, explain) = decide(&p, &overlaps);
        assert_eq!(verdict, Verdict::Hold);
        assert_eq!(explain["owner_actions"], json!(["start_anyway", "discard"]));
        assert_eq!(explain["checked_head"], "abc1234");
    }

    #[test]
    fn the_same_files_under_a_reworded_title_are_held_but_a_shared_file_alone_is_not() {
        let reworded = proposal("Reports: export rows as comma separated values", &["src/export.py"]);
        let overlaps = check(&view(), &reworded, fixture::now());
        assert!(overlaps[0].title_similarity < TITLE_THRESHOLD);
        assert_eq!(decide(&reworded, &overlaps).0, Verdict::Hold);
        let unrelated = proposal("Speed up the login page", &["src/export.py", "src/a.py", "src/b.py"]);
        let overlaps = check(&view(), &unrelated, fixture::now());
        assert_eq!(decide(&unrelated, &overlaps).0, Verdict::Start);
    }

    #[test]
    fn a_proposal_with_no_overlap_starts_and_still_has_its_explain_record() {
        let p = proposal("Add dark mode to settings", &["src/theme.py"]);
        let overlaps = check(&view(), &p, fixture::now());
        assert!(overlaps.is_empty());
        let (verdict, explain) = decide(&p, &overlaps);
        assert_eq!(verdict, Verdict::Start);
        assert_eq!(explain["kind"], "plan.dedupe");
        assert_eq!(explain["searched"].as_array().map(Vec::len), Some(2));
    }
}
