//! Sandbox profiles: what a sandboxed session may read, write and reach.
//!
//! A profile is data. It is written to a private file and handed to `kordlet sandbox-exec --profile <file>`, which
//! applies it with the OS mechanism (Seatbelt on macOS, Landlock on Linux) and then runs the command. Windows has no
//! file or network sandbox here: only `bypass` may run there (the child still runs in a Job Object).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// What the session may write. Reads are allowed everywhere except the profile's `deny_paths`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum FsPolicy {
    /// No writes at all, also not in the workspace (plan, review, evidence work).
    ReadOnly { workspace: PathBuf },
    /// Writes in the workspace and the listed cache directories only.
    WorkspaceWrite { workspace: PathBuf, caches: Vec<PathBuf> },
    /// No file restriction.
    Unrestricted,
}

/// What the session may reach on the network. Egress beyond loopback goes through the worker's proxy (P2-12).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetPolicy {
    /// Loopback only. On macOS any loopback address and port; on Linux Landlock filters TCP by port only, so the
    /// profile's `loopback_ports` are the only TCP ports that may be connected to (on any address).
    LoopbackOnly,
    /// No network at all: no socket of any family, so no loopback port and no Unix socket (an SSH agent, a container
    /// engine, another session's proxy). On macOS every network operation is denied, and so is every lookup of the
    /// security, keychain and credential services; on Linux the sandbox refuses the `socket` system call (seccomp). A
    /// candidate replay's tools run so: its model turns are relayed by the worker process, never by a tool.
    None,
    /// No network restriction.
    Unrestricted,
}

/// A complete profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxProfile {
    pub fs: FsPolicy,
    pub net: NetPolicy,
    /// Paths that may be neither read nor written: the secret store, the eval directory, other providers' credential
    /// directories, and whatever the caller adds.
    pub deny_paths: Vec<PathBuf>,
    /// TCP ports a `LoopbackOnly` session may connect to on Linux (the egress proxy, a local service).
    #[serde(default)]
    pub loopback_ports: Vec<u16>,
    /// Under [`NetPolicy::None`] (a replay): the toolchain's directories, the only places besides the system's own
    /// libraries, the workspace and `temp` that are read, and with the workspace and `temp` the only places a program
    /// is started from. On macOS such a profile denies by default.
    #[serde(default)]
    pub toolchain: Vec<PathBuf>,
    /// Under [`NetPolicy::None`]: the session's own temporary directory, writable besides the workspace.
    #[serde(default)]
    pub temp: Option<PathBuf>,
}

/// The toolchain directories a replay reads and runs programs from by default: the system's own binaries and
/// libraries, the developer tools (the one `xcode-select` chose on macOS, read from its link), and Homebrew's and
/// `/usr/local`'s programs and libraries. Under `/usr`, `/usr/local` and `/opt/homebrew` only the binaries, libraries,
/// shared data, headers and installed packages (`bin`, `sbin`, `lib`, `libexec`, `share`, `include`, `Cellar`, and
/// Homebrew's `opt` links into its `Cellar`): never their `var` or `etc`, which hold state and configuration. On
/// Linux the dynamic loader under `lib` can map and run a program it is handed from any readable place, which
/// Landlock's execute right cannot tell apart (`docs/v2/security.md`, Residual risks). A worker
/// adds a project's toolchain directories.
pub fn default_toolchain() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = [
        "/bin",
        "/sbin",
        "/lib",
        "/lib32",
        "/lib64",
        "/Library/Developer/CommandLineTools",
    ]
    .iter()
    .map(PathBuf::from)
    .collect();
    for (root, parts) in [
        (
            "/usr",
            &["bin", "sbin", "lib", "lib32", "lib64", "libexec", "share", "include"][..],
        ),
        ("/usr/local", &["bin", "lib", "share", "include", "Cellar", "opt"][..]),
        (
            "/opt/homebrew",
            &["bin", "lib", "share", "include", "Cellar", "opt"][..],
        ),
    ] {
        out.extend(parts.iter().map(|p| Path::new(root).join(p)));
    }
    if let Ok(dev) = std::fs::read_link("/var/db/xcode_select_link") {
        out.push(dev);
    }
    out
}

/// The `PATH` a replay's commands get: the developer tools' real binaries before `/usr/bin`, whose macOS shims ask
/// `xcodebuild` (which a replay's profile does not let run) where the tools are.
pub fn replay_path(toolchain: &[PathBuf]) -> String {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Ok(dev) = std::fs::read_link("/var/db/xcode_select_link") {
        dirs.push(dev.join("usr/bin"));
        dirs.push(dev.join("Toolchains/XcodeDefault.xctoolchain/usr/bin"));
    }
    dirs.push(PathBuf::from("/Library/Developer/CommandLineTools/usr/bin"));
    for t in toolchain {
        if t.join("bin").is_dir() {
            dirs.push(t.join("bin"));
        }
    }
    for d in [
        "/opt/homebrew/bin",
        "/usr/local/bin",
        "/usr/bin",
        "/bin",
        "/usr/sbin",
        "/sbin",
    ] {
        dirs.push(PathBuf::from(d));
    }
    let mut seen = std::collections::BTreeSet::new();
    dirs.into_iter()
        .filter(|d| d.is_dir() && seen.insert(d.clone()))
        .map(|d| d.display().to_string())
        .collect::<Vec<_>>()
        .join(":")
}

/// Credential directories under the home directory that a sandboxed session never reads: SSH and cloud credentials and
/// every provider CLI's login store. The caller removes its own provider's store with [`SandboxProfile::allow_path`]
/// when the session runs that CLI under the Kordlet layer, which has to read its own login.
pub const HOME_DENIES: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".azure",
    ".config/gcloud",
    ".kube",
    ".docker",
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
    ".config/gh",
    ".claude",
    ".claude.json",
    ".codex",
    ".gemini",
    ".config/kordlet",
    ".local/share/kordlet",
    "Library/Keychains",
    "Library/Application Support/kordlet",
];

fn standard_denies() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    let mut out: Vec<PathBuf> = match home {
        Some(home) => HOME_DENIES.iter().map(|d| Path::new(&home).join(d)).collect(),
        None => Vec::new(),
    };
    if cfg!(target_os = "macos") {
        out.push(PathBuf::from("/Library/Keychains"));
    }
    // The configured secret store and eval directory, when they live elsewhere.
    for var in ["KORDLET_SECRETS_DIR", "KORDLET_EVAL_DIR", "KORDLET_STATE_DIR"] {
        if let Some(dir) = std::env::var_os(var).filter(|d| !d.is_empty()) {
            out.push(PathBuf::from(dir));
        }
    }
    out
}

/// System places a replay never reads: the system's SSH and Kordlet configuration and the superuser's home.
pub const SYSTEM_DENIES: &[&str] = &[
    "/etc/ssh",
    "/etc/kordlet",
    "/var/lib/kordlet",
    "/root",
    "/Library/Application Support/kordlet",
    "/private/var/root",
];

/// What a replay denies beyond the standard denies: [`SYSTEM_DENIES`] and every other user's home directory (each
/// sibling of `$HOME` but the shared folders).
pub fn replay_denies() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = SYSTEM_DENIES.iter().map(PathBuf::from).collect();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
        && let Some(parent) = home.parent()
    {
        for entry in std::fs::read_dir(parent).into_iter().flatten().flatten() {
            let path = entry.path();
            let name = entry.file_name();
            if path != home && name != "Shared" && entry.file_type().is_ok_and(|t| t.is_dir()) {
                out.push(path);
            }
        }
    }
    out
}

impl SandboxProfile {
    /// Reads anywhere but the denied paths, writes nowhere, loopback only.
    pub fn read_only(workspace: impl Into<PathBuf>) -> Self {
        SandboxProfile {
            fs: FsPolicy::ReadOnly {
                workspace: workspace.into(),
            },
            net: NetPolicy::LoopbackOnly,
            deny_paths: standard_denies(),
            loopback_ports: Vec::new(),
            toolchain: Vec::new(),
            temp: None,
        }
    }

    /// Writes in the workspace and the caches only, loopback only.
    pub fn workspace_write(workspace: impl Into<PathBuf>, caches: Vec<PathBuf>) -> Self {
        SandboxProfile {
            fs: FsPolicy::WorkspaceWrite {
                workspace: workspace.into(),
                caches,
            },
            net: NetPolicy::LoopbackOnly,
            deny_paths: standard_denies(),
            loopback_ports: Vec::new(),
            toolchain: Vec::new(),
            temp: None,
        }
    }

    /// The profile of a candidate replay's tools: writes in the workspace only, no network at all ([`NetPolicy::None`]),
    /// and besides the standard denies, the other users' home directories and the system's credential and Kordlet
    /// places ([`replay_denies`]). The caller adds the worker's own places.
    pub fn replay(workspace: impl Into<PathBuf>) -> Self {
        let mut profile = SandboxProfile::workspace_write(workspace, Vec::new());
        profile.net = NetPolicy::None;
        profile.deny_paths.extend(replay_denies());
        profile.toolchain = default_toolchain();
        profile
    }

    /// The session's own temporary directory.
    pub fn with_temp(mut self, temp: impl Into<PathBuf>) -> Self {
        self.temp = Some(temp.into());
        self
    }

    /// No sandbox. Only for an enrollment the owner marked so.
    pub fn bypass() -> Self {
        SandboxProfile {
            fs: FsPolicy::Unrestricted,
            net: NetPolicy::Unrestricted,
            deny_paths: Vec::new(),
            loopback_ports: Vec::new(),
            toolchain: Vec::new(),
            temp: None,
        }
    }

    /// Whether the profile restricts nothing.
    pub fn is_bypass(&self) -> bool {
        self.fs == FsPolicy::Unrestricted && self.net == NetPolicy::Unrestricted && self.deny_paths.is_empty()
    }

    /// Adds a denied path.
    pub fn deny(mut self, path: impl Into<PathBuf>) -> Self {
        self.deny_paths.push(path.into());
        self
    }

    /// Removes a denied path (the session's own provider login store under the Kordlet layer).
    pub fn allow_path(mut self, path: &Path) -> Self {
        self.deny_paths.retain(|p| p != path);
        self
    }

    /// Allows connecting to this loopback TCP port (Linux needs it; macOS allows every loopback port).
    pub fn with_loopback_port(mut self, port: u16) -> Self {
        self.loopback_ports.push(port);
        self
    }

    /// The directories the session may write, if the profile limits writes.
    pub fn writable(&self) -> Option<Vec<PathBuf>> {
        match &self.fs {
            FsPolicy::ReadOnly { .. } => Some(Vec::new()),
            FsPolicy::WorkspaceWrite { workspace, caches } => {
                let mut out = vec![workspace.clone()];
                out.extend(caches.iter().cloned());
                Some(out)
            }
            FsPolicy::Unrestricted => None,
        }
    }

    /// The profile as JSON, for the helper's `--profile` file.
    pub fn to_json(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }

    /// Reads a profile written by [`SandboxProfile::to_json`].
    pub fn from_json(bytes: &[u8]) -> Result<Self, SandboxError> {
        serde_json::from_slice(bytes).map_err(|e| SandboxError::Profile(e.to_string()))
    }
}

/// Resolves symbolic links where the path exists (Seatbelt and Landlock see real paths: `/tmp` is `/private/tmp`
/// on macOS); a missing path is kept as given.
pub fn real(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Which layer confines a session. One layer per session, chosen from attestation, never both on macOS: a process
/// inside a Seatbelt profile cannot apply another, so stacking Kordlet's profile on a CLI's own would fail every tool
/// call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxLayer {
    /// The CLI's own tool sandbox; Kordlet's profile is off.
    ProviderTool,
    /// Kordlet's OS profile around the CLI; the CLI's tool sandbox is off.
    KordletOs,
    /// Nothing (bypass enrollments, Windows).
    None,
}

impl SandboxLayer {
    /// Chooses the layer for a session. `provider_tool_attested`: attestation showed the CLI's own sandbox confines
    /// writes to the workspace and keeps tools away from the login store. `read_denial_needed`: the phase must not read
    /// the mirror, the eval directory or other workspaces (replays, evidence-only work, gates). `kordlet_os_supported`:
    /// the node can apply Kordlet's profile. Returns `None` when the phase needs a layer the node cannot give; the
    /// caller then refuses the phase rather than run it unconfined.
    pub fn choose(
        bypass: bool,
        provider_tool_attested: bool,
        read_denial_needed: bool,
        kordlet_os_supported: bool,
    ) -> Option<SandboxLayer> {
        if bypass {
            return Some(SandboxLayer::None);
        }
        if (read_denial_needed || !provider_tool_attested) && kordlet_os_supported {
            return Some(SandboxLayer::KordletOs);
        }
        if !read_denial_needed && provider_tool_attested {
            return Some(SandboxLayer::ProviderTool);
        }
        None
    }
}

/// How much of a profile the OS enforces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Enforcement {
    pub fs: bool,
    pub net: bool,
}

/// Why a profile could not be applied. A sandboxed profile that cannot be applied is never run unsandboxed.
#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    /// The OS has no mechanism for this profile here (no Landlock, no `sandbox-exec`, Windows).
    #[error("sandbox unsupported: {0}")]
    Unsupported(String),
    /// The profile file could not be read or parsed.
    #[error("sandbox profile invalid: {0}")]
    Profile(String),
    /// The helper is not single-threaded, so it cannot restrict itself safely.
    #[error("sandbox helper is not single-threaded ({0} threads)")]
    NotSingleThreaded(usize),
    /// An OS call failed.
    #[error("sandbox setup failed: {0}")]
    Io(#[from] std::io::Error),
}

impl SandboxError {
    /// Whether this is the `unsupported` report.
    pub fn is_unsupported(&self) -> bool {
        matches!(self, SandboxError::Unsupported(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constructors_deny_the_standard_paths_and_bypass_denies_nothing() {
        let ro = SandboxProfile::read_only("/w");
        assert_eq!(ro.writable(), Some(vec![]));
        assert_eq!(ro.net, NetPolicy::LoopbackOnly);
        if std::env::var_os("HOME").is_some() {
            assert!(ro.deny_paths.iter().any(|p| p.ends_with(".codex")));
        }
        let ww = SandboxProfile::workspace_write("/w", vec![PathBuf::from("/c")]);
        assert_eq!(ww.writable(), Some(vec![PathBuf::from("/w"), PathBuf::from("/c")]));
        assert!(SandboxProfile::bypass().is_bypass());
        assert!(!ro.is_bypass());
        let back = SandboxProfile::from_json(&ww.to_json()).unwrap();
        assert_eq!(back, ww);
        let replay = SandboxProfile::replay("/w");
        assert_eq!(replay.net, NetPolicy::None);
        assert_eq!(replay.writable(), Some(vec![PathBuf::from("/w")]));
        assert!(replay.loopback_ports.is_empty());
        assert!(replay.deny_paths.iter().any(|p| p == Path::new("/etc/kordlet")));
        assert!(
            ww.deny_paths.iter().all(|p| replay.deny_paths.contains(p)),
            "the standard denies too"
        );
        assert_eq!(SandboxProfile::from_json(&replay.to_json()).unwrap(), replay);
    }

    #[test]
    fn one_layer_per_session() {
        assert_eq!(SandboxLayer::choose(true, true, true, true), Some(SandboxLayer::None));
        assert_eq!(
            SandboxLayer::choose(false, true, false, true),
            Some(SandboxLayer::ProviderTool)
        );
        assert_eq!(
            SandboxLayer::choose(false, true, true, true),
            Some(SandboxLayer::KordletOs)
        );
        assert_eq!(
            SandboxLayer::choose(false, false, false, true),
            Some(SandboxLayer::KordletOs)
        );
        assert_eq!(SandboxLayer::choose(false, true, true, false), None);
        assert_eq!(SandboxLayer::choose(false, false, false, false), None);
    }
}
