//! A software WebAuthn authenticator.
//!
//! The conformance scenarios of the `auth` area, and later the Rust passkey verifier, need credentials that sign
//! like a real platform authenticator but do so under the test's control: any of the three algorithms the
//! controller accepts (ES256, EdDSA and RS256, the last being what Windows Hello produces), any sign counter, any
//! flag set, any origin or relying-party id, a wrong user handle, a damaged signature. A [`SoftPasskey`] produces the
//! JSON a browser hands to the relying party, from the challenge the relying party issued:
//!
//! ```text
//! let mut key = SoftPasskey::new(Alg::Es256, "owner");
//! let ceremony = Ceremony::new("localhost", "http://localhost:8788");
//! let credential = key.registration(&challenge, &ceremony);              // PublicKeyCredential with an attestation
//! let assertion = key.assertion(&challenge, &ceremony.counter(Counter::Fixed(0)));   // PublicKeyCredential with a signature
//! ```
//!
//! Keys derive from a seed, so a run is repeatable. ES256 and EdDSA keys are derived from the seed itself. ring signs
//! with RSA but cannot generate keys, and the workspace has no RSA crate, so an RS256 key is one of two fixed
//! throwaway test keys, picked by the seed: two RS256 passkeys have different credential ids but may share a key.
//! A test that needs a key that is certain to differ (a signature by the wrong key under an enrolled credential)
//! asks for [`SoftPasskey::other_key`].
//!
//! [`verify_assertion_signature`] is an independent verifier over the COSE key a registration carries. The unit
//! tests use it to prove the authenticator signs what it claims to sign; it is also what a Rust verifier's own tests
//! can compare against.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ciborium::value::{Integer, Value as Cbor};
use p256::ecdsa::signature::{Signer as _, Verifier as _};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Two fixed throwaway RSA-2048 keys (PKCS#8, base64), generated once with
/// `openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048`. They are published on purpose, have no authority
/// anywhere and protect nothing; a secret scanner that flags them has found test data. [`SoftPasskey::new`] picks
/// one by its seed.
const RS256_TEST_KEYS: [&str; 2] = [
    concat!(
        "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQDOpo851R728sbmVGyXMnlOAjfzfvCfMQOft5UW5aK6A03dzgxz",
        "xTHuFJZCnAovmOf7MMER64xwW5NTsApCRgiFO9tSI03QKYoKbVxv+M/2aEbBBbAbHX/Uq2YtPa9bfnxk3mKNtTvvd/ycBOCgUnza",
        "N+xlV0v9ylWWP5BOSsEog0dND30B36tZKzOC3Fk5nmrB87pl7F6CvWMnDqHJbJsGBihqLlk7tcuK3Mln1xIbfwv1tV8lPnIjFS7U",
        "n6SOatbr8rPeBVt96Fu1KNUlIDUHz6D6rtCafNHexbRkkjxvZCUs1bDl25itOKJv/6aDiSN3GbjZEEdy1b5QvH0/cDyfAgMBAAEC",
        "ggEADOF66frrzC7D0RWQEziVMRSYUjgmXXXbqPfzdhLoOrn7/4hZZFn1S8bCuvIo/GCGjTSzxB8viM1ceInvicP9wfhCKnOC5SfB",
        "r/azHVOf+tbzGhL1sCr9jc8FNmqy5HwU2uC1uemDC+EpwLvZGIUrvRphRMvVM8OJ5CygHRExywmPDFIF0vhRxuFKNxiewuiiuKg3",
        "w0cgrBbymh7v6CmyWWOl6gsyq+uGAlsVdpeRyK5gXPrGpe9reKR46DjBYAxhEJTqDYWd66og/sZ3OMKho5kTyp10GU7VEQ4DiZii",
        "ze20qKN+AL8fVbLm1vTVB2IL6ZrUob1Pd0zJZDbZFgejIQKBgQD0505E6cYVrierDv6HcmiWZ2GKK0dMUOTOC4TiQMOeFrmR2XY6",
        "eJrPADeNt+IVL1Dt9Gf/G+IkoI0/fE/qx9kyIKdeBnm1r9QQwn2xqbgoerSL+sIe2TFd0lWl2t0NtBqNx65bWVonUJf9weVkEx3M",
        "Dn2UaTqORXk2MlHzIj7PzwKBgQDYA4yRlb2qhikgxmkz4jIHqSkxU3fj7pBoa7g/DruBeQtU2Hem/uD1x+3ghnfw7+4hTd/Kp0fI",
        "5l15XBe5uay1l3gKbLd83W4OGl8POd1WzHsw1/1Rwx3OrIzY2wpS2xdLa2k4lMUelpSz2s4+ajXd6qmp8oB7SQuFXIFlBaWqMQKB",
        "gEO5Lxi5eNCH/2o7VEGKbsegwQVfYHEHMa6U2uNiO3YdHKXrd9lFfrHdgn9LKVboZb3Xx2ZxhIDScRzsOIFZUIOfKglDSybl/4O+",
        "9NlLcKSpAgJvjnzPXOpv/sVFl7lxY6JvZJTYSajzjYRbuR6KdsP2Ad4nl0y+g31sPuM4RhxbAoGBALVgJYOIa7zm8Vmnv2XlI4Tz",
        "MLdOEni8M1y6NfYcdKx96lnPeIgrstAskzvXLJaNnzEvph0O4GN7qjjgbrtvf+jpyc1XA6pAcsw8sFykhYkAIOAeO4GPh1Ol5o2f",
        "PcfcVm7pPWxY3jqUzT9HFa2qmJhBFTyxddgOuTG9PpiIaVXBAoGAUHBpXRTlwXkFK+BWYJuhjqvlKuBjrHreOBgKegUgrz7tsqHI",
        "D+x9q/IMLwXFAeSKydl0FFSaFNGGF/dvfsaYIdbDmO5LdQx3x24g5fJCH9h/zm0ILwsfF9tWJevAMi+rKugGRubQxnJHduqWZboK",
        "Pmx2UtCaKoDwrzMo7PAWqVI="
    ),
    concat!(
        "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQDG/WvlI7a8ATcxXSwAgYrPXkonTiUaixiCfw37/VPwXM35V7pnw9mi",
        "f3nBiW6INOfxwR1Sl51MyagPDLbE8JSSft5q03gPdOqHEaM458EvpzkkQmlTwEhfXwpFO7WCoQk46C++9yt9SZxUA38eoZPdwOH0bfIa",
        "hatOvuqgAVa0vhLw8YiAt83dnt7+dHnxwpflT7a0kqLllpDrPHu2jBUlWvGlE2GT570cfGexaVMAtVa5YKU7dXDePpSh6/G+EI2eyaMC",
        "cs3BV4kh5z42q6aCqeenMDtjplvJcmQSXUIonfoLIj4UHAMR5Cp4Zefx1MaErolK+uvrnU1LfRQ+LU7RAgMBAAECggEAC0zZg2rKr65O",
        "ZC5bPdbqOzCqrsTuyxOXSDqorVgFAmAOAfkCTzs3HdXCyp1TdBO0Q+CiGcGEMssId3y5PygKxkj2UeqBZZ6Cy20Fr/xLo1LW2WEvs9kp",
        "b8hCmcAayvjHJv6ntRIHQh2ohx+nTxkaf9wHJa2kTO8TVXnDcpbkEogKs1GSsI/4AGGbC5vyh/Bp0u+KlXAAz0Kh/ToQ+ARzSTC5elM8",
        "dU6E60DgKni6TA+AUidgxKoLOsWNksYBBvGR4UkfzCnmB/mKQeoCJgw1oXMkTFQtcSKWv0l2/RFEQ1PoNYYa1rMUUFeC9In5sweCtQGb",
        "yUIu2+sKqfew0J8YSwKBgQDnin3PjX/yuYxuVfl/NvvK+AiOiTIygyhBuQGL75/SS/y+EoaB76pD+uL6fI7ImyOxMZPUY16r6UexQwGX",
        "rq+zkVWnPVnOAKrxRdryVXBo4pcgWVduyIVMk9sV7Ku8fSHY46JYGDbFJgr8LRf8NW1OIsD3TdKpX08OOxuLoYuR9wKBgQDcAqjTEo2P",
        "Bqiji3lTZvqLL1eaLSqB+bxtC44XkFjRkCGMYNvFozlBPOFQMj2BPf8gl1+MT1eNXrsI2a3QOxI95Crkk4Ddq857UtDeOXyG23/QfvKk",
        "4Z5hpNSfYYpHHA4Kz4BCNi0p0hRX+1M293TB1LBp0f1LjxWkzexde3nzdwKBgHdus3i1B3OfjDV5uYmKRhUrHdbQJAl0J/bGxGp3PxxN",
        "v+AXVDR/+Ha6WgxU5Z3KkH2dEiDy5OmOGkHwS0j/fXgFloX+mm0tYP+1RbvMoIApqUSxcO0fF8spVVAY1XkTnrruqFYCn3XQKshrRjz9",
        "HhW4zYqDJQ/irrere4jp2kF/AoGAXzWDa7xGqFOAXS35dh9FY0A8j8rl71NsuF/cwNPFrALMkdxEnzWwjEvVUYg8V5bFtovrXGPlhpct",
        "J3pUHp3BmikIatxuUv+LnpDLNK/59L4+hLK7PKEqkiTrooFqfrVkWkdLwNuDFesExMJNU6cozszE/zZRgAZOnoBCvn2126cCgYEAnS8i",
        "HV/InDcLaBYHaAE70RzXwIVsXpwd83uhuuen6680dYFc8yA6eMukzr/MAgVgV//IXrXcULfqMrsi3feEKWTZpfVA/BVp5CvCH91XE1fC",
        "b4cuCPuCfPhco9tmPQqBd2hteE/H2Df0qJNpdz7H1qEAJK2xs72IfHCoM5fneio="
    ),
];

/// The public-key algorithms of the controller's passkey verifier, by COSE identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Alg {
    /// ECDSA over P-256 with SHA-256 (COSE -7): most platform authenticators.
    Es256,
    /// Ed25519 (COSE -8): security keys and some password managers.
    EdDsa,
    /// RSASSA-PKCS1-v1_5 with SHA-256 (COSE -257): Windows Hello.
    Rs256,
}

impl Alg {
    /// Every algorithm.
    pub const ALL: [Alg; 3] = [Alg::Es256, Alg::EdDsa, Alg::Rs256];

    /// The COSE algorithm identifier.
    pub fn cose(self) -> i64 {
        match self {
            Alg::Es256 => -7,
            Alg::EdDsa => -8,
            Alg::Rs256 => -257,
        }
    }

    /// A short name for scenario and test names.
    pub fn name(self) -> &'static str {
        match self {
            Alg::Es256 => "es256",
            Alg::EdDsa => "eddsa",
            Alg::Rs256 => "rs256",
        }
    }
}

/// Authenticator data flag bits.
pub mod flags {
    /// User present.
    pub const UP: u8 = 0x01;
    /// User verified (biometric or PIN).
    pub const UV: u8 = 0x04;
    /// Backup eligible (a synced passkey).
    pub const BE: u8 = 0x08;
    /// Backed up.
    pub const BS: u8 = 0x10;
    /// Attested credential data follows.
    pub const AT: u8 = 0x40;
}

/// What an authenticator reports as its signature counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Counter {
    /// One more than the last counter this key reported, as a hardware authenticator does.
    Next,
    /// Exactly this value, whatever came before: `Fixed(0)` is a synced passkey that never counts.
    Fixed(u32),
}

/// The conditions of one ceremony: what the relying party expects and how this authenticator misbehaves.
#[derive(Debug, Clone, PartialEq)]
pub struct Ceremony {
    /// The relying-party id the credential is scoped to.
    pub rp_id: String,
    /// The origin the browser reports in the client data.
    pub origin: String,
    pub user_present: bool,
    pub user_verified: bool,
    pub backup_eligible: bool,
    pub backed_up: bool,
    pub counter: Counter,
    /// The user handle an assertion returns; `None` omits it (the field is optional).
    pub user_handle: Option<Vec<u8>>,
    /// The `crossOrigin` member of the client data.
    pub cross_origin: bool,
    /// Replaces the client data `type` (`webauthn.create` or `webauthn.get`).
    pub client_data_type: Option<String>,
    /// The authenticator data is scoped to this id instead of `rp_id` (a credential for another site).
    pub scope_to: Option<String>,
    /// The signature is damaged after signing.
    pub tamper_signature: bool,
}

impl Ceremony {
    /// A well-behaved ceremony: user present and verified, counter counting up, no user handle.
    pub fn new(rp_id: &str, origin: &str) -> Ceremony {
        Ceremony {
            rp_id: rp_id.to_string(),
            origin: origin.to_string(),
            user_present: true,
            user_verified: true,
            backup_eligible: false,
            backed_up: false,
            counter: Counter::Next,
            user_handle: None,
            cross_origin: false,
            client_data_type: None,
            scope_to: None,
            tamper_signature: false,
        }
    }

    /// The origin the browser reports.
    pub fn origin(mut self, origin: &str) -> Ceremony {
        self.origin = origin.to_string();
        self
    }

    /// The user touched the authenticator but was not verified (no biometric, no PIN).
    pub fn without_user_verification(mut self) -> Ceremony {
        self.user_verified = false;
        self
    }

    /// Nobody was present.
    pub fn without_user_presence(mut self) -> Ceremony {
        self.user_present = false;
        self
    }

    /// A synced passkey: backup eligible and backed up.
    pub fn synced(mut self) -> Ceremony {
        self.backup_eligible = true;
        self.backed_up = true;
        self
    }

    /// The signature counter the authenticator reports.
    pub fn counter(mut self, counter: Counter) -> Ceremony {
        self.counter = counter;
        self
    }

    /// Returns this user handle with an assertion.
    pub fn user_handle(mut self, handle: &[u8]) -> Ceremony {
        self.user_handle = Some(handle.to_vec());
        self
    }

    /// Reports the ceremony as cross-origin.
    pub fn cross_origin(mut self) -> Ceremony {
        self.cross_origin = true;
        self
    }

    /// Reports another client data type.
    pub fn client_data_type(mut self, kind: &str) -> Ceremony {
        self.client_data_type = Some(kind.to_string());
        self
    }

    /// Scopes the authenticator data to another relying-party id.
    pub fn scoped_to(mut self, rp_id: &str) -> Ceremony {
        self.scope_to = Some(rp_id.to_string());
        self
    }

    /// Damages the signature.
    pub fn tampered(mut self) -> Ceremony {
        self.tamper_signature = true;
        self
    }

    fn flags(&self, attested: bool) -> u8 {
        let mut value = 0;
        for (on, bit) in [
            (self.user_present, flags::UP),
            (self.user_verified, flags::UV),
            (self.backup_eligible, flags::BE),
            (self.backed_up, flags::BS),
            (attested, flags::AT),
        ] {
            if on {
                value |= bit;
            }
        }
        value
    }

    fn scope(&self) -> &str {
        self.scope_to.as_deref().unwrap_or(&self.rp_id)
    }
}

enum Signer {
    Es256(p256::ecdsa::SigningKey),
    EdDsa(ed25519_dalek::SigningKey),
    Rs256(ring::signature::RsaKeyPair),
}

/// A software authenticator holding one passkey.
pub struct SoftPasskey {
    alg: Alg,
    credential_id: Vec<u8>,
    signer: Signer,
    /// What the key derives from (ES256, EdDSA) or is picked by (RS256).
    key_seed: String,
    /// Which of [`RS256_TEST_KEYS`] an RS256 passkey signs with; 0 for the other algorithms.
    rsa_slot: usize,
    counter: u32,
}

impl SoftPasskey {
    /// A passkey whose credential id and key derive from `seed`.
    ///
    /// ES256 and EdDSA keys are derived from the seed, so different seeds give different keys. RS256 keys cannot be
    /// generated here: an RS256 passkey signs with one of two embedded test keys, picked by the seed, so two RS256
    /// passkeys have different credential ids but may share a key. A test that relies on two passkeys having
    /// different keys takes the second one from [`SoftPasskey::other_key`].
    pub fn new(alg: Alg, seed: &str) -> SoftPasskey {
        SoftPasskey::build(alg, seed, seed, None)
    }

    /// A passkey of the same algorithm, with a credential id derived from `seed`, whose key is certain to differ
    /// from this one's: presented under this passkey's credential id (see [`SoftPasskey::with_credential_id`]) it is
    /// a signature by the wrong key.
    pub fn other_key(&self, seed: &str) -> SoftPasskey {
        let key_seed = format!("{}/other-key", self.key_seed);
        let slot = (self.alg == Alg::Rs256).then_some(1 - self.rsa_slot);
        SoftPasskey::build(self.alg, seed, &key_seed, slot)
    }

    /// The same key under another credential id.
    pub fn with_credential_id(mut self, id: &[u8]) -> SoftPasskey {
        self.credential_id = id.to_vec();
        self
    }

    /// `id_seed` gives the credential id and `key_seed` the key; `rsa_slot` forces the embedded RSA key.
    fn build(alg: Alg, id_seed: &str, key_seed: &str, rsa_slot: Option<usize>) -> SoftPasskey {
        let derive = |label: &str, seed: &str, round: u32| -> [u8; 32] {
            let mut h = Sha256::new();
            h.update(b"kordlet-soft-passkey/");
            h.update(label.as_bytes());
            h.update(b"/");
            h.update(seed.as_bytes());
            h.update(round.to_be_bytes());
            h.finalize().into()
        };
        let rsa_slot = rsa_slot.unwrap_or_else(|| usize::from(derive("rs256-key", key_seed, 0)[0] & 1));
        let (signer, rsa_slot) = match alg {
            Alg::Es256 => {
                // A hash is a valid P-256 scalar except with negligible probability; the loop makes that exact.
                let key = (0u32..)
                    .find_map(|round| p256::ecdsa::SigningKey::from_slice(&derive("es256", key_seed, round)).ok())
                    .expect("some round gives a valid scalar");
                (Signer::Es256(key), 0)
            }
            Alg::EdDsa => (
                Signer::EdDsa(ed25519_dalek::SigningKey::from_bytes(&derive("eddsa", key_seed, 0))),
                0,
            ),
            Alg::Rs256 => {
                let der = base64::engine::general_purpose::STANDARD
                    .decode(RS256_TEST_KEYS[rsa_slot])
                    .expect("the embedded test key is base64");
                let pair = ring::signature::RsaKeyPair::from_pkcs8(&der).expect("the embedded test key is PKCS#8");
                (Signer::Rs256(pair), rsa_slot)
            }
        };
        SoftPasskey {
            alg,
            credential_id: derive(&format!("credential-{}", alg.name()), id_seed, 0).to_vec(),
            signer,
            key_seed: key_seed.to_string(),
            rsa_slot,
            counter: 0,
        }
    }

    /// This passkey's algorithm.
    pub fn alg(&self) -> Alg {
        self.alg
    }

    /// The raw credential id.
    pub fn credential_id(&self) -> &[u8] {
        &self.credential_id
    }

    /// The credential id as the relying party stores it (unpadded base64url).
    pub fn credential_id_b64(&self) -> String {
        URL_SAFE_NO_PAD.encode(&self.credential_id)
    }

    /// The counter value the last ceremony reported.
    pub fn sign_count(&self) -> u32 {
        self.counter
    }

    /// The public key as a COSE_Key, CBOR-encoded the way an attestation carries it.
    pub fn cose_public_key(&self) -> Vec<u8> {
        let int = |n: i64| Cbor::Integer(Integer::from(n));
        let bytes = |b: Vec<u8>| Cbor::Bytes(b);
        let map = match &self.signer {
            Signer::Es256(key) => {
                let point = key.verifying_key().to_sec1_point(false);
                let x = point.x().expect("an uncompressed point has x").to_vec();
                let y = point.y().expect("an uncompressed point has y").to_vec();
                vec![
                    (int(1), int(2)),
                    (int(3), int(-7)),
                    (int(-1), int(1)),
                    (int(-2), bytes(x)),
                    (int(-3), bytes(y)),
                ]
            }
            Signer::EdDsa(key) => vec![
                (int(1), int(1)),
                (int(3), int(-8)),
                (int(-1), int(6)),
                (int(-2), bytes(key.verifying_key().to_bytes().to_vec())),
            ],
            Signer::Rs256(key) => {
                let (n, e) = rsa_components(key.public().as_ref());
                vec![
                    (int(1), int(3)),
                    (int(3), int(-257)),
                    (int(-1), bytes(n)),
                    (int(-2), bytes(e)),
                ]
            }
        };
        cbor(&Cbor::Map(map))
    }

    /// The `PublicKeyCredential` a browser returns from `navigator.credentials.create`, for the challenge the
    /// relying party issued (base64url, as in its options). The attestation format is `none`.
    pub fn registration(&mut self, challenge: &str, c: &Ceremony) -> Value {
        let counter = self.next_counter(c);
        let mut auth = Sha256::digest(c.scope().as_bytes()).to_vec();
        auth.push(c.flags(true));
        auth.extend_from_slice(&counter.to_be_bytes());
        auth.extend_from_slice(&[0u8; 16]); // AAGUID: none
        auth.extend_from_slice(
            &u16::try_from(self.credential_id.len())
                .unwrap_or(u16::MAX)
                .to_be_bytes(),
        );
        auth.extend_from_slice(&self.credential_id);
        auth.extend_from_slice(&self.cose_public_key());
        let attestation = cbor(&Cbor::Map(vec![
            (Cbor::Text("fmt".into()), Cbor::Text("none".into())),
            (Cbor::Text("attStmt".into()), Cbor::Map(vec![])),
            (Cbor::Text("authData".into()), Cbor::Bytes(auth)),
        ]));
        let client = client_data(c.client_data_type.as_deref().unwrap_or("webauthn.create"), challenge, c);
        json!({
            "id": self.credential_id_b64(),
            "rawId": self.credential_id_b64(),
            "type": "public-key",
            "response": {
                "clientDataJSON": URL_SAFE_NO_PAD.encode(client),
                "attestationObject": URL_SAFE_NO_PAD.encode(attestation),
                "transports": ["internal"],
            },
        })
    }

    /// The `PublicKeyCredential` a browser returns from `navigator.credentials.get`.
    pub fn assertion(&mut self, challenge: &str, c: &Ceremony) -> Value {
        let counter = self.next_counter(c);
        let mut auth = Sha256::digest(c.scope().as_bytes()).to_vec();
        auth.push(c.flags(false));
        auth.extend_from_slice(&counter.to_be_bytes());
        let client = client_data(c.client_data_type.as_deref().unwrap_or("webauthn.get"), challenge, c);
        let mut message = auth.clone();
        message.extend_from_slice(&Sha256::digest(&client));
        let mut signature = self.sign(&message);
        if c.tamper_signature {
            signature[0] ^= 1;
        }
        let mut response = json!({
            "clientDataJSON": URL_SAFE_NO_PAD.encode(client),
            "authenticatorData": URL_SAFE_NO_PAD.encode(&auth),
            "signature": URL_SAFE_NO_PAD.encode(signature),
        });
        if let Some(handle) = &c.user_handle {
            response["userHandle"] = json!(URL_SAFE_NO_PAD.encode(handle));
        }
        json!({
            "id": self.credential_id_b64(),
            "rawId": self.credential_id_b64(),
            "type": "public-key",
            "response": response,
        })
    }

    fn next_counter(&mut self, c: &Ceremony) -> u32 {
        self.counter = match c.counter {
            Counter::Next => self.counter.saturating_add(1),
            Counter::Fixed(n) => n,
        };
        self.counter
    }

    fn sign(&self, message: &[u8]) -> Vec<u8> {
        match &self.signer {
            Signer::Es256(key) => {
                let signature: p256::ecdsa::Signature = key.sign(message);
                signature.to_der().as_bytes().to_vec()
            }
            Signer::EdDsa(key) => ed25519_dalek::Signer::sign(key, message).to_bytes().to_vec(),
            Signer::Rs256(key) => {
                let mut out = vec![0u8; key.public().modulus_len()];
                key.sign(
                    &ring::signature::RSA_PKCS1_SHA256,
                    &ring::rand::SystemRandom::new(),
                    message,
                    &mut out,
                )
                .expect("signing with the embedded RSA key works");
                out
            }
        }
    }
}

/// The client data JSON a browser builds, in the order browsers write it.
fn client_data(kind: &str, challenge: &str, c: &Ceremony) -> Vec<u8> {
    format!(
        "{{\"type\":{},\"challenge\":{},\"origin\":{},\"crossOrigin\":{}}}",
        json!(kind),
        json!(challenge),
        json!(c.origin),
        c.cross_origin
    )
    .into_bytes()
}

fn cbor(value: &Cbor) -> Vec<u8> {
    let mut out = Vec::new();
    ciborium::ser::into_writer(value, &mut out).expect("CBOR encoding into memory cannot fail");
    out
}

/// The modulus and exponent (big-endian, no leading zero) of a DER `RSAPublicKey`.
fn rsa_components(der: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut at = 0;
    let (tag, _len) = der_header(der, &mut at);
    assert_eq!(tag, 0x30, "an RSAPublicKey is a SEQUENCE");
    let integer = |at: &mut usize| {
        let (tag, len) = der_header(der, at);
        assert_eq!(tag, 0x02, "an RSAPublicKey holds INTEGERs");
        let mut value = &der[*at..*at + len];
        *at += len;
        while value.len() > 1 && value[0] == 0 {
            value = &value[1..];
        }
        value.to_vec()
    };
    let n = integer(&mut at);
    let e = integer(&mut at);
    (n, e)
}

fn der_header(der: &[u8], at: &mut usize) -> (u8, usize) {
    let tag = der[*at];
    *at += 1;
    let first = der[*at];
    *at += 1;
    let len = if first < 0x80 {
        usize::from(first)
    } else {
        let count = usize::from(first & 0x7f);
        let mut len = 0usize;
        for _ in 0..count {
            len = (len << 8) | usize::from(der[*at]);
            *at += 1;
        }
        len
    };
    (tag, len)
}

/// A DER `RSAPublicKey` from a modulus and exponent.
fn rsa_public_der(n: &[u8], e: &[u8]) -> Vec<u8> {
    fn integer(value: &[u8]) -> Vec<u8> {
        let mut body = Vec::new();
        if value.first().is_some_and(|b| b & 0x80 != 0) {
            body.push(0);
        }
        body.extend_from_slice(value);
        let mut out = vec![0x02];
        out.extend(der_length(body.len()));
        out.extend(body);
        out
    }
    let mut body = integer(n);
    body.extend(integer(e));
    let mut out = vec![0x30];
    out.extend(der_length(body.len()));
    out.extend(body);
    out
}

fn der_length(len: usize) -> Vec<u8> {
    if len < 0x80 {
        vec![u8::try_from(len).unwrap_or(0)]
    } else if len <= 0xff {
        vec![0x81, u8::try_from(len).unwrap_or(0)]
    } else {
        vec![
            0x82,
            u8::try_from(len >> 8).unwrap_or(0),
            u8::try_from(len & 0xff).unwrap_or(0),
        ]
    }
}

/// Verifies an assertion signature against a COSE public key, independently of the authenticator that made it:
/// the signature covers `authenticator_data || SHA-256(client_data_json)`.
pub fn verify_assertion_signature(
    cose_public_key: &[u8],
    authenticator_data: &[u8],
    client_data_json: &[u8],
    signature: &[u8],
) -> bool {
    let Ok(Cbor::Map(entries)) = ciborium::de::from_reader::<Cbor, _>(cose_public_key) else {
        return false;
    };
    let field = |label: i64| {
        entries
            .iter()
            .find(|(k, _)| matches!(k, Cbor::Integer(i) if i128::from(*i) == i128::from(label)))
            .map(|(_, v)| v)
    };
    let integer = |label: i64| match field(label) {
        Some(Cbor::Integer(i)) => i64::try_from(i128::from(*i)).ok(),
        _ => None,
    };
    let bytes = |label: i64| match field(label) {
        Some(Cbor::Bytes(b)) => Some(b.clone()),
        _ => None,
    };
    let mut message = authenticator_data.to_vec();
    message.extend_from_slice(&Sha256::digest(client_data_json));
    match integer(3) {
        Some(-7) => {
            let (Some(x), Some(y)) = (bytes(-2), bytes(-3)) else {
                return false;
            };
            let mut sec1 = vec![0x04];
            sec1.extend(x);
            sec1.extend(y);
            let Ok(key) = p256::ecdsa::VerifyingKey::from_sec1_bytes(&sec1) else {
                return false;
            };
            let Ok(signature) = p256::ecdsa::Signature::from_der(signature) else {
                return false;
            };
            key.verify(&message, &signature).is_ok()
        }
        Some(-8) => {
            let Some(x) = bytes(-2).and_then(|x| <[u8; 32]>::try_from(x).ok()) else {
                return false;
            };
            let Ok(key) = ed25519_dalek::VerifyingKey::from_bytes(&x) else {
                return false;
            };
            let Ok(signature) = ed25519_dalek::Signature::from_slice(signature) else {
                return false;
            };
            ed25519_dalek::Verifier::verify(&key, &message, &signature).is_ok()
        }
        Some(-257) => {
            let (Some(n), Some(e)) = (bytes(-1), bytes(-2)) else {
                return false;
            };
            let der = rsa_public_der(&n, &e);
            ring::signature::UnparsedPublicKey::new(&ring::signature::RSA_PKCS1_2048_8192_SHA256, der)
                .verify(&message, signature)
                .is_ok()
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b64(value: &Value) -> Vec<u8> {
        URL_SAFE_NO_PAD
            .decode(value.as_str().expect("a string"))
            .expect("base64url")
    }

    fn ceremony() -> Ceremony {
        Ceremony::new("localhost", "http://localhost:8788")
    }

    /// authenticator data: (rp id hash, flags, counter, the attested credential data that follows)
    fn parse(auth: &[u8]) -> ([u8; 32], u8, u32, Vec<u8>) {
        let hash: [u8; 32] = auth[..32].try_into().expect("32 bytes");
        let counter = u32::from_be_bytes(auth[33..37].try_into().expect("4 bytes"));
        (hash, auth[32], counter, auth[37..].to_vec())
    }

    fn attested(credential: &Value) -> Vec<u8> {
        let object = b64(&credential["response"]["attestationObject"]);
        let Cbor::Map(entries) = ciborium::de::from_reader::<Cbor, _>(object.as_slice()).expect("CBOR") else {
            panic!("the attestation object is a map");
        };
        entries
            .into_iter()
            .find_map(|(k, v)| match (k, v) {
                (Cbor::Text(t), Cbor::Bytes(b)) if t == "authData" => Some(b),
                _ => None,
            })
            .expect("authData")
    }

    #[test]
    fn algorithms_carry_their_cose_identifiers() {
        assert_eq!(Alg::ALL.map(Alg::cose), [-7, -8, -257]);
        assert_eq!(Alg::ALL.map(Alg::name), ["es256", "eddsa", "rs256"]);
    }

    #[test]
    fn a_seed_makes_the_key_and_credential_id_repeatable_and_distinct() {
        for alg in Alg::ALL {
            let a = SoftPasskey::new(alg, "one");
            let b = SoftPasskey::new(alg, "one");
            let c = SoftPasskey::new(alg, "two");
            assert_eq!(a.credential_id(), b.credential_id());
            assert_eq!(a.cose_public_key(), b.cose_public_key());
            assert_ne!(a.credential_id(), c.credential_id());
            assert_eq!(a.credential_id().len(), 32);
            if alg != Alg::Rs256 {
                assert_ne!(a.cose_public_key(), c.cose_public_key(), "{alg:?} keys follow the seed");
            }
        }
    }

    #[test]
    fn a_registration_attests_the_credential_under_the_relying_party() {
        for alg in Alg::ALL {
            let mut key = SoftPasskey::new(alg, "owner");
            let credential = key.registration("Y2hhbGxlbmdl", &ceremony());
            assert_eq!(credential["id"], credential["rawId"]);
            assert_eq!(credential["type"], "public-key");
            let client: Value = serde_json::from_slice(&b64(&credential["response"]["clientDataJSON"])).expect("JSON");
            assert_eq!(client["type"], "webauthn.create");
            assert_eq!(client["challenge"], "Y2hhbGxlbmdl");
            assert_eq!(client["origin"], "http://localhost:8788");
            assert_eq!(client["crossOrigin"], false);
            let auth = attested(&credential);
            let (hash, flag_byte, counter, tail) = parse(&auth);
            assert_eq!(hash.to_vec(), Sha256::digest(b"localhost").to_vec());
            assert_eq!(flag_byte, flags::UP | flags::UV | flags::AT, "{alg:?}");
            assert_eq!(counter, 1);
            assert_eq!(&tail[..16], &[0u8; 16], "no AAGUID");
            let id_len = usize::from(u16::from_be_bytes([tail[16], tail[17]]));
            assert_eq!(&tail[18..18 + id_len], key.credential_id());
            assert_eq!(&tail[18 + id_len..], key.cose_public_key().as_slice());
        }
    }

    #[test]
    fn every_algorithm_signs_an_assertion_that_an_independent_verifier_accepts() {
        for alg in Alg::ALL {
            let mut key = SoftPasskey::new(alg, "owner");
            let assertion = key.assertion("bG9naW4", &ceremony().user_handle(b"handle"));
            let response = &assertion["response"];
            let (auth, client, signature) = (
                b64(&response["authenticatorData"]),
                b64(&response["clientDataJSON"]),
                b64(&response["signature"]),
            );
            assert!(
                verify_assertion_signature(&key.cose_public_key(), &auth, &client, &signature),
                "{alg:?}"
            );
            assert_eq!(b64(&response["userHandle"]), b"handle");
            let (_, flag_byte, counter, tail) = parse(&auth);
            assert_eq!(flag_byte, flags::UP | flags::UV);
            assert_eq!(counter, 1);
            assert!(tail.is_empty(), "an assertion carries no attested credential data");
            let parsed: Value = serde_json::from_slice(&client).expect("JSON");
            assert_eq!(parsed["type"], "webauthn.get");
            // The verifier is not a rubber stamp: another key, other data or a damaged signature fail.
            let other = SoftPasskey::new(alg, "other");
            if alg != Alg::Rs256 {
                assert!(!verify_assertion_signature(
                    &other.cose_public_key(),
                    &auth,
                    &client,
                    &signature
                ));
            }
            assert!(!verify_assertion_signature(
                &key.cose_public_key(),
                &auth,
                b"{}",
                &signature
            ));
            let mut broken = signature.clone();
            broken[signature.len() - 1] ^= 1;
            assert!(!verify_assertion_signature(
                &key.cose_public_key(),
                &auth,
                &client,
                &broken
            ));
        }
    }

    #[test]
    fn counters_count_up_unless_the_ceremony_fixes_them() {
        let mut key = SoftPasskey::new(Alg::Es256, "owner");
        let counter = |credential: &Value| parse(&b64(&credential["response"]["authenticatorData"])).2;
        assert_eq!(counter(&key.assertion("a", &ceremony())), 1);
        assert_eq!(counter(&key.assertion("a", &ceremony())), 2);
        assert_eq!(counter(&key.assertion("a", &ceremony().counter(Counter::Fixed(0)))), 0);
        assert_eq!(key.sign_count(), 0);
        assert_eq!(counter(&key.assertion("a", &ceremony().counter(Counter::Fixed(9)))), 9);
        assert_eq!(counter(&key.assertion("a", &ceremony())), 10);
    }

    #[test]
    fn flags_follow_the_ceremony() {
        let mut key = SoftPasskey::new(Alg::EdDsa, "owner");
        let mut flag_byte = |c: &Ceremony| {
            let assertion = key.assertion("a", c);
            parse(&b64(&assertion["response"]["authenticatorData"])).1
        };
        assert_eq!(flag_byte(&ceremony().without_user_verification()), flags::UP);
        assert_eq!(flag_byte(&ceremony().without_user_presence()), flags::UV);
        assert_eq!(
            flag_byte(&ceremony().synced()),
            flags::UP | flags::UV | flags::BE | flags::BS
        );
    }

    #[test]
    fn misbehaviour_is_visible_in_the_output() {
        let mut key = SoftPasskey::new(Alg::Es256, "owner");
        let mut client = |c: &Ceremony| -> Value {
            let assertion = key.assertion("a", c);
            serde_json::from_slice(&b64(&assertion["response"]["clientDataJSON"])).expect("JSON")
        };
        assert_eq!(
            client(&ceremony().origin("https://elsewhere.example"))["origin"],
            "https://elsewhere.example"
        );
        assert_eq!(client(&ceremony().cross_origin())["crossOrigin"], true);
        assert_eq!(
            client(&ceremony().client_data_type("webauthn.create"))["type"],
            "webauthn.create"
        );
        let scoped = key.assertion("a", &ceremony().scoped_to("elsewhere.example"));
        let (hash, ..) = parse(&b64(&scoped["response"]["authenticatorData"]));
        assert_eq!(hash.to_vec(), Sha256::digest(b"elsewhere.example").to_vec());
        let honest = key.assertion("a", &ceremony());
        let tampered = key.assertion("a", &ceremony().tampered());
        let verify = |a: &Value| {
            let r = &a["response"];
            verify_assertion_signature(
                &key.cose_public_key(),
                &b64(&r["authenticatorData"]),
                &b64(&r["clientDataJSON"]),
                &b64(&r["signature"]),
            )
        };
        assert!(verify(&honest));
        assert!(!verify(&tampered));
    }

    #[test]
    fn cose_keys_have_the_shapes_relying_parties_decode() {
        let entries = |alg| {
            let key = SoftPasskey::new(alg, "owner").cose_public_key();
            let Cbor::Map(entries) = ciborium::de::from_reader::<Cbor, _>(key.as_slice()).expect("CBOR") else {
                panic!("a COSE key is a map");
            };
            entries
                .into_iter()
                .map(|(k, v)| match k {
                    Cbor::Integer(i) => (i64::try_from(i128::from(i)).expect("small key"), v),
                    other => panic!("COSE keys are integers, got {other:?}"),
                })
                .collect::<Vec<_>>()
        };
        let es = entries(Alg::Es256);
        assert_eq!(es.iter().map(|(k, _)| *k).collect::<Vec<_>>(), [1, 3, -1, -2, -3]);
        assert!(matches!(&es[3].1, Cbor::Bytes(b) if b.len() == 32));
        let ed = entries(Alg::EdDsa);
        assert_eq!(ed.iter().map(|(k, _)| *k).collect::<Vec<_>>(), [1, 3, -1, -2]);
        let rs = entries(Alg::Rs256);
        assert!(
            matches!(&rs[2].1, Cbor::Bytes(n) if n.len() == 256),
            "a 2048-bit modulus"
        );
        assert!(
            matches!(&rs[3].1, Cbor::Bytes(e) if e == &[1, 0, 1]),
            "the exponent 65537"
        );
    }

    #[test]
    fn rsa_public_keys_round_trip_through_der() {
        for slot in 0..RS256_TEST_KEYS.len() {
            let key = SoftPasskey::build(Alg::Rs256, "owner", "owner", Some(slot));
            let Signer::Rs256(pair) = &key.signer else {
                panic!("RS256")
            };
            let (n, e) = rsa_components(pair.public().as_ref());
            assert_eq!(n.len(), 256, "key {slot} is 2048 bits");
            assert_eq!(rsa_public_der(&n, &e), pair.public().as_ref());
        }
    }

    /// Whether an assertion `signer` makes verifies against the COSE public key `cose`.
    fn signs_for(signer: &mut SoftPasskey, cose: &[u8]) -> bool {
        let assertion = signer.assertion("bG9naW4", &ceremony());
        let response = &assertion["response"];
        verify_assertion_signature(
            cose,
            &b64(&response["authenticatorData"]),
            &b64(&response["clientDataJSON"]),
            &b64(&response["signature"]),
        )
    }

    fn rsa_key(slot: usize) -> Vec<u8> {
        SoftPasskey::build(Alg::Rs256, "x", "x", Some(slot)).cose_public_key()
    }

    #[test]
    fn rs256_seeds_pick_one_of_two_working_keys() {
        let mut keys = std::collections::BTreeSet::new();
        for seed in ["one", "two", "three", "four", "five", "six", "seven", "eight"] {
            let mut key = SoftPasskey::new(Alg::Rs256, seed);
            let public = key.cose_public_key();
            assert_eq!(key.rsa_slot, usize::from(public == rsa_key(1)), "{seed}");
            assert!(
                signs_for(&mut key, &public),
                "{seed}: the embedded key signs and verifies"
            );
            keys.insert(public);
        }
        assert_eq!(keys.len(), 2, "both embedded keys are in use");
        assert_ne!(rsa_key(0), rsa_key(1));
    }

    #[test]
    fn another_key_differs_and_signs_in_vain_under_the_enrolled_credential_id() {
        for alg in Alg::ALL {
            for seed in ["one", "two", "three", "four", "five", "six"] {
                let enrolled = SoftPasskey::new(alg, seed);
                let enrolled_public = enrolled.cose_public_key();
                let mut other = enrolled.other_key("attacker");
                let other_public = other.cose_public_key();
                assert_ne!(
                    other_public, enrolled_public,
                    "{alg:?} {seed}: the keys differ whatever the seed"
                );
                assert_eq!(other.alg(), alg);
                assert_eq!(
                    other.credential_id(),
                    SoftPasskey::new(alg, "attacker").credential_id(),
                    "the credential id follows the seed that was given"
                );
                assert!(
                    signs_for(&mut other, &other_public),
                    "{alg:?} {seed}: it signs with its own key"
                );
                let mut forged = enrolled
                    .other_key("attacker")
                    .with_credential_id(enrolled.credential_id());
                assert_eq!(forged.credential_id_b64(), enrolled.credential_id_b64());
                assert!(
                    !signs_for(&mut forged, &enrolled_public),
                    "{alg:?} {seed}: the enrolled key does not accept it"
                );
            }
        }
    }
}
