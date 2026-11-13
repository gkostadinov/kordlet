//! Learning modes per scope (`ARCHITECTURE.md` 7.4, 7.8, P7-02). A frozen safety surface (F6).
//!
//! Each kit scope has a mode: `off` (nothing learned), `observe` (cases are collected and scored, nothing is
//! proposed), `shadow` (candidates are evaluated beside the champion, never served) and `auto` (the gate may promote).
//! A change is journaled as `eval.mode_set`. A scope enters `shadow` or `auto` only where custody isolation is
//! `isolated`: on a `shared_user` host a bypass session could read the gate and sealed material, so neither exists
//! there and the gate cannot run. `observe` and `off` are always allowed.

use std::collections::BTreeMap;

use kordlet_types::events::eval::{EvalEvent, ModeSet};
use kordlet_types::{Event, NewEvent, TsUs};

/// A learning mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Mode {
    #[default]
    Off,
    Observe,
    Shadow,
    Auto,
}

impl Mode {
    pub const ALL: [Mode; 4] = [Mode::Off, Mode::Observe, Mode::Shadow, Mode::Auto];

    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::Observe => "observe",
            Mode::Shadow => "shadow",
            Mode::Auto => "auto",
        }
    }

    pub fn parse(text: &str) -> Option<Mode> {
        Mode::ALL.into_iter().find(|m| m.as_str() == text)
    }

    /// Whether the mode needs gate and sealed material.
    pub fn needs_gate(self) -> bool {
        matches!(self, Mode::Shadow | Mode::Auto)
    }
}

/// The custody isolation fact of the controller's host (`ARCHITECTURE.md` 10.2), as the controller journals it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Custody {
    Isolated,
    SharedUser,
}

impl Custody {
    pub fn as_str(self) -> &'static str {
        match self {
            Custody::Isolated => "isolated",
            Custody::SharedUser => "shared_user",
        }
    }

    /// Anything but `isolated` reads as `shared_user`: the fact fails closed.
    pub fn parse(text: &str) -> Custody {
        if text == "isolated" {
            Custody::Isolated
        } else {
            Custody::SharedUser
        }
    }
}

/// Why a mode change was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ModeError {
    #[error("{0} needs custody isolation; this host is shared_user")]
    SharedUser(&'static str),
    #[error("the scope already is in {0}")]
    Unchanged(&'static str),
    #[error("unknown kit scope")]
    Scope,
}

/// The mode of every scope, folded from `eval.mode_set`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModeTable {
    modes: BTreeMap<String, Mode>,
}

impl ModeTable {
    pub fn new() -> ModeTable {
        ModeTable::default()
    }

    /// A scope's mode; `off` until set.
    pub fn mode(&self, scope: &str) -> Mode {
        self.modes.get(scope).copied().unwrap_or_default()
    }

    /// Folds one journaled event.
    pub fn apply(&mut self, event: &EvalEvent) {
        let EvalEvent::ModeSet(m) = event;
        if let Some(mode) = Mode::parse(&m.mode) {
            self.modes.insert(m.scope.clone(), mode);
        }
    }

    /// Decides a change: the event to journal, or why not.
    pub fn set(&self, scope: &str, mode: Mode, custody: Custody, by: &str, now: TsUs) -> Result<NewEvent, ModeError> {
        if kordlet_domain::command::kit::scope_layer(scope).is_none() {
            return Err(ModeError::Scope);
        }
        if mode.needs_gate() && custody != Custody::Isolated {
            return Err(ModeError::SharedUser(mode.as_str()));
        }
        let previous = self.mode(scope);
        if previous == mode {
            return Err(ModeError::Unchanged(mode.as_str()));
        }
        Ok(NewEvent {
            stream: format!("eval:mode:{scope}"),
            event: Event::Eval(EvalEvent::ModeSet(ModeSet {
                scope: scope.to_string(),
                mode: mode.as_str().to_string(),
                previous: previous.as_str().to_string(),
                custody: custody.as_str().to_string(),
                by: by.to_string(),
                at_us: now.0,
            })),
            actor: by.to_string(),
            cause: None,
            corr: None,
        })
    }

    /// Scopes in `shadow` or `auto` while the host is not isolated: they fall back to `observe` (the caller journals
    /// the returned changes).
    pub fn demote_for(&self, custody: Custody, now: TsUs) -> Vec<NewEvent> {
        if custody == Custody::Isolated {
            return Vec::new();
        }
        self.modes
            .iter()
            .filter(|(_, m)| m.needs_gate())
            .filter_map(|(scope, _)| self.set(scope, Mode::Observe, custody, "system", now).ok())
            .collect()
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

#[cfg(test)]
mod tests {
    use super::*;

    fn fold(table: &mut ModeTable, e: &NewEvent) {
        if let Event::Eval(ev) = &e.event {
            table.apply(ev);
        }
    }

    #[test]
    fn shadow_and_auto_need_an_isolated_host_and_observe_never_does() {
        let mut t = ModeTable::new();
        assert_eq!(t.mode("project:demo"), Mode::Off);
        assert_eq!(
            t.set("project:demo", Mode::Shadow, Custody::SharedUser, "owner", TsUs(1)),
            Err(ModeError::SharedUser("shadow"))
        );
        assert_eq!(
            t.set("project:demo", Mode::Auto, Custody::parse("unknown"), "owner", TsUs(1)),
            Err(ModeError::SharedUser("auto")),
            "an unknown custody fact fails closed"
        );
        let e = t
            .set("project:demo", Mode::Observe, Custody::SharedUser, "owner", TsUs(1))
            .unwrap();
        fold(&mut t, &e);
        assert_eq!(t.mode("project:demo"), Mode::Observe);
        let e = t
            .set("project:demo", Mode::Auto, Custody::Isolated, "owner", TsUs(2))
            .unwrap();
        fold(&mut t, &e);
        assert_eq!(t.mode("project:demo"), Mode::Auto);
        // The host loses isolation: the scope falls back to observe.
        let demoted = t.demote_for(Custody::SharedUser, TsUs(3));
        assert_eq!(demoted.len(), 1);
        fold(&mut t, &demoted[0]);
        assert_eq!(t.mode("project:demo"), Mode::Observe);
        assert_eq!(
            t.set("nowhere", Mode::Observe, Custody::Isolated, "o", TsUs(4)),
            Err(ModeError::Scope)
        );
    }
}
