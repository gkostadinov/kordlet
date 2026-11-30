//! Signatures made before the move from ed25519-dalek 2 to 3 still verify, and the same seed still makes the same
//! key and the same signature bytes (DALEK3-01).
//!
//! The fixtures were written by a standalone program on ed25519-dalek 2.2.0 (curve25519-dalek 4.1.3), the version
//! that signed every release manifest and permit before the upgrade, framing each message as `sign.rs` does:
//! `domain || 0x00 || message`. The seed is bytes 0..32, each XORed with 0x5a.

use kordlet_secrets::sign::{PERMIT, PublicKey, RELEASE, Signature, Signer, verify};

const SEED_HEX: &str = "5a5b58595e5f5c5d52535051565754554a4b48494e4f4c4d4243404146474445";
const PUBLIC_HEX: &str = "1dceb75e815d0b4e73ce1122d57072c2103efebf26e196168835d0f04b53a13c";

const MANIFEST: &[u8] = br#"{"version":"0.0.0-compat","targets":{"aarch64-apple-darwin":{"sha256":"8f434346648f6b96df89dda901c5176b10a6d83961dd3c1ac88b59b2dc327aa4"}}}"#;
const MANIFEST_SIG_HEX: &str = "ea3533a691148086c36d0f99638c7a2abf195f66309348235c260a9dcae1a46d\
                                df0bc0c26eb7b5630ecc390bd5501a82aad152410218b82c421005748da53403";

const PERMIT_MSG: &[u8] = b"permit for a release written by ed25519-dalek 2.2.0";
const PERMIT_SIG_HEX: &str = "2f7a818209f11282032d69dadaa69dae45af9fd80be1f06e2b94ec59bbcfc7ef\
                              013737d8817077cfc3d2ac7d9eda019929dc80cc5ea4d4b7e25a6921ee062a04";

fn seed() -> [u8; 32] {
    let mut seed = [0u8; 32];
    hex::decode_to_slice(SEED_HEX, &mut seed).unwrap();
    seed
}

#[test]
fn signatures_made_by_ed25519_dalek_2_still_verify() {
    let key = PublicKey::from_hex(PUBLIC_HEX).expect("a 2.x public key still parses");
    let manifest_sig = Signature::from_hex(MANIFEST_SIG_HEX).unwrap();
    let permit_sig = Signature::from_hex(PERMIT_SIG_HEX).unwrap();

    assert!(verify(&key, RELEASE, MANIFEST, &manifest_sig));
    assert!(verify(&key, PERMIT, PERMIT_MSG, &permit_sig));

    // Still bound to its domain and its message.
    assert!(!verify(&key, PERMIT, MANIFEST, &manifest_sig));
    let mut changed = MANIFEST.to_vec();
    changed[3] ^= 1;
    assert!(!verify(&key, RELEASE, &changed, &manifest_sig));
}

#[test]
fn the_same_seed_makes_the_same_key_and_signatures_as_ed25519_dalek_2() {
    let signer = Signer::from_seed(&seed());
    assert_eq!(signer.public_key().to_hex(), PUBLIC_HEX);
    assert_eq!(signer.sign(RELEASE, MANIFEST).to_hex(), MANIFEST_SIG_HEX);
    assert_eq!(signer.sign(PERMIT, PERMIT_MSG).to_hex(), PERMIT_SIG_HEX);
}
