//! Installing a resolved kit where a provider CLI reads it.

use std::path::Path;

use crate::layers::ResolvedKit;

/// What an install wrote, so it can be removed again.
pub struct InstallReceipt;

/// A provider surface a kit can be installed into.
pub trait KitSurface {
    fn install(&self, kit: &ResolvedKit, session_dir: &Path) -> InstallReceipt;
    fn uninstall(&self, receipt: &InstallReceipt);
}
