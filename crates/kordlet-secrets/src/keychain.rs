//! The macOS Keychain store (`ARCHITECTURE.md` 10.2, 10.3), behind the `keychain` feature.
//!
//! A slot is a generic-password item with the store's service name and the slot as its account. Items are created
//! by the running binary, so the login keychain's access list trusts that binary's designated requirement: every
//! later build signed with the same stable identity reads them without a prompt, and nothing else does silently.
//! That only holds for a binary signed with a certificate, so [`KeychainStore`] refuses to create an item when this
//! build is unsigned, ad-hoc signed, or does not satisfy the designated requirement it was configured with. Reading
//! needs no such check: the access list decides.
//!
//! Without the feature, or off macOS, [`available`] is false and no store type exists.
//!
//! This file is a frozen safety surface (`frozen.d/`).

/// The requirement every creating build must satisfy on top of the configured one: a certificate-based signature.
/// An ad-hoc signature has no certificate, so its designated requirement is its own hash and changes every build.
pub const CERTIFICATE_REQUIRED: &str = "certificate leaf[subject.CN] exists";

/// Whether this build has a Keychain store.
pub const fn available() -> bool {
    cfg!(all(target_os = "macos", feature = "keychain"))
}

#[cfg(all(target_os = "macos", feature = "keychain"))]
pub use imp::KeychainStore;

#[cfg(all(target_os = "macos", feature = "keychain"))]
mod imp {
    use std::str::FromStr;

    use kordlet_net::LiveGrant;
    use security_framework::os::macos::code_signing::{Flags, SecCode, SecRequirement};
    use security_framework::passwords::{get_generic_password, set_generic_password};

    use super::CERTIFICATE_REQUIRED;
    use crate::slots::{Secret, SecretError, SecretStore, Slot, checked_value};

    /// `errSecItemNotFound`.
    const ITEM_NOT_FOUND: i32 = -25300;

    /// Keychain items under one service name.
    #[derive(Debug, Clone)]
    pub struct KeychainStore {
        service: String,
        requirement: String,
    }

    impl KeychainStore {
        /// A store for `service` (for example `kordlet`). `designated_requirement` is the code requirement of the
        /// stable signing identity, from configuration outside the repository; a build that does not satisfy it
        /// creates no items.
        pub fn new(service: &str, designated_requirement: &str) -> KeychainStore {
            KeychainStore {
                service: service.to_string(),
                requirement: designated_requirement.to_string(),
            }
        }

        /// Whether the running binary may create items: signed with a certificate and satisfying the configured
        /// designated requirement.
        pub fn check_signed(&self) -> Result<(), SecretError> {
            let me = SecCode::for_self(Flags::NONE).map_err(|_| SecretError::UnsignedBuild)?;
            for text in [CERTIFICATE_REQUIRED, self.requirement.as_str()] {
                let requirement = SecRequirement::from_str(text).map_err(|_| SecretError::UnsignedBuild)?;
                me.check_validity(Flags::NONE, &requirement)
                    .map_err(|_| SecretError::UnsignedBuild)?;
            }
            Ok(())
        }

        pub(crate) fn read_unchecked(&self, slot: &Slot) -> Result<Secret, SecretError> {
            match get_generic_password(&self.service, slot.as_str()) {
                Ok(bytes) => {
                    let secret = Secret::from_bytes(bytes);
                    let value = checked_value(secret.expose())?.to_string();
                    Ok(Secret::from_string(value))
                }
                Err(e) if e.code() == ITEM_NOT_FOUND => Err(SecretError::NotFound),
                Err(e) => Err(SecretError::Platform(i64::from(e.code()))),
            }
        }

        pub(crate) fn write_unchecked(&self, slot: &Slot, value: &Secret) -> Result<(), SecretError> {
            let checked = checked_value(value.expose())?;
            if checked.len() != value.len() {
                return Err(SecretError::InvalidValue);
            }
            self.check_signed()?;
            set_generic_password(&self.service, slot.as_str(), value.expose())
                .map_err(|e| SecretError::Platform(i64::from(e.code())))
        }
    }

    impl SecretStore for KeychainStore {
        fn read(&self, _g: &LiveGrant, slot: &Slot) -> Result<Secret, SecretError> {
            self.read_unchecked(slot)
        }

        fn write(&self, _g: &LiveGrant, slot: &Slot, value: &Secret) -> Result<(), SecretError> {
            self.write_unchecked(slot, value)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn an_unsigned_test_binary_creates_no_item() {
            // `cargo test` binaries are unsigned or ad-hoc signed by the linker; neither may create an item.
            let store = KeychainStore::new("kordlet-test", "anchor apple generic");
            let slot: Slot = "demo/refused".parse().unwrap();
            let value = Secret::from_string("a-test-value-of-sufficient-length".to_string());
            assert_eq!(store.write_unchecked(&slot, &value), Err(SecretError::UnsignedBuild));
        }

        const TEST_NAME: &str = "keychain::imp::tests::an_item_written_by_one_signed_binary_is_read_by_another";
        const SERVICE: &str = "kordlet-identity-test";

        /// Two copies of this test binary at different paths, each signed with the identity, act as two builds of
        /// one signed product: the first writes an item, the second must read it without a prompt.
        #[test]
        #[ignore = "needs KORDLET_TEST_SIGNING_IDENTITY and KORDLET_TEST_DESIGNATED_REQUIREMENT; writes to the login keychain"]
        fn an_item_written_by_one_signed_binary_is_read_by_another() {
            let requirement = std::env::var("KORDLET_TEST_DESIGNATED_REQUIREMENT").expect("designated requirement");
            let slot: Slot = "identity/check".parse().unwrap();
            if let Ok(mode) = std::env::var("KORDLET_KEYCHAIN_CHILD") {
                let value = std::env::var("KORDLET_KEYCHAIN_VALUE").expect("value");
                let store = KeychainStore::new(SERVICE, &requirement);
                match mode.as_str() {
                    "write" => store
                        .write_unchecked(&slot, &Secret::from_string(value))
                        .expect("write"),
                    _ => assert_eq!(
                        store.read_unchecked(&slot).expect("read").expose_str(),
                        Some(value.as_str())
                    ),
                }
                return;
            }
            let identity = std::env::var("KORDLET_TEST_SIGNING_IDENTITY").expect("signing identity");
            let exe = std::env::current_exe().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let value = format!("identity-check-{}", std::process::id()).repeat(2);
            let mut copies = Vec::new();
            for name in ["writer", "reader"] {
                let path = dir.path().join(name);
                std::fs::copy(&exe, &path).unwrap();
                let signed = std::process::Command::new("codesign")
                    .args([
                        "--force",
                        "--sign",
                        &identity,
                        "--identifier",
                        "org.example.kordlet-keychain-test",
                    ])
                    .arg(&path)
                    .status()
                    .unwrap();
                assert!(signed.success(), "codesign {name}");
                copies.push(path);
            }
            for (path, mode) in copies.iter().zip(["write", "read"]) {
                let status = std::process::Command::new(path)
                    .args(["--exact", TEST_NAME, "--ignored", "--nocapture"])
                    .env("KORDLET_KEYCHAIN_CHILD", mode)
                    .env("KORDLET_KEYCHAIN_VALUE", &value)
                    .status()
                    .unwrap();
                assert!(status.success(), "{mode}");
            }
            let _ = security_framework::passwords::delete_generic_password(SERVICE, slot.as_str());
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn availability_follows_the_feature_and_platform() {
        assert_eq!(super::available(), cfg!(all(target_os = "macos", feature = "keychain")));
    }
}
