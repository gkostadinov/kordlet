//! Ed25519 signing with fixed domain-separation strings (`ARCHITECTURE.md` 10.2, 10.3).
//!
//! Every signature is made over `domain || 0x00 || message`, where `domain` is one of [`DOMAINS`]. A signature made
//! for one purpose (a permit) therefore never verifies for another (a release manifest), even under the same key.
//! The strings are frozen by test: changing one invalidates every signature made under it.
//!
//! A [`Signer`] holds its private key, prints only its public key, and zeroes the key on drop.
//!
//! This file is a frozen safety surface (`frozen.d/`).

use std::fmt;

use ed25519_dalek::{Signer as _, SigningKey, VerifyingKey};
use kordlet_types::Entropy;
use zeroize::Zeroizing;

use crate::slots::{Secret, SecretError};

/// Permits for effects and approvals.
pub const PERMIT: &str = "kordlet/permit/v1";
/// Receipts of performed effects.
pub const RECEIPT: &str = "kordlet/receipt/v1";
/// Release manifests.
pub const RELEASE: &str = "kordlet/release/v1";
/// Node identity proofs.
pub const NODE: &str = "kordlet/node/v1";
/// Sentinel messages.
pub const SENTINEL: &str = "kordlet/sentinel/v1";

/// Every domain-separation string. Nothing else may be signed or verified.
pub const DOMAINS: [&str; 5] = [PERMIT, RECEIPT, RELEASE, NODE, SENTINEL];

/// A detached signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signature([u8; 64]);

impl Signature {
    /// The 64 signature bytes.
    pub fn to_bytes(&self) -> [u8; 64] {
        self.0
    }

    /// A signature from its bytes.
    pub fn from_bytes(bytes: [u8; 64]) -> Signature {
        Signature(bytes)
    }

    /// Lower-case hex.
    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }

    /// A signature from 128 hex characters.
    pub fn from_hex(text: &str) -> Option<Signature> {
        let mut bytes = [0u8; 64];
        hex::decode_to_slice(text, &mut bytes).ok()?;
        Some(Signature(bytes))
    }
}

impl serde::Serialize for Signature {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_hex())
    }
}

impl<'de> serde::Deserialize<'de> for Signature {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        Signature::from_hex(&text).ok_or_else(|| serde::de::Error::custom("a signature is 128 hex characters"))
    }
}

/// A public key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicKey([u8; 32]);

impl PublicKey {
    /// The 32 key bytes.
    pub fn to_bytes(&self) -> [u8; 32] {
        self.0
    }

    /// A key from its bytes, when they are a valid curve point.
    pub fn from_bytes(bytes: [u8; 32]) -> Option<PublicKey> {
        VerifyingKey::from_bytes(&bytes).ok().map(|_| PublicKey(bytes))
    }

    /// Lower-case hex.
    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }

    /// A key from 64 hex characters.
    pub fn from_hex(text: &str) -> Option<PublicKey> {
        let mut bytes = [0u8; 32];
        hex::decode_to_slice(text, &mut bytes).ok()?;
        PublicKey::from_bytes(bytes)
    }
}

impl serde::Serialize for PublicKey {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_hex())
    }
}

impl<'de> serde::Deserialize<'de> for PublicKey {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        PublicKey::from_hex(&text).ok_or_else(|| serde::de::Error::custom("a public key is 64 hex characters"))
    }
}

/// Holds a private key.
pub struct Signer {
    key: SigningKey,
}

impl Signer {
    /// A new key from the given entropy.
    pub fn generate(entropy: &mut dyn Entropy) -> Signer {
        let mut seed = Zeroizing::new([0u8; 32]);
        entropy.fill(seed.as_mut());
        Signer::from_seed(&seed)
    }

    /// The key of a 32-byte seed.
    pub fn from_seed(seed: &[u8; 32]) -> Signer {
        Signer {
            key: SigningKey::from_bytes(seed),
        }
    }

    /// The key stored in a secret: the seed as 64 hex characters.
    pub fn from_secret(secret: &Secret) -> Result<Signer, SecretError> {
        let text = secret.expose_str().ok_or(SecretError::InvalidValue)?;
        let mut seed = Zeroizing::new([0u8; 32]);
        hex::decode_to_slice(text.trim(), seed.as_mut()).map_err(|_| SecretError::InvalidValue)?;
        Ok(Signer::from_seed(&seed))
    }

    /// The seed as a secret of 64 hex characters, for storing in a slot.
    pub fn to_secret(&self) -> Secret {
        let seed = Zeroizing::new(self.key.to_bytes());
        Secret::from_string(hex::encode(seed.as_ref()))
    }

    /// The public key.
    pub fn public_key(&self) -> PublicKey {
        PublicKey(self.key.verifying_key().to_bytes())
    }

    /// Signs a message under a domain string such as `kordlet/permit/v1`.
    ///
    /// # Panics
    ///
    /// When `domain` is not one of [`DOMAINS`]. Domains are constants, so this is a programming error that the first
    /// test finds.
    pub fn sign(&self, domain: &'static str, msg: &[u8]) -> Signature {
        assert!(DOMAINS.contains(&domain), "unknown signing domain");
        Signature(self.key.sign(&framed(domain, msg)).to_bytes())
    }
}

impl fmt::Debug for Signer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Signer")
            .field("public_key", &self.public_key().to_hex())
            .finish_non_exhaustive()
    }
}

/// Verifies a signature made under the same domain string. An unknown domain never verifies.
pub fn verify(key: &PublicKey, domain: &'static str, msg: &[u8], sig: &Signature) -> bool {
    if !DOMAINS.contains(&domain) {
        return false;
    }
    let Ok(key) = VerifyingKey::from_bytes(&key.0) else {
        return false;
    };
    let sig = ed25519_dalek::Signature::from_bytes(&sig.0);
    key.verify_strict(&framed(domain, msg), &sig).is_ok()
}

fn framed(domain: &str, msg: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(domain.len() + 1 + msg.len());
    out.extend_from_slice(domain.as_bytes());
    out.push(0);
    out.extend_from_slice(msg);
    out
}

/// Entropy from the operating system.
#[derive(Debug, Clone, Copy, Default)]
pub struct OsEntropy;

impl Entropy for OsEntropy {
    fn fill(&mut self, buf: &mut [u8]) {
        // The operating system's generator does not fail on supported platforms; a failure here is not recoverable.
        getrandom::fill(buf).expect("the operating system's random generator failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signer() -> Signer {
        Signer::from_seed(&[7u8; 32])
    }

    #[test]
    fn the_domain_strings_are_frozen() {
        assert_eq!(
            DOMAINS,
            [
                "kordlet/permit/v1",
                "kordlet/receipt/v1",
                "kordlet/release/v1",
                "kordlet/node/v1",
                "kordlet/sentinel/v1"
            ]
        );
    }

    #[test]
    fn the_signature_encoding_is_frozen() {
        // A known answer, checked against an independent Ed25519 implementation over `kordlet/permit/v1\0demo`.
        let sig = signer().sign(PERMIT, b"demo");
        assert_eq!(
            signer().public_key().to_hex(),
            "ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c"
        );
        assert_eq!(
            sig.to_hex(),
            "35ee49ddbd5e7642245c7a62d06b5cfc747212fc8b9f29845ae97d9ce34a421f\
             94851ca172713f453b921f12677d18554e515e4d182b365f2be34b39e93da80a"
        );
    }

    #[test]
    fn a_signature_verifies_only_under_its_own_domain() {
        let s = signer();
        let key = s.public_key();
        for domain in DOMAINS {
            let sig = s.sign(domain, b"message");
            for other in DOMAINS {
                assert_eq!(
                    verify(&key, other, b"message", &sig),
                    domain == other,
                    "{domain} under {other}"
                );
            }
            assert!(!verify(&key, domain, b"messagE", &sig));
            assert!(!verify(&key, "kordlet/other/v1", b"message", &sig));
        }
    }

    #[test]
    fn a_signature_does_not_verify_under_another_key() {
        let sig = signer().sign(RELEASE, b"m");
        let other = Signer::from_seed(&[8u8; 32]).public_key();
        assert!(!verify(&other, RELEASE, b"m", &sig));
    }

    #[test]
    fn domain_and_message_cannot_be_shifted() {
        // `domain || 0 || msg` is unambiguous: moving bytes between the domain and the message breaks it.
        let s = signer();
        let sig = s.sign(NODE, b"\0x");
        assert!(!verify(&s.public_key(), NODE, b"x", &sig));
    }

    #[test]
    #[should_panic(expected = "unknown signing domain")]
    fn an_unknown_domain_is_never_signed() {
        signer().sign("kordlet/other/v1", b"m");
    }

    #[test]
    fn keys_and_signatures_round_trip() {
        let s = Signer::generate(&mut OsEntropy);
        let sig = s.sign(SENTINEL, b"m");
        let key = PublicKey::from_hex(&s.public_key().to_hex()).unwrap();
        let sig2: Signature = serde_json::from_value(serde_json::to_value(&sig).unwrap()).unwrap();
        assert!(verify(&key, SENTINEL, b"m", &sig2));
        let restored = Signer::from_secret(&s.to_secret()).unwrap();
        assert_eq!(restored.public_key(), s.public_key());
        assert!(PublicKey::from_hex("zz").is_none());
        assert!(Signature::from_hex("00").is_none());
        assert!(Signer::from_secret(&Secret::from_string("not hex".to_string())).is_err());
    }

    #[test]
    fn debug_shows_only_the_public_key() {
        let text = format!("{:?}", signer());
        assert!(text.contains(&signer().public_key().to_hex()));
        assert!(!text.contains(&hex::encode([7u8; 32])));
    }
}
