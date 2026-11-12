//! The capability that every network call and every secret read needs.
//!
//! A [`LiveGrant`] is the structural dry run of `ARCHITECTURE.md` 10.1: a function that may touch the network or read
//! a credential takes a grant as an argument, so code that was never handed one cannot do either. A grant is issued
//! only in the role entry points of the binary and in the test kit (`cargo xtask check-boundaries` enforces the call
//! sites); everything else receives one and may hand it on by cloning.
//!
//! A grant cannot be made any other way. Its field is private, it has no `Default`, and it cannot be deserialised:
//!
//! ```compile_fail,E0451
//! let grant = kordlet_net::LiveGrant { reason: "forged" };
//! ```
//!
//! ```compile_fail,E0277
//! let grant: kordlet_net::LiveGrant = Default::default();
//! ```
//!
//! ```compile_fail,E0277
//! let grant: kordlet_net::LiveGrant = serde_json::from_str("{}").unwrap();
//! ```
//!
//! This file is a frozen safety surface (`frozen.d/`).

use std::fmt;

/// Permission to touch the network or read a secret. Cloning hands a grant on; it never issues one.
#[derive(Clone)]
pub struct LiveGrant {
    reason: &'static str,
}

impl LiveGrant {
    /// Issues a grant. Call sites are allowlisted by `cargo xtask check-boundaries`. The reason is a fixed string
    /// that names the role ("controller", "worker", "test"), never data.
    pub fn issue(reason: &'static str) -> Self {
        tracing::debug!(reason, "live grant issued");
        LiveGrant { reason }
    }

    /// Why the grant was issued, as given to [`LiveGrant::issue`].
    pub fn reason(&self) -> &'static str {
        self.reason
    }
}

impl fmt::Debug for LiveGrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LiveGrant").field("reason", &self.reason).finish()
    }
}

/// A grant for this crate's own unit tests, issued here so that the one allowlisted call site in this crate stays
/// this file. It does not exist outside `cargo test`.
#[cfg(test)]
pub(crate) fn test_grant() -> LiveGrant {
    LiveGrant::issue("test")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_grant_can_be_handed_on_by_cloning() {
        let grant = LiveGrant::issue("test");
        let second = grant.clone();
        assert_eq!(second.reason(), "test");
    }

    #[test]
    fn a_grant_is_shareable_across_threads() {
        fn assert_send_sync<T: Send + Sync + Clone + 'static>() {}
        assert_send_sync::<LiveGrant>();
    }

    #[test]
    fn the_debug_form_names_only_the_reason() {
        assert_eq!(
            format!("{:?}", LiveGrant::issue("worker")),
            "LiveGrant { reason: \"worker\" }"
        );
    }
}
