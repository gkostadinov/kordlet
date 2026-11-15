//! Rollback (`ARCHITECTURE.md` 7.8, P7-07). This file is a frozen safety surface.
//!
//! The champion of a scope is a pointer, journaled as `kit.champion_set` on `kit:<scope>` and folded by
//! `kordlet_domain::command::kit` into `{scope, champion, history}`. A critical violation rolls it back at once; a
//! monitor trip rolls it back automatically; the sealed audit reverts a lineage. Each is one pointer move, built here
//! as one `SetChampion` command with `reason: rolled_back` and its cause in plain words, guarded by the time of the
//! scope's latest move: if anything moved the pointer since (the owner's undo, another rollback), the command is
//! refused by the domain instead of overwriting the newer move.
//!
//! A rollback ([`rollback`]) only restores the kit that was in force before the loop's own promotion, so it is a
//! safety action allowed in every mode: a monitor trip, or a scope leaving `auto` while a canary is in flight
//! (`crate::canary::Rollout::left_auto`), rolls the pointer back whatever the scope's mode is now. Every other move
//! here, the sealed audit's revert ([`revert_to`]) included, is made only in `auto` ([`crate::modes::serving`]). The
//! owner's undo (`POST /api/v2/learning/<id>/undo`) is separate and always available.

use std::collections::BTreeMap;

use kordlet_domain::command::kit::Cmd;
use serde_json::Value;

use crate::modes::{Inert, Mode, serving};

/// Who the loop's pointer moves are journaled as.
pub const ACTOR: &str = "eval";

/// A scope's champion pointer as the journal folded it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Pointer {
    pub scope: String,
    pub champion: Option<String>,
    /// Every move, oldest first: `(variant, previous, reason, at_us)`.
    pub history: Vec<Move>,
}

/// One move of the pointer.
#[derive(Debug, Clone, PartialEq)]
pub struct Move {
    pub variant: Option<String>,
    pub previous: Option<String>,
    pub reason: String,
    pub at_us: i64,
}

impl Pointer {
    /// The pointer from the `kit:<scope>` document (`None`: the scope never had a champion).
    pub fn from_doc(scope: &str, doc: Option<&Value>) -> Pointer {
        let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        let Some(doc) = doc else {
            return Pointer {
                scope: scope.to_string(),
                ..Pointer::default()
            };
        };
        Pointer {
            scope: scope.to_string(),
            champion: s(doc, "champion"),
            history: doc
                .get("history")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|h| Move {
                    variant: s(h, "variant"),
                    previous: s(h, "previous"),
                    reason: s(h, "reason").unwrap_or_default(),
                    at_us: h.get("at_us").and_then(Value::as_i64).unwrap_or(0),
                })
                .collect(),
        }
    }

    /// The latest move.
    pub fn latest(&self) -> Option<&Move> {
        self.history.last()
    }
}

/// Why the loop did not move a pointer.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum Refused {
    #[error(transparent)]
    Inert(#[from] Inert),
    /// The pointer is not where the loop left it: someone moved it since. Nothing to roll back.
    #[error("the champion moved since: {0}")]
    Moved(String),
    #[error("the cause of a rollback is required, in plain words")]
    NoCause,
}

/// Rolls `scope` back from `variant`, the kit the loop promoted, to the champion before it: one pointer move with
/// its plain-language `cause`. Refused unless the latest move is still the loop's promotion of `variant`, so an
/// owner's undo or any newer move is never overwritten. Allowed in every mode: it only restores a kit already in
/// force before.
pub fn rollback(pointer: &Pointer, variant: &str, cause: &str) -> Result<Cmd, Refused> {
    let latest = pointer
        .latest()
        .ok_or_else(|| Refused::Moved("the scope has no champion history".into()))?;
    if latest.reason != "promoted"
        || latest.variant.as_deref() != Some(variant)
        || pointer.champion.as_deref() != Some(variant)
    {
        return Err(Refused::Moved(format!(
            "the latest move of {} is not the promotion of {}",
            pointer.scope,
            short(variant)
        )));
    }
    move_to(pointer, latest.previous.clone(), cause)
}

/// Reverts `scope` to `target` (the sealed audit's best ancestor), from whatever is the champion now: one pointer
/// move guarded by the latest move's time.
pub fn revert_to(pointer: &Pointer, target: Option<String>, cause: &str, mode: Mode) -> Result<Cmd, Refused> {
    serving(mode)?;
    if pointer.champion == target {
        return Err(Refused::Moved("that kit already is the champion".into()));
    }
    move_to(pointer, target, cause)
}

fn move_to(pointer: &Pointer, target: Option<String>, cause: &str) -> Result<Cmd, Refused> {
    let cause = cause.trim();
    if cause.is_empty() {
        return Err(Refused::NoCause);
    }
    Ok(Cmd::SetChampion {
        scope: pointer.scope.clone(),
        variant: target,
        reason: "rolled_back".into(),
        cause: Some(cause.chars().take(kordlet_domain::command::kit::CAUSE_MAX).collect()),
        by: ACTOR.into(),
        expect_latest_us: pointer.latest().map(|m| m.at_us),
    })
}

/// The first twelve characters of a variant hash, for plain words.
pub fn short(variant: &str) -> &str {
    variant.get(..12).unwrap_or(variant)
}

/// The champion pointers, with each scope's history, kept in memory (a simulation of the journaled pointer).
#[derive(Debug, Default, Clone)]
pub struct Pointers {
    current: BTreeMap<String, String>,
    history: BTreeMap<String, Vec<String>>,
}

/// One pointer move, as it is journaled.
#[derive(Debug, Clone, PartialEq)]
pub struct PointerMoved {
    pub scope: String,
    pub from: String,
    pub to: String,
    /// Plain words: "rolled back because first-pass test failures rose after 12 cards".
    pub cause: String,
}

impl Pointers {
    pub fn champion(&self, scope: &str) -> Option<&str> {
        self.current.get(scope).map(String::as_str)
    }

    /// Promotes `kit` in `scope`.
    pub fn promote(&mut self, scope: &str, kit: &str) {
        if let Some(old) = self.current.insert(scope.to_string(), kit.to_string()) {
            self.history.entry(scope.to_string()).or_default().push(old);
        }
    }

    /// Moves the pointer back to the previous champion; answers the move to journal.
    pub fn rollback(&mut self, scope: &str, cause: &str) -> Option<PointerMoved> {
        let previous = self.history.get_mut(scope)?.pop()?;
        let from = self.current.insert(scope.to_string(), previous.clone())?;
        Some(PointerMoved {
            scope: scope.to_string(),
            from,
            to: previous,
            cause: cause.to_string(),
        })
    }
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// A journal of kit pointers through the real domain decision, for the tests of this crate.
#[cfg(test)]
pub(crate) mod journal {
    use kordlet_domain::command::kit::Cmd;
    use kordlet_domain::config::Config;
    use kordlet_domain::engine::{Actor, Command, Ctx, Rejection, Submission, decide};
    use kordlet_domain::prompts::{PromptKey, PromptVars, Prompts, Rendered};
    use kordlet_domain::view::{MemView, View};
    use kordlet_types::{EntityKind, Entropy, Flags, NewEvent, TsUs};

    use super::Pointer;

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

    struct Seven;

    impl Entropy for Seven {
        fn fill(&mut self, buf: &mut [u8]) {
            buf.fill(7);
        }
    }

    /// The domain's view of the kit pointers, and every event it journaled.
    pub struct Kits {
        pub view: MemView,
        pub journaled: Vec<NewEvent>,
    }

    impl Kits {
        pub fn new() -> Kits {
            Kits {
                view: MemView::new(),
                journaled: Vec::new(),
            }
        }

        /// Decides `cmd` at `now` and applies what it journals. A `StartCanary` is preceded by the record of its
        /// candidate's content for the scope, as the role's `kit-put` leaves it: the controller refuses to promote
        /// content it did not admit for that scope.
        pub fn submit(&mut self, cmd: Cmd, now: i64) -> Result<(), Rejection> {
            if let Cmd::StartCanary { scope, candidate, .. } = &cmd
                && kordlet_domain::command::kit::variant_scope(&self.view, candidate).is_none()
            {
                let put = Cmd::RecordVariant {
                    scope: scope.clone(),
                    variant: candidate.clone(),
                    files: 1,
                    bytes: 1,
                    by: "eval".into(),
                };
                self.decide(put, now)?;
            }
            self.decide(cmd, now)
        }

        fn decide(&mut self, cmd: Cmd, now: i64) -> Result<(), Rejection> {
            let config = Config::default();
            let flags = Flags::none();
            let mut entropy = Seven;
            let mut ctx = Ctx {
                view: &self.view,
                now: TsUs(now),
                config: &config,
                flags: &flags,
                prompts: &NoKit,
                entropy: &mut entropy,
            };
            let d = decide(&mut ctx, Submission::new(Command::Kit(cmd), Actor::new("eval")))?;
            self.view.apply_events(&d.events);
            self.journaled.extend(d.events);
            Ok(())
        }

        pub fn pointer(&self, scope: &str) -> Pointer {
            let doc = self
                .view
                .entity(EntityKind::new(kordlet_domain::command::kit::KIND), scope);
            Pointer::from_doc(scope, doc.as_ref())
        }
    }
}

#[cfg(test)]
mod tests {
    use kordlet_types::Event;
    use kordlet_types::events::kit::KitEvent;

    use super::journal::Kits;
    use super::*;

    #[test]
    fn a_rollback_is_one_move_back_with_its_cause() {
        let mut p = Pointers::default();
        p.promote("demo", "k1");
        p.promote("demo", "k2");
        let m = p
            .rollback("demo", "first-pass test failures rose after 12 cards")
            .unwrap();
        assert_eq!((m.from.as_str(), m.to.as_str()), ("k2", "k1"));
        assert_eq!(p.champion("demo"), Some("k1"));
        assert!(p.rollback("demo", "again").is_none(), "nothing older");
    }

    fn promote(kits: &mut Kits, scope: &str, variant: &str, now: i64) {
        kits.submit(
            Cmd::SetChampion {
                scope: scope.into(),
                variant: Some(variant.into()),
                reason: "promoted".into(),
                cause: None,
                by: ACTOR.into(),
                expect_latest_us: None,
            },
            now,
        )
        .unwrap();
    }

    #[test]
    fn a_rollback_is_one_journaled_pointer_move_that_never_overwrites_a_newer_move() {
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let mut kits = Kits::new();
        promote(&mut kits, "project:demo", &a, 1);
        promote(&mut kits, "project:demo", &b, 2);
        let before = kits.journaled.len();
        let cause = "first-pass test failures rose above the champion's 20% after 9 cards";
        // A rollback needs no mode: it only restores the kit in force before, so it is built whatever the mode.
        // The sealed audit's revert to any other kit stays inert outside auto.
        for mode in [Mode::Off, Mode::Observe, Mode::Shadow] {
            assert!(matches!(
                revert_to(&kits.pointer("project:demo"), Some(a.clone()), cause, mode),
                Err(Refused::Inert(_))
            ));
        }
        let cmd = rollback(&kits.pointer("project:demo"), &b, cause).unwrap();
        kits.submit(cmd.clone(), 3).unwrap();
        assert_eq!(kits.journaled.len(), before + 1, "one journaled event");
        let Event::Kit(KitEvent::ChampionSet(e)) = &kits.journaled[before].event else {
            panic!("a pointer move");
        };
        assert_eq!(
            (e.variant.as_deref(), e.reason.as_str(), e.cause.as_deref()),
            (Some(a.as_str()), "rolled_back", Some(cause))
        );
        assert_eq!(kits.pointer("project:demo").champion, Some(a.clone()));
        // The same rollback again is refused: the latest move is no longer the promotion of b.
        assert!(matches!(
            rollback(&kits.pointer("project:demo"), &b, cause),
            Err(Refused::Moved(_))
        ));
        // A stale command (built before the owner moved the pointer) is refused by the domain.
        promote(&mut kits, "project:demo", &b, 4);
        let stale = rollback(&kits.pointer("project:demo"), &b, cause).unwrap();
        kits.submit(
            Cmd::SetChampion {
                scope: "project:demo".into(),
                variant: None,
                reason: "owner".into(),
                cause: None,
                by: "owner".into(),
                expect_latest_us: None,
            },
            5,
        )
        .unwrap();
        assert!(kits.submit(stale, 6).is_err(), "the owner's newer move stands");
        assert_eq!(kits.pointer("project:demo").champion, None);
        assert!(matches!(
            revert_to(&kits.pointer("project:demo"), Some(a.clone()), " ", Mode::Auto),
            Err(Refused::NoCause)
        ));
    }
}
