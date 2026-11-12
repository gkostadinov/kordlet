//! The owner and brain side of the v1 facade: who the caller is, what a brain credential may do, and the facts the
//! deciders take from the route rather than from the client (`swarmhub/server.py:164-196, 715-728`).
//!
//! v1 builds three things from the credential: the actor (`operator` or `brain:<name>`), the trusted terminal
//! permissions of a new run or card (`merge` and `deploy`, true for the owner and for a brain holding the scope),
//! and the action context of a follow-up (`task`, `merge`, `deploy`, `owner`, `actor`). They are computed here, in
//! one place, so the run, board and brainstorm routes cannot disagree. A client can never supply them: the routes
//! pass them beside the body, and a body key of the same name is the decider's to refuse.
//!
//! [`PublicationRead`] is the seam for the controller's own GitHub read, which owner reconciliation needs: the
//! facade does no network I/O itself. The service that owns the forge client registers it as the controller's
//! service state named [`FORGE_SERVICE`].

use std::sync::Arc;

use axum::response::Response;
use futures_util::future::BoxFuture;
use kordlet_api::auth::identity::{Identity, Role};
use kordlet_api::errors::ApiError;
use kordlet_api::state::AppState;
use kordlet_controller::github::GitHubService;
use kordlet_domain::command::run::ActionContext;
use serde_json::{Map, Value, json};

use crate::dto::worker::{brain_grants, brain_scope, forbidden};

/// The controller service name under which the forge reader is registered.
pub const FORGE_SERVICE: &str = "forge_read";

/// The caller of an owner or brain route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub role: Role,
    /// The brain credential's name; empty for the owner and for workers.
    pub name: String,
}

impl Caller {
    /// The caller an identity names.
    pub fn of(identity: &Identity) -> Caller {
        Caller {
            role: identity.role,
            name: identity.name.clone().unwrap_or_default(),
        }
    }

    /// Whether this is the owner.
    pub fn is_admin(&self) -> bool {
        self.role == Role::Admin
    }

    /// Whether this is a scoped automation client.
    pub fn is_brain(&self) -> bool {
        self.role == Role::Brain
    }

    /// v1's `actor` for every command the caller submits: `operator`, or `brain:<name>`.
    pub fn actor(&self) -> String {
        if self.is_brain() {
            format!("brain:{}", self.name)
        } else {
            "operator".to_string()
        }
    }

    /// The gate every controller route sits behind (`server.py:578`): the owner and brain credentials only.
    pub fn require_controller(&self) -> Result<(), ApiError> {
        if matches!(self.role, Role::Admin | Role::Brain) {
            Ok(())
        } else {
            forbidden("Controller credential required")
        }
    }

    /// An owner-only route with its own refusal text.
    pub fn require_admin(&self, text: &str) -> Result<(), ApiError> {
        if self.is_admin() { Ok(()) } else { forbidden(text) }
    }

    /// `_brain_scope` for a brain; nothing for the owner.
    pub fn scope(&self, state: &AppState, scope: &str, project: Option<&str>) -> Result<(), ApiError> {
        if self.is_brain() {
            brain_scope(state, &self.name, scope, project)
        } else {
            Ok(())
        }
    }

    /// `_brain_scope` with a project taken from a body: a value that is not a text is outside every credential.
    pub fn scope_of(&self, state: &AppState, scope: &str, project: &Value) -> Result<(), ApiError> {
        match project {
            Value::Null => self.scope(state, scope, None),
            Value::String(text) => self.scope(state, scope, Some(text)),
            other if truthy(other) && self.is_brain() => {
                brain_scope(state, &self.name, scope, None)?;
                forbidden("Project is outside brain credential scope")
            }
            _ => self.scope(state, scope, None),
        }
    }

    /// The projects a brain credential covers.
    pub fn projects(&self, state: &AppState) -> Vec<String> {
        brain_grants(state, &self.name).1
    }

    /// Whether the caller holds `scope`: always for the owner.
    pub fn holds(&self, state: &AppState, scope: &str) -> bool {
        self.is_admin() || brain_grants(state, &self.name).0.iter().any(|s| s == scope)
    }

    /// v1's `_terminal_permissions` of a new run or card: what its trusted actor may merge and deploy.
    pub fn terminal_permissions(&self, state: &AppState) -> Map<String, Value> {
        let mut out = Map::new();
        out.insert("merge".into(), Value::Bool(self.holds(state, "cards:merge")));
        out.insert("deploy".into(), Value::Bool(self.holds(state, "runs:deploy")));
        out
    }

    /// The context of a follow-up message, a brainstorm and a card lane move.
    pub fn action_context(&self, state: &AppState) -> ActionContext {
        ActionContext {
            task: self.holds(state, "runs:create"),
            merge: self.holds(state, "cards:merge"),
            deploy: self.holds(state, "runs:deploy"),
            owner: self.is_admin(),
            actor: self.actor(),
        }
    }

    /// The context of a brainstorm route (`server.py:429-432`): a brain may always start a task; only the owner
    /// merges or deploys.
    pub fn brainstorm_context(&self) -> ActionContext {
        ActionContext {
            task: true,
            merge: self.is_admin(),
            deploy: self.is_admin(),
            owner: self.is_admin(),
            actor: self.actor(),
        }
    }
}

/// Python truthiness of a JSON value.
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// The effective policy of a project, or v1's `ValueError("Project is not enrolled")`.
pub fn project_policy(state: &AppState, project: &Value) -> Result<Value, ApiError> {
    let id = project
        .as_str()
        .ok_or_else(|| ApiError::BadRequest("Project is not enrolled".into()))?;
    let config = crate::dto::worker::domain_config(state);
    let live = state.controller.live();
    kordlet_domain::config::effective_project(&*live, &config.domain, id)
        .map(|p| p.to_v1())
        .map_err(ApiError::from)
}

/// v1 `_brain_auto` (`server.py:185-196`): a brain that asks for automatic completion must hold the scope for the
/// action it would take. `action` is the card's own completion action when it has one.
pub fn brain_auto(
    state: &AppState,
    caller: &Caller,
    project: &Value,
    autopilot: bool,
    action: Option<&str>,
) -> Result<(), ApiError> {
    if !autopilot || !caller.is_brain() {
        return Ok(());
    }
    let policy = project_policy(state, project)?;
    let project = project.as_str();
    let action = action.map(str::to_string).unwrap_or_else(|| {
        policy
            .get("completion_action")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                if policy.get("auto_deploy").is_some_and(truthy) {
                    "deploy".into()
                } else {
                    "merge".into()
                }
            })
    });
    let on = |key: &str| policy.get(key).is_some_and(truthy);
    if matches!(action.as_str(), "merge" | "deploy") && on("auto_merge") {
        caller.scope(state, "cards:merge", project)?;
    }
    if action == "deploy" && on("auto_deploy") {
        caller.scope(state, "runs:deploy", project)?;
    }
    Ok(())
}

/// v1 `_action_view` (`server.py:171-183`): a brain sees a card or run without the owner's destructive actions,
/// and a follow-up action it lacks the scope for is marked unavailable.
pub fn action_view(state: &AppState, caller: &Caller, value: &mut Value) {
    if !caller.is_brain() {
        return;
    }
    let (scopes, _) = brain_grants(state, &caller.name);
    let Value::Object(map) = value else {
        return;
    };
    map.insert("can_delete".into(), Value::Bool(false));
    map.insert("can_restore".into(), Value::Bool(false));
    for (kind, scope) in [("task", "runs:create"), ("merge", "cards:merge")] {
        if scopes.iter().any(|s| s == scope) {
            continue;
        }
        if let Some(Value::Object(action)) = map.get_mut("followup_actions").and_then(|a| a.get_mut(kind)) {
            action.insert("available".into(), Value::Bool(false));
            action.insert(
                "reason".into(),
                Value::String("This caller is not authorized for this action".into()),
            );
        }
    }
}

/// What owner reconciliation reads from the forge: the pull request the request names and, for an open one, its
/// destination branch.
pub trait PublicationRead: Send + Sync {
    /// Reads `request` (the domain's `publication_reconcile_read`): answers `{"pull": ..., "branch": ...}` rows as
    /// the forge returned them, or the refusal text.
    fn read(&self, request: Value) -> BoxFuture<'static, Result<Map<String, Value>, String>>;

    /// Reads the destination of a merge follow-up (the domain's `followup_read` request: a `PrepareRead` as JSON):
    /// answers `{"branch", "compare", "observed_at"}` as the forge returned them, or the refusal text.
    fn followup(&self, request: Value) -> BoxFuture<'static, Result<Value, String>>;

    /// Reads what the owner's "bring up to date" needs of the destination (the domain's `update_reads` answer for
    /// `run_id`): answers the `github` observation, or the refusal text.
    fn destination(&self, run_id: String, reads: Value) -> BoxFuture<'static, Result<Value, String>>;

    /// The branch list of `project` as the controller's own forge read saw it, in the shape of a worker's
    /// observation (the `github:<project>` setting), or `None` when one is stored already or none can be read.
    fn branches(&self, project: String) -> BoxFuture<'static, Option<Value>>;
}

/// The forge reader the controller registered, if any: a service that registered one under [`FORGE_SERVICE`], else
/// the controller's own forge service (`kordlet_controller::github`), which cannot implement this facade trait
/// itself because the controller does not depend on this crate.
pub fn forge_reader(state: &AppState) -> Option<Arc<dyn PublicationRead>> {
    if let Some(any) = state.controller.service_state(FORGE_SERVICE) {
        return any.downcast_ref::<Arc<dyn PublicationRead>>().cloned();
    }
    let any = state.controller.service_state(kordlet_controller::github::SERVICE)?;
    let service = any.downcast::<GitHubService>().ok()?;
    Some(Arc::new(ForgeRead {
        service,
        controller: state.controller.clone(),
    }))
}

/// [`PublicationRead`] over the controller's forge service.
struct ForgeRead {
    service: Arc<GitHubService>,
    controller: kordlet_controller::Handle,
}

impl PublicationRead for ForgeRead {
    fn read(&self, request: Value) -> BoxFuture<'static, Result<Map<String, Value>, String>> {
        let service = self.service.clone();
        let live = self.controller.live();
        Box::pin(async move {
            service
                .reconcile_run_observation(live, &request)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn followup(&self, request: Value) -> BoxFuture<'static, Result<Value, String>> {
        let service = self.service.clone();
        let live = self.controller.live();
        Box::pin(async move {
            let read = kordlet_domain::answers::read_from_json(&request)
                .ok_or_else(|| "Invalid follow-up read request".to_string())?;
            let reads = service
                .followup_run_reads(live, &read)
                .await
                .map_err(|e| e.to_string())?;
            Ok(json!({"branch": reads.branch, "compare": reads.compare, "observed_at": reads.observed_at}))
        })
    }

    fn destination(&self, run_id: String, reads: Value) -> BoxFuture<'static, Result<Value, String>> {
        let service = self.service.clone();
        let live = self.controller.live();
        Box::pin(async move {
            service
                .destination_run_observation(live, &run_id, &reads)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn branches(&self, project: String) -> BoxFuture<'static, Option<Value>> {
        let service = self.service.clone();
        let live = self.controller.live();
        Box::pin(async move { service.branch_observation(live, &project).await })
    }
}

/// A route that matched nothing it knows: v1's 404 for the owner, the credential refusal otherwise.
pub fn unrouted(caller: &Caller) -> Result<Response, ApiError> {
    caller.require_controller()?;
    Err(ApiError::UnknownRoute)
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

    use super::*;

    #[test]
    fn python_truthiness() {
        for (value, expected) in [
            (json!(null), false),
            (json!(0), false),
            (json!(""), false),
            (json!([]), false),
            (json!({}), false),
            (json!(0.5), true),
            (json!("x"), true),
            (json!([0]), true),
        ] {
            assert_eq!(truthy(&value), expected, "{value}");
        }
    }

    #[test]
    fn actors_follow_the_credential() {
        let owner = Caller {
            role: Role::Admin,
            name: String::new(),
        };
        let brain = Caller {
            role: Role::Brain,
            name: "brain-a".into(),
        };
        assert_eq!(
            (owner.actor().as_str(), brain.actor().as_str()),
            ("operator", "brain:brain-a")
        );
        assert!(owner.require_controller().is_ok() && brain.require_controller().is_ok());
        let worker = Caller {
            role: Role::Worker,
            name: "w".into(),
        };
        assert_eq!(
            worker.require_controller(),
            Err(ApiError::Forbidden("Controller credential required".into()))
        );
    }
}
