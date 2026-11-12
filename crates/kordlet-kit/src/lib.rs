//! Kit format, layers, deterministic overlay, validators, hash, render and the narrow-only policy check.
//!
//! Part of the Kordlet v2 workspace. Modules marked "Not built yet" are stubs that the work package owning them fills.

pub mod format;
pub mod hash;
pub mod hooks;
pub mod layers;
pub mod load;
pub mod policy_check;
pub mod render;
pub mod store;
pub mod surface;
pub mod validate;

pub use format::Kit;
pub use layers::ResolvedKit;
pub use surface::{InstallReceipt, KitSurface};
