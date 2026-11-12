//! DPAPI-protected files: the secret store on Windows (`ARCHITECTURE.md` 10.2).
//!
//! A slot `acme/demo/token` lives at `<root>\acme\demo\token.dpapi`, encrypted with `CryptProtectData` for the
//! current user and bound to the slot name through the optional entropy, so a blob copied to another slot does not
//! decrypt. Files and directories carry a protected DACL. Off Windows the store exists so callers compile, and every
//! operation answers [`SecretError::Unavailable`].
//!
//! This file is a frozen safety surface (`frozen.d/`).

use std::path::{Path, PathBuf};

use kordlet_net::LiveGrant;

use crate::slots::{Secret, SecretError, SecretStore, Slot};

/// The file extension of a protected slot file.
pub const EXTENSION: &str = "dpapi";

/// The domain string mixed into the DPAPI entropy.
pub const ENTROPY_DOMAIN: &str = "kordlet/dpapi/v1";

/// A directory of DPAPI-protected slot files.
#[derive(Debug, Clone)]
pub struct DpapiStore {
    root: PathBuf,
}

/// The optional entropy for a slot: `ENTROPY_DOMAIN || 0x00 || slot`.
pub fn slot_entropy(slot: &Slot) -> Vec<u8> {
    let mut out = Vec::with_capacity(ENTROPY_DOMAIN.len() + 1 + slot.as_str().len());
    out.extend_from_slice(ENTROPY_DOMAIN.as_bytes());
    out.push(0);
    out.extend_from_slice(slot.as_str().as_bytes());
    out
}

impl DpapiStore {
    /// A store rooted at `root`. Nothing is touched until the first read or write.
    pub fn new(root: impl Into<PathBuf>) -> DpapiStore {
        DpapiStore { root: root.into() }
    }

    /// The root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[cfg(windows)]
    pub(crate) fn read_unchecked(&self, slot: &Slot) -> Result<Secret, SecretError> {
        use std::io::Read;
        let path = slot.path_in(&self.root, EXTENSION);
        if kordlet_proc::fs::symlink_ancestor(&self.root, &path)?.is_some() {
            return Err(SecretError::NotRegularFile);
        }
        let meta = std::fs::symlink_metadata(&path)?;
        if !meta.file_type().is_file() {
            return Err(SecretError::NotRegularFile);
        }
        let mut blob = Vec::new();
        std::fs::File::open(&path)?
            .take(256 * 1024 + 1)
            .read_to_end(&mut blob)?;
        if blob.len() > 256 * 1024 {
            return Err(SecretError::InvalidValue);
        }
        let plain = ffi::unprotect(&blob, &slot_entropy(slot)).map_err(|_| SecretError::InvalidValue)?;
        let value = crate::slots::checked_value(&plain)?;
        Ok(Secret::from_string(value.to_string()))
    }

    #[cfg(windows)]
    pub(crate) fn write_unchecked(&self, slot: &Slot, value: &Secret) -> Result<(), SecretError> {
        let checked = crate::slots::checked_value(value.expose())?;
        if checked.len() != value.len() {
            return Err(SecretError::InvalidValue);
        }
        let path = slot.path_in(&self.root, EXTENSION);
        kordlet_proc::private_dir(&self.root)?;
        if kordlet_proc::fs::symlink_ancestor(&self.root, &path)?.is_some() {
            return Err(SecretError::NotRegularFile);
        }
        if let Some(parent) = path.parent() {
            kordlet_proc::private_dir(parent)?;
        }
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if !meta.file_type().is_file() => return Err(SecretError::NotRegularFile),
            _ => {}
        }
        let blob = ffi::protect(value.expose(), &slot_entropy(slot))?;
        kordlet_proc::atomic_write(&path, &blob, true)?;
        Ok(())
    }

    #[cfg(not(windows))]
    pub(crate) fn read_unchecked(&self, _slot: &Slot) -> Result<Secret, SecretError> {
        Err(SecretError::Unavailable("DPAPI exists only on Windows"))
    }

    #[cfg(not(windows))]
    pub(crate) fn write_unchecked(&self, _slot: &Slot, _value: &Secret) -> Result<(), SecretError> {
        Err(SecretError::Unavailable("DPAPI exists only on Windows"))
    }
}

impl SecretStore for DpapiStore {
    fn read(&self, _g: &LiveGrant, slot: &Slot) -> Result<Secret, SecretError> {
        self.read_unchecked(slot)
    }

    fn write(&self, _g: &LiveGrant, slot: &Slot, value: &Secret) -> Result<(), SecretError> {
        self.write_unchecked(slot, value)
    }
}

#[cfg(windows)]
mod ffi {
    use std::io;
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };
    use zeroize::Zeroizing;

    fn blob(bytes: &[u8]) -> io::Result<CRYPT_INTEGER_BLOB> {
        let len = u32::try_from(bytes.len()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // DPAPI only reads an input blob; the API type is not const-correct.
        Ok(CRYPT_INTEGER_BLOB {
            cbData: len,
            pbData: bytes.as_ptr().cast_mut(),
        })
    }

    /// Takes the output blob, zeroes and frees it.
    fn take(out: CRYPT_INTEGER_BLOB) -> Zeroizing<Vec<u8>> {
        if out.pbData.is_null() {
            return Zeroizing::new(Vec::new());
        }
        // SAFETY: on success DPAPI returns `cbData` initialised bytes at `pbData`, allocated with LocalAlloc and
        // owned by the caller until LocalFree.
        let bytes = Zeroizing::new(unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) }.to_vec());
        // SAFETY: the buffer is ours, `cbData` bytes long, and freed exactly once right after zeroing.
        unsafe {
            std::ptr::write_bytes(out.pbData, 0, out.cbData as usize);
            LocalFree(out.pbData.cast());
        }
        bytes
    }

    pub(super) fn protect(plain: &[u8], entropy: &[u8]) -> io::Result<Vec<u8>> {
        let input = blob(plain)?;
        let extra = blob(entropy)?;
        let mut out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: null_mut(),
        };
        // SAFETY: every pointer is valid for the call; the description, reserved and prompt arguments may be null.
        let ok = unsafe {
            CryptProtectData(
                &input,
                null(),
                &extra,
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(take(out).to_vec())
    }

    pub(super) fn unprotect(sealed: &[u8], entropy: &[u8]) -> io::Result<Zeroizing<Vec<u8>>> {
        let input = blob(sealed)?;
        let extra = blob(entropy)?;
        let mut out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: null_mut(),
        };
        // SAFETY: every pointer is valid for the call; no description is requested, so none is allocated.
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                null_mut(),
                &extra,
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(take(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALUE: &str = "a-test-value-of-sufficient-length";

    #[test]
    fn the_entropy_binds_the_slot() {
        let a: Slot = "demo/a".parse().unwrap();
        let b: Slot = "demo/b".parse().unwrap();
        assert_ne!(slot_entropy(&a), slot_entropy(&b));
        assert!(slot_entropy(&a).starts_with(b"kordlet/dpapi/v1\0"));
    }

    #[cfg(not(windows))]
    #[test]
    fn off_windows_the_store_is_unavailable() {
        let store = DpapiStore::new("/nonexistent");
        let slot: Slot = "demo/token".parse().unwrap();
        assert!(matches!(store.read_unchecked(&slot), Err(SecretError::Unavailable(_))));
        assert!(matches!(
            store.write_unchecked(&slot, &Secret::from_string(VALUE.to_string())),
            Err(SecretError::Unavailable(_))
        ));
    }

    #[cfg(windows)]
    #[test]
    fn a_protected_secret_reads_back_and_is_not_plain_text() {
        let dir = tempfile::tempdir().unwrap();
        let store = DpapiStore::new(dir.path().join("secrets"));
        let slot: Slot = "demo/token".parse().unwrap();
        store
            .write_unchecked(&slot, &Secret::from_string(VALUE.to_string()))
            .unwrap();
        assert_eq!(store.read_unchecked(&slot).unwrap().expose_str(), Some(VALUE));
        let blob = std::fs::read(slot.path_in(store.root(), EXTENSION)).unwrap();
        assert!(!blob.windows(VALUE.len()).any(|w| w == VALUE.as_bytes()));
    }

    #[cfg(windows)]
    #[test]
    fn a_blob_moved_to_another_slot_does_not_decrypt() {
        let dir = tempfile::tempdir().unwrap();
        let store = DpapiStore::new(dir.path().join("secrets"));
        let a: Slot = "demo/a".parse().unwrap();
        let b: Slot = "demo/b".parse().unwrap();
        store
            .write_unchecked(&a, &Secret::from_string(VALUE.to_string()))
            .unwrap();
        std::fs::copy(a.path_in(store.root(), EXTENSION), b.path_in(store.root(), EXTENSION)).unwrap();
        assert_eq!(store.read_unchecked(&b).err(), Some(SecretError::InvalidValue));
    }
}
