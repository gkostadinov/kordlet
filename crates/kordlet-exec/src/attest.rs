//! RouteAttestation of a route: what it can really do (`ARCHITECTURE.md` 5.3, P5-01).
//!
//! A route is (node, account, provider, model, effort). It becomes eligible only after a real micro-request succeeded
//! in the phase's sandbox mode; "auth status says logged in" is not readiness. The attestation also records tool
//! presence for the project profile, a sandbox canary (can write the worktree, can run the toolchain, can reach the
//! registry, cannot read the secret store), which sandbox layer the route runs under (`provider_tool`, `kordlet_os`
//! or `none`) and whether the node enforces egress. A provider whose configured key file is readable by group or
//! others is refused, with the file's mode in the message. A route is attested at enrollment, when its CLI version
//! changes, every 6 hours while idle, and after an `auth`, `model` or `env` failure; it is eligible only while its
//! last attestation passed. A refused route is attested again after a wait that doubles with each refusal in a row up
//! to an hour ([`refused_reattest_s`]), or, refused only for tools the node lacks, once one of them is installed.
//!
//! [`attest`] is pure: the driver runs the micro-request ([`AttestProbe`] in, [`Attestation`] out, through
//! `Executor::attest`) and the canary, and hands over what it saw as a [`RouteProbe`].

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// What a driver's live check is asked to probe (the micro-request); the driver fills a [`RouteProbe`] from it.
#[derive(Debug, Clone, Default)]
pub struct AttestProbe;

/// A driver's live check passed: the micro-request went through. It carries the CLI's version as the CLI reported
/// it ([`version_line`]), so a worker can tell when the CLI changed under it and attest again.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Attestation {
    pub cli_version: Option<String>,
}

/// The most characters of a CLI version the attestation keeps.
pub const VERSION_CHARS: usize = 80;

/// The version a CLI's `--version` output names: its first non-empty line, trimmed, at most [`VERSION_CHARS`]
/// characters; `None` for output with no text.
pub fn version_line(output: &str) -> Option<String> {
    output
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| l.chars().take(VERSION_CHARS).collect())
}

/// How long an idle route's attestation holds.
pub const IDLE_REATTEST_S: i64 = 6 * 3600;

/// How long a refusing attestation holds (a failed check, or a tool some project needs): a route refused by a probe
/// that met a passing condition (a CLI mid-update, a canary under load, a tool installed since) is attested again
/// this soon rather than after [`IDLE_REATTEST_S`]. A refused route takes no job, so no job failure would ever have it
/// attested again, and with `QuotaDispatch` it keeps the node from that provider's work until it is.
pub const FAILED_REATTEST_S: i64 = 600;

/// The longest wait between two attestations of a refused route ([`refused_reattest_s`]): a login fixed after a long
/// streak of refusals keeps the route out of dispatch for at most this long, even where the worker cannot see the
/// login change (the worker resets the streak when it can).
pub const REFUSED_REATTEST_MAX_S: i64 = 3600;

/// How long after a refusing attestation a route is probed again, when `streak` attestations in a row refused it:
/// [`FAILED_REATTEST_S`] after the first, doubling with each further one (10, 20, 40 minutes), never more than
/// [`REFUSED_REATTEST_MAX_S`]. A cause that does not pass by itself (a login that expired, a canary the node always
/// fails) is probed about once an hour rather than every ten minutes.
pub fn refused_reattest_s(streak: u32) -> i64 {
    let doublings = streak.saturating_sub(1).min(16);
    FAILED_REATTEST_S
        .saturating_mul(1 << doublings)
        .min(REFUSED_REATTEST_MAX_S)
}

/// The start of the reason of a tool the profile needs that the node lacks ([`attest`]).
const TOOL_REASON: &str = "tool `";
/// The end of the reason of too many projects lacking tools ([`attest_projects`]).
const PROJECTS_REASON: &str = "projects lack tools";

impl RouteAttestation {
    /// Whether this attestation refuses work: the route failed a check, or some project lacks a tool on the node.
    pub fn refuses(&self) -> bool {
        !self.eligible || !self.project_missing_tools.is_empty()
    }

    /// Whether it refuses only because the node lacks tools a project's profile needs: every other check passed. Only a
    /// tool installed since can change that, which looking the tools up again tells without probing the route.
    pub fn refused_for_tools_only(&self) -> bool {
        self.refuses()
            && self
                .reasons
                .iter()
                .all(|r| r.starts_with(TOOL_REASON) || r.contains(PROJECTS_REASON))
    }

    /// Whether a tool this attestation found missing is present in `present` (the tools looked up again).
    pub fn tool_arrived(&self, present: &BTreeMap<String, bool>) -> bool {
        self.tools
            .iter()
            .any(|(tool, had)| !had && present.get(tool) == Some(&true))
    }
}

/// The sandbox layer a route runs under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxLayer {
    ProviderTool,
    KordletOs,
    None,
}

/// A route.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Route {
    pub node: String,
    pub account: String,
    pub provider: String,
    pub model: String,
    pub effort: String,
}

/// The sandbox canary's findings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Canary {
    pub can_write_worktree: bool,
    pub can_run_toolchain: bool,
    pub can_reach_registry: bool,
    pub can_read_secret_store: bool,
}

/// What the driver saw when it probed the route.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouteProbe {
    /// The micro-request's outcome: `Ok`, or the failure code it ended with (`auth.login_expired`,
    /// `model.not_available_on_account`, ...).
    pub micro_request: Result<(), String>,
    /// Tools of the project profile, present or not.
    pub tools: BTreeMap<String, bool>,
    pub canary: Canary,
    pub layer: SandboxLayer,
    pub egress_enforced: bool,
    /// How a confined session with network is kept to its egress proxy on this node
    /// (`kordlet_proc::sandbox::linux::net_isolation`): on Linux `namespace`, or `port_only: <why>` where the node
    /// cannot give a session a network namespace of its own; `None` elsewhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_isolation: Option<String>,
    /// The mode bits of the provider's configured key file, when it has one.
    pub key_file_mode: Option<(String, u32)>,
    pub cli_version: Option<String>,
    /// The machine runs in bypass mode (RUN-MODE-01): its sessions run under no sandbox layer, so the canary of
    /// Kordlet's profile does not apply to its routes. Left out of the wire when false.
    #[serde(default, skip_serializing_if = "is_false")]
    pub bypass: bool,
    /// What the node tells the owner about how its sessions are kept from its own secrets, without refusing the route
    /// (DENY-SCOPE-02: a state directory below a credential directory). Left out of the wire when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// What an attestation found.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouteAttestation {
    pub route: Route,
    pub eligible: bool,
    /// Why not, one reason per failed check.
    pub reasons: Vec<String>,
    pub layer: SandboxLayer,
    pub egress_enforced: bool,
    /// What the probe said of the node's network isolation ([`RouteProbe::net_isolation`]). It never refuses a route:
    /// a session without a namespace of its own runs as before. Left out of the wire when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_isolation: Option<String>,
    pub tools: BTreeMap<String, bool>,
    /// The projects whose profile needs a tool this node lacks, each with the tools it lacks, sorted: the route stays
    /// eligible for every other project ([`attest_projects`]). Left out of the wire when empty, so a reader that
    /// does not know it sees what it always saw.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub project_missing_tools: BTreeMap<String, Vec<String>>,
    pub cli_version: Option<String>,
    /// The machine runs in bypass mode ([`RouteProbe::bypass`]): the route runs under no sandbox layer. Left out of the
    /// wire when false, so a reader that does not know it sees what it always saw.
    #[serde(default, skip_serializing_if = "is_false")]
    pub bypass: bool,
    /// What the probe noted for the owner ([`RouteProbe::notes`]); never a reason to refuse the route. Left out of the
    /// wire when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// Unix seconds.
    pub at: i64,
}

/// The most projects an attestation names in [`RouteAttestation::project_missing_tools`]. When more projects lack a
/// tool, the route is refused for all of them instead ([`attest_projects`]), so no project is let through by a cut.
pub const MAX_PROJECTS_MISSING: usize = 8;

/// Refuses a key file readable by group or others, naming its mode.
pub fn key_file_ok(path: &str, mode: u32) -> Result<(), String> {
    if mode & 0o077 != 0 {
        Err(format!(
            "the key file {path} is readable by others (mode {:04o}); make it 0600",
            mode & 0o7777
        ))
    } else {
        Ok(())
    }
}

/// Decides a route's attestation from what the probe saw, for the tools the project profile needs.
pub fn attest(route: &Route, probe: &RouteProbe, required_tools: &[String], now_s: i64) -> RouteAttestation {
    let mut reasons = Vec::new();
    if let Err(code) = &probe.micro_request {
        reasons.push(format!("the micro-request failed: {code}"));
    }
    for tool in required_tools {
        if probe.tools.get(tool) != Some(&true) {
            reasons.push(format!("{TOOL_REASON}{tool}` is missing"));
        }
    }
    // Kordlet's OS-profile canary says what a session under that profile can do. A route on the provider tool's own
    // sandbox (an imported enrollment) runs under that tool's sandbox instead, so the canary does not apply to it.
    // Nor to a machine in bypass mode, whose sessions run under no layer at all.
    let c = probe.canary;
    if probe.layer != SandboxLayer::ProviderTool && !probe.bypass {
        if !c.can_write_worktree {
            reasons.push("the sandbox cannot write the worktree".into());
        }
        if !c.can_run_toolchain {
            reasons.push("the sandbox cannot run the toolchain".into());
        }
        if c.can_read_secret_store {
            reasons.push("the sandbox can read the secret store".into());
        }
    }
    // The reason travels to the controller and the owner's views: it names the mode, never the file's path.
    if let Some((path, mode)) = &probe.key_file_mode
        && key_file_ok(path, *mode).is_err()
    {
        let why = format!(
            "the key file is readable by others (mode {:04o}); make it 0600",
            mode & 0o7777
        );
        reasons.push(why);
    }
    RouteAttestation {
        route: route.clone(),
        eligible: reasons.is_empty(),
        reasons,
        layer: probe.layer,
        egress_enforced: probe.egress_enforced,
        net_isolation: probe.net_isolation.clone(),
        tools: probe.tools.clone(),
        project_missing_tools: BTreeMap::new(),
        cli_version: probe.cli_version.clone(),
        bypass: probe.bypass,
        notes: probe.notes.clone(),
        at: now_s,
    }
}

/// Decides a route's attestation from what the probe saw, for the tools each project's profile needs
/// (`project_tools`, by project): a missing tool makes the route ineligible only for the projects that need it, which
/// [`RouteAttestation::project_missing_tools`] names. Every other check holds for the whole route, as in [`attest`].
/// When more than [`MAX_PROJECTS_MISSING`] projects lack a tool, the route is ineligible for every project, with
/// the reason saying so.
pub fn attest_projects(
    route: &Route,
    probe: &RouteProbe,
    project_tools: &BTreeMap<String, Vec<String>>,
    now_s: i64,
) -> RouteAttestation {
    let mut a = attest(route, probe, &[], now_s);
    let missing: BTreeMap<String, Vec<String>> = project_tools
        .iter()
        .filter_map(|(project, tools)| {
            let mut lacks: Vec<String> = tools
                .iter()
                .filter(|t| probe.tools.get(*t) != Some(&true))
                .cloned()
                .collect();
            lacks.sort();
            lacks.dedup();
            (!lacks.is_empty()).then(|| (project.clone(), lacks))
        })
        .collect();
    if missing.len() > MAX_PROJECTS_MISSING {
        let tools: std::collections::BTreeSet<&String> = missing.values().flatten().collect();
        let names: Vec<String> = tools.iter().map(|t| format!("`{t}`")).collect();
        a.reasons.push(format!(
            "{} {PROJECTS_REASON} ({}) on this node",
            missing.len(),
            names.join(", ")
        ));
        a.eligible = false;
    } else {
        a.project_missing_tools = missing;
    }
    a
}

/// Why a route is attested again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trigger {
    Enrollment,
    CliVersionChanged,
    Idle,
    /// After an `auth`, `model` or `env` failure on the route.
    Failure(String),
    /// The last attestation refused the route ([`RouteAttestation::refuses`]) [`refused_reattest_s`] ago.
    Refused,
    /// The last attestation refused the route only for tools the node lacked, and one of them is present now.
    ToolArrived,
}

/// What a route's earlier refusals say about when it is attested again ([`due`]).
#[derive(Debug, Clone, Copy, Default)]
pub struct Refusals<'a> {
    /// How many attestations in a row refused the route, the last one included.
    pub streak: u32,
    /// The tools as the node last looked them up, without probing the route, when it can: a route refused only for
    /// tools is then attested again when one of them arrives, not on a timer.
    pub tools_now: Option<&'a BTreeMap<String, bool>>,
}

/// Whether a route is due for attestation: never attested, its CLI version changed, idle for 6 hours, it failed with a
/// code of the `auth`, `model` or `env` class since, or its last attestation refused it: after
/// [`refused_reattest_s`] of the refusals in a row, or, refused only for tools while the node can look them up
/// ([`Refusals::tools_now`]), once one of them is present.
pub fn due(
    last: Option<&RouteAttestation>,
    cli_version: Option<&str>,
    failure_since: Option<&str>,
    refusals: Refusals<'_>,
    now_s: i64,
) -> Option<Trigger> {
    let Some(last) = last else {
        return Some(Trigger::Enrollment);
    };
    if let Some(code) = failure_since
        && ["auth.", "model.", "env."].iter().any(|c| code.starts_with(c))
    {
        return Some(Trigger::Failure(code.to_string()));
    }
    if cli_version.is_some() && last.cli_version.as_deref() != cli_version {
        return Some(Trigger::CliVersionChanged);
    }
    if now_s - last.at >= IDLE_REATTEST_S {
        return Some(Trigger::Idle);
    }
    if !last.refuses() {
        return None;
    }
    match refusals.tools_now {
        Some(present) if last.refused_for_tools_only() => last.tool_arrived(present).then_some(Trigger::ToolArrived),
        _ => (now_s - last.at >= refused_reattest_s(refusals.streak)).then_some(Trigger::Refused),
    }
}

/// Whether a route may take work now: its last attestation passed.
pub fn eligible(last: Option<&RouteAttestation>) -> bool {
    last.is_some_and(|a| a.eligible)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route() -> Route {
        Route {
            node: "mac".into(),
            account: "personal".into(),
            provider: "local-model".into(),
            model: "m".into(),
            effort: "medium".into(),
        }
    }

    fn passing() -> RouteProbe {
        RouteProbe {
            micro_request: Ok(()),
            tools: BTreeMap::from([("npm".to_string(), true)]),
            canary: Canary {
                can_write_worktree: true,
                can_run_toolchain: true,
                can_reach_registry: true,
                can_read_secret_store: false,
            },
            layer: SandboxLayer::KordletOs,
            egress_enforced: true,
            net_isolation: None,
            key_file_mode: Some(("keys/model.key".into(), 0o100600)),
            cli_version: Some("2.1.0".into()),
            bypass: false,
            notes: Vec::new(),
        }
    }

    // SANDBOX-NETNS-01: the node's network isolation travels with the attestation, so a Linux node whose sessions
    // share its network namespace shows it, and never refuses the route; unknown, it is left off the wire, so a reader
    // that does not know the field sees what it always saw.
    #[test]
    fn the_network_isolation_is_attested_and_refuses_nothing() {
        let mut probe = passing();
        probe.net_isolation = Some("port_only: creating a user and network namespace failed: errno 1".into());
        let a = attest(&route(), &probe, &["npm".into()], 1000);
        assert!(a.eligible, "{:?}", a.reasons);
        assert_eq!(a.net_isolation, probe.net_isolation);
        let wire = serde_json::to_value(&a).unwrap();
        assert!(wire["net_isolation"].as_str().unwrap().starts_with("port_only: "));
        let none = attest(&route(), &passing(), &["npm".into()], 1000);
        let wire = serde_json::to_value(&none).unwrap();
        assert!(wire.get("net_isolation").is_none());
        let back: RouteAttestation = serde_json::from_value(wire).unwrap();
        assert_eq!(back.net_isolation, None);
    }

    // DENY-SCOPE-02: a note of the node's configuration (a state directory below a credential directory) travels with
    // the attestation and refuses nothing; without one it is left off the wire.
    #[test]
    fn a_configuration_note_is_attested_and_refuses_nothing() {
        let mut probe = passing();
        probe.notes = vec!["the worker's state directory lies below a credential directory".into()];
        let a = attest_projects(&route(), &probe, &BTreeMap::new(), 1000);
        assert!(a.eligible, "{:?}", a.reasons);
        assert_eq!(a.notes, probe.notes);
        let wire = serde_json::to_value(&a).unwrap();
        assert_eq!(wire["notes"][0], probe.notes[0]);
        let wire = serde_json::to_value(attest(&route(), &passing(), &[], 1000)).unwrap();
        assert!(wire.get("notes").is_none());
        let back: RouteAttestation = serde_json::from_value(wire).unwrap();
        assert!(back.notes.is_empty());
    }

    #[test]
    fn a_route_is_eligible_only_after_a_real_request_and_a_clean_canary() {
        let a = attest(&route(), &passing(), &["npm".into()], 1000);
        assert!(a.eligible, "{:?}", a.reasons);
        assert!(eligible(Some(&a)));
        assert!(!eligible(None), "never attested, never eligible");
        let mut expired = passing();
        expired.micro_request = Err("auth.login_expired".into());
        let a = attest(&route(), &expired, &["npm".into()], 1000);
        assert!(!a.eligible);
        assert_eq!(a.reasons, ["the micro-request failed: auth.login_expired"]);
        let mut leaky = passing();
        leaky.canary.can_read_secret_store = true;
        leaky.tools.insert("npm".into(), false);
        assert_eq!(attest(&route(), &leaky, &["npm".into()], 0).reasons.len(), 2);
    }

    // A tool one project needs makes the route ineligible for that project alone; past the cap, for every project.
    #[test]
    fn a_missing_tool_refuses_the_route_only_for_the_projects_that_need_it() {
        let mut probe = passing();
        probe.tools.insert("make".into(), false);
        let needs = BTreeMap::from([
            ("alpha".to_string(), vec!["make".to_string(), "npm".to_string()]),
            ("beta".to_string(), vec!["npm".to_string()]),
            ("gamma".to_string(), Vec::new()),
        ]);
        let a = attest_projects(&route(), &probe, &needs, 1000);
        assert!(a.eligible, "{:?}", a.reasons);
        assert_eq!(
            a.project_missing_tools,
            BTreeMap::from([("alpha".to_string(), vec!["make".to_string()])])
        );
        let wire = serde_json::to_value(&a).unwrap();
        assert_eq!(wire["project_missing_tools"], serde_json::json!({"alpha": ["make"]}));
        probe.tools.insert("make".into(), true);
        let clean = attest_projects(&route(), &probe, &needs, 1000);
        probe.tools.insert("make".into(), false);
        assert!(
            serde_json::to_value(&clean)
                .unwrap()
                .get("project_missing_tools")
                .is_none(),
            "left out of the wire when every project has its tools"
        );

        let many: BTreeMap<String, Vec<String>> = (0..=MAX_PROJECTS_MISSING)
            .map(|i| (format!("p{i}"), vec!["make".to_string()]))
            .collect();
        let a = attest_projects(&route(), &probe, &many, 1000);
        assert!(!a.eligible, "past the cap the whole route is refused");
        assert!(a.project_missing_tools.is_empty());
        assert!(a.reasons[0].contains("`make`"), "{:?}", a.reasons);
    }

    #[test]
    fn a_key_file_readable_by_others_is_refused_with_its_mode() {
        assert_eq!(key_file_ok("k", 0o100600), Ok(()));
        let why = key_file_ok("keys/model.key", 0o100644).unwrap_err();
        assert!(why.contains("0644"), "{why}");
        let mut probe = passing();
        probe.key_file_mode = Some(("keys/model.key".into(), 0o100640));
        let a = attest(&route(), &probe, &[], 0);
        assert!(!a.eligible);
        assert!(
            a.reasons.iter().all(|r| !r.contains("keys/model.key")) && a.reasons[0].contains("0640"),
            "the reason names the mode, never the path: {:?}",
            a.reasons
        );
    }

    #[test]
    fn a_route_on_the_provider_tools_sandbox_is_not_judged_by_kordlets_os_canary() {
        let mut probe = passing();
        probe.canary = Canary::default();
        assert!(
            !attest(&route(), &probe, &[], 0).eligible,
            "Kordlet's layer needs its canary"
        );
        probe.layer = SandboxLayer::ProviderTool;
        let a = attest(&route(), &probe, &[], 0);
        assert!(a.eligible, "{:?}", a.reasons);
    }

    // RUN-MODE-01: a machine in bypass mode attests its routes on no layer, says so, and is not judged by a canary of a
    // profile it does not run; the field stays off the wire for every other machine.
    #[test]
    fn a_bypass_machine_attests_its_routes_on_no_layer_without_the_canary() {
        let mut probe = passing();
        probe.canary = Canary::default();
        probe.layer = SandboxLayer::None;
        probe.bypass = true;
        let a = attest(&route(), &probe, &[], 0);
        assert!(a.eligible, "{:?}", a.reasons);
        assert_eq!((a.layer, a.bypass), (SandboxLayer::None, true));
        assert_eq!(serde_json::to_value(&a).unwrap()["bypass"], true);
        let system = serde_json::to_value(attest(&route(), &passing(), &[], 0)).unwrap();
        assert!(system.get("bypass").is_none());
    }

    #[test]
    fn the_version_is_the_first_line_of_the_clis_answer_cut_short() {
        assert_eq!(
            version_line("\n  2.1.0 (Example CLI)\nmore\n").as_deref(),
            Some("2.1.0 (Example CLI)")
        );
        assert_eq!(version_line(" \n\t"), None);
        assert_eq!(version_line(&"9".repeat(200)).map(|v| v.len()), Some(VERSION_CHARS));
    }

    #[test]
    fn attestation_is_due_at_enrollment_on_a_new_cli_after_six_idle_hours_and_after_auth_failures() {
        let a = attest(&route(), &passing(), &[], 1000);
        assert_eq!(due(None, None, None, Refusals::default(), 0), Some(Trigger::Enrollment));
        assert_eq!(
            due(Some(&a), Some("2.1.0"), None, Refusals::default(), 1000 + 3600),
            None
        );
        assert_eq!(
            due(Some(&a), Some("2.2.0"), None, Refusals::default(), 1001),
            Some(Trigger::CliVersionChanged)
        );
        assert_eq!(
            due(
                Some(&a),
                Some("2.1.0"),
                None,
                Refusals::default(),
                1000 + IDLE_REATTEST_S
            ),
            Some(Trigger::Idle)
        );
        assert_eq!(
            due(Some(&a), None, Some("auth.login_expired"), Refusals::default(), 1001),
            Some(Trigger::Failure("auth.login_expired".into()))
        );
        assert_eq!(
            due(Some(&a), None, Some("code.tests_failed"), Refusals::default(), 1001),
            None,
            "a code failure is not the route's"
        );
    }

    // O-6: a refused route takes no job, so only time has it attested again: ten minutes, not six hours, so a probe
    // that met a passing condition keeps the node from the provider's work only that long. A passing one waits the six.
    #[test]
    fn a_refused_route_is_attested_again_after_ten_minutes() {
        let mut probe = passing();
        probe.micro_request = Err("env.tool_missing".into());
        let refused = attest(&route(), &probe, &[], 1000);
        assert!(refused.refuses());
        assert_eq!(
            due(
                Some(&refused),
                None,
                None,
                Refusals::default(),
                1000 + FAILED_REATTEST_S - 1
            ),
            None
        );
        assert_eq!(
            due(
                Some(&refused),
                None,
                None,
                Refusals::default(),
                1000 + FAILED_REATTEST_S
            ),
            Some(Trigger::Refused)
        );
        let mut tools = BTreeMap::new();
        tools.insert("demo".to_string(), vec!["make".to_string()]);
        let lacking = attest_projects(&route(), &passing(), &tools, 1000);
        assert!(lacking.eligible && lacking.refuses());
        assert_eq!(
            due(
                Some(&lacking),
                None,
                None,
                Refusals::default(),
                1000 + FAILED_REATTEST_S
            ),
            Some(Trigger::Refused)
        );
        let passed = attest(&route(), &passing(), &[], 1000);
        assert_eq!(
            due(Some(&passed), None, None, Refusals::default(), 1000 + FAILED_REATTEST_S),
            None
        );
    }

    // REVIEW-FIXES-02: a route refused for a cause that does not pass by itself was probed every ten minutes forever.
    // The wait now doubles with each refusal in a row. REVIEW-FIXES-03 (Medium 2): up to an hour, not the six idle
    // hours, so a route whose login was fixed is not kept out of dispatch for up to six hours.
    #[test]
    fn a_route_refused_again_and_again_waits_twice_as_long_each_time_up_to_an_hour() {
        assert_eq!(refused_reattest_s(0), FAILED_REATTEST_S);
        assert_eq!(refused_reattest_s(1), FAILED_REATTEST_S);
        assert_eq!(refused_reattest_s(2), 2 * FAILED_REATTEST_S);
        assert_eq!(refused_reattest_s(3), 4 * FAILED_REATTEST_S);
        assert_eq!(refused_reattest_s(4), REFUSED_REATTEST_MAX_S);
        assert_eq!(refused_reattest_s(7), 3600);
        assert_eq!(refused_reattest_s(u32::MAX), 3600);
        let mut probe = passing();
        probe.micro_request = Err("auth.login_expired".into());
        let refused = attest(&route(), &probe, &[], 1000);
        assert!(!refused.refused_for_tools_only());
        let third = Refusals {
            streak: 3,
            ..Refusals::default()
        };
        assert_eq!(
            due(Some(&refused), None, None, third, 1000 + 4 * FAILED_REATTEST_S - 1),
            None
        );
        assert_eq!(
            due(Some(&refused), None, None, third, 1000 + 4 * FAILED_REATTEST_S),
            Some(Trigger::Refused)
        );
    }

    // REVIEW-FIXES-02: a route refused only for a missing tool is attested again when the tool arrives, which looking it
    // up tells without probing the route; nothing else is due before the idle hours. Without a lookup, the backoff.
    #[test]
    fn a_route_refused_only_for_a_tool_is_attested_again_when_the_tool_arrives() {
        let mut probe = passing();
        probe.tools.insert("make".into(), false);
        let needs = BTreeMap::from([("alpha".to_string(), vec!["make".to_string()])]);
        let lacking = attest_projects(&route(), &probe, &needs, 1000);
        assert!(lacking.refused_for_tools_only());
        let whole = attest(&route(), &probe, &["make".into()], 1000);
        assert!(!whole.eligible && whole.refused_for_tools_only());
        let still = BTreeMap::from([("make".to_string(), false), ("npm".to_string(), true)]);
        let arrived = BTreeMap::from([("make".to_string(), true), ("npm".to_string(), true)]);
        for a in [&lacking, &whole] {
            let looked = |present| Refusals {
                streak: 1,
                tools_now: Some(present),
            };
            assert_eq!(due(Some(a), None, None, looked(&still), 1000 + 5 * 3600), None);
            assert_eq!(
                due(Some(a), None, None, looked(&arrived), 1001),
                Some(Trigger::ToolArrived)
            );
            assert_eq!(
                due(Some(a), None, None, looked(&still), 1000 + IDLE_REATTEST_S),
                Some(Trigger::Idle)
            );
        }
        // A missing tool beside another cause is the backoff's, not the lookup's.
        probe.canary.can_write_worktree = false;
        let both = attest(&route(), &probe, &["make".into()], 1000);
        assert!(!both.refused_for_tools_only());
        let looked = Refusals {
            streak: 1,
            tools_now: Some(&arrived),
        };
        assert_eq!(due(Some(&both), None, None, looked, 1001), None);
        assert_eq!(
            due(Some(&both), None, None, looked, 1000 + FAILED_REATTEST_S),
            Some(Trigger::Refused)
        );
    }
}
