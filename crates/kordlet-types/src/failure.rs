//! Failure classes and the closed table of failure codes.
//!
//! A failure report carries a code, structured parameters, the phase, whether an external effect may have happened,
//! and a fingerprint. Codes form a closed table: `FailureCode::new` refuses a pair that is not in [`CODES`], so a
//! new code is an edit of this file, never a string made up at a call site. Drivers and the worker runtime are the
//! only emitters. Review findings are not a code: they are a gate result.
//!
//! The table holds the codes of the architecture and the codes v1's failure reasons need so every one of them maps
//! to exactly one code ([`V1_REASONS`], [`from_v1_reason`]). A reason with no better code maps to
//! `internal.unclassified`, which is allowed but counted. The one exception is v1's `code_findings`, which v1 uses
//! both for failed tests and for review findings: it is in [`V1_GATE_REASONS`], not in the table, and
//! [`classify_v1_reason`] decides by the stage whether it is a failure code or a gate result.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::canonical::canonical_json;
use crate::gate::GateResult;
use crate::hash::sha256_hex;

/// The class of a failure; recovery policy is chosen by class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    Transient,
    Capacity,
    Quota,
    Auth,
    Model,
    Env,
    Workspace,
    Code,
    Destination,
    Effect,
    Integrity,
    Policy,
    Resource,
    Lease,
    Internal,
}

impl FailureClass {
    /// Every class, in declaration order.
    pub const ALL: [FailureClass; 15] = [
        FailureClass::Transient,
        FailureClass::Capacity,
        FailureClass::Quota,
        FailureClass::Auth,
        FailureClass::Model,
        FailureClass::Env,
        FailureClass::Workspace,
        FailureClass::Code,
        FailureClass::Destination,
        FailureClass::Effect,
        FailureClass::Integrity,
        FailureClass::Policy,
        FailureClass::Resource,
        FailureClass::Lease,
        FailureClass::Internal,
    ];

    /// The name, lower case.
    pub const fn as_str(self) -> &'static str {
        match self {
            FailureClass::Transient => "transient",
            FailureClass::Capacity => "capacity",
            FailureClass::Quota => "quota",
            FailureClass::Auth => "auth",
            FailureClass::Model => "model",
            FailureClass::Env => "env",
            FailureClass::Workspace => "workspace",
            FailureClass::Code => "code",
            FailureClass::Destination => "destination",
            FailureClass::Effect => "effect",
            FailureClass::Integrity => "integrity",
            FailureClass::Policy => "policy",
            FailureClass::Resource => "resource",
            FailureClass::Lease => "lease",
            FailureClass::Internal => "internal",
        }
    }
}

impl fmt::Display for FailureClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for FailureClass {
    type Err = UnknownCode;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        FailureClass::ALL
            .into_iter()
            .find(|c| c.as_str() == s)
            .ok_or_else(|| UnknownCode(s.to_string()))
    }
}

use FailureClass::{
    Auth, Capacity, Code, Destination, Effect, Env, Integrity, Internal, Lease, Model, Policy, Quota, Resource,
    Transient, Workspace,
};

/// The closed table of failure codes. Codes after the architecture's selection are marked with the v1 reason that
/// needs them.
pub const CODES: &[(FailureClass, &str)] = &[
    (Transient, "network_unreachable"),
    (Transient, "provider_overloaded"),
    (Transient, "provider_stream_stalled"),
    (Transient, "tool_timeout"),
    (Transient, "controller_unreachable"),
    (Transient, "provider_error"),  // v1 provider codes api_error, server_error
    (Transient, "stage_timeout"),   // v1 timeout: the step's time limit
    (Transient, "output_limit"),    // v1 output_limit: the session streamed more than the worker allows
    (Transient, "resume_failed"),   // v1 resume_failed
    (Transient, "hub_unreachable"), // v1 hub_unavailable
    (Capacity, "no_slot"),
    (Capacity, "node_offline"),
    (Capacity, "node_suspended"),
    (Capacity, "disk_low"),
    (Capacity, "memory_pressure"),
    (Capacity, "workspace_busy"),
    (Quota, "window_exhausted"),
    (Quota, "rate_limited"),
    (Quota, "spend_cap_reached"),
    (Auth, "login_expired"),
    (Auth, "key_invalid"),
    (Auth, "repo_access_denied"),
    (Auth, "scope_missing"),
    (Model, "not_available_on_account"),
    (Model, "context_overflow"),
    (Model, "refusal"),
    (Model, "output_invalid"),
    (Model, "no_final_result"),
    (Model, "request_invalid"), // v1 provider code invalid_request_error
    (Env, "tool_missing"),
    (Env, "toolchain_mismatch"),
    (Env, "dependency_install_failed"),
    (Env, "sandbox_denied"),
    (Env, "zero_tests_collected"),
    (Env, "preflight_failed"),
    (Env, "variable_missing"),
    (Env, "runtime_error"),        // v1 runtime
    (Env, "process_start_failed"), // v1 process_start_failed
    (Env, "context_missing"),      // v1 context, context_missing, private_archive_unavailable
    (Workspace, "checkout_failed"),
    (Workspace, "base_missing"),
    (Workspace, "bundle_invalid"),
    (Workspace, "disk_full"),
    (Workspace, "locked"),
    (Workspace, "cleanup_failed"), // v1 completed_cleanup_failed
    (Code, "tests_failed"),
    (Code, "build_failed"),
    (Code, "ci_failed"),
    (Code, "merge_conflict"),
    (Code, "no_progress"),
    (Code, "plan_invalid"),
    (Code, "command_failed"),
    (Destination, "moved"),
    (Destination, "churn"),
    (Destination, "protected_refused"),
    (Destination, "pr_closed_externally"),
    (Destination, "checks_timeout"),
    (Effect, "outcome_unknown"),
    (Effect, "health_unverified"),
    (Effect, "readback_mismatch"),
    (Integrity, "checksum_mismatch"),
    (Integrity, "source_mismatch"),
    (Integrity, "tests_modified"),
    (Integrity, "evidence_invalid"),
    (Integrity, "signature_mismatch"),       // v1 signature_mismatch
    (Integrity, "reference_mismatch"),       // v1 reference_mismatch
    (Integrity, "artifact_missing"),         // v1 artifact_missing
    (Integrity, "artifact_invalid"),         // v1 artifact_invalid
    (Integrity, "dependency_lock_changed"),  // v1 dependency_lock_changed
    (Integrity, "readonly_modified"),        // v1 readonly_modified
    (Integrity, "evidence_modified_source"), // v1 evidence_modified_source
    (Integrity, "identity_mismatch"),        // v1 identity_mismatch
    (Integrity, "context_invalid"),          // v1 invalid_context
    (Integrity, "evidence_unverified"),      // v1 evidence_unverified
    (Integrity, "source_progress_invalid"),  // v1 ci_source_progress_invalid
    (Integrity, "unspecified"),              // v1 integrity_failure
    (Policy, "approval_required"),
    (Policy, "approval_declined"),
    (Policy, "budget_exhausted"),
    (Policy, "human_only_step"),
    (Policy, "scope_denied"),       // v1 scope_denied
    (Policy, "permission_denied"),  // v1 permission_denied
    (Policy, "dependency_refused"), // v1 dependency policy reasons
    (Policy, "workspace_policy"),   // v1 workspace_policy
    (Policy, "operator_cancelled"), // v1 cancelled, operator_cancelled
    (Resource, "lease_busy"),
    (Resource, "reservation_denied"),
    (Resource, "hub_lock_stale"),
    (Lease, "expired"),
    (Lease, "fenced"),
    (Internal, "invariant_violation"),
    (Internal, "unclassified"),
];

/// Parameters that name a moment or a duration rather than what failed, by exact name.
pub const VOLATILE_PARAMS: &[&str] = &[
    "retry_after",
    "retry_after_s",
    "retry_after_ms",
    "elapsed_ms",
    "elapsed_s",
    "attempt",
];

/// Whether a parameter is left out of the fingerprint: a name in [`VOLATILE_PARAMS`] or one ending in `_at`
/// (`reset_at`, `expires_at`), so a later occurrence of the same failure has the same fingerprint.
pub fn is_volatile_param(name: &str) -> bool {
    VOLATILE_PARAMS.contains(&name) || name.ends_with("_at")
}

/// A class and code pair that is not in [`CODES`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown failure code {0:?}")]
pub struct UnknownCode(pub String);

/// A typed failure with a stable code and a fingerprint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FailureCode {
    pub class: FailureClass,
    pub code: String,
    pub params: Map<String, Value>,
    pub phase: Option<String>,
    pub effect_possible: bool,
    pub fingerprint: String,
}

impl FailureCode {
    /// A failure with no parameters and no phase; refuses a pair that is not in [`CODES`].
    pub fn new(class: FailureClass, code: &str) -> Result<Self, UnknownCode> {
        if !is_known(class, code) {
            return Err(UnknownCode(format!("{}.{code}", class.as_str())));
        }
        let mut out = FailureCode {
            class,
            code: code.to_string(),
            params: Map::new(),
            phase: None,
            effect_possible: false,
            fingerprint: String::new(),
        };
        out.refresh_fingerprint();
        Ok(out)
    }

    /// `internal.unclassified`, the failure every unknown reason maps to.
    pub fn unclassified() -> Self {
        let mut out = FailureCode {
            class: Internal,
            code: "unclassified".to_string(),
            params: Map::new(),
            phase: None,
            effect_possible: false,
            fingerprint: String::new(),
        };
        out.refresh_fingerprint();
        out
    }

    /// Adds a parameter (for example `reset_at` of `quota.window_exhausted`).
    pub fn with_param(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.params.insert(key.to_string(), value.into());
        self.refresh_fingerprint();
        self
    }

    /// Sets the phase the failure happened in.
    pub fn with_phase(mut self, phase: &str) -> Self {
        self.phase = Some(phase.to_string());
        self.refresh_fingerprint();
        self
    }

    /// Records that an external effect may have happened, so the failure is never replayed blindly.
    pub fn with_effect_possible(mut self, possible: bool) -> Self {
        self.effect_possible = possible;
        self.refresh_fingerprint();
        self
    }

    /// `class.code`, for example `quota.window_exhausted`.
    pub fn full_code(&self) -> String {
        format!("{}.{}", self.class.as_str(), self.code)
    }

    /// Whether the pair is in the closed table.
    pub fn is_known(&self) -> bool {
        is_known(self.class, &self.code)
    }

    /// The fingerprint this failure should carry. It identifies "the same failure again", so time-like parameters
    /// that differ between two otherwise identical failures (see [`is_volatile_param`]) are left out:
    ///
    /// ```text
    /// sha256_hex(canonical_json({"class", "code", "effect_possible", "params": <params minus volatile ones>, "phase"}))
    /// ```
    pub fn compute_fingerprint(&self) -> String {
        let params: Map<String, Value> = self
            .params
            .iter()
            .filter(|(k, _)| !is_volatile_param(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let signature = serde_json::json!({
            "class": self.class.as_str(),
            "code": self.code,
            "params": Value::Object(params),
            "phase": self.phase,
            "effect_possible": self.effect_possible,
        });
        sha256_hex(&canonical_json(&signature))
    }

    /// Recomputes the fingerprint after a field changed.
    pub fn refresh_fingerprint(&mut self) {
        self.fingerprint = self.compute_fingerprint();
    }
}

impl FromStr for FailureCode {
    type Err = UnknownCode;

    /// Parses `class.code`.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (class, code) = s.split_once('.').ok_or_else(|| UnknownCode(s.to_string()))?;
        let class: FailureClass = class.parse().map_err(|_| UnknownCode(s.to_string()))?;
        FailureCode::new(class, code)
    }
}

/// Whether `class.code` is in the closed table.
pub fn is_known(class: FailureClass, code: &str) -> bool {
    CODES.iter().any(|(c, name)| *c == class && *name == code)
}

/// Every v1 failure reason (and every v1 failure category, which v1 also stores as a reason) with the one code it
/// maps to. Sources: `swarmhub/recovery.py` (the reason sets and `classify_failure`), `swarmhub/adapters.py`
/// (diagnostic categories) and `swarmhub/attention.py` (the causes it explains). The parameter `v1_reason` keeps
/// the original reason, so parity decisions can still use it.
pub const V1_REASONS: &[(&str, FailureClass, &str)] = &[
    // Infrastructure categories that v1 copies into the reason.
    ("authentication", Auth, "login_expired"),
    ("quota", Quota, "window_exhausted"),
    ("model", Model, "not_available_on_account"),
    ("network", Transient, "network_unreachable"),
    ("runtime", Env, "runtime_error"),
    ("sandbox", Env, "sandbox_denied"),
    ("dependency", Env, "dependency_install_failed"),
    ("context", Env, "context_missing"),
    ("lease", Lease, "expired"),
    // Transport.
    ("transport", Transient, "network_unreachable"),
    ("transport_unavailable", Transient, "network_unreachable"),
    ("fetch_unavailable", Transient, "network_unreachable"),
    ("controller_unavailable", Transient, "controller_unreachable"),
    ("heartbeat_unavailable", Transient, "controller_unreachable"),
    ("timeout", Transient, "stage_timeout"),
    ("evidence_transport", Transient, "network_unreachable"),
    ("hub_unavailable", Transient, "hub_unreachable"),
    // Other infrastructure reasons.
    ("lease_expired", Lease, "expired"),
    ("worker_unavailable", Capacity, "node_offline"),
    ("process_start_failed", Env, "process_start_failed"),
    ("executable_missing", Env, "tool_missing"),
    ("incomplete_agent_stream", Transient, "provider_stream_stalled"),
    ("completed_cleanup_failed", Workspace, "cleanup_failed"),
    ("agent_failed", Model, "no_final_result"),
    ("resume_failed", Transient, "resume_failed"),
    ("output_limit", Transient, "output_limit"),
    ("disk_full", Workspace, "disk_full"),
    ("dependency_tool_missing", Env, "tool_missing"),
    ("dependency_timeout", Transient, "tool_timeout"),
    ("dependency_install_failed", Env, "dependency_install_failed"),
    ("dependency_install_incomplete", Env, "dependency_install_failed"),
    ("reader_unavailable", Env, "context_missing"),
    ("context_missing", Env, "context_missing"),
    ("private_archive_unavailable", Env, "context_missing"),
    ("answer_generation_failed", Model, "output_invalid"),
    ("review_verdict_unreadable", Model, "output_invalid"),
    ("structured_response_invalid", Model, "output_invalid"),
    ("brainstorm_response_format", Model, "output_invalid"),
    ("brainstorm_wait_expired", Transient, "stage_timeout"),
    ("requested_harness_unavailable_on_matching_fleet", Capacity, "no_slot"),
    // Integrity.
    ("checksum_mismatch", Integrity, "checksum_mismatch"),
    ("source_mismatch", Integrity, "source_mismatch"),
    ("signature_mismatch", Integrity, "signature_mismatch"),
    ("reference_mismatch", Integrity, "reference_mismatch"),
    ("artifact_missing", Integrity, "artifact_missing"),
    ("artifact_invalid", Integrity, "artifact_invalid"),
    ("dependency_lock_changed", Integrity, "dependency_lock_changed"),
    ("readonly_modified", Integrity, "readonly_modified"),
    ("evidence_modified_source", Integrity, "evidence_modified_source"),
    ("tests_modified_source", Integrity, "tests_modified"),
    ("invalid_worker_evidence", Integrity, "evidence_invalid"),
    ("identity_mismatch", Integrity, "identity_mismatch"),
    ("invalid_context", Integrity, "context_invalid"),
    ("evidence_unverified", Integrity, "evidence_unverified"),
    ("review_evidence_unavailable", Integrity, "evidence_unverified"),
    ("integrity_failure", Integrity, "unspecified"),
    ("ci_source_progress_invalid", Integrity, "source_progress_invalid"),
    // Authority.
    ("scope_denied", Policy, "scope_denied"),
    ("permission_denied", Policy, "permission_denied"),
    ("dependency_not_authorized", Policy, "dependency_refused"),
    ("dependency_scope", Policy, "dependency_refused"),
    ("dependency_hooks_policy", Policy, "dependency_refused"),
    ("dependency_requirements_policy", Policy, "dependency_refused"),
    ("dependency_manager_unpinned", Policy, "dependency_refused"),
    ("dependency_lock_missing", Policy, "dependency_refused"),
    ("dependency_manifest_invalid", Policy, "dependency_refused"),
    ("dependency_manifest_limit", Policy, "dependency_refused"),
    ("authority_required", Policy, "approval_required"),
    ("workspace_policy", Policy, "workspace_policy"),
    ("publication_reconciliation_required", Effect, "outcome_unknown"),
    ("repair_scope_budget_exhausted", Policy, "budget_exhausted"),
    ("workflow_jobs_wait_budget_exhausted", Policy, "budget_exhausted"),
    ("cancelled", Policy, "operator_cancelled"),
    ("dependency_cancelled", Policy, "operator_cancelled"),
    ("operator_cancelled", Policy, "operator_cancelled"),
    // Code.
    ("invalid_plan", Code, "plan_invalid"),
    ("command_failed", Code, "command_failed"),
    ("dependency_merge_conflict", Code, "merge_conflict"),
    ("ci_failed", Code, "ci_failed"),
    ("ci_no_source_progress", Code, "no_progress"),
    // Reasons v1 never wrote, reported beside v1's category for the incident regression set (ARCHITECTURE.md 7.5): a
    // check whose runner collected no tests, an agent whose final message says it was blocked, and an implementation
    // that left its base unchanged (flag `ChangeRequired`). Each result also carries its exact `data.failure_code`.
    ("zero_tests_collected", Env, "zero_tests_collected"),
    ("agent_blocked", Code, "no_progress"),
    ("no_source_change", Code, "no_progress"),
    // Destination.
    ("destination_changed", Destination, "moved"),
    // Recovery's own configuration.
    (
        "recovery_configuration_or_checkpoint_invalid",
        Internal,
        "invariant_violation",
    ),
    // No better code: counted as unclassified.
    ("unclassified_executor_failure", Internal, "unclassified"),
    ("provider", Internal, "unclassified"),
    ("unknown", Internal, "unclassified"),
];

/// v1's recognised provider error codes (`swarmhub/recovery.py` `_PROVIDER_CODES`) with their codes.
pub const V1_PROVIDER_CODES: &[(&str, FailureClass, &str)] = &[
    ("model_not_found", Model, "not_available_on_account"),
    ("invalid_request_error", Model, "request_invalid"),
    ("authentication_error", Auth, "key_invalid"),
    ("permission_error", Auth, "scope_missing"),
    ("rate_limit_error", Quota, "rate_limited"),
    ("overloaded_error", Transient, "provider_overloaded"),
    ("api_error", Transient, "provider_error"),
    ("server_error", Transient, "provider_error"),
];

fn lookup(table: &[(&str, FailureClass, &str)], key: &str, param: &str) -> FailureCode {
    let base = table
        .iter()
        .find(|(k, _, _)| *k == key)
        .and_then(|(_, class, code)| FailureCode::new(*class, code).ok())
        .unwrap_or_else(FailureCode::unclassified);
    base.with_param(param, key)
}

/// v1 failure reasons that are not a failure by themselves: what they mean depends on the stage that reported
/// them ([`classify_v1_reason`]). v1's `classify_failure` writes `code_findings` for review findings and for
/// failed tests alike.
pub const V1_GATE_REASONS: &[&str] = &["code_findings"];

/// What a v1 failure reason becomes once the stage that reported it is known.
#[derive(Debug, Clone, PartialEq)]
pub enum V1Outcome {
    /// A failure with its code.
    Failure(FailureCode),
    /// A gate that ran and judged the work; not a failure and never a failure label.
    Gate(GateResult),
}

/// Classifies a v1 failure reason reported by the v1 stage `stage` (`plan`, `implement`, `test`, `review`,
/// `evidence`, ...). `code_findings` from a review stage is the gate result `findings`; from a test or evidence
/// stage it is `code.tests_failed`; from any other stage it is `code.command_failed`. Every other reason is
/// [`from_v1_reason`].
pub fn classify_v1_reason(reason: &str, stage: &str) -> V1Outcome {
    if !V1_GATE_REASONS.contains(&reason) {
        return V1Outcome::Failure(from_v1_reason(reason));
    }
    let code = match stage {
        "review" => return V1Outcome::Gate(GateResult::Findings),
        "test" | "evidence" => "tests_failed",
        _ => "command_failed",
    };
    let base = FailureCode::new(FailureClass::Code, code).unwrap_or_else(|_| FailureCode::unclassified());
    V1Outcome::Failure(base.with_param("v1_reason", reason).with_param("v1_stage", stage))
}

/// The code of a v1 failure reason, with the reason kept as the parameter `v1_reason`; an unknown reason is
/// `internal.unclassified`. A reason of [`V1_GATE_REASONS`] needs the stage: use [`classify_v1_reason`].
pub fn from_v1_reason(reason: &str) -> FailureCode {
    lookup(V1_REASONS, reason, "v1_reason")
}

/// The code of a v1 provider error code, kept as the parameter `provider_code`; an unknown one is
/// `internal.unclassified`.
pub fn from_v1_provider_code(provider_code: &str) -> FailureCode {
    lookup(V1_PROVIDER_CODES, provider_code, "provider_code")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn table_has_no_duplicates_and_covers_every_class() {
        let pairs: BTreeSet<(FailureClass, &str)> = CODES.iter().copied().collect();
        assert_eq!(pairs.len(), CODES.len());
        for class in FailureClass::ALL {
            assert!(CODES.iter().any(|(c, _)| *c == class), "{class} has no code");
        }
        for (_, code) in CODES {
            assert!(
                code.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "{code}"
            );
        }
    }

    #[test]
    fn required_codes_exist() {
        for full in [
            "capacity.workspace_busy",
            "workspace.locked",
            "env.variable_missing",
            "code.command_failed",
        ] {
            assert!(full.parse::<FailureCode>().is_ok(), "{full}");
        }
    }

    #[test]
    fn new_refuses_unknown_pairs() {
        assert!(FailureCode::new(Quota, "window_exhausted").is_ok());
        assert_eq!(
            FailureCode::new(Quota, "tests_failed"),
            Err(UnknownCode("quota.tests_failed".to_string()))
        );
        assert!("nope.thing".parse::<FailureCode>().is_err());
        assert!("quota".parse::<FailureCode>().is_err());
    }

    #[test]
    fn fingerprint_follows_fields() {
        let a = FailureCode::new(Quota, "window_exhausted").unwrap();
        assert_eq!(a.fingerprint.len(), 64);
        let b = a.clone().with_param("window", "five_hour");
        assert_ne!(a.fingerprint, b.fingerprint);
        assert_eq!(b.fingerprint, b.compute_fingerprint());
        // Two occurrences that differ only in when they reset are the same failure.
        let early = b
            .clone()
            .with_param("reset_at", "2026-11-12T10:00:00.000000Z")
            .with_param("retry_after_s", 60);
        let late = b
            .clone()
            .with_param("reset_at", "2026-11-12T15:00:00.000000Z")
            .with_param("retry_after_s", 9);
        assert_eq!(early.fingerprint, b.fingerprint);
        assert_eq!(early.fingerprint, late.fingerprint);
        assert_ne!(early, late);
        let c = b.clone().with_phase("implement").with_effect_possible(true);
        assert_ne!(b.fingerprint, c.fingerprint);
        assert_eq!(c.full_code(), "quota.window_exhausted");
    }

    #[test]
    fn serde_shape() {
        let f = FailureCode::new(Env, "tool_missing")
            .unwrap()
            .with_param("tool", "cargo");
        let v = serde_json::to_value(&f).unwrap();
        assert_eq!(v["class"], "env");
        assert_eq!(v["code"], "tool_missing");
        assert_eq!(v["params"]["tool"], "cargo");
        assert_eq!(serde_json::from_value::<FailureCode>(v).unwrap(), f);
    }

    #[test]
    fn v1_tables_map_into_the_closed_table_once() {
        for table in [V1_REASONS, V1_PROVIDER_CODES] {
            let keys: BTreeSet<&str> = table.iter().map(|(k, _, _)| *k).collect();
            assert_eq!(keys.len(), table.len(), "a v1 reason is listed twice");
            for (key, class, code) in table {
                assert!(is_known(*class, code), "{key} maps to unknown {class}.{code}");
            }
        }
        assert_eq!(from_v1_reason("disk_full").full_code(), "workspace.disk_full");
        assert_eq!(from_v1_reason("disk_full").params["v1_reason"], "disk_full");
        assert_eq!(from_v1_reason("never_heard_of_it").full_code(), "internal.unclassified");
        assert_eq!(
            from_v1_provider_code("rate_limit_error").full_code(),
            "quota.rate_limited"
        );
        assert_eq!(from_v1_provider_code("x").full_code(), "internal.unclassified");
    }

    #[test]
    fn code_findings_depends_on_the_stage() {
        assert!(!V1_REASONS.iter().any(|(r, _, _)| V1_GATE_REASONS.contains(r)));
        assert!(!CODES.iter().any(|(_, code)| *code == "findings"));
        assert_eq!(
            classify_v1_reason("code_findings", "review"),
            V1Outcome::Gate(GateResult::Findings)
        );
        for (stage, code) in [
            ("test", "code.tests_failed"),
            ("evidence", "code.tests_failed"),
            ("implement", "code.command_failed"),
        ] {
            let V1Outcome::Failure(f) = classify_v1_reason("code_findings", stage) else {
                panic!("{stage} gave a gate result");
            };
            assert_eq!(f.full_code(), code, "{stage}");
            assert_eq!(f.params["v1_reason"], "code_findings");
            assert_eq!(f.params["v1_stage"], stage);
        }
        assert_eq!(
            classify_v1_reason("disk_full", "review"),
            V1Outcome::Failure(from_v1_reason("disk_full"))
        );
    }
}
