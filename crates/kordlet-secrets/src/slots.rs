//! Secret slots and the store trait.

use kordlet_net::LiveGrant;

/// A named place that holds one secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot(pub String);

/// A secret value. It has no `Debug` or `Display` and zeroes on drop.
pub struct Secret;

/// Why a secret could not be read or written.
#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    /// The operation is a stub.
    #[error("not built yet")]
    NotBuilt,
}

/// Where secrets live. Reading needs a grant.
pub trait SecretStore: Send + Sync {
    fn read(&self, g: &LiveGrant, slot: &Slot) -> Result<Secret, SecretError>;
    fn write(&self, g: &LiveGrant, slot: &Slot, value: &Secret) -> Result<(), SecretError>;
}
