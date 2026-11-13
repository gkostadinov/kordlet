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
/// and fails rather than write an empty file.
pub fn store(dir: &std::path::Path, r: &EvidenceReceipt) -> std::io::Result<()> {
    use std::io::Write;
    let body = serde_json::to_string(r).map_err(std::io::Error::other)?;
    std::fs::create_dir_all(dir)?;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dir.join(format!("{}.json", r.id)))?;
    f.write_all(body.as_bytes())?;
    f.sync_all()?;
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}
