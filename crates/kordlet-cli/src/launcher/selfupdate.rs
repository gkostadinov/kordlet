//! The launcher's own update, rarely needed, with its own revert (`ARCHITECTURE.md` 10.3).
//!
//! The launcher is the `kordlet` binary itself (`kordlet run-current`), so a release whose `min_launcher` is newer
//! than the running launcher installs that release's binary as the launcher first:
//!
//! - POSIX: the running file is kept as `<launcher>.previous`, the new one is written beside and `rename`d into place.
//! - Windows: a running executable cannot be overwritten but can be renamed, so the running one is renamed to
//!   `<launcher>.previous` and the new one is copied to the stable path.
//!
//! Either way a marker records the trial. The launcher exits; the service manager starts the new one. Every start
//! counts against the marker; a launcher that reports healthy removes it. If [`MAX_STARTS`] starts pass without a
//! healthy report, the next start puts `<launcher>.previous` back and exits, so the service manager starts the old
//! launcher again. All file operations go through [`Fs`], so both paths are tested on every OS.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Starts a new launcher may take without reporting healthy before it is reverted.
pub const MAX_STARTS: u32 = 3;
/// This launcher's version.
pub const LAUNCHER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The file operations of a self-update.
pub trait Fs {
    fn read(&self, path: &Path) -> io::Result<Vec<u8>>;
    /// Writes a whole file (executable when `exec`) via a temporary file and a rename.
    fn write(&mut self, path: &Path, bytes: &[u8], exec: bool) -> io::Result<()>;
    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()>;
    fn remove(&mut self, path: &Path) -> io::Result<()>;
    fn exists(&self, path: &Path) -> bool;
}

/// The real filesystem.
pub struct RealFs;

impl Fs for RealFs {
    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        std::fs::read(path)
    }

    fn write(&mut self, path: &Path, bytes: &[u8], exec: bool) -> io::Result<()> {
        kordlet_proc::atomic_write(path, bytes, false)?;
        #[cfg(unix)]
        if exec {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
        }
        let _ = exec;
        Ok(())
    }

    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)
    }

    fn remove(&mut self, path: &Path) -> io::Result<()> {
        match std::fs::remove_file(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    }

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }
}

/// Which way the launcher is replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Posix,
    Windows,
}

impl Platform {
    pub fn this() -> Platform {
        if cfg!(windows) {
            Platform::Windows
        } else {
            Platform::Posix
        }
    }
}

/// The trial marker beside the launcher.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trial {
    /// The version installed as the launcher.
    pub version: String,
    /// Starts so far without a healthy report.
    pub starts: u32,
}

fn sibling(launcher: &Path, suffix: &str) -> PathBuf {
    let mut name = launcher.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    launcher.with_file_name(name)
}

/// The kept previous launcher.
pub fn previous(launcher: &Path) -> PathBuf {
    sibling(launcher, ".previous")
}

/// The trial marker.
pub fn marker(launcher: &Path) -> PathBuf {
    sibling(launcher, ".update.json")
}

/// Whether a release with `min_launcher` needs a newer launcher than this one.
pub fn needed(min_launcher: &str) -> bool {
    !super::manifest::version_at_least(LAUNCHER_VERSION, min_launcher)
}

/// Installs `new_binary` as the launcher at `launcher`, keeping the old one as [`previous`]. The caller exits after.
pub fn replace(
    fs: &mut dyn Fs,
    platform: Platform,
    launcher: &Path,
    new_binary: &Path,
    version: &str,
) -> io::Result<()> {
    let bytes = fs.read(new_binary)?;
    let kept = previous(launcher);
    fs.remove(&kept)?;
    match platform {
        Platform::Posix => {
            let old = fs.read(launcher)?;
            fs.write(&kept, &old, true)?;
            let beside = sibling(launcher, ".new");
            fs.write(&beside, &bytes, true)?;
            fs.rename(&beside, launcher)?;
        }
        Platform::Windows => {
            fs.rename(launcher, &kept)?;
            if let Err(e) = fs.write(launcher, &bytes, true) {
                // Put the running one back rather than leave no launcher at the stable path.
                let _ = fs.rename(&kept, launcher);
                return Err(e);
            }
        }
    }
    let trial = Trial {
        version: version.to_string(),
        starts: 0,
    };
    fs.write(
        &marker(launcher),
        &serde_json::to_vec(&trial).unwrap_or_default(),
        false,
    )
}

/// What a starting launcher must do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OnStart {
    /// No trial, or the trial still has starts left.
    Run,
    /// The new launcher failed its trial and the previous one is back: exit so the service manager starts it.
    Reverted { failed: String },
}

/// Counts a start of a launcher on trial, and reverts once it used up its starts.
pub fn on_start(fs: &mut dyn Fs, platform: Platform, launcher: &Path) -> io::Result<OnStart> {
    let path = marker(launcher);
    if !fs.exists(&path) {
        return Ok(OnStart::Run);
    }
    let mut trial: Trial = serde_json::from_slice(&fs.read(&path)?).unwrap_or_default();
    trial.starts += 1;
    if trial.starts <= MAX_STARTS {
        fs.write(&path, &serde_json::to_vec(&trial).unwrap_or_default(), false)?;
        return Ok(OnStart::Run);
    }
    let kept = previous(launcher);
    if fs.exists(&kept) {
        match platform {
            Platform::Posix => fs.rename(&kept, launcher)?,
            Platform::Windows => {
                let failed = sibling(launcher, ".failed");
                fs.remove(&failed)?;
                fs.rename(launcher, &failed)?;
                fs.rename(&kept, launcher)?;
            }
        }
    }
    fs.remove(&path)?;
    Ok(OnStart::Reverted { failed: trial.version })
}

/// The launcher reports healthy: the trial is over and the previous launcher is no longer needed.
pub fn healthy(fs: &mut dyn Fs, launcher: &Path) -> io::Result<()> {
    if fs.exists(&marker(launcher)) {
        fs.remove(&marker(launcher))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    /// A filesystem in memory that refuses to overwrite a running executable, as Windows does.
    #[derive(Default)]
    struct MemFs {
        files: BTreeMap<PathBuf, Vec<u8>>,
        running: Option<PathBuf>,
    }

    impl Fs for MemFs {
        fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
            self.files
                .get(path)
                .cloned()
                .ok_or_else(|| io::ErrorKind::NotFound.into())
        }
        fn write(&mut self, path: &Path, bytes: &[u8], _exec: bool) -> io::Result<()> {
            if self.running.as_deref() == Some(path) && self.files.contains_key(path) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            self.files.insert(path.to_path_buf(), bytes.to_vec());
            Ok(())
        }
        fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
            let bytes = self.files.remove(from).ok_or(io::ErrorKind::NotFound)?;
            if self.running.as_deref() == Some(from) {
                // The running image follows its file.
                self.running = Some(to.to_path_buf());
            }
            self.files.insert(to.to_path_buf(), bytes);
            Ok(())
        }
        fn remove(&mut self, path: &Path) -> io::Result<()> {
            self.files.remove(path);
            Ok(())
        }
        fn exists(&self, path: &Path) -> bool {
            self.files.contains_key(path)
        }
    }

    fn setup(platform: Platform) -> (MemFs, PathBuf, PathBuf) {
        let launcher = PathBuf::from("/install/kordlet");
        let new = PathBuf::from("/install/versions/2.1.0/kordlet");
        let mut fs = MemFs::default();
        fs.files.insert(launcher.clone(), b"old launcher".to_vec());
        fs.files.insert(new.clone(), b"new launcher".to_vec());
        if platform == Platform::Windows {
            fs.running = Some(launcher.clone());
        }
        (fs, launcher, new)
    }

    #[test]
    fn a_healthy_new_launcher_stays_on_both_platforms() {
        for platform in [Platform::Posix, Platform::Windows] {
            let (mut fs, launcher, new) = setup(platform);
            replace(&mut fs, platform, &launcher, &new, "2.1.0").unwrap();
            assert_eq!(fs.read(&launcher).unwrap(), b"new launcher");
            assert_eq!(fs.read(&previous(&launcher)).unwrap(), b"old launcher");
            assert_eq!(on_start(&mut fs, platform, &launcher).unwrap(), OnStart::Run);
            healthy(&mut fs, &launcher).unwrap();
            assert!(!fs.exists(&marker(&launcher)));
            assert_eq!(on_start(&mut fs, platform, &launcher).unwrap(), OnStart::Run);
            assert_eq!(fs.read(&launcher).unwrap(), b"new launcher");
        }
    }

    #[test]
    fn a_new_launcher_that_never_reports_healthy_is_reverted_on_both_platforms() {
        for platform in [Platform::Posix, Platform::Windows] {
            let (mut fs, launcher, new) = setup(platform);
            replace(&mut fs, platform, &launcher, &new, "2.1.0").unwrap();
            for _ in 0..MAX_STARTS {
                assert_eq!(on_start(&mut fs, platform, &launcher).unwrap(), OnStart::Run);
            }
            assert_eq!(
                on_start(&mut fs, platform, &launcher).unwrap(),
                OnStart::Reverted { failed: "2.1.0".into() }
            );
            assert_eq!(fs.read(&launcher).unwrap(), b"old launcher", "{platform:?}");
            assert!(!fs.exists(&marker(&launcher)));
        }
    }

    #[test]
    fn on_windows_the_running_file_is_renamed_never_overwritten() {
        let (mut fs, launcher, new) = setup(Platform::Windows);
        // Writing over the running launcher fails, as on Windows; the POSIX path would fail at its last rename.
        assert!(fs.write(&launcher, b"x", true).is_err());
        replace(&mut fs, Platform::Windows, &launcher, &new, "2.1.0").unwrap();
        assert_eq!(fs.running.as_deref(), Some(previous(&launcher).as_path()));
        assert_eq!(fs.read(&launcher).unwrap(), b"new launcher");
    }

    #[test]
    fn a_newer_min_launcher_needs_an_update() {
        assert!(needed("999.0.0"));
        assert!(!needed("0.0.1"));
    }
}
