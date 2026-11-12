//! The board side of the v1 facade: query validation, the brain's view of a brainstorm draft, and the seam for the
//! controller's own repository read (`swarmhub/server.py:423-599`).
//!
//! The facade does no network I/O. A project preview or a connection needs what GitHub says about the repository;
//! the service that owns the forge client registers a [`RepositoryPreview`] as the controller's service state named
//! [`PREVIEW_SERVICE`]. Without one the decision answers v1's "no GitHub command" preview, as v1 does on a machine
//! without `gh`.

use std::collections::BTreeMap;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use kordlet_api::errors::ApiError;
use kordlet_api::state::AppState;
use kordlet_controller::github::GitHubService;
use kordlet_domain::Rejection;
use serde_json::{Map, Value, json};

use crate::dto::worker::{parse_qs, single_values};

/// The controller service name under which the repository preview reader is registered.
pub const PREVIEW_SERVICE: &str = "forge_preview";

/// What GitHub says about a repository, as the project preview and connection record it.
pub trait RepositoryPreview: Send + Sync {
    /// The preview document of `repo` (`owner/name`): `{"available": bool, ...}` as v1's `preview` builds it. A
    /// repository that cannot be read is an unavailable preview with its reason, never an error.
    fn preview(&self, repo: String) -> BoxFuture<'static, Value>;
}

/// The preview reader the controller registered, if any: a service that registered one under [`PREVIEW_SERVICE`],
/// else the controller's own forge service (`kordlet_controller::github`), which cannot implement this facade trait
/// itself because the controller does not depend on this crate.
pub fn preview_reader(state: &AppState) -> Option<Arc<dyn RepositoryPreview>> {
    if let Some(any) = state.controller.service_state(PREVIEW_SERVICE) {
        return any.downcast_ref::<Arc<dyn RepositoryPreview>>().cloned();
    }
    let any = state.controller.service_state(kordlet_controller::github::SERVICE)?;
    let service = any.downcast::<GitHubService>().ok()?;
    Some(Arc::new(ForgePreview(service)))
}

/// [`RepositoryPreview`] over the controller's forge service.
struct ForgePreview(Arc<GitHubService>);

impl RepositoryPreview for ForgePreview {
    fn preview(&self, repo: String) -> BoxFuture<'static, Value> {
        let service = self.0.clone();
        Box::pin(async move {
            match service.preview_repo(&Value::String(repo)).await {
                Ok(preview) => preview,
                Err(Rejection::BadRequest(reason)) => json!({"available": false, "reason": reason}),
                Err(_) => json!({"available": false, "reason": "GitHub metadata is unavailable"}),
            }
        })
    }
}

/// The query of a route that takes only the named keys, each once; otherwise v1's `ValueError` with `what`.
pub fn strict_query(query: Option<&str>, allowed: &[&str], what: &str) -> Result<BTreeMap<String, String>, ApiError> {
    let parsed = parse_qs(query);
    let single = single_values(&parsed);
    match single {
        Some(values) if values.keys().all(|k| allowed.contains(k)) => Ok(values
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()),
        _ => Err(ApiError::BadRequest(what.to_string())),
    }
}

/// Everything a rendering reads, owned so it can move to a blocking thread: the live state, the configuration, the
/// journal's readers and the time.
pub struct Frame {
    pub live: Arc<kordlet_controller::LiveState>,
    pub config: Arc<kordlet_controller::Config>,
    pub readers: kordlet_journal::ReadPool,
    pub now: kordlet_types::TsUs,
}

impl Frame {
    /// The frame of a request, at the controller's current time.
    pub fn of(state: &AppState) -> Frame {
        Frame {
            live: state.controller.live(),
            config: state.controller.config(),
            readers: state.controller.journal().readers(),
            now: crate::dto::worker::now(state),
        }
    }

    /// The reads of this frame.
    pub fn reads(&self) -> crate::render::card::Reads<'_> {
        crate::render::card::Reads {
            view: &*self.live,
            config: &self.config.domain,
            now: self.now,
            readers: &self.readers,
        }
    }

    /// The stored brainstorm drafts.
    pub fn drafts(&self) -> Vec<Map<String, Value>> {
        crate::render::card::draft_docs(&self.live.docs_of(&kordlet_domain::entities::brainstorm::KIND))
    }
}

/// Runs a rendering on a blocking thread (it reads the journal) and maps a refusal to its status.
pub async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, kordlet_domain::Rejection> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| ApiError::Internal)?
        .map_err(ApiError::from)
}

/// The reason a brain is told it cannot retry a planning round.
pub const BRAIN_RETRY_REASON: &str = "Only the owner may retry a failed planning round";

/// v1's `draft_view` for a brain (`server.py:433-436`): a brainstorm draft it can read but not commit or retry.
pub fn brain_draft(draft: &Value) -> Value {
    let Value::Object(map) = draft else {
        return draft.clone();
    };
    let mut out = map.clone();
    out.insert("can_commit".into(), Value::Bool(false));
    out.insert("commit_requires_owner".into(), Value::Bool(true));
    let mut retry: Map<String, Value> = map.get("retry").and_then(Value::as_object).cloned().unwrap_or_default();
    retry.insert("available".into(), Value::Bool(false));
    retry.insert("reason".into(), json!(BRAIN_RETRY_REASON));
    out.insert("retry".into(), Value::Object(retry));
    Value::Object(out)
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
    fn a_strict_query_takes_the_named_keys_once() {
        let ok = strict_query(
            Some("project=demo&deleted=1"),
            &["project", "deleted"],
            "Invalid brainstorm query",
        )
        .unwrap();
        assert_eq!(ok["project"], "demo");
        for bad in ["other=1", "project=a&project=b"] {
            assert_eq!(
                strict_query(Some(bad), &["project"], "Invalid brainstorm query"),
                Err(ApiError::BadRequest("Invalid brainstorm query".into())),
                "{bad}"
            );
        }
        assert!(strict_query(None, &["project"], "x").unwrap().is_empty());
    }

    #[test]
    fn a_brain_sees_a_draft_it_cannot_commit_or_retry() {
        let shown = brain_draft(&json!({"id": "b1", "can_commit": true, "retry": {"available": true, "job_id": "j"}}));
        assert_eq!(shown["can_commit"], false);
        assert_eq!(shown["commit_requires_owner"], true);
        assert_eq!(
            shown["retry"],
            json!({"available": false, "job_id": "j", "reason": BRAIN_RETRY_REASON})
        );
    }
}
