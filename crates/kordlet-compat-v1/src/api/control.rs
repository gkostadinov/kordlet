//! Controller control over the v1 API: pause and resume, the execution defaults and the usage totals
//! (`swarmhub/server.py:341-351, 685-701, 636-640`).
//!
//! The execution defaults carry the Codex model catalog, which v1 reads from the machine's own model cache file;
//! the catalog is shown as the cache holds it and is never refreshed. The route reads the file (a regular file
//! under an absolute Codex home, no larger than the limit), and the domain keeps only the whitelisted fields.

use std::path::{Path as FsPath, PathBuf};

use axum::Router;
use axum::extract::{Request, State};
use axum::response::Response;
use axum::routing::{get, post};
use kordlet_api::auth::identity::Identity;
use kordlet_api::errors::ApiError;
use kordlet_api::state::AppState;
use kordlet_domain::command::operator::Cmd as Op;
use kordlet_domain::config::Config;
use kordlet_domain::exec_settings::{MAX_MODEL_CACHE, catalog_from_cache, defaults_response, with_catalog};
use kordlet_domain::{Command, Reply};
use kordlet_journal::JournalError;
use serde_json::Value;

use crate::dto::owner::Caller;
use crate::dto::worker::{domain_config, json_body, now, ok, reply_response, submit};
use crate::render::run::{COMPLETION_KINDS, completions};

/// The model cache file of a Codex home, parsed; `None` when it is missing, a symlink, too large or not JSON.
pub fn read_cache_at(home: &FsPath) -> Option<Value> {
    if !home.is_absolute() {
        return None;
    }
    let path = home.join("models_cache.json");
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_MODEL_CACHE {
        return None;
    }
    let raw = std::fs::read(&path).ok()?;
    if raw.len() as u64 > MAX_MODEL_CACHE {
        return None;
    }
    serde_json::from_slice(&raw).ok()
}

fn expand_user(text: &str, home: Option<String>) -> PathBuf {
    match (text.strip_prefix('~'), home) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with('/') => PathBuf::from(format!("{home}{rest}")),
        _ => PathBuf::from(text),
    }
}

/// `execution_settings.read_local_model_catalog`: the configured Codex home, else `CODEX_HOME`, else `~/.codex`.
pub fn model_catalog(config: &Config) -> Value {
    let user_home = std::env::var("HOME").ok().filter(|h| !h.is_empty());
    let configured = config
        .get("execution_settings")
        .and_then(|s| s.get("codex_home"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("CODEX_HOME").ok().filter(|s| !s.is_empty()));
    let home = match configured {
        Some(text) => Some(expand_user(&text, user_home)),
        None => user_home.map(|h| PathBuf::from(h).join(".codex")),
    };
    catalog_from_cache(home.and_then(|h| read_cache_at(&h)).as_ref())
}

/// `POST /api/v1/control`.
async fn control(State(state): State<AppState>, identity: Identity, request: Request) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    let (parts, body) = request.into_parts();
    let body = json_body(&state, &parts.headers, body).await?;
    caller.require_admin("Controller credential required")?;
    let command = Command::Operator(Op::Control { body });
    reply_response(submit(&state, command, "operator").await?)
}

/// `GET /api/v1/execution/defaults`.
async fn defaults(State(state): State<AppState>, identity: Identity) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_admin("Execution defaults require owner access")?;
    let config = domain_config(&state);
    let catalog = model_catalog(&config.domain);
    let live = state.controller.live();
    Ok(ok(&defaults_response(&*live, &catalog)?))
}

/// `POST /api/v1/execution/defaults`: the answer is the new defaults with the machine's model catalog.
async fn set_defaults(
    State(state): State<AppState>,
    identity: Identity,
    request: Request,
) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_admin("Execution defaults require owner access")?;
    let (parts, body) = request.into_parts();
    let body = json_body(&state, &parts.headers, body).await?;
    let command = Command::Operator(Op::SetExecutionDefaults { body });
    match submit(&state, command, "operator").await? {
        Reply::V1(value) => {
            let catalog = model_catalog(&domain_config(&state).domain);
            Ok(ok(&with_catalog(value, &catalog)))
        }
        other => reply_response(other),
    }
}

/// The payloads of every completion event, oldest first.
async fn completion_payloads(state: &AppState) -> Result<Vec<String>, ApiError> {
    let readers = state.controller.journal().readers();
    tokio::task::spawn_blocking(move || {
        readers.with(|conn| {
            let marks = vec!["?"; COMPLETION_KINDS.len()].join(", ");
            let mut statement = conn.prepare_cached(&format!(
                "SELECT payload FROM events WHERE type IN ({marks}) ORDER BY seq"
            ))?;
            let rows = statement.query_map(rusqlite::params_from_iter(COMPLETION_KINDS), |r| r.get::<_, String>(0))?;
            rows.collect::<Result<Vec<_>, _>>().map_err(JournalError::from)
        })
    })
    .await
    .map_err(|_| ApiError::Internal)?
    .map_err(|_| ApiError::Internal)
}

/// `GET /api/v1/usage`.
async fn usage(State(state): State<AppState>, identity: Identity) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    caller.scope(&state, "usage:read", None)?;
    let projects = caller.is_brain().then(|| caller.projects(&state));
    let payloads = completion_payloads(&state).await?;
    let live = state.controller.live();
    let config = domain_config(&state);
    let value = kordlet_domain::usage::usage(
        &*live,
        &config.domain,
        now(&state),
        projects.as_deref(),
        &completions(&payloads),
    );
    Ok(ok(&value))
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: the routes this module serves.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/control", post(control))
        .route("/api/v1/execution/defaults", get(defaults).post(set_defaults))
        .route("/api/v1/usage", get(usage))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_catalog_reads_only_a_plain_cache_file_under_an_absolute_home() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_cache_at(dir.path()).is_none(), "no cache file");
        std::fs::write(
            dir.path().join("models_cache.json"),
            json!({"fetched_at": "2027-01-01", "models": [{"slug": "model-a", "display_name": "Model A"}]}).to_string(),
        )
        .unwrap();
        let cache = read_cache_at(dir.path()).unwrap();
        let catalog = catalog_from_cache(Some(&cache));
        assert_eq!(catalog["available"], true);
        assert_eq!(catalog["models"][0]["id"], "model-a");
        assert!(read_cache_at(FsPath::new("relative")).is_none());
        #[cfg(unix)]
        {
            let other = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(
                dir.path().join("models_cache.json"),
                other.path().join("models_cache.json"),
            )
            .unwrap();
            assert!(read_cache_at(other.path()).is_none(), "a symlink is refused");
        }
        assert_eq!(catalog_from_cache(None)["available"], false);
    }

    #[test]
    fn a_tilde_home_expands_like_python() {
        assert_eq!(
            expand_user("~/x", Some("/home/user".into())),
            PathBuf::from("/home/user/x")
        );
        assert_eq!(
            expand_user("~other", Some("/home/user".into())),
            PathBuf::from("~other")
        );
        assert_eq!(expand_user("/abs", None), PathBuf::from("/abs"));
    }
}
