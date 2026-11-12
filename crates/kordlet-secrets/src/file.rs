//! One private file per slot (`ARCHITECTURE.md` 10.2): the store on Linux and on the headless controller.
//!
//! A slot `acme/demo/token` lives at `<root>/acme/demo/token.secret`. Directories are 0700 and files 0600 (a
//! protected DACL on Windows). A read refuses a symlink, a file under a symlink, anything that is not a regular file
//! and, on POSIX, a file that group or other users may use. The value is one line of 20 to 8,192 characters, as v1's
//! `config.read_secret` requires. [`read_file`] is that v1 function for a path named in configuration.
//!
//! This file is a frozen safety surface (`frozen.d/`).

use std::io::Read;
use std::path::{Path, PathBuf};

use kordlet_net::LiveGrant;
use zeroize::Zeroizing;

use crate::slots::{Secret, SecretError, SecretStore, Slot, checked_value};

/// The file extension of a slot file.
pub const EXTENSION: &str = "secret";

/// The most bytes a read takes from a secret file. A longer file is invalid without being read whole.
const READ_CAP: u64 = 64 * 1024;

/// A directory of slot files.
#[derive(Debug, Clone)]
pub struct FileStore {
    root: PathBuf,
}

impl FileStore {
    /// A store rooted at `root`. Nothing is touched until the first read or write.
    pub fn new(root: impl Into<PathBuf>) -> FileStore {
        FileStore { root: root.into() }
    }

    /// The root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn read_unchecked(&self, slot: &Slot) -> Result<Secret, SecretError> {
        let path = slot.path_in(&self.root, EXTENSION);
        refuse_symlinked_ancestors(&self.root, &path)?;
        read_file_unchecked(&path)
    }

    pub(crate) fn write_unchecked(&self, slot: &Slot, value: &Secret) -> Result<(), SecretError> {
        let checked = checked_value(value.expose())?;
        if checked.len() != value.len() {
            return Err(SecretError::InvalidValue);
        }
        let path = slot.path_in(&self.root, EXTENSION);
        kordlet_proc::private_dir(&self.root)?;
        refuse_symlinked_ancestors(&self.root, &path)?;
        if let Some(parent) = path.parent() {
            kordlet_proc::private_dir(parent)?;
        }
        refuse_symlinked_ancestors(&self.root, &path)?;
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if !meta.file_type().is_file() => return Err(SecretError::NotRegularFile),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let mut line = Zeroizing::new(Vec::with_capacity(value.len() + 1));
        line.extend_from_slice(value.expose());
        line.push(b'\n');
        kordlet_proc::atomic_write(&path, &line, true)?;
        Ok(())
    }
}

impl SecretStore for FileStore {
    fn read(&self, _g: &LiveGrant, slot: &Slot) -> Result<Secret, SecretError> {
        self.read_unchecked(slot)
    }

    fn write(&self, _g: &LiveGrant, slot: &Slot, value: &Secret) -> Result<(), SecretError> {
        self.write_unchecked(slot, value)
    }
}

/// Reads a secret file named in configuration (v1 `config.read_secret`): a private regular file, not a symlink,
/// holding one line of 20 to 8,192 characters.
pub fn read_file(_g: &LiveGrant, path: &Path) -> Result<Secret, SecretError> {
    read_file_unchecked(path)
}

fn refuse_symlinked_ancestors(root: &Path, path: &Path) -> Result<(), SecretError> {
    match kordlet_proc::fs::symlink_ancestor(root, path) {
        Ok(None) => Ok(()),
        Ok(Some(_)) => Err(SecretError::NotRegularFile),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => Err(SecretError::InvalidSlot),
        Err(e) => Err(e.into()),
    }
}

pub(crate) fn read_file_unchecked(path: &Path) -> Result<Secret, SecretError> {
    let before = std::fs::symlink_metadata(path)?;
    if !before.file_type().is_file() {
        return Err(SecretError::NotRegularFile);
    }
    check_private(&before)?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|e| {
        if is_symlink_refusal(&e) {
            SecretError::NotRegularFile
        } else {
            e.into()
        }
    })?;
    let after = file.metadata()?;
    if !after.file_type().is_file() || !same_file(&before, &after) {
        return Err(SecretError::NotRegularFile);
    }
    check_private(&after)?;
    let mut raw = Zeroizing::new(Vec::new());
    file.take(READ_CAP + 1).read_to_end(&mut raw)?;
    if raw.len() as u64 > READ_CAP {
        return Err(SecretError::InvalidValue);
    }
    let value = checked_value(&raw)?;
    Ok(Secret::from_string(value.to_string()))
}

#[cfg(unix)]
fn is_symlink_refusal(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(libc::ELOOP)
}

#[cfg(not(unix))]
fn is_symlink_refusal(_e: &std::io::Error) -> bool {
    false
}

#[cfg(unix)]
fn check_private(meta: &std::fs::Metadata) -> Result<(), SecretError> {
    use std::os::unix::fs::PermissionsExt;
    if meta.permissions().mode() & 0o077 != 0 {
        return Err(SecretError::NotPrivate);
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_private(_meta: &std::fs::Metadata) -> Result<(), SecretError> {
    // As in v1, the mode is not checked on Windows; files written here carry a protected DACL.
    Ok(())
}

#[cfg(unix)]
fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.dev() == b.dev() && a.ino() == b.ino()
}

#[cfg(not(unix))]
fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    a.len() == b.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALUE: &str = "a-test-value-of-sufficient-length";

    fn store() -> (tempfile::TempDir, FileStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = FileStore::new(dir.path().join("secrets"));
        (dir, store)
    }

    fn slot(name: &str) -> Slot {
        name.parse().unwrap()
    }

    #[test]
    fn a_written_secret_reads_back() {
        let (_dir, store) = store();
        store
            .write_unchecked(&slot("demo/token"), &Secret::from_string(VALUE.to_string()))
            .unwrap();
        let secret = store.read_unchecked(&slot("demo/token")).unwrap();
        assert_eq!(secret.expose_str(), Some(VALUE));
        assert_eq!(
            store.read_unchecked(&slot("demo/other")).err(),
            Some(SecretError::NotFound)
        );
    }

    #[test]
    fn invalid_values_are_not_written() {
        let (_dir, store) = store();
        for bad in [
            "short",
            " padded-value-that-is-long-enough ",
            "two-lines-of-text\nthat-are-long-enough",
        ] {
            assert_eq!(
                store.write_unchecked(&slot("demo/token"), &Secret::from_string(bad.to_string())),
                Err(SecretError::InvalidValue)
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn files_are_0600_in_0700_directories() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, store) = store();
        store
            .write_unchecked(&slot("acme/demo/token"), &Secret::from_string(VALUE.to_string()))
            .unwrap();
        let file = store.root().join("acme/demo/token.secret");
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        for dir in [
            store.root().to_path_buf(),
            store.root().join("acme"),
            store.root().join("acme/demo"),
        ] {
            assert_eq!(
                std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
                0o700,
                "{dir:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_wrong_mode_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, store) = store();
        store
            .write_unchecked(&slot("demo/token"), &Secret::from_string(VALUE.to_string()))
            .unwrap();
        let file = store.root().join("demo/token.secret");
        for mode in [0o640, 0o604, 0o660, 0o644] {
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(
                store.read_unchecked(&slot("demo/token")).err(),
                Some(SecretError::NotPrivate),
                "{mode:o}"
            );
        }
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o400)).unwrap();
        assert!(store.read_unchecked(&slot("demo/token")).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_file_is_refused() {
        let (dir, store) = store();
        let real = dir.path().join("real");
        kordlet_proc::atomic_write(&real, VALUE.as_bytes(), true).unwrap();
        kordlet_proc::private_dir(&store.root().join("demo")).unwrap();
        std::os::unix::fs::symlink(&real, store.root().join("demo/token.secret")).unwrap();
        assert_eq!(
            store.read_unchecked(&slot("demo/token")).err(),
            Some(SecretError::NotRegularFile)
        );
        assert_eq!(
            read_file_unchecked(&store.root().join("demo/token.secret")).err(),
            Some(SecretError::NotRegularFile)
        );
        assert_eq!(
            store.write_unchecked(&slot("demo/token"), &Secret::from_string(VALUE.to_string())),
            Err(SecretError::NotRegularFile)
        );
        assert_eq!(
            std::fs::read(&real).unwrap(),
            VALUE.as_bytes(),
            "the link target is untouched"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_directory_is_refused() {
        let (dir, store) = store();
        let elsewhere = dir.path().join("elsewhere");
        kordlet_proc::private_dir(&elsewhere).unwrap();
        kordlet_proc::atomic_write(&elsewhere.join("token.secret"), VALUE.as_bytes(), true).unwrap();
        kordlet_proc::private_dir(store.root()).unwrap();
        std::os::unix::fs::symlink(&elsewhere, store.root().join("demo")).unwrap();
        assert_eq!(
            store.read_unchecked(&slot("demo/token")).err(),
            Some(SecretError::NotRegularFile)
        );
        assert_eq!(
            store.write_unchecked(&slot("demo/token"), &Secret::from_string(VALUE.to_string())),
            Err(SecretError::NotRegularFile)
        );
    }

    #[test]
    fn a_directory_is_not_a_secret() {
        let (_dir, store) = store();
        std::fs::create_dir_all(store.root().join("demo/token.secret")).unwrap();
        assert_eq!(
            store.read_unchecked(&slot("demo/token")).err(),
            Some(SecretError::NotRegularFile)
        );
    }

    #[test]
    fn v1_secret_files_are_read_with_v1_rules() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        kordlet_proc::atomic_write(&path, format!("  {VALUE}\n\n").as_bytes(), true).unwrap();
        assert_eq!(read_file_unchecked(&path).unwrap().expose_str(), Some(VALUE));
        kordlet_proc::atomic_write(&path, b"too short\n", true).unwrap();
        assert_eq!(read_file_unchecked(&path).err(), Some(SecretError::InvalidValue));
        kordlet_proc::atomic_write(&path, &vec![b'a'; 70_000], true).unwrap();
        assert_eq!(read_file_unchecked(&path).err(), Some(SecretError::InvalidValue));
        assert_eq!(
            read_file_unchecked(&dir.path().join("missing")).err(),
            Some(SecretError::NotFound)
        );
    }

    #[test]
    fn overwriting_replaces_the_value() {
        let (_dir, store) = store();
        let second = "a-second-value-of-sufficient-length";
        store
            .write_unchecked(&slot("demo/token"), &Secret::from_string(VALUE.to_string()))
            .unwrap();
        store
            .write_unchecked(&slot("demo/token"), &Secret::from_string(second.to_string()))
            .unwrap();
        assert_eq!(
            store.read_unchecked(&slot("demo/token")).unwrap().expose_str(),
            Some(second)
        );
    }
}
