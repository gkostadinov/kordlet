//! Resource URIs of the form `scheme:kind:id[:more]`.
//!
//! A URI is a scheme followed by one or more segments separated by `:`. The scheme is `[a-z][a-z0-9_.-]*`; a segment
//! is non-empty and holds no `:`, whitespace or control character (so `branch:acme/demo:main` is valid). The known
//! schemes have a fixed number of leading segments; `ssh`, `hv` and `device` accept further `:`-separated segments
//! after them, because their last part may itself hold colons (a PCI address such as `0000:01:00.0`):
//!
//! | Scheme | Shape |
//! |---|---|
//! | `worktree` | `worktree:<project>` |
//! | `ssh` | `ssh:<site>:<host>[:more]` |
//! | `hv` | `hv:<site>:node:<name>`, `hv:<site>:vm:<id>` or `hv:<site>:gpu:<pci-id>`, each `[:more]` |
//! | `device` | `device:<site>:<kind>:<serial>[:more]` |
//! | `human` | `human:<owner>` |
//! | `branch` | `branch:<repo>:<name>` |
//!
//! Any other text is accepted verbatim as opaque, as long as it is non-empty, at most [`MAX_LEN`] bytes and holds
//! no control character. This keeps resource names that come from elsewhere, such as an agent hub's own lock names
//! (`PROJECT:CHECKOUT`, owner-configured templates), representable as they are. Only a URI whose scheme is one of
//! the known schemes above is held to that scheme's shape. [`ResourceUri::is_opaque`] tells the two apart.
//!
//! The site segment of `hv` is required: a hypervisor id is only unique within its site, so `hv:vm:<id>` is not a
//! valid `hv` URI.

use std::fmt;
use std::str::FromStr;

/// The longest URI accepted, in bytes.
pub const MAX_LEN: usize = 512;

/// A resource URI. Unknown schemes are accepted as opaque.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ResourceUri(String);

/// Why text is not a resource URI.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UriError {
    #[error("a resource URI is at most {MAX_LEN} bytes")]
    TooLong,
    #[error("a resource URI is not empty")]
    Empty,
    #[error("a resource URI holds no control character")]
    ControlCharacter,
    #[error("a resource URI segment is non-empty and holds no colon, whitespace or control character")]
    BadSegment,
    #[error("a `{scheme}` URI has the shape {shape}")]
    WrongShape { scheme: &'static str, shape: &'static str },
}

/// The schemes with a fixed shape: (scheme, segments after the scheme, whether more may follow, shape text).
const KNOWN: &[(&str, usize, bool, &str)] = &[
    ("worktree", 1, false, "worktree:<project>"),
    ("ssh", 2, true, "ssh:<site>:<host>[:more]"),
    ("hv", 3, true, "hv:<site>:node|vm|gpu:<id>[:more]"),
    ("device", 3, true, "device:<site>:<kind>:<serial>[:more]"),
    ("human", 1, false, "human:<owner>"),
    ("branch", 2, false, "branch:<repo>:<name>"),
];

impl ResourceUri {
    /// The URI text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The scheme, for example `branch`.
    pub fn scheme(&self) -> &str {
        self.0.split(':').next().unwrap_or_default()
    }

    /// The segments after the scheme.
    pub fn segments(&self) -> impl Iterator<Item = &str> {
        self.0.split(':').skip(1)
    }

    /// Whether the scheme is one of the known, shape-checked schemes.
    pub fn is_known_scheme(&self) -> bool {
        KNOWN.iter().any(|(s, _, _, _)| *s == self.scheme())
    }

    /// Whether the URI was accepted verbatim, without a shape check (any scheme that is not a known one).
    pub fn is_opaque(&self) -> bool {
        !self.is_known_scheme()
    }
}

impl FromStr for ResourceUri {
    type Err = UriError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.len() > MAX_LEN {
            return Err(UriError::TooLong);
        }
        if s.is_empty() {
            return Err(UriError::Empty);
        }
        if s.chars().any(char::is_control) {
            return Err(UriError::ControlCharacter);
        }
        let mut parts = s.split(':');
        let scheme = parts.next().unwrap_or_default();
        if let Some((name, count, more, shape)) = KNOWN.iter().find(|(name, _, _, _)| *name == scheme) {
            let segments: Vec<&str> = parts.collect();
            if segments
                .iter()
                .any(|seg| seg.is_empty() || seg.chars().any(char::is_whitespace))
            {
                return Err(UriError::BadSegment);
            }
            let count_ok = segments.len() == *count || (*more && segments.len() > *count);
            let shape_ok = count_ok && (*name != "hv" || matches!(segments[1], "node" | "vm" | "gpu"));
            if !shape_ok {
                return Err(UriError::WrongShape { scheme: name, shape });
            }
        }
        Ok(ResourceUri(s.to_string()))
    }
}

impl fmt::Display for ResourceUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl serde::Serialize for ResourceUri {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> serde::Deserialize<'de> for ResourceUri {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(s: &str) -> ResourceUri {
        s.parse().unwrap_or_else(|e| panic!("{s}: {e}"))
    }

    #[test]
    fn known_shapes_parse() {
        for s in [
            "worktree:demo",
            "ssh:site-a:host-a",
            "hv:site-a:node:node-1",
            "hv:site-a:vm:101",
            "hv:site-a:gpu:0000:01:00.0",
            "ssh:site-a:host-a:2222",
            "device:site-a:usb:1-2:1.0",
            "device:site-a:printer:SN123",
            "human:user",
            "branch:acme/demo:main",
            "branch:acme/demo:feature/x.y",
        ] {
            let uri = ok(s);
            assert!(uri.is_known_scheme());
            assert_eq!(uri.to_string(), s);
        }
        let uri = ok("branch:acme/demo:main");
        assert_eq!(uri.scheme(), "branch");
        assert_eq!(uri.segments().collect::<Vec<_>>(), ["acme/demo", "main"]);
    }

    #[test]
    fn unknown_schemes_are_opaque() {
        let uri = ok("gpu:host-a:0:extra:more");
        assert!(!uri.is_known_scheme());
        assert!(uri.is_opaque());
        assert_eq!(uri.segments().count(), 4);
        ok("x.y-z_1:a");
        // Names from an agent hub or an owner template are kept verbatim.
        for s in [
            "PROJECT:CHECKOUT",
            "Kordlet:x",
            "a:b:",
            "noseg",
            "x:a::b",
            "x:a b",
            "Branch:a:b",
            "1x:a",
        ] {
            let uri = ok(s);
            assert!(uri.is_opaque(), "{s}");
            assert_eq!(uri.as_str(), s);
            let back: ResourceUri = serde_json::from_value(serde_json::to_value(&uri).unwrap()).unwrap();
            assert_eq!(back, uri);
        }
        assert!(!ok("branch:acme/demo:main").is_opaque());
    }

    #[test]
    fn rejects() {
        let cases = [
            ("", UriError::Empty),
            ("x:a\u{0}", UriError::ControlCharacter),
            ("PROJECT:\nCHECKOUT", UriError::ControlCharacter),
            ("branch:a:", UriError::BadSegment),
            ("ssh:a::b", UriError::BadSegment),
            ("human:a b", UriError::BadSegment),
        ];
        for (text, err) in cases {
            assert_eq!(text.parse::<ResourceUri>(), Err(err), "{text:?}");
        }
        assert!(matches!(
            "worktree:a:b".parse::<ResourceUri>(),
            Err(UriError::WrongShape { .. })
        ));
        assert!(matches!(
            "hv:s:box:1".parse::<ResourceUri>(),
            Err(UriError::WrongShape { .. })
        ));
        assert!(matches!(
            "hv:s:node".parse::<ResourceUri>(),
            Err(UriError::WrongShape { .. })
        ));
        // The site segment is required.
        assert!(matches!(
            "hv:vm:101".parse::<ResourceUri>(),
            Err(UriError::WrongShape { .. })
        ));
        assert!(matches!(
            "worktree".parse::<ResourceUri>(),
            Err(UriError::WrongShape { .. })
        ));
        assert!(matches!(
            "branch:a:b:c".parse::<ResourceUri>(),
            Err(UriError::WrongShape { .. })
        ));
        assert!(matches!(
            "branch:repo".parse::<ResourceUri>(),
            Err(UriError::WrongShape { .. })
        ));
        assert_eq!(
            format!("x:{}", "a".repeat(MAX_LEN)).parse::<ResourceUri>(),
            Err(UriError::TooLong)
        );
    }

    #[test]
    fn serde_validates() {
        let uri: ResourceUri = serde_json::from_str("\"human:user\"").unwrap();
        assert_eq!(serde_json::to_string(&uri).unwrap(), "\"human:user\"");
        assert!(serde_json::from_str::<ResourceUri>("\"human\"").is_err());
        assert!(serde_json::from_str::<ResourceUri>("\"\"").is_err());
    }
}
