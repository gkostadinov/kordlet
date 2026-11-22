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
    /// No writes in the workspace or anywhere else (plan, review, evidence work), but the session's own temporary
    /// directory and private CLI home ([`SandboxProfile::session_roots`]).
    ReadOnly { workspace: PathBuf },
    /// Writes in the workspace and the listed cache directories only, besides the session's own temporary directory
    /// and private CLI home.
    WorkspaceWrite { workspace: PathBuf, caches: Vec<PathBuf> },
    /// No file restriction.
    Unrestricted,
}

/// What the session may reach on the network. Egress beyond loopback goes through the worker's proxy (P2-12).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetPolicy {
    /// Loopback only. On macOS any loopback address and port; on Linux Landlock filters TCP by port only, so the
    /// profile's `loopback_ports` are the only TCP ports that may be connected to (on any address), and the helper
    /// runs the session in a network namespace of its own where only those ports, on its loopback, lead anywhere
    /// (`super::linux::netns_ports`), when the node can make one.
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
    /// The session's own temporary directory, created empty for it by the worker: read and written under every file
    /// policy that limits writes, read-only included, and under every network policy. It may sit below a denied path
    /// (the worker's state directory), never above one ([`SandboxProfile::temp_root`]).
    #[serde(default)]
    pub temp: Option<PathBuf>,
    /// The session's private CLI home (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`), prepared by the worker with a copy of the
    /// login and the worker's own minimal settings, never the CLI's shared home: read and written like `temp`, for a
    /// session with network (a provider's CLI) only. A replay's tools ([`NetPolicy::None`]) never get one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_home: Option<PathBuf>,
    /// Places below a denied path the session reads again, for a session with network: the Git directories of its
    /// worktree and what the worker hands it, when the worker's whole state directory is denied. An entry that is the
    /// root, the home directory or one of its ancestors, or holds a denied path is left out
    /// ([`SandboxProfile::reread_roots`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reads: Vec<PathBuf>,
    /// The denied paths below which [`SandboxProfile::reads`] may come back (the worker's own state directory,
    /// worktree root and private places). A read below any other denied path (a CLI's login, a model call's
    /// directory) never comes back, whoever named it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reread_within: Vec<PathBuf>,
    /// Places below a denied path the session writes besides its own places, for a workspace-write session with
    /// network: its evidence directory and its worktree's own Git directory. Granted like the own places
    /// ([`SandboxProfile::session_roots`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub writes: Vec<PathBuf>,
    /// On Linux, whether a loopback-only session with ports must run in a network namespace of its own: set by the
    /// worker when its last check said this node gives sessions one (`super::linux::netns_attested`), so a session
    /// whose namespace cannot be made this once (the user namespace limit reached, a failed `fork`, more ports than
    /// the cap) is refused with the reason (`super::linux::netns_plan`) instead of running where any host on its
    /// proxy's port is reachable. Unset, such a session runs in the worker's namespace, TCP filtered by port, as on a
    /// node that never had the namespace.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_netns: bool,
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

/// The variables that relocate another tool's credentials, which [`relocated_denies`] denies where they point: the
/// GitHub CLI's configuration, Docker's, the AWS shared credentials and configuration files, the Kubernetes
/// configuration (a list of files), GnuPG's home, the Google Cloud CLI's and the Azure CLI's configuration, and the
/// `.netrc` file curl and Git read.
pub const RELOCATED_CREDENTIALS: &[&str] = &[
    "GH_CONFIG_DIR",
    "DOCKER_CONFIG",
    "AWS_SHARED_CREDENTIALS_FILE",
    "AWS_CONFIG_FILE",
    "KUBECONFIG",
    "GNUPGHOME",
    "CLOUDSDK_CONFIG",
    "AZURE_CONFIG_DIR",
    "NETRC",
];

/// The CLI homes and Kordlet places a worker's environment relocates (`$CODEX_HOME`, `$CLAUDE_CONFIG_DIR`, and under
/// `$XDG_CONFIG_HOME` and `$XDG_DATA_HOME` the places [`HOME_DENIES`] names under `~/.config` and `~/.local/share`),
/// and the credentials of other tools it relocates ([`RELOCATED_CREDENTIALS`]; `KUBECONFIG` may list several files):
/// the standard denies name only the default places, so without these one CLI's session could read another CLI's
/// relocated login, a relocated cloud or registry credential, or the worker's own relocated configuration. Only
/// absolute values count, and of the relocated credentials never the root, the home directory or a directory above
/// it (a value that would deny the whole home). `env` reads the worker's environment.
pub fn relocated_denies(env: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> Vec<PathBuf> {
    let var = |name: &str| {
        env(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let mut out: Vec<PathBuf> = ["CODEX_HOME", "CLAUDE_CONFIG_DIR", "CLAUDE_SECURESTORAGE_CONFIG_DIR"]
        .iter()
        .filter_map(|n| var(n))
        .collect();
    let home = env("HOME").filter(|h| !h.is_empty()).map(PathBuf::from);
    let whole = |p: &Path| p.parent().is_none() || home.as_ref().is_some_and(|h| h.starts_with(p));
    for name in RELOCATED_CREDENTIALS {
        let Some(value) = env(name).filter(|v| !v.is_empty()) else {
            continue;
        };
        let values: Vec<PathBuf> = if *name == "KUBECONFIG" {
            std::env::split_paths(&value).collect()
        } else {
            vec![PathBuf::from(value)]
        };
        for path in values {
            if path.is_absolute() && !whole(&path) && !out.contains(&path) {
                out.push(path);
            }
        }
    }
    for (name, default) in [("XDG_CONFIG_HOME", ".config/"), ("XDG_DATA_HOME", ".local/share/")] {
        if let Some(dir) = var(name) {
            out.extend(
                HOME_DENIES
                    .iter()
                    .filter_map(|d| d.strip_prefix(default))
                    .map(|rest| dir.join(rest)),
            );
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
    /// Reads anywhere but the denied paths, writes nowhere but the session's own places it is given, loopback only.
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
            cli_home: None,
            reads: Vec::new(),
            reread_within: Vec::new(),
            writes: Vec::new(),
            require_netns: false,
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
            cli_home: None,
            reads: Vec::new(),
            reread_within: Vec::new(),
            writes: Vec::new(),
            require_netns: false,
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

    /// The session's private CLI home ([`SandboxProfile::cli_home`]).
    pub fn with_cli_home(mut self, home: impl Into<PathBuf>) -> Self {
        self.cli_home = Some(home.into());
        self
    }

    /// These places read again below the denied paths ([`SandboxProfile::reads`]).
    pub fn with_reads(mut self, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        for path in paths {
            if !self.reads.contains(&path) {
                self.reads.push(path);
            }
        }
        self
    }

    /// The denied paths below which reads may come back ([`SandboxProfile::reread_within`]).
    pub fn reread_within(mut self, roots: impl IntoIterator<Item = PathBuf>) -> Self {
        for root in roots {
            if !self.reread_within.contains(&root) {
                self.reread_within.push(root);
            }
        }
        self
    }

    /// Whether `path` may be read again below a denied path: [`SandboxProfile::regrantable`], and every denied path it
    /// sits below is one of [`SandboxProfile::reread_within`]. Compared as real paths.
    fn rereadable(&self, path: &Path) -> bool {
        if !self.regrantable(path) {
            return false;
        }
        let path = real(path);
        let within: Vec<PathBuf> = self.reread_within.iter().map(|w| real(w)).collect();
        // Every denied path above it has one of the worker's own roots between it and the path: a deny that holds
        // the worker's state directory (`~/.config/kordlet`) lets a read below that directory come back, a deny below
        // a root (a model call's directories) never does.
        self.deny_paths
            .iter()
            .map(|d| real(d))
            .filter(|d| path.starts_with(d))
            .all(|d| within.iter().any(|w| path.starts_with(w) && w.starts_with(&d)))
    }

    /// Whether `path` may be granted again below a denied path: an absolute path that is neither the root nor the home
    /// directory or one of its ancestors, and holds no denied path. Compared as real paths.
    fn regrantable(&self, path: &Path) -> bool {
        if !path.is_absolute() {
            return false;
        }
        let path = real(path);
        if path.parent().is_none() {
            return false;
        }
        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty())
            && real(Path::new(&home)).starts_with(&path)
        {
            return false;
        }
        self.deny_paths.iter().all(|d| !real(d).starts_with(&path))
    }

    /// Whether `path` sits below (or is) a denied path.
    fn below_denied(&self, path: &Path) -> bool {
        let path = real(path);
        self.deny_paths.iter().any(|d| path.starts_with(real(d)))
    }

    /// The places below a denied path the session reads again ([`SandboxProfile::reads`]): none without a write limit
    /// or without network (a replay's tools), else every entry that is rereadable.
    pub fn reread_roots(&self) -> Vec<PathBuf> {
        if self.fs == FsPolicy::Unrestricted || self.net == NetPolicy::None {
            return Vec::new();
        }
        self.reads.iter().filter(|p| self.rereadable(p)).cloned().collect()
    }

    /// The policy's own roots that sit below a denied path and must be granted again after it, with whether the
    /// session writes them: the workspace of a read-only session (read), the workspace and caches of a workspace-write
    /// one (read and write). None for a replay's tools; a root that holds a denied path is never granted again.
    pub fn regranted_roots(&self) -> Vec<(PathBuf, bool)> {
        if self.net == NetPolicy::None {
            return Vec::new();
        }
        let roots: Vec<(PathBuf, bool)> = match &self.fs {
            FsPolicy::ReadOnly { workspace } => vec![(workspace.clone(), false)],
            FsPolicy::WorkspaceWrite { workspace, caches } => std::iter::once(workspace)
                .chain(caches)
                .map(|p| (p.clone(), true))
                .collect(),
            FsPolicy::Unrestricted => Vec::new(),
        };
        roots
            .into_iter()
            .filter(|(p, _)| self.below_denied(p) && self.regrantable(p))
            .collect()
    }

    /// Whether `path` may be granted to the session as a place of its own besides its policy's write roots: an
    /// absolute path that is neither the root nor the home directory or one of its ancestors, and holds no denied path
    /// and not the workspace. It may sit below a denied path (the worker's state directory). Compared as real paths.
    fn grantable(&self, path: &Path) -> bool {
        if !path.is_absolute() {
            return false;
        }
        let path = real(path);
        if path.parent().is_none() {
            return false;
        }
        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty())
            && real(Path::new(&home)).starts_with(&path)
        {
            return false;
        }
        let workspace = match &self.fs {
            FsPolicy::ReadOnly { workspace } | FsPolicy::WorkspaceWrite { workspace, .. } => Some(real(workspace)),
            FsPolicy::Unrestricted => None,
        };
        if workspace.is_some_and(|w| w.starts_with(&path)) {
            return false;
        }
        self.deny_paths.iter().all(|d| !real(d).starts_with(&path))
    }

    /// The session's temporary directory, when the profile limits writes and the directory is grantable.
    pub fn temp_root(&self) -> Option<PathBuf> {
        if self.fs == FsPolicy::Unrestricted {
            return None;
        }
        self.temp.clone().filter(|t| self.grantable(t))
    }

    /// The session's private CLI home, when the profile limits writes, has network (a provider's CLI, never a
    /// replay's tools) and the directory is grantable.
    pub fn cli_home_root(&self) -> Option<PathBuf> {
        if self.fs == FsPolicy::Unrestricted || self.net == NetPolicy::None {
            return None;
        }
        self.cli_home.clone().filter(|h| self.grantable(h))
    }

    /// These places written below the denied paths ([`SandboxProfile::writes`]).
    pub fn with_writes(mut self, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        for path in paths {
            if !self.writes.contains(&path) {
                self.writes.push(path);
            }
        }
        self
    }

    /// The places of the session's own it reads and writes besides its policy's write roots, also below a denied path:
    /// its temporary directory and its private CLI home ([`SandboxProfile::temp_root`],
    /// [`SandboxProfile::cli_home_root`]), and for a workspace-write session with network the grantable
    /// [`SandboxProfile::writes`].
    pub fn session_roots(&self) -> Vec<PathBuf> {
        let writes = match (&self.fs, self.net) {
            (FsPolicy::WorkspaceWrite { .. }, NetPolicy::LoopbackOnly | NetPolicy::Unrestricted) => {
                self.writes.iter().filter(|w| self.grantable(w)).cloned().collect()
            }
            _ => Vec::new(),
        };
        self.temp_root()
            .into_iter()
            .chain(self.cli_home_root())
            .chain(writes)
            .collect()
    }

    /// The places a session with network binds and reaches Unix sockets in on macOS: its own places
    /// ([`SandboxProfile::session_roots`]) and a workspace-write session's workspace, never a cache directory, and none
    /// for a bypass or without network. Every other Unix socket (the user's agents and servers, a container engine,
    /// launchd's listeners, the system's daemons) is out of reach. Linux refuses every Unix socket but a pair.
    pub fn unix_socket_roots(&self) -> Vec<PathBuf> {
        if self.is_bypass() || self.net == NetPolicy::None {
            return Vec::new();
        }
        let workspace = match &self.fs {
            FsPolicy::WorkspaceWrite { workspace, .. } => Some(workspace.clone()),
            _ => None,
        };
        workspace.into_iter().chain(self.session_roots()).collect()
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
            cli_home: None,
            reads: Vec::new(),
            reread_within: Vec::new(),
            writes: Vec::new(),
            require_netns: false,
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

    /// Whether a session's own network namespace is required ([`SandboxProfile::require_netns`]).
    pub fn with_netns_required(mut self, required: bool) -> Self {
        self.require_netns = required;
        self
    }

    /// The policy's own write roots (the workspace and caches), if the profile limits writes. The session's own places
    /// come on top ([`SandboxProfile::session_roots`]).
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

    // SANDBOX-CLI-HOME-01: a provider's CLI under Kordlet's OS profile reads and writes its own temporary directory and
    // private CLI home under either file policy, also below a denied place; a read-only session still writes neither
    // its workspace nor anything else.
    #[test]
    fn a_read_only_session_reads_and_writes_only_its_own_places() {
        let ro = SandboxProfile::read_only("/no/such/ws")
            .deny("/no/such/state")
            .with_temp("/no/such/state/session-tmp/1-0")
            .with_cli_home("/no/such/state/cli-homes/claude/tmp-1-0");
        assert_eq!(ro.writable(), Some(vec![]), "the workspace stays read-only");
        assert_eq!(
            ro.session_roots(),
            vec![
                PathBuf::from("/no/such/state/session-tmp/1-0"),
                PathBuf::from("/no/such/state/cli-homes/claude/tmp-1-0")
            ]
        );
        assert_eq!(SandboxProfile::from_json(&ro.to_json()).unwrap(), ro);
        let ww = SandboxProfile::workspace_write("/no/such/ws", vec![]).with_temp("/no/such/tmp");
        assert_eq!(ww.writable(), Some(vec![PathBuf::from("/no/such/ws")]));
        assert_eq!(ww.session_roots(), vec![PathBuf::from("/no/such/tmp")]);
        // A profile written before the private home existed reads as one without it, and one without it writes no
        // such field.
        let plain = SandboxProfile::workspace_write("/no/such/ws", vec![]);
        assert!(!String::from_utf8(plain.to_json()).unwrap().contains("cli_home"));
        let mut old: serde_json::Value = serde_json::from_slice(&ro.to_json()).unwrap();
        old.as_object_mut().unwrap().remove("cli_home");
        assert_eq!(
            SandboxProfile::from_json(&serde_json::to_vec(&old).unwrap())
                .unwrap()
                .cli_home,
            None
        );
    }

    #[test]
    fn session_places_never_hold_a_denied_path_the_root_the_home_or_the_workspace() {
        let base = SandboxProfile::read_only("/no/such/ws/repo").deny("/no/such/secrets");
        for bad in ["/", "/no/such", "/no/such/ws", "relative"] {
            let p = base.clone().with_temp(bad).with_cli_home(bad);
            assert!(p.session_roots().is_empty(), "{bad}");
        }
        assert_eq!(
            base.clone().with_temp("/no/such/secrets/inner").temp_root(),
            Some(PathBuf::from("/no/such/secrets/inner")),
            "below a denied place"
        );
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            let p = base.clone().with_temp(&home).with_cli_home(home.join(".claude"));
            assert_eq!(p.temp_root(), None, "never the home directory");
            assert_eq!(
                p.cli_home_root(),
                None,
                "never a place that holds a standard deny, the shared CLI home"
            );
        }
        // A replay's tools get their temporary directory and never a CLI home; a bypass gets neither.
        let replay = SandboxProfile::replay("/no/such/ws")
            .with_temp("/no/such/tmp")
            .with_cli_home("/no/such/home");
        assert_eq!(replay.session_roots(), vec![PathBuf::from("/no/such/tmp")]);
        let open = SandboxProfile::bypass()
            .with_temp("/no/such/tmp")
            .with_cli_home("/no/such/home");
        assert!(open.session_roots().is_empty());
    }

    // SANDBOX-CLI-HOME-01, review of 8a7966f: below a denied state directory a session gets back its own workspace
    // (written only by a workspace-write session) and the places it reads again, never one that holds a denied path,
    // the root or the home directory; a replay's tools get nothing back.
    #[test]
    fn places_below_a_denied_path_come_back_only_when_they_hold_none() {
        let ws = PathBuf::from("/no/such/state/worktrees/cards/run-1");
        let reads = [
            PathBuf::from("/no/such/state/kit-sessions"),
            PathBuf::from("/no/such/state"),
            PathBuf::from("/no/such"),
            PathBuf::from("/"),
            PathBuf::from("relative"),
        ];
        let ro = SandboxProfile::read_only(&ws)
            .deny("/no/such/state")
            .deny("/no/such/home/.ssh")
            .with_reads(reads.clone())
            .with_reads([PathBuf::from("/no/such/home/.ssh/keys")])
            .reread_within([PathBuf::from("/no/such/state")]);
        assert_eq!(ro.regranted_roots(), vec![(ws.clone(), false)]);
        assert_eq!(
            ro.reread_roots(),
            vec![PathBuf::from("/no/such/state/kit-sessions")],
            "never below a deny that is not the worker's own, whoever names it"
        );
        // The worker's state directory below a standard deny (`~/.config/kordlet/worker-state`): what it reads again
        // there comes back; a deny below the worker's root (a model call's directories) still keeps it out.
        let nested = SandboxProfile::read_only("/no/such/home/.config/kordlet/worker-state/worktrees/cards/run-1")
            .deny("/no/such/home/.config/kordlet")
            .deny("/no/such/home/.config/kordlet/worker-state")
            .deny("/no/such/home/.config/kordlet/worker-state/worktrees/.model-calls")
            .with_reads([
                PathBuf::from("/no/such/home/.config/kordlet/worker-state/kit-sessions/run-1"),
                PathBuf::from("/no/such/home/.config/kordlet/worker-state/worktrees/.model-calls/call-1"),
                PathBuf::from("/no/such/home/.config/kordlet/token"),
            ])
            .reread_within([PathBuf::from("/no/such/home/.config/kordlet/worker-state")]);
        assert_eq!(
            nested.reread_roots(),
            vec![PathBuf::from(
                "/no/such/home/.config/kordlet/worker-state/kit-sessions/run-1"
            )]
        );
        let unrooted = SandboxProfile::read_only(&ws)
            .deny("/no/such/state")
            .with_reads(reads.clone());
        assert!(
            unrooted.reread_roots().is_empty(),
            "nothing comes back below a deny without being allowed to"
        );
        assert_eq!(SandboxProfile::from_json(&ro.to_json()).unwrap(), ro);
        let ww = SandboxProfile::workspace_write(&ws, vec![]).deny("/no/such/state");
        assert_eq!(ww.regranted_roots(), vec![(ws.clone(), true)]);
        let open = SandboxProfile::read_only("/no/such/ws").deny("/no/such/state");
        assert!(
            open.regranted_roots().is_empty(),
            "a workspace below no denied path needs nothing back"
        );
        let holding = SandboxProfile::read_only(&ws)
            .deny("/no/such/state")
            .deny(ws.join("secret"));
        assert!(
            holding.regranted_roots().is_empty(),
            "never a workspace that holds a denied path"
        );
        let replay = SandboxProfile::replay(&ws).deny("/no/such/state").with_reads(reads);
        assert!(replay.regranted_roots().is_empty() && replay.reread_roots().is_empty());
        assert!(
            !String::from_utf8(SandboxProfile::read_only(&ws).to_json())
                .unwrap()
                .contains("reads")
        );
    }

    // SANDBOX-CLI-HOME-01: a CLI home or Kordlet place the worker's environment relocates is denied too, so one CLI's
    // session cannot read another CLI's relocated login.
    #[test]
    fn relocated_cli_homes_and_kordlet_places_are_denied() {
        let env = |name: &str| {
            let v = match name {
                "CODEX_HOME" => "/srv/agent/codex",
                "CLAUDE_CONFIG_DIR" => "/srv/agent/claude",
                "XDG_CONFIG_HOME" => "/srv/agent/config",
                "XDG_DATA_HOME" => "/srv/agent/data",
                "CLAUDE_SECURESTORAGE_CONFIG_DIR" => "relative",
                _ => return None,
            };
            Some(std::ffi::OsString::from(v))
        };
        let denied = relocated_denies(&env);
        for want in [
            "/srv/agent/codex",
            "/srv/agent/claude",
            "/srv/agent/config/gh",
            "/srv/agent/config/gcloud",
            "/srv/agent/config/kordlet",
            "/srv/agent/data/kordlet",
        ] {
            assert!(denied.contains(&PathBuf::from(want)), "{want}: {denied:?}");
        }
        assert!(!denied.iter().any(|d| d.ends_with("relative")), "{denied:?}");
        assert!(relocated_denies(&|_| None).is_empty());
    }

    // SANDBOX-SOCKETS-01: the credentials of other tools a worker's environment relocates are denied where they point
    // (each file of a `KUBECONFIG` list), never a relative value, the root, the home directory or a directory above it.
    #[test]
    fn relocated_tool_credentials_are_denied() {
        let env = |name: &str| {
            let v = match name {
                "HOME" => "/srv/agent",
                "GH_CONFIG_DIR" => "/srv/agent/gh",
                "DOCKER_CONFIG" => "/srv/creds/docker",
                "AWS_SHARED_CREDENTIALS_FILE" => "/srv/creds/aws/credentials",
                "AWS_CONFIG_FILE" => "/srv/creds/aws/config",
                "KUBECONFIG" => "/srv/creds/kube/a:/srv/creds/kube/b:relative",
                "GNUPGHOME" => "/srv/agent",
                "CLOUDSDK_CONFIG" => "/",
                "AZURE_CONFIG_DIR" => "/srv",
                "NETRC" => "/srv/creds/netrc",
                _ => return None,
            };
            Some(std::ffi::OsString::from(v))
        };
        let denied = relocated_denies(&env);
        for want in [
            "/srv/agent/gh",
            "/srv/creds/docker",
            "/srv/creds/aws/credentials",
            "/srv/creds/aws/config",
            "/srv/creds/kube/a",
            "/srv/creds/kube/b",
            "/srv/creds/netrc",
        ] {
            assert!(denied.contains(&PathBuf::from(want)), "{want}: {denied:?}");
        }
        for never in ["/srv/agent", "/", "/srv"] {
            assert!(!denied.contains(&PathBuf::from(never)), "{never}: {denied:?}");
        }
        assert!(!denied.iter().any(|d| d.ends_with("relative")), "{denied:?}");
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
