//! Loading kits: the builtin L0 kit compiled into the binary, a kit tree held in memory, or a kit directory.
//!
//! Every kit is validated when it is loaded (`crate::validate`), so a loaded kit always renders every prompt key.

use std::path::Path;

use crate::format::{Kit, KitFile, KitTree, Manifest};
use crate::hash::tree_hash;
use crate::validate::{Finding, missing_templates, validate};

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
        match Kit::from_tree(embedded_tree()) {
            Ok(kit) => kit,
            Err(err) => panic!("the builtin kit is invalid: {err}"),
        }
    }

    /// Validates a tree and makes it a kit. A kit renders every prompt key, so on top of `validate` (which requires
    /// the templates of L0 only, because higher layers replace templates file by file) every key needs a template.
    pub fn from_tree(tree: KitTree) -> Result<Kit, LoadError> {
        validate(&tree).map_err(LoadError::Invalid)?;
        let manifest = Manifest::of(&tree).expect("a validated kit has a manifest");
        let missing = missing_templates(&tree, &manifest.workflow);
        if !missing.is_empty() {
            return Err(LoadError::Invalid(missing));
        }
        let hash = tree_hash(&tree);
        Ok(Kit { tree, manifest, hash })
    }

    /// Reads a kit directory (hidden files and directories are skipped) and validates it.
    pub fn load_dir(dir: &Path) -> Result<Kit, LoadError> {
        Kit::from_tree(read_dir_tree(dir)?)
    }

    /// The bytes of one kit file.
    pub fn file(&self, path: &str) -> Option<&[u8]> {
        self.tree.get(path).map(KitFile::bytes)
    }
}

/// Reads every non-hidden file under `dir` into a tree, keeping the executable bit where the platform has one.
pub fn read_dir_tree(dir: &Path) -> Result<KitTree, LoadError> {
    let mut tree = KitTree::new();
    walk(dir, "", &mut tree)?;
    Ok(tree)
}

fn walk(dir: &Path, prefix: &str, tree: &mut KitTree) -> Result<(), LoadError> {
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
            walk(&entry.path(), &format!("{rel}/"), tree)?;
        } else {
            // A symbolic link or other special file is kept as an entry the validator rejects by its bit.
            let meta = std::fs::metadata(entry.path())?;
            let bytes = if meta.is_file() {
                std::fs::read(entry.path())?
            } else {
                Vec::new()
            };
            tree.insert(rel, KitFile::new(bytes, is_executable(&meta) || kind.is_symlink()));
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
        let kit = Kit::load_dir(dir.path()).unwrap();
        assert_eq!(kit.hash(), Kit::load_embedded().hash());
        assert_eq!(kit.file("kit.toml"), tree.get("kit.toml").map(KitFile::bytes));
        assert_eq!(kit.file("missing"), None);
    }

    #[cfg(unix)]
    #[test]
    fn an_executable_file_in_a_directory_kit_above_l0_is_refused() {
        use crate::validate::Rule;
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
}
