//! `cargo xtask check-boundaries`: rule R7 of the build plan, enforced from the manifests and the sources.
//!
//! * The dependency edges between workspace crates follow one order (`EDGES`); tests may use any crate to the left
//!   and the test kit; the test kit is never a normal dependency; `xtask` links no workspace crate.
//! * `kordlet-types` and `kordlet-domain` are pure: no tokio, no filesystem, no sockets, no process or environment,
//!   no time source, no entropy.
//! * Only `kordlet-net` binds or connects a socket (address types may be used as values anywhere).
//! * rusqlite is named only in four crates, and a connection is opened only in `kordlet_journal::db`.
//! * Only `kordlet-proc` and `kordlet-secrets` contain `unsafe`, and every other crate inherits the workspace lints
//!   that forbid it.
//! * `LiveGrant::issue` is called only in the role entry points of `kordlet-cli` and in `kordlet-testkit`.
//!
//! The source scan reads Rust text with a small lexer, so comments and string literals never match, and `use` trees
//! are expanded (`use std::{fs, io}` names `std::fs`). A rule is a row of `RULES`: a package adds a row to guard a
//! new boundary and never edits the scan.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::{cargo_metadata, repo_root, slash_path};

/// The workspace crates in dependency order with the workspace crates each may depend on (normal and build
/// dependencies). `kordlet-cli` depends on every library crate.
const EDGES: &[(&str, &[&str])] = &[
    ("kordlet-types", &[]),
    ("kordlet-domain", &["kordlet-types"]),
    ("kordlet-proc", &["kordlet-types"]),
    ("kordlet-journal", &["kordlet-types", "kordlet-proc"]),
    ("kordlet-net", &["kordlet-types", "kordlet-proc"]),
    (
        "kordlet-hub",
        &["kordlet-types", "kordlet-journal", "kordlet-proc", "kordlet-net"],
    ),
    ("kordlet-secrets", &["kordlet-types", "kordlet-proc", "kordlet-net"]),
    ("kordlet-kit", &["kordlet-types", "kordlet-domain", "kordlet-journal"]),
    (
        "kordlet-exec",
        &[
            "kordlet-types",
            "kordlet-proc",
            "kordlet-net",
            "kordlet-secrets",
            "kordlet-kit",
        ],
    ),
    (
        "kordlet-targets",
        &["kordlet-types", "kordlet-proc", "kordlet-net", "kordlet-secrets"],
    ),
    ("kordlet-sim", &["kordlet-types", "kordlet-domain", "kordlet-journal"]),
    (
        "kordlet-memory",
        &[
            "kordlet-types",
            "kordlet-proc",
            "kordlet-journal",
            "kordlet-net",
            "kordlet-kit",
            "kordlet-exec",
            "kordlet-targets",
        ],
    ),
    (
        "kordlet-eval",
        &[
            "kordlet-types",
            "kordlet-domain",
            "kordlet-proc",
            "kordlet-journal",
            "kordlet-kit",
            "kordlet-targets",
            "kordlet-sim",
            "kordlet-memory",
            "kordlet-net",
            "kordlet-exec",
        ],
    ),
    (
        "kordlet-controller",
        &[
            "kordlet-types",
            "kordlet-domain",
            "kordlet-journal",
            "kordlet-proc",
            "kordlet-net",
            "kordlet-hub",
            "kordlet-secrets",
            "kordlet-kit",
            "kordlet-exec",
            "kordlet-targets",
            "kordlet-memory",
        ],
    ),
    (
        "kordlet-worker",
        &[
            "kordlet-types",
            "kordlet-proc",
            "kordlet-net",
            "kordlet-secrets",
            "kordlet-kit",
            "kordlet-exec",
            "kordlet-targets",
        ],
    ),
    (
        "kordlet-api",
        &[
            "kordlet-types",
            "kordlet-domain",
            "kordlet-journal",
            "kordlet-net",
            "kordlet-secrets",
            "kordlet-controller",
            "kordlet-memory",
            "kordlet-eval",
        ],
    ),
    (
        "kordlet-compat-v1",
        &[
            "kordlet-types",
            "kordlet-domain",
            "kordlet-journal",
            "kordlet-proc",
            "kordlet-net",
            "kordlet-secrets",
            "kordlet-controller",
            "kordlet-api",
        ],
    ),
];

/// The binary and the test kit sit at the right end of the order.
const CLI: &str = "kordlet-cli";
const TESTKIT: &str = "kordlet-testkit";

/// Crates that do no I/O and read no clock.
const PURE: &[&str] = &["kordlet-types", "kordlet-domain"];

/// Crates whose normal dependencies may not include these (the pure crates).
const PURE_BANNED_DEPENDENCIES: &[&str] = &[
    "tokio",
    "tokio-stream",
    "tokio-util",
    "reqwest",
    "hyper",
    "axum",
    "axum-server",
    "rusqlite",
    "libc",
    "windows-sys",
    "sysinfo",
    "getrandom",
    "chrono",
    "mio",
    "socket2",
];

/// The crates that may name rusqlite.
const SQLITE_CRATES: &[&str] = &["kordlet-journal", "kordlet-compat-v1", "kordlet-memory", "kordlet-eval"];

/// The crates that may contain `unsafe`.
const UNSAFE_CRATES: &[&str] = &["kordlet-proc", "kordlet-secrets"];

/// Where a rule applies.
#[derive(Clone, Copy)]
enum Scope {
    Only(&'static [&'static str]),
    AllExcept(&'static [&'static str]),
}

/// What a rule looks for.
#[derive(Clone, Copy)]
enum Matcher {
    /// A path that starts with these segments, in code or in a `use` tree: `["std", "fs"]`.
    Prefix(&'static [&'static str]),
    /// A path that contains these consecutive segments anywhere: `["TcpListener", "bind"]`.
    Contains(&'static [&'static str]),
    /// This identifier as a token: `unsafe`.
    Keyword(&'static str),
    /// A string literal that contains this text, ignoring case (the provider names).
    StringContains(&'static str),
}

/// A rule of the source scan.
struct Rule {
    id: &'static str,
    scope: Scope,
    matchers: &'static [Matcher],
    /// Files where the rule does not apply: exact paths, or directory prefixes that end with `/`.
    allow: &'static [&'static str],
    /// Applies only to files that also name this path prefix (`Connection::open` only matters next to rusqlite).
    needs: Option<&'static [&'static str]>,
    message: &'static str,
}

const RULES: &[Rule] = &[
    Rule {
        id: "pure-no-tokio",
        scope: Scope::Only(PURE),
        matchers: &[Matcher::Prefix(&["tokio"])],
        allow: &[],
        needs: None,
        message: "this crate does no async I/O: tokio is not allowed here",
    },
    Rule {
        id: "pure-no-filesystem",
        scope: Scope::Only(PURE),
        matchers: &[
            Matcher::Prefix(&["std", "fs"]),
            Matcher::Prefix(&["std", "process"]),
            Matcher::Prefix(&["std", "env"]),
        ],
        allow: &[],
        needs: None,
        message: "this crate does no I/O: no filesystem, process or environment access",
    },
    Rule {
        id: "pure-no-sockets",
        scope: Scope::Only(PURE),
        matchers: &[
            Matcher::Prefix(&["std", "net", "TcpListener"]),
            Matcher::Prefix(&["std", "net", "TcpStream"]),
            Matcher::Prefix(&["std", "net", "UdpSocket"]),
            Matcher::Prefix(&["std", "net", "ToSocketAddrs"]),
        ],
        allow: &[],
        needs: None,
        message: "this crate does no I/O: sockets are not allowed here",
    },
    Rule {
        id: "pure-no-clock",
        scope: Scope::Only(PURE),
        matchers: &[
            Matcher::Prefix(&["std", "time", "SystemTime"]),
            Matcher::Prefix(&["std", "time", "Instant"]),
            Matcher::Contains(&["SystemTime", "now"]),
            Matcher::Contains(&["Instant", "now"]),
            Matcher::Contains(&["Timestamp", "now"]),
            Matcher::Contains(&["Zoned", "now"]),
            Matcher::Prefix(&["chrono"]),
            Matcher::Prefix(&["getrandom"]),
        ],
        allow: &[],
        needs: None,
        message: "time and randomness arrive as arguments in this crate, never from the environment",
    },
    Rule {
        id: "sockets-only-in-net",
        scope: Scope::AllExcept(&["kordlet-net"]),
        matchers: &[
            Matcher::Prefix(&["std", "net", "TcpListener"]),
            Matcher::Prefix(&["std", "net", "TcpStream"]),
            Matcher::Prefix(&["std", "net", "UdpSocket"]),
            Matcher::Prefix(&["std", "os", "unix", "net"]),
            Matcher::Prefix(&["tokio", "net"]),
            Matcher::Prefix(&["reqwest"]),
            Matcher::Contains(&["TcpListener", "bind"]),
            Matcher::Contains(&["TcpStream", "connect"]),
            Matcher::Contains(&["UdpSocket", "bind"]),
            Matcher::Contains(&["UdpSocket", "connect"]),
            Matcher::Contains(&["UnixListener", "bind"]),
            Matcher::Contains(&["UnixStream", "connect"]),
            Matcher::Contains(&["UnixDatagram", "bind"]),
            Matcher::Contains(&["UnixDatagram", "connect"]),
            Matcher::Contains(&["TcpSocket", "new_v4"]),
            Matcher::Contains(&["TcpSocket", "new_v6"]),
        ],
        // The fake provider CLIs stand in for third-party programs; everything else gets sockets from kordlet-net.
        // Raw `libc::socket` and `libc::socketpair` calls are not matched: the only ones outside kordlet-net, in
        // kordlet-proc/src/sandbox/linux.rs, open no network connection (`loopback_up`'s socket is an ioctl handle that
        // is never bound or connected, `packet_pair` is an unnamed Unix pair between the helper and its child) and say
        // so where they are made.
        allow: &[
            "crates/kordlet-testkit/src/bin/fake-claude.rs",
            "crates/kordlet-testkit/src/bin/fake-codex.rs",
        ],
        needs: None,
        message: "only kordlet-net binds or connects a socket; use kordlet_net::listen, kordlet_net::ipc or Client",
    },
    Rule {
        id: "sqlite-only-in-four-crates",
        scope: Scope::AllExcept(SQLITE_CRATES),
        matchers: &[Matcher::Prefix(&["rusqlite"]), Matcher::Prefix(&["libsqlite3_sys"])],
        allow: &[],
        needs: None,
        message: "rusqlite is named only in kordlet-journal, kordlet-compat-v1, kordlet-memory and kordlet-eval",
    },
    Rule {
        id: "sqlite-open-only-in-db",
        scope: Scope::AllExcept(&[]),
        matchers: &[
            Matcher::Contains(&["Connection", "open"]),
            Matcher::Contains(&["Connection", "open_with_flags"]),
            Matcher::Contains(&["Connection", "open_with_flags_and_vfs"]),
            Matcher::Contains(&["Connection", "open_with_vfs"]),
            Matcher::Contains(&["Connection", "open_in_memory"]),
            Matcher::Contains(&["Connection", "open_in_memory_with_flags"]),
            Matcher::Contains(&["Connection", "open_in_memory_with_flags_and_vfs"]),
            Matcher::Contains(&["Connection", "open_in_memory_with_vfs"]),
        ],
        allow: &["crates/kordlet-journal/src/db.rs"],
        needs: Some(&["rusqlite"]),
        message: "a SQLite connection is opened only through kordlet_journal::db::open",
    },
    Rule {
        id: "unsafe-only-in-proc-and-secrets",
        scope: Scope::AllExcept(UNSAFE_CRATES),
        matchers: &[Matcher::Keyword("unsafe")],
        allow: &[],
        needs: None,
        message: "only kordlet-proc and kordlet-secrets contain unsafe code",
    },
    Rule {
        id: "grant-issue-allowlist",
        scope: Scope::AllExcept(&[]),
        matchers: &[Matcher::Contains(&["LiveGrant", "issue"])],
        allow: &[
            // The role entry points of the binary, and the owner and admin commands that talk to the network.
            "crates/kordlet-cli/src/controller.rs",
            "crates/kordlet-cli/src/sidecar.rs",
            "crates/kordlet-cli/src/worker.rs",
            "crates/kordlet-cli/src/fx.rs",
            "crates/kordlet-cli/src/eval_role.rs",
            "crates/kordlet-cli/src/sentinel.rs",
            "crates/kordlet-cli/src/hub.rs",
            "crates/kordlet-cli/src/mcp_stdio.rs",
            "crates/kordlet-cli/src/sandbox_exec.rs",
            "crates/kordlet-cli/src/doctor.rs",
            "crates/kordlet-cli/src/admin/",
            "crates/kordlet-cli/src/owner/",
            "crates/kordlet-cli/src/launcher/",
            // The test kit issues grants for its systems under test.
            "crates/kordlet-testkit/",
            // The definition and its own tests.
            "crates/kordlet-net/src/grant.rs",
        ],
        needs: None,
        message: "LiveGrant::issue is called only in the role entry points of kordlet-cli and in kordlet-testkit; \
                  everything else receives a grant",
    },
    Rule {
        id: "provider-literals",
        scope: Scope::Only(&["kordlet-exec"]),
        matchers: &[Matcher::StringContains("claude"), Matcher::StringContains("codex")],
        allow: &[
            "crates/kordlet-exec/src/claude/",
            "crates/kordlet-exec/src/codex/",
            "crates/kordlet-exec/src/registry.rs",
            // Test fixtures that name the built-in providers (test modules and integration tests only).
            "crates/kordlet-exec/tests/",
            "crates/kordlet-exec/src/contract.rs",
            "crates/kordlet-exec/src/session_links.rs",
            "crates/kordlet-exec/src/probe.rs",
        ],
        needs: None,
        message: "provider names live in the registry and their drivers: everything else in kordlet-exec reads a \
                  ProviderSpec",
    },
];

/// One finding of the check. Messages name the rule and the place, never the matched text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    pub rule: String,
    pub path: String,
    pub line: usize,
    pub detail: String,
}

impl std::fmt::Display for Violation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.line == 0 {
            write!(f, "{}: {}: {}", self.rule, self.path, self.detail)
        } else {
            write!(f, "{}: {}:{}: {}", self.rule, self.path, self.line, self.detail)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DepKind {
    Normal,
    Dev,
    Build,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dep {
    pub name: String,
    pub kind: DepKind,
}

/// A workspace member as the check sees it.
#[derive(Debug, Clone)]
pub struct Package {
    pub name: String,
    /// Absolute directory of the crate.
    pub dir: PathBuf,
    pub deps: Vec<Dep>,
}

/// Runs the check on the repository.
pub fn run(args: &[String]) -> ExitCode {
    if !args.is_empty() {
        eprintln!("check-boundaries: takes no arguments");
        return ExitCode::from(2);
    }
    let result = repo_root().and_then(|root| {
        let packages = load_packages(&root)?;
        Ok((packages.len(), check_workspace(&root, &packages)))
    });
    match result {
        Err(error) => {
            eprintln!("check-boundaries: {error}");
            ExitCode::FAILURE
        }
        Ok((count, violations)) if violations.is_empty() => {
            println!("check-boundaries: {count} crates respect the boundaries");
            ExitCode::SUCCESS
        }
        Ok((_, violations)) => {
            for violation in &violations {
                eprintln!("check-boundaries: {violation}");
            }
            eprintln!("check-boundaries: {} violation(s)", violations.len());
            ExitCode::FAILURE
        }
    }
}

/// Reads the workspace members and their declared dependencies from `cargo metadata`.
pub fn load_packages(root: &Path) -> Result<Vec<Package>, String> {
    let metadata = cargo_metadata(root)?;
    let mut packages = Vec::new();
    for package in metadata["packages"]
        .as_array()
        .ok_or("`cargo metadata` listed no packages")?
    {
        let name = package["name"].as_str().ok_or("a package has no name")?.to_string();
        let manifest = package["manifest_path"]
            .as_str()
            .ok_or("a package has no manifest path")?;
        let dir = Path::new(manifest)
            .parent()
            .ok_or("a manifest has no directory")?
            .to_path_buf();
        let mut deps = Vec::new();
        for dep in package["dependencies"].as_array().into_iter().flatten() {
            let kind = match dep["kind"].as_str() {
                Some("dev") => DepKind::Dev,
                Some("build") => DepKind::Build,
                _ => DepKind::Normal,
            };
            if let Some(name) = dep["name"].as_str() {
                deps.push(Dep {
                    name: name.to_string(),
                    kind,
                });
            }
        }
        packages.push(Package { name, dir, deps });
    }
    packages.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(packages)
}

/// Checks manifests and sources of every package.
pub fn check_workspace(root: &Path, packages: &[Package]) -> Vec<Violation> {
    let mut violations = Vec::new();
    for package in packages {
        violations.extend(check_manifest(root, package));
        violations.extend(check_sources(root, package));
    }
    violations
}

/// The path of a file below the repository root, with forward slashes. `cargo metadata` may spell the root
/// differently from the working directory (case or short names on Windows), so the plain prefix is tried first,
/// then the canonical paths, then the part from the `crates` or `xtask` directory on.
fn relative_path(root: &Path, path: &Path) -> String {
    if let Ok(relative) = path.strip_prefix(root) {
        return slash_path(relative);
    }
    if let (Ok(root), Ok(path)) = (root.canonicalize(), path.canonicalize())
        && let Ok(relative) = path.strip_prefix(&root)
    {
        return slash_path(relative);
    }
    let components: Vec<_> = path.components().collect();
    match components
        .iter()
        .rposition(|c| c.as_os_str() == "crates" || c.as_os_str() == "xtask")
    {
        Some(start) => components[start..]
            .iter()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/"),
        None => slash_path(path),
    }
}

fn manifest_path(root: &Path, package: &Package) -> String {
    format!("{}/Cargo.toml", relative_path(root, &package.dir))
}

/// Dependency edges, banned dependencies and lint inheritance.
pub fn check_manifest(root: &Path, package: &Package) -> Vec<Violation> {
    let path = manifest_path(root, package);
    let mut violations = Vec::new();
    let mut flag = |rule: &str, detail: String| {
        violations.push(Violation {
            rule: rule.to_string(),
            path: path.clone(),
            line: 0,
            detail,
        });
    };
    let position = |name: &str| EDGES.iter().position(|(n, _)| *n == name);
    let is_library = |name: &str| position(name).is_some();

    for dep in &package.deps {
        let internal = dep.name.starts_with("kordlet-");
        if package.name == "xtask" && internal {
            flag(
                "xtask-isolated",
                format!("xtask links no workspace crate (it depends on {})", dep.name),
            );
            continue;
        }
        if internal && dep.name == TESTKIT && dep.kind != DepKind::Dev && package.name != TESTKIT {
            flag(
                "testkit-dev-only",
                "kordlet-testkit is a dev-dependency only".to_string(),
            );
            continue;
        }
        if internal && dep.name == CLI {
            flag("edges", "no crate depends on the binary crate kordlet-cli".to_string());
            continue;
        }
        if !internal {
            if PURE.contains(&package.name.as_str())
                && dep.kind != DepKind::Dev
                && PURE_BANNED_DEPENDENCIES.contains(&dep.name.as_str())
            {
                flag(
                    "pure-no-dependency",
                    format!("the pure crate {} may not depend on {}", package.name, dep.name),
                );
            }
            if dep.name == "rusqlite" && !SQLITE_CRATES.contains(&package.name.as_str()) {
                flag(
                    "sqlite-only-in-four-crates",
                    format!("{} may not depend on rusqlite", package.name),
                );
            }
            continue;
        }
        if package.name == TESTKIT {
            continue; // the test kit may use any crate
        }
        if package.name == CLI {
            if dep.name != TESTKIT && !is_library(&dep.name) {
                flag(
                    "edges",
                    format!("kordlet-cli depends on the unknown crate {}", dep.name),
                );
            }
            continue;
        }
        let Some(own) = position(&package.name) else { continue };
        match dep.kind {
            DepKind::Normal | DepKind::Build => {
                if !EDGES[own].1.contains(&dep.name.as_str()) {
                    flag(
                        "edges",
                        format!(
                            "{} may not depend on {} (see the dependency order)",
                            package.name, dep.name
                        ),
                    );
                }
            }
            DepKind::Dev => {
                let left = position(&dep.name).is_some_and(|other| other < own);
                if dep.name != TESTKIT && !left {
                    flag(
                        "edges",
                        format!(
                            "{} may not use {} in its tests: only crates to its left",
                            package.name, dep.name
                        ),
                    );
                }
            }
        }
    }

    // Lints: everything inherits the workspace lints (which forbid unsafe) except the two crates that may use it.
    let manifest = std::fs::read_to_string(package.dir.join("Cargo.toml"))
        .ok()
        .and_then(|t| t.parse::<toml::Table>().ok());
    if let Some(manifest) = manifest {
        let inherits = manifest
            .get("lints")
            .and_then(|l| l.get("workspace"))
            .and_then(|w| w.as_bool())
            == Some(true);
        let forbids = manifest
            .get("lints")
            .and_then(|l| l.get("rust"))
            .and_then(|r| r.get("unsafe_code"))
            .and_then(|u| u.as_str())
            == Some("forbid");
        let may_use_unsafe = UNSAFE_CRATES.contains(&package.name.as_str());
        if !may_use_unsafe && !inherits {
            flag(
                "lints",
                "the manifest must contain `[lints] workspace = true` so that unsafe code is forbidden".to_string(),
            );
        }
        if may_use_unsafe && (inherits || forbids) {
            flag(
                "lints",
                "this crate may use unsafe code: it declares its own `[lints.rust]` instead of inheriting the ban"
                    .to_string(),
            );
        }
    }
    violations
}

fn in_scope(scope: Scope, crate_name: &str) -> bool {
    match scope {
        Scope::Only(names) => names.contains(&crate_name),
        Scope::AllExcept(names) => !names.contains(&crate_name),
    }
}

fn allowed(allow: &[&str], file: &str) -> bool {
    allow.iter().any(|entry| {
        if entry.ends_with('/') {
            file.starts_with(entry)
        } else {
            file == *entry
        }
    })
}

/// Scans every `.rs` file of a crate with the rules that apply to it.
pub fn check_sources(root: &Path, package: &Package) -> Vec<Violation> {
    let mut violations = Vec::new();
    let mut files = Vec::new();
    collect_rust_files(&package.dir, &mut files);
    files.sort();
    for file in files {
        let relative = relative_path(root, &file);
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        violations.extend(scan_source(&package.name, &relative, &text));
    }
    violations
}

fn collect_rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if path.is_dir() {
            if name != "target" && name != ".git" {
                collect_rust_files(&path, out);
            }
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Applies every rule to one source text. `relative` is the path with forward slashes, from the repository root.
pub fn scan_source(crate_name: &str, relative: &str, text: &str) -> Vec<Violation> {
    let rules: Vec<&Rule> = RULES
        .iter()
        .filter(|rule| in_scope(rule.scope, crate_name) && !allowed(rule.allow, relative))
        .collect();
    if rules.is_empty() {
        return Vec::new();
    }
    let tokens = lex(text);
    let paths = paths_of(&tokens);
    let mut violations = Vec::new();
    for rule in rules {
        if let Some(needs) = rule.needs
            && !paths.iter().any(|p| p.segments.starts_with_slice(needs))
        {
            continue;
        }
        for matcher in rule.matchers {
            for line in matches_of(matcher, &tokens, &paths) {
                let violation = Violation {
                    rule: rule.id.to_string(),
                    path: relative.to_string(),
                    line,
                    detail: rule.message.to_string(),
                };
                if !violations.contains(&violation) {
                    violations.push(violation);
                }
            }
        }
    }
    violations.sort_by(|a, b| (a.line, &a.rule).cmp(&(b.line, &b.rule)));
    violations
}

trait StartsWithSlice {
    fn starts_with_slice(&self, prefix: &[&str]) -> bool;
}

impl StartsWithSlice for Vec<String> {
    fn starts_with_slice(&self, prefix: &[&str]) -> bool {
        self.len() >= prefix.len() && self.iter().zip(prefix).all(|(a, b)| a == b)
    }
}

fn matches_of(matcher: &Matcher, tokens: &[Token], paths: &[PathHit]) -> Vec<usize> {
    match matcher {
        Matcher::Prefix(prefix) => paths
            .iter()
            .filter(|p| p.segments.starts_with_slice(prefix))
            .map(|p| p.line)
            .collect(),
        Matcher::Contains(window) => paths
            .iter()
            .filter(|p| {
                p.segments
                    .windows(window.len())
                    .any(|w| w.iter().zip(*window).all(|(a, b)| a == b))
            })
            .map(|p| p.line)
            .collect(),
        Matcher::Keyword(word) => tokens
            .iter()
            .filter(|t| matches!(&t.tok, Tok::Ident(name) if name == word))
            .map(|t| t.line)
            .collect(),
        Matcher::StringContains(text) => {
            let needle = text.to_lowercase();
            tokens
                .iter()
                .filter(|t| matches!(&t.tok, Tok::Str(s) if s.to_lowercase().contains(&needle)))
                .map(|t| t.line)
                .collect()
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// A small Rust lexer: enough to find paths, keywords and string literals without being fooled by comments.

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    Ident(String),
    /// `::`
    Sep,
    Str(String),
    Punct(char),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Token {
    tok: Tok,
    line: usize,
}

fn is_ident_start(c: char) -> bool {
    c == '_' || c.is_alphabetic()
}

fn is_ident_continue(c: char) -> bool {
    c == '_' || c.is_alphanumeric()
}

fn lex(source: &str) -> Vec<Token> {
    let chars: Vec<char> = source.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    let mut line = 1;
    let at = |i: usize| chars.get(i).copied();
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\n' => {
                line += 1;
                i += 1;
            }
            c if c.is_whitespace() => i += 1,
            '/' if at(i + 1) == Some('/') => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            '/' if at(i + 1) == Some('*') => {
                let mut depth = 1;
                i += 2;
                while i < chars.len() && depth > 0 {
                    if chars[i] == '/' && at(i + 1) == Some('*') {
                        depth += 1;
                        i += 2;
                    } else if chars[i] == '*' && at(i + 1) == Some('/') {
                        depth -= 1;
                        i += 2;
                    } else {
                        if chars[i] == '\n' {
                            line += 1;
                        }
                        i += 1;
                    }
                }
            }
            '"' => {
                let start_line = line;
                let (text, next, lines) = lex_string(&chars, i + 1);
                tokens.push(Token {
                    tok: Tok::Str(text),
                    line: start_line,
                });
                line += lines;
                i = next;
            }
            '\'' => {
                // A character literal, or a lifetime or label.
                if at(i + 1) == Some('\\') {
                    // Skip the quote, the backslash and the escaped character, then read to the closing quote.
                    i += 3;
                    while i < chars.len() && chars[i] != '\'' {
                        i += 1;
                    }
                    i += 1;
                } else if at(i + 2) == Some('\'') {
                    i += 3;
                } else {
                    tokens.push(Token {
                        tok: Tok::Punct('\''),
                        line,
                    });
                    i += 1;
                }
            }
            ':' if at(i + 1) == Some(':') => {
                tokens.push(Token { tok: Tok::Sep, line });
                i += 2;
            }
            c if is_ident_start(c) => {
                // Prefixes of byte, raw and byte-raw strings and of raw identifiers.
                if c == 'b' && at(i + 1) == Some('"') {
                    let start_line = line;
                    let (text, next, lines) = lex_string(&chars, i + 2);
                    tokens.push(Token {
                        tok: Tok::Str(text),
                        line: start_line,
                    });
                    line += lines;
                    i = next;
                    continue;
                }
                if c == 'b' && at(i + 1) == Some('\'') {
                    i += 2;
                    while i < chars.len() && chars[i] != '\'' {
                        if chars[i] == '\\' {
                            i += 1;
                        }
                        i += 1;
                    }
                    i += 1;
                    continue;
                }
                let raw_at = if c == 'r' {
                    Some(i + 1)
                } else if c == 'b' && at(i + 1) == Some('r') {
                    Some(i + 2)
                } else {
                    None
                };
                if let Some(mut j) = raw_at {
                    let mut hashes = 0;
                    while at(j) == Some('#') {
                        hashes += 1;
                        j += 1;
                    }
                    if at(j) == Some('"') {
                        let start_line = line;
                        let (text, next, lines) = lex_raw_string(&chars, j + 1, hashes);
                        tokens.push(Token {
                            tok: Tok::Str(text),
                            line: start_line,
                        });
                        line += lines;
                        i = next;
                        continue;
                    }
                    if c == 'r' && hashes == 1 && at(j).is_some_and(is_ident_start) {
                        // A raw identifier such as `r#type`.
                        let start = j;
                        while at(j).is_some_and(is_ident_continue) {
                            j += 1;
                        }
                        tokens.push(Token {
                            tok: Tok::Ident(chars[start..j].iter().collect()),
                            line,
                        });
                        i = j;
                        continue;
                    }
                }
                let start = i;
                while at(i).is_some_and(is_ident_continue) {
                    i += 1;
                }
                tokens.push(Token {
                    tok: Tok::Ident(chars[start..i].iter().collect()),
                    line,
                });
            }
            c if c.is_ascii_digit() => {
                while at(i).is_some_and(|c| c.is_alphanumeric() || c == '_') {
                    i += 1;
                }
            }
            other => {
                tokens.push(Token {
                    tok: Tok::Punct(other),
                    line,
                });
                i += 1;
            }
        }
    }
    tokens
}

/// Reads a string body starting after the opening quote; returns the text, the index after the closing quote and
/// the number of newlines inside.
fn lex_string(chars: &[char], mut i: usize) -> (String, usize, usize) {
    let mut text = String::new();
    let mut lines = 0;
    while i < chars.len() {
        match chars[i] {
            '"' => return (text, i + 1, lines),
            '\\' => {
                if chars.get(i + 1) == Some(&'\n') {
                    lines += 1;
                }
                if let Some(next) = chars.get(i + 1) {
                    text.push(*next);
                }
                i += 2;
            }
            c => {
                if c == '\n' {
                    lines += 1;
                }
                text.push(c);
                i += 1;
            }
        }
    }
    (text, i, lines)
}

fn lex_raw_string(chars: &[char], mut i: usize, hashes: usize) -> (String, usize, usize) {
    let mut text = String::new();
    let mut lines = 0;
    while i < chars.len() {
        if chars[i] == '"' && (0..hashes).all(|k| chars.get(i + 1 + k) == Some(&'#')) {
            return (text, i + 1 + hashes, lines);
        }
        if chars[i] == '\n' {
            lines += 1;
        }
        text.push(chars[i]);
        i += 1;
    }
    (text, i, lines)
}

/// A path as written in code or named by a `use` tree.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PathHit {
    segments: Vec<String>,
    line: usize,
}

/// Every path in the token stream: the paths of expanded `use` trees and every `a::b::c` chain elsewhere.
fn paths_of(tokens: &[Token]) -> Vec<PathHit> {
    let mut hits = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let token = &tokens[i];
        let preceded_by_path_or_dot = i > 0 && matches!(&tokens[i - 1].tok, Tok::Sep | Tok::Punct('.'));
        match &token.tok {
            Tok::Ident(word) if word == "use" && !preceded_by_path_or_dot => {
                let mut pos = i + 1;
                let mut expanded = Vec::new();
                expand_use(tokens, &mut pos, &[], &mut expanded);
                for segments in expanded {
                    hits.push(PathHit {
                        segments,
                        line: token.line,
                    });
                }
                while pos < tokens.len() && tokens[pos].tok != Tok::Punct(';') {
                    pos += 1;
                }
                i = pos + 1;
            }
            Tok::Ident(first) if !preceded_by_path_or_dot => {
                let mut segments = vec![first.clone()];
                let mut j = i + 1;
                while j + 1 < tokens.len() && tokens[j].tok == Tok::Sep {
                    match &tokens[j + 1].tok {
                        Tok::Ident(next) => {
                            segments.push(next.clone());
                            j += 2;
                        }
                        _ => break,
                    }
                }
                hits.push(PathHit {
                    segments,
                    line: token.line,
                });
                i = j;
            }
            Tok::Sep if !matches!(i.checked_sub(1).map(|k| &tokens[k].tok), Some(Tok::Ident(_))) => {
                // A global path such as `::tokio::net`: read the chain that follows as a path of its own.
                let mut segments = Vec::new();
                let mut j = i + 1;
                while let Some(Tok::Ident(next)) = tokens.get(j).map(|t| &t.tok) {
                    segments.push(next.clone());
                    if tokens.get(j + 1).map(|t| &t.tok) == Some(&Tok::Sep) {
                        j += 2;
                    } else {
                        j += 1;
                        break;
                    }
                }
                if !segments.is_empty() {
                    hits.push(PathHit {
                        segments,
                        line: token.line,
                    });
                }
                i = j.max(i + 1);
            }
            _ => i += 1,
        }
    }
    hits
}

/// Expands one use tree into full paths. `pos` is left after the tree.
fn expand_use(tokens: &[Token], pos: &mut usize, prefix: &[String], out: &mut Vec<Vec<String>>) {
    let mut path: Vec<String> = prefix.to_vec();
    if tokens.get(*pos).map(|t| &t.tok) == Some(&Tok::Sep) {
        *pos += 1;
    }
    loop {
        match tokens.get(*pos).map(|t| &t.tok) {
            Some(Tok::Ident(name)) => {
                path.push(name.clone());
                *pos += 1;
                if tokens.get(*pos).map(|t| &t.tok) == Some(&Tok::Sep) {
                    *pos += 1;
                    continue;
                }
                break;
            }
            Some(Tok::Punct('*')) => {
                path.push("*".to_string());
                *pos += 1;
                break;
            }
            Some(Tok::Punct('{')) => {
                *pos += 1;
                loop {
                    expand_use(tokens, pos, &path, out);
                    match tokens.get(*pos).map(|t| &t.tok) {
                        Some(Tok::Punct(',')) => *pos += 1,
                        Some(Tok::Punct('}')) => {
                            *pos += 1;
                            break;
                        }
                        _ => break,
                    }
                    if tokens.get(*pos).map(|t| &t.tok) == Some(&Tok::Punct('}')) {
                        *pos += 1;
                        break;
                    }
                }
                return;
            }
            _ => return,
        }
    }
    // `as name`
    if matches!(tokens.get(*pos).map(|t| &t.tok), Some(Tok::Ident(word)) if word == "as") {
        *pos += 2;
    }
    if path.last().is_some_and(|last| last == "self") {
        path.pop();
    }
    if !path.is_empty() {
        out.push(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TempDir;

    /// A fixture workspace on disk: crates with a manifest that inherits the workspace lints and one source file.
    fn workspace(files: &[(&str, &str)]) -> (TempDir, Vec<Package>) {
        let dir = TempDir::new("boundaries");
        let mut names = Vec::new();
        for (crate_name, source) in files {
            let lints = if UNSAFE_CRATES.contains(crate_name) {
                "[lints.rust]\nunsafe_code = \"allow\"\n"
            } else {
                "[lints]\nworkspace = true\n"
            };
            dir.write(
                &format!("crates/{crate_name}/Cargo.toml"),
                &format!("[package]\nname = \"{crate_name}\"\n{lints}"),
            );
            dir.write(&format!("crates/{crate_name}/src/lib.rs"), source);
            names.push(*crate_name);
        }
        let packages = names
            .into_iter()
            .map(|name| Package {
                name: name.to_string(),
                dir: dir.path().join("crates").join(name),
                deps: Vec::new(),
            })
            .collect();
        (dir, packages)
    }

    fn rules_hit(files: &[(&str, &str)]) -> Vec<String> {
        let (dir, packages) = workspace(files);
        check_workspace(dir.path(), &packages)
            .into_iter()
            .map(|v| v.rule)
            .collect()
    }

    #[test]
    fn a_planted_tokio_import_in_the_domain_fails() {
        let hits = rules_hit(&[("kordlet-domain", "use tokio::sync::mpsc;\n")]);
        assert_eq!(hits, ["pure-no-tokio"]);
    }

    #[test]
    fn a_planted_listener_in_the_api_fails() {
        let source = "fn serve() { let _l = std::net::TcpListener::bind(\"127.0.0.1:0\"); }\n";
        let hits = rules_hit(&[("kordlet-api", source)]);
        assert!(hits.contains(&"sockets-only-in-net".to_string()), "{hits:?}");
    }

    #[test]
    fn a_bind_through_an_imported_type_fails_too() {
        let source = "use std::net::*;\nfn serve() { let _ = TcpListener::bind(\"x\"); }\n";
        let hits = rules_hit(&[("kordlet-hub", source)]);
        assert_eq!(hits, ["sockets-only-in-net"]);
    }

    #[test]
    fn a_planted_connection_open_in_memory_fails() {
        let source = "fn open() { let _c = rusqlite::Connection::open(\"x.db\"); }\n";
        let hits = rules_hit(&[("kordlet-memory", source)]);
        assert_eq!(hits, ["sqlite-open-only-in-db"]);
    }

    #[test]
    fn naming_rusqlite_types_is_fine_where_it_is_allowed_but_opening_is_not() {
        let source = "use rusqlite::Connection;\nfn f(c: &Connection) {}\n";
        assert!(rules_hit(&[("kordlet-eval", source)]).is_empty());
        let opens = "use rusqlite::Connection;\nfn f() { let _ = Connection::open_in_memory(); }\n";
        assert_eq!(rules_hit(&[("kordlet-eval", opens)]), ["sqlite-open-only-in-db"]);
    }

    #[test]
    fn the_journal_may_open_connections_only_in_db() {
        let source = "fn f() { let _ = rusqlite::Connection::open(\"x\"); }\n";
        assert_eq!(
            scan_source("kordlet-journal", "crates/kordlet-journal/src/chain.rs", source).len(),
            1
        );
        assert!(scan_source("kordlet-journal", "crates/kordlet-journal/src/db.rs", source).is_empty());
    }

    #[test]
    fn rusqlite_outside_its_four_crates_fails() {
        let hits = rules_hit(&[("kordlet-kit", "use rusqlite::Row;\n")]);
        assert_eq!(hits, ["sqlite-only-in-four-crates"]);
    }

    #[test]
    fn grouped_use_trees_are_expanded() {
        let hits = rules_hit(&[(
            "kordlet-types",
            "use std::{io, fs};\nuse std::{self, collections::{HashMap as Map}};\n",
        )]);
        assert_eq!(hits, ["pure-no-filesystem"]);
    }

    #[test]
    fn address_types_are_values_everywhere() {
        let source = "use std::net::{IpAddr, SocketAddr};\nfn f(_: SocketAddr, _: IpAddr) {}\n";
        assert!(rules_hit(&[("kordlet-types", source), ("kordlet-api", source)]).is_empty());
    }

    #[test]
    fn the_pure_crates_read_no_clock_and_no_entropy() {
        let hits = rules_hit(&[(
            "kordlet-domain",
            "fn f() { let _ = std::time::SystemTime::now(); let _ = Instant::now(); }\n",
        )]);
        assert!(hits.iter().all(|h| h == "pure-no-clock"), "{hits:?}");
        assert!(!hits.is_empty());
        assert!(rules_hit(&[("kordlet-types", "use std::time::Duration;\nfn f(_: Duration) {}\n")]).is_empty());
    }

    #[test]
    fn comments_and_strings_never_match() {
        let source = "// use tokio::sync::mpsc;\n/* std::fs::read(\"x\") /* nested unsafe */ */\n\
                      const S: &str = \"tokio::net::TcpListener::bind\";\nconst R: &str = r#\"unsafe { }\"#;\n\
                      const B: &[u8] = b\"std::fs\";\nfn f<'a>(c: char, _: &'a str) { let _ = '\\''; let _ = 'x'; }\n";
        assert!(rules_hit(&[("kordlet-domain", source)]).is_empty());
    }

    #[test]
    fn unsafe_is_only_allowed_in_proc_and_secrets() {
        let source = "fn f() { unsafe { std::hint::unreachable_unchecked() } }\n";
        assert_eq!(
            rules_hit(&[("kordlet-worker", source)]),
            ["unsafe-only-in-proc-and-secrets"]
        );
        assert!(rules_hit(&[("kordlet-proc", source), ("kordlet-secrets", source)]).is_empty());
    }

    #[test]
    fn grants_are_issued_only_where_the_plan_allows() {
        let source = "fn f() { let _ = LiveGrant::issue(\"x\"); }\n";
        assert_eq!(
            scan_source("kordlet-api", "crates/kordlet-api/src/server.rs", source).len(),
            1
        );
        assert!(scan_source("kordlet-cli", "crates/kordlet-cli/src/fx.rs", source).is_empty());
        assert!(scan_source("kordlet-cli", "crates/kordlet-cli/src/owner/status.rs", source).is_empty());
        assert!(scan_source("kordlet-testkit", "crates/kordlet-testkit/src/sut.rs", source).is_empty());
        assert_eq!(
            scan_source("kordlet-cli", "crates/kordlet-cli/src/config.rs", source).len(),
            1
        );
    }

    #[test]
    fn the_fake_cli_binaries_may_listen_themselves() {
        let source = "fn main() { let _ = std::net::TcpListener::bind(\"127.0.0.1:0\"); }\n";
        assert!(
            scan_source(
                "kordlet-testkit",
                "crates/kordlet-testkit/src/bin/fake-claude.rs",
                source
            )
            .is_empty()
        );
        assert!(!scan_source("kordlet-testkit", "crates/kordlet-testkit/src/trap.rs", source).is_empty());
    }

    #[test]
    fn a_rule_can_match_string_literals() {
        const PROVIDER_RULE: Rule = Rule {
            id: "provider-literals",
            scope: Scope::AllExcept(&[]),
            matchers: &[Matcher::StringContains("some-provider")],
            allow: &[],
            needs: None,
            message: "provider literals live in one place",
        };
        let tokens = lex("const P: &str = \"Some-Provider\";\n// some-provider\n");
        assert_eq!(matches_of(&PROVIDER_RULE.matchers[0], &tokens, &[]), vec![1]);
    }

    #[test]
    fn paths_are_relative_to_the_root_even_when_the_root_is_spelled_differently() {
        let file = Path::new("/work/repo/crates/kordlet-cli/src/fx.rs");
        assert_eq!(
            relative_path(Path::new("/work/repo"), file),
            "crates/kordlet-cli/src/fx.rs"
        );
        // A root that is not a prefix of the file (another spelling of the same place).
        assert_eq!(
            relative_path(Path::new("/WORK/REPO"), file),
            "crates/kordlet-cli/src/fx.rs"
        );
        assert_eq!(
            relative_path(Path::new("/work/repo"), Path::new("/work/repo/xtask/src/ci.rs")),
            "xtask/src/ci.rs"
        );
    }

    #[test]
    fn global_paths_and_raw_identifiers_are_read() {
        let global = "fn f() { let _ = ::tokio::runtime::Handle::current(); }\n";
        assert_eq!(rules_hit(&[("kordlet-domain", global)]), ["pure-no-tokio"]);
        // `r#type` is an identifier and not the start of a raw string.
        let raw = "struct S { r#type: u8 }\nfn f(s: S) -> u8 { s.r#type }\n";
        assert!(rules_hit(&[("kordlet-domain", raw)]).is_empty());
    }

    #[test]
    fn an_escaped_quote_character_does_not_swallow_the_code_after_it() {
        let escaped = "fn f() -> char { '\\'' }\nuse tokio::time;\n";
        assert_eq!(rules_hit(&[("kordlet-domain", escaped)]), ["pure-no-tokio"]);
        let lifetimes = "fn f<'a>(x: &'a str) -> &'a str { x }\nuse tokio::time;\n";
        assert_eq!(rules_hit(&[("kordlet-domain", lifetimes)]), ["pure-no-tokio"]);
    }

    #[test]
    fn line_numbers_follow_the_source() {
        let violations = scan_source(
            "kordlet-domain",
            "crates/kordlet-domain/src/x.rs",
            "fn a() {}\n\n/* two\nlines */\nuse tokio::time;\n",
        );
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].line, 5);
    }

    fn package(name: &str, deps: &[(&str, DepKind)]) -> Package {
        Package {
            name: name.to_string(),
            dir: PathBuf::from("/nowhere").join(name),
            deps: deps
                .iter()
                .map(|(n, k)| Dep {
                    name: n.to_string(),
                    kind: *k,
                })
                .collect(),
        }
    }

    fn manifest_rules(package: &Package) -> Vec<String> {
        check_manifest(Path::new("/nowhere"), package)
            .into_iter()
            .map(|v| v.rule)
            .collect()
    }

    #[test]
    fn the_dependency_edges_follow_the_order() {
        use DepKind::*;
        assert!(manifest_rules(&package("kordlet-domain", &[("kordlet-types", Normal)])).is_empty());
        assert_eq!(
            manifest_rules(&package("kordlet-domain", &[("kordlet-net", Normal)])),
            ["edges"]
        );
        assert_eq!(
            manifest_rules(&package("kordlet-types", &[("kordlet-domain", Normal)])),
            ["edges"]
        );
        // A package may not skip the order: the journal may use proc but not net.
        assert_eq!(
            manifest_rules(&package("kordlet-journal", &[("kordlet-net", Normal)])),
            ["edges"]
        );
        // Tests may use any crate to the left and the test kit.
        assert!(
            manifest_rules(&package(
                "kordlet-journal",
                &[("kordlet-testkit", Dev), ("kordlet-types", Dev)]
            ))
            .is_empty()
        );
        assert_eq!(
            manifest_rules(&package("kordlet-journal", &[("kordlet-api", Dev)])),
            ["edges"]
        );
    }

    #[test]
    fn the_test_kit_is_a_dev_dependency_only() {
        use DepKind::*;
        assert_eq!(
            manifest_rules(&package("kordlet-api", &[("kordlet-testkit", Normal)])),
            ["testkit-dev-only"]
        );
        assert_eq!(
            manifest_rules(&package("kordlet-cli", &[("kordlet-testkit", Build)])),
            ["testkit-dev-only"]
        );
        assert!(
            manifest_rules(&package(
                "kordlet-cli",
                &[("kordlet-testkit", Dev), ("kordlet-api", Normal)]
            ))
            .is_empty()
        );
        assert!(
            manifest_rules(&package(
                "kordlet-testkit",
                &[("kordlet-api", Normal), ("kordlet-controller", Normal)]
            ))
            .is_empty()
        );
    }

    #[test]
    fn nothing_depends_on_the_binary_and_xtask_links_nothing() {
        use DepKind::*;
        assert_eq!(
            manifest_rules(&package("kordlet-api", &[("kordlet-cli", Normal)])),
            ["edges"]
        );
        assert_eq!(
            manifest_rules(&package("xtask", &[("kordlet-types", Normal)])),
            ["xtask-isolated"]
        );
    }

    #[test]
    fn the_pure_crates_cannot_depend_on_runtime_or_system_crates() {
        use DepKind::*;
        assert_eq!(
            manifest_rules(&package("kordlet-types", &[("tokio", Normal)])),
            ["pure-no-dependency"]
        );
        assert_eq!(
            manifest_rules(&package("kordlet-domain", &[("libc", Build)])),
            ["pure-no-dependency"]
        );
        assert!(manifest_rules(&package("kordlet-domain", &[("serde", Normal), ("proptest", Dev)])).is_empty());
    }

    #[test]
    fn rusqlite_is_declared_only_in_four_crates() {
        use DepKind::*;
        assert_eq!(
            manifest_rules(&package("kordlet-api", &[("rusqlite", Normal)])),
            ["sqlite-only-in-four-crates"]
        );
        assert!(manifest_rules(&package("kordlet-journal", &[("rusqlite", Normal)])).is_empty());
        assert!(manifest_rules(&package("kordlet-compat-v1", &[("rusqlite", Normal)])).is_empty());
    }

    #[test]
    fn lints_must_forbid_unsafe_except_in_the_two_crates() {
        let dir = TempDir::new("boundaries-lints");
        let write = |name: &str, lints: &str| {
            dir.write(
                &format!("crates/{name}/Cargo.toml"),
                &format!("[package]\nname = \"{name}\"\n{lints}"),
            );
            Package {
                name: name.to_string(),
                dir: dir.path().join("crates").join(name),
                deps: Vec::new(),
            }
        };
        let rules = |p: &Package| {
            check_manifest(dir.path(), p)
                .into_iter()
                .map(|v| v.rule)
                .collect::<Vec<_>>()
        };
        assert!(rules(&write("kordlet-api", "[lints]\nworkspace = true\n")).is_empty());
        assert_eq!(rules(&write("kordlet-hub", "")), ["lints"]);
        assert_eq!(
            rules(&write("kordlet-sim", "[lints.rust]\nunsafe_code = \"allow\"\n")),
            ["lints"]
        );
        assert!(rules(&write("kordlet-proc", "[lints.rust]\nunsafe_code = \"allow\"\n")).is_empty());
        assert_eq!(
            rules(&write("kordlet-secrets", "[lints]\nworkspace = true\n")),
            ["lints"]
        );
    }

    #[test]
    fn the_edge_table_names_only_crates_to_the_left() {
        for (own, (name, allowed)) in EDGES.iter().enumerate() {
            for dep in *allowed {
                let position = EDGES
                    .iter()
                    .position(|(n, _)| n == dep)
                    .unwrap_or_else(|| panic!("{dep} is not in the order"));
                assert!(position < own, "{name} may depend on {dep}, which is not to its left");
            }
        }
    }

    #[test]
    fn this_repository_respects_its_boundaries() {
        let root = repo_root().expect("the tests run inside the repository");
        let packages = load_packages(&root).expect("cargo metadata works in the repository");
        let violations = check_workspace(&root, &packages);
        assert!(
            violations.is_empty(),
            "{}",
            violations.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("\n")
        );
    }
}
