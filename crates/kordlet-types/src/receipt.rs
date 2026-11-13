//! Receipts and non-journaled state shared by the journal and the domain.
//!
//! Contract note: declared here because both the journal (which stores them) and the domain (whose `View`
//! returns them) need the types and neither depends on the other.

use crate::time::TsUs;

/// What an idempotency key resolved to the first time it was used.
#[derive(Debug, Clone, PartialEq)]
pub struct IdemReceipt {
    pub digest: Vec<u8>,
    pub response: String,
    pub expires: Option<TsUs>,
}

/// A lease: stored by the writer, never journaled.
#[derive(Debug, Clone, PartialEq)]
pub struct LeaseState {
    pub step: String,
    pub attempt: i64,
    pub token_hash: Vec<u8>,
    pub lease_until_us: u64,
    pub last_beat_us: u64,
}

/// A permit (`ARCHITECTURE.md` 8.5): what the custody process acts on, signed under `kordlet/permit/v1` by the key
/// only the controller's `fx` process holds. The domain decides when one may be issued; the custody process checks it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Permit {
    pub effect: String,
    pub payload_sha256: String,
    pub attempt: i64,
    /// Lease fences the effect holds: resource to fence number.
    pub fences: std::collections::BTreeMap<String, u64>,
    /// `approval:<id>`, `grant:<id>` or `enrollment`.
    pub source: String,
    pub not_before_us: i64,
    pub expires_at_us: i64,
    pub nonce: String,
    pub epoch: u64,
}

/// The bytes a permit's signature covers: the canonical JSON of every field.
pub fn permit_signing_bytes(p: &Permit) -> Vec<u8> {
    crate::canonical_json(&serde_json::json!({
        "effect": p.effect, "payload_sha256": p.payload_sha256, "attempt": p.attempt, "fences": p.fences,
        "source": p.source, "not_before_us": p.not_before_us, "expires_at_us": p.expires_at_us,
        "nonce": p.nonce, "epoch": p.epoch,
    }))
}

/// An evidence receipt (`ARCHITECTURE.md` 8.6, P8-01): immutable and content-addressed (its id is the sha256 of the
/// canonical body without the id and the signature). Unknown is not zero: a missing exit code stays missing.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct EvidenceReceipt {
    pub id: String,
    /// `effect`, `check`, `observation`, `screenshot`, `device`, `acceptance`, `trial`, ...
    pub kind: String,
    pub schema_ver: u32,
    /// What it is about: card, run, step, attempt, effect or trial.
    pub subject: String,
    pub target: Option<String>,
    /// Hashes of earlier receipts and artifacts this one asserts against.
    pub inputs: Vec<String>,
    /// What was observed: exit codes, outputs with completeness flags, hashes, counts, state snapshots.
    pub observed: serde_json::Value,
    /// Content hashes of the artifacts.
    pub artifacts: Vec<String>,
    /// A fixed value per kind (`passed`, `failed`, `unknown`, ...).
    pub status: String,
    /// Required: what this receipt does not prove.
    pub not_established: String,
    /// `commit`, `platform`, `toolchain`, `input_fingerprint`, `runner`, as known.
    pub scope: serde_json::Map<String, serde_json::Value>,
    /// `worker`, `machine`, `boot_id`, `executor`, `account_ref`, `kit_hash`.
    pub produced_by: serde_json::Map<String, serde_json::Value>,
    /// Measurement time, microseconds (separate from when the receipt was written).
    pub at_us: i64,
    /// Ed25519 by the worker's enrollment key, hex.
    pub signature: Option<String>,
}

impl EvidenceReceipt {
    /// The canonical body the id and the signature cover.
    pub fn body(&self) -> Vec<u8> {
        let mut v = serde_json::to_value(self).unwrap_or(serde_json::Value::Null);
        if let Some(m) = v.as_object_mut() {
            m.remove("id");
            m.remove("signature");
        }
        crate::canonical_json(&v)
    }

    /// The content address of the receipt.
    pub fn content_id(&self) -> String {
        crate::hash::sha256_hex(&self.body())
    }
}

/// Field names that carry device and host identity (serials, MAC and LAN addresses, device names, UUIDs): a
/// redaction class of its own. Receipts keep them (they are the evidence); exports, pushes, memory facts and prompts
/// for providers outside a project's privacy list never carry them. Matched after lower-casing and dropping `-` and
/// `_`, as a whole name or a suffix (`serialNumber`, `host_mac_address`, `device-name`).
pub const IDENTITY_FIELDS: &[&str] = &[
    "serial",
    "serialno",
    "serialnumber",
    "mac",
    "macaddress",
    "macaddr",
    "lanip",
    "ipaddress",
    "ip",
    "hostname",
    "devicename",
    "vmname",
    "uuid",
    "machineid",
    "boardid",
    "bootid",
    "machine",
];

fn identity_key(k: &str) -> bool {
    let n: String = k
        .chars()
        .filter(|c| *c != '-' && *c != '_')
        .collect::<String>()
        .to_ascii_lowercase();
    IDENTITY_FIELDS
        .iter()
        .any(|f| n == *f || (f.len() > 3 && n.ends_with(f)))
}

fn hex_run(b: &[u8], i: usize, n: usize) -> bool {
    i + n <= b.len() && b[i..i + n].iter().all(u8::is_ascii_hexdigit)
}

/// Masks MAC addresses (six hex pairs with `:` or `-`, or three dotted quads of hex), UUIDs and private IPv4 addresses
/// anywhere in a text.
pub fn mask_identity_text(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < b.len() {
        let boundary = i == 0 || !b[i - 1].is_ascii_alphanumeric();
        let mut matched = 0;
        if boundary {
            // Six hex pairs joined by ':' or by '-'.
            if hex_run(b, i, 2)
                && (1..6).all(|k| {
                    let at = i + k * 3 - 1;
                    at < b.len() && (b[at] == b':' || b[at] == b'-') && b[at] == b[i + 2] && hex_run(b, at + 1, 2)
                })
            {
                matched = 17;
            } else if hex_run(b, i, 4)
                && b.get(i + 4) == Some(&b'.')
                && hex_run(b, i + 5, 4)
                && b.get(i + 9) == Some(&b'.')
                && hex_run(b, i + 10, 4)
            {
                matched = 14;
            } else if hex_run(b, i, 8)
                && b.get(i + 8) == Some(&b'-')
                && hex_run(b, i + 9, 4)
                && b.get(i + 13) == Some(&b'-')
                && hex_run(b, i + 14, 4)
                && b.get(i + 18) == Some(&b'-')
                && hex_run(b, i + 19, 4)
                && b.get(i + 23) == Some(&b'-')
                && hex_run(b, i + 24, 12)
            {
                matched = 36;
            } else {
                // A private IPv4 address: 10.x.x.x, 192.168.x.x, 172.16-31.x.x.
                let rest = &text[i..];
                let end = rest
                    .find(|c: char| !(c.is_ascii_digit() || c == '.'))
                    .unwrap_or(rest.len());
                let parts: Vec<&str> = rest[..end].split('.').collect();
                if parts.len() == 4
                    && parts
                        .iter()
                        .all(|p| !p.is_empty() && p.len() <= 3 && p.parse::<u16>().is_ok_and(|v| v < 256))
                {
                    let a: u16 = parts[0].parse().unwrap_or(0);
                    let b2: u16 = parts[1].parse().unwrap_or(0);
                    if a == 10 || (a == 192 && b2 == 168) || (a == 172 && (16..=31).contains(&b2)) {
                        matched = end;
                    }
                }
            }
        }
        let after_ok = matched > 0 && b.get(i + matched).is_none_or(|c| !c.is_ascii_alphanumeric());
        if after_ok {
            out.push_str("[identity]");
            i += matched;
        } else {
            let ch = text[i..].chars().next().unwrap_or(' ');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// A copy of a value with every identity-class field replaced by `[identity]` and identity-shaped text masked.
pub fn without_identity(value: &serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match value {
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, v)| {
                    if identity_key(k) {
                        (k.clone(), Value::String("[identity]".into()))
                    } else {
                        (k.clone(), without_identity(v))
                    }
                })
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(without_identity).collect()),
        Value::String(s) => Value::String(mask_identity_text(s)),
        other => other.clone(),
    }
}

impl EvidenceReceipt {
    /// What leaves a receipt for an export or a push: the whole receipt with the identity class masked (target,
    /// observed, scope, producer), the id and signature dropped because they cover the unmasked body.
    pub fn export(&self) -> serde_json::Value {
        let mut v = serde_json::to_value(self).unwrap_or(serde_json::Value::Null);
        if let Some(m) = v.as_object_mut() {
            m.remove("signature");
            m.insert(
                "id".into(),
                serde_json::Value::String(format!(
                    "exported-from:{}",
                    self.id.chars().take(12).collect::<String>()
                )),
            );
        }
        without_identity(&v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_receipt_is_content_addressed_and_an_export_carries_no_identity() {
        // Assembled at run time so the source holds no address-shaped literal.
        let mac = ["aa", "bb", "cc", "dd", "ee", "ff"].join(":");
        let dotted = ["aabb", "ccdd", "eeff"].join(".");
        let lan = ["192", "168", "1", "20"].join(".");
        let uuid = ["123e4567", "e89b", "12d3", "a456", "426614174000"].join("-");
        let mut r = EvidenceReceipt {
            id: String::new(),
            kind: "device".into(),
            schema_ver: 1,
            subject: "effect:e1".into(),
            target: Some("device:lab:board:x".into()),
            inputs: vec![],
            observed: json!({"serial": "SN-123", "firmware_sha256": "ab", "note": format!("port {mac} ok"),
                "host": {"mac_address": mac}}),
            artifacts: vec![],
            status: "passed".into(),
            not_established: "the board runs the firmware".into(),
            scope: serde_json::Map::new(),
            produced_by: serde_json::Map::new(),
            at_us: 1,
            signature: None,
        };
        r.id = r.content_id();
        let before = r.id.clone();
        r.signature = Some("sig".into());
        assert_eq!(r.content_id(), before, "the signature is not part of the body");
        let exported = without_identity(&r.observed).to_string();
        assert!(!exported.contains("SN-123") && !exported.contains(&mac), "{exported}");
        assert!(exported.contains("firmware_sha256"));
        assert_eq!(r.observed["serial"], "SN-123", "the receipt itself keeps the evidence");
        let tricky = json!({"serialNumber": "S1", "device-name": "lab-pi", "macAddress": "x",
            "note": format!("device:{mac} at {lan}, vm {uuid}, nic {dotted}")});
        let out = without_identity(&tricky).to_string();
        for leak in [
            "S1",
            "lab-pi",
            mac.as_str(),
            lan.as_str(),
            uuid.as_str(),
            dotted.as_str(),
        ] {
            assert!(!out.contains(leak), "{leak} in {out}");
        }
        r.produced_by.insert("machine".into(), json!("lab-mac-mini"));
        let whole = r.export().to_string();
        assert!(!whole.contains("lab-mac-mini") && !whole.contains("SN-123"), "{whole}");
        // A documentation address (RFC 5737) is not private: it stays.
        let public = format!("commit abcdef1 at {}", ["192", "0", "2", "7"].join("."));
        assert_eq!(mask_identity_text(&public), public);
    }
}
