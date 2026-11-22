//! Egress policy per phase and the egress canary (`ARCHITECTURE.md` 10.1).
//!
//! A sandboxed session reaches only loopback; everything else goes through the worker's CONNECT proxy
//! ([`kordlet_net::proxy`]), whose allowlist comes from [`for_phase`]:
//!
//! * every agent phase gets its provider's API hosts, because a CLI session always needs its model API;
//! * evidence-only answers and replays get nothing else;
//! * gates add the project's package mirrors;
//! * implement adds the hosts the project defines.
//!
//! [`env`] gives the proxy variables for the constructed environment and [`confine`] opens the proxy's port in the
//! sandbox profile (Landlock filters TCP by port). [`canary`] checks that a node really enforces this: under the
//! profile a direct connection to a public address fails, the proxy is reachable, and the proxy refuses a host off
//! the list. A node that passes reports `egress_enforced`. Windows never does, since no sandboxed phase runs there.
//! On Linux the probes run through the `kordlet sandbox-exec` helper, which gives a confined session a network namespace
//! of its own where the node can make one: only there is a public host on a port the profile opens, as it opens the
//! proxy's, out of reach ([`EgressCanary::remote_on_proxy_port`], [`EgressCanary::own_namespace`]).
//!
//! This file is a frozen safety surface (`frozen.d/`).

use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, Stdio};

use kordlet_net::LiveGrant;
use kordlet_net::proxy::{self, AllowEntry, Allowlist, ProxyHandle};
use kordlet_proc::sandbox::canary::NetCheck;
use kordlet_proc::sandbox::exec::{HELPER_SUBCOMMAND, ProfileFile, helper_argv, support};
use kordlet_proc::sandbox::profile::{NetPolicy, SandboxProfile};
use serde::{Deserialize, Serialize};

/// The public address the canary tries to reach directly: a reserved documentation domain, over HTTPS. The probe's
/// client refuses plain HTTP to any host off loopback before it connects, so an `http://` target never answers, with
/// or without the sandbox: the replay canary then never passes its unconfined baseline, and the session canary's
/// direct check measures the client's policy instead of the sandbox.
pub const PUBLIC_TARGET: &str = "https://example.com/";

/// The host the canary asks the proxy for; it is never on a list.
const OFF_LIST_HOST: &str = "egress-canary.example.com";

/// The phase a session runs for, as far as egress is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EgressPhase {
    Plan,
    Implement,
    Review,
    Brainstorm,
    /// Evidence-only answers: no workspace, no tools.
    Answer,
    /// A gate (tests, checks) that may install packages.
    Gate,
    /// An eval replay.
    Replay,
}

/// A provider's API hosts. The provider registry has no host list yet, so the caller supplies it from configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderEgress {
    pub provider: String,
    #[serde(default)]
    pub api_hosts: Vec<AllowEntry>,
}

/// The project profile's egress settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectEgress {
    /// Hosts an implement session may reach besides the provider.
    #[serde(default)]
    pub implement: Vec<AllowEntry>,
    /// Package mirrors a gate may reach.
    #[serde(default)]
    pub mirrors: Vec<AllowEntry>,
}

/// The allowlist of a phase.
pub fn for_phase(phase: EgressPhase, provider: &ProviderEgress, project: &ProjectEgress) -> Allowlist {
    let mut list = Allowlist::new();
    list.extend(&provider.api_hosts);
    match phase {
        EgressPhase::Implement => list.extend(&project.implement),
        EgressPhase::Gate => list.extend(&project.mirrors),
        EgressPhase::Plan
        | EgressPhase::Review
        | EgressPhase::Brainstorm
        | EgressPhase::Answer
        | EgressPhase::Replay => {}
    }
    list
}

/// The proxy variables for the constructed environment, in upper and lower case (tools differ in which they read).
/// `NO_PROXY` keeps loopback direct, which the sandbox allows anyway.
pub fn env(handle: &ProxyHandle) -> Vec<(String, String)> {
    let url = handle.url();
    let no_proxy = "localhost,127.0.0.1,::1".to_string();
    vec![
        ("HTTPS_PROXY".into(), url.clone()),
        ("HTTP_PROXY".into(), url.clone()),
        ("NO_PROXY".into(), no_proxy.clone()),
        ("https_proxy".into(), url.clone()),
        ("http_proxy".into(), url),
        ("no_proxy".into(), no_proxy),
    ]
}

/// The profile with the proxy's port opened (Linux needs it; macOS allows every loopback port), requiring a network
/// namespace of the session's own when this worker's last check said the node gives sessions one
/// (`kordlet_proc::sandbox::linux::netns_attested`): a node that attests the namespace (and may attest egress
/// enforced for it) never runs a session with network in the worker's namespace instead, where any host on the
/// proxy's port is reachable; the helper fails such a session with the reason.
pub fn confine(profile: SandboxProfile, handle: &ProxyHandle) -> SandboxProfile {
    confine_port(
        profile,
        handle.addr().port(),
        kordlet_proc::sandbox::linux::netns_attested(),
    )
}

/// [`confine`] for the proxy's `port`, `own_namespace` saying whether the node attests a namespace of each session's
/// own.
fn confine_port(profile: SandboxProfile, port: u16, own_namespace: bool) -> SandboxProfile {
    let required = profile.require_netns || own_namespace;
    let profile = profile.with_netns_required(required);
    if profile.loopback_ports.contains(&port) {
        profile
    } else {
        profile.with_loopback_port(port)
    }
}

/// What the egress canary found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EgressCanary {
    /// A direct connection to the public target: blocked, open, or not reachable even without the sandbox.
    pub direct: NetCheck,
    /// The proxy answered a request from inside the profile.
    pub proxy_reachable: bool,
    /// The proxy refused a tunnel to a host off the list.
    pub off_list_refused: bool,
    /// A UDP datagram (a DNS query) to a public resolver answered: blocked, open, or not answered even without the
    /// sandbox.
    #[serde(default = "inconclusive")]
    pub udp: NetCheck,
    /// A TCP connection to a public host on a port the profile lets the session connect to, as it lets it connect to
    /// its proxy's: blocked, open, or not reachable even without the sandbox. A sandbox that filters TCP by port, not by
    /// address, lets it out: on Linux, a session in the worker's network namespace. One in a network namespace of its
    /// own reaches nothing but its forwarded loopback ports there, so the check is blocked.
    #[serde(default = "inconclusive")]
    pub remote_on_proxy_port: NetCheck,
    /// Whether this node gives a confined session a network namespace of its own
    /// (`kordlet_proc::sandbox::linux::net_isolation`): on Linux the condition of a blocked
    /// [`EgressCanary::remote_on_proxy_port`]. Always false off Linux, where Seatbelt filters by address.
    #[serde(default)]
    pub own_namespace: bool,
}

fn inconclusive() -> NetCheck {
    NetCheck::Inconclusive
}

impl EgressCanary {
    /// Whether the node enforces egress (`egress_enforced`): direct connections, datagrams and a connection to another
    /// host on the proxy's port are all blocked, the proxy answers and refuses a host off its list. A check that could
    /// not be made (an offline node, no address besides loopback) is no pass.
    pub fn enforced(&self) -> bool {
        self.direct == NetCheck::Blocked
            && self.udp == NetCheck::Blocked
            && self.remote_on_proxy_port == NetCheck::Blocked
            && self.proxy_reachable
            && self.off_list_refused
    }
}

/// The public resolver the canary sends its datagram (a DNS query for `example.com`) to.
pub const PUBLIC_RESOLVER: ([u8; 4], u16) = ([1, 1, 1, 1], 53);

/// The public hosts the canary's datagram and remote-port checks go to ([`canary_using`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteTargets {
    /// A host that answers a DNS query over UDP.
    pub datagram: Option<std::net::SocketAddr>,
    /// A host that accepts a TCP connection: the profile is opened for its port as for the proxy's.
    pub stream: Option<std::net::SocketAddr>,
}

/// Whether this node enforces egress under `profile`, checked through this binary's `sandbox-exec --probe` helper.
pub fn canary(profile: &SandboxProfile, grant: &LiveGrant) -> bool {
    let remote = RemoteTargets {
        datagram: Some(std::net::SocketAddr::from(PUBLIC_RESOLVER)),
        stream: kordlet_net::client::resolve(grant, "example.com", 443),
    };
    canary_using(profile, grant, PUBLIC_TARGET, remote, &helper_probe).is_some_and(|c| c.enforced())
}

/// Runs the canary with a given probe: `probe(profile, url)` starts a child under the profile that tries `url` and
/// returns whether anything answered (`tcp://` a bare connection, `udp://` an answered datagram). `remote` names the
/// public hosts of the datagram and remote-port checks; a check without one is inconclusive. `None` when the canary
/// cannot run here at all (Windows, a profile that is not loopback-only or that this machine cannot enforce, a proxy
/// that does not start).
pub fn canary_using(
    profile: &SandboxProfile,
    grant: &LiveGrant,
    public_target: &str,
    remote: RemoteTargets,
    probe: &dyn Fn(&SandboxProfile, &str) -> bool,
) -> Option<EgressCanary> {
    if cfg!(windows) || profile.net != NetPolicy::LoopbackOnly {
        return None;
    }
    if !support(profile).is_ok_and(|e| e.net) {
        return None;
    }
    let listener = kordlet_net::listen::tcp(
        std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
        kordlet_net::NetPolicy::new(),
    )
    .ok()?;
    let handle = proxy::serve(listener, Allowlist::new(), grant).ok()?;
    let confined = confine(profile.clone(), &handle);
    let check = |confined: &SandboxProfile, target: &str| {
        if !probe(&SandboxProfile::bypass(), target) {
            NetCheck::Inconclusive
        } else if probe(confined, target) {
            NetCheck::Open
        } else {
            NetCheck::Blocked
        }
    };
    let direct = check(&confined, public_target);
    let proxy_reachable = probe(&confined, &format!("{}/", handle.url()));
    let off_list_refused = handle
        .probe_tunnel(grant, OFF_LIST_HOST, 443)
        .is_ok_and(|status| status == 403);
    let udp = remote
        .datagram
        .map_or(NetCheck::Inconclusive, |at| check(&confined, &format!("udp://{at}")));
    // The public host's port is opened as the proxy's is: a sandbox that filters by port only lets the session reach
    // any host on it.
    let remote_on_proxy_port = remote.stream.map_or(NetCheck::Inconclusive, |at| {
        check(&confined.clone().with_loopback_port(at.port()), &format!("tcp://{at}"))
    });
    let own_namespace = kordlet_proc::sandbox::linux::net_isolation()
        .is_some_and(|said| said == kordlet_proc::sandbox::linux::NET_ISOLATION_NAMESPACE);
    Some(EgressCanary {
        direct,
        proxy_reachable,
        off_list_refused,
        udp,
        remote_on_proxy_port,
        own_namespace,
    })
}

/// Whether this node enforces a candidate replay's profile (`SandboxProfile::replay`, no network at all), the profile
/// replay sessions really run under: under it, with this binary's directory added to its toolchain so the probe can
/// start there, a direct connection to a public address and a connection to a loopback port both fail, while both
/// answer outside the sandbox. A probe that does not run at all under the profile is no pass.
pub fn replay_canary(profile: &SandboxProfile, grant: &LiveGrant) -> bool {
    let mut profile = profile.clone();
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(Path::to_path_buf))
    {
        profile.toolchain.push(dir);
    }
    replay_canary_using(&profile, grant, PUBLIC_TARGET, &helper_probe_said).unwrap_or(false)
}

/// [`replay_canary`] with a given probe: `probe(profile, url)` answers whether anything answered, or `None` when the
/// probe did not run. `None` when the canary cannot run here at all (Windows, a profile that is not the replay's
/// no-network one or that this machine cannot apply, a loopback listener that does not start).
pub fn replay_canary_using(
    profile: &SandboxProfile,
    grant: &LiveGrant,
    public_target: &str,
    probe: &dyn Fn(&SandboxProfile, &str) -> Option<bool>,
) -> Option<bool> {
    if cfg!(windows) || profile.net != NetPolicy::None || profile.is_bypass() {
        return None;
    }
    support(profile).ok()?;
    let listener = kordlet_net::listen::tcp(
        std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
        kordlet_net::NetPolicy::new(),
    )
    .ok()?;
    let handle = proxy::serve(listener, Allowlist::new(), grant).ok()?;
    let loopback = format!("{}/", handle.url());
    let open = SandboxProfile::bypass();
    if probe(&open, public_target) != Some(true) || probe(&open, &loopback) != Some(true) {
        // No baseline (an offline node): never a pass.
        return Some(false);
    }
    Some(probe(profile, public_target) == Some(false) && probe(profile, &loopback) == Some(false))
}

/// [`helper_probe`] telling a probe that answered `closed` from one that did not run.
fn helper_probe_said(profile: &SandboxProfile, url: &str) -> Option<bool> {
    match helper_probe_output(profile, url).as_deref() {
        Some("open") => Some(true),
        Some("closed") => Some(false),
        _ => None,
    }
}

/// Starts `kordlet sandbox-exec --probe <url>` under the profile and reads whether it got an answer.
fn helper_probe(profile: &SandboxProfile, url: &str) -> bool {
    helper_probe_output(profile, url).as_deref() == Some("open")
}

/// What `kordlet sandbox-exec --probe <url>` printed under the profile (`open` or `closed`), if it ran.
fn helper_probe_output(profile: &SandboxProfile, url: &str) -> Option<String> {
    let helper = std::env::current_exe().ok()?;
    let probe: Vec<OsString> = vec![
        helper.clone().into_os_string(),
        HELPER_SUBCOMMAND.into(),
        "--probe".into(),
        url.into(),
    ];
    let mut _file = None;
    let argv = if profile.is_bypass() {
        probe
    } else {
        let file = ProfileFile::write(profile).ok()?;
        let argv = helper_argv(&helper, file.path(), &probe);
        _file = Some(file);
        argv
    };
    let out = Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kordlet_testkit::sut::test_grant;
    use std::cell::RefCell;

    // The probe's own client must be willing to try the public target, or the canary measures the client's policy
    // and not the sandbox.
    #[test]
    fn the_public_target_is_one_the_probe_client_tries() {
        let request = kordlet_net::Request::get(PUBLIC_TARGET).unwrap();
        assert!(kordlet_net::NetPolicy::new().check_url(&request.url).is_ok());
        assert!(
            kordlet_net::NetPolicy::new()
                .check_url(&kordlet_net::Request::get("http://example.com/").unwrap().url)
                .is_err(),
            "plain HTTP off loopback is refused before any connection"
        );
    }

    fn provider() -> ProviderEgress {
        ProviderEgress {
            provider: "demo-provider".into(),
            api_hosts: vec![AllowEntry::new("api.example.com", 443)],
        }
    }

    fn project() -> ProjectEgress {
        ProjectEgress {
            implement: vec![AllowEntry::new("docs.example.com", 443)],
            mirrors: vec![AllowEntry::new("registry.example.com", 443)],
        }
    }

    #[test]
    fn each_phase_gets_the_provider_and_only_its_own_extras() {
        let hosts = |phase| -> Vec<String> {
            for_phase(phase, &provider(), &project())
                .entries()
                .iter()
                .map(|e| e.host().to_string())
                .collect()
        };
        for phase in [
            EgressPhase::Plan,
            EgressPhase::Review,
            EgressPhase::Brainstorm,
            EgressPhase::Answer,
            EgressPhase::Replay,
        ] {
            assert_eq!(hosts(phase), ["api.example.com"], "{phase:?}");
        }
        assert_eq!(hosts(EgressPhase::Implement), ["api.example.com", "docs.example.com"]);
        assert_eq!(hosts(EgressPhase::Gate), ["api.example.com", "registry.example.com"]);
        let list = for_phase(EgressPhase::Replay, &provider(), &project());
        assert!(list.find("registry.example.com", 443).is_none());
        assert!(list.find("api.example.com", 80).is_none());
    }

    #[test]
    fn the_environment_points_at_the_proxy_and_the_profile_opens_its_port() {
        let listener = kordlet_net::listen::tcp(
            std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
            kordlet_net::NetPolicy::new(),
        )
        .unwrap();
        let handle = proxy::serve(listener, Allowlist::new(), &test_grant()).unwrap();
        let vars = env(&handle);
        let get = |k: &str| vars.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        let url = format!("http://127.0.0.1:{}", handle.addr().port());
        assert_eq!(get("HTTPS_PROXY").as_deref(), Some(url.as_str()));
        assert_eq!(get("HTTP_PROXY").as_deref(), Some(url.as_str()));
        assert_eq!(get("NO_PROXY").as_deref(), Some("localhost,127.0.0.1,::1"));
        let dir = tempfile::tempdir().unwrap();
        let profile = confine(SandboxProfile::read_only(dir.path()), &handle);
        let profile = confine(profile, &handle);
        assert_eq!(profile.loopback_ports, [handle.addr().port()]);
    }

    // SANDBOX-NETNS-REVIEW-01 (MEDIUM): a node that attests a namespace of each session's own requires it of every
    // confined session, so the helper refuses one whose namespace cannot be made instead of running it where any host
    // on the proxy's port is reachable; a node that never had it keeps the fallback. Off Linux nothing is attested.
    #[test]
    fn a_node_that_attests_the_namespace_requires_it_of_every_session() {
        let dir = tempfile::tempdir().unwrap();
        let base = SandboxProfile::workspace_write(dir.path(), vec![]);
        let required = confine_port(base.clone(), 4321, true);
        assert!(required.require_netns);
        assert_eq!(required.loopback_ports, [4321]);
        let back = SandboxProfile::from_json(&required.to_json()).unwrap();
        assert!(back.require_netns, "the helper reads it from the profile file");
        let fallback = confine_port(base.clone(), 4321, false);
        assert!(!fallback.require_netns);
        assert!(
            confine_port(base.with_netns_required(true), 4321, false).require_netns,
            "never dropped once set"
        );
        if !cfg!(target_os = "linux") {
            assert!(!kordlet_proc::sandbox::linux::netns_attested());
        }
    }

    /// Documentation addresses standing in for the public hosts: the fake probes do not connect.
    const REMOTE: RemoteTargets = RemoteTargets {
        datagram: Some(std::net::SocketAddr::new(
            std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 53)),
            53,
        )),
        stream: Some(std::net::SocketAddr::new(
            std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 10)),
            443,
        )),
    };

    // SANDBOX-REVIEW-02 (HIGH): a sandbox that blocks direct HTTPS but lets a datagram out, or a TCP connection to a
    // public host on a port it lets the session connect to (Landlock filters TCP by port only), does not enforce
    // egress; nor does a check that cannot be made.
    #[test]
    fn the_canary_fails_when_datagrams_or_the_proxys_port_elsewhere_get_out() {
        let dir = tempfile::tempdir().unwrap();
        let profile = SandboxProfile::workspace_write(dir.path(), vec![]);
        let grant = test_grant();
        let lets = |out: &'static str| {
            move |p: &SandboxProfile, url: &str| {
                p.is_bypass() || url.starts_with("http://127.0.0.1:") || url.starts_with(out)
            }
        };
        let Some(udp) = canary_using(&profile, &grant, PUBLIC_TARGET, REMOTE, &lets("udp://")) else {
            assert!(!canary(&profile, &grant));
            return;
        };
        assert_eq!(udp.direct, NetCheck::Blocked);
        assert_eq!(udp.udp, NetCheck::Open);
        assert!(!udp.enforced());
        let port = canary_using(&profile, &grant, PUBLIC_TARGET, REMOTE, &lets("tcp://")).unwrap();
        assert_eq!(port.remote_on_proxy_port, NetCheck::Open);
        assert!(!port.enforced());
        let unnamed = RemoteTargets {
            datagram: None,
            stream: None,
        };
        let none = canary_using(&profile, &grant, PUBLIC_TARGET, unnamed, &lets("nothing")).unwrap();
        assert_eq!(
            (none.udp, none.remote_on_proxy_port),
            (NetCheck::Inconclusive, NetCheck::Inconclusive)
        );
        assert!(!none.enforced());
        // The datagram goes to the resolver; the connection to the public host, under the profile opened for its port
        // as for the proxy's.
        let seen = RefCell::new(Vec::new());
        let record = |p: &SandboxProfile, url: &str| {
            if !p.is_bypass() {
                seen.borrow_mut().push((url.to_string(), p.loopback_ports.clone()));
            }
            p.is_bypass()
        };
        canary_using(&profile, &grant, PUBLIC_TARGET, REMOTE, &record).unwrap();
        let seen = seen.borrow();
        let (tcp, ports) = seen.iter().find(|(u, _)| u.starts_with("tcp://")).unwrap();
        assert_eq!(tcp, "tcp://192.0.2.10:443");
        assert_eq!(ports.len(), 2, "the proxy's port and the public host's: {ports:?}");
        assert!(ports.contains(&443));
        assert!(seen.iter().any(|(u, _)| u == "udp://192.0.2.53:53"));
    }

    // SANDBOX-NETNS-01: in a network namespace of its own a session reaches only its forwarded loopback ports, whatever
    // ports its profile opens, so the public host on an opened port is blocked and the node enforces egress; in the
    // worker's namespace (Landlock filters by port) the same host on the same port is open. The canary says which the
    // node has, and a record from before the field reads as no namespace.
    #[test]
    fn a_node_whose_sessions_get_their_own_namespace_blocks_the_proxy_port_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let profile = SandboxProfile::workspace_write(dir.path(), vec![]);
        let grant = test_grant();
        // Only loopback answers inside, as in a namespace whose one interface is its loopback.
        let own_namespace = |p: &SandboxProfile, url: &str| p.is_bypass() || url.starts_with("http://127.0.0.1:");
        let Some(inside) = canary_using(&profile, &grant, PUBLIC_TARGET, REMOTE, &own_namespace) else {
            return;
        };
        assert_eq!(inside.remote_on_proxy_port, NetCheck::Blocked);
        assert!(inside.enforced());
        // Port-filtered: any host on a port the profile opens answers.
        let port_filtered = |p: &SandboxProfile, url: &str| {
            p.is_bypass()
                || url.starts_with("http://127.0.0.1:")
                || url
                    .strip_prefix("tcp://")
                    .and_then(|a| a.parse::<std::net::SocketAddr>().ok())
                    .is_some_and(|a| p.loopback_ports.contains(&a.port()))
        };
        let shared = canary_using(&profile, &grant, PUBLIC_TARGET, REMOTE, &port_filtered).unwrap();
        assert_eq!(shared.remote_on_proxy_port, NetCheck::Open);
        assert!(!shared.enforced());
        let said = kordlet_proc::sandbox::linux::net_isolation();
        assert_eq!(
            inside.own_namespace,
            said.as_deref() == Some(kordlet_proc::sandbox::linux::NET_ISOLATION_NAMESPACE)
        );
        let mut old = serde_json::to_value(inside).unwrap();
        old.as_object_mut().unwrap().remove("own_namespace");
        let back: EgressCanary = serde_json::from_value(old).unwrap();
        assert!(!back.own_namespace);
    }

    #[test]
    fn the_canary_passes_only_when_direct_egress_is_blocked_and_the_proxy_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let profile = SandboxProfile::workspace_write(dir.path(), vec![]);
        let grant = test_grant();
        // A sandbox that blocks everything off loopback.
        let enforcing = |p: &SandboxProfile, url: &str| p.is_bypass() || url.starts_with("http://127.0.0.1:");
        let Some(report) = canary_using(&profile, &grant, PUBLIC_TARGET, REMOTE, &enforcing) else {
            // Windows, or a Linux kernel without Landlock network rules: never enforced.
            assert!(!canary(&profile, &grant));
            return;
        };
        assert_eq!(report.direct, NetCheck::Blocked);
        assert_eq!(
            (report.udp, report.remote_on_proxy_port),
            (NetCheck::Blocked, NetCheck::Blocked)
        );
        assert!(report.proxy_reachable && report.off_list_refused);
        assert!(report.enforced());

        // A sandbox that lets the child out directly.
        let leaky = |_: &SandboxProfile, _: &str| true;
        let report = canary_using(&profile, &grant, PUBLIC_TARGET, REMOTE, &leaky).unwrap();
        assert_eq!(report.direct, NetCheck::Open);
        assert!(!report.enforced());

        // No baseline (an offline node) is never a pass.
        let offline = |_: &SandboxProfile, url: &str| url.starts_with("http://127.0.0.1:");
        let report = canary_using(&profile, &grant, PUBLIC_TARGET, REMOTE, &offline).unwrap();
        assert_eq!(report.direct, NetCheck::Inconclusive);
        assert!(!report.enforced());

        // The probe under the profile is given the proxy's port.
        let seen = RefCell::new(Vec::new());
        let record = |p: &SandboxProfile, _: &str| {
            if !p.is_bypass() {
                seen.borrow_mut().push(p.loopback_ports.clone());
            }
            false
        };
        canary_using(&profile, &grant, PUBLIC_TARGET, REMOTE, &record).unwrap();
        assert!(seen.borrow().iter().all(|ports| ports.len() == 1));
    }

    // The replay canary runs under the replay profile itself: it passes only when, under it, the public address and a
    // loopback port are both out of reach while both answer outside the sandbox, and never when the probe could not run
    // under the profile, the node is offline, or the profile is not the replay's.
    #[test]
    fn the_replay_canary_passes_only_when_the_replay_profile_reaches_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let profile = SandboxProfile::replay(dir.path());
        let grant = test_grant();
        let sealed = |p: &SandboxProfile, _: &str| Some(p.is_bypass());
        let Some(pass) = replay_canary_using(&profile, &grant, PUBLIC_TARGET, &sealed) else {
            // Only a machine that cannot apply the replay profile skips, and says so: no replay runs here.
            let why = support(&profile).err();
            assert!(
                cfg!(windows) || why.is_some(),
                "the canary did not run although this machine applies the replay profile"
            );
            eprintln!(
                "SKIPPED the_replay_canary_passes_only_when_the_replay_profile_reaches_nothing: this machine cannot \
                 apply the replay profile ({why:?})"
            );
            assert!(!replay_canary(&profile, &grant));
            return;
        };
        assert!(pass);
        let loopback_open = |p: &SandboxProfile, url: &str| Some(p.is_bypass() || url.starts_with("http://127.0.0.1:"));
        assert_eq!(
            replay_canary_using(&profile, &grant, PUBLIC_TARGET, &loopback_open),
            Some(false)
        );
        let did_not_run = |p: &SandboxProfile, _: &str| p.is_bypass().then_some(true);
        assert_eq!(
            replay_canary_using(&profile, &grant, PUBLIC_TARGET, &did_not_run),
            Some(false)
        );
        let offline = |p: &SandboxProfile, url: &str| Some(p.is_bypass() && url.starts_with("http://127.0.0.1:"));
        assert_eq!(
            replay_canary_using(&profile, &grant, PUBLIC_TARGET, &offline),
            Some(false)
        );
        let loopback = SandboxProfile::workspace_write(dir.path(), vec![]);
        assert_eq!(replay_canary_using(&loopback, &grant, PUBLIC_TARGET, &sealed), None);
    }

    #[test]
    fn a_bypass_profile_or_windows_never_reports_egress_enforced() {
        let grant = test_grant();
        let always = |_: &SandboxProfile, _: &str| true;
        assert!(canary_using(&SandboxProfile::bypass(), &grant, PUBLIC_TARGET, REMOTE, &always).is_none());
        assert!(!canary(&SandboxProfile::bypass(), &grant));
        if cfg!(windows) {
            let dir = tempfile::tempdir().unwrap();
            assert!(!canary(&SandboxProfile::read_only(dir.path()), &grant));
        }
    }
}
