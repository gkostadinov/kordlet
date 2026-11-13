//! The capture stage of the `qa-visual` template (`ARCHITECTURE.md` 8.4, 8.6, P8-10).
//!
//! A trusted command from the project profile produces image files; this stage hashes each one and writes one
//! `screenshot` receipt per image with the exact head, platform and toolchain and a label (`fixture`,
//! `native_render` or `live_capture`) that comes from the profile, never from a model. The images go to the content
//! store by their hash with the job's artifacts. [`done`] is the template's completion: screenshot receipts for the
//! head under test, resolved findings, and the owner's acceptance when the template asks for it. A model's statement
//! that it looked is not a receipt.

use std::path::Path;

use kordlet_types::receipt::EvidenceReceipt;
use serde_json::{Map, Value, json};

use crate::run_loop::{Job, JobCtx, JobResult};

/// The labels a screenshot may carry; the profile chooses one.
pub const LABELS: &[&str] = &["fixture", "native_render", "live_capture"];
/// The image types the stage reads.
pub const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "webp"];
/// The largest image read.
pub const MAX_IMAGE: u64 = 32 * 1024 * 1024;

/// What the capture is told: from the job spec, which the controller builds from the project profile.
#[derive(Debug, Clone, PartialEq)]
pub struct CaptureSpec {
    pub command: Vec<String>,
    /// Where the command writes images, relative to the checkout.
    pub output_dir: String,
    pub label: String,
    pub head: String,
    pub platform: String,
    pub toolchain: String,
}

/// Why a capture could not be described or run.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CaptureError {
    #[error("the project profile names no capture command")]
    NoCommand,
    #[error("the profile's label is not fixture, native_render or live_capture")]
    Label,
    #[error("the output directory leaves the checkout")]
    OutputDir,
    #[error("the job names no head")]
    NoHead,
}

impl CaptureSpec {
    /// Reads the capture from a job spec: `capture.{command, output_dir, label}` from the project profile, and the
    /// head, platform and toolchain of the checkout.
    pub fn from_job(spec: &Value) -> Result<CaptureSpec, CaptureError> {
        let c = spec.get("capture").cloned().unwrap_or(Value::Null);
        let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
        let command: Vec<String> = c
            .get("command")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        if command.is_empty() {
            return Err(CaptureError::NoCommand);
        }
        let label = s(&c, "label");
        if !LABELS.contains(&label.as_str()) {
            return Err(CaptureError::Label);
        }
        let output_dir = s(&c, "output_dir");
        let p = Path::new(&output_dir);
        if output_dir.is_empty()
            || p.is_absolute()
            || p.components().any(|x| !matches!(x, std::path::Component::Normal(_)))
        {
            return Err(CaptureError::OutputDir);
        }
        let head = s(spec, "head");
        if head.is_empty() {
            return Err(CaptureError::NoHead);
        }
        Ok(CaptureSpec {
            command,
            output_dir,
            label,
            head,
            platform: s(spec, "platform"),
            toolchain: s(spec, "toolchain"),
        })
    }
}

/// The images under a directory: regular files (never links) with an image extension, sorted by name.
pub fn collect(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let Ok(kind) = e.file_type() else { continue };
        let name = e.file_name().to_string_lossy().to_string();
        let ext_ok = name
            .rsplit_once('.')
            .is_some_and(|(_, ext)| IMAGE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()));
        if kind.is_file()
            && ext_ok
            && e.metadata().is_ok_and(|m| m.len() <= MAX_IMAGE)
            && let Ok(bytes) = std::fs::read(e.path())
        {
            out.push((name, bytes));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// One `screenshot` receipt per image, scoped to the head, platform and toolchain, labelled from the profile.
pub fn receipts(
    spec: &CaptureSpec,
    images: &[(String, Vec<u8>)],
    produced_by: &Map<String, Value>,
    at_us: i64,
) -> Vec<EvidenceReceipt> {
    images
        .iter()
        .map(|(name, bytes)| {
            let sha = kordlet_types::hash::sha256_hex(bytes);
            let mut scope = Map::new();
            scope.insert("commit".into(), json!(spec.head));
            scope.insert("platform".into(), json!(spec.platform));
            scope.insert("toolchain".into(), json!(spec.toolchain));
            let mut r = EvidenceReceipt {
                id: String::new(),
                kind: "screenshot".into(),
                schema_ver: 1,
                subject: format!("capture:{name}"),
                target: None,
                inputs: vec![],
                observed: json!({"file": name, "bytes": bytes.len(), "label": spec.label}),
                artifacts: vec![sha],
                status: "captured".into(),
                not_established: "that the screen is correct: that is the review's and the owner's to say".into(),
                scope,
                produced_by: produced_by.clone(),
                at_us,
                signature: None,
            };
            r.id = r.content_id();
            r
        })
        .collect()
}

/// The `qa-visual` completion: at least one screenshot receipt for `head`, resolved findings, and the acceptance
/// receipt when the template requires it. Receipts for another head, and anything that is not a receipt (a model's
/// statement), do not count.
pub fn done(
    receipts: &[EvidenceReceipt],
    head: &str,
    findings_resolved: bool,
    acceptance_required: bool,
    accepted: bool,
) -> bool {
    let shots = receipts.iter().any(|r| {
        r.kind == "screenshot" && r.scope.get("commit").and_then(Value::as_str) == Some(head) && !r.artifacts.is_empty()
    });
    shots && findings_resolved && (!acceptance_required || accepted)
}

/// Registration point: runs a job of this stage kind. The capture command runs only through the job executor, in a
/// prepared checkout, like every trusted command.
pub fn run(job: &Job, ctx: &mut JobCtx) -> JobResult {
    let _ = ctx;
    let summary = match CaptureSpec::from_job(&job.spec) {
        Ok(_) => "The capture stage runs only through the job executor with a prepared checkout".to_string(),
        Err(e) => e.to_string(),
    };
    JobResult {
        ok: false,
        summary,
        extra: Map::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(label: &str) -> Value {
        json!({"head": "abc1234", "platform": "macos-15", "toolchain": "xcode-17",
            "capture": {"command": ["make", "screenshots"], "output_dir": "build/shots", "label": label}})
    }

    #[test]
    fn the_label_is_the_profiles_and_each_image_gets_a_head_bound_receipt() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("home.png"), b"png-bytes").unwrap();
        std::fs::write(tmp.path().join("notes.txt"), b"not an image").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc/hosts", tmp.path().join("evil.png")).unwrap();
        let s = CaptureSpec::from_job(&spec("native_render")).unwrap();
        let images = collect(tmp.path());
        assert_eq!(images.len(), 1, "images only, never through a link");
        let rs = receipts(&s, &images, &Map::new(), 1);
        assert_eq!(rs.len(), 1);
        assert_eq!(rs[0].observed["label"], "native_render", "the profile's label");
        assert_eq!(rs[0].scope["commit"], "abc1234");
        assert!(
            CaptureSpec::from_job(&spec("looks_fine_to_me")).is_err(),
            "no label a model invents"
        );
        let mut bad = spec("fixture");
        bad["capture"]["output_dir"] = json!("../outside");
        assert_eq!(CaptureSpec::from_job(&bad), Err(CaptureError::OutputDir));
    }

    #[test]
    fn done_needs_receipts_for_the_head_under_test() {
        let s = CaptureSpec::from_job(&spec("fixture")).unwrap();
        let rs = receipts(&s, &[("a.png".into(), b"x".to_vec())], &Map::new(), 1);
        assert!(
            !done(&[], "abc1234", true, false, false),
            "no screenshot receipt, not done"
        );
        assert!(
            !done(&rs, "def5678", true, false, false),
            "a receipt for another head does not count"
        );
        assert!(!done(&rs, "abc1234", false, false, false), "unresolved findings");
        assert!(!done(&rs, "abc1234", true, true, false), "acceptance required");
        assert!(done(&rs, "abc1234", true, true, true));
    }
}
