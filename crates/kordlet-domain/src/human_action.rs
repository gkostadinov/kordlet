//! Human actions and owned processes (`ARCHITECTURE.md` 8.7, P8-07).
//!
//! A human action is an item only a person can do (a login, a cable, a BIOS setting): the exact instruction, the
//! evidence expected back, a timeout, and a hold policy. While it is open, the campaign's leases are kept under a hold
//! budget; when it times out, the leases are released through the template's safe-release steps (the commands
//! [`on_timeout`] answers). An owned process is a background process a worker started: its argv, lifetime and stop
//! marker, so it is stopped only after its identity is checked ([`OwnedProcess::valid`]).

use serde_json::Value;

use crate::command::resource::Cmd;
use crate::view::View;

/// The `(resource, lease_id)` of each lease a human action names; `Err` when an entry is not exactly that.
pub fn leases_named(action: &Value) -> Result<Vec<(String, String)>, String> {
    let Some(list) = action.get("leases").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    list.iter()
        .map(|l| {
            let get = |k: &str| l.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
            match (get("resource"), get("lease_id")) {
                (Some(r), Some(id)) => Ok((r.to_string(), id.to_string())),
                _ => Err("a lease entry names a resource and a lease_id".to_string()),
            }
        })
        .collect()
}

/// The resource commands that release a timed-out human action's leases through the safe-release steps: each lease
/// still active gets a hold budget of one second with those steps (its earlier hold, if any, ended first), which the
/// resources service runs and then releases with receipts. A lease no longer active needs nothing (an expired one
/// leaves through the controller's auto release), and one already under this release is left alone, so the answer
/// can be asked for again after a crash until nothing is left. `Err` for a malformed lease entry.
pub fn on_timeout(action: &Value, view: &dyn View, now_us: i64) -> Result<Vec<Cmd>, String> {
    let mut steps: Vec<String> = action
        .get("safe_release")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    if steps.is_empty() {
        steps.push("release".to_string());
    }
    let closed = action.get("closed_at_us").and_then(Value::as_i64).unwrap_or(now_us);
    let mut out = Vec::new();
    for (resource, lease_id) in leases_named(action)? {
        let Some(doc) = view.entity(crate::entities::resource::KIND, &resource) else {
            continue;
        };
        let lease = doc
            .get("leases")
            .and_then(|l| l.get(&lease_id))
            .cloned()
            .unwrap_or(Value::Null);
        if lease.get("state").and_then(Value::as_str) != Some("active") {
            continue;
        }
        let hold = lease.get("hold").filter(|h| !h.is_null());
        let ours = hold.is_some_and(|h| {
            h.get("safe_release") == Some(&serde_json::json!(steps))
                && h.get("until_us")
                    .and_then(Value::as_i64)
                    .is_some_and(|u| u <= closed + 1_000_000)
        });
        if ours {
            continue;
        }
        if hold.is_some() {
            out.push(Cmd::EndHold {
                resource: resource.clone(),
                lease_id: lease_id.clone(),
            });
        }
        out.push(Cmd::Hold {
            resource,
            lease_id,
            budget_s: 1,
            safe_release: steps.clone(),
        });
    }
    Ok(out)
}

/// A background process a worker owns.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OwnedProcess {
    pub argv: Vec<String>,
    pub lifetime_s: i64,
    /// A token the process carries (an environment marker) that proves it is ours before it is stopped.
    pub stop_marker: String,
}

impl OwnedProcess {
    /// A record is usable when it names a command, a bounded lifetime and a marker long enough to be unguessable.
    pub fn valid(&self) -> bool {
        !self.argv.is_empty()
            && self.argv.iter().all(|a| !a.is_empty() && !a.contains('\0'))
            && (1..=7 * 86_400).contains(&self.lifetime_s)
            && self.stop_marker.len() >= 16
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_timed_out_human_action_releases_its_live_leases_through_the_safe_steps() {
        let mut view = crate::view::MemView::new();
        let put = |view: &mut crate::view::MemView, doc: Value| {
            view.put_doc(kordlet_types::EntityDoc {
                kind: crate::entities::resource::KIND,
                id: "vm:lab".into(),
                rev: 1,
                status: None,
                doc,
            })
        };
        let lease = |state: &str, hold: Value| json!({"holder": "kordlet:s1:1", "state": state, "hold": hold});
        put(
            &mut view,
            json!({"id": "vm:lab", "leases": {"l1": lease("active", Value::Null),
                "l2": lease("active", json!({"until_us": 9_000_000_000_i64, "safe_release": ["power off"]})),
                "l3": lease("released", Value::Null)}}),
        );
        let action = json!({"leases": [{"resource": "vm:lab", "lease_id": "l1"}, {"resource": "vm:lab", "lease_id": "l2"},
            {"resource": "vm:lab", "lease_id": "l3"}], "safe_release": ["restore last healthy image"], "closed_at_us": 10});
        let cmds = on_timeout(&action, &view, 10).unwrap();
        assert_eq!(
            cmds.len(),
            3,
            "l1 held, l2's own hold ended then held, l3 already released"
        );
        assert!(matches!(&cmds[0], Cmd::Hold { lease_id, budget_s: 1, safe_release, .. }
            if lease_id == "l1" && safe_release == &vec!["restore last healthy image".to_string()]));
        assert!(matches!(&cmds[1], Cmd::EndHold { lease_id, .. } if lease_id == "l2"));
        // Once the release holds are in place, asking again answers nothing more.
        let release = json!({"until_us": 1_000_010, "safe_release": ["restore last healthy image"]});
        put(
            &mut view,
            json!({"id": "vm:lab", "leases": {"l1": lease("active", release.clone()), "l2": lease("active", release),
                "l3": lease("released", Value::Null)}}),
        );
        assert!(on_timeout(&action, &view, 20).unwrap().is_empty());
        assert!(on_timeout(&json!({"leases": [{"resource": "vm:lab"}]}), &view, 20).is_err());
    }

    #[test]
    fn an_owned_process_record_is_bounded_and_marked() {
        let p = OwnedProcess {
            argv: vec!["tcpdump".into(), "-i".into(), "eth0".into()],
            lifetime_s: 3600,
            stop_marker: "m".repeat(16),
        };
        assert!(p.valid());
        assert!(
            !OwnedProcess {
                stop_marker: "short".into(),
                ..p.clone()
            }
            .valid()
        );
        assert!(!OwnedProcess { lifetime_s: 0, ..p }.valid());
    }
}
