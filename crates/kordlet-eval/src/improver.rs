//! The improver (`ARCHITECTURE.md` 7.8, P7-08): an API-loop session in the eval plane with read-only tools over the
//! trace filesystem of dev-split cases and exactly one write tool, `kit.propose`. It never sees gate or sealed cases
//! or any score from them.

/// The improver's tools: a closed list.
pub const TOOLS: [&str; 4] = ["trace.read", "trace.list", "trace.search", "kit.propose"];

/// Whether the improver may call a tool.
pub fn may_call(tool: &str) -> bool {
    TOOLS.contains(&tool)
}

/// Whether a trace path is visible to the improver: dev cases, the archive and the weaknesses, never gate or sealed.
pub fn visible(path: &str) -> bool {
    let p = path.trim_start_matches('/');
    (p.starts_with("corpus/dev/") || p.starts_with("archive/") || p.starts_with("weaknesses/")) && !p.contains("..")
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
    fn the_improver_cannot_reach_gate_or_sealed_cases() {
        assert!(visible("/corpus/dev/case-1/task.md"));
        for hidden in [
            "/corpus/gate/case-2/task.md",
            "/corpus/sealed/x",
            "/corpus/dev/../gate/y",
            "/etc/passwd",
        ] {
            assert!(!visible(hidden), "{hidden}");
        }
        assert!(may_call("kit.propose") && !may_call("gate.decide") && !may_call("trace.write"));
    }
}
