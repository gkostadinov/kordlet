//! Learning modes per scope (`ARCHITECTURE.md` 7.4, 7.8, P7-02). A frozen safety surface (F6).
//!
//! Each kit scope has a mode: `off` (nothing learned), `observe` (cases are collected and scored, nothing is
//! proposed), `shadow` (candidates are evaluated beside the champion, never served) and `auto` (the gate may promote).
//! A change is journaled as `eval.mode_set`. A scope enters `shadow` or `auto` only where custody isolation is
//! `isolated`: on a `shared_user` host a bypass session could read the gate and sealed material, so neither exists
//! there and the gate cannot run. `observe` and `off` are always allowed.
//!
//! A scope enters `auto` only with a passing power test as well ([`PowerEvidence`]): the power curve the role stored
//! for the scope (`crate::gate::power_test`) must reach [`POWER_TARGET`] at the scope's observed case volume per
//! gate window, so the gate can tell a real improvement from noise there before it may promote anything. A scope
//! with no stored curve or volume has no evidence and stays out of `auto`.
//!
//! Only `auto` serves: [`serving`] is the one check the canary and the sealed audit make before they act, so in
//! `off`, `observe` and `shadow` nothing is promoted, canaried or reverted. A rollback is the one exception: it only
//! restores the kit in force before the loop's own promotion, so it is allowed in every mode, and a scope that leaves
//! `auto` while a canary is in flight is rolled back (`crate::canary::Rollout::left_auto`) instead of keeping an
//! unwatched candidate as its champion.

use std::collections::BTreeMap;

use kordlet_types::events::eval::{EvalEvent, ModeSet};
use kordlet_types::{Event, NewEvent, TsUs};

use crate::gate::POWER_TARGET;
use crate::store::EvalStore;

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

    /// Whether the loop may change what live cards are served: promote, canary, revert. Only `auto`. (A rollback to
    /// the kit in force before is a safety action allowed in every mode, `crate::rollback::rollback`.)
    pub fn serves(self) -> bool {
        self == Mode::Auto
    }
}

/// The loop was asked to act in a scope whose mode does not serve: nothing happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the scope is in {0}: nothing is promoted, canaried or reverted")]
pub struct Inert(pub &'static str);

/// The check every serving action makes first: `Ok` only in `auto`.
pub fn serving(mode: Mode) -> Result<(), Inert> {
    if mode.serves() {
        Ok(())
    } else {
        Err(Inert(mode.as_str()))
    }
}

/// What the power test says about a scope: its stored power curve and its observed volume.
#[derive(Debug, Clone, PartialEq)]
pub struct PowerEvidence {
    /// `(cases, power)` as the role stored them.
    pub points: Vec<(u64, f64)>,
    /// Replay cases per gate window, as the role observed them.
    pub volume: f64,
}

impl PowerEvidence {
    /// The scope's evidence in `store`, when the role has stored both a curve and an observed volume.
    pub fn from_store(store: &EvalStore, scope: &str) -> Option<PowerEvidence> {
        let points: Vec<(u64, f64)> = serde_json::from_str(&store.meta(&format!("power:{scope}"))?).ok()?;
        let observed: crate::store::Observed = serde_json::from_str(&store.meta(&format!("observed:{scope}"))?).ok()?;
        Some(PowerEvidence {
            points,
            volume: observed.replay_per_window,
        })
    }

    /// The power at the observed volume, read from the curve: the stored point with the most cases not above the
    /// volume (the curve rises with the cases, so this never overstates it); zero when there is none.
    pub fn at_volume(&self) -> f64 {
        let at = if self.volume.is_finite() {
            self.volume.max(0.0).floor() as u64
        } else {
            0
        };
        self.points
            .iter()
            .filter(|(n, p)| *n <= at && p.is_finite())
            .max_by_key(|(n, _)| *n)
            .map_or(0.0, |(_, p)| *p)
    }

    /// Whether the curve reaches the target at the observed volume.
    pub fn passes(&self) -> bool {
        self.at_volume() >= POWER_TARGET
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
    #[error("auto needs a passing power test: {0}")]
    PowerTest(String),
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
        let EvalEvent::ModeSet(m) = event else {
            return;
        };
        if let Some(mode) = Mode::parse(&m.mode) {
            self.modes.insert(m.scope.clone(), mode);
        }
    }

    /// Decides a change: the event to journal, or why not. `power` is the scope's power-test evidence
    /// ([`PowerEvidence::from_store`]); only `auto` reads it.
    pub fn set(
        &self,
        scope: &str,
        mode: Mode,
        custody: Custody,
        power: Option<&PowerEvidence>,
        by: &str,
        now: TsUs,
    ) -> Result<NewEvent, ModeError> {
        if kordlet_domain::command::kit::scope_layer(scope).is_none() {
            return Err(ModeError::Scope);
        }
        if mode.needs_gate() && custody != Custody::Isolated {
            return Err(ModeError::SharedUser(mode.as_str()));
        }
        if mode == Mode::Auto {
            match power {
                None => {
                    return Err(ModeError::PowerTest(
                        "no power curve and case volume are stored for this scope yet".into(),
                    ));
                }
                Some(p) if !p.passes() => {
                    return Err(ModeError::PowerTest(format!(
                        "at {:.0} replay cases per gate window the gate detects a real improvement {:.0}% of the time, below {:.0}%",
                        p.volume.max(0.0),
                        100.0 * p.at_volume(),
                        100.0 * POWER_TARGET
                    )));
                }
                Some(_) => {}
            }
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
            .filter_map(|(scope, _)| self.set(scope, Mode::Observe, custody, None, "system", now).ok())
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
        let strong = powered();
        assert_eq!(
            t.set(
                "project:demo",
                Mode::Shadow,
                Custody::SharedUser,
                None,
                "owner",
                TsUs(1)
            ),
            Err(ModeError::SharedUser("shadow"))
        );
        assert_eq!(
            t.set(
                "project:demo",
                Mode::Auto,
                Custody::parse("unknown"),
                Some(&strong),
                "owner",
                TsUs(1)
            ),
            Err(ModeError::SharedUser("auto")),
            "an unknown custody fact fails closed, whatever the power"
        );
        let e = t
            .set(
                "project:demo",
                Mode::Observe,
                Custody::SharedUser,
                None,
                "owner",
                TsUs(1),
            )
            .unwrap();
        fold(&mut t, &e);
        assert_eq!(t.mode("project:demo"), Mode::Observe);
        let e = t
            .set(
                "project:demo",
                Mode::Auto,
                Custody::Isolated,
                Some(&strong),
                "owner",
                TsUs(2),
            )
            .unwrap();
        fold(&mut t, &e);
        assert_eq!(t.mode("project:demo"), Mode::Auto);
        // The host loses isolation: the scope falls back to observe.
        let demoted = t.demote_for(Custody::SharedUser, TsUs(3));
        assert_eq!(demoted.len(), 1);
        fold(&mut t, &demoted[0]);
        assert_eq!(t.mode("project:demo"), Mode::Observe);
        assert_eq!(
            t.set("nowhere", Mode::Observe, Custody::Isolated, None, "o", TsUs(4)),
            Err(ModeError::Scope)
        );
    }

    /// Evidence from the power test itself at a volume where it passes.
    fn powered() -> PowerEvidence {
        let curve = crate::gate::power_test(&crate::gate::ScopeVolume {
            min_cases: 20,
            per_window: 60.0,
            cases_per_card: 1.0,
        });
        assert!(curve.passes());
        PowerEvidence {
            points: curve.points,
            volume: 60.0,
        }
    }

    #[test]
    fn auto_needs_a_passing_power_test_at_the_observed_volume_and_shadow_does_not() {
        let t = ModeTable::new();
        let iso = Custody::Isolated;
        assert!(
            matches!(
                t.set("project:demo", Mode::Auto, iso, None, "owner", TsUs(1)),
                Err(ModeError::PowerTest(_))
            ),
            "no stored curve, no auto"
        );
        // The owner's volume today: a handful of replay cases a window, far below what the gate needs.
        let thin = crate::gate::power_test(&crate::gate::ScopeVolume {
            min_cases: 20,
            per_window: 24.0,
            cases_per_card: 1.0,
        });
        assert!(!thin.passes());
        let thin = PowerEvidence {
            points: thin.points,
            volume: 24.0,
        };
        match t.set("project:demo", Mode::Auto, iso, Some(&thin), "owner", TsUs(1)) {
            Err(ModeError::PowerTest(why)) => assert!(why.contains("below 80%"), "{why}"),
            other => panic!("{other:?}"),
        }
        assert!(
            t.set("project:demo", Mode::Shadow, iso, None, "owner", TsUs(1)).is_ok(),
            "shadow evaluates and never serves: it needs isolation, not power"
        );
        // A curve that reaches the target only at more cases than the scope sees does not pass.
        let short = PowerEvidence {
            points: vec![(20, 0.3), (49, 0.81), (98, 0.99)],
            volume: 48.9,
        };
        assert_eq!(short.at_volume(), 0.3);
        assert!(
            t.set("project:demo", Mode::Auto, iso, Some(&short), "o", TsUs(1))
                .is_err()
        );
        let enough = PowerEvidence {
            volume: 49.0,
            ..short.clone()
        };
        assert!(enough.passes());
        assert!(
            t.set("project:demo", Mode::Auto, iso, Some(&enough), "o", TsUs(1))
                .is_ok()
        );
        let nan = PowerEvidence {
            volume: f64::NAN,
            ..short
        };
        assert!(!nan.passes(), "a volume that is not a number has no power");
    }

    #[test]
    fn the_power_evidence_is_read_from_what_the_role_stored() {
        let dir = tempfile::tempdir().unwrap();
        let store = EvalStore::open(
            dir.path(),
            Custody::SharedUser,
            crate::isolation::IsolationLevel::SandboxOnly,
        )
        .unwrap();
        assert_eq!(PowerEvidence::from_store(&store, "project:demo"), None);
        store
            .record_power_curve("project:demo", &[(20, 0.4), (60, 0.9)])
            .unwrap();
        assert_eq!(
            PowerEvidence::from_store(&store, "project:demo"),
            None,
            "a curve without an observed volume is no evidence"
        );
        store
            .record_observed(
                "project:demo",
                &crate::store::Observed {
                    replay_per_window: 61.0,
                    ..Default::default()
                },
            )
            .unwrap();
        let p = PowerEvidence::from_store(&store, "project:demo").unwrap();
        assert!(p.passes() && p.at_volume() == 0.9);
        assert_eq!(serving(Mode::Auto), Ok(()));
        for m in [Mode::Off, Mode::Observe, Mode::Shadow] {
            assert_eq!(serving(m), Err(Inert(m.as_str())));
        }
    }
}
