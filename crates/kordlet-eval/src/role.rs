//! The `eval` role (`ARCHITECTURE.md` 7.4, P7-02): the process that owns `eval.db`, the gate and the sealed material.
//!
//! `kordlet eval --config <file>` reads `eval_dir`, the host's custody isolation fact (`custody`, `isolated` or
//! `shared_user`; anything else, or nothing, is `shared_user`) and optionally the worker's numeric user id
//! (`worker_uid`). It makes the eval directory private, attests its isolation level (a read as the worker identity
//! must fail for `os_user`), opens the store (creating gate and sealed material only on an isolated host) and reports
//! one status line. The eval role reaches the controller only over the local IPC of `kordlet_net::ipc` with a peer
//! rule; the serving loop arrives with the replay runner and the Learning API (P7-04, P7-09).

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use kordlet_net::LiveGrant;

use crate::isolation::{IsolationLevel, ReadProbe, attest};
use crate::modes::Custody;
use crate::store::EvalStore;

/// The role's configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct EvalConfig {
    pub eval_dir: PathBuf,
    pub custody: Custody,
    pub worker_uid: Option<u32>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    eval_dir: PathBuf,
    #[serde(default)]
    custody: Option<String>,
    #[serde(default)]
    worker_uid: Option<u32>,
}

/// Parses the role's configuration file.
pub fn parse_config(text: &str) -> Result<EvalConfig, String> {
    let raw: RawConfig = toml::from_str(text).map_err(|e| e.message().to_string())?;
    if !raw.eval_dir.is_absolute() {
        return Err("eval_dir must be an absolute path".into());
    }
    Ok(EvalConfig {
        eval_dir: raw.eval_dir,
        custody: Custody::parse(raw.custody.as_deref().unwrap_or("")),
        worker_uid: raw.worker_uid,
    })
}

/// Whether the worker's user could read a path, from its owner and mode: a probe that needs no second process.
pub struct OwnershipProbe {
    pub worker_uid: Option<u32>,
}

impl ReadProbe for OwnershipProbe {
    fn worker_can_read(&self, path: &Path) -> Option<bool> {
        let worker = self.worker_uid?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            // Root reads everything: a worker running as root is never kept out by permissions.
            if worker == 0 {
                return Some(true);
            }
            let file = std::fs::metadata(path).ok()?;
            let dir = std::fs::metadata(path.parent()?).ok()?;
            let readable = |m: &std::fs::Metadata, bits_owner: u32, bits_other: u32| {
                if m.uid() == worker {
                    m.mode() & bits_owner != 0
                } else {
                    // Group membership is not resolved here: group bits count as readable, failing toward
                    // sandbox_only.
                    m.mode() & (bits_other | (bits_other << 3)) != 0
                }
            };
            Some(readable(&dir, 0o100, 0o001) && readable(&file, 0o400, 0o004))
        }
        #[cfg(not(unix))]
        {
            let _ = (worker, path);
            None
        }
    }
}

/// Prepares the eval directory and store; answers the status the role reports.
pub fn prepare(config: &EvalConfig) -> Result<serde_json::Value, String> {
    crate::isolation::prepare(&config.eval_dir).map_err(|e| e.to_string())?;
    let level = attest(
        &config.eval_dir,
        &OwnershipProbe {
            worker_uid: config.worker_uid,
        },
    );
    let store = EvalStore::open(&config.eval_dir, config.custody, level).map_err(|e| e.to_string())?;
    Ok(serde_json::json!({
        "isolation": level.as_str(),
        "custody": config.custody.as_str(),
        "gate_material": store.hidden().is_some(),
        "learning_modes": if config.custody == Custody::Isolated && level == IsolationLevel::OsUser {
            "off observe shadow auto"
        } else {
            "off observe"
        },
    }))
}

/// Runs the eval role with a grant issued by the binary.
pub fn run(grant: LiveGrant, config: &Path) -> ExitCode {
    let _ = grant.reason();
    let text = match std::fs::read_to_string(config) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("kordlet eval: the configuration cannot be read ({:?})", e.kind());
            return ExitCode::FAILURE;
        }
    };
    let parsed = match parse_config(&text) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("kordlet eval: bad configuration: {e}");
            return ExitCode::FAILURE;
        }
    };
    match prepare(&parsed) {
        Ok(status) => {
            println!("{status}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("kordlet eval: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_role_fails_closed_on_custody_and_creates_no_gate_on_a_shared_host() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("eval");
        let cfg = parse_config(&format!("eval_dir = {:?}\n", dir.display().to_string())).unwrap();
        assert_eq!(cfg.custody, Custody::SharedUser, "no custody fact reads as shared_user");
        let status = prepare(&cfg).unwrap();
        assert_eq!(status["isolation"], "sandbox_only");
        assert_eq!(status["gate_material"], false);
        assert_eq!(status["learning_modes"], "off observe");
        assert!(!dir.join("gate").exists());
        assert!(parse_config("eval_dir = \"relative\"\n").is_err());
        assert!(parse_config("eval_dir = \"/x\"\nextra = 1\n").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_private_directory_owned_by_another_user_attests_os_user() {
        use std::os::unix::fs::MetadataExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("eval");
        crate::isolation::prepare(&dir).unwrap();
        let me = std::fs::metadata(&dir).unwrap().uid();
        let as_me = OwnershipProbe { worker_uid: Some(me) };
        assert_eq!(
            attest(&dir, &as_me),
            IsolationLevel::SandboxOnly,
            "the worker is the owner"
        );
        let other = OwnershipProbe {
            worker_uid: Some(me.wrapping_add(1)),
        };
        assert_eq!(
            attest(&dir, &other),
            IsolationLevel::OsUser,
            "0700 keeps another user out"
        );
    }
}
