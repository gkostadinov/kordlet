//! Windows: no file or network sandbox. A child runs in a Job Object (`tree.rs`) and nothing more, so Windows is
//! excluded from sandboxed phases until it is hardened: only the `bypass` profile may run here.

use super::profile::{SandboxError, SandboxProfile};

/// Refuses every profile but `bypass`.
pub fn check(profile: &SandboxProfile) -> Result<(), SandboxError> {
    if profile.is_bypass() {
        Ok(())
    } else {
        Err(SandboxError::Unsupported(
            "Windows has no file or network sandbox; only the bypass profile runs here".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_bypass_passes() {
        assert!(check(&SandboxProfile::bypass()).is_ok());
        assert!(check(&SandboxProfile::read_only("C:\\w")).unwrap_err().is_unsupported());
        assert!(
            check(&SandboxProfile::workspace_write("C:\\w", vec![]))
                .unwrap_err()
                .is_unsupported()
        );
    }
}
