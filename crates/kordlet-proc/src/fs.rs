//! Atomic writes, private directories, filesystem kind and cloning copies.

use std::path::Path;

/// The kind of filesystem a path is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsKind {
    Local,
    Network,
    Fuse,
}

/// How `clone_or_copy` copied a tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyKind {
    Cloned,
    Copied,
}

/// Writes a file through a temporary file, fsync and rename.
#[allow(unused)]
pub fn atomic_write(path: &Path, bytes: &[u8], private: bool) -> std::io::Result<()> {
    todo!()
}

/// Creates a directory that only the current user can use.
#[allow(unused)]
pub fn private_dir(path: &Path) -> std::io::Result<()> {
    todo!()
}

/// The kind of filesystem that holds a path (`statfs`).
#[allow(unused)]
pub fn fs_kind(path: &Path) -> std::io::Result<FsKind> {
    todo!()
}

/// Copies with `clonefile` or `FICLONE` where possible, otherwise a plain copy.
#[allow(unused)]
pub fn clone_or_copy(src: &Path, dst: &Path) -> std::io::Result<CopyKind> {
    todo!()
}
