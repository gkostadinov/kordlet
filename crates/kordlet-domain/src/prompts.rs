//! The prompt seam: the domain builds the variables, the kit renders the text.

/// The prompts the domain asks the kit to render.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PromptKey {
    PlanBrief,
    ImplementTask,
    RepairPrefix,
    ReviewBrief,
    EvidenceAnswer,
    BrainstormRound,
    CombineParallel,
    DestinationUpdate,
    CiRepair,
}

/// The variables of one prompt. One typed struct per key arrives with the owning package.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PromptVars;

/// A rendered prompt and the hash of the kit that rendered it.
#[derive(Debug, Clone, PartialEq)]
pub struct Rendered {
    pub text: String,
    pub kit_hash: String,
}

/// Implemented by the kit.
pub trait Prompts {
    /// Renders one prompt.
    fn render(&self, key: PromptKey, vars: &PromptVars) -> Rendered;
    /// A kit data file the domain parses, for example `recovery.toml`.
    fn data(&self, path: &str) -> Option<&str>;
    /// Sorted paths under a prefix, for example every `templates/` file.
    fn data_paths(&self, prefix: &str) -> Vec<&str>;
}
