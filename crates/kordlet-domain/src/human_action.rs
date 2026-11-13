//! Human actions and owned processes (`ARCHITECTURE.md` 8.7, P8-07).
//!
//! A human action is an item only a person can do (a login, a cable, a BIOS setting): the exact instruction, the
//! evidence expected back, a timeout, and a hold policy. While it is open, the campaign's leases are kept under a hold
//! budget; when it times out, the leases are released through the template's safe-release steps (the commands
//! [`on_timeout`] answers). An owned process is a background process a worker started: its argv, lifetime and stop
//! marker, so it is stopped only after its identity is checked ([`OwnedProcess::valid`]).

use serde_json::Value;

/// The resource commands that end a timed-out human action's holds: each of its leases gets a hold budget of zero
/// length with the safe-release steps, which the resources service runs and then releases with receipts.
pub fn on_timeout(action: &Value) -> Vec<crate::command::resource::Cmd> {
    let steps: Vec<String> = action
        .get("safe_release")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    action
        .get("leases")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|l| {
            Some(crate::command::resource::Cmd::Hold {
                resource: l.get("resource")?.as_str()?.to_string(),
                lease_id: l.get("lease_id")?.as_str()?.to_string(),
                budget_s: 1,
                safe_release: if steps.is_empty() {
                    vec!["release".to_string()]
                } else {
                    steps.clone()
                },
            })
        })
        .collect()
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
    fn a_timed_out_human_action_releases_its_leases_through_the_safe_steps() {
        let action = json!({"leases": [{"resource": "vm:lab", "lease_id": "l1"}, {"resource": "pc:shared", "lease_id": "l2"}],
            "safe_release": ["restore last healthy image"]});
        let cmds = on_timeout(&action);
        assert_eq!(cmds.len(), 2);
        assert!(
            matches!(&cmds[0], crate::command::resource::Cmd::Hold { budget_s: 1, safe_release, .. }
            if safe_release == &vec!["restore last healthy image".to_string()])
        );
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
