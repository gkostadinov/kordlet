//! Secret slots, the secret value and the store trait.
//!
//! A [`Slot`] names one secret: lower-case segments separated by `/`, each `[a-z0-9][a-z0-9._-]{0,63}`. No segment
//! can be empty, start with a dot or hold a separator, so a slot never climbs out of its store (`ARCHITECTURE.md`
//! 10.2).
//!
//! A [`Secret`] has no `Debug`, `Display` or `Clone`, and zeroes its bytes on drop:
//!
//! ```compile_fail,E0277
//! let secret = kordlet_secrets::Secret::from_string("a value that is long enough".to_string());
//! println!("{:?}", secret);
//! ```
//!
//! ```compile_fail,E0277
//! let secret = kordlet_secrets::Secret::from_string("a value that is long enough".to_string());
//! println!("{}", secret);
//! ```
//!
//! ```compile_fail,E0599
//! let secret = kordlet_secrets::Secret::from_string("a value that is long enough".to_string());
//! let copy = secret.clone();
//! ```
//!
//! Reading a secret needs a [`LiveGrant`]; code that was never handed one cannot read:
//!
//! ```compile_fail,E0061
//! use kordlet_secrets::SecretStore;
//! let store = kordlet_secrets::file::FileStore::new("/nonexistent");
//! let slot: kordlet_secrets::Slot = "demo/token".parse().unwrap();
//! let _ = store.read(&slot);
//! ```
//!
//! This file is a frozen safety surface (`frozen.d/`).

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use kordlet_net::LiveGrant;
use zeroize::Zeroize;

/// The longest segment of a slot name.
pub const SEGMENT_MAX: usize = 64;

/// A named place that holds one secret. Constructed only through [`Slot::parse`] (or `str::parse`), so every value
/// satisfies the grammar.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Slot(String);

impl Slot {
    /// Parses a slot name: `[a-z0-9][a-z0-9._-]{0,63}(/[a-z0-9][a-z0-9._-]{0,63})*`.
    pub fn parse(name: &str) -> Result<Slot, SecretError> {
        if valid_slot(name) {
            Ok(Slot(name.to_string()))
        } else {
            Err(SecretError::InvalidSlot)
        }
    }

    /// The slot name.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The segments of the name.
    pub fn segments(&self) -> impl Iterator<Item = &str> {
        self.0.split('/')
    }

    /// The file that holds this slot under `root`: one directory per leading segment, and the last segment with the
    /// given extension. The extension keeps a slot `a` and a slot `a/b` from meeting (`a.secret` and `a/b.secret`).
    pub fn path_in(&self, root: &Path, extension: &str) -> PathBuf {
        let mut path = root.to_path_buf();
        let mut segments = self.segments().peekable();
        while let Some(segment) = segments.next() {
            if segments.peek().is_some() {
                path.push(segment);
            } else {
                path.push(format!("{segment}.{extension}"));
            }
        }
        path
    }
}

impl FromStr for Slot {
    type Err = SecretError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Slot::parse(s)
    }
}

impl fmt::Debug for Slot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Slot({:?})", self.0)
    }
}

impl fmt::Display for Slot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Whether a name satisfies the slot grammar.
pub fn valid_slot(name: &str) -> bool {
    !name.is_empty() && name.split('/').all(valid_segment)
}

fn valid_segment(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    match bytes.split_first() {
        Some((first, rest)) => {
            (first.is_ascii_lowercase() || first.is_ascii_digit())
                && rest.len() < SEGMENT_MAX
                && rest
                    .iter()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-'))
        }
        None => false,
    }
}

/// A secret value. It has no `Debug`, `Display` or `Clone`, and zeroes its bytes on drop.
pub struct Secret {
    bytes: Vec<u8>,
}

impl Secret {
    /// Takes ownership of a value.
    pub fn from_string(value: String) -> Secret {
        Secret {
            bytes: value.into_bytes(),
        }
    }

    /// Takes ownership of raw bytes.
    pub fn from_bytes(bytes: Vec<u8>) -> Secret {
        Secret { bytes }
    }

    /// The value. Callers keep the borrow short and never log, format or persist it outside a store.
    pub fn expose(&self) -> &[u8] {
        &self.bytes
    }

    /// The value as text, when it is UTF-8.
    pub fn expose_str(&self) -> Option<&str> {
        std::str::from_utf8(&self.bytes).ok()
    }

    /// The length in bytes.
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// Whether the value is empty.
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.bytes.zeroize();
    }
}

/// Why a secret could not be read or written. No variant carries the value, and none carries a path.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SecretError {
    /// The slot name breaks the grammar.
    #[error("Invalid secret slot")]
    InvalidSlot,
    /// Nothing is stored in the slot.
    #[error("Secret not found")]
    NotFound,
    /// A secret is stored in the slot already, and the caller makes one only once.
    #[error("A secret is already stored in the slot")]
    Exists,
    /// The file is a symlink, sits under a symlink, or is not a regular file.
    #[error("Secret must be a regular file")]
    NotRegularFile,
    /// Group or other users may read or write the file.
    #[error("Secret file must be private (chmod 600)")]
    NotPrivate,
    /// The value is shorter than 20 or longer than 8,192 characters, holds a line break, or is not UTF-8.
    #[error("Invalid secret file")]
    InvalidValue,
    /// This store does not exist on this platform or build.
    #[error("secret store unavailable: {0}")]
    Unavailable(&'static str),
    /// The build is unsigned or ad-hoc signed, or does not satisfy the configured designated requirement.
    #[error("refusing to create a keychain item: this build is not signed with the stable signing identity")]
    UnsignedBuild,
    /// An operating-system error, by kind only.
    #[error("secret store I/O error: {0:?}")]
    Io(std::io::ErrorKind),
    /// The platform store refused, with its status code.
    #[error("secret store refused the operation (status {0})")]
    Platform(i64),
}

impl From<std::io::Error> for SecretError {
    fn from(e: std::io::Error) -> Self {
        if e.kind() == std::io::ErrorKind::NotFound {
            SecretError::NotFound
        } else {
            SecretError::Io(e.kind())
        }
    }
}

/// Where secrets live. Reading and writing need a grant.
pub trait SecretStore: Send + Sync {
    fn read(&self, g: &LiveGrant, slot: &Slot) -> Result<Secret, SecretError>;
    fn write(&self, g: &LiveGrant, slot: &Slot, value: &Secret) -> Result<(), SecretError>;
}

/// The shortest secret value, in characters (v1 `config.read_secret`).
pub const VALUE_MIN_CHARS: usize = 20;
/// The longest secret value, in characters.
pub const VALUE_MAX_CHARS: usize = 8192;

/// Python's `str.isspace`, which `str.strip` uses: Rust's whitespace plus the four separator controls.
pub(crate) fn is_py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// Validates a stored value as v1 does: stripped of surrounding whitespace, 20 to 8,192 characters, no line feed.
/// Returns the stripped value.
pub(crate) fn checked_value(raw: &[u8]) -> Result<&str, SecretError> {
    let text = std::str::from_utf8(raw).map_err(|_| SecretError::InvalidValue)?;
    let value = text.trim_matches(is_py_space);
    let chars = value.chars().count();
    if !(VALUE_MIN_CHARS..=VALUE_MAX_CHARS).contains(&chars) || value.contains('\n') {
        return Err(SecretError::InvalidValue);
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn slots_follow_the_grammar() {
        for good in [
            "a",
            "0",
            "demo/token",
            "acme/demo/github.token",
            "a-b_c.d",
            &"a".repeat(64),
        ] {
            assert!(Slot::parse(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "/",
            "a/",
            "/a",
            "a//b",
            "..",
            "../a",
            "a/../b",
            ".hidden",
            "a/.b",
            "-a",
            "_a",
            "A",
            "demo/Token",
            "a b",
            "a\\b",
            "a\0b",
            "é",
            &"a".repeat(65),
        ] {
            assert_eq!(Slot::parse(bad), Err(SecretError::InvalidSlot), "{bad:?}");
        }
    }

    #[test]
    fn a_slot_path_stays_inside_its_root() {
        let root = Path::new("/store");
        let slot: Slot = "acme/demo/token".parse().unwrap();
        assert_eq!(slot.path_in(root, "secret"), Path::new("/store/acme/demo/token.secret"));
        let short: Slot = "acme".parse().unwrap();
        assert_eq!(short.path_in(root, "secret"), Path::new("/store/acme.secret"));
    }

    #[test]
    fn values_are_checked_like_v1() {
        assert_eq!(
            checked_value(b"  aaaaaaaaaaaaaaaaaaaa \n").unwrap(),
            "aaaaaaaaaaaaaaaaaaaa"
        );
        assert_eq!(checked_value(b"short"), Err(SecretError::InvalidValue));
        assert_eq!(checked_value(b"aaaaaaaaaa\naaaaaaaaaa"), Err(SecretError::InvalidValue));
        assert_eq!(checked_value(&[0xff; 30]), Err(SecretError::InvalidValue));
        assert!(
            checked_value("é".repeat(20).as_bytes()).is_ok(),
            "characters, not bytes"
        );
        assert!(checked_value("a".repeat(8192).as_bytes()).is_ok());
        assert_eq!(
            checked_value("a".repeat(8193).as_bytes()),
            Err(SecretError::InvalidValue)
        );
        assert!(
            checked_value("aaaaaaaaaa\raaaaaaaaaa".as_bytes()).is_ok(),
            "v1 rejects only line feeds"
        );
    }

    #[test]
    fn errors_never_carry_values_or_paths() {
        assert_eq!(
            SecretError::Io(std::io::ErrorKind::PermissionDenied).to_string(),
            "secret store I/O error: PermissionDenied"
        );
        assert_eq!(
            SecretError::NotPrivate.to_string(),
            "Secret file must be private (chmod 600)"
        );
    }

    #[test]
    fn a_secret_exposes_its_bytes() {
        let secret = Secret::from_string("a value that is long enough".to_string());
        assert_eq!(secret.expose_str(), Some("a value that is long enough"));
        assert_eq!(secret.len(), 27);
        assert!(!secret.is_empty());
        assert_eq!(Secret::from_bytes(vec![0xff]).expose_str(), None);
    }

    proptest! {
        #[test]
        fn slot_grammar_fuzz(name in "[a-z0-9._/\\\\-]{0,80}") {
            match Slot::parse(&name) {
                Ok(slot) => {
                    let root = Path::new("/root");
                    let path = slot.path_in(root, "secret");
                    prop_assert!(path.starts_with(root));
                    for component in path.strip_prefix(root).unwrap().components() {
                        let is_normal = matches!(component, std::path::Component::Normal(_));
                        prop_assert!(is_normal);
                    }
                    prop_assert!(!name.split('/').any(|s| s.is_empty() || s == "." || s == ".."));
                    prop_assert!(!name.contains('\\'));
                }
                Err(e) => prop_assert_eq!(e, SecretError::InvalidSlot),
            }
        }

        #[test]
        fn any_text_either_parses_or_is_refused(name in "\\PC{0,40}") {
            if let Ok(slot) = Slot::parse(&name) {
                prop_assert!(name.split('/').all(|s| !s.is_empty() && !s.starts_with('.')));
                prop_assert_eq!(slot.as_str(), name.as_str());
            }
        }
    }
}
