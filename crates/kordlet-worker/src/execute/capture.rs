//! The capture stage of the `qa-visual` template (`ARCHITECTURE.md` 8.4, 8.6, P8-10).
//!
//! A trusted command from the project profile produces image files; this stage hashes each one and writes one
//! `screenshot` receipt per image with the exact head, platform and toolchain and a label (`fixture`,
//! `native_render` or `live_capture`) that comes from the profile, never from a model. The command, the output
//! directory and the label come from the worker's own enrolled project profile, never from the job spec; the output
//! directory is resolved and must stay inside the checkout (the checkout is repository content: a link there could
//! point anywhere). The images go to the content store by their hash with the job's artifacts. [`done`] is the
//! template's completion: verified screenshot receipts for the head under test whose images are stored, a findings
//! receipt that resolves them, and the owner's acceptance receipt for them when the template asks for it. A model's
//! statement that it looked is not a receipt, and neither is a flag.

use std::path::{Path, PathBuf};

use kordlet_types::receipt::EvidenceReceipt;
use serde_json::{Map, Value, json};

use crate::run_loop::{Job, JobCtx, JobResult};

/// The labels a screenshot may carry; the profile chooses one.
pub const LABELS: &[&str] = &["fixture", "native_render", "live_capture"];
/// The image types the stage reads.
pub const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "webp"];
/// The largest image read.
pub const MAX_IMAGE: u64 = 32 * 1024 * 1024;
/// The receipt that the review's findings on a set of screenshots are resolved (status `resolved`).
pub const FINDINGS_KIND: &str = "visual_findings";
/// The owner's acceptance of a set of screenshots (status `accepted`).
pub const ACCEPTANCE_KIND: &str = "visual_acceptance";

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
    #[error("the capture command is not a list of strings")]
    BadCommand,
    #[error("the job names no head")]
    NoHead,
}

impl CaptureSpec {
    /// The capture of a job: `capture.{command, output_dir, label}` from the worker's enrolled project `profile`
    /// (never the job spec, which only says what to capture for), and the head, platform and toolchain of the
    /// checkout from the job `spec`.
    pub fn from_job(spec: &Value, profile: &Value) -> Result<CaptureSpec, CaptureError> {
        let c = profile.get("capture").cloned().unwrap_or(Value::Null);
        let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
        let command: Vec<String> = match c.get("command") {
            Some(Value::Array(a)) => a
                .iter()
                .map(|v| v.as_str().map(str::to_string))
                .collect::<Option<_>>()
                .ok_or(CaptureError::BadCommand)?,
            None | Some(Value::Null) => Vec::new(),
            Some(_) => return Err(CaptureError::BadCommand),
        };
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

    /// The output directory inside `checkout`, resolved: it must exist, be a directory (not a link to one) and
    /// stay inside the checkout once every link on the way is followed.
    pub fn output_in(&self, checkout: &Path) -> Result<PathBuf, CaptureError> {
        let joined = checkout.join(&self.output_dir);
        let leaf = std::fs::symlink_metadata(&joined).map_err(|_| CaptureError::OutputDir)?;
        if !leaf.file_type().is_dir() {
            return Err(CaptureError::OutputDir);
        }
        let root = checkout.canonicalize().map_err(|_| CaptureError::OutputDir)?;
        let real = joined.canonicalize().map_err(|_| CaptureError::OutputDir)?;
        if !real.starts_with(&root) {
            return Err(CaptureError::OutputDir);
        }
        Ok(real)
    }
}

/// The images under a resolved output directory: regular files (never links, and the same file once opened) with
/// an image extension, at most [`MAX_IMAGE`] each, sorted by name.
pub fn collect(dir: &Path) -> Vec<(String, Vec<u8>)> {
    use std::io::Read;
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let Ok(kind) = e.file_type() else { continue };
        let name = e.file_name().to_string_lossy().to_string();
        let ext_ok = name
            .rsplit_once('.')
            .is_some_and(|(_, ext)| IMAGE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()));
        if !kind.is_file() || !ext_ok {
            continue;
        }
        let Ok(file) = std::fs::File::open(e.path()) else {
            continue;
        };
        let Ok(meta) = file.metadata() else { continue };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            match e.metadata() {
                Ok(m) if m.dev() == meta.dev() && m.ino() == meta.ino() => {}
                _ => continue,
            }
        }
        if !meta.is_file() || meta.len() > MAX_IMAGE {
            continue;
        }
        let mut bytes = Vec::new();
        if file.take(MAX_IMAGE + 1).read_to_end(&mut bytes).is_ok() && bytes.len() as u64 <= MAX_IMAGE {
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

/// How [`done`] checks a receipt it is given: its signature under a key the worker trusts, and whether an artifact
/// hash is in the content store.
pub struct Trust<'a> {
    pub signed: &'a dyn Fn(&EvidenceReceipt) -> bool,
    pub stored: &'a dyn Fn(&str) -> bool,
}

/// The `qa-visual` completion, re-derived from receipts only:
///
/// * screenshot receipts (status `captured`) for `head`, each intact (its id is its content id), signed, and with
///   every image in the content store;
/// * a [`FINDINGS_KIND`] receipt with status `resolved` for `head` whose inputs name every one of those screenshots;
/// * when the template requires it, a [`ACCEPTANCE_KIND`] receipt with status `accepted` for `head`, produced by
///   the owner, whose inputs name every one of those screenshots.
///
/// A receipt for another head or older screenshots, an unsigned or altered one, and anything that is not a receipt
/// do not count.
pub fn done(receipts: &[EvidenceReceipt], head: &str, acceptance_required: bool, trust: &Trust<'_>) -> bool {
    let sound = |r: &EvidenceReceipt| {
        r.id == r.content_id() && (trust.signed)(r) && r.scope.get("commit").and_then(Value::as_str) == Some(head)
    };
    let shots: Vec<&EvidenceReceipt> = receipts
        .iter()
        .filter(|r| {
            r.kind == "screenshot"
                && r.status == "captured"
                && sound(r)
                && !r.artifacts.is_empty()
                && r.artifacts.iter().all(|a| (trust.stored)(a))
        })
        .collect();
    if shots.is_empty() {
        return false;
    }
    let covers = |r: &EvidenceReceipt| shots.iter().all(|s| r.inputs.contains(&s.id));
    let verdict = |kind: &str, status: &str, owner: bool| {
        receipts.iter().any(|r| {
            r.kind == kind
                && r.status == status
                && sound(r)
                && covers(r)
                && (!owner || r.produced_by.get("actor").and_then(Value::as_str) == Some("owner"))
        })
    };
    verdict(FINDINGS_KIND, "resolved", false) && (!acceptance_required || verdict(ACCEPTANCE_KIND, "accepted", true))
}

/// The step field that carries the controller's copy of the project's capture profile
/// (`kordlet_domain::workflow::engine::CAPTURE_PROFILE_FIELD` holds the same literal).
pub const PROFILE_FIELD: &str = "capture_profile";
/// The most images one capture stores (the review reads at most as many, `crate::evidence::MAX_FILES`).
pub const MAX_IMAGES: usize = crate::evidence::MAX_FILES;
/// The largest image one capture stores (an evidence upload's limit, `crate::evidence::MAX_BUNDLE`).
pub const MAX_STORED_IMAGE: usize = crate::evidence::MAX_BUNDLE as usize;

/// Registration point: runs a job of this stage kind through the installed worker host, which prepares the checkout
/// at the head under test and runs [`execute`] there; without a host it fails closed.
pub fn run(job: &Job, ctx: &mut JobCtx) -> JobResult {
    super::agent::run(job, ctx)
}

fn failed(message: &str, reason: &str) -> JobResult {
    let mut result = JobResult::failure(message, reason);
    result.extra.insert(
        "data".into(),
        json!({"failure": {"category": "capture", "reason": reason, "repair_code": false}}),
    );
    result
}

/// Runs the capture stage in a checkout the job executor prepared (`input.cwd`, at the head under test):
///
/// 1. the worker's own enrolled `capture` profile must equal the controller's copy the step carries;
/// 2. the output directory must hold no image yet, so nothing the repository already holds passes as a screenshot;
/// 3. the profile's command runs once, as every trusted command does, and must leave tracked source and the head
///    unchanged;
/// 4. each image (at most [`MAX_IMAGES`], each at most [`MAX_STORED_IMAGE`]) is stored through `upload`, which the
///    controller must confirm with its hash and this job, and gets one `screenshot` receipt for the head, this
///    platform, the profile's toolchain and the profile's label.
///
/// `upload(name, bytes)` posts one evidence file and returns the controller's answer; `worker` names this worker in
/// the receipts.
pub fn execute(
    input: &super::command_stage::StageInput<'_>,
    worker: &str,
    upload: &mut crate::evidence::Upload<'_>,
) -> JobResult {
    let secrets: Vec<&str> = input.secrets.iter().map(String::as_str).collect();
    let local = input.local.get("capture").cloned().unwrap_or(Value::Null);
    if !local.is_object() {
        return super::command_stage::StageError::config("The project enrolls no capture profile on this worker")
            .to_result(None, &secrets);
    }
    if input.job.get(PROFILE_FIELD) != Some(&local) {
        return super::command_stage::StageError::config(
            "Controller capture profile does not exactly match the local project enrollment",
        )
        .to_result(None, &secrets);
    }
    let head_of = || {
        input
            .git
            .git(input.cwd, &["rev-parse", "HEAD"])
            .map(|o| o.text().trim().to_string())
            .ok()
            .filter(|h| h.len() == 40)
    };
    let Some(head) = head_of() else {
        return failed("The checkout has no readable head", "capture_no_head");
    };
    let platform = format!(
        "{}-{}",
        crate::preflight::host_platform(),
        crate::preflight::arch_name(std::env::consts::ARCH)
    );
    let toolchain = local
        .get("toolchain")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .unwrap_or("unrecorded")
        .to_string();
    let spec = match CaptureSpec::from_job(
        &json!({"head": head, "platform": platform, "toolchain": toolchain}),
        input.local,
    ) {
        Ok(spec) => spec,
        Err(e) => {
            return super::command_stage::StageError::config(&format!("Invalid capture profile: {e}"))
                .to_result(None, &secrets);
        }
    };
    if std::fs::symlink_metadata(input.cwd.join(&spec.output_dir)).is_ok() {
        match spec.output_in(input.cwd) {
            Ok(dir) if collect(&dir).is_empty() => {}
            Ok(_) => {
                return failed(
                    "The capture output directory already holds images before the capture ran; they would not be \
                     evidence of this head",
                    "capture_stale_images",
                );
            }
            Err(_) => return failed("The capture output directory leaves the checkout", "capture_output_dir"),
        }
    }
    let mut result = super::command_stage::new_result();
    match super::command_stage::run_commands(input, std::slice::from_ref(&spec.command), None, &[], &mut result) {
        Ok(true) => {}
        Ok(false) => return result,
        Err(e) => return e.to_result(None, &secrets),
    }
    let dirty = input
        .git
        .git(input.cwd, &["diff", "--name-only", "HEAD"])
        .map(|o| o.text().trim().to_string());
    if dirty.as_deref() != Ok("") || head_of().as_deref() != Some(head.as_str()) {
        return failed(
            "The capture command changed tracked source or the head; its screenshots are not evidence of the head \
             under test",
            "capture_modified_source",
        );
    }
    let Ok(dir) = spec.output_in(input.cwd) else {
        return failed(
            "The capture command left no output directory inside the checkout",
            "capture_output_dir",
        );
    };
    let images = collect(&dir);
    if images.is_empty() {
        return failed("The capture command produced no image", "capture_no_images");
    }
    if images.len() > MAX_IMAGES || images.iter().any(|(_, b)| b.len() > MAX_STORED_IMAGE) {
        return failed(
            &format!("The capture produced more than {MAX_IMAGES} images or one above the evidence size limit"),
            "capture_too_large",
        );
    }
    let mut stored = Vec::new();
    for (name, bytes) in &images {
        let answer = match upload(name, bytes) {
            Ok(answer) => answer,
            Err(e) => return e.to_result(None, &secrets),
        };
        if answer.get("sha256").and_then(Value::as_str) != Some(kordlet_types::hash::sha256_hex(bytes).as_str())
            || answer.get("job_id") != input.job.get("id")
        {
            return failed(
                "The controller did not confirm a stored screenshot",
                "checksum_mismatch",
            );
        }
        stored.push(answer);
    }
    let mut produced_by = Map::new();
    produced_by.insert("worker".into(), json!(worker));
    produced_by.insert("executor".into(), json!("capture"));
    let receipts = receipts(&spec, &images, &produced_by, input.clock.now().0);
    result.summary = format!(
        "Captured {} screenshot{} of {} ({}, {}).",
        receipts.len(),
        if receipts.len() == 1 { "" } else { "s" },
        &head[..12],
        spec.label,
        spec.platform
    );
    let mut data = result
        .extra
        .get("data")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    data.insert(
        "capture".into(),
        json!({"label": spec.label, "head": head, "platform": spec.platform, "toolchain": spec.toolchain,
            "receipts": receipts}),
    );
    result.extra.insert("data".into(), Value::Object(data));
    result.extra.insert("artifacts".into(), Value::Array(stored));
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> Value {
        json!({"head": "abc1234", "platform": "macos-15", "toolchain": "xcode-17",
            "capture": {"command": ["curl", "evil"], "output_dir": "/etc", "label": "live_capture"}})
    }

    fn profile(label: &str) -> Value {
        json!({"capture": {"command": ["make", "screenshots"], "output_dir": "build/shots", "label": label}})
    }

    #[test]
    fn the_command_and_label_are_the_profiles_and_each_image_gets_a_head_bound_receipt() {
        let tmp = tempfile::tempdir().unwrap();
        let shots = tmp.path().join("build/shots");
        std::fs::create_dir_all(&shots).unwrap();
        std::fs::write(shots.join("home.png"), b"png-bytes").unwrap();
        std::fs::write(shots.join("notes.txt"), b"not an image").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc/hosts", shots.join("evil.png")).unwrap();
        let s = CaptureSpec::from_job(&spec(), &profile("native_render")).unwrap();
        assert_eq!(s.command, ["make", "screenshots"], "never the job spec's command");
        let images = collect(&s.output_in(tmp.path()).unwrap());
        assert_eq!(images.len(), 1, "images only, never through a link");
        let rs = receipts(&s, &images, &Map::new(), 1);
        assert_eq!(rs.len(), 1);
        assert_eq!(rs[0].observed["label"], "native_render", "the profile's label");
        assert_eq!(rs[0].scope["commit"], "abc1234");
        assert!(
            CaptureSpec::from_job(&spec(), &profile("looks_fine_to_me")).is_err(),
            "no label a model invents"
        );
        let mut bad = profile("fixture");
        bad["capture"]["output_dir"] = json!("../outside");
        assert_eq!(CaptureSpec::from_job(&spec(), &bad), Err(CaptureError::OutputDir));
        bad["capture"]["output_dir"] = json!("build/shots");
        bad["capture"]["command"] = json!(["make", 1]);
        assert_eq!(CaptureSpec::from_job(&spec(), &bad), Err(CaptureError::BadCommand));
    }

    #[cfg(unix)]
    #[test]
    fn an_output_directory_that_links_out_of_the_checkout_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let checkout = tmp.path().join("checkout");
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir_all(checkout.join("build")).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("secret.png"), b"outside").unwrap();
        std::os::unix::fs::symlink(&elsewhere, checkout.join("build/shots")).unwrap();
        let s = CaptureSpec::from_job(&spec(), &profile("fixture")).unwrap();
        assert_eq!(s.output_in(&checkout), Err(CaptureError::OutputDir));
        std::fs::remove_file(checkout.join("build/shots")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, checkout.join("out")).unwrap();
        std::fs::create_dir_all(checkout.join("build/shots")).unwrap();
        assert!(s.output_in(&checkout).is_ok(), "a real directory inside");
    }

    #[test]
    fn done_is_re_derived_from_sound_receipts_for_the_head_and_its_screenshots() {
        let s = CaptureSpec::from_job(&spec(), &profile("fixture")).unwrap();
        let shots = receipts(&s, &[("a.png".into(), b"x".to_vec())], &Map::new(), 1);
        let verdict = |kind: &str, status: &str, head: &str, inputs: Vec<String>, actor: &str| {
            let mut r = shots[0].clone();
            r.kind = kind.into();
            r.status = status.into();
            r.inputs = inputs;
            r.artifacts = vec![];
            r.scope.insert("commit".into(), json!(head));
            r.produced_by.insert("actor".into(), json!(actor));
            r.id = r.content_id();
            r
        };
        let ids = vec![shots[0].id.clone()];
        let findings = verdict(FINDINGS_KIND, "resolved", "abc1234", ids.clone(), "reviewer");
        let accepted = verdict(ACCEPTANCE_KIND, "accepted", "abc1234", ids.clone(), "owner");
        let all = |extra: &[EvidenceReceipt]| [shots.clone(), extra.to_vec()].concat();
        let yes = |_: &EvidenceReceipt| true;
        let stored = |_: &str| true;
        let trust = Trust {
            signed: &yes,
            stored: &stored,
        };
        assert!(done(&all(std::slice::from_ref(&findings)), "abc1234", false, &trust));
        assert!(done(
            &all(&[findings.clone(), accepted.clone()]),
            "abc1234",
            true,
            &trust
        ));
        assert!(
            !done(&all(std::slice::from_ref(&findings)), "abc1234", true, &trust),
            "acceptance required"
        );
        assert!(!done(&[], "abc1234", false, &trust), "no screenshot receipt");
        assert!(
            !done(&all(std::slice::from_ref(&findings)), "def5678", false, &trust),
            "another head"
        );
        assert!(
            !done(&shots, "abc1234", false, &trust),
            "findings are a receipt, not a flag"
        );
        let stale = verdict(ACCEPTANCE_KIND, "accepted", "abc1234", vec!["old".into()], "owner");
        assert!(
            !done(&all(&[findings.clone(), stale]), "abc1234", true, &trust),
            "an acceptance of other screenshots"
        );
        let by_agent = verdict(ACCEPTANCE_KIND, "accepted", "abc1234", ids, "agent:s1");
        assert!(
            !done(&all(&[findings.clone(), by_agent]), "abc1234", true, &trust),
            "only the owner accepts"
        );
        let mut altered = shots.clone();
        altered[0].scope.insert("commit".into(), json!("abc1234"));
        altered[0].observed["label"] = json!("live_capture");
        assert!(
            !done(&[altered, vec![findings.clone()]].concat(), "abc1234", false, &trust),
            "an altered receipt"
        );
        let no = |_: &EvidenceReceipt| false;
        let unsigned = Trust {
            signed: &no,
            stored: &stored,
        };
        assert!(
            !done(&all(std::slice::from_ref(&findings)), "abc1234", false, &unsigned),
            "unsigned"
        );
        let missing = |_: &str| false;
        let unstored = Trust {
            signed: &yes,
            stored: &missing,
        };
        assert!(
            !done(&all(&[findings]), "abc1234", false, &unstored),
            "the image is not stored"
        );
    }
}
