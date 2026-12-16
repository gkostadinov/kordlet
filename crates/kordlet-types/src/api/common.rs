//! What every `/api/v2` route shares: the one error envelope, idempotency keys and pages (`ARCHITECTURE.md` 9.1).
//!
//! Every mutation carries an `Idempotency-Key` header ([`valid_idempotency_key`]) and the exact `Origin` of the
//! deployment; every failure is one [`ErrorEnvelope`]. The shapes here derive [`schemars::JsonSchema`], so
//! `kordlet schema-dump` writes them and `cargo xtask gen` turns them into the TypeScript of the client core.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The header that makes a mutation safe to repeat.
pub const IDEMPOTENCY_HEADER: &str = "idempotency-key";

/// `[A-Za-z0-9._:-]{8,128}`: long enough to be unique per client, short enough to index.
pub fn valid_idempotency_key(key: &str) -> bool {
    (8..=128).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

/// The one error shape of `/api/v2`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ErrorEnvelope {
    pub error: ErrorBody,
}

/// What went wrong: a stable code for programs, a sentence for people, and structured detail when there is some.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ErrorBody {
    /// A stable code (`bad_request`, `not_found`, `conflict`, `forbidden`, `idempotency_mismatch`, ...).
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

impl ErrorEnvelope {
    pub fn new(code: &str, message: impl Into<String>) -> ErrorEnvelope {
        ErrorEnvelope {
            error: ErrorBody {
                code: code.to_string(),
                message: message.into(),
                detail: None,
            },
        }
    }

    pub fn with_detail(mut self, detail: Value) -> ErrorEnvelope {
        self.error.detail = Some(detail);
        self
    }
}

/// One page of a list, newest first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "{T}Page")]
pub struct Page<T> {
    pub items: Vec<T>,
    /// Pass as `cursor` for the next page; absent on the last one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    /// The journal sequence the page was read at or after: following the stream from it misses nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<i64>,
}

/// The answer to a mutation: what it changed, and the journal position a client's stream will have seen it at.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MutationAck {
    pub id: String,
    /// The journal sequence the change was written at; the stream's `Last-Event-ID` reaches it.
    pub seq: u64,
    /// `true` when the same key was seen before and nothing new was done.
    #[serde(default)]
    pub replayed: bool,
}

/// The JSON Schemas of every `/api/v2` shape, as one document of `$defs` (draft 2020-12, the serialized form).
/// `kordlet schema-dump` writes it; `cargo xtask gen` turns it into the TypeScript of the client core.
pub fn schemas() -> Value {
    use crate::api::cards::{
        CardAccept, CardAttachment, CardAttachmentPin, CardComputerUse, CardCreate, CardMove, CardView, SteerDelivery,
        SteerMode, SteerRequest, SteerView,
    };
    use crate::api::runs::{RunView, StepAttachment, StepView};
    let mut generator = schemars::generate::SchemaSettings::draft2020_12()
        .for_serialize()
        .into_generator();
    let _ = generator.subschema_for::<ErrorEnvelope>();
    let _ = generator.subschema_for::<MutationAck>();
    let _ = generator.subschema_for::<Page<CardView>>();
    let _ = generator.subschema_for::<Page<RunView>>();
    let _ = generator.subschema_for::<CardView>();
    let _ = generator.subschema_for::<CardCreate>();
    let _ = generator.subschema_for::<CardMove>();
    let _ = generator.subschema_for::<CardAccept>();
    let _ = generator.subschema_for::<CardComputerUse>();
    let _ = generator.subschema_for::<SteerMode>();
    let _ = generator.subschema_for::<SteerRequest>();
    let _ = generator.subschema_for::<SteerDelivery>();
    let _ = generator.subschema_for::<SteerView>();
    let _ = generator.subschema_for::<RunView>();
    let _ = generator.subschema_for::<StepView>();
    let _ = generator.subschema_for::<StepAttachment>();
    let _ = generator.subschema_for::<CardAttachment>();
    let _ = generator.subschema_for::<CardAttachmentPin>();
    let _ = generator.subschema_for::<Page<CardAttachment>>();
    let defs = generator.take_definitions(true);
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": "kordlet:api:v2",
        "$defs": defs,
    })
}

/// Owner attachments (images and PDFs): the checks every upload and every download of one shares.
///
/// The type is read from the first bytes, never taken from the declared type or the name; a declared type that
/// differs is refused. A JPEG loses its APP1 segments (Exif and XMP: location, camera) without a library; a PDF is
/// kept byte for byte, metadata included (owner decision `pdf_handling = header_and_size`), and says so. The card and
/// steering attachments call this module as they are, and the worker calls [`verify`] on the bytes it fetched.
/// Registered here, inside an existing module, because a new file would need a `mod` line in `lib.rs` or `api/mod.rs`.
pub mod attachment {
    /// The most bytes one attachment may have.
    pub const MAX_BYTES: usize = 10 * 1024 * 1024;
    /// The most attachments one message may carry.
    pub const MAX_PER_MESSAGE: usize = 8;
    /// The most attachments one steer may carry.
    pub const MAX_PER_STEER: usize = 4;
    /// The most bytes of steer files one job's worker downloads, all its steers together.
    pub const STEER_JOB_BUDGET_BYTES: u64 = 20 * 1024 * 1024;
    /// The longest stored name, in characters.
    pub const MAX_NAME_CHARS: usize = 160;
    /// What the upload answers for a PDF: its metadata is not touched.
    pub const PDF_NOTE: &str = "PDF metadata was kept as uploaded.";
    /// What the upload answers for a JPEG.
    pub const JPEG_NOTE: &str = "Location and camera metadata were removed.";

    /// The file types an attachment may have.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Kind {
        Png,
        Jpeg,
        Webp,
        Gif,
        Pdf,
    }

    impl Kind {
        /// The media type, as declared and as stored.
        pub fn mime(self) -> &'static str {
            match self {
                Kind::Png => "image/png",
                Kind::Jpeg => "image/jpeg",
                Kind::Webp => "image/webp",
                Kind::Gif => "image/gif",
                Kind::Pdf => "application/pdf",
            }
        }

        /// The file suffix a private copy gets, so an agent's file tool recognises it.
        pub fn extension(self) -> &'static str {
            match self {
                Kind::Png => ".png",
                Kind::Jpeg => ".jpg",
                Kind::Webp => ".webp",
                Kind::Gif => ".gif",
                Kind::Pdf => ".pdf",
            }
        }

        /// `image` or `pdf`.
        pub fn label(self) -> &'static str {
            if self == Kind::Pdf { "pdf" } else { "image" }
        }

        /// The type a media type names; the declared type without parameters, in any case.
        pub fn from_mime(declared: &str) -> Option<Kind> {
            let base = declared
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            [Kind::Png, Kind::Jpeg, Kind::Webp, Kind::Gif, Kind::Pdf]
                .into_iter()
                .find(|k| k.mime() == base)
        }

        /// The type the first bytes show.
        pub fn sniff(bytes: &[u8]) -> Option<Kind> {
            if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
                Some(Kind::Png)
            } else if bytes.starts_with(b"\xff\xd8\xff") {
                Some(Kind::Jpeg)
            } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
                Some(Kind::Webp)
            } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
                Some(Kind::Gif)
            } else if bytes.starts_with(b"%PDF-") {
                Some(Kind::Pdf)
            } else {
                None
            }
        }
    }

    /// Why a file was refused.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Refusal {
        Empty,
        TooLarge,
        /// The declared type is not one of the five, or the bytes are none of them.
        Unsupported,
        /// The bytes are `actual`, but `declared` was said.
        Mismatch {
            declared: Kind,
            actual: Kind,
        },
        /// The JPEG's segments do not add up.
        DamagedJpeg,
    }

    impl Refusal {
        /// A sentence for the person who attached it.
        pub fn message(&self) -> String {
            match self {
                Refusal::Empty => "The file is empty".into(),
                Refusal::TooLarge => format!("The file is larger than {} MB", MAX_BYTES / (1024 * 1024)),
                Refusal::Unsupported => "Only PNG, JPEG, WebP, GIF images and PDF files can be attached".into(),
                Refusal::Mismatch { declared, actual } => {
                    format!("The file is {}, not the declared {}", actual.mime(), declared.mime())
                }
                Refusal::DamagedJpeg => "The JPEG is damaged or cut off".into(),
            }
        }
    }

    /// An upload that passed.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Checked {
        pub kind: Kind,
        /// The bytes to store: the upload, without a JPEG's Exif and XMP.
        pub bytes: Vec<u8>,
        /// Whether metadata was cut out of a JPEG.
        pub stripped: bool,
    }

    impl Checked {
        /// The note the upload response carries, if the type has one.
        pub fn note(&self) -> Option<&'static str> {
            match self.kind {
                Kind::Pdf => Some(PDF_NOTE),
                Kind::Jpeg => Some(JPEG_NOTE),
                _ => None,
            }
        }
    }

    /// Checks an upload: size, the declared type against the first bytes, and removes a JPEG's metadata.
    pub fn check_upload(declared: &str, bytes: &[u8]) -> Result<Checked, Refusal> {
        if bytes.is_empty() {
            return Err(Refusal::Empty);
        }
        if bytes.len() > MAX_BYTES {
            return Err(Refusal::TooLarge);
        }
        let declared = Kind::from_mime(declared).ok_or(Refusal::Unsupported)?;
        let actual = Kind::sniff(bytes).ok_or(Refusal::Unsupported)?;
        if declared != actual {
            return Err(Refusal::Mismatch { declared, actual });
        }
        if actual == Kind::Jpeg {
            let (clean, stripped) = strip_jpeg_metadata(bytes)?;
            return Ok(Checked {
                kind: actual,
                bytes: clean,
                stripped,
            });
        }
        Ok(Checked {
            kind: actual,
            bytes: bytes.to_vec(),
            stripped: false,
        })
    }

    /// Checks bytes that were stored earlier against the type recorded for them (the worker, after a fetch).
    pub fn verify(recorded_mime: &str, bytes: &[u8]) -> Result<Kind, Refusal> {
        if bytes.is_empty() {
            return Err(Refusal::Empty);
        }
        if bytes.len() > MAX_BYTES {
            return Err(Refusal::TooLarge);
        }
        let declared = Kind::from_mime(recorded_mime).ok_or(Refusal::Unsupported)?;
        let actual = Kind::sniff(bytes).ok_or(Refusal::Unsupported)?;
        if declared != actual {
            return Err(Refusal::Mismatch { declared, actual });
        }
        Ok(actual)
    }

    /// A JPEG without its APP1 segments (Exif and XMP, also the extended XMP), and without anything after the final
    /// end-of-image marker. The scan data and every other segment are copied as they are. The flag is whether
    /// anything was removed.
    pub fn strip_jpeg_metadata(bytes: &[u8]) -> Result<(Vec<u8>, bool), Refusal> {
        const APP1: u8 = 0xE1;
        if !bytes.starts_with(b"\xff\xd8") {
            return Err(Refusal::DamagedJpeg);
        }
        let mut out = Vec::with_capacity(bytes.len());
        out.extend_from_slice(&bytes[..2]);
        let mut at = 2;
        let mut stripped = false;
        loop {
            // The next marker: 0xFF, any number of 0xFF fill bytes, then its code.
            if bytes.get(at) != Some(&0xFF) {
                return Err(Refusal::DamagedJpeg);
            }
            while bytes.get(at + 1) == Some(&0xFF) {
                at += 1;
            }
            let code = *bytes.get(at + 1).ok_or(Refusal::DamagedJpeg)?;
            match code {
                0xD9 => {
                    out.extend_from_slice(&[0xFF, 0xD9]);
                    stripped |= at + 2 < bytes.len();
                    return Ok((out, stripped));
                }
                // Markers without a length: restart, temporary and the start marker again.
                0x01 | 0xD0..=0xD8 => {
                    out.extend_from_slice(&bytes[at..at + 2]);
                    at += 2;
                }
                0x00 => return Err(Refusal::DamagedJpeg),
                _ => {
                    let length = bytes.get(at + 2..at + 4).ok_or(Refusal::DamagedJpeg)?;
                    let length = usize::from(u16::from_be_bytes([length[0], length[1]]));
                    let end = at + 2 + length;
                    if length < 2 || end > bytes.len() {
                        return Err(Refusal::DamagedJpeg);
                    }
                    if code == APP1 {
                        stripped = true;
                    } else {
                        out.extend_from_slice(&bytes[at..end]);
                    }
                    at = end;
                    if code == 0xDA {
                        // Entropy-coded data up to the next real marker (stuffed 0xFF00 and restarts stay).
                        let start = at;
                        while at < bytes.len() {
                            if bytes[at] == 0xFF
                                && !matches!(bytes.get(at + 1), Some(0x00 | 0xD0..=0xD7))
                                && bytes.get(at + 1) != Some(&0xFF)
                            {
                                break;
                            }
                            at += 1;
                        }
                        out.extend_from_slice(&bytes[start..at]);
                    }
                }
            }
        }
    }

    /// A name safe to store and show: the last path component, no control characters, secrets redacted by `redact`,
    /// at most [`MAX_NAME_CHARS`] characters; `fallback` when nothing is left.
    pub fn clean_name(name: &str, redact: &dyn Fn(&str) -> String, fallback: &str) -> String {
        let last = name.rsplit(['/', '\\']).next().unwrap_or_default();
        let plain: String = last.chars().filter(|c| !c.is_control()).collect();
        let redacted = redact(plain.trim());
        let redacted: String = redacted.chars().filter(|c| !c.is_control()).collect();
        let clipped: String = redacted.trim().chars().take(MAX_NAME_CHARS).collect();
        if clipped.is_empty() || clipped == "." || clipped == ".." {
            fallback.chars().take(MAX_NAME_CHARS).collect()
        } else {
            clipped
        }
    }

    /// `attachment-<32 lower hex>`: the id an attachment has.
    pub fn is_attachment_id(id: &str) -> bool {
        id.strip_prefix("attachment-")
            .is_some_and(|hex| hex.len() == 32 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn jpeg(app1: &[&[u8]]) -> Vec<u8> {
            let mut out = vec![0xFF, 0xD8];
            out.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x10]);
            out.extend_from_slice(b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
            for payload in app1 {
                out.extend_from_slice(&[0xFF, 0xE1]);
                out.extend_from_slice(&((payload.len() as u16 + 2).to_be_bytes()));
                out.extend_from_slice(payload);
            }
            // Start of scan: one component, then entropy data with a stuffed 0xFF and a restart marker.
            out.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00]);
            out.extend_from_slice(&[0x12, 0xFF, 0x00, 0x34, 0xFF, 0xD0, 0x56]);
            out.extend_from_slice(&[0xFF, 0xD9]);
            out
        }

        #[test]
        fn the_first_bytes_name_the_type() {
            assert_eq!(Kind::sniff(b"\x89PNG\r\n\x1a\nxx"), Some(Kind::Png));
            assert_eq!(Kind::sniff(b"\xff\xd8\xff\xe0"), Some(Kind::Jpeg));
            assert_eq!(Kind::sniff(b"RIFF\x04\0\0\0WEBPVP8 "), Some(Kind::Webp));
            assert_eq!(Kind::sniff(b"RIFF\x04\0\0\0WAVEfmt "), None);
            assert_eq!(Kind::sniff(b"GIF89a.."), Some(Kind::Gif));
            assert_eq!(Kind::sniff(b"GIF90a.."), None);
            assert_eq!(Kind::sniff(b"%PDF-1.7\n"), Some(Kind::Pdf));
            assert_eq!(Kind::sniff(b" %PDF-1.7"), None, "the header must be the first bytes");
            assert_eq!(Kind::sniff(b"%PDF"), None);
            assert_eq!(Kind::sniff(b"<svg xmlns='http://www.w3.org/2000/svg'/>"), None);
        }

        #[test]
        fn a_declared_type_that_differs_empty_and_other_files_are_refused() {
            let png = b"\x89PNG\r\n\x1a\nbody".to_vec();
            assert!(check_upload("image/png", &png).is_ok());
            assert!(check_upload("IMAGE/PNG; charset=binary", &png).is_ok());
            assert_eq!(
                check_upload("image/jpeg", &png),
                Err(Refusal::Mismatch {
                    declared: Kind::Jpeg,
                    actual: Kind::Png
                })
            );
            assert!(
                check_upload("application/pdf", &png)
                    .unwrap_err()
                    .message()
                    .contains("image/png")
            );
            assert_eq!(check_upload("image/png", b""), Err(Refusal::Empty));
            assert_eq!(check_upload("image/svg+xml", b"<svg/>"), Err(Refusal::Unsupported));
            assert_eq!(check_upload("text/plain", b"hello"), Err(Refusal::Unsupported));
            assert_eq!(check_upload("image/png", b"hello"), Err(Refusal::Unsupported));
            assert_eq!(check_upload("", &png), Err(Refusal::Unsupported));
            let mut big = png.clone();
            big.resize(MAX_BYTES + 1, 0);
            assert_eq!(check_upload("image/png", &big), Err(Refusal::TooLarge));
            big.truncate(MAX_BYTES);
            assert!(check_upload("image/png", &big).is_ok(), "exactly the limit is fine");
        }

        #[test]
        fn a_pdf_needs_its_header_and_is_stored_byte_for_byte() {
            let pdf = b"%PDF-1.4\n1 0 obj<</Author(Jane Doe)/Creator(Word)>>endobj\n%%EOF".to_vec();
            let checked = check_upload("application/pdf", &pdf).unwrap();
            assert_eq!(checked.bytes, pdf, "metadata included");
            assert!(!checked.stripped);
            assert_eq!(checked.note(), Some(PDF_NOTE));
            assert_eq!(
                check_upload("application/pdf", b"PK\x03\x04 not a pdf"),
                Err(Refusal::Unsupported)
            );
            assert_eq!(
                check_upload("application/pdf", b"\n%PDF-1.4"),
                Err(Refusal::Unsupported)
            );
        }

        #[test]
        fn a_jpeg_loses_exif_and_xmp_and_keeps_its_picture() {
            let exif = b"Exif\0\0MM\0*\0\0\0\x08GPS-LAT-48.8584";
            let xmp = b"http://ns.adobe.com/xap/1.0/\0<x:xmpmeta>camera</x:xmpmeta>";
            let original = jpeg(&[exif, xmp]);
            let checked = check_upload("image/jpeg", &original).unwrap();
            assert!(checked.stripped);
            assert_eq!(checked.kind, Kind::Jpeg);
            assert_eq!(checked.bytes, jpeg(&[]));
            let text = String::from_utf8_lossy(&checked.bytes).into_owned();
            assert!(!text.contains("Exif") && !text.contains("GPS") && !text.contains("xmpmeta"));
            // Nothing to remove: the same bytes, and it says so.
            let plain = jpeg(&[]);
            let again = check_upload("image/jpeg", &plain).unwrap();
            assert_eq!((again.bytes, again.stripped), (plain, false));
        }

        #[test]
        fn trailing_bytes_after_the_end_of_a_jpeg_are_dropped_and_a_broken_one_refused() {
            let mut tail = jpeg(&[]);
            tail.extend_from_slice(b"Exif\0\0 appended location");
            let (clean, stripped) = strip_jpeg_metadata(&tail).unwrap();
            assert_eq!(clean, jpeg(&[]));
            assert!(stripped);
            let whole = jpeg(&[b"Exif\0\0x"]);
            for cut in [3, 5, 12, whole.len() - 2] {
                assert_eq!(
                    check_upload("image/jpeg", &whole[..cut]),
                    Err(Refusal::DamagedJpeg),
                    "cut at {cut}"
                );
            }
            assert_eq!(
                strip_jpeg_metadata(b"\xff\xd8\xff\xe1\x00\x01"),
                Err(Refusal::DamagedJpeg)
            );
        }

        #[test]
        fn names_are_plain_redacted_and_bounded() {
            let id = |s: &str| s.to_string();
            assert_eq!(clean_name("../../etc/shot.png", &id, "attachment"), "shot.png");
            assert_eq!(clean_name("C:\\Users\\user\\a b.pdf", &id, "attachment"), "a b.pdf");
            assert_eq!(clean_name("a\u{0}b\nc.png", &id, "attachment"), "abc.png");
            assert_eq!(clean_name("  ", &id, "attachment"), "attachment");
            assert_eq!(clean_name("..", &id, "attachment"), "attachment");
            assert_eq!(clean_name(&"é".repeat(300), &id, "x").chars().count(), MAX_NAME_CHARS);
            let hide = |s: &str| s.replace("hunter2", "[redacted]");
            assert_eq!(clean_name("hunter2-notes.pdf", &hide, "x"), "[redacted]-notes.pdf");
        }

        #[test]
        fn only_the_exact_id_shape_is_an_attachment_id() {
            assert!(is_attachment_id("attachment-0123456789abcdef0123456789abcdef"));
            assert!(!is_attachment_id("attachment-0123456789ABCDEF0123456789abcdef"));
            assert!(!is_attachment_id("artifact-0123456789abcdef0123456789abcdef"));
            assert!(!is_attachment_id("attachment-0123"));
        }

        #[test]
        fn a_recorded_type_is_checked_again_on_the_fetched_bytes() {
            let png = b"\x89PNG\r\n\x1a\nbody";
            assert_eq!(verify("image/png", png), Ok(Kind::Png));
            assert!(matches!(verify("application/pdf", png), Err(Refusal::Mismatch { .. })));
            assert_eq!(verify("image/png", b""), Err(Refusal::Empty));
            assert_eq!(verify("text/html", b"<html>"), Err(Refusal::Unsupported));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_schema_document_defines_every_v2_shape() {
        let doc = schemas();
        let defs = doc["$defs"].as_object().unwrap();
        for name in [
            "ErrorEnvelope",
            "CardView",
            "CardCreate",
            "SteerRequest",
            "SteerView",
            "RunView",
            "StepView",
        ] {
            assert!(
                defs.contains_key(name),
                "{name} in {:?}",
                defs.keys().collect::<Vec<_>>()
            );
        }
        let mode = &defs["SteerMode"];
        let values: Vec<&str> = match mode.get("enum") {
            Some(e) => e.as_array().unwrap().iter().filter_map(|v| v.as_str()).collect(),
            None => mode["oneOf"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|v| v["const"].as_str())
                .collect(),
        };
        assert_eq!(values, ["queue", "interrupt", "redirect"]);
    }

    #[test]
    fn idempotency_keys_are_bounded_and_plain() {
        assert!(valid_idempotency_key("card-2026-11-14:abc"));
        assert!(!valid_idempotency_key("short"));
        assert!(!valid_idempotency_key(&"x".repeat(129)));
        assert!(!valid_idempotency_key("has space in it"));
    }

    #[test]
    fn the_error_envelope_is_one_strict_shape() {
        let e = ErrorEnvelope::new("not_found", "No such card").with_detail(serde_json::json!({"id": "c1"}));
        let text = serde_json::to_value(&e).unwrap();
        assert_eq!(
            text,
            serde_json::json!({"error": {"code": "not_found", "message": "No such card", "detail": {"id": "c1"}}})
        );
        assert!(
            serde_json::from_value::<ErrorEnvelope>(
                serde_json::json!({"error": {"code": "x", "message": "y", "extra": 1}})
            )
            .is_err()
        );
    }
}
