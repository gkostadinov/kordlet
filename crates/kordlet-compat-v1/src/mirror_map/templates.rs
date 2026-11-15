//! Workflow templates (flag `WorkflowTemplates`, handback class park). The `code-change` template describes v1's own
//! pipeline (`kordlet_domain::workflow::template`), so its runs are v1 runs and pass through unchanged. A run on any
//! other template (`experiment`, `ops-change`, `research`, `qa-visual`) has phases v1 cannot advance, and v1 would
//! hand its queued jobs to workers as if they were code-change stages. Such a run is parked: while it is unfinished it
//! reaches v1 as `blocked` with a summary that says why ([`park`]). `blocked` is terminal to v1, so its claim skips the
//! run's queued jobs and its tick leaves the run alone; the run's phases, receipts, permits and effects are v2
//! documents outside v1's tables and stay in the journal, where a later flip finds them with the run's `template`.
//!
//! The run names its template in [`TEMPLATE`]; a run without it, or with [`PARITY`], is a code-change run.

use kordlet_domain::engine::Ctx;
use kordlet_domain::view::View;
use kordlet_types::{Flag, NewEvent};
use serde_json::{Value, json};

use crate::mirror::MirrorMap;

/// The run field that names the run's workflow template.
pub const TEMPLATE: &str = "template";
/// The template whose runs are v1's own pipeline.
pub const PARITY: &str = "code-change";
/// The run statuses v1 treats as finished (`controller.py` `TERMINAL`).
pub const V1_TERMINAL: [&str; 4] = ["completed", "failed", "cancelled", "blocked"];

/// Mirror mapping for the `templates` family of state.
pub struct Map;

/// The summary a parked run shows in v1.
pub fn summary(template: &str) -> String {
    format!(
        "Parked at handback: the {template} workflow runs only under Kordlet v2. Its phases and receipts stay in the \
         Kordlet journal and continue after the next flip; do not retry it here."
    )
}

/// Parks an unfinished run on a template other than `code-change`, at the top of the row or under `data`. A
/// document with a `run_id` (a job, a message) is never a run and is left alone.
pub fn park(doc: &mut Value) {
    let template = |v: &Value| {
        if v.get("run_id").is_some() {
            return None;
        }
        v.get(TEMPLATE)
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty() && *t != PARITY)
            .map(str::to_string)
    };
    let Some(name) = template(doc).or_else(|| doc.get("data").and_then(template)) else {
        return;
    };
    let unfinished = |v: &Value| {
        v.get("status")
            .and_then(Value::as_str)
            .is_some_and(|s| !V1_TERMINAL.contains(&s))
    };
    if unfinished(doc) {
        doc["status"] = json!("blocked");
        // A bare document carries its summary; a row's columns have none.
        if doc.get("data").is_none() {
            doc["summary"] = json!(summary(&name));
        }
    }
    if let Some(data) = doc.get_mut("data")
        && unfinished(data)
    {
        data["status"] = json!("blocked");
        data["summary"] = json!(summary(&name));
    }
}

/// v1's board lanes (`swarmhub/board.py` `LANES`).
pub const V1_LANES: [&str; 6] = ["backlog", "plan", "implement", "test", "review", "done"];

/// Places a card on a template other than `code-change` that stands in one of its template's own lanes (`gather`,
/// `build`, `capture`, ...), at the top of the row or under `data`, in v1's Plan lane, where v1 shows it with its
/// parked run (blocked) and offers Backlog or Plan. A held card (`PlanDedupe`) is the dedupe map's.
pub fn place_card(doc: &mut Value) {
    let templated = |v: &Value| {
        v.get(TEMPLATE)
            .and_then(Value::as_str)
            .is_some_and(|t| !t.is_empty() && t != PARITY)
    };
    if !templated(doc) && !doc.get("data").is_some_and(templated) {
        return;
    }
    let place = |v: &mut Value| {
        let foreign = v
            .get("lane")
            .and_then(Value::as_str)
            .is_some_and(|l| !V1_LANES.contains(&l) && l != "held");
        if foreign {
            v["lane"] = json!("plan");
        }
    };
    place(doc);
    if let Some(data) = doc.get_mut("data") {
        place(data);
    }
}

impl MirrorMap for Map {
    fn flag(&self) -> Flag {
        Flag::WorkflowTemplates
    }

    fn to_v1(&self, view: &dyn View, doc: &mut Value) {
        let _ = view;
        park(doc);
        place_card(doc);
    }

    fn at_handback(&self, ctx: &mut Ctx<'_>) -> Vec<NewEvent> {
        let _ = ctx;
        Vec::new()
    }
}

/// Registration point: this mapping.
pub fn map() -> Box<dyn MirrorMap> {
    Box::new(Map)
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
    fn an_unfinished_run_on_another_template_is_parked_and_code_change_runs_pass_through() {
        let view = kordlet_domain::view::MemView::new();
        let mut row = json!({"id": "run-1", "status": "running",
            "data": {"id": "run-1", "status": "running", "template": "ops-change", "summary": "observing"}});
        Map.to_v1(&view, &mut row);
        assert_eq!(
            (row["status"].as_str(), row["data"]["status"].as_str()),
            (Some("blocked"), Some("blocked"))
        );
        assert!(row["data"]["summary"].as_str().unwrap().contains("ops-change"));
        assert!(row.get("summary").is_none(), "the row's columns are left alone");
        assert_eq!(
            row["data"]["template"], "ops-change",
            "the template stays for the next flip"
        );
        for mut other in [
            json!({"id": "run-2", "status": "implementing", "data": {"status": "implementing", "template": "code-change"}}),
            json!({"id": "run-3", "status": "implementing", "data": {"status": "implementing"}}),
            json!({"id": "run-4", "status": "completed", "data": {"status": "completed", "template": "research"}}),
            json!({"id": "job-1", "run_id": "run-1", "status": "queued", "data": {"run_id": "run-1", "status": "queued",
                "template": "research"}}),
        ] {
            let before = other.clone();
            Map.to_v1(&view, &mut other);
            assert_eq!(other, before);
        }
    }

    #[test]
    fn a_templated_card_in_its_templates_own_lane_reaches_v1_in_plan() {
        let view = kordlet_domain::view::MemView::new();
        let mut row = json!({"id": "card-1", "lane": "gather", "run_id": "run-1",
            "data": {"id": "card-1", "lane": "gather", "template": "research", "run_id": "run-1"}});
        Map.to_v1(&view, &mut row);
        assert_eq!(
            (row["lane"].as_str(), row["data"]["lane"].as_str()),
            (Some("plan"), Some("plan"))
        );
        assert_eq!(
            row["data"]["template"], "research",
            "the template stays for the next flip"
        );
        for mut other in [
            json!({"id": "card-2", "lane": "review", "data": {"lane": "review", "template": "qa-visual"}}),
            json!({"id": "card-3", "lane": "done", "data": {"lane": "done", "template": "research"}}),
            json!({"id": "card-4", "lane": "held", "data": {"lane": "held", "template": "research"}}),
            json!({"id": "card-5", "lane": "gather", "data": {"lane": "gather"}}),
            json!({"id": "card-6", "lane": "gather", "data": {"lane": "gather", "template": "code-change"}}),
        ] {
            let before = other.clone();
            Map.to_v1(&view, &mut other);
            assert_eq!(other, before);
        }
    }
}
