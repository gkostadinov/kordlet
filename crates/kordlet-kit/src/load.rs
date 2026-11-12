//! Loading kits.

use crate::format::Kit;

#[allow(unused)]
impl Kit {
    /// The built-in L0 kit embedded in the binary.
    pub fn load_embedded() -> Kit {
        todo!()
    }

    /// The bytes of one kit file.
    pub fn file(&self, path: &str) -> Option<&[u8]> {
        todo!()
    }
}
