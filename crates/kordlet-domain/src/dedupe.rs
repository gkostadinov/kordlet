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
    // The free text (what was searched, as the proposer said it) is redacted as v1 redacts agent text and bounded.
    let searched: Vec<String> = proposal
        .searched
        .iter()
        .take(SEARCHED_ITEMS)
        .map(|s| crate::plan::py::clip(&crate::pipeline::redact_text(s), SEARCHED_CHARS).to_string())
        .collect();
    let head = if proposal.checked_head.is_empty() {
        Value::Null
    } else {
        json!(proposal.checked_head)
    };
    let mut explain = json!({"kind": "plan.dedupe", "checked_head": head, "searched": searched,
        "overlaps": overlaps.iter().map(|o| json!({"card_id": o.card_id, "title_similarity": o.title_similarity,
            "shared_files": o.shared_files})).collect::<Vec<_>>(),
        "verdict": if verdict == Verdict::Hold { "hold" } else { "start" },
        "owner_actions": if verdict == Verdict::Hold { json!(["start_anyway", "discard"]) } else { json!([]) }});
    if proposal.checked_head.is_empty() {
        explain["checked_head_reason"] = json!(NO_HEAD);
    }
    (verdict, explain)
}

/// The most `searched` entries an explain record keeps, and the characters of each.
pub const SEARCHED_ITEMS: usize = 8;
/// See [`SEARCHED_ITEMS`].
pub const SEARCHED_CHARS: usize = 500;
/// Why an explain record has no `checked_head`, unless its caller says more ([`hold_if_duplicate`]).
pub const NO_HEAD: &str = "no destination head was recorded for this proposal";

/// The lane of a card created held as a likely duplicate. It is not one of v1's lanes: the board tick never starts it
/// (autopilot is off), the owner starts it anyway by moving it to Plan or discards it by deleting it, and the v1
/// mirror shows it as a backlog card without autopilot (`kordlet_compat_v1::mirror_map::dedupe`).
pub const HELD_LANE: &str = "held";

/// Why a held card refuses `autopilot: true`: only the owner's start-anyway takes it out of the hold.
pub const HELD_AUTOPILOT: &str =
    "This card is held as a likely duplicate; start it anyway by moving it to Plan, or delete it";

/// The lanes the board shows with `PlanDedupe` on: v1's, with the held lane first.
pub const BOARD_LANES: [&str; 7] = [HELD_LANE, "backlog", "plan", "implement", "test", "review", "done"];

/// The card and run field that holds the explain record.
pub const RECORD: &str = "dedupe";

/// What the planner is asked with `PlanDedupe` on, appended to the planner brief's task-shape paragraph (empty with the
/// flag off, so the brief is v1's byte for byte).
pub const PLAN_NOTE: &str = "Before planning, search the destination branch at its current head (recent commits, and the \
files and symbols the request names) and the open tasks for the same feature; plan only what is not there yet, and \
say in the summary what you searched and what you found. ";

/// What the main brain is asked with `PlanDedupe` on, after the round's instructions.
pub const BRAINSTORM_NOTE: &str = "\nBefore proposing a task, search the destination branch at its current head (recent \
commits, and the files and symbols the task would touch) for the same feature; do not propose work that is already \
there, and say in the summary what you searched and what you found.";

/// The note for a prompt: `note` with the flag on, nothing with it off.
pub fn note(on: bool, note: &'static str) -> &'static str {
    if on { note } else { "" }
}

/// What the controller searched for a proposal, for its explain record: the cards it compared it with.
pub fn searched_cards(project: &str, target_branch: &str) -> String {
    let target = if target_branch.is_empty() {
        "any target"
    } else {
        target_branch
    };
    format!(
        "open and recently landed (within {RECENT_DAYS} days) cards of {project} on {target}, by normalised title and touch set"
    )
}

/// The proposal of one card to be created, as its fields will be: the title, the project, the target branch and the
/// head its plan was made at.
pub fn card_proposal(card: &serde_json::Map<String, Value>, checked_head: &str, mut searched: Vec<String>) -> Proposal {
    let project = s_map(card, "project").to_string();
    let target_branch = s_map(card, "target_branch").to_string();
    searched.push(searched_cards(&project, &target_branch));
    Proposal {
        project,
        target_branch,
        title: s_map(card, "title").to_string(),
        touch_set: card
            .get("touch_set")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        checked_head: checked_head.to_string(),
        searched,
    }
}

fn s_map<'v>(m: &'v serde_json::Map<String, Value>, key: &str) -> &'v str {
    m.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Checks a card about to be created and writes the outcome onto it: the explain record under [`RECORD`] either way,
/// and for a likely duplicate the [`HELD_LANE`] with autopilot off, the autopilot asked for kept in the record.
/// Answers the verdict. The card itself is never dropped.
///
/// `checked_head` is the head the proposal was made at, or why it is not known; the record then has `checked_head:
/// null` and that reason.
pub fn hold_if_duplicate(
    view: &dyn View,
    card: &mut serde_json::Map<String, Value>,
    checked_head: Result<&str, &str>,
    searched: Vec<String>,
    now: kordlet_types::TsUs,
) -> Verdict {
    let proposal = card_proposal(card, checked_head.unwrap_or_default(), searched);
    let own = s_map(card, "id").to_string();
    let overlaps: Vec<Overlap> = check(view, &proposal, now)
        .into_iter()
        .filter(|o| o.card_id != own)
        .collect();
    let (verdict, mut explain) = decide(&proposal, &overlaps);
    if let Err(reason) = checked_head {
        explain["checked_head"] = Value::Null;
        explain["checked_head_reason"] = json!(reason);
    }
    if verdict == Verdict::Hold {
        explain["autopilot_requested"] = card.get("autopilot").cloned().unwrap_or(Value::Null);
        card.insert("lane".into(), json!(HELD_LANE));
        card.insert("autopilot".into(), json!(false));
    }
    card.insert(RECORD.into(), explain);
    verdict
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
