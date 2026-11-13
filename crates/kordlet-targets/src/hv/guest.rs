//! The hypervisor guest target (`ARCHITECTURE.md` 8.2, P8-06): commands inside a VM through the guest agent.
//!
//! Guest exec is classified like an SSH command, by the guest profile's read-only and mutating prefixes
//! (`crate::ssh::SshProfile::tier_of`), and runs through the node's guest agent; a dead agent answers `unknown`, to be
//! observed. The tiers and the never-resend rule are the SSH target's.

use crate::ssh::SshProfile;

/// A guest: its VM id on a node and the profile that classifies its commands.
#[derive(Debug, Clone, PartialEq)]
pub struct HvGuest {
    pub node_uri: String,
    pub vmid: u32,
    pub profile: SshProfile,
}

impl HvGuest {
    /// The URI of the guest: `<node>/vm/<vmid>`.
    pub fn uri(&self) -> String {
        format!("{}/vm/{}", self.node_uri, self.vmid)
    }

    /// The tier of a command inside the guest.
    pub fn tier_of(&self, argv: &[String]) -> u8 {
        self.profile.tier_of(argv)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_commands_are_classified_like_ssh_commands() {
        let g = HvGuest {
            node_uri: "hv:lab".into(),
            vmid: 101,
            profile: SshProfile {
                host: "unused".into(),
                uri: "hv:lab/vm/101".into(),
                read_only: vec![vec!["uptime".into()]],
                mutating: vec![],
                mutating_tier: 2,
                highest_tier: 3,
                protected_children: vec![],
                blast_radius: "vm".into(),
                observe: vec![],
                facts_ttl_s: 60,
            },
        };
        assert_eq!(g.uri(), "hv:lab/vm/101");
        assert_eq!(g.tier_of(&["uptime".into()]), 0);
        assert_eq!(g.tier_of(&["shutdown".into(), "-h".into(), "now".into()]), 3);
    }
}
