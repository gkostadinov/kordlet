//! Rendering for the worker protocol: the health answer, the release answer, artifact downloads and the lease
//! token a grant hands out.
//!
//! The decision already built every job body exactly as v1 does; this module only reads it and shapes the few
//! answers the facade makes itself (`swarmhub/server.py:314-319, 405-422`).

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use crate::dto::worker::encode_artifact;

/// v1's `/health` version text (`server.py:317`).
pub const HEALTH_VERSION: &str = "0.1.0";

/// `GET /health`: v1 answers without authentication. `release` is the first 12 characters of the release digest.
pub fn health(release: &str) -> Value {
    let short: String = release.chars().take(12).collect();
    json!({"ok": true, "version": HEALTH_VERSION, "release": short})
}

/// `GET /api/v1/release`: this controller publishes no bundle of its own yet, so it echoes the caller's own
/// version and no worker ever sees a release to install.
pub fn release_info(version: &str) -> Value {
    json!({"version": version, "bundle_sha256": "", "size": 0})
}

/// The lease a claim granted, as the facade must keep it: the job id, its attempt and the plaintext token.
/// `None` for `{"job": null}`, for a job without a token and for a token that is not a string.
pub fn grant_of(job: Option<&Value>) -> Option<(String, i64, String)> {
    let job = job?.as_object()?;
    let id = job.get("id")?.as_str()?;
    let token = job.get("lease_token")?.as_str()?;
    let attempt = job.get("attempt").and_then(Value::as_i64).unwrap_or(0);
    Some((id.to_string(), attempt, token.to_string()))
}

/// The JSON of `GET /api/v1/artifacts/<id>`: the metadata and the bytes as base64 under `data`.
pub fn artifact_json(metadata: &Map<String, Value>, raw: &[u8]) -> Value {
    let mut out = metadata.clone();
    out.insert("data".to_string(), Value::String(encode_artifact(raw)));
    Value::Object(out)
}

/// The response of `GET /api/v1/artifacts/<id>/file`: the bytes under the artifact's own media type.
pub fn artifact_file(metadata: &Map<String, Value>, raw: Vec<u8>) -> Response {
    let mime = metadata
        .get("mime")
        .and_then(Value::as_str)
        .unwrap_or("application/octet-stream");
    let mut response = (StatusCode::OK, raw).into_response();
    let value = HeaderValue::from_str(mime).unwrap_or(HeaderValue::from_static("application/octet-stream"));
    response.headers_mut().insert(header::CONTENT_TYPE, value);
    response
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
    fn the_health_answer_clips_the_release() {
        assert_eq!(
            health("0123456789abcdef"),
            json!({"ok": true, "version": "0.1.0", "release": "0123456789ab"})
        );
    }

    #[test]
    fn a_grant_needs_a_job_a_token_and_names_its_attempt() {
        let job = json!({"id": "job-1", "attempt": 2, "lease_token": "t"});
        assert_eq!(grant_of(Some(&job)), Some(("job-1".into(), 2, "t".into())));
        assert_eq!(grant_of(None), None);
        assert_eq!(grant_of(Some(&json!({"id": "job-1", "lease_token": null}))), None);
    }
}
