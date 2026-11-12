//! HMAC-SHA256 for the journal's chain head (`ARCHITECTURE.md` 10.2, "a signed head").
//!
//! The journal keeps a hash chain; its head is authenticated with a key that the journal itself never stores, so a
//! process that can write the database but cannot read the key cannot forge a head. [`MacKey::chain_head`] binds
//! the sequence number and the head hash under a fixed domain string; [`MacKey::verify_chain_head`] compares in
//! constant time.
//!
//! This file is a frozen safety surface (`frozen.d/`).

use std::fmt;

use hmac::{Hmac, Mac};
use sha2::Sha256;
use zeroize::Zeroizing;

use crate::slots::{Secret, SecretError};

/// The domain string of a chain-head tag.
pub const CHAIN_HEAD: &str = "kordlet/chain-head/v1";

/// The shortest key, in bytes.
pub const KEY_MIN_BYTES: usize = 32;

/// A MAC key. It has no `Display`, prints no bytes, and zeroes on drop.
pub struct MacKey {
    key: Zeroizing<Vec<u8>>,
}

impl MacKey {
    /// A key of at least 32 bytes.
    pub fn new(bytes: &[u8]) -> Result<MacKey, SecretError> {
        if bytes.len() < KEY_MIN_BYTES {
            return Err(SecretError::InvalidValue);
        }
        Ok(MacKey {
            key: Zeroizing::new(bytes.to_vec()),
        })
    }

    /// The key stored in a secret as hex (at least 64 hex characters).
    pub fn from_secret(secret: &Secret) -> Result<MacKey, SecretError> {
        let text = secret.expose_str().ok_or(SecretError::InvalidValue)?;
        let bytes = Zeroizing::new(hex::decode(text.trim()).map_err(|_| SecretError::InvalidValue)?);
        MacKey::new(&bytes)
    }

    /// The tag of a message.
    pub fn tag(&self, msg: &[u8]) -> [u8; 32] {
        hmac_sha256(&self.key, msg)
    }

    /// Whether `tag` is the tag of `msg`, compared in constant time.
    pub fn verify(&self, msg: &[u8], tag: &[u8]) -> bool {
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&self.key).expect("HMAC takes a key of any length");
        mac.update(msg);
        mac.verify_slice(tag).is_ok()
    }

    /// The tag of a chain head: the sequence number and the hash of the last event.
    pub fn chain_head(&self, seq: i64, hash: &[u8; 32]) -> [u8; 32] {
        self.tag(&chain_head_message(seq, hash))
    }

    /// Whether `tag` authenticates the chain head.
    pub fn verify_chain_head(&self, seq: i64, hash: &[u8; 32], tag: &[u8]) -> bool {
        self.verify(&chain_head_message(seq, hash), tag)
    }
}

impl fmt::Debug for MacKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MacKey(..)")
    }
}

/// `CHAIN_HEAD || 0x00 || seq (8 bytes, big-endian) || hash`.
pub fn chain_head_message(seq: i64, hash: &[u8; 32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(CHAIN_HEAD.len() + 1 + 8 + 32);
    out.extend_from_slice(CHAIN_HEAD.as_bytes());
    out.push(0);
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(hash);
    out
}

/// HMAC-SHA256 of a message under a key of any length.
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC takes a key of any length");
    mac.update(msg);
    mac.finalize().into_bytes().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_matches_rfc_4231_test_case_2() {
        let tag = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            hex::encode(tag),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn short_keys_are_refused() {
        assert!(MacKey::new(&[1u8; 31]).is_err());
        assert!(MacKey::new(&[1u8; 32]).is_ok());
        assert!(MacKey::from_secret(&Secret::from_string("ab".repeat(31))).is_err());
        assert!(MacKey::from_secret(&Secret::from_string("ab".repeat(32))).is_ok());
        assert!(MacKey::from_secret(&Secret::from_string("zz".repeat(32))).is_err());
    }

    #[test]
    fn a_chain_head_tag_binds_sequence_and_hash() {
        let key = MacKey::new(&[9u8; 32]).unwrap();
        let hash = [3u8; 32];
        let tag = key.chain_head(41, &hash);
        assert!(key.verify_chain_head(41, &hash, &tag));
        assert!(!key.verify_chain_head(42, &hash, &tag));
        assert!(!key.verify_chain_head(41, &[4u8; 32], &tag));
        assert!(!key.verify_chain_head(41, &hash, &tag[..31]));
        let other = MacKey::new(&[8u8; 32]).unwrap();
        assert!(!other.verify_chain_head(41, &hash, &tag));
    }

    #[test]
    fn the_chain_head_framing_is_frozen() {
        let message = chain_head_message(1, &[0u8; 32]);
        assert_eq!(&message[..CHAIN_HEAD.len()], b"kordlet/chain-head/v1");
        assert_eq!(message.len(), CHAIN_HEAD.len() + 1 + 8 + 32);
        assert_eq!(
            &message[CHAIN_HEAD.len() + 1..CHAIN_HEAD.len() + 9],
            &[0, 0, 0, 0, 0, 0, 0, 1]
        );
    }

    #[test]
    fn debug_prints_no_key() {
        assert_eq!(format!("{:?}", MacKey::new(&[0x41u8; 32]).unwrap()), "MacKey(..)");
    }
}
