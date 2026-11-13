//! `cargo xtask dist`: builds the release artifacts for the five targets of `packaging/build/targets.toml`.
//!
//! ```text
//! cargo xtask dist [--targets all|<triple>[,<triple>...]] [--spike] [--fallback] [--dry-run] [--out <dir>]
//!                   [--channel staging|fleet --version <v> --sequence <n> [--min-launcher <v>] [--builder <id>]]
//! cargo xtask dist --check-static <file>...
//! ```
//!
//! **Release builds (P3-04).** Every build is reproducible: `SOURCE_DATE_EPOCH` is the commit's time, paths of the
//! checkout and the toolchain are remapped, incremental compilation is off. A release binary must not contain the
//! marker of the `test-clock` feature. macOS artifacts are code-signed with the stable identity named by the private
//! environment variable `KORDLET_CODESIGN_IDENTITY` when it is set. With `--channel`, `--version` and `--sequence`,
//! `dist` also writes the unsigned `release.json` (the manifest the controller's custody signs) and
//! `attestation.json` (commit, branch, toolchain, the builder's id, whether `cargo xtask ci` passed on that clean
//! commit, and every hash). `dist` signs nothing and reads no key: the build machine runs agent sessions, so signing
//! happens only in custody (`kordlet_controller::release`). The independent rebuild is the same command on another
//! machine with another `--builder`; its `attestation.json` is the second set of hashes the controller compares.
//!
//! A triple in `--targets` is either a primary triple of the target file or a target's fallback triple, which selects
//! that fallback build; `--fallback` switches every selected target that has a fallback. Before building, `dist`
//! checks that each needed rustup target and build tool is installed and names the command that installs it.
//!
//! For each target it builds the release package (`-p kordlet-cli`, never `--workspace`) or, with `--spike`, the
//! platform spike from its own manifest; copies the binary to `<out>/<binary>-<triple>[.exe]`; requires the targets
//! marked `static` to be statically linked ELF files; and writes `SHA256SUMS` over the artifacts, sorted by name.
//! `--dry-run` prints the artifacts and the commands that would build them and builds nothing. `--check-static` checks
//! ELF files that already exist and exits 1 when one is not static.
//!
//! Cargo writes into `$CARGO_TARGET_DIR` when it is set, otherwise `target/` (with `spike/` below it for the spike).
//! The output directory defaults to `<that>/dist` (`<that>/dist/spike` with `--spike`). Artifacts of earlier runs
//! that this run did not build are removed from it, so `SHA256SUMS` always covers exactly the files beside it. The old
//! `SHA256SUMS` is removed before the first build, so a run that fails part way leaves no checksum list at all.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use sha2::{Digest, Sha256};

use crate::{cargo, repo_root, run_capture, run_inherit};

/// The usage text printed by `--help`.
pub const USAGE: &str = "\
usage: cargo xtask dist [--targets all|<triple>[,<triple>...]] [--spike] [--fallback] [--dry-run] [--out <dir>]
       cargo xtask dist --check-static <file>...

  --targets       the targets to build (default: all five of packaging/build/targets.toml); a fallback triple
                  selects that target's fallback build
  --spike         build the platform spike from its own manifest instead of the release package
  --fallback      use the fallback triple and builder of every selected target that has one
  --dry-run       print the artifacts and the build commands, build nothing
  --out <dir>     where the artifacts and SHA256SUMS go (default: <target dir>/dist[/spike])
  --check-static  check that existing files are statically linked ELF files; exit 1 when one is not
  --channel       staging or fleet: also write the unsigned release.json and attestation.json
  --version       the release version (with --channel)
  --sequence      the release sequence, which only rises (with --channel)
  --min-launcher  the oldest launcher that may run the release (default: 0.0.0, any launcher)
  --builder       this builder's id in the attestation (default: the host name)
";

/// The marker only a build with the `test-clock` feature contains (`kordlet-cli/src/controller.rs`).
pub const TEST_CLOCK_MARKER: &[u8] = b"kordlet_test_clock";
/// The private variable that names the macOS code-signing identity.
pub const CODESIGN_ENV: &str = "KORDLET_CODESIGN_IDENTITY";
/// The worker protocols a release speaks.
pub const PROTOCOLS: [u32; 1] = [1];

/// Where the target list lives, relative to the repository root.
pub const TARGETS_FILE: &str = "packaging/build/targets.toml";

/// How a target is built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Builder {
    /// `cargo build` with the installed rustup target and the host linker.
    Cargo,
    /// `cargo zigbuild`: zig as the C compiler and the linker.
    Zigbuild,
    /// `cargo xwin` on an MSVC target.
    Xwin,
}

impl Builder {
    fn parse(text: &str) -> Result<Builder, String> {
        match text {
            "cargo" => Ok(Builder::Cargo),
            "zigbuild" => Ok(Builder::Zigbuild),
            "xwin" => Ok(Builder::Xwin),
            other => Err(format!("unknown builder `{other}` (expected cargo, zigbuild or xwin)")),
        }
    }

    /// The cargo subcommand, after `cargo`.
    fn subcommand(self) -> &'static [&'static str] {
        match self {
            Builder::Cargo => &["build"],
            Builder::Zigbuild => &["zigbuild"],
            Builder::Xwin => &["xwin", "build"],
        }
    }
}

/// One release target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub triple: String,
    pub builder: Builder,
    pub static_elf: bool,
    pub used_by: String,
    pub fallback: Option<(String, Builder)>,
}

/// The parsed target file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Targets {
    pub package: String,
    pub binary: String,
    pub spike_manifest: String,
    pub spike_binary: String,
    pub targets: Vec<Target>,
}

/// Parses `packaging/build/targets.toml`.
pub fn parse_targets(text: &str) -> Result<Targets, String> {
    let table: toml::Table = text
        .parse()
        .map_err(|e| format!("{TARGETS_FILE} is not valid TOML: {e}"))?;
    let string = |t: &toml::Table, key: &str, what: &str| -> Result<String, String> {
        t.get(key)
            .and_then(toml::Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| format!("{TARGETS_FILE}: {what} has no string `{key}`"))
    };
    let entries = table
        .get("target")
        .and_then(toml::Value::as_array)
        .ok_or_else(|| format!("{TARGETS_FILE}: no [[target]] entries"))?;
    let mut targets = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let what = format!("target {}", index + 1);
        let t = entry
            .as_table()
            .ok_or_else(|| format!("{TARGETS_FILE}: {what} is not a table"))?;
        let triple = string(t, "triple", &what)?;
        let builder =
            Builder::parse(&string(t, "builder", &what)?).map_err(|e| format!("{TARGETS_FILE}: {triple}: {e}"))?;
        let static_elf = t
            .get("static")
            .and_then(toml::Value::as_bool)
            .ok_or_else(|| format!("{TARGETS_FILE}: {triple} has no boolean `static`"))?;
        let fallback = match t.get("fallback") {
            None => None,
            Some(value) => {
                let f = value
                    .as_table()
                    .ok_or_else(|| format!("{TARGETS_FILE}: {triple}: `fallback` is not a table"))?;
                let what = format!("the fallback of {triple}");
                Some((
                    string(f, "triple", &what)?,
                    Builder::parse(&string(f, "builder", &what)?)?,
                ))
            }
        };
        if targets.iter().any(|known: &Target| known.triple == triple) {
            return Err(format!("{TARGETS_FILE}: {triple} is listed twice"));
        }
        targets.push(Target {
            used_by: t
                .get("used_by")
                .and_then(toml::Value::as_str)
                .unwrap_or_default()
                .to_string(),
            triple,
            builder,
            static_elf,
            fallback,
        });
    }
    Ok(Targets {
        package: string(&table, "package", "the file")?,
        binary: string(&table, "binary", "the file")?,
        spike_manifest: string(&table, "spike_manifest", "the file")?,
        spike_binary: string(&table, "spike_binary", "the file")?,
        targets,
    })
}

/// The command-line options.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Options {
    /// `None` means all targets.
    pub targets: Option<Vec<String>>,
    pub spike: bool,
    pub fallback: bool,
    pub dry_run: bool,
    pub out: Option<PathBuf>,
    /// Files to check with `--check-static`; when set, nothing is built.
    pub check_static: Vec<PathBuf>,
    /// `--help`: print the usage and do nothing else.
    pub help: bool,
    /// `staging` or `fleet`: write `release.json` and `attestation.json`.
    pub channel: Option<String>,
    pub version: Option<String>,
    pub sequence: Option<u64>,
    pub min_launcher: Option<String>,
    pub builder: Option<String>,
}

/// Parses the arguments after `dist`.
pub fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut options = Options::default();
    let mut iter = args.iter();
    let mut checking = false;
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--targets" => {
                let value = iter
                    .next()
                    .ok_or("--targets needs `all` or a comma-separated list of triples")?;
                options.targets = if value == "all" {
                    None
                } else {
                    let list: Vec<String> = value
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect();
                    if list.is_empty() {
                        return Err("--targets needs at least one triple".to_string());
                    }
                    let mut unique: Vec<String> = Vec::with_capacity(list.len());
                    for triple in list {
                        if !unique.contains(&triple) {
                            unique.push(triple);
                        }
                    }
                    let list = unique;
                    Some(list)
                };
            }
            "--spike" => options.spike = true,
            "--fallback" => options.fallback = true,
            "--dry-run" => options.dry_run = true,
            "--out" => options.out = Some(PathBuf::from(iter.next().ok_or("--out needs a directory")?)),
            "--check-static" => checking = true,
            "--channel" => {
                let channel = iter.next().ok_or("--channel needs staging or fleet")?;
                if channel != "staging" && channel != "fleet" {
                    return Err("--channel needs staging or fleet".to_string());
                }
                options.channel = Some(channel.clone());
            }
            "--version" => options.version = Some(iter.next().ok_or("--version needs a version")?.clone()),
            "--sequence" => {
                let n = iter.next().ok_or("--sequence needs a number")?;
                options.sequence = Some(n.parse().map_err(|_| format!("--sequence `{n}` is not a number"))?);
            }
            "--min-launcher" => {
                options.min_launcher = Some(iter.next().ok_or("--min-launcher needs a version")?.clone())
            }
            "--builder" => options.builder = Some(iter.next().ok_or("--builder needs an id")?.clone()),
            "--help" | "-h" => options.help = true,
            other if checking && !other.starts_with("--") => options.check_static.push(PathBuf::from(other)),
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    if checking && options.check_static.is_empty() {
        return Err("--check-static needs at least one file".to_string());
    }
    if options.channel.is_some()
        && (options.spike || (!options.dry_run && (options.version.is_none() || options.sequence.is_none())))
    {
        return Err("--channel needs --version and --sequence, and no --spike".to_string());
    }
    Ok(options)
}

/// One artifact to build: the build command and where the binary lands.
#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    pub triple: String,
    pub builder: Builder,
    pub static_elf: bool,
    /// The cargo arguments after `cargo`.
    pub args: Vec<String>,
    /// The binary cargo writes.
    pub built: PathBuf,
    /// The artifact name inside the output directory.
    pub artifact: String,
}

/// The cargo target directory: `$CARGO_TARGET_DIR` when set, otherwise `<root>/target`.
pub fn cargo_target_dir(root: &Path) -> PathBuf {
    match std::env::var_os("CARGO_TARGET_DIR") {
        Some(dir) if !dir.is_empty() => {
            let dir = PathBuf::from(dir);
            if dir.is_absolute() { dir } else { root.join(dir) }
        }
        _ => root.join("target"),
    }
}

/// Plans the builds for the selected targets. `cargo_target` is the cargo target directory (see `cargo_target_dir`).
pub fn plan(root: &Path, cargo_target: &Path, targets: &Targets, options: &Options) -> Result<Vec<Plan>, String> {
    // Each selected target with the build it gets: the primary one, or its fallback when the fallback triple was
    // asked for by name or `--fallback` was given.
    let mut selected: Vec<(&Target, bool)> = Vec::new();
    match &options.targets {
        None => selected.extend(targets.targets.iter().map(|t| (t, options.fallback))),
        Some(list) => {
            for triple in list {
                let (target, by_fallback) = targets
                    .targets
                    .iter()
                    .find_map(|t| {
                        if &t.triple == triple {
                            Some((t, false))
                        } else if t.fallback.as_ref().is_some_and(|(f, _)| f == triple) {
                            Some((t, true))
                        } else {
                            None
                        }
                    })
                    .ok_or_else(|| format!("`{triple}` is not a target in {TARGETS_FILE}"))?;
                let use_fallback = by_fallback || options.fallback;
                if selected
                    .iter()
                    .any(|(t, f)| t.triple == target.triple && *f == use_fallback)
                {
                    continue;
                }
                selected.push((target, use_fallback));
            }
        }
    }
    let target_dir = if options.spike {
        cargo_target.join("spike")
    } else {
        cargo_target.to_path_buf()
    };
    let binary = if options.spike {
        &targets.spike_binary
    } else {
        &targets.binary
    };
    let mut plans = Vec::new();
    for (target, use_fallback) in selected {
        let (triple, builder) = match (&target.fallback, use_fallback) {
            (Some((triple, builder)), true) => (triple.clone(), *builder),
            _ => (target.triple.clone(), target.builder),
        };
        let mut args: Vec<String> = builder.subcommand().iter().map(|s| s.to_string()).collect();
        args.extend(["--release", "--locked", "--target"].map(String::from));
        args.push(triple.clone());
        args.push("--target-dir".to_string());
        args.push(target_dir.to_string_lossy().into_owned());
        if options.spike {
            args.push("--manifest-path".to_string());
            args.push(root.join(&targets.spike_manifest).to_string_lossy().into_owned());
        } else {
            args.push("-p".to_string());
            args.push(targets.package.clone());
            args.push("--bin".to_string());
            args.push(binary.clone());
        }
        let exe = if triple.contains("windows") { ".exe" } else { "" };
        plans.push(Plan {
            built: target_dir.join(&triple).join("release").join(format!("{binary}{exe}")),
            artifact: format!("{binary}-{triple}{exe}"),
            triple,
            builder,
            static_elf: target.static_elf,
            args,
        });
    }
    Ok(plans)
}

/// Runs `cargo xtask dist`.
pub fn run(args: &[String]) -> ExitCode {
    match run_inner(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("dist: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run_inner(args: &[String]) -> Result<(), String> {
    let options = parse_args(args)?;
    if options.help {
        print!("{USAGE}");
        return Ok(());
    }
    if !options.check_static.is_empty() {
        return check_static_files(&options.check_static);
    }
    let root = repo_root()?;
    let text =
        std::fs::read_to_string(root.join(TARGETS_FILE)).map_err(|e| format!("cannot read {TARGETS_FILE}: {e}"))?;
    let targets = parse_targets(&text)?;
    let cargo_target = cargo_target_dir(&root);
    let plans = plan(&root, &cargo_target, &targets, &options)?;
    let out = match &options.out {
        Some(out) => out.clone(),
        None if options.spike => cargo_target.join("dist").join("spike"),
        None => cargo_target.join("dist"),
    };
    let host = host_triple();
    let missing = missing_prerequisites(&plans, &target_installed, &tool_installed);
    if options.dry_run {
        for p in &plans {
            println!(
                "{}  ({}, built by {:?})",
                p.artifact,
                build_kind(p, host.as_deref()),
                p.builder
            );
            println!("    $ cargo {}", p.args.join(" "));
        }
        println!(
            "dist: {} artifacts would be written to {} with SHA256SUMS{}",
            plans.len(),
            out.display(),
            if options.channel.is_some() {
                ", the unsigned release.json and attestation.json"
            } else {
                ""
            }
        );
        for line in &missing {
            println!("dist: missing before a real build: {line}");
        }
        return Ok(());
    }
    if !missing.is_empty() {
        return Err(format!("missing before building anything:\n  {}", missing.join("\n  ")));
    }
    prepare_out_dir(&out)?;
    let commit = run_capture(Command::new("git").args(["rev-parse", "HEAD"]).current_dir(&root))?
        .trim()
        .to_string();
    let epoch = run_capture(
        Command::new("git")
            .args(["log", "-1", "--format=%ct"])
            .current_dir(&root),
    )?
    .trim()
    .to_string();
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_default();
    let env = reproducible_env(&root, &home, &epoch, std::env::var("RUSTFLAGS").ok().as_deref());
    let mut built: Vec<(String, String, u64)> = Vec::new();
    let mut sums = Vec::new();
    for p in &plans {
        println!("\n==> {}", p.artifact);
        let mut build = Command::new(cargo());
        build.args(&p.args).current_dir(&root);
        for (k, v) in &env {
            build.env(k, v);
        }
        run_inherit(&mut build)?;
        let bytes = std::fs::read(&p.built).map_err(|e| format!("cannot read {}: {e}", p.built.display()))?;
        if !options.spike && has_test_clock(&bytes) {
            return Err(format!(
                "{} holds the test-clock marker: a release is never built with the test-clock feature",
                p.artifact
            ));
        }
        if p.static_elf {
            let report = elf_link_report(&bytes).map_err(|e| format!("{}: {e}", p.artifact))?;
            if !report.is_static() {
                return Err(format!(
                    "{} is not statically linked: {}",
                    p.artifact,
                    report.describe()
                ));
            }
            println!("    {} is statically linked ({})", p.artifact, report.describe());
        }
        let dest = out.join(&p.artifact);
        std::fs::write(&dest, &bytes).map_err(|e| format!("cannot write {}: {e}", dest.display()))?;
        make_executable(&dest)?;
        let bytes = if p.triple.contains("apple-darwin") {
            codesign(&dest)?
        } else {
            bytes
        };
        sums.push((p.artifact.clone(), sha256_hex(&bytes)));
        built.push((p.triple.clone(), sha256_hex(&bytes), bytes.len() as u64));
    }
    remove_stale_artifacts(&out, &targets, &options, &plans)?;
    let sums_path = out.join("SHA256SUMS");
    std::fs::write(&sums_path, sha256sums(&sums)).map_err(|e| format!("cannot write {}: {e}", sums_path.display()))?;
    if let (Some(channel), Some(version), Some(sequence)) = (&options.channel, &options.version, options.sequence) {
        // No launcher update unless one is asked for: a release label need not be a launcher version.
        let min_launcher = options.min_launcher.clone().unwrap_or_else(|| "0.0.0".to_string());
        let manifest = release_manifest(version, sequence, &min_launcher, &built);
        let branch = run_capture(
            Command::new("git")
                .args(["rev-parse", "--abbrev-ref", "HEAD"])
                .current_dir(&root),
        )
        .unwrap_or_default()
        .trim()
        .to_string();
        let toolchain = run_capture(Command::new("rustc").arg("--version").current_dir(&root))
            .unwrap_or_default()
            .trim()
            .to_string();
        let builder = options.builder.clone().unwrap_or_else(host_name);
        let ci_passed = crate::ci::passed(&cargo_target, &commit) && tree_clean(&root);
        let attestation = attestation(&commit, &branch, ci_passed, &builder, &toolchain, channel, &built);
        for (name, value) in [("release.json", manifest), ("attestation.json", attestation)] {
            let path = out.join(name);
            let text = serde_json::to_string_pretty(&value).map_err(|e| e.to_string())? + "\n";
            std::fs::write(&path, text).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        }
        println!("dist: wrote the unsigned release.json and attestation.json (ci passed: {ci_passed})");
    }
    println!("\ndist: {} artifacts and SHA256SUMS in {}", plans.len(), out.display());
    Ok(())
}

/// Whether the checkout has no changes, so the build is of the commit it names.
fn tree_clean(root: &Path) -> bool {
    run_capture(Command::new("git").args(["status", "--porcelain"]).current_dir(root))
        .is_ok_and(|s| s.trim().is_empty())
}

fn host_name() -> String {
    run_capture(&mut Command::new("hostname"))
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "unknown-builder".to_string())
}

/// The environment of a reproducible build: the commit's time, the checkout and toolchain paths remapped, no
/// incremental compilation. Flags already in `RUSTFLAGS` are kept in front.
pub fn reproducible_env(root: &Path, home: &str, epoch: &str, rustflags: Option<&str>) -> Vec<(String, String)> {
    let mut flags: Vec<String> = rustflags
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    flags.push(format!("--remap-path-prefix={}=/build/kordlet", root.display()));
    if !home.is_empty() {
        flags.push(format!("--remap-path-prefix={home}/.cargo=/build/cargo"));
        flags.push(format!("--remap-path-prefix={home}/.rustup=/build/rustup"));
    }
    vec![
        ("SOURCE_DATE_EPOCH".to_string(), epoch.to_string()),
        ("RUSTFLAGS".to_string(), flags.join(" ")),
        ("CARGO_INCREMENTAL".to_string(), "0".to_string()),
    ]
}

/// Whether a binary holds the test-clock marker.
pub fn has_test_clock(bytes: &[u8]) -> bool {
    bytes.windows(TEST_CLOCK_MARKER.len()).any(|w| w == TEST_CLOCK_MARKER)
}

/// Code-signs a macOS artifact with the stable identity when one is configured; answers the bytes to hash.
fn codesign(path: &Path) -> Result<Vec<u8>, String> {
    match std::env::var(CODESIGN_ENV) {
        Ok(identity) if !identity.trim().is_empty() => {
            run_inherit(
                Command::new("codesign")
                    .args(["--force", "--timestamp=none", "--sign", identity.trim()])
                    .arg(path),
            )?;
        }
        _ => println!("    not code-signed: {CODESIGN_ENV} is not set"),
    }
    std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))
}

/// The unsigned release manifest (`kordlet_types::events::release::ReleaseManifest`).
pub fn release_manifest(
    version: &str,
    sequence: u64,
    min_launcher: &str,
    built: &[(String, String, u64)],
) -> serde_json::Value {
    let targets: serde_json::Map<String, serde_json::Value> = built
        .iter()
        .map(|(triple, sha, size)| (triple.clone(), serde_json::json!({"sha256": sha, "size": size})))
        .collect();
    serde_json::json!({
        "version": version,
        "sequence": sequence,
        "targets": targets,
        "min_launcher": min_launcher,
        "protocols": PROTOCOLS,
    })
}

/// The build attestation (`kordlet_controller::release::Attestation`, plus the toolchain and the channel).
pub fn attestation(
    commit: &str,
    branch: &str,
    ci_passed: bool,
    builder: &str,
    toolchain: &str,
    channel: &str,
    built: &[(String, String, u64)],
) -> serde_json::Value {
    let hashes: serde_json::Map<String, serde_json::Value> = built
        .iter()
        .map(|(triple, sha, _)| (triple.clone(), serde_json::Value::String(sha.clone())))
        .collect();
    serde_json::json!({
        "commit": commit,
        "branch": branch,
        "ci_passed": ci_passed,
        "builder": builder,
        "toolchain": toolchain,
        "channel": channel,
        "hashes": hashes,
    })
}

/// Creates the output directory and removes its `SHA256SUMS` before the first build, so a run that fails or is
/// interrupted part way leaves no checksum list that disagrees with the artifacts beside it. The new list is written
/// only after every selected target was built and copied.
pub fn prepare_out_dir(out: &Path) -> Result<(), String> {
    std::fs::create_dir_all(out).map_err(|e| format!("cannot create {}: {e}", out.display()))?;
    let sums_path = out.join("SHA256SUMS");
    match std::fs::remove_file(&sums_path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("cannot remove {}: {e}", sums_path.display())),
    }
}

/// The host triple from `rustc -vV`, if it can be read.
fn host_triple() -> Option<String> {
    let text = run_capture(Command::new("rustc").arg("-vV")).ok()?;
    text.lines()
        .find_map(|l| l.strip_prefix("host: "))
        .map(|h| h.trim().to_string())
}

/// How an artifact is built, for the dry-run listing: `native` on the host triple, `cross` otherwise, and whether the
/// result must be a static ELF file.
pub fn build_kind(plan: &Plan, host: Option<&str>) -> String {
    let base = if host == Some(plan.triple.as_str()) {
        "native"
    } else {
        "cross"
    };
    if plan.static_elf {
        format!("{base}, static ELF")
    } else {
        base.to_string()
    }
}

/// Whether rustup has the standard library of `triple` installed.
fn target_installed(triple: &str) -> bool {
    run_capture(Command::new("rustc").args(["--print", "target-libdir", "--target", triple]))
        .is_ok_and(|dir| Path::new(dir.trim()).is_dir())
}

/// Whether a build tool answers its version flag.
fn tool_installed(tool: &str) -> bool {
    let mut command = if tool == "zig" {
        let mut c = Command::new("zig");
        c.arg("version");
        c
    } else {
        // `cargo zigbuild --version` is refused; the plugin binary answers it.
        let mut c = Command::new(format!("cargo-{tool}"));
        c.arg("--version");
        c
    };
    run_capture(&mut command).is_ok()
}

/// What the planned builds need that is not installed, each with the command that installs it. Checked before any
/// build starts, so a missing target fails at once instead of partway through.
pub fn missing_prerequisites(
    plans: &[Plan],
    target_installed: &dyn Fn(&str) -> bool,
    tool_installed: &dyn Fn(&str) -> bool,
) -> Vec<String> {
    let mut missing = Vec::new();
    let mut tools: Vec<(&str, &str)> = Vec::new();
    for p in plans {
        match p.builder {
            Builder::Cargo => {}
            Builder::Zigbuild => {
                tools.push(("zig", "brew install zig (or see ziglang.org/download)"));
                tools.push(("zigbuild", "cargo install --locked cargo-zigbuild"));
            }
            Builder::Xwin => tools.push(("xwin", "cargo install --locked cargo-xwin")),
        }
    }
    let mut seen: Vec<&str> = Vec::new();
    for (tool, hint) in tools {
        if seen.contains(&tool) {
            continue;
        }
        seen.push(tool);
        if !tool_installed(tool) {
            let name = if tool == "zig" {
                "zig".to_string()
            } else {
                format!("cargo-{tool}")
            };
            missing.push(format!("{name} is not installed (try `{hint}`)"));
        }
    }
    for p in plans {
        if !target_installed(&p.triple) {
            missing.push(format!(
                "the rust target {0} is not installed (try `rustup target add {0}`)",
                p.triple
            ));
        }
    }
    missing
}

/// Every artifact name `dist` can write for this kind of build (release or spike), whichever targets are selected.
fn known_artifact_names(targets: &Targets, options: &Options) -> Vec<String> {
    let binary = if options.spike {
        &targets.spike_binary
    } else {
        &targets.binary
    };
    let mut names = Vec::new();
    for t in &targets.targets {
        let mut triples = vec![t.triple.as_str()];
        if let Some((f, _)) = &t.fallback {
            triples.push(f.as_str());
        }
        for triple in triples {
            let exe = if triple.contains("windows") { ".exe" } else { "" };
            names.push(format!("{binary}-{triple}{exe}"));
        }
    }
    names
}

/// Removes artifacts of earlier runs that this run did not build. Only names `dist` itself writes are touched.
fn remove_stale_artifacts(out: &Path, targets: &Targets, options: &Options, plans: &[Plan]) -> Result<(), String> {
    for name in stale_artifacts(targets, options, plans) {
        let path = out.join(&name);
        if path.is_file() {
            std::fs::remove_file(&path).map_err(|e| format!("cannot remove the stale {}: {e}", path.display()))?;
            println!("    removed the stale artifact {name}");
        }
    }
    Ok(())
}

/// The artifact names `dist` can write that this run's plans do not.
pub fn stale_artifacts(targets: &Targets, options: &Options, plans: &[Plan]) -> Vec<String> {
    known_artifact_names(targets, options)
        .into_iter()
        .filter(|name| !plans.iter().any(|p| &p.artifact == name))
        .collect()
}

#[cfg(unix)]
fn make_executable(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("cannot set permissions on {}: {e}", path.display()))
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) -> Result<(), String> {
    Ok(())
}

fn check_static_files(files: &[PathBuf]) -> Result<(), String> {
    let mut failures = 0;
    for file in files {
        let bytes = std::fs::read(file).map_err(|e| format!("cannot read {}: {e}", file.display()))?;
        match elf_link_report(&bytes) {
            Ok(report) if report.is_static() => println!("{}: static ({})", file.display(), report.describe()),
            Ok(report) => {
                failures += 1;
                println!("{}: not static ({})", file.display(), report.describe());
            }
            Err(error) => {
                failures += 1;
                println!("{}: {error}", file.display());
            }
        }
    }
    if failures == 0 {
        Ok(())
    } else {
        Err(format!(
            "{failures} of {} files are not statically linked ELF files",
            files.len()
        ))
    }
}

/// The hex SHA-256 of some bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// The `SHA256SUMS` text: `<hash>  <name>` lines sorted by name, as `sha256sum -c` reads them.
pub fn sha256sums(entries: &[(String, String)]) -> String {
    let mut sorted: Vec<&(String, String)> = entries.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    sorted.iter().map(|(name, hash)| format!("{hash}  {name}\n")).collect()
}

/// What an ELF file's program headers say about how it is linked.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ElfLinkReport {
    /// A `PT_INTERP` header: the file asks for a dynamic loader.
    pub interpreter: bool,
    /// A `PT_DYNAMIC` header (a static PIE has one, with no needed libraries).
    pub dynamic_section: bool,
    /// The number of `DT_NEEDED` entries: shared libraries the file needs.
    pub needed: usize,
}

impl ElfLinkReport {
    /// Static: no loader and no shared library. A static PIE (a dynamic section without needed libraries) counts.
    pub fn is_static(&self) -> bool {
        !self.interpreter && self.needed == 0
    }

    fn describe(&self) -> String {
        match (self.interpreter, self.dynamic_section, self.needed) {
            (false, false, 0) => "no interpreter, no dynamic section".to_string(),
            (false, true, 0) => "static PIE: no interpreter, no needed libraries".to_string(),
            (interp, _, needed) => format!(
                "{}{needed} needed shared libraries",
                if interp { "an interpreter, " } else { "" }
            ),
        }
    }
}

const PT_DYNAMIC: u32 = 2;
const PT_INTERP: u32 = 3;
const DT_NULL: u64 = 0;
const DT_NEEDED: u64 = 1;

/// Reads the program headers of a little- or big-endian, 32- or 64-bit ELF file.
pub fn elf_link_report(bytes: &[u8]) -> Result<ElfLinkReport, String> {
    if bytes.len() < 16 || &bytes[..4] != b"\x7fELF" {
        return Err("not an ELF file".to_string());
    }
    let wide = match bytes[4] {
        1 => false,
        2 => true,
        other => return Err(format!("unknown ELF class {other}")),
    };
    let big = match bytes[5] {
        1 => false,
        2 => true,
        other => return Err(format!("unknown ELF data encoding {other}")),
    };
    let r = Reader { bytes, big };
    let (phoff, phentsize, phnum) = if wide {
        (r.u64(0x20)?, r.u16(0x36)? as u64, r.u16(0x38)? as u64)
    } else {
        (r.u32(0x1c)? as u64, r.u16(0x2a)? as u64, r.u16(0x2c)? as u64)
    };
    let min_entry = if wide { 0x38 } else { 0x20 };
    if phnum > 0 && phentsize < min_entry {
        return Err(format!("program header entries of {phentsize} bytes are too small"));
    }
    let mut report = ElfLinkReport::default();
    for i in 0..phnum {
        let at = phoff
            .checked_add(i.checked_mul(phentsize).ok_or("program header offset overflows")?)
            .ok_or("program header offset overflows")?;
        let at = usize::try_from(at).map_err(|_| "program header offset overflows")?;
        let p_type = r.u32(at)?;
        let (offset, size) = if wide {
            (r.u64(at + 0x08)?, r.u64(at + 0x20)?)
        } else {
            (r.u32(at + 0x04)? as u64, r.u32(at + 0x10)? as u64)
        };
        match p_type {
            PT_INTERP => report.interpreter = true,
            PT_DYNAMIC => {
                report.dynamic_section = true;
                report.needed += count_needed(&r, offset, size, wide)?;
            }
            _ => {}
        }
    }
    Ok(report)
}

fn count_needed(r: &Reader<'_>, offset: u64, size: u64, wide: bool) -> Result<usize, String> {
    let entry = if wide { 16 } else { 8 };
    let start = usize::try_from(offset).map_err(|_| "dynamic section offset overflows")?;
    let size = usize::try_from(size).map_err(|_| "dynamic section size overflows")?;
    let mut needed = 0;
    for i in 0..size / entry {
        let at = i
            .checked_mul(entry)
            .and_then(|delta| start.checked_add(delta))
            .ok_or("dynamic section offset overflows")?;
        let tag = if wide { r.u64(at)? } else { r.u32(at)? as u64 };
        match tag {
            DT_NULL => break,
            DT_NEEDED => needed += 1,
            _ => {}
        }
    }
    Ok(needed)
}

struct Reader<'a> {
    bytes: &'a [u8],
    big: bool,
}

impl Reader<'_> {
    fn take<const N: usize>(&self, at: usize) -> Result<[u8; N], String> {
        self.bytes
            .get(at..at.checked_add(N).ok_or("offset overflows")?)
            .and_then(|s| <[u8; N]>::try_from(s).ok())
            .ok_or_else(|| format!("the file ends before offset {at:#x}"))
    }
    fn u16(&self, at: usize) -> Result<u16, String> {
        let b = self.take::<2>(at)?;
        Ok(if self.big {
            u16::from_be_bytes(b)
        } else {
            u16::from_le_bytes(b)
        })
    }
    fn u32(&self, at: usize) -> Result<u32, String> {
        let b = self.take::<4>(at)?;
        Ok(if self.big {
            u32::from_be_bytes(b)
        } else {
            u32::from_le_bytes(b)
        })
    }
    fn u64(&self, at: usize) -> Result<u64, String> {
        let b = self.take::<8>(at)?;
        Ok(if self.big {
            u64::from_be_bytes(b)
        } else {
            u64::from_le_bytes(b)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a little-endian ELF64 executable header with the given program headers. Each header is
    /// `(p_type, dynamic entries)`; a `PT_DYNAMIC` header points at its entries, which are appended after the headers.
    fn elf64(headers: &[(u32, &[(u64, u64)])]) -> Vec<u8> {
        let phoff = 0x40usize;
        let phentsize = 0x38usize;
        let mut file = vec![0u8; phoff + phentsize * headers.len()];
        file[..4].copy_from_slice(b"\x7fELF");
        file[4] = 2; // ELFCLASS64
        file[5] = 1; // little-endian
        file[6] = 1; // EV_CURRENT
        file[0x10..0x12].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
        file[0x12..0x14].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
        file[0x20..0x28].copy_from_slice(&(phoff as u64).to_le_bytes());
        file[0x34..0x36].copy_from_slice(&0x40u16.to_le_bytes());
        file[0x36..0x38].copy_from_slice(&(phentsize as u16).to_le_bytes());
        file[0x38..0x3a].copy_from_slice(&(headers.len() as u16).to_le_bytes());
        for (i, (p_type, dynamic)) in headers.iter().enumerate() {
            let at = phoff + i * phentsize;
            file[at..at + 4].copy_from_slice(&p_type.to_le_bytes());
            if !dynamic.is_empty() {
                let offset = file.len() as u64;
                for (tag, value) in dynamic.iter() {
                    file.extend_from_slice(&tag.to_le_bytes());
                    file.extend_from_slice(&value.to_le_bytes());
                }
                let size = dynamic.len() as u64 * 16;
                file[at + 0x08..at + 0x10].copy_from_slice(&offset.to_le_bytes());
                file[at + 0x20..at + 0x28].copy_from_slice(&size.to_le_bytes());
            }
        }
        file
    }

    const PT_LOAD: u32 = 1;

    #[test]
    fn a_plain_static_executable_is_static() {
        let report = elf_link_report(&elf64(&[(PT_LOAD, &[]), (PT_LOAD, &[])])).unwrap();
        assert!(report.is_static());
        assert!(!report.dynamic_section);
    }

    #[test]
    fn a_static_pie_without_needed_libraries_is_static() {
        let file = elf64(&[(PT_LOAD, &[]), (PT_DYNAMIC, &[(0x6ffffffb, 0x08000000), (DT_NULL, 0)])]);
        let report = elf_link_report(&file).unwrap();
        assert!(report.dynamic_section);
        assert_eq!(report.needed, 0);
        assert!(report.is_static());
    }

    #[test]
    fn an_interpreter_makes_a_file_dynamic() {
        let report = elf_link_report(&elf64(&[(PT_INTERP, &[]), (PT_LOAD, &[])])).unwrap();
        assert!(report.interpreter);
        assert!(!report.is_static());
    }

    #[test]
    fn a_needed_library_makes_a_file_dynamic() {
        let file = elf64(&[
            (PT_LOAD, &[]),
            (PT_DYNAMIC, &[(DT_NEEDED, 1), (DT_NEEDED, 9), (DT_NULL, 0)]),
        ]);
        let report = elf_link_report(&file).unwrap();
        assert_eq!(report.needed, 2);
        assert!(!report.is_static());
    }

    #[test]
    fn entries_after_the_null_tag_are_ignored() {
        let file = elf64(&[(PT_DYNAMIC, &[(DT_NULL, 0), (DT_NEEDED, 1)])]);
        assert_eq!(elf_link_report(&file).unwrap().needed, 0);
    }

    #[test]
    fn a_big_endian_elf32_header_is_read() {
        // ELF32, big-endian, one PT_INTERP header at offset 0x34.
        let mut file = vec![0u8; 0x34 + 0x20];
        file[..4].copy_from_slice(b"\x7fELF");
        file[4] = 1;
        file[5] = 2;
        file[0x1c..0x20].copy_from_slice(&0x34u32.to_be_bytes());
        file[0x2a..0x2c].copy_from_slice(&0x20u16.to_be_bytes());
        file[0x2c..0x2e].copy_from_slice(&1u16.to_be_bytes());
        file[0x34..0x38].copy_from_slice(&PT_INTERP.to_be_bytes());
        let report = elf_link_report(&file).unwrap();
        assert!(report.interpreter);
        assert!(!report.is_static());
    }

    #[test]
    fn non_elf_and_truncated_files_are_errors() {
        assert!(elf_link_report(b"MZ\x90\x00 not an elf file").is_err());
        assert!(elf_link_report(b"\x7fELF").is_err());
        let mut file = elf64(&[(PT_LOAD, &[])]);
        file.truncate(0x50);
        assert!(elf_link_report(&file).is_err());
        let mut odd = elf64(&[]);
        odd[4] = 7;
        assert!(elf_link_report(&odd).is_err());
    }

    #[test]
    fn check_static_reports_each_file() {
        let dir = crate::TempDir::new("dist-static");
        let good = dir.path().join("good");
        let bad = dir.path().join("bad");
        std::fs::write(&good, elf64(&[(PT_LOAD, &[])])).unwrap();
        std::fs::write(&bad, elf64(&[(PT_INTERP, &[])])).unwrap();
        assert!(check_static_files(std::slice::from_ref(&good)).is_ok());
        assert!(check_static_files(&[good, bad]).is_err());
    }

    fn repository_targets() -> Targets {
        let root = repo_root().expect("the tests run inside the repository");
        parse_targets(&std::fs::read_to_string(root.join(TARGETS_FILE)).unwrap()).unwrap()
    }

    #[test]
    fn the_target_file_lists_the_five_release_targets() {
        let targets = repository_targets();
        let triples: Vec<&str> = targets.targets.iter().map(|t| t.triple.as_str()).collect();
        assert_eq!(
            triples,
            [
                "aarch64-apple-darwin",
                "x86_64-apple-darwin",
                "x86_64-unknown-linux-musl",
                "aarch64-unknown-linux-musl",
                "x86_64-pc-windows-gnu",
            ]
        );
        assert_eq!(targets.package, "kordlet-cli");
        assert_eq!(targets.binary, "kordlet");
        for t in &targets.targets {
            assert_eq!(t.static_elf, t.triple.contains("linux"), "{} static flag", t.triple);
        }
        let windows = targets.targets.last().unwrap();
        assert_eq!(
            windows.fallback,
            Some(("x86_64-pc-windows-msvc".to_string(), Builder::Xwin))
        );
    }

    fn read_toml(path: &Path) -> toml::Table {
        std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
            .parse()
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    }

    #[test]
    fn the_spike_manifest_exists_and_is_outside_the_workspace() {
        let root = repo_root().unwrap();
        let targets = repository_targets();
        let manifest = read_toml(&root.join(&targets.spike_manifest));
        let bins = manifest["bin"].as_array().unwrap();
        assert!(
            bins.iter()
                .any(|b| b["name"].as_str() == Some(targets.spike_binary.as_str()))
        );
        let workspace = read_toml(&root.join("Cargo.toml"));
        let exclude = workspace["workspace"]["exclude"].as_array().unwrap();
        assert!(exclude.iter().any(|e| e.as_str() == Some("packaging/spike")));
        assert!(root.join("packaging/spike/Cargo.lock").is_file());
    }

    /// The version requirement of a dependency entry: a string, or a table with `version`.
    fn requirement(value: &toml::Value) -> Option<&str> {
        value
            .as_str()
            .or_else(|| value.get("version").and_then(toml::Value::as_str))
    }

    /// The versions of a crate in a lock file.
    fn locked_versions(lock: &toml::Table, name: &str) -> Vec<String> {
        lock["package"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| p["name"].as_str() == Some(name))
            .map(|p| p["version"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn the_spike_pins_and_locks_the_workspace_versions() {
        let root = repo_root().unwrap();
        let spike = read_toml(&root.join("packaging/spike/Cargo.toml"));
        let spike_lock = read_toml(&root.join("packaging/spike/Cargo.lock"));
        let workspace = read_toml(&root.join("Cargo.toml"));
        let workspace_lock = read_toml(&root.join("Cargo.lock"));
        let pins = workspace["workspace"]["dependencies"].as_table().unwrap();
        let mut tables: Vec<&toml::Table> = vec![spike["dependencies"].as_table().unwrap()];
        if let Some(per_target) = spike.get("target").and_then(toml::Value::as_table) {
            for cfg in per_target.values() {
                if let Some(deps) = cfg.get("dependencies").and_then(toml::Value::as_table) {
                    tables.push(deps);
                }
            }
        }
        let mut checked = 0;
        for deps in tables {
            for (name, value) in deps {
                let wanted = requirement(value).unwrap_or_else(|| panic!("spike dependency {name} has no version"));
                let pinned = pins
                    .get(name)
                    .and_then(requirement)
                    .unwrap_or_else(|| panic!("spike dependency {name} is not a workspace dependency"));
                assert_eq!(
                    wanted, pinned,
                    "the spike's pin of {name} differs from the workspace pin"
                );
                let exact = wanted
                    .strip_prefix('=')
                    .unwrap_or_else(|| panic!("the spike's {name} is not an exact `=` pin"));
                assert!(
                    locked_versions(&spike_lock, name).iter().any(|v| v == exact),
                    "packaging/spike/Cargo.lock does not lock {name} {exact}"
                );
                assert!(
                    locked_versions(&workspace_lock, name).iter().any(|v| v == exact),
                    "Cargo.lock does not lock {name} {exact}"
                );
                checked += 1;
            }
        }
        assert!(checked >= 5, "only {checked} spike dependencies were checked");
    }

    #[test]
    fn a_fallback_triple_by_name_plans_the_fallback_build() {
        let options = Options {
            targets: Some(vec!["x86_64-pc-windows-msvc".to_string()]),
            ..Options::default()
        };
        let plans = plan(
            Path::new("/repo"),
            Path::new("/repo/target"),
            &repository_targets(),
            &options,
        )
        .unwrap();
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].triple, "x86_64-pc-windows-msvc");
        assert_eq!(plans[0].builder, Builder::Xwin);
        assert_eq!(plans[0].artifact, "kordlet-x86_64-pc-windows-msvc.exe");
        // Both builds of one target can be asked for together; each is planned once.
        let options = Options {
            targets: Some(vec![
                "x86_64-pc-windows-gnu".to_string(),
                "x86_64-pc-windows-msvc".to_string(),
                "x86_64-pc-windows-msvc".to_string(),
            ]),
            ..Options::default()
        };
        let plans = plan(
            Path::new("/repo"),
            Path::new("/repo/target"),
            &repository_targets(),
            &options,
        )
        .unwrap();
        let triples: Vec<&str> = plans.iter().map(|p| p.triple.as_str()).collect();
        assert_eq!(triples, ["x86_64-pc-windows-gnu", "x86_64-pc-windows-msvc"]);
    }

    #[test]
    fn repeated_targets_are_built_once() {
        let args = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
        let parsed = parse_args(&args("--targets aarch64-apple-darwin,aarch64-apple-darwin --dry-run")).unwrap();
        assert_eq!(parsed.targets, Some(vec!["aarch64-apple-darwin".to_string()]));
        let plans = plan(
            Path::new("/repo"),
            Path::new("/repo/target"),
            &repository_targets(),
            &parsed,
        )
        .unwrap();
        assert_eq!(plans.len(), 1);
        assert!(parse_args(&args("--help")).unwrap().help);
        assert!(USAGE.contains("--check-static"));
    }

    #[test]
    fn the_cargo_target_directory_is_honoured() {
        let options = Options {
            targets: Some(vec!["aarch64-apple-darwin".to_string()]),
            ..Options::default()
        };
        let plans = plan(
            Path::new("/repo"),
            Path::new("/elsewhere/t"),
            &repository_targets(),
            &options,
        )
        .unwrap();
        assert!(plans[0].built.starts_with("/elsewhere/t/aarch64-apple-darwin/release"));
        assert!(plans[0].args.windows(2).any(|w| w == ["--target-dir", "/elsewhere/t"]));
    }

    #[test]
    fn build_kinds_name_native_and_cross_builds() {
        let plans = plan(
            Path::new("/repo"),
            Path::new("/repo/target"),
            &repository_targets(),
            &Options::default(),
        )
        .unwrap();
        let host = Some("aarch64-apple-darwin");
        let kinds: Vec<String> = plans.iter().map(|p| build_kind(p, host)).collect();
        assert_eq!(
            kinds,
            ["native", "cross", "cross, static ELF", "cross, static ELF", "cross"]
        );
        assert_eq!(
            build_kind(&plans[2], Some("x86_64-unknown-linux-musl")),
            "native, static ELF"
        );
        assert_eq!(build_kind(&plans[0], None), "cross");
    }

    #[test]
    fn missing_targets_and_tools_are_named_with_their_install_command() {
        let plans = plan(
            Path::new("/repo"),
            Path::new("/repo/target"),
            &repository_targets(),
            &Options::default(),
        )
        .unwrap();
        assert!(missing_prerequisites(&plans, &|_| true, &|_| true).is_empty());
        let missing = missing_prerequisites(&plans, &|t| t != "aarch64-unknown-linux-musl", &|tool| {
            tool != "zigbuild"
        });
        assert_eq!(missing.len(), 2, "{missing:?}");
        assert!(
            missing
                .iter()
                .any(|m| m.contains("cargo install --locked cargo-zigbuild"))
        );
        assert!(
            missing
                .iter()
                .any(|m| m.contains("rustup target add aarch64-unknown-linux-musl"))
        );
        // A native-only selection needs no zig.
        let native = &plans[..1];
        assert!(missing_prerequisites(native, &|_| true, &|_| false).is_empty());
    }

    #[test]
    fn stale_artifacts_are_the_known_names_this_run_did_not_build() {
        let targets = repository_targets();
        let options = Options {
            targets: Some(vec!["aarch64-apple-darwin".to_string()]),
            ..Options::default()
        };
        let plans = plan(Path::new("/repo"), Path::new("/repo/target"), &targets, &options).unwrap();
        let stale = stale_artifacts(&targets, &options, &plans);
        assert_eq!(stale.len(), 5, "{stale:?}");
        assert!(!stale.contains(&"kordlet-aarch64-apple-darwin".to_string()));
        assert!(stale.contains(&"kordlet-x86_64-pc-windows-msvc.exe".to_string()));

        let dir = crate::TempDir::new("dist-stale");
        for name in [
            "kordlet-x86_64-apple-darwin",
            "kordlet-aarch64-apple-darwin",
            "notes.txt",
        ] {
            std::fs::write(dir.path().join(name), b"x").unwrap();
        }
        remove_stale_artifacts(dir.path(), &targets, &options, &plans).unwrap();
        assert!(!dir.path().join("kordlet-x86_64-apple-darwin").exists());
        assert!(dir.path().join("kordlet-aarch64-apple-darwin").exists());
        assert!(
            dir.path().join("notes.txt").exists(),
            "files dist did not write are left alone"
        );
    }

    #[test]
    fn a_dynamic_section_offset_near_the_end_of_memory_is_an_error() {
        let mut file = elf64(&[(PT_DYNAMIC, &[(DT_NULL, 0)])]);
        let at = 0x40;
        file[at + 0x08..at + 0x10].copy_from_slice(&(u64::MAX - 8).to_le_bytes());
        file[at + 0x20..at + 0x28].copy_from_slice(&64u64.to_le_bytes());
        assert!(elf_link_report(&file).is_err());
    }

    #[test]
    fn a_dry_run_plan_has_five_artifacts_built_with_the_package_flag() {
        let root = Path::new("/repo");
        let plans = plan(root, &root.join("target"), &repository_targets(), &Options::default()).unwrap();
        let artifacts: Vec<&str> = plans.iter().map(|p| p.artifact.as_str()).collect();
        assert_eq!(
            artifacts,
            [
                "kordlet-aarch64-apple-darwin",
                "kordlet-x86_64-apple-darwin",
                "kordlet-x86_64-unknown-linux-musl",
                "kordlet-aarch64-unknown-linux-musl",
                "kordlet-x86_64-pc-windows-gnu.exe",
            ]
        );
        for p in &plans {
            assert!(p.args.windows(2).any(|w| w == ["-p", "kordlet-cli"]), "{:?}", p.args);
            assert!(!p.args.iter().any(|a| a == "--workspace"));
            assert!(p.args.iter().any(|a| a == "--locked"));
            assert!(
                p.built.ends_with(
                    Path::new(&p.triple)
                        .join("release")
                        .join(if p.triple.contains("windows") {
                            "kordlet.exe"
                        } else {
                            "kordlet"
                        })
                )
            );
        }
        assert_eq!(plans[0].args[0], "build");
        assert_eq!(plans[2].args[0], "zigbuild");
        assert_eq!(plans[4].args[0], "zigbuild");
    }

    #[test]
    fn the_spike_plan_uses_its_own_manifest_and_target_directory() {
        let options = Options {
            spike: true,
            targets: Some(vec!["x86_64-unknown-linux-musl".to_string()]),
            ..Options::default()
        };
        let plans = plan(
            Path::new("/repo"),
            Path::new("/repo/target"),
            &repository_targets(),
            &options,
        )
        .unwrap();
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].artifact, "kordlet-spike-x86_64-unknown-linux-musl");
        assert!(plans[0].args.iter().any(|a| a.ends_with("packaging/spike/Cargo.toml")));
        assert!(!plans[0].args.iter().any(|a| a == "-p"));
        assert!(plans[0].built.starts_with(Path::new("/repo/target/spike")));
    }

    #[test]
    fn the_fallback_switches_the_windows_build_to_xwin() {
        let options = Options {
            fallback: true,
            targets: Some(vec!["x86_64-pc-windows-gnu".to_string()]),
            ..Options::default()
        };
        let plans = plan(
            Path::new("/repo"),
            Path::new("/repo/target"),
            &repository_targets(),
            &options,
        )
        .unwrap();
        assert_eq!(plans[0].triple, "x86_64-pc-windows-msvc");
        assert_eq!(plans[0].builder, Builder::Xwin);
        assert_eq!(&plans[0].args[..2], ["xwin", "build"]);
        assert_eq!(plans[0].artifact, "kordlet-x86_64-pc-windows-msvc.exe");
    }

    #[test]
    fn an_unknown_target_is_refused() {
        let options = Options {
            targets: Some(vec!["riscv64gc-unknown-linux-gnu".to_string()]),
            ..Options::default()
        };
        assert!(
            plan(
                Path::new("/repo"),
                Path::new("/repo/target"),
                &repository_targets(),
                &options
            )
            .is_err()
        );
    }

    #[test]
    fn arguments_are_parsed() {
        let args = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
        assert_eq!(
            parse_args(&args("--targets all --dry-run")).unwrap(),
            Options {
                dry_run: true,
                ..Options::default()
            }
        );
        let parsed = parse_args(&args("--targets a,b --spike --out dist")).unwrap();
        assert_eq!(parsed.targets, Some(vec!["a".to_string(), "b".to_string()]));
        assert!(parsed.spike);
        assert_eq!(parsed.out, Some(PathBuf::from("dist")));
        assert_eq!(parse_args(&args("--check-static x y")).unwrap().check_static.len(), 2);
        assert!(parse_args(&args("--check-static")).is_err());
        assert!(parse_args(&args("--targets")).is_err());
        assert!(parse_args(&args("--bogus")).is_err());
    }

    #[test]
    fn target_file_errors_are_reported() {
        assert!(parse_targets("package = 1").is_err());
        let base = "package = \"p\"\nbinary = \"b\"\nspike_manifest = \"m\"\nspike_binary = \"s\"\n";
        assert!(
            parse_targets(&format!(
                "{base}[[target]]\ntriple = \"t\"\nbuilder = \"make\"\nstatic = false\n"
            ))
            .is_err()
        );
        assert!(parse_targets(&format!("{base}[[target]]\ntriple = \"t\"\nbuilder = \"cargo\"\n")).is_err());
        let twice = format!("{base}[[target]]\ntriple = \"t\"\nbuilder = \"cargo\"\nstatic = false\n").repeat(1)
            + "[[target]]\ntriple = \"t\"\nbuilder = \"cargo\"\nstatic = false\n";
        assert!(parse_targets(&twice).is_err());
    }

    #[test]
    fn preparing_the_output_removes_an_old_checksum_list_before_any_build() {
        let dir = std::env::temp_dir().join(format!(
            "kordlet-dist-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let out = dir.join("dist");
        // A fresh directory is created and holds no checksum list.
        prepare_out_dir(&out).unwrap();
        assert!(out.is_dir());
        assert!(!out.join("SHA256SUMS").exists());
        // The state after an earlier run: an artifact and its checksum list. A new run that fails after preparing the
        // directory must not leave that list beside artifacts it may already have replaced.
        std::fs::write(out.join("kordlet-x86_64-unknown-linux-musl"), b"old").unwrap();
        std::fs::write(out.join("SHA256SUMS"), b"0000  kordlet-x86_64-unknown-linux-musl\n").unwrap();
        prepare_out_dir(&out).unwrap();
        assert!(!out.join("SHA256SUMS").exists());
        assert!(out.join("kordlet-x86_64-unknown-linux-musl").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_release_binary_with_the_test_clock_marker_is_caught() {
        let mut binary = vec![0u8; 4096];
        assert!(!has_test_clock(&binary));
        binary.extend_from_slice(b"..kordlet_test_clock..");
        assert!(has_test_clock(&binary));
    }

    #[test]
    fn the_reproducible_environment_pins_time_and_paths_and_keeps_existing_flags() {
        let env = reproducible_env(
            Path::new("/src/kordlet"),
            "/home/user",
            "1767225600",
            Some("-C debuginfo=0"),
        );
        let get = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()).unwrap();
        assert_eq!(get("SOURCE_DATE_EPOCH"), "1767225600");
        assert_eq!(get("CARGO_INCREMENTAL"), "0");
        let flags = get("RUSTFLAGS");
        assert!(flags.starts_with("-C debuginfo=0 "));
        assert!(flags.contains("--remap-path-prefix=/src/kordlet=/build/kordlet"));
        assert!(flags.contains("--remap-path-prefix=/home/user/.cargo=/build/cargo"));
    }

    #[test]
    fn the_manifest_and_the_attestation_carry_the_same_hashes_and_nothing_is_signed() {
        let built = vec![("x86_64-unknown-linux-musl".to_string(), "ab".repeat(32), 10)];
        let m = release_manifest("2.1.0", 4, "2.0.0", &built);
        assert_eq!(m["targets"]["x86_64-unknown-linux-musl"]["sha256"], "ab".repeat(32));
        assert_eq!(m["protocols"], serde_json::json!([1]));
        assert!(m.get("signature").is_none());
        let a = attestation("c0ffee", "main", true, "builder-a", "rustc 1.98.1", "staging", &built);
        assert_eq!(
            a["hashes"]["x86_64-unknown-linux-musl"],
            m["targets"]["x86_64-unknown-linux-musl"]["sha256"]
        );
        // dist has no code path that reads a key: it names neither the secret store nor a signer.
        // The words are assembled here so this test does not find itself.
        let source = include_str!("dist.rs");
        for forbidden in [
            ["kordlet", "_secrets"],
            ["Sign", "er::"],
            ["Signing", "Key"],
            ["read_", "secret"],
        ] {
            let word = forbidden.concat();
            assert!(!source.contains(&word), "dist names {word}");
        }
        assert!(parse_args(&["--channel".into(), "fleet".into()]).is_err());
        let o = parse_args(&[
            "--channel".into(),
            "staging".into(),
            "--version".into(),
            "2.1.0".into(),
            "--sequence".into(),
            "4".into(),
        ])
        .unwrap();
        assert_eq!(o.sequence, Some(4));
    }

    #[test]
    fn sha256sums_are_sorted_by_name_in_sha256sum_format() {
        let sums = sha256sums(&[
            ("kordlet-x86_64-pc-windows-gnu.exe".to_string(), "bb".to_string()),
            ("kordlet-aarch64-apple-darwin".to_string(), "aa".to_string()),
        ]);
        assert_eq!(
            sums,
            "aa  kordlet-aarch64-apple-darwin\nbb  kordlet-x86_64-pc-windows-gnu.exe\n"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
