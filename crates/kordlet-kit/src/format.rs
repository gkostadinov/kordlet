//! The kit format: the files of a kit and the handle that renders them (`ARCHITECTURE.md` 7.2).
//!
//! A kit is a tree of files addressed by relative, `/`-separated paths. `kit.toml` is its manifest. Every file is
//! hashed byte for byte, so a prompt template is rendered exactly as written: a template that should not end with a
//! newline is stored without one.

use std::borrow::Cow;
use std::collections::BTreeMap;

use serde::Deserialize;

/// The manifest file of every kit.
pub const MANIFEST: &str = "kit.toml";

// The always-on list decides the validator's size cap, so it lives in the frozen `validate.rs`.
pub use crate::validate::ALWAYS_ON;

/// The workflow whose prompts a kit holds when its manifest names none.
pub const DEFAULT_WORKFLOW: &str = "code-change";

/// A kit layer, from the builtin kit to the most specific (`ARCHITECTURE.md` 7.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Layer {
    /// `builtin`: ships in the repository. The only layer that may hold executable content.
    L0,
    /// `global`: all of the owner's work.
    L1,
    /// `executor`: one executor family.
    L2,
    /// `project`: one project.
    L3,
    /// `project x executor`.
    L4,
}

impl Layer {
    /// Every layer, least specific first.
    pub const ALL: [Layer; 5] = [Layer::L0, Layer::L1, Layer::L2, Layer::L3, Layer::L4];

    /// The manifest spelling: `L0` to `L4`.
    pub fn as_str(self) -> &'static str {
        match self {
            Layer::L0 => "L0",
            Layer::L1 => "L1",
            Layer::L2 => "L2",
            Layer::L3 => "L3",
            Layer::L4 => "L4",
        }
    }

    /// Parses the manifest spelling.
    pub fn parse(text: &str) -> Option<Layer> {
        Layer::ALL.into_iter().find(|layer| layer.as_str() == text)
    }
}

/// `kit.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// The kit's name: lower case letters, digits and dashes.
    pub id: String,
    /// The layer this kit belongs to.
    pub layer: Layer,
    /// The variant this one was derived from (64 lower hex), absent for L0.
    pub parent: Option<String>,
    /// The workflow whose prompts live under `prompts/<workflow>/`.
    pub workflow: String,
    /// Declared characters of always-on text; the validator checks it against the measured cost.
    pub context_cost: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    id: String,
    layer: String,
    #[serde(default)]
    parent: Option<String>,
    #[serde(default)]
    workflow: Option<String>,
    context_cost: u64,
}

/// Why a manifest could not be read. Never carries file content.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ManifestError {
    #[error("the kit has no kit.toml")]
    Missing,
    #[error("kit.toml is not UTF-8")]
    Encoding,
    #[error("kit.toml does not parse: {0}")]
    Syntax(String),
    #[error("kit.toml names an unknown layer")]
    Layer,
}

impl Manifest {
    /// Parses `kit.toml`. Field values are checked by the validator, not here.
    pub fn parse(bytes: &[u8]) -> Result<Manifest, ManifestError> {
        let text = std::str::from_utf8(bytes).map_err(|_| ManifestError::Encoding)?;
        let raw: RawManifest = toml::from_str(text).map_err(|err| ManifestError::Syntax(err.message().to_string()))?;
        Ok(Manifest {
            id: raw.id,
            layer: Layer::parse(&raw.layer).ok_or(ManifestError::Layer)?,
            parent: raw.parent,
            workflow: raw.workflow.unwrap_or_else(|| DEFAULT_WORKFLOW.to_string()),
            context_cost: raw.context_cost,
        })
    }

    /// Reads the manifest of a tree.
    pub fn of(tree: &KitTree) -> Result<Manifest, ManifestError> {
        Manifest::parse(tree.get(MANIFEST).ok_or(ManifestError::Missing)?.bytes())
    }
}

/// One file of a kit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KitFile {
    bytes: Cow<'static, [u8]>,
    executable: bool,
}

impl KitFile {
    /// A file with its bytes and whether its executable bit is set. The bit is not part of the hash.
    pub fn new(bytes: impl Into<Cow<'static, [u8]>>, executable: bool) -> KitFile {
        KitFile {
            bytes: bytes.into(),
            executable,
        }
    }

    /// A non-executable text file.
    pub fn text(text: impl Into<String>) -> KitFile {
        KitFile::new(text.into().into_bytes(), false)
    }

    /// The file's bytes.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The file as UTF-8 text, if it is.
    pub fn as_str(&self) -> Option<&str> {
        std::str::from_utf8(&self.bytes).ok()
    }

    /// Whether the file system marked it executable.
    pub fn executable(&self) -> bool {
        self.executable
    }
}

/// The files of a kit by relative path, sorted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KitTree {
    files: BTreeMap<String, KitFile>,
}

impl KitTree {
    /// An empty tree.
    pub fn new() -> KitTree {
        KitTree::default()
    }

    /// Adds or replaces a file.
    pub fn insert(&mut self, path: impl Into<String>, file: KitFile) {
        self.files.insert(path.into(), file);
    }

    /// Removes a file.
    pub fn remove(&mut self, path: &str) -> Option<KitFile> {
        self.files.remove(path)
    }

    /// One file.
    pub fn get(&self, path: &str) -> Option<&KitFile> {
        self.files.get(path)
    }

    /// Every file, sorted by path.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &KitFile)> {
        self.files.iter().map(|(path, file)| (path.as_str(), file))
    }

    /// Every path, sorted.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.files.keys().map(String::as_str)
    }

    /// The number of files.
    pub fn len(&self) -> usize {
        self.files.len()
    }

    /// Whether the tree holds no file.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

/// A loaded, validated kit. `Kit::load_embedded` returns the built-in L0 kit.
#[derive(Debug, Clone)]
pub struct Kit {
    pub(crate) tree: KitTree,
    pub(crate) manifest: Manifest,
    pub(crate) hash: String,
}

impl Kit {
    /// The kit's manifest.
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// The kit's files.
    pub fn tree(&self) -> &KitTree {
        &self.tree
    }

    /// The path of a prompt template: `prompts/<workflow>/<key name>.md`.
    pub fn prompt_path(&self, key: kordlet_domain::PromptKey) -> String {
        prompt_path(&self.manifest.workflow, key)
    }
}

/// The path of one prompt template of a workflow.
pub fn prompt_path(workflow: &str, key: kordlet_domain::PromptKey) -> String {
    format!("prompts/{workflow}/{}.md", key.name())
}

/// `review/standards.toml`: the severity labels and the review texts v1 composes around the rubric.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ReviewStandards {
    pub severity: Severity,
}

/// The severity section of `review/standards.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Severity {
    /// Every label, most severe first, without brackets.
    pub labels: Vec<String>,
    /// The labels that block approval.
    pub blocking: Vec<String>,
    /// The heading under which a review lists non-blocking findings.
    pub follow_up_heading: String,
}

impl ReviewStandards {
    /// The path of the standards file in a kit.
    pub const PATH: &'static str = "review/standards.toml";

    /// Parses the standards file. Unknown sections are kept for the domain, which reads them through `Prompts::data`.
    pub fn parse(text: &str) -> Result<ReviewStandards, String> {
        toml::from_str(text).map_err(|err| err.message().to_string())
    }

    /// The labelled findings of a review summary, as `(label, line)`, in order. A line is a finding when it starts
    /// with a label, after an optional list marker (`-`, `*`, `+` or `1.`): a label mentioned inside a sentence, as in
    /// "No [P0]/[P1] defects found", is not a finding.
    pub fn findings<'a>(&self, summary: &'a str) -> Vec<(&str, &'a str)> {
        let mut out = Vec::new();
        for line in summary.lines() {
            let body = strip_list_marker(line.trim());
            if let Some(label) = self
                .severity
                .labels
                .iter()
                .find(|label| body.starts_with(&format!("[{label}]")))
            {
                out.push((label.as_str(), line.trim()));
            }
        }
        out
    }

    /// Whether the summary lists a finding with a blocking label.
    ///
    /// Advisory only. v1 gates approval on the reviewer's `approved` field alone; a caller that also refused on this
    /// would differ from v1 and must flag the difference (`BUILD_PLAN.md` R4) before using it for approval.
    pub fn has_blocking(&self, summary: &str) -> bool {
        self.findings(summary)
            .iter()
            .any(|(label, _)| self.severity.blocking.iter().any(|b| b == label))
    }

    /// The non-blocking findings listed under the follow-up heading, one per line, in order.
    pub fn follow_ups<'a>(&self, summary: &'a str) -> Vec<&'a str> {
        let Some(at) = summary.find(&self.severity.follow_up_heading) else {
            return Vec::new();
        };
        let rest = &summary[at + self.severity.follow_up_heading.len()..];
        self.findings(rest)
            .into_iter()
            .filter(|(label, _)| !self.severity.blocking.iter().any(|b| b == label))
            .map(|(_, line)| line)
            .collect()
    }
}

/// A line without a leading list marker: `- `, `* `, `+ ` or `<digits>. ` / `<digits>) `.
fn strip_list_marker(line: &str) -> &str {
    if let Some(rest) = line.strip_prefix(['-', '*', '+']) {
        return rest.trim_start();
    }
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0
        && let Some(rest) = line[digits..].strip_prefix(['.', ')'])
    {
        return rest.trim_start();
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_parses_and_defaults_the_workflow() {
        let manifest = Manifest::parse(b"id = \"demo\"\nlayer = \"L3\"\nparent = \"ab\"\ncontext_cost = 12\n").unwrap();
        assert_eq!(manifest.layer, Layer::L3);
        assert_eq!(manifest.workflow, DEFAULT_WORKFLOW);
        assert_eq!(manifest.parent.as_deref(), Some("ab"));
        assert_eq!(
            Manifest::parse(b"id = \"demo\"\nlayer = \"L9\"\ncontext_cost = 0\n"),
            Err(ManifestError::Layer)
        );
        assert!(matches!(
            Manifest::parse(b"id = \"demo\"\nlayer = \"L0\"\ncontext_cost = 0\nextra = 1\n"),
            Err(ManifestError::Syntax(_))
        ));
        assert_eq!(Manifest::of(&KitTree::new()), Err(ManifestError::Missing));
    }

    #[test]
    fn layers_round_trip() {
        for layer in Layer::ALL {
            assert_eq!(Layer::parse(layer.as_str()), Some(layer));
        }
        assert!(Layer::L0 < Layer::L4);
    }

    #[test]
    fn review_standards_split_blocking_findings_from_follow_ups() {
        let standards = ReviewStandards::parse(
            "[severity]\nlabels = [\"P0\", \"P1\", \"P2\", \"P3\"]\nblocking = [\"P0\", \"P1\"]\nfollow_up_heading = \"Follow-ups:\"\n",
        )
        .unwrap();
        let summary = "Implements the page.\nFollow-ups:\n- [P2] An empty list shows no hint.\n- [P3] Extra test.\n";
        assert!(!standards.has_blocking(summary));
        assert_eq!(
            standards.follow_ups(summary),
            vec!["- [P2] An empty list shows no hint.", "- [P3] Extra test."]
        );
        assert!(standards.has_blocking("[P1] Crash on save."));
        assert!(standards.has_blocking("Summary.\n2. [P0] Data loss."));
        // A label mentioned inside a sentence is not a finding.
        assert!(!standards.has_blocking("No [P0]/[P1] defects found."));
        assert!(standards.findings("Fixes the [P2] from last round.").is_empty());
        assert!(standards.follow_ups("No heading here.").is_empty());
    }
}
