//! Signed outcome receipts (`ARCHITECTURE.md` 8.6, P8-02). A frozen safety surface (F1).
//!
//! The custody process ends every effect with an evidence receipt: content-addressed, with what was observed (exit
//! codes as known, unknown kept unknown), what it does not establish, and an Ed25519 signature under
//! `kordlet/receipt/v1`. A receipt is never overwritten; a failed one is kept. Its export carries no identity field.

use kordlet_secrets::sign::{PublicKey, RECEIPT, Signature, Signer, verify};
use kordlet_types::receipt::EvidenceReceipt;

/// Seals a receipt: its content id, then its signature over the body.
pub fn seal(signer: &Signer, mut r: EvidenceReceipt) -> EvidenceReceipt {
    r.signature = None;
    r.id = r.content_id();
    r.signature = Some(signer.sign(RECEIPT, &r.body()).to_hex());
    r
}

/// Whether a receipt is intact: its id is its content's and its signature verifies.
pub fn intact(key: &PublicKey, r: &EvidenceReceipt) -> bool {
    let sig = r.signature.as_deref().and_then(Signature::from_hex);
    r.id == r.content_id() && sig.is_some_and(|s| verify(key, RECEIPT, &r.body(), &s))
}

/// Writes a receipt under `dir` by its id, durably (file and directory synced); refuses to overwrite one that exists
/// and fails rather than write an empty file. The directory is private to the custody user (0700) and each receipt
/// 0600: a receipt names targets and what was observed on them.
pub fn store(dir: &std::path::Path, r: &EvidenceReceipt) -> std::io::Result<()> {
    use std::io::Write;
    let body = serde_json::to_string(r).map_err(std::io::Error::other)?;
    std::fs::create_dir_all(dir)?;
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        open.mode(0o600);
    }
    let mut f = open.open(dir.join(format!("{}.json", r.id)))?;
    f.write_all(body.as_bytes())?;
    f.sync_all()?;
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    // The receipts directory is the custody user's alone, however it was made, and a receipt is never overwritten.
    #[cfg(unix)]
    #[test]
    fn receipts_are_stored_in_a_private_directory_and_never_overwritten() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("receipts");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let signer = kordlet_secrets::sign::Signer::from_seed(&[3; 32]);
        let r = super::seal(
            &signer,
            kordlet_types::receipt::EvidenceReceipt {
                id: String::new(),
                kind: "effect".into(),
                schema_ver: 1,
                subject: "effect:n1".into(),
                target: Some("vm:lab/1".into()),
                inputs: vec![],
                observed: serde_json::json!({}),
                artifacts: vec![],
                status: "passed".into(),
                not_established: String::new(),
                scope: serde_json::Map::new(),
                produced_by: serde_json::Map::new(),
                at_us: 1,
                signature: None,
            },
        );
        super::store(&dir, &r).unwrap();
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join(format!("{}.json", r.id))), 0o600);
        assert!(super::store(&dir, &r).is_err(), "never overwritten");
    }
}
