//! Needed-fact recall (P7-06): of the facts a session turned out to need (cited by its accepted output or its
//! review), how many did the context compiler render? Read from the session's retrieval row.

/// The share of needed facts that were rendered; `None` when nothing was needed.
pub fn needed_fact_recall(rendered: &[String], needed: &[String]) -> Option<f64> {
    if needed.is_empty() {
        return None;
    }
    let hit = needed.iter().filter(|n| rendered.contains(n)).count();
    Some(hit as f64 / needed.len() as f64)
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
    fn recall_counts_the_needed_facts_that_were_shown() {
        let shown = vec!["F-1".to_string(), "F-2".to_string()];
        assert_eq!(needed_fact_recall(&shown, &["F-1".into(), "F-9".into()]), Some(0.5));
        assert_eq!(needed_fact_recall(&shown, &[]), None);
    }
}
