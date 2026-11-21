//! Stops (BUILD_PLAN P4-01, `ARCHITECTURE.md` 4.10): what a parked run shows the owner when only the owner can move
//! it. The types are in `kordlet_types::events::wait` (a stop travels inside `wait.opened`) and the table of which
//! cause becomes which stop is [`crate::wait::parking_for`]; this module holds the rules every stop keeps:
//!
//! - one primary action, and never "start over": a stop resumes the work it kept, it does not throw it away;
//! - a headline of one short sentence, a cause (`because`), and what was kept;
//! - the secondary actions are distinct from the primary and from each other;
//! - the class is one of the six (closed by the type).

use kordlet_types::events::wait::{Stop, StopAction};

/// The longest headline: one short sentence the owner reads first.
pub const MAX_HEADLINE_CHARS: usize = 120;

/// Words of an action id that would throw the kept work away, which no stop offers as its primary action. An id is
/// matched by its words (split on `_`, `-` and `.`, any case), so `Start_Over` and `restart_run` are caught too.
pub const START_OVER: [&str; 5] = ["restart", "reset", "startover", "start over", "new run"];

/// Whether action id `id` starts over.
pub fn starts_over(id: &str) -> bool {
    let words: Vec<String> = id
        .split(['_', '-', '.', ' '])
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    let joined = words.join(" ");
    words.iter().any(|w| START_OVER.contains(&w.as_str()))
        || START_OVER.iter().any(|p| p.contains(' ') && joined.contains(p))
}

/// Whether `headline` holds more than one sentence: a `.`, `!` or `?` followed by a space and a capital letter
/// (so "Retry v1.5" is one sentence and "It stopped. Then it failed" two).
fn several_sentences(headline: &str) -> bool {
    let chars: Vec<char> = headline.chars().collect();
    chars
        .windows(3)
        .any(|w| matches!(w[0], '.' | '!' | '?') && w[1] == ' ' && w[2].is_uppercase())
}

/// Why a stop breaks the rules.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StopRule {
    #[error("the headline must be one sentence of 1 to {MAX_HEADLINE_CHARS} characters")]
    Headline,
    #[error("a stop says why it stopped")]
    NoCause,
    #[error("a stop says what was kept")]
    NothingKept,
    #[error("the primary action needs an id and a label")]
    PrimaryEmpty,
    #[error("the primary action may not start over ({0})")]
    StartsOver(String),
    #[error("action {0} appears twice")]
    Repeated(String),
}

fn action_ok(a: &StopAction) -> bool {
    !a.id.trim().is_empty() && !a.label.trim().is_empty()
}

/// Checks `stop` against the rules of this module.
pub fn check(stop: &Stop) -> Result<(), StopRule> {
    let headline = stop.headline.trim();
    if headline.is_empty() || headline.chars().count() > MAX_HEADLINE_CHARS || several_sentences(headline) {
        return Err(StopRule::Headline);
    }
    if stop.because.trim().is_empty() {
        return Err(StopRule::NoCause);
    }
    if stop.kept.trim().is_empty() {
        return Err(StopRule::NothingKept);
    }
    if !action_ok(&stop.primary) {
        return Err(StopRule::PrimaryEmpty);
    }
    if starts_over(&stop.primary.id) {
        return Err(StopRule::StartsOver(stop.primary.id.clone()));
    }
    let mut seen = vec![stop.primary.id.as_str()];
    for a in &stop.secondary {
        if !action_ok(a) || seen.contains(&a.id.as_str()) {
            return Err(StopRule::Repeated(a.id.clone()));
        }
        seen.push(a.id.as_str());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use kordlet_types::events::wait::StopClass;

    use super::*;
    use crate::entities::run::BlockCause;
    use crate::wait::{Parking, parking_for};

    fn stop(primary: &str) -> Stop {
        Stop {
            class: StopClass::Decision,
            code: "work_blocked".into(),
            headline: "The work is blocked".into(),
            because: "The test command exited 1".into(),
            tried: Vec::new(),
            kept: "All finished work is kept".into(),
            primary: StopAction {
                id: primary.into(),
                label: "Retry the step".into(),
                tier: 0,
            },
            secondary: vec![StopAction {
                id: "cancel".into(),
                label: "Cancel the run".into(),
                tier: 0,
            }],
            blocks: "This card".into(),
            does_not_block: "Other cards and projects".into(),
            default: None,
        }
    }

    #[test]
    fn every_stop_the_parking_table_makes_keeps_the_rules() {
        let mut stops = 0;
        for cause in BlockCause::ALL {
            if let Parking::Stop {
                class,
                code,
                headline,
                primary,
                blocks,
            } = parking_for(cause)
            {
                stops += 1;
                let mut s = stop(primary.0);
                s.class = class;
                s.code = code.into();
                s.headline = headline.into();
                s.primary.label = primary.1.into();
                s.blocks = blocks.into();
                assert_eq!(check(&s), Ok(()), "{cause:?}");
            }
        }
        assert!(stops > 0, "the table makes stops");
    }

    #[test]
    fn a_stop_never_offers_starting_over_and_has_one_sentence_and_distinct_actions() {
        assert_eq!(check(&stop("retry")), Ok(()));
        assert_eq!(
            check(&stop("start_over")),
            Err(StopRule::StartsOver("start_over".into()))
        );
        let mut two = stop("retry");
        two.headline = "It stopped. Then it failed".into();
        assert_eq!(check(&two), Err(StopRule::Headline));
        let mut repeated = stop("cancel");
        repeated.primary.label = "Cancel".into();
        assert_eq!(check(&repeated), Err(StopRule::Repeated("cancel".into())));
        for id in ["Start_Over", "restart_run", "reset-workspace", "new-run"] {
            assert!(matches!(check(&stop(id)), Err(StopRule::StartsOver(_))), "{id}");
        }
        let mut versioned = stop("retry");
        versioned.headline = "Retry with v1.5 of the tool".into();
        assert_eq!(check(&versioned), Ok(()), "a dotted version is not a second sentence");
        let mut silent = stop("retry");
        silent.because = " ".into();
        assert_eq!(check(&silent), Err(StopRule::NoCause));
    }
}
