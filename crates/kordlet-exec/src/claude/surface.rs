//! The L0 kit surface of Claude Code: the composed stage prompt and per-session flags only.
//!
//! Installing L0 writes nothing: the stage prompt reaches the session on its standard input and the isolation flags
//! are part of the session's argv, so no global configuration, login or settings file of the CLI is read or touched.
//! The layers above L0 add files under the session directory through this same trait when they are built.

use std::path::Path;

use kordlet_kit::{InstallReceipt, KitSurface, ResolvedKit};

/// The surface that installs a resolved kit for Claude Code sessions.
#[derive(Debug, Default, Clone, Copy)]
pub struct ClaudeSurface;

impl ClaudeSurface {
    /// The flags a kit adds to a session's argv. L0 adds none: the stage and the sandbox decide every flag.
    pub fn session_flags(&self) -> Vec<String> {
        Vec::new()
    }
}

impl KitSurface for ClaudeSurface {
    fn install(&self, _kit: &ResolvedKit, _session_dir: &Path) -> InstallReceipt {
        InstallReceipt
    }

    fn uninstall(&self, _receipt: &InstallReceipt) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installing_l0_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let surface = ClaudeSurface;
        let receipt = surface.install(&ResolvedKit, dir.path());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        assert!(surface.session_flags().is_empty());
        surface.uninstall(&receipt);
    }
}
