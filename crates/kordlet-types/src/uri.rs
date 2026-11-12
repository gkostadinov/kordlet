//! Resource URIs of the form `scheme:kind:id[:more]`.

/// A resource URI. Unknown schemes are accepted as opaque.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ResourceUri(String);
