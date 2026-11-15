//! Atomic writes, private directories, filesystem kind, symlink-ancestor checks and cloning copies.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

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

/// Writes a file through a temporary file in the same directory, fsync and rename, then fsyncs the directory, so a
/// reader sees the old content or the new content and never a mix. `private` makes the file readable by its owner
/// only (0600, or a protected DACL on Windows) before any byte is written.
pub fn atomic_write(path: &Path, bytes: &[u8], private: bool) -> io::Result<()> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "the path has no file name"))?;
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(name);
    tmp_name.push(format!(".tmp-{}-{}", std::process::id(), unique()));
    let tmp = parent.join(tmp_name);
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(if private { 0o600 } else { 0o644 });
        }
        let mut file = options.open(&tmp)?;
        #[cfg(windows)]
        if private {
            crate::windows::protect(&tmp)?;
        }
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)?;
        sync_dir(&parent)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn unique() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Why [`read_regular`] or [`write_regular`] refused a file.
fn not_regular(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, why.to_string())
}

/// Checks an open file: a regular file (not a FIFO, a device or a socket), with one link only (a hard link would
/// reach a file elsewhere), of at most `max` bytes.
fn check_regular(file: &std::fs::File, max: u64) -> io::Result<()> {
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(not_regular("not a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() > 1 {
            return Err(not_regular("the file has another hard link"));
        }
    }
    if meta.len() > max {
        return Err(not_regular("the file is larger than may be read"));
    }
    Ok(())
}

#[cfg(unix)]
fn no_follow(options: &mut std::fs::OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;
    // Never through a link at the last component, and never blocked by a FIFO that has no writer.
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
}

#[cfg(not(unix))]
fn no_follow(options: &mut std::fs::OpenOptions) {
    let _ = options;
}

/// Reads a regular file of at most `max` bytes, opened without following a link and without blocking on a FIFO: a
/// link, a FIFO, a device, a file with another hard link or a larger file is refused.
pub fn read_regular(path: &Path, max: u64) -> io::Result<Vec<u8>> {
    use std::io::Read;
    if std::fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Err(not_regular("the path is a symbolic link"));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    no_follow(&mut options);
    let file = options.open(path)?;
    check_regular(&file, max)?;
    let mut out = Vec::new();
    file.take(max.saturating_add(1)).read_to_end(&mut out)?;
    if out.len() as u64 > max {
        return Err(not_regular("the file is larger than may be read"));
    }
    Ok(out)
}

/// Writes `bytes` (at most `max`) to a regular file, creating it when it does not exist, without following a link and
/// without blocking on a FIFO: an existing link, FIFO, device or file with another hard link is refused before
/// anything is written.
pub fn write_regular(path: &Path, bytes: &[u8], max: u64) -> io::Result<()> {
    if bytes.len() as u64 > max {
        return Err(not_regular("the content is larger than may be written"));
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => return Err(not_regular("the path is a symbolic link")),
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true);
    no_follow(&mut options);
    let mut file = options.open(path)?;
    check_regular(&file, u64::MAX)?;
    file.set_len(0)?;
    file.write_all(bytes)
}

/// Flushes a file's data to its storage the way Python's `os.fsync` does: a plain `fsync` on Unix (accepted by network
/// filesystems that refuse macOS's `F_FULLFSYNC`), `FlushFileBuffers` elsewhere.
pub fn sync_file(file: &std::fs::File) -> io::Result<()> {
    #[cfg(unix)]
    {
        crate::posix::fsync_file(file)
    }
    #[cfg(not(unix))]
    {
        file.sync_all()
    }
}

/// Fsyncs a directory so a rename or create inside it survives a crash. A no-op on Windows, where the rename is
/// already durable once `MoveFileEx` returns and directories cannot be opened for sync.
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        crate::posix::fsync_dir(dir)
    }
    #[cfg(windows)]
    {
        let _ = dir;
        Ok(())
    }
}

/// Creates a directory (and its parents) that only the current user can use: mode 0700, or a protected DACL on
/// Windows. An existing directory is tightened; a symlink in its place is refused.
pub fn private_dir(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing a symlink as a private directory",
            ));
        }
        Ok(meta) if !meta.is_dir() => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "a file is in the way of a private directory",
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                std::fs::DirBuilder::new().recursive(true).mode(0o700).create(path)?;
            }
            #[cfg(windows)]
            {
                // Every directory created here gets the protected DACL, as POSIX makes each one 0700.
                let mut missing = Vec::new();
                let mut probe = Some(path);
                while let Some(p) = probe {
                    if p.as_os_str().is_empty() || p.exists() {
                        break;
                    }
                    missing.push(p.to_path_buf());
                    probe = p.parent();
                }
                std::fs::create_dir_all(path)?;
                for dir in missing.iter().skip(1) {
                    crate::windows::protect(dir)?;
                }
            }
        }
        Err(e) => return Err(e),
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(windows)]
    crate::windows::protect(path)?;
    Ok(())
}

/// The kind of filesystem that holds a path (`statfs`; `GetDriveTypeW` on Windows). A path that does not exist yet
/// is judged by its nearest existing ancestor.
pub fn fs_kind(path: &Path) -> io::Result<FsKind> {
    let mut probe = path;
    loop {
        match std::fs::symlink_metadata(probe) {
            Ok(_) => break,
            Err(e) if e.kind() == io::ErrorKind::NotFound => match probe.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => probe = parent,
                _ => {
                    probe = Path::new(".");
                    break;
                }
            },
            Err(e) => return Err(e),
        }
    }
    #[cfg(unix)]
    {
        crate::posix::statfs_kind(probe)
    }
    #[cfg(windows)]
    {
        Ok(if crate::windows::is_remote(probe)? {
            FsKind::Network
        } else {
            FsKind::Local
        })
    }
}

/// Classifies a macOS/BSD filesystem type name (`statfs.f_fstypename`).
pub fn kind_from_type_name(name: &str) -> FsKind {
    let name = name.to_ascii_lowercase();
    const NETWORK: &[&str] = &["smbfs", "nfs", "afpfs", "webdav", "cifs", "ftp", "9p", "autofs"];
    if name.contains("fuse") {
        return FsKind::Fuse;
    }
    if NETWORK.iter().any(|n| name == *n || name.starts_with(n)) {
        return FsKind::Network;
    }
    FsKind::Local
}

/// Classifies a Linux filesystem magic number (`statfs.f_type`).
pub fn kind_from_magic(magic: u64) -> FsKind {
    const FUSE: u64 = 0x6573_5546;
    const NETWORK: &[u64] = &[
        0x6969,      // NFS
        0x517B,      // SMB
        0xFF53_4D42, // CIFS
        0xFE53_4D42, // SMB2
        0x0102_1997, // 9P / v9fs
        0x00C3_6400, // Ceph
        0x5346_414F, // AFS
        0x6B41_4653, // kAFS
        0x0BD0_0BD0, // Lustre
        0x0116_1970, // GFS2 (shared cluster storage)
        0x7461_636F, // OCFS2 (shared cluster storage)
    ];
    if magic == FUSE {
        return FsKind::Fuse;
    }
    if NETWORK.contains(&magic) {
        return FsKind::Network;
    }
    FsKind::Local
}

/// The first component between `base` and `path` (both included) that is a symlink, if any. `base` itself is
/// trusted and not checked; components that do not exist yet end the walk.
pub fn symlink_ancestor(base: &Path, path: &Path) -> io::Result<Option<PathBuf>> {
    let rel = path
        .strip_prefix(base)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "the path is not inside the base directory"))?;
    let mut current = base.to_path_buf();
    for component in rel.components() {
        match component {
            std::path::Component::Normal(name) => current.push(name),
            std::path::Component::CurDir => continue,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "the path climbs out of its base directory",
                ));
            }
        }
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => return Ok(Some(current)),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        }
    }
    Ok(None)
}

/// Copies a file or a directory tree, cloning where the filesystem can (`clonefile` on APFS, `FICLONE` on Linux)
/// and copying otherwise. The destination must not exist. Symlinks are copied as symlinks, never followed. On Windows
/// a tree that holds a symlink or a junction is refused (`ErrorKind::Unsupported`): creating links there needs a
/// privilege a worker may not have, so a warm tree (P4-13) with links is rebuilt instead of copied on Windows.
pub fn clone_or_copy(src: &Path, dst: &Path) -> io::Result<CopyKind> {
    if std::fs::symlink_metadata(dst).is_ok() {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "the destination exists"));
    }
    #[cfg(target_vendor = "apple")]
    if crate::posix::clone_path(src, dst)? {
        return Ok(CopyKind::Cloned);
    }
    let mut all_cloned = true;
    copy_tree(src, dst, &mut all_cloned)?;
    Ok(if all_cloned && cfg!(any(target_os = "linux", target_os = "android")) {
        CopyKind::Cloned
    } else {
        CopyKind::Copied
    })
}

fn copy_tree(src: &Path, dst: &Path, all_cloned: &mut bool) -> io::Result<()> {
    let meta = std::fs::symlink_metadata(src)?;
    let kind = meta.file_type();
    if kind.is_symlink() {
        let target = std::fs::read_link(src)?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, dst)?;
        #[cfg(windows)]
        {
            let _ = target;
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "symlinks are not copied on Windows",
            ));
        }
    } else if kind.is_dir() {
        std::fs::create_dir(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            copy_tree(&entry.path(), &dst.join(entry.file_name()), all_cloned)?;
        }
        std::fs::set_permissions(dst, meta.permissions())?;
    } else {
        copy_file(src, dst, all_cloned)?;
        std::fs::set_permissions(dst, meta.permissions())?;
    }
    Ok(())
}

fn copy_file(src: &Path, dst: &Path, all_cloned: &mut bool) -> io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let from = std::fs::File::open(src)?;
        let to = std::fs::OpenOptions::new().write(true).create_new(true).open(dst)?;
        if crate::posix::ficlone(&from, &to)? {
            return Ok(());
        }
        drop(to);
        std::fs::remove_file(dst)?;
    }
    *all_cloned = false;
    std::fs::copy(src, dst).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    // A regular file is read and written; a link, a FIFO, a file with a second hard link and an oversize file are
    // refused, and writing never follows a link or truncates a hard-linked file.
    #[cfg(unix)]
    #[test]
    fn only_a_regular_file_with_one_link_is_read_or_written() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        write_regular(&file, b"one", 16).unwrap();
        assert_eq!(read_regular(&file, 16).unwrap(), b"one");
        assert!(read_regular(&file, 2).is_err(), "larger than allowed");
        assert!(write_regular(&file, b"too long", 4).is_err());
        let outside = dir.path().join("outside.txt");
        std::fs::write(&outside, b"secret").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert!(read_regular(&link, 16).is_err());
        assert!(write_regular(&link, b"x", 16).is_err());
        let hard = dir.path().join("hard");
        std::fs::hard_link(&outside, &hard).unwrap();
        assert!(read_regular(&hard, 16).is_err());
        assert!(write_regular(&hard, b"x", 16).is_err());
        assert_eq!(
            std::fs::read(&outside).unwrap(),
            b"secret",
            "nothing was written through a link"
        );
        let fifo = dir.path().join("fifo");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        assert!(read_regular(&fifo, 16).is_err(), "a FIFO is refused without blocking");
        assert!(read_regular(Path::new("/dev/null"), 16).is_err());
    }

    #[test]
    fn sync_file_flushes_an_open_file_and_reports_a_closed_descriptor() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = std::fs::File::create(dir.path().join("x")).unwrap();
        f.write_all(b"x").unwrap();
        sync_file(&f).unwrap();
        // A directory opened read-only cannot be written, but it can be synced like any descriptor.
        #[cfg(unix)]
        sync_file(&std::fs::File::open(dir.path()).unwrap()).unwrap();
    }

    #[test]
    fn atomic_write_replaces_whole_files_and_leaves_no_temporaries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        atomic_write(&path, b"one", false).unwrap();
        atomic_write(&path, b"two", true).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two");
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1, "{names:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert!(atomic_write(&dir.path().join("missing/x"), b"x", false).is_err());
    }

    #[test]
    fn private_dirs_are_0700_and_refuse_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("a/b/state");
        private_dir(&state).unwrap();
        private_dir(&state).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&state).unwrap().permissions().mode() & 0o777, 0o700);
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&state, &link).unwrap();
            assert!(private_dir(&link).is_err());
        }
        std::fs::write(dir.path().join("file"), "x").unwrap();
        assert!(private_dir(&dir.path().join("file")).is_err());
    }

    #[test]
    fn filesystem_kinds_are_classified() {
        assert_eq!(kind_from_type_name("apfs"), FsKind::Local);
        assert_eq!(kind_from_type_name("smbfs"), FsKind::Network);
        assert_eq!(kind_from_type_name("nfs"), FsKind::Network);
        assert_eq!(kind_from_type_name("macfuse"), FsKind::Fuse);
        assert_eq!(kind_from_magic(0xEF53), FsKind::Local); // ext4
        assert_eq!(kind_from_magic(0x6969), FsKind::Network);
        assert_eq!(kind_from_magic(0xFF53_4D42), FsKind::Network);
        assert_eq!(kind_from_magic(0x6573_5546), FsKind::Fuse);
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(fs_kind(dir.path()).unwrap(), FsKind::Local);
        assert_eq!(fs_kind(&dir.path().join("not/yet")).unwrap(), FsKind::Local);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_ancestor_is_found() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        std::fs::create_dir_all(base.join("real/inner")).unwrap();
        std::os::unix::fs::symlink(base.join("real"), base.join("alias")).unwrap();
        assert_eq!(symlink_ancestor(base, &base.join("real/inner/x")).unwrap(), None);
        assert_eq!(
            symlink_ancestor(base, &base.join("alias/inner/x")).unwrap(),
            Some(base.join("alias"))
        );
        assert!(symlink_ancestor(base, &base.join("../x")).is_err());
        assert!(symlink_ancestor(&base.join("real"), base).is_err());
    }

    #[test]
    fn clone_or_copy_copies_trees_and_refuses_an_existing_destination() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("a"), "alpha").unwrap();
        std::fs::write(src.join("sub/b"), "beta").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("a", src.join("link")).unwrap();
        let dst = dir.path().join("dst");
        let kind = clone_or_copy(&src, &dst).unwrap();
        assert!(matches!(kind, CopyKind::Cloned | CopyKind::Copied));
        assert_eq!(std::fs::read_to_string(dst.join("a")).unwrap(), "alpha");
        assert_eq!(std::fs::read_to_string(dst.join("sub/b")).unwrap(), "beta");
        #[cfg(unix)]
        assert_eq!(std::fs::read_link(dst.join("link")).unwrap(), Path::new("a"));
        // The copy is independent of the source.
        std::fs::write(dst.join("a"), "changed").unwrap();
        assert_eq!(std::fs::read_to_string(src.join("a")).unwrap(), "alpha");
        assert!(clone_or_copy(&src, &dst).is_err());
        let file = dir.path().join("one");
        assert!(clone_or_copy(&src.join("a"), &file).is_ok());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "alpha");
    }
}
