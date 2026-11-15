//! Command family `kit`: the champion pointer of each kit scope (`ARCHITECTURE.md` 7.2, 7.8, P7-01).
//!
//! `SetChampion` moves a scope's pointer to a variant (or back to none). The caller (the gate, a monitor's rollback,
//! the owner) has already stored and validated the variant in the content store; the domain checks the scope key and
//! the hash's shape and keeps the history. A move may say why in plain words (`cause`, at most [`CAUSE_MAX`]
//! characters, one line); a rollback must. The document on `kit:<scope>`: `scope`, `champion` and `history`, a list
//! of `{variant, previous, reason, at_us, cause?}`.

use kordlet_types::events::kit::{ChampionSet, KitEvent};
use kordlet_types::{EntityDoc, Envelope, Event, Flags, IndexSpec, NewEvent, TsUs};
use serde_json::{Value, json};

use crate::config::Config;
use crate::engine::{Ctx, Decision, Rejection, Submission};
use crate::view::View;

/// The entity kind and stream prefix of a kit scope.
pub const KIND: &str = "kit";
/// The most history entries a scope keeps.
pub const HISTORY: usize = 50;
/// The longest cause a move may carry.
pub const CAUSE_MAX: usize = 500;

/// Commands of the `kit` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    SetChampion {
        scope: String,
        variant: Option<String>,
        reason: String,
        /// Why, in plain words; required for `rolled_back`.
        cause: Option<String>,
        by: String,
        /// When set, the move applies only if the scope's latest move happened at this time (an undo of a change that
        /// is no longer the latest is refused instead of overwriting the newer one).
        expect_latest_us: Option<i64>,
    },
}

/// Replies of the `kit` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    ChampionSet { scope: String, previous: Option<String> },
}

/// The layer (1 to 4) a scope key belongs to, if it is well formed: `global` (1), `executor:<family>` (2),
/// `project:<id>` (3), `project:<id>/executor:<family>` (4).
pub fn scope_layer(key: &str) -> Option<u8> {
    let name_ok = |s: &str| {
        !s.is_empty()
            && s.len() <= 80
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    if key == "global" {
        return Some(1);
    }
    if let Some(e) = key.strip_prefix("executor:") {
        return name_ok(e).then_some(2);
    }
    let rest = key.strip_prefix("project:")?;
    match rest.split_once("/executor:") {
        Some((p, e)) => (name_ok(p) && name_ok(e)).then_some(4),
        None => name_ok(rest).then_some(3),
    }
}

fn hash_ok(h: &str) -> bool {
    h.len() == 64 && h.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// The current champion of a scope.
pub fn champion(view: &dyn View, scope: &str) -> Option<String> {
    view.entity(kordlet_types::EntityKind::new(KIND), scope)
        .and_then(|d| d.get("champion").and_then(Value::as_str).map(str::to_string))
}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    let Cmd::SetChampion {
        scope,
        variant,
        reason,
        cause,
        by,
        expect_latest_us,
    } = cmd;
    if scope_layer(&scope).is_none() {
        return Err(Rejection::BadRequest("unknown kit scope".into()));
    }
    if variant.as_deref().is_some_and(|v| !hash_ok(v)) {
        return Err(Rejection::BadRequest("a variant is a 64 hex hash".into()));
    }
    if !matches!(reason.as_str(), "promoted" | "rolled_back" | "owner") {
        return Err(Rejection::BadRequest("reason is promoted, rolled_back or owner".into()));
    }
    let cause = cause.map(|c| c.trim().to_string()).filter(|c| !c.is_empty());
    if cause
        .as_deref()
        .is_some_and(|c| c.chars().count() > CAUSE_MAX || c.chars().any(char::is_control))
    {
        return Err(Rejection::BadRequest(format!(
            "a cause is one line of at most {CAUSE_MAX} characters"
        )));
    }
    if reason == "rolled_back" && cause.is_none() {
        return Err(Rejection::BadRequest("a rollback says why in plain words".into()));
    }
    if let Some(expected) = expect_latest_us {
        let latest = ctx
            .view
            .entity(kordlet_types::EntityKind::new(KIND), &scope)
            .and_then(|d| {
                d.get("history")
                    .and_then(Value::as_array)
                    .and_then(|h| h.last().cloned())
            })
            .and_then(|h| h.get("at_us").and_then(Value::as_i64));
        if latest != Some(expected) {
            return Err(Rejection::Conflict("the scope changed since; look again".into()));
        }
    }
    let previous = champion(ctx.view, &scope);
    if previous == variant {
        return Err(Rejection::Conflict("that variant is already the champion".into()));
    }
    let e = KitEvent::ChampionSet(ChampionSet {
        scope: scope.clone(),
        variant,
        previous: previous.clone(),
        reason,
        at_us: ctx.now.0,
        cause,
    });
    let mut d = Decision::events(vec![NewEvent {
        stream: format!("{KIND}:{scope}"),
        event: Event::Kit(e),
        actor: by,
        cause: None,
        corr: None,
    }]);
    d.reply = crate::Reply::Kit(Reply::ChampionSet { scope, previous });
    Ok(d)
}

/// Registration point: folds one event of the `KitEvent` family into an entity document.
pub(crate) fn apply(doc: &mut EntityDoc, event: &KitEvent) {
    let KitEvent::ChampionSet(e) = event;
    let mut map = doc.doc.as_object().cloned().unwrap_or_default();
    map.insert("scope".into(), json!(e.scope));
    map.insert("champion".into(), json!(e.variant));
    let mut history: Vec<Value> = map
        .get("history")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut entry = json!({"variant": e.variant, "previous": e.previous, "reason": e.reason, "at_us": e.at_us});
    if let Some(cause) = &e.cause {
        entry["cause"] = json!(cause);
    }
    history.push(entry);
    if history.len() > HISTORY {
        history.drain(..history.len() - HISTORY);
    }
    map.insert("history".into(), Value::Array(history));
    doc.doc = Value::Object(map);
}

/// Registration point: submissions this family reacts with after events were applied.
pub(crate) fn react(
    view: &dyn View,
    applied: &[Envelope],
    now: TsUs,
    flags: &Flags,
    config: &Config,
) -> Vec<Submission> {
    let _ = (view, applied, now, flags, config);
    Vec::new()
}

/// Registration point: the indexes this family declares.
pub fn indexes() -> Vec<IndexSpec> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use kordlet_types::Entropy;

    use super::*;
    use crate::engine::{Actor, Command};
    use crate::prompts::{PromptKey, PromptVars, Prompts, Rendered};
    use crate::view::MemView;

    struct NoKit;

    impl Prompts for NoKit {
        fn render(&self, key: PromptKey, _: &PromptVars) -> Rendered {
            Rendered {
                text: key.name().to_string(),
                kit_hash: "none".into(),
            }
        }
        fn data(&self, _: &str) -> Option<&str> {
            None
        }
        fn data_paths(&self, _: &str) -> Vec<&str> {
            Vec::new()
        }
    }

    struct Zero;

    impl Entropy for Zero {
        fn fill(&mut self, buf: &mut [u8]) {
            buf.fill(7);
        }
    }

    fn run(view: &mut MemView, scope: &str, variant: Option<&str>, reason: &str) -> Result<(), Rejection> {
        let config = Config::default();
        let flags = Flags::none();
        let mut entropy = Zero;
        let mut ctx = Ctx {
            view,
            now: TsUs(1_800_000_000_000_000),
            config: &config,
            flags: &flags,
            prompts: &NoKit,
            entropy: &mut entropy,
        };
        let cmd = Cmd::SetChampion {
            scope: scope.into(),
            variant: variant.map(str::to_string),
            reason: reason.into(),
            cause: (reason == "rolled_back").then(|| "first-pass test failures rose after 9 cards".to_string()),
            by: "gate".into(),
            expect_latest_us: None,
        };
        let d = crate::engine::decide(&mut ctx, Submission::new(Command::Kit(cmd), Actor::new("gate")))?;
        view.apply_events(&d.events);
        Ok(())
    }

    #[test]
    fn a_champion_moves_with_its_history_and_bad_input_is_refused() {
        let mut view = MemView::new();
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        run(&mut view, "project:demo", Some(&a), "promoted").unwrap();
        run(&mut view, "project:demo", Some(&b), "promoted").unwrap();
        assert_eq!(champion(&view, "project:demo"), Some(b.clone()));
        run(&mut view, "project:demo", Some(&a), "rolled_back").unwrap();
        let doc = view
            .entity(kordlet_types::EntityKind::new(KIND), "project:demo")
            .unwrap();
        assert_eq!(doc["history"].as_array().unwrap().len(), 3);
        assert_eq!(doc["history"][2]["previous"], json!(b));
        assert_eq!(
            doc["history"][2]["cause"],
            json!("first-pass test failures rose after 9 cards")
        );
        assert!(doc["history"][0].get("cause").is_none());
        assert!(run(&mut view, "project:../x", Some(&a), "promoted").is_err());
        assert!(run(&mut view, "project:demo", Some("nothex"), "promoted").is_err());
        assert!(run(&mut view, "project:demo", Some(&b), "because").is_err());
        assert!(
            run(&mut view, "project:demo", Some(&a), "promoted").is_err(),
            "already the champion"
        );
        assert_eq!(scope_layer("project:demo/executor:codex"), Some(4));
        assert_eq!(scope_layer("executor:codex"), Some(2));
    }
}
