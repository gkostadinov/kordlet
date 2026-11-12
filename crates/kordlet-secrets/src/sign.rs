//! Ed25519 signing with fixed domain-separation strings.

/// A detached signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signature;

/// A public key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicKey;

/// Holds a private key.
pub struct Signer;

impl Signer {
    /// Signs a message under a domain string such as `kordlet/permit/v1`.
    #[allow(unused)]
    pub fn sign(&self, domain: &'static str, msg: &[u8]) -> Signature {
        todo!()
    }
}

/// Verifies a signature made under the same domain string.
#[allow(unused)]
pub fn verify(key: &PublicKey, domain: &'static str, msg: &[u8], sig: &Signature) -> bool {
    todo!()
}
