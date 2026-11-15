//! Sealed key leases (P5-04): a lease the controller seals to the custody process's static X25519 key, so the worker
//! that relays it neither reads the key nor changes the lease's terms.
//!
//! A seal is `base64(version ‖ ephemeral public key ‖ nonce ‖ AES-256-GCM ciphertext and tag)`. The sender makes a
//! fresh X25519 key for each seal; the shared secret with the recipient's static key goes through HKDF-SHA256 (salt:
//! both public keys, info: [`INFO`]) to a single-use AES-256-GCM key. A shared secret of all zeros (a low-order
//! point) is refused, checked in constant time. The associated data binds the seal to its frame: for a lease, its
//! attempt, slot and expiry ([`lease_aad`]), so a seal moved to another frame does not open. The tag is checked by
//! AES-GCM in constant time, and every secret intermediate (the private keys, the shared secret, the derived key and
//! the opened plaintext) is zeroed when dropped.
//!
//! The recipient's private key lives in the custody store ([`OpenKey::from_store`], [`OpenKey::create_in`]); its
//! public half ([`SealKey`]) is what the controller seals to. Opening checks the frame's expiry ([`open_lease`]); the
//! custody process refuses a frame it already opened (replay) on top.

use std::fmt;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine as _;
use curve25519_dalek::montgomery::MontgomeryPoint;
use kordlet_types::Entropy;
use kordlet_types::link::{AttemptRef, KeyLease};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use crate::slots::{Secret, SecretError, SecretStore, Slot};

/// The format version, the first byte of every seal.
pub const VERSION: u8 = 1;
/// HKDF's info string: a seal's key is for this use only.
pub const INFO: &[u8] = b"kordlet/lease-seal/v1";
/// The associated data's domain for a lease frame.
pub const LEASE_DOMAIN: &str = "kordlet/lease/v1";
const NONCE: usize = 12;
const TAG: usize = 16;
const HEADER: usize = 1 + 32 + NONCE;

/// Why a seal was not made or did not open. No variant says which check failed beyond what a caller needs.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SealError {
    #[error("the recipient key is not usable")]
    BadKey,
    #[error("the seal does not open")]
    DoesNotOpen,
    #[error("the lease has expired")]
    Expired,
}

/// The public key the controller seals to: the custody process's static X25519 key.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SealKey([u8; 32]);

impl SealKey {
    pub fn to_bytes(&self) -> [u8; 32] {
        self.0
    }

    pub fn from_bytes(bytes: [u8; 32]) -> SealKey {
        SealKey(bytes)
    }

    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }

    pub fn from_hex(text: &str) -> Option<SealKey> {
        let mut bytes = [0u8; 32];
        hex::decode_to_slice(text, &mut bytes).ok()?;
        Some(SealKey(bytes))
    }
}

impl fmt::Debug for SealKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SealKey({})", self.to_hex())
    }
}

/// The custody process's static X25519 private key: it opens what was sealed to its [`SealKey`]. Zeroed when dropped,
/// never printed.
pub struct OpenKey {
    secret: Zeroizing<[u8; 32]>,
}

impl OpenKey {
    /// A new key from `entropy`.
    pub fn generate(entropy: &mut dyn Entropy) -> OpenKey {
        let mut secret = Zeroizing::new([0u8; 32]);
        entropy.fill(secret.as_mut());
        OpenKey { secret }
    }

    /// The key of 32 bytes (clamped when used, as X25519 does).
    pub fn from_bytes(bytes: [u8; 32]) -> OpenKey {
        OpenKey {
            secret: Zeroizing::new(bytes),
        }
    }

    /// The key stored in a secret: 64 hex characters.
    pub fn from_secret(secret: &Secret) -> Result<OpenKey, SecretError> {
        let text = secret.expose_str().ok_or(SecretError::InvalidValue)?;
        let mut bytes = Zeroizing::new([0u8; 32]);
        hex::decode_to_slice(text.trim(), bytes.as_mut()).map_err(|_| SecretError::InvalidValue)?;
        Ok(OpenKey { secret: bytes })
    }

    /// The key as a secret of 64 hex characters, for storing in a slot.
    pub fn to_secret(&self) -> Secret {
        Secret::from_string(hex::encode(self.secret.as_ref()))
    }

    /// The key in the custody store's `slot`.
    pub fn from_store(
        store: &dyn SecretStore,
        grant: &kordlet_net::LiveGrant,
        slot: &Slot,
    ) -> Result<OpenKey, SecretError> {
        OpenKey::from_secret(&store.read(grant, slot)?)
    }

    /// A new key, written to the custody store's `slot`: made once, read with [`OpenKey::from_store`] afterwards. A
    /// slot that holds a key already (or cannot be read) is refused, so a key the controller seals to is never
    /// replaced by accident.
    pub fn create_in(
        store: &dyn SecretStore,
        grant: &kordlet_net::LiveGrant,
        slot: &Slot,
        entropy: &mut dyn Entropy,
    ) -> Result<OpenKey, SecretError> {
        match store.read(grant, slot) {
            Err(SecretError::NotFound) => {}
            Ok(_) => return Err(SecretError::Exists),
            Err(e) => return Err(e),
        }
        let key = OpenKey::generate(entropy);
        store.write(grant, slot, &key.to_secret())?;
        Ok(key)
    }

    /// The public key to seal to.
    pub fn seal_key(&self) -> SealKey {
        let scalar = Zeroizing::new(*self.secret);
        SealKey(MontgomeryPoint::mul_base_clamped(*scalar).to_bytes())
    }

    /// Opens a seal made for this key with the same associated data. The plaintext is zeroed when dropped.
    pub fn open(&self, sealed: &str, aad: &[u8]) -> Result<Zeroizing<Vec<u8>>, SealError> {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(sealed)
            .map_err(|_| SealError::DoesNotOpen)?;
        if bytes.len() < HEADER + TAG || bytes[0] != VERSION {
            return Err(SealError::DoesNotOpen);
        }
        let mut ephemeral = [0u8; 32];
        ephemeral.copy_from_slice(&bytes[1..33]);
        let shared = x25519(&self.secret, ephemeral);
        let key = derive(&shared, &ephemeral, &self.seal_key().0).ok_or(SealError::DoesNotOpen)?;
        let cipher = Aes256Gcm::new_from_slice(key.as_ref()).map_err(|_| SealError::DoesNotOpen)?;
        cipher
            .decrypt(
                &Nonce::from(nonce_of(&bytes)),
                Payload {
                    msg: &bytes[HEADER..],
                    aad,
                },
            )
            .map(Zeroizing::new)
            .map_err(|_| SealError::DoesNotOpen)
    }
}

impl fmt::Debug for OpenKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenKey")
            .field("seal_key", &self.seal_key().to_hex())
            .finish_non_exhaustive()
    }
}

/// X25519 of `point` with the private key `secret`. curve25519-dalek takes the scalar by value; the copy handed to it
/// is a zeroed one of ours, and the shared secret is zeroed when dropped.
fn x25519(secret: &Zeroizing<[u8; 32]>, point: [u8; 32]) -> Zeroizing<[u8; 32]> {
    let scalar = Zeroizing::new(**secret);
    Zeroizing::new(MontgomeryPoint(point).mul_clamped(*scalar).to_bytes())
}

/// The AES-256-GCM key of one seal: HKDF-SHA256 over the shared secret, salted with both public keys. `None` for a
/// shared secret of all zeros (the peer's key is a low-order point), checked in constant time.
fn derive(shared: &[u8; 32], ephemeral: &[u8; 32], recipient: &[u8; 32]) -> Option<Zeroizing<[u8; 32]>> {
    if bool::from(shared.ct_eq(&[0u8; 32])) {
        return None;
    }
    let mut salt = [0u8; 64];
    salt[..32].copy_from_slice(ephemeral);
    salt[32..].copy_from_slice(recipient);
    let mut key = Zeroizing::new([0u8; 32]);
    hkdf::Hkdf::<sha2::Sha256>::new(Some(&salt), shared)
        .expand(INFO, key.as_mut())
        .ok()?;
    Some(key)
}

/// The nonce of a seal of at least [`HEADER`] bytes.
fn nonce_of(bytes: &[u8]) -> [u8; NONCE] {
    let mut nonce = [0u8; NONCE];
    nonce.copy_from_slice(&bytes[33..HEADER]);
    nonce
}

/// Seals `plaintext` to `to` with associated data `aad`, with a fresh ephemeral key and nonce from `entropy`.
pub fn seal(to: &SealKey, plaintext: &[u8], aad: &[u8], entropy: &mut dyn Entropy) -> Result<String, SealError> {
    let ephemeral = OpenKey::generate(entropy);
    let ephemeral_public = ephemeral.seal_key().0;
    let shared = x25519(&ephemeral.secret, to.0);
    let key = derive(&shared, &ephemeral_public, &to.0).ok_or(SealError::BadKey)?;
    let cipher = Aes256Gcm::new_from_slice(key.as_ref()).map_err(|_| SealError::BadKey)?;
    let mut nonce = [0u8; NONCE];
    entropy.fill(&mut nonce);
    let sealed = cipher
        .encrypt(&Nonce::from(nonce), Payload { msg: plaintext, aad })
        .map_err(|_| SealError::BadKey)?;
    let mut out = Vec::with_capacity(HEADER + sealed.len());
    out.push(VERSION);
    out.extend_from_slice(&ephemeral_public);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&sealed);
    Ok(base64::engine::general_purpose::STANDARD.encode(out))
}

/// The associated data of a lease frame: its domain, attempt, slot and expiry, as a JSON array so no field can run
/// into the next.
pub fn lease_aad(attempt: &AttemptRef, slot: &str, expires_at_us: i64) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!([
        LEASE_DOMAIN,
        attempt.step_id,
        attempt.attempt,
        slot,
        expires_at_us
    ]))
    .unwrap_or_default()
}

/// A lease frame for `attempt` carrying `terms` (the key and the lease's terms) sealed to `to`, bound to the attempt,
/// the slot and the expiry.
pub fn seal_lease(
    to: &SealKey,
    attempt: AttemptRef,
    slot: &str,
    expires_at_us: i64,
    terms: &[u8],
    entropy: &mut dyn Entropy,
) -> Result<KeyLease, SealError> {
    let sealed = seal(to, terms, &lease_aad(&attempt, slot, expires_at_us), entropy)?;
    Ok(KeyLease {
        attempt,
        slot: slot.to_string(),
        sealed,
        expires_at_us,
    })
}

/// Opens a lease frame sealed to `key` at `now_us`: refused once it has expired, and when its seal does not open for
/// its own attempt, slot and expiry.
pub fn open_lease(key: &OpenKey, frame: &KeyLease, now_us: i64) -> Result<Secret, SealError> {
    if frame.expires_at_us <= now_us {
        return Err(SealError::Expired);
    }
    let aad = lease_aad(&frame.attempt, &frame.slot, frame.expires_at_us);
    let plain = key.open(&frame.sealed, &aad)?;
    Ok(Secret::from_bytes(plain.to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Entropy that counts up from a seed: deterministic, and never the same twice.
    struct Counter(u8);

    impl Entropy for Counter {
        fn fill(&mut self, buf: &mut [u8]) {
            for b in buf.iter_mut() {
                self.0 = self.0.wrapping_add(1);
                *b = self.0;
            }
        }
    }

    const NOW: i64 = 1_700_000_000_000_000;

    fn attempt() -> AttemptRef {
        AttemptRef {
            step_id: "job-1".into(),
            attempt: 2,
        }
    }

    fn frame(to: &SealKey, terms: &[u8]) -> KeyLease {
        seal_lease(to, attempt(), "metered/p", NOW + 60_000_000, terms, &mut Counter(9)).unwrap()
    }

    // A lease sealed to the custody key opens there with its terms; the seal says nothing of them, and two seals of
    // the same terms differ.
    #[test]
    fn a_sealed_lease_opens_with_the_custody_key_only() {
        let key = OpenKey::generate(&mut Counter(1));
        let lease = frame(&key.seal_key(), b"{\"key\":\"sk-canary\"}");
        assert!(!lease.sealed.contains("sk-canary"));
        let opened = open_lease(&key, &lease, NOW).unwrap();
        assert_eq!(opened.expose(), b"{\"key\":\"sk-canary\"}");
        let again = seal_lease(
            &key.seal_key(),
            attempt(),
            "metered/p",
            lease.expires_at_us,
            b"x",
            &mut Counter(50),
        );
        assert_ne!(
            again.unwrap().sealed,
            lease.sealed,
            "a fresh ephemeral key and nonce each time"
        );
        let other = OpenKey::generate(&mut Counter(77));
        assert_eq!(
            open_lease(&other, &lease, NOW).err().unwrap(),
            SealError::DoesNotOpen,
            "a wrong key"
        );
        assert!(!format!("{key:?}").contains(&hex::encode(key.secret.as_ref())));
    }

    // Any changed byte of the seal, and any changed attempt, slot or expiry, and a frame at or past its expiry, do
    // not open.
    #[test]
    fn a_tampered_seal_a_moved_seal_and_an_expired_frame_do_not_open() {
        let key = OpenKey::generate(&mut Counter(1));
        let lease = frame(&key.seal_key(), b"terms");
        let raw = base64::engine::general_purpose::STANDARD.decode(&lease.sealed).unwrap();
        for i in [0, 1, 32, 33, HEADER, raw.len() - 1] {
            let mut bad = raw.clone();
            bad[i] ^= 0x01;
            let tampered = KeyLease {
                sealed: base64::engine::general_purpose::STANDARD.encode(&bad),
                ..lease.clone()
            };
            assert_eq!(
                open_lease(&key, &tampered, NOW).err().unwrap(),
                SealError::DoesNotOpen,
                "byte {i}"
            );
        }
        let short = KeyLease {
            sealed: base64::engine::general_purpose::STANDARD.encode(&raw[..HEADER + TAG - 1]),
            ..lease.clone()
        };
        assert_eq!(open_lease(&key, &short, NOW).err().unwrap(), SealError::DoesNotOpen);
        let not_base64 = KeyLease {
            sealed: "%%".into(),
            ..lease.clone()
        };
        assert_eq!(
            open_lease(&key, &not_base64, NOW).err().unwrap(),
            SealError::DoesNotOpen
        );
        let moved = [
            KeyLease {
                attempt: AttemptRef {
                    attempt: 3,
                    ..attempt()
                },
                ..lease.clone()
            },
            KeyLease {
                attempt: AttemptRef {
                    step_id: "job-2".into(),
                    attempt: 2,
                },
                ..lease.clone()
            },
            KeyLease {
                slot: "metered/q".into(),
                ..lease.clone()
            },
            KeyLease {
                expires_at_us: lease.expires_at_us + 1,
                ..lease.clone()
            },
        ];
        for m in moved {
            assert_eq!(
                open_lease(&key, &m, NOW).err().unwrap(),
                SealError::DoesNotOpen,
                "{m:?}"
            );
        }
        assert_eq!(
            open_lease(&key, &lease, lease.expires_at_us).err().unwrap(),
            SealError::Expired
        );
    }

    // A low-order point gives an all-zero shared secret whatever the private key, so anyone can derive the seal's key
    // and make a tag that verifies: the zero check is what refuses it. Nothing is sealed to such a key either.
    #[test]
    fn a_low_order_key_is_refused() {
        assert_eq!(
            seal(&SealKey::from_bytes([0u8; 32]), b"x", b"", &mut Counter(1)).unwrap_err(),
            SealError::BadKey
        );
        let key = OpenKey::generate(&mut Counter(1));
        let zero = [0u8; 32];
        assert_eq!(
            *x25519(&key.secret, zero),
            zero,
            "the point 0 gives a shared secret of zeros"
        );
        // What an attacker derives without any private key: HKDF over the zero secret, salted with public values.
        let mut salt = [0u8; 64];
        salt[32..].copy_from_slice(&key.seal_key().0);
        let mut forged_key = [0u8; 32];
        hkdf::Hkdf::<sha2::Sha256>::new(Some(&salt), &zero)
            .expand(INFO, &mut forged_key)
            .unwrap();
        let nonce = [7u8; NONCE];
        let body = Aes256Gcm::new_from_slice(&forged_key)
            .unwrap()
            .encrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: b"forged",
                    aad: b"aad",
                },
            )
            .unwrap();
        let mut forged = vec![VERSION];
        forged.extend_from_slice(&zero);
        forged.extend_from_slice(&nonce);
        forged.extend_from_slice(&body);
        let forged = base64::engine::general_purpose::STANDARD.encode(forged);
        assert_eq!(key.open(&forged, b"aad").unwrap_err(), SealError::DoesNotOpen);
        assert!(derive(&zero, &zero, &key.seal_key().0).is_none(), "the check itself");
    }

    // The custody process's key is made once in its custody store and read back from it: the same key, so what the
    // controller sealed to its public half opens after a restart.
    #[test]
    fn the_open_key_lives_in_the_custody_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::file::FileStore::new(dir.path().join("secrets"));
        let grant = kordlet_testkit::sut::test_grant();
        let slot: Slot = "fx/lease-seal".parse().unwrap();
        let made = OpenKey::create_in(&store, &grant, &slot, &mut Counter(3)).unwrap();
        let read = OpenKey::from_store(&store, &grant, &slot).unwrap();
        assert_eq!(read.seal_key(), made.seal_key());
        let lease = frame(&made.seal_key(), b"terms");
        assert_eq!(open_lease(&read, &lease, NOW).unwrap().expose(), b"terms");
        let missing: Slot = "fx/other".parse().unwrap();
        assert!(OpenKey::from_store(&store, &grant, &missing).is_err());
        assert_eq!(
            OpenKey::create_in(&store, &grant, &slot, &mut Counter(9)).err(),
            Some(SecretError::Exists),
            "made once: the key is never replaced"
        );
        assert_eq!(
            OpenKey::from_store(&store, &grant, &slot).unwrap().seal_key(),
            made.seal_key()
        );
    }

    // The X25519 of RFC 7748 section 6.1: the shared secret this module derives from is the standard one.
    #[test]
    fn x25519_matches_rfc_7748() {
        let hex32 = |s: &str| {
            let mut b = [0u8; 32];
            hex::decode_to_slice(s, &mut b).unwrap();
            b
        };
        let alice = OpenKey::from_bytes(hex32(
            "77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a",
        ));
        let bob = OpenKey::from_bytes(hex32(
            "5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb",
        ));
        assert_eq!(
            alice.seal_key().to_hex(),
            "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a"
        );
        let shared = MontgomeryPoint(bob.seal_key().0).mul_clamped(*alice.secret);
        assert_eq!(
            hex::encode(shared.to_bytes()),
            "4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742"
        );
        let stored = OpenKey::from_secret(&alice.to_secret()).unwrap();
        assert_eq!(stored.seal_key(), alice.seal_key());
        assert_eq!(SealKey::from_hex(&alice.seal_key().to_hex()), Some(alice.seal_key()));
    }
}
