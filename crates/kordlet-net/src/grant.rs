//! The capability that every network call and every secret read needs.

/// Permission to touch the network or read a secret. Cloning hands a grant on; it never issues one.
#[derive(Clone)]
pub struct LiveGrant {
    _private: (),
}

impl LiveGrant {
    /// Issues a grant. Call sites are allowlisted by `cargo xtask check-boundaries`.
    pub fn issue(reason: &'static str) -> Self {
        let _ = reason;
        LiveGrant { _private: () }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_grant_can_be_handed_on_by_cloning() {
        let grant = LiveGrant::issue("test");
        let _second = grant.clone();
    }
}
