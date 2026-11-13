//! Resource locks: `resource-acquire` and `resource-release` (R:agent-hub sections 3 to 5).
//!
//! A lock is `resources/<sha256(canonical name)>/owner.json`, taken by `mkdir`: the same canonical name on every
//! machine (`PROJECT:CHECKOUT`), never a mount path. A lock that is held answers the reference's `FileExistsError`
//! plus `holder`, `since` and `stale` (see `locks::held`); it is never taken over. Only the holder releases.

use crate::backend::FsBackend;
use crate::fs::layout::{HubError, Json, mkdir, now_iso, obj, opt, read_json, resource_dir, s, write_json};
use crate::fs::locks::held;

/// `resource-acquire`.
pub fn acquire(hub: &FsBackend, agent: &str, name: &str, task: Option<&str>) -> Result<Json, HubError> {
    let p = hub.path(&["resources", &resource_dir(name)]);
    if let Err(e) = mkdir(&p) {
        return Err(held(e, &p, &|a| crate::fs::registry::recent(hub, a)));
    }
    let value = obj(vec![
        ("resource", s(name)),
        ("agent", s(agent)),
        ("machine", s(&hub.machine)),
        ("at", s(&now_iso())),
        ("task", opt(task)),
    ]);
    write_json(&p.join("owner.json"), &value)?;
    Ok(value)
}

/// `resource-release`.
pub fn release(hub: &FsBackend, agent: &str, name: &str) -> Result<Json, HubError> {
    let p = hub.path(&["resources", &resource_dir(name)]);
    let owner = p.join("owner.json");
    if !owner.is_file() || !read_json(&owner)?.at("agent")?.is(agent) {
        return Err(HubError::value("Only the resource owner may release this lock"));
    }
    std::fs::remove_file(&owner).map_err(|e| HubError::io(&e, &owner))?;
    std::fs::remove_dir(&p).map_err(|e| HubError::io(&e, &p))?;
    Ok(obj(vec![("released", s(name))]))
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}
