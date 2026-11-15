//! Secret slots, redaction, canary helpers, signing and custody. Reading a secret needs a LiveGrant.
//!
//! Part of the Kordlet v2 workspace. Modules marked "Not built yet" are stubs that the work package owning them fills.

pub mod canary;
pub mod custody;
pub mod dpapi;
pub mod file;
pub mod keychain;
pub mod mac;
pub mod redact;
pub mod seal;
pub mod sign;
pub mod slots;

pub use redact::redact;
pub use sign::{PublicKey, Signature, Signer, verify};
pub use slots::{Secret, SecretError, SecretStore, Slot};
