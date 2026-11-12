//! v1 sign-in tables: `auth_credentials`, `auth_challenges`, `auth_sessions`, `auth_meta` (`swarmhub/auth.py:63-68`).
//!
//! Passkeys keep their COSE key and sign count as stored, sessions their token hash and expiry, so the owner stays
//! signed in across the flip (`ARCHITECTURE.md` 11.3). Until the API's identity store (P1-15) gives them a typed
//! home, every row is kept verbatim in the passthrough table: blobs as `{"$base64": ...}`, reals as numbers. The
//! session table holds only token hashes and the challenge table only short-lived challenges; no plaintext
//! credential is in any of them. Rows v1 deletes (expired challenges and sessions, revoked credentials) are cleared
//! from the passthrough table by the next full sync.

/// The sign-in tables, kept verbatim.
pub const TABLES: &[&str] = &["auth_credentials", "auth_challenges", "auth_sessions", "auth_meta"];

/// The passthrough rows of one sign-in table: `(key, row)`.
pub fn rows(
    read: &kordlet_journal::ReadPool,
    table: &str,
) -> Result<Vec<(serde_json::Value, serde_json::Value)>, crate::manifest::ImportError> {
    Ok(crate::import::settings::passthrough_rows(read)?
        .into_iter()
        .filter(|(t, _, _)| t == table)
        .map(|(_, key, row)| (key, row))
        .collect())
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
    use serde_json::json;

    use crate::import::events::Op;
    use crate::manifest::{V1Row, ops_for_row};

    #[test]
    fn a_passkey_is_kept_verbatim() {
        for table in super::TABLES {
            let row = V1Row {
                table: table.to_string(),
                key: json!(["cred-1"]),
                columns: serde_json::from_value(json!({
                    "id": "cred-1", "public_key": {"$base64": "AQID"}, "sign_count": 4
                }))
                .unwrap(),
                nonfinite: false,
            };
            let ops = ops_for_row(&row).ops;
            let [Op::Doc { kind, doc, .. }] = &ops[..] else {
                panic!("one passthrough doc")
            };
            assert_eq!(*kind, crate::import::settings::PASSTHROUGH);
            assert_eq!(doc.get("row").and_then(|r| r.get("sign_count")), Some(&json!(4)));
        }
    }
}
