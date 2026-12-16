//! The prompt seam: the domain builds the variables, the kit renders the text.
//!
//! A kit template only substitutes `{{name}}` placeholders. Everything v1's prompt builders compute (budgets,
//! clipping, conditional sections, joined lists) is computed by the domain package that owns the prompt and arrives
//! here as finished text in one typed variable struct per key. The kit checks that a template's placeholders are
//! exactly [`PromptKey::fields`].

macro_rules! prompt_vars {
    ($( $(#[$meta:meta])* $key:ident => $name:literal, $vars:ident { $( $(#[$fmeta:meta])* $field:ident ),* $(,)? } )*) => {
        /// The prompts the domain asks the kit to render.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum PromptKey {
            $( $(#[$meta])* $key, )*
        }

        impl PromptKey {
            /// Every key.
            pub const ALL: &'static [PromptKey] = &[$( PromptKey::$key ),*];

            /// The template's file stem under `prompts/<workflow>/`.
            pub fn name(self) -> &'static str {
                match self {
                    $( PromptKey::$key => $name, )*
                }
            }

            /// The placeholders the template may and must use.
            pub fn fields(self) -> &'static [&'static str] {
                match self {
                    $( PromptKey::$key => &[$( stringify!($field) ),*], )*
                }
            }
        }

        $(
            $(#[$meta])*
            #[derive(Debug, Clone, Default, PartialEq, Eq)]
            pub struct $vars {
                $( $(#[$fmeta])* pub $field: String, )*
            }
        )*

        /// The variables of one prompt: one typed struct per key.
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub enum PromptVars {
            $( $key($vars), )*
        }

        impl PromptVars {
            /// The key these variables are for.
            pub fn key(&self) -> PromptKey {
                match self {
                    $( PromptVars::$key(_) => PromptKey::$key, )*
                }
            }

            /// Every placeholder with its value, in declaration order.
            pub fn fields(&self) -> Vec<(&'static str, &str)> {
                match self {
                    $( PromptVars::$key(vars) => vec![$( (stringify!($field), vars.$field.as_str()) ),*], )*
                }
            }

            /// The value of one placeholder.
            pub fn get(&self, name: &str) -> Option<&str> {
                self.fields().into_iter().find(|(field, _)| *field == name).map(|(_, value)| value)
            }
        }
    };
}

prompt_vars! {
    /// The planner brief of `submit` (`controller.py:278-291`, `single_step` wording 132-154).
    PlanBrief => "plan", PlanBriefVars {
        /// The project's allowed harnesses, joined with ", ".
        allowed_harnesses,
        /// The parallel-steps or single-step paragraph, chosen by `parallel_steps`.
        task_shape,
        /// The human request.
        idea,
        /// The project's authorized scope.
        authorization,
    }
    /// One implementation step's prompt: the plan task's own text.
    ImplementTask => "implement", ImplementTaskVars {
        /// The task prompt the plan produced.
        task,
    }
    /// The repair prefix of an implement-task repair (`controller.py:1867-1875`).
    RepairPrefix => "repair", RepairPrefixVars {
        /// The human request.
        idea,
        /// The original DAG task's prompt.
        original_task,
    }
    /// The review brief (`_review_brief`, `controller.py:1551-1571`, and the review prompt at 1522-1533).
    ReviewBrief => "review", ReviewBriefVars {
        /// The blocking standard (the kit's `review/rubric.md`).
        standard,
        /// The destination-update addition, or empty.
        destination_update,
        /// The earlier rounds' section (each clipped to 1,500 characters, newest first within 6,000), or empty.
        repair_rounds,
        /// The human request.
        idea,
    }
    /// A follow-up answer from recorded evidence (`controller.py:2555-2645`, `question_evidence.py:191-250`).
    EvidenceAnswer => "answer", EvidenceAnswerVars {
        /// The owner's question.
        question,
        /// The run's context section.
        context,
        /// The packed, bounded facts.
        facts,
    }
    /// One brainstorm round (`swarmhub/brainstorm.py`).
    BrainstormRound => "brainstorm", BrainstormRoundVars {
        /// The idea being shaped.
        idea,
        /// The conversation so far.
        conversation,
        /// What the round adds after the conversation (the duplicate-search note with `PlanDedupe`), or empty.
        instructions,
        /// How the plan's tasks are published (per card, into one idea branch, or not at all), with what the plan's
        /// contracts hold (`brainstorm::task_shape`).
        task_shape,
    }
    /// Combine parallel changes (`controller.py:1957-1974`).
    CombineParallel => "combine", CombineParallelVars {
        /// The human request, clipped to 12,000 characters.
        idea,
        /// The steps being combined, clipped to 12,000 characters.
        steps,
        /// The recorded failure, clipped to 2,000 characters.
        failure,
    }
    /// Bring a verified change up to date with a moved destination (`swarmhub/ci_recovery.py:349-495`).
    DestinationUpdate => "destination-update", DestinationUpdateVars {
        /// The human request.
        idea,
        /// The destination branch.
        target_branch,
        /// The destination head the update starts from.
        destination_head,
        /// What moved and what to keep.
        details,
    }
    /// A board card's lane review (`board.py:616-640`): the lane's own wording, the review brief (`_review_brief`,
    /// `controller.py:1551-1571`) and the card's task.
    LaneReview => "lane-review", LaneReviewVars {
        /// The blocking standard (the kit's `review/rubric.md`).
        standard,
        /// The destination-update addition, or empty.
        destination_update,
        /// The earlier rounds' section, or empty.
        repair_rounds,
        /// The card's task (the run's idea).
        idea,
    }
    /// Repair a failed CI run of a published change (`swarmhub/ci_recovery.py:155-288`).
    CiRepair => "ci-repair", CiRepairVars {
        /// The human request.
        idea,
        /// The failing checks.
        checks,
        /// The recorded failure evidence.
        failure,
    }
}

/// A rendered prompt and the hash of the kit that rendered it.
#[derive(Debug, Clone, PartialEq)]
pub struct Rendered {
    pub text: String,
    pub kit_hash: String,
}

/// The layers above the builtin kit a step runs on: `(layer number 1 to 4, variant hash)`, least specific first
/// ([`crate::command::kit::step_layers`]).
pub type Layers = [(u8, String)];

/// The kit a step's attempt ran on: the resolved kit's hash and its layers (`L0`, then `L<n>:<variant>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KitRecord {
    pub hash: String,
    pub layers: Vec<String>,
}

/// Implemented by the kit.
pub trait Prompts {
    /// Renders one prompt.
    fn render(&self, key: PromptKey, vars: &PromptVars) -> Rendered;
    /// A kit data file the domain parses, for example `recovery.toml`.
    fn data(&self, path: &str) -> Option<&str>;
    /// Sorted paths under a prefix, for example every `templates/` file.
    fn data_paths(&self, prefix: &str) -> Vec<&str>;
    /// Renders one prompt from the builtin kit overlaid with `layers`. A kit that cannot overlay them (this default,
    /// or a variant missing from the store) renders from the builtin kit: exactly [`Prompts::render`].
    fn render_layered(&self, layers: &Layers, key: PromptKey, vars: &PromptVars) -> Rendered {
        let _ = layers;
        self.render(key, vars)
    }
    /// The kit `layers` resolve to, or `None` when that is the builtin kit alone (no layers, or a kit that cannot
    /// overlay them). It agrees with [`Prompts::render_layered`]: `None` exactly when that renders from the builtin.
    fn resolved(&self, layers: &Layers) -> Option<KitRecord> {
        let _ = layers;
        None
    }
    /// A data file of the builtin kit overlaid with `layers`, resolved exactly as [`Prompts::render_layered`]
    /// resolves them. A kit that cannot overlay them (this default, or a variant that does not resolve) answers the
    /// builtin file: exactly [`Prompts::data`]. A resolved kit answers its own file, `None` when it has none.
    fn data_layered(&self, layers: &Layers, path: &str) -> Option<std::borrow::Cow<'_, str>> {
        let _ = layers;
        self.data(path).map(std::borrow::Cow::Borrowed)
    }
}

/// When a stored step was created (its `created_at`, v1's text).
fn created(step: &serde_json::Map<String, serde_json::Value>) -> Option<kordlet_types::TsUs> {
    step.get("created_at")
        .and_then(serde_json::Value::as_str)
        .and_then(|t| kordlet_types::parse_rfc3339(&t.replace('Z', "+00:00")))
}

/// Renders one prompt of a step of `run` that runs on `executor`, from the kit the run's card runs on, or for an
/// answer in a project's workspace conversation (no card) the project's kit as of now, the step's creation
/// ([`crate::command::kit::step_layers`]). Without a layer above L0 (every installation without a champion) this is
/// exactly `ctx.prompts.render`.
pub fn render_step(
    ctx: &crate::engine::Ctx<'_>,
    run: &serde_json::Map<String, serde_json::Value>,
    executor: &str,
    vars: &PromptVars,
) -> Rendered {
    render_step_marked(ctx, run, executor, vars).0
}

/// [`render_step`] for a step's own prompt, with the step's [`KIT_EXECUTOR`] marker: `Some(executor)` when layers
/// above L0 rendered it, `None` when the builtin kit did (every installation without a champion, whose step is then
/// exactly v1's) or the executor is empty. The caller stores it on the step it queues
/// (`pipeline::StepOptions::kit_executor`) or re-prompts ([`mark`]), so only a step whose prompt this rendered
/// records a kit.
pub fn render_step_marked(
    ctx: &crate::engine::Ctx<'_>,
    run: &serde_json::Map<String, serde_json::Value>,
    executor: &str,
    vars: &PromptVars,
) -> (Rendered, Option<String>) {
    let layers = crate::command::kit::step_layers(ctx.view, run, executor, ctx.now);
    if layers.is_empty() {
        return (ctx.prompts.render(vars.key(), vars), None);
    }
    let marker = (!executor.is_empty()).then(|| executor.to_string());
    (ctx.prompts.render_layered(&layers, vars.key(), vars), marker)
}

/// Sets or clears a stored step's [`KIT_EXECUTOR`] marker after its prompt was rendered again
/// ([`render_step_marked`]). Without a marker before or after, the step is left exactly as it is.
pub fn mark(step: &mut serde_json::Map<String, serde_json::Value>, marker: Option<String>) {
    match marker.filter(|e| !e.is_empty()) {
        Some(executor) => {
            step.insert(KIT_EXECUTOR.into(), serde_json::Value::from(executor));
        }
        None => {
            step.remove(KIT_EXECUTOR);
        }
    }
}

/// The executor whose kit rendered a stored step's prompt: its non-empty [`KIT_EXECUTOR`] marker.
pub fn marker(step: &serde_json::Map<String, serde_json::Value>) -> Option<&str> {
    step.get(KIT_EXECUTOR)
        .and_then(serde_json::Value::as_str)
        .filter(|e| !e.is_empty())
}

/// A kit data file a step of `run` that runs on `executor` uses, from the kit [`render_step`] renders its prompt
/// from, with the same fallback. Without a layer above L0 this is exactly `ctx.prompts.data`.
pub fn step_data<'a>(
    ctx: &crate::engine::Ctx<'a>,
    run: &serde_json::Map<String, serde_json::Value>,
    executor: &str,
    path: &str,
) -> Option<std::borrow::Cow<'a, str>> {
    let layers = crate::command::kit::step_layers(ctx.view, run, executor, ctx.now);
    if layers.is_empty() {
        return ctx.prompts.data(path).map(std::borrow::Cow::Borrowed);
    }
    ctx.prompts.data_layered(&layers, path)
}

/// A kit data table a step of `run` that runs on `executor` decides by (the recovery ladders, the routing table),
/// parsed by `parse` from the kit [`step_data`] reads, together with that kit: `Some` only when layers above L0
/// resolve to a kit ([`Prompts::resolved`]) that has the file and the file parses. `None` (the builtin kit alone,
/// which is every installation without a champion; a variant that does not resolve; a kit without the file; a file
/// that does not parse) means the caller decides by its builtin table and records no kit, so what a decision records
/// is the kit it was made by.
pub fn step_table<T, E>(
    ctx: &crate::engine::Ctx<'_>,
    run: &serde_json::Map<String, serde_json::Value>,
    executor: &str,
    path: &str,
    parse: impl FnOnce(&str) -> Result<T, E>,
) -> Option<(T, KitRecord)> {
    let layers = crate::command::kit::step_layers(ctx.view, run, executor, ctx.now);
    if layers.is_empty() {
        return None;
    }
    let kit = ctx.prompts.resolved(&layers)?;
    let text = ctx.prompts.data_layered(&layers, path)?;
    let table = parse(&text).ok()?;
    Some((table, kit))
}

/// The stages whose prompts may be rendered with [`render_step_marked`]: the plan brief; a plan task, with its repair
/// prefix or the combine prompt, and the text of a CI repair or a destination update, which runs as its
/// integration's implement task; the review brief with its rubric; a brainstorm round; a follow-up answer. A step of
/// these stages queued with fixed text (a follow-up's planner, a recovery replan, an imported-session discussion, an
/// answer about an approved task group) carries no marker and records no kit.
pub const KIT_STAGES: [&str; 5] = ["plan", "implement", "review", "brainstorm", "answer"];

/// The kit the stored step `step` of `run` is granted with, for its attempt and the claim reply: the one
/// [`render_step_marked`] rendered its prompt from, named by the step's [`KIT_EXECUTOR`] marker (for a workspace
/// answer, as of the step's `created_at`). The marker, not the step's current harness, decides, so a retry, a
/// failover or a retarget that moves the step to another executor with the same prompt records the same kit. `None`
/// for a step without a marker (its prompt came from the builtin kit or is fixed text), an empty marker, the builtin
/// kit alone (whose claim stays exactly v1's) and a stage outside [`KIT_STAGES`]. `executor`, the harness the claim
/// grants, is not read.
pub fn step_kit(
    view: &dyn crate::view::View,
    prompts: &dyn Prompts,
    run: &serde_json::Map<String, serde_json::Value>,
    step: &serde_json::Map<String, serde_json::Value>,
    executor: &str,
) -> Option<KitRecord> {
    let _ = executor;
    let stage = step
        .get("stage")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if !KIT_STAGES.contains(&stage) {
        return None;
    }
    let rendered_by = marker(step)?;
    let at = created(step).unwrap_or(kordlet_types::TsUs(0));
    let layers = crate::command::kit::step_layers(view, run, rendered_by, at);
    if layers.is_empty() {
        return None;
    }
    prompts.resolved(&layers)
}

/// The step field naming the executor whose kit rendered the step's prompt ([`render_step_marked`]). It is set only
/// when layers above L0 rendered the prompt, is never empty, and stays when the step moves to another executor
/// without a new prompt; [`step_kit`] records the kit it names.
pub const KIT_EXECUTOR: &str = "kit_executor";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_has_a_name_fields_and_a_vars_struct() {
        assert_eq!(PromptKey::ALL.len(), 10);
        let vars = PromptVars::ReviewBrief(ReviewBriefVars {
            idea: "Add a page".into(),
            ..Default::default()
        });
        assert_eq!(vars.key(), PromptKey::ReviewBrief);
        assert_eq!(vars.get("idea"), Some("Add a page"));
        assert_eq!(vars.get("nope"), None);
        let names: Vec<_> = vars.fields().into_iter().map(|(name, _)| name).collect();
        assert_eq!(names, PromptKey::ReviewBrief.fields());
        let mut stems: Vec<_> = PromptKey::ALL.iter().map(|k| k.name()).collect();
        stems.sort_unstable();
        stems.dedup();
        assert_eq!(stems.len(), 10);
        assert!(PromptKey::ALL.iter().all(|k| !k.fields().is_empty()));
    }
}
