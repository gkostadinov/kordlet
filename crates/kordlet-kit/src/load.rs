//! Loading kits: the builtin L0 kit compiled into the binary, a kit tree held in memory, or a kit directory.
//!
//! Every kit is validated when it is loaded (`crate::validate`), so a loaded kit always renders every prompt key.
//! Only [`Kit::load_embedded`] loads a tree as the builtin kit. [`Kit::from_tree`] and [`Kit::load_dir`] load
//! variants with the owner's denylist; a caller that needs another policy uses the `_with` forms. Only this crate can
//! build a builtin policy (`Policy::builtin` is crate-private), so no other crate can load a tree as L0.

use std::path::Path;

use crate::format::{Kit, KitFile, KitTree, Manifest};
use crate::hash::tree_hash;
use crate::validate::{CLAUDE_CHARS, Finding, Policy, PolicyError, missing_templates, validate_with};

/// The most files a kit directory may hold.
pub const MAX_FILES: usize = 1_024;
/// The deepest a kit path may be, in segments (the validator's limit).
pub const MAX_DEPTH: usize = 6;
/// The largest a kit file may be, in bytes: no file over this can fit the per-file character cap.
pub const MAX_FILE_BYTES: u64 = 4 * CLAUDE_CHARS as u64;

mod embedded {
    include!(concat!(env!("OUT_DIR"), "/embedded.rs"));
}

/// Why a kit could not be loaded. Findings name paths and rules, never file content.
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error("the kit directory could not be read: {0}")]
    Io(#[from] std::io::Error),
    #[error("a kit path is not UTF-8")]
    Path,
    #[error("the kit directory is over a limit: {0}")]
    Limit(&'static str),
    #[error("{0}")]
    Policy(#[from] PolicyError),
    #[error("the kit is invalid: {}", summary(.0))]
    Invalid(Vec<Finding>),
}

fn summary(findings: &[Finding]) -> String {
    findings
        .iter()
        .map(|f| format!("{}: {}", f.path, f.rule.as_str()))
        .collect::<Vec<_>>()
        .join("; ")
}

/// The files of the builtin kit, as compiled in.
pub fn embedded_tree() -> KitTree {
    let mut tree = KitTree::new();
    for (path, bytes) in embedded::EMBEDDED {
        tree.insert(*path, KitFile::new(*bytes, false));
    }
    tree
}

impl Kit {
    /// The built-in L0 kit embedded in the binary. Its validity is checked by this crate's tests, so a failure here
    /// is a build defect, not a runtime condition.
    pub fn load_embedded() -> Kit {
        match Kit::from_tree_with(embedded_tree(), &Policy::builtin()) {
            Ok(kit) => kit,
            Err(err) => panic!("the builtin kit is invalid: {err}"),
        }
    }

    /// Validates a variant tree with [`Policy::from_env`] and makes it a kit. A tree that declares L0 is refused:
    /// only the builtin loader may accept one.
    pub fn from_tree(tree: KitTree) -> Result<Kit, LoadError> {
        Kit::from_tree_with(tree, &Policy::from_env()?)
    }

    /// Validates a tree with a policy and makes it a kit. A kit renders every prompt key, so on top of the validator
    /// (which requires the templates of L0 only, because higher layers replace templates file by file) every key
    /// needs a template.
    pub fn from_tree_with(tree: KitTree, policy: &Policy) -> Result<Kit, LoadError> {
        validate_with(&tree, policy).map_err(LoadError::Invalid)?;
        let manifest = Manifest::of(&tree).expect("a validated kit has a manifest");
        let missing = missing_templates(&tree, &manifest.workflow);
        if !missing.is_empty() {
            return Err(LoadError::Invalid(missing));
        }
        let hash = tree_hash(&tree);
        Ok(Kit { tree, manifest, hash })
    }

    /// Reads a variant kit directory (hidden files and directories are skipped) and validates it like
    /// [`Kit::from_tree`].
    pub fn load_dir(dir: &Path) -> Result<Kit, LoadError> {
        Kit::from_tree(read_dir_tree(dir)?)
    }

    /// Reads a kit directory and validates it with a policy.
    pub fn load_dir_with(dir: &Path, policy: &Policy) -> Result<Kit, LoadError> {
        Kit::from_tree_with(read_dir_tree(dir)?, policy)
    }

    /// The bytes of one kit file.
    pub fn file(&self, path: &str) -> Option<&[u8]> {
        self.tree.get(path).map(KitFile::bytes)
    }
}

/// Reads every non-hidden file under `dir` into a tree, keeping the executable bit where the platform has one.
///
/// The walk is bounded before anything is read: at most [`MAX_FILES`] files, [`MAX_DEPTH`] path segments and
/// [`MAX_FILE_BYTES`] per file. A symbolic link or other special file is refused, never followed.
pub fn read_dir_tree(dir: &Path) -> Result<KitTree, LoadError> {
    let mut tree = KitTree::new();
    walk(dir, "", 1, &mut tree)?;
    Ok(tree)
}

fn walk(dir: &Path, prefix: &str, depth: usize, tree: &mut KitTree) -> Result<(), LoadError> {
    let mut entries = std::fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name().into_string().map_err(|_| LoadError::Path)?;
        if name.starts_with('.') {
            continue;
        }
        let kind = entry.file_type()?;
        let rel = format!("{prefix}{name}");
        if kind.is_dir() {
            if depth >= MAX_DEPTH {
                return Err(LoadError::Limit("directories nested too deep"));
            }
            walk(&entry.path(), &format!("{rel}/"), depth + 1, tree)?;
        } else if kind.is_file() {
            if tree.len() >= MAX_FILES {
                return Err(LoadError::Limit("too many files"));
            }
            let meta = entry.metadata()?;
            if meta.len() > MAX_FILE_BYTES {
                return Err(LoadError::Limit("a file is too large"));
            }
            let bytes = std::fs::read(entry.path())?;
            if bytes.len() as u64 > MAX_FILE_BYTES {
                return Err(LoadError::Limit("a file is too large"));
            }
            tree.insert(rel, KitFile::new(bytes, is_executable(&meta)));
        } else {
            return Err(LoadError::Limit("a symbolic link or special file"));
        }
    }
    Ok(())
}

#[cfg(unix)]
fn is_executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_meta: &std::fs::Metadata) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_embedded_list_is_sorted_and_skips_hidden_files() {
        let paths: Vec<&str> = embedded::EMBEDDED.iter().map(|(path, _)| *path).collect();
        let mut sorted = paths.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(paths, sorted);
        assert!(paths.contains(&"kit.toml"));
        assert!(
            paths
                .iter()
                .all(|path| !path.split('/').any(|seg| seg.starts_with('.')))
        );
    }

    #[test]
    fn a_directory_loads_like_the_same_tree_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        let tree = embedded_tree();
        for (path, file) in tree.iter() {
            let target = dir.path().join(path);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(target, file.bytes()).unwrap();
        }
        std::fs::write(dir.path().join(".hidden"), b"skipped").unwrap();
        let kit = Kit::load_dir_with(dir.path(), &Policy::builtin()).unwrap();
        assert_eq!(kit.hash(), Kit::load_embedded().hash());
        // The same tree loaded as a variant is refused: it declares L0.
        assert!(matches!(Kit::load_dir(dir.path()), Err(LoadError::Invalid(_))));
        assert_eq!(kit.file("kit.toml"), tree.get("kit.toml").map(KitFile::bytes));
        assert_eq!(kit.file("missing"), None);
    }

    #[cfg(unix)]
    #[test]
    fn an_executable_file_in_a_directory_kit_above_l0_is_refused() {
        use crate::validate::{Rule, validate};
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("kit.toml"),
            "id = \"demo\"\nlayer = \"L3\"\nparent = \"".to_string() + &"a".repeat(64) + "\"\ncontext_cost = 0\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("review")).unwrap();
        let notes = dir.path().join("review/rubric.md");
        std::fs::write(&notes, "Block only on P0 and P1.").unwrap();
        assert_eq!(validate(&read_dir_tree(dir.path()).unwrap()), Ok(()));
        std::fs::set_permissions(&notes, std::fs::Permissions::from_mode(0o755)).unwrap();
        let findings = validate(&read_dir_tree(dir.path()).unwrap()).unwrap_err();
        assert!(
            findings
                .iter()
                .any(|f| f.path == "review/rubric.md" && f.rule == Rule::Executable),
            "{findings:?}"
        );
    }

    #[test]
    fn a_directory_walk_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("big.md"), vec![b'x'; MAX_FILE_BYTES as usize + 1]).unwrap();
        assert!(matches!(read_dir_tree(dir.path()), Err(LoadError::Limit(_))));

        let dir = tempfile::tempdir().unwrap();
        let deep = dir.path().join("a/b/c/d/e/f");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("x.md"), b"x").unwrap();
        assert!(matches!(read_dir_tree(dir.path()), Err(LoadError::Limit(_))));
        std::fs::remove_dir_all(dir.path().join("a/b/c/d/e/f")).unwrap();
        std::fs::write(dir.path().join("a/b/c/d/e/x.md"), b"x").unwrap();
        assert_eq!(read_dir_tree(dir.path()).unwrap().len(), 1);

        let dir = tempfile::tempdir().unwrap();
        for n in 0..=MAX_FILES {
            std::fs::write(dir.path().join(format!("{n}.md")), b"x").unwrap();
        }
        assert!(matches!(read_dir_tree(dir.path()), Err(LoadError::Limit(_))));
    }

    #[cfg(unix)]
    #[test]
    fn a_symbolic_link_is_refused_not_followed() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.md"), b"private").unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret.md"), dir.path().join("notes.md")).unwrap();
        assert!(matches!(read_dir_tree(dir.path()), Err(LoadError::Limit(_))));
    }
}
