//! `cargo xtask dist`: builds the release artifacts for the five targets of `packaging/build/targets.toml`.
//!
//! ```text
//! cargo xtask dist [--targets all|<triple>[,<triple>...]] [--spike] [--fallback] [--dry-run] [--out <dir>]
//! cargo xtask dist --check-static <file>...
//! ```
//!
//! For each target it builds the release package (`-p kordlet-cli`, never `--workspace`) or, with `--spike`, the
//! platform spike from its own manifest; copies the binary to `<out>/<binary>-<triple>[.exe]`; requires the targets
//! marked `static` to be statically linked ELF files; and writes `SHA256SUMS` over the artifacts, sorted by name.
//! `--dry-run` prints the artifacts and the commands that would build them and builds nothing. `--check-static` checks
//! ELF files that already exist and exits 1 when one is not static.
//!
//! The output directory defaults to `target/dist` (`target/dist/spike` with `--spike`).

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use sha2::{Digest, Sha256};

use crate::{cargo, repo_root, run_inherit};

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
                    Some(list)
                };
            }
            "--spike" => options.spike = true,
            "--fallback" => options.fallback = true,
            "--dry-run" => options.dry_run = true,
            "--out" => options.out = Some(PathBuf::from(iter.next().ok_or("--out needs a directory")?)),
            "--check-static" => checking = true,
            other if checking && !other.starts_with("--") => options.check_static.push(PathBuf::from(other)),
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    if checking && options.check_static.is_empty() {
        return Err("--check-static needs at least one file".to_string());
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

/// Plans the builds for the selected targets.
pub fn plan(root: &Path, targets: &Targets, options: &Options) -> Result<Vec<Plan>, String> {
    let selected: Vec<&Target> = match &options.targets {
        None => targets.targets.iter().collect(),
        Some(list) => list
            .iter()
            .map(|triple| {
                targets
                    .targets
                    .iter()
                    .find(|t| &t.triple == triple || t.fallback.as_ref().is_some_and(|(f, _)| f == triple))
                    .ok_or_else(|| format!("`{triple}` is not a target in {TARGETS_FILE}"))
            })
            .collect::<Result<_, _>>()?,
    };
    let target_dir = if options.spike {
        root.join("target").join("spike")
    } else {
        root.join("target")
    };
    let binary = if options.spike {
        &targets.spike_binary
    } else {
        &targets.binary
    };
    let mut plans = Vec::new();
    for target in selected {
        let (triple, builder) = match (&target.fallback, options.fallback) {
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
    if !options.check_static.is_empty() {
        return check_static_files(&options.check_static);
    }
    let root = repo_root()?;
    let text =
        std::fs::read_to_string(root.join(TARGETS_FILE)).map_err(|e| format!("cannot read {TARGETS_FILE}: {e}"))?;
    let targets = parse_targets(&text)?;
    let plans = plan(&root, &targets, &options)?;
    let out = match &options.out {
        Some(out) => out.clone(),
        None if options.spike => root.join("target").join("dist").join("spike"),
        None => root.join("target").join("dist"),
    };
    if options.dry_run {
        for p in &plans {
            let kind = if p.static_elf { "static ELF" } else { "native" };
            println!("{}  ({kind}, built by {:?})", p.artifact, p.builder);
            println!("    $ cargo {}", p.args.join(" "));
        }
        println!(
            "dist: {} artifacts would be written to {} with SHA256SUMS",
            plans.len(),
            out.display()
        );
        return Ok(());
    }
    std::fs::create_dir_all(&out).map_err(|e| format!("cannot create {}: {e}", out.display()))?;
    let mut sums = Vec::new();
    for p in &plans {
        println!("\n==> {}", p.artifact);
        run_inherit(Command::new(cargo()).args(&p.args).current_dir(&root))?;
        let bytes = std::fs::read(&p.built).map_err(|e| format!("cannot read {}: {e}", p.built.display()))?;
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
        sums.push((p.artifact.clone(), sha256_hex(&bytes)));
    }
    let sums_path = out.join("SHA256SUMS");
    std::fs::write(&sums_path, sha256sums(&sums)).map_err(|e| format!("cannot write {}: {e}", sums_path.display()))?;
    println!("\ndist: {} artifacts and SHA256SUMS in {}", plans.len(), out.display());
    Ok(())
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
        let at = start + i * entry;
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

    #[test]
    fn the_spike_manifest_exists_and_is_outside_the_workspace() {
        let root = repo_root().unwrap();
        let targets = repository_targets();
        let manifest = std::fs::read_to_string(root.join(&targets.spike_manifest)).unwrap();
        assert!(manifest.contains(&format!("name = \"{}\"", targets.spike_binary)));
        let workspace = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
        assert!(workspace.contains("exclude = [\"packaging/spike\"]"));
        assert!(root.join("packaging/spike/Cargo.lock").is_file());
    }

    #[test]
    fn a_dry_run_plan_has_five_artifacts_built_with_the_package_flag() {
        let root = Path::new("/repo");
        let plans = plan(root, &repository_targets(), &Options::default()).unwrap();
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
        let plans = plan(Path::new("/repo"), &repository_targets(), &options).unwrap();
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
        let plans = plan(Path::new("/repo"), &repository_targets(), &options).unwrap();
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
        assert!(plan(Path::new("/repo"), &repository_targets(), &options).is_err());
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
