//! The API loop's model transport: one turn of an `api-loop` provider carried over HTTP and back, for the background
//! roles that run on the controller and on the eval role (the memory consolidator, the improver).
//!
//! **Configuration.** The owner names each provider in a `model_providers` section, one entry per provider id:
//!
//! | Key | Meaning |
//! |---|---|
//! | `preset` | `anthropic-api` (the Messages wire), `openrouter` or `openai-compatible` (the chat wire) |
//! | `endpoint` | The base address; the wire's route (`/v1/messages`, `/v1/chat/completions`) is appended |
//! | `model` | The model asked for |
//! | `roles_allowed` | The roles the provider may hold (`consolidator`, `improver`, ...) |
//! | `key_file` | The file that holds the credential: an absolute path to a private regular file the controller's user owns, reached through no symlink |
//! | `loopback_unauthenticated` | `true` lets a loopback endpoint run without `key_file` (default `false`) |
//! | `allow_http` | Plain HTTP to the endpoint's host when it is not loopback (default `false`) |
//! | `cost_basis` | `local` or `metered`; the preset's when absent (`openai-compatible` is local) |
//! | `account` | The controller account a metered provider's eval spend is charged to (the eval role needs it) |
//! | `timeout_s` | The longest one turn may take, 1 to 600 (default 120) |
//! | `max_tokens` | The model's output limit per turn, 1 to 65536 (default 4096) |
//!
//! Each entry becomes an `api-loop` provider of the registry ([`ApiProviders::registry`]) with its roles and cost
//! basis, so the role selection (`cheapest`) sees it, and a [`ApiProvider`] with the transport settings. Nothing in
//! a message names a value of the section.
//!
//! **Endpoint rules.** HTTPS, or HTTP on loopback, or HTTP to the host the owner named with `allow_http`; no
//! credentials, query or fragment in the address. Loopback is the literal `127.0.0.1` or `[::1]` only: a name such as
//! `localhost` goes through name resolution and counts as any other host. Every provider needs a `key_file`, except
//! a loopback one the owner marked `loopback_unauthenticated`: any local process (an agent on a worker that shares
//! the machine) can bind the port of a stopped local server and read what is sent to it, so an unauthenticated
//! loopback endpoint is the owner's explicit choice. A key file together with `allow_http` sends the key in clear
//! text; it is allowed (a model server on the owner's network) and `kordlet doctor` warns about it.
//!
//! **A turn.** The credential is read from `key_file` for each turn: the path must be absolute and reach no symlink,
//! the file must be owned by this process's user, and `kordlet_secrets::file::read_file` refuses a file that is not a
//! private regular file (a file others can read, a symlink); a refused file is a refused turn and no request is sent.
//! The request goes through `kordlet_net::Client` (the only crate that opens
//! sockets) under a policy that allows plain HTTP only to the named host; redirects are never followed; the request
//! body is at most [`MAX_REQUEST_BYTES`], the answer at most [`MAX_RESPONSE_BYTES`], and the turn has its timeout.
//! The provider's reported usage (tokens, and the cost when it reports one) comes back with the turn. An error says
//! what failed, never a response body, a header or the credential.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use kordlet_net::{Client, LiveGrant, NetError, NetPolicy, Request};
use serde_json::{Map, Value};

use super::engine::{Message, ModelTurn};
use super::tools::ToolName;
use super::{anthropic, openai};
use crate::registry::{CostBasis, ProviderKind, ProviderSpec, Registry, Role};

/// The section that names the providers.
pub const SECTION: &str = "model_providers";
/// The longest request body sent.
pub const MAX_REQUEST_BYTES: usize = 4 * 1024 * 1024;
/// The longest answer read.
pub const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// The default time one turn may take.
pub const DEFAULT_TIMEOUT_S: u64 = 120;
/// The longest time one turn may take.
pub const MAX_TIMEOUT_S: u64 = 600;
/// The default output limit of a turn.
pub const DEFAULT_MAX_TOKENS: u32 = 4096;
/// The highest output limit of a turn.
pub const MAX_MAX_TOKENS: u32 = 65_536;
/// The Messages API version sent with every Anthropic request.
pub const ANTHROPIC_VERSION: &str = "2023-06-01";

const KEYS: [&str; 11] = [
    "preset",
    "endpoint",
    "model",
    "roles_allowed",
    "key_file",
    "loopback_unauthenticated",
    "allow_http",
    "cost_basis",
    "account",
    "timeout_s",
    "max_tokens",
];

/// Whether a host is loopback by its literal address: `127.0.0.1` or `::1`. A name (`localhost`) is not: it goes
/// through name resolution, which this check cannot vouch for.
fn literal_loopback(host: Option<&str>) -> bool {
    matches!(host, Some("127.0.0.1" | "[::1]"))
}

/// The wire format of a provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wire {
    /// The Anthropic Messages API.
    Anthropic,
    /// The OpenAI-compatible chat API (OpenRouter, local model servers).
    OpenAi,
}

impl Wire {
    fn route(self) -> &'static str {
        match self {
            Wire::Anthropic => anthropic::ROUTE,
            Wire::OpenAi => openai::ROUTE,
        }
    }
}

/// One configured provider's transport settings.
#[derive(Debug, Clone, PartialEq)]
pub struct ApiProvider {
    pub id: String,
    pub wire: Wire,
    /// The address each turn is posted to: the endpoint with the wire's route.
    pub url: String,
    pub model: String,
    /// The credential file; `None` only on a loopback endpoint marked `loopback_unauthenticated`.
    pub key_file: Option<PathBuf>,
    /// The host and port plain HTTP may reach, when the owner allowed it for a host that is not loopback.
    pub allow_http: Option<(String, Option<u16>)>,
    pub timeout: Duration,
    pub max_tokens: u32,
    /// `local` or `metered`, as the registry has it.
    pub cost_basis: CostBasis,
    /// The controller account a metered provider's eval spend is charged to.
    pub account: Option<String>,
}

impl ApiProvider {
    /// The network policy of this provider's client.
    pub fn net_policy(&self) -> NetPolicy {
        let policy = NetPolicy::new();
        match &self.allow_http {
            Some((host, port)) => policy.allow_http(host, *port),
            None => policy,
        }
    }
}

/// The configured providers: the registry they extend and their transport settings.
#[derive(Debug, Clone)]
pub struct ApiProviders {
    pub registry: Registry,
    pub providers: BTreeMap<String, ApiProvider>,
}

impl ApiProviders {
    /// No provider: the built-in registry alone.
    pub fn none() -> ApiProviders {
        ApiProviders {
            registry: Registry::builtin(),
            providers: BTreeMap::new(),
        }
    }

    /// The providers of a `model_providers` section (`None` or `null`: none). An error names the provider and the
    /// key, never a value.
    pub fn from_section(section: Option<&Value>) -> Result<ApiProviders, String> {
        let entries = match section {
            None | Some(Value::Null) => return Ok(ApiProviders::none()),
            Some(Value::Object(map)) => map,
            Some(_) => return Err(format!("{SECTION} must be a table of providers")),
        };
        let mut tables = Vec::new();
        let mut providers = BTreeMap::new();
        for (id, entry) in entries {
            let (table, provider) = provider_of(id, entry)?;
            tables.push(toml::Value::Table(table));
            providers.insert(id.clone(), provider);
        }
        let mut root = toml::Table::new();
        root.insert("provider".into(), toml::Value::Array(tables));
        let text = toml::to_string(&root).map_err(|_| format!("{SECTION}: the providers cannot be written"))?;
        let registry = Registry::from_toml(&text).map_err(|e| format!("{SECTION}: {e}"))?;
        Ok(ApiProviders { registry, providers })
    }

    /// The transport settings of `id`.
    pub fn get(&self, id: &str) -> Option<&ApiProvider> {
        self.providers.get(id)
    }

    /// The spec of a configured provider that may hold `role`.
    pub fn for_role(&self, id: &str, role: Role) -> Result<&ProviderSpec, String> {
        let spec = self
            .registry
            .get(id)
            .filter(|_| self.providers.contains_key(id))
            .ok_or_else(|| format!("no model provider `{id}` is configured"))?;
        if !spec.allows(role) {
            return Err(format!("model provider `{id}` is not allowed that role"));
        }
        Ok(spec)
    }
}

fn str_key<'a>(id: &str, entry: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, String> {
    match entry.get(key) {
        None => Ok(None),
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(Some(s.as_str())),
        Some(_) => Err(format!("{SECTION}.{id}.{key} must be a non-empty string")),
    }
}

fn number_key(id: &str, entry: &Map<String, Value>, key: &str, low: u64, high: u64) -> Result<Option<u64>, String> {
    match entry.get(key) {
        None => Ok(None),
        Some(v) => v
            .as_u64()
            .filter(|n| (low..=high).contains(n))
            .map(Some)
            .ok_or_else(|| format!("{SECTION}.{id}.{key} must be a whole number from {low} to {high}")),
    }
}

fn role_name(role: Role) -> String {
    serde_json::to_value(role)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

/// One provider entry: its registry table and its transport settings.
fn provider_of(id: &str, entry: &Value) -> Result<(toml::Table, ApiProvider), String> {
    let Value::Object(entry) = entry else {
        return Err(format!("{SECTION}.{id} must be a table"));
    };
    if let Some(key) = entry.keys().find(|k| !KEYS.contains(&k.as_str())) {
        return Err(format!("{SECTION}.{id}.{key} is not a known key"));
    }
    let preset = str_key(id, entry, "preset")?.ok_or_else(|| format!("{SECTION}.{id}.preset is required"))?;
    let base = crate::registry::presets()
        .into_iter()
        .find(|p| p.id == preset && p.driver == "api-loop")
        .ok_or_else(|| format!("{SECTION}.{id}.preset is not a known preset"))?;
    let wire = match base.kind {
        ProviderKind::ApiMessages => Wire::Anthropic,
        ProviderKind::ApiChat => Wire::OpenAi,
        _ => {
            return Err(format!(
                "{SECTION}.{id}.preset has no wire format this transport speaks"
            ));
        }
    };
    let model = str_key(id, entry, "model")?.ok_or_else(|| format!("{SECTION}.{id}.model is required"))?;
    let endpoint = str_key(id, entry, "endpoint")?.ok_or_else(|| format!("{SECTION}.{id}.endpoint is required"))?;
    let allow = match entry.get("allow_http") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(format!("{SECTION}.{id}.allow_http must be true or false")),
    };
    let bad_endpoint = || {
        format!(
            "{SECTION}.{id}.endpoint must be HTTPS, loopback HTTP or HTTP to a host named with allow_http, \
             without credentials, query or fragment"
        )
    };
    let request = Request::post(endpoint).map_err(|_| bad_endpoint())?;
    let url = &request.url;
    let host = url.host();
    let loopback = literal_loopback(url.host_str());
    if !matches!(url.scheme(), "http" | "https")
        || host.is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || (url.scheme() == "http" && !loopback && !allow)
    {
        return Err(bad_endpoint());
    }
    // The port is pinned also when the address leaves it to the scheme's default.
    let allow_http = (url.scheme() == "http" && !loopback).then(|| {
        (
            url.host_str().unwrap_or_default().to_string(),
            url.port_or_known_default(),
        )
    });
    let key_file = str_key(id, entry, "key_file")?.map(PathBuf::from);
    if key_file.as_deref().is_some_and(|k| !k.is_absolute()) {
        return Err(format!("{SECTION}.{id}.key_file must be an absolute path"));
    }
    let unauthenticated = match entry.get("loopback_unauthenticated") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Err(format!("{SECTION}.{id}.loopback_unauthenticated must be true or false"));
        }
    };
    if unauthenticated && !loopback {
        return Err(format!(
            "{SECTION}.{id}.loopback_unauthenticated applies only to a 127.0.0.1 or [::1] endpoint"
        ));
    }
    if key_file.is_none() && !unauthenticated {
        return Err(format!(
            "{SECTION}.{id}.key_file is required (a loopback endpoint without one needs \
             loopback_unauthenticated = true)"
        ));
    }
    let account = str_key(id, entry, "account")?.map(str::to_string);
    let roles: Vec<Role> = match entry.get("roles_allowed") {
        Some(Value::Array(items)) if !items.is_empty() => {
            let mut roles = Vec::new();
            for item in items {
                let role = item
                    .as_str()
                    .and_then(|name| Role::ALL.into_iter().find(|r| role_name(*r) == name))
                    .ok_or_else(|| format!("{SECTION}.{id}.roles_allowed names a role that does not exist"))?;
                if !roles.contains(&role) {
                    roles.push(role);
                }
            }
            roles
        }
        _ => return Err(format!("{SECTION}.{id}.roles_allowed must list at least one role")),
    };
    let cost_basis = match str_key(id, entry, "cost_basis")? {
        None => base.cost_basis,
        Some("local") => CostBasis::Local,
        Some("metered") => CostBasis::Metered,
        Some(_) => return Err(format!("{SECTION}.{id}.cost_basis must be local or metered")),
    };
    let timeout_s = number_key(id, entry, "timeout_s", 1, MAX_TIMEOUT_S)?.unwrap_or(DEFAULT_TIMEOUT_S);
    let max_tokens =
        number_key(id, entry, "max_tokens", 1, u64::from(MAX_MAX_TOKENS))?.map_or(DEFAULT_MAX_TOKENS, |n| n as u32);
    let transport = match (url.scheme(), loopback) {
        ("https", _) => "https",
        (_, true) => "loopback_http",
        _ => "http",
    };
    let mut table = toml::Table::new();
    table.insert("preset".into(), preset.into());
    table.insert("id".into(), id.into());
    table.insert("transport".into(), transport.into());
    table.insert("allow_plain_http".into(), (transport == "http").into());
    table.insert(
        "cost_basis".into(),
        match cost_basis {
            CostBasis::Local => "local",
            CostBasis::Metered => "metered",
            CostBasis::Subscription => "subscription",
        }
        .into(),
    );
    table.insert(
        "roles_allowed".into(),
        toml::Value::Array(roles.iter().map(|r| toml::Value::String(role_name(*r))).collect()),
    );
    let provider = ApiProvider {
        id: id.to_string(),
        wire,
        url: format!("{}{}", endpoint.trim_end_matches('/'), wire.route()),
        model: model.to_string(),
        key_file,
        allow_http,
        timeout: Duration::from_secs(timeout_s),
        max_tokens,
        cost_basis,
        account,
    };
    Ok((table, provider))
}

/// Where a key file may be: an absolute path that reaches it through no symlink (a folder on the way, or the file),
/// owned by this process's user. `kordlet_secrets::file::read_file` then checks that it is a private regular file.
pub fn key_file_placed(path: &std::path::Path) -> Result<(), String> {
    if !path.is_absolute() {
        return Err("the provider's key_file must be an absolute path".into());
    }
    match kordlet_proc::fs::symlink_ancestor(std::path::Path::new("/"), path) {
        Ok(None) => {}
        Ok(Some(_)) => {
            return Err(
                "the provider's key_file is refused: its path passes through a symlink; name its real path".into(),
            );
        }
        Err(_) => return Err("the provider's key_file cannot be inspected".into()),
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::symlink_metadata(path).map_err(|_| "the provider's key_file cannot be read".to_string())?;
        if meta.uid() != kordlet_proc::peer::current_uid() {
            return Err("the provider's key_file is refused: another user owns it".into());
        }
    }
    Ok(())
}

/// What one turn used, as the provider reported it.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// What the turn cost in dollars, when the provider says (OpenRouter's `usage.cost`).
    pub cost_usd: Option<f64>,
}

/// The usage a response reports, in either wire format; `None` when it reports none (a local server may not), so a
/// caller estimates rather than counts the turn as free.
pub fn usage_of(wire: Wire, response: &Value) -> Option<Usage> {
    if !response.get("usage").is_some_and(Value::is_object) {
        return None;
    }
    let (input_tokens, output_tokens) = match wire {
        Wire::Anthropic => anthropic::usage(response),
        Wire::OpenAi => openai::usage(response),
    };
    let cost_usd = response
        .get("usage")
        .and_then(|u| u.get("cost"))
        .and_then(Value::as_f64)
        .filter(|c| c.is_finite() && *c >= 0.0);
    Some(Usage {
        input_tokens,
        output_tokens,
        cost_usd,
    })
}

/// Why a sent turn failed, and whether the provider may have charged for it: true once the request may have reached
/// the provider (a timeout, a status other than success, an answer that cannot be read), false when it was refused
/// before any connection.
#[derive(Debug, Clone, PartialEq)]
pub struct SendFailure {
    pub message: String,
    pub maybe_charged: bool,
}

/// The tools a turn offers.
#[derive(Debug, Clone, Copy)]
pub enum Tools<'a> {
    /// The API loop's tools, with `finish` added by the wire.
    Loop(&'a [ToolName]),
    /// Named tools with their input schemas, exactly as given (a caller that needs `finish` lists it).
    Named(&'a [(&'static str, Value)]),
}

/// Where a turn's request runs.
enum Exec {
    /// The caller's runtime, blocked on from a thread that is not one of its workers (a blocking task).
    Handle(tokio::runtime::Handle),
    /// A runtime of the model's own, for a caller with none (the eval role's serving loop).
    Own(tokio::runtime::Runtime),
}

/// One provider's model over HTTP.
pub struct HttpModel {
    provider: ApiProvider,
    grant: LiveGrant,
    client: Client,
    exec: Exec,
}

impl std::fmt::Debug for HttpModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpModel")
            .field("provider", &self.provider.id)
            .field("model", &self.provider.model)
            .finish_non_exhaustive()
    }
}

impl HttpModel {
    /// The model of `provider`. With a runtime handle, each turn blocks on it (call it from a blocking task, never
    /// from an async one); without, the model builds a small runtime of its own.
    pub fn new(
        provider: ApiProvider,
        grant: LiveGrant,
        runtime: Option<tokio::runtime::Handle>,
    ) -> Result<HttpModel, String> {
        let client = Client::try_new(provider.net_policy()).map_err(|_| "the HTTP client cannot start".to_string())?;
        let exec = match runtime {
            Some(handle) => Exec::Handle(handle),
            None => Exec::Own(
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|_| "the model's runtime cannot start".to_string())?,
            ),
        };
        Ok(HttpModel {
            provider,
            grant,
            client,
            exec,
        })
    }

    /// The provider's settings.
    pub fn provider(&self) -> &ApiProvider {
        &self.provider
    }

    /// The request body of a turn.
    pub fn body(&self, system: &str, messages: &[Message], tools: Tools<'_>) -> Value {
        turn_body(&self.provider, system, messages, tools)
    }

    /// The HTTP request of a turn: the body, the credential in the wire's header, the bounds. `Err` when the
    /// credential file is refused or the body is too large; no request is built then.
    pub fn request(&self, body: &Value) -> Result<Request, String> {
        match &self.provider.key_file {
            Some(path) => {
                key_file_placed(path)?;
                let secret = kordlet_secrets::file::read_file(&self.grant, path).map_err(|_| {
                    "the provider's key_file is refused: it must be a private regular file holding one line".to_string()
                })?;
                let key = secret
                    .expose_str()
                    .map(str::trim)
                    .filter(|k| !k.is_empty())
                    .ok_or_else(|| "the provider's key_file holds no key".to_string())?;
                self.request_with_key(body, Some(key))
            }
            None => self.request_with_key(body, None),
        }
    }

    /// The HTTP request of a turn with `key` in the wire's credential header (none without one): the credential
    /// broker builds its requests this way with the key a session's lease holds (`crate::broker`). The key is
    /// borrowed for as long as the request is built.
    pub fn request_with_key(&self, body: &Value, key: Option<&str>) -> Result<Request, String> {
        let bytes = serde_json::to_vec(body).map_err(|_| "the request cannot be written".to_string())?;
        if bytes.len() > MAX_REQUEST_BYTES {
            return Err("the request is larger than a turn may send".into());
        }
        let refused = |_| "the request cannot be built".to_string();
        let mut request = Request::post(&self.provider.url)
            .map_err(refused)?
            .header("Content-Type", "application/json")
            .map_err(refused)?
            .header("Accept", "application/json")
            .map_err(refused)?
            .body(bytes)
            .timeout(self.provider.timeout)
            .max_body(MAX_RESPONSE_BYTES);
        if let Some(key) = key {
            request = match self.provider.wire {
                Wire::Anthropic => request
                    .secret_header("x-api-key", key)
                    .and_then(|r| r.header("anthropic-version", ANTHROPIC_VERSION)),
                Wire::OpenAi => request.bearer(key),
            }
            .map_err(refused)?;
        } else if self.provider.wire == Wire::Anthropic {
            request = request
                .header("anthropic-version", ANTHROPIC_VERSION)
                .map_err(refused)?;
        }
        Ok(request)
    }

    async fn send(&self, request: Request) -> Result<Value, SendFailure> {
        // Whether the provider may have charged for the turn: once the request may have reached it, yes; a refusal
        // before any connection (the policy, an address that cannot be reached) is not charged.
        let failed = |message: String, maybe_charged: bool| SendFailure { message, maybe_charged };
        let response = self.client.send(&self.grant, request).await.map_err(|e| match e {
            NetError::Redirect { status } => failed(
                format!("the provider answered with a redirect ({status}), not followed"),
                true,
            ),
            NetError::Timeout => failed("the provider did not answer in time".into(), true),
            NetError::BodyTooLarge { .. } => {
                failed("the provider's answer is larger than a turn may read".into(), true)
            }
            NetError::Policy(_) => failed("the network policy refused the provider's address".into(), false),
            NetError::Connect
            | NetError::InvalidUrl
            | NetError::InvalidHeader
            | NetError::Setup
            | NetError::Unsupported => failed("the provider could not be reached".into(), false),
            _ => failed("the provider could not be reached".into(), true),
        })?;
        if !response.is_success() {
            return Err(failed(
                format!("the provider answered {}", response.status.as_u16()),
                true,
            ));
        }
        response
            .json::<Value>()
            .map_err(|_| failed("the provider's answer is not JSON".into(), true))
    }

    /// Sends a built request and answers the provider's JSON. Blocking.
    pub fn send_blocking(&self, request: Request) -> Result<Value, String> {
        self.send_charged(request).map_err(|f| f.message)
    }

    /// [`HttpModel::send_blocking`], saying of a failure whether the provider may have charged for the turn (the
    /// credential broker counts such a turn at its reserved worst case). Blocking.
    pub fn send_charged(&self, request: Request) -> Result<Value, SendFailure> {
        match &self.exec {
            Exec::Handle(handle) => handle.block_on(self.send(request)),
            Exec::Own(runtime) => runtime.block_on(self.send(request)),
        }
    }

    /// One turn: the model's turn and the usage the provider reported (`None` when it reported none). Blocking.
    pub fn turn(
        &self,
        system: &str,
        messages: &[Message],
        tools: Tools<'_>,
    ) -> Result<(ModelTurn, Option<Usage>), String> {
        let request = self.request(&self.body(system, messages, tools))?;
        let response = self.send_blocking(request)?;
        let turn = parse_turn(self.provider.wire, &response)?;
        Ok((turn, usage_of(self.provider.wire, &response)))
    }
}

/// The request body of a turn of `provider`, without any credential.
pub fn turn_body(provider: &ApiProvider, system: &str, messages: &[Message], tools: Tools<'_>) -> Value {
    let (model, max) = (provider.model.as_str(), provider.max_tokens);
    match (provider.wire, tools) {
        (Wire::Anthropic, Tools::Loop(t)) => anthropic::request(model, system, messages, t, max),
        (Wire::Anthropic, Tools::Named(t)) => anthropic::request_with(model, system, messages, t, max),
        (Wire::OpenAi, Tools::Loop(t)) => openai::request(model, system, messages, t, max),
        (Wire::OpenAi, Tools::Named(t)) => openai::request_with(model, system, messages, t, max),
    }
}

/// The model's turn in a provider's answer, in the wire's format.
pub fn parse_turn(wire: Wire, response: &Value) -> Result<ModelTurn, String> {
    match wire {
        Wire::Anthropic => anthropic::parse(response),
        Wire::OpenAi => openai::parse(response),
    }
}

/// How a brokered session's turn reaches the credential broker (`crate::broker`): the turn's body without any
/// credential goes out, and the broker's answer comes back (`{"ok": true, "response", "usage"?}` or `{"ok": false,
/// "error"}`), waiting at most `wait`. [`LocalSession`] reaches a session's own broker socket; [`FxTurns`] is the
/// controller's side, `fx`'s control socket on the controller's host; a worker relays its sessions' turns through
/// the controller over its worker channel (`kordlet_worker::replay_session`). No relay ever holds a key.
pub trait TurnRelay: Send + Sync + std::fmt::Debug {
    fn turn(&self, body: &Value, wait: Duration) -> Result<Value, String>;

    /// Whether the relay could carry a turn now, checked without a model turn: how a brokered route is attested, since
    /// no key is lent before a step is claimed. A relay that cannot tell answers `Ok` (the default), and its first turn
    /// is its check.
    fn ready(&self, wait: Duration) -> Result<(), String> {
        let _ = wait;
        Ok(())
    }
}

/// A session's own broker socket (`crate::broker::serve_session`), on the broker's host.
#[derive(Debug, Clone)]
pub struct LocalSession {
    pub endpoint: kordlet_net::ipc::Endpoint,
    pub session: String,
}

impl TurnRelay for LocalSession {
    fn turn(&self, body: &Value, wait: Duration) -> Result<Value, String> {
        let request = serde_json::json!({"session": self.session, "body": body});
        kordlet_net::ipc::call_within(&self.endpoint, &request, wait)
            .map_err(|_| "the credential broker could not be reached".to_string())
    }
}

/// `fx`'s control socket on the controller's host: the turn of the session opened for `attempt`
/// (`kordlet_worker::fx::FxControl`, served to the controller process only).
#[derive(Debug, Clone)]
pub struct FxTurns {
    pub endpoint: kordlet_net::ipc::Endpoint,
    pub session: String,
    pub attempt: kordlet_types::link::AttemptRef,
}

impl TurnRelay for FxTurns {
    fn turn(&self, body: &Value, wait: Duration) -> Result<Value, String> {
        let request = serde_json::json!({"op": "turn", "session": self.session, "attempt": self.attempt,
            "body": body});
        kordlet_net::ipc::call_within(&self.endpoint, &request, wait)
            .map_err(|_| "the credential broker could not be reached".to_string())
    }
}

/// A session's model reached through the credential broker (`crate::broker`): each turn goes through `relay`, and
/// the broker attaches the key its lease holds, checks the model and the spend cap, sends the turn to the provider and
/// records what it used. The session holds no key, no key file and no address of the provider: its settings name the
/// model and the wire only.
#[derive(Debug, Clone)]
pub struct BrokeredModel {
    pub wire: Wire,
    pub model: String,
    pub max_tokens: u32,
    pub relay: std::sync::Arc<dyn TurnRelay>,
    /// The longest one turn may take, the provider's time included.
    pub timeout: Duration,
}

impl BrokeredModel {
    /// One turn through the broker: the model's turn and the usage the provider reported. A refusal of the broker
    /// (no lease, another model, the spend cap) or of the provider is the turn's error.
    pub fn turn(
        &self,
        system: &str,
        messages: &[Message],
        tools: Tools<'_>,
    ) -> Result<(ModelTurn, Option<Usage>), String> {
        self.turn_with_answer(system, messages, tools)
            .map(|(turn, usage, _)| (turn, usage))
    }

    /// [`BrokeredModel::turn`], with the broker's whole answer (the session's usage so far, when the relay says).
    pub fn turn_with_answer(
        &self,
        system: &str,
        messages: &[Message],
        tools: Tools<'_>,
    ) -> Result<(ModelTurn, Option<Usage>, Value), String> {
        let settings = ApiProvider {
            id: String::new(),
            wire: self.wire,
            url: String::new(),
            model: self.model.clone(),
            key_file: None,
            allow_http: None,
            timeout: self.timeout,
            max_tokens: self.max_tokens,
            cost_basis: CostBasis::Metered,
            account: None,
        };
        let body = turn_body(&settings, system, messages, tools);
        let answer = self.relay.turn(&body, self.timeout + Duration::from_secs(5))?;
        if answer.get("ok") != Some(&Value::Bool(true)) {
            let why = answer.get("error").and_then(Value::as_str).unwrap_or("refused");
            return Err(format!("the credential broker refused the turn: {why}"));
        }
        let response = answer.get("response").cloned().unwrap_or(Value::Null);
        let turn = parse_turn(self.wire, &response)?;
        let usage = usage_of(self.wire, &response);
        Ok((turn, usage, answer))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn section(text: &str) -> Value {
        let table: toml::Table = toml::from_str(text).unwrap();
        serde_json::to_value(table).unwrap()
    }

    fn providers(text: &str) -> Result<ApiProviders, String> {
        ApiProviders::from_section(Some(&section(text)))
    }

    const LOCAL: &str = "[local]\npreset = \"openai-compatible\"\nendpoint = \"http://127.0.0.1:8080\"\nmodel = \"small\"\n\
                         roles_allowed = [\"consolidator\"]\nloopback_unauthenticated = true\n";

    /// Marks a test entry on `127.0.0.1:1` as an unauthenticated loopback endpoint.
    fn opted_in(text: &str) -> String {
        text.replace(
            "endpoint = \"http://127.0.0.1:1\"\n",
            "endpoint = \"http://127.0.0.1:1\"\nloopback_unauthenticated = true\n",
        )
    }
    const HOSTED: &str = "[hosted]\npreset = \"anthropic-api\"\nendpoint = \"https://api.example.com\"\nmodel = \"m\"\n\
                          key_file = \"/keys/hosted.key\"\nroles_allowed = [\"consolidator\", \"improver\"]\n\
                          timeout_s = 30\nmax_tokens = 2048\n";

    // A section becomes registry providers with their roles and cost basis, so role selection sees them, and
    // transport settings with the wire's route appended; no section is the built-in registry alone.
    #[test]
    fn a_section_becomes_registry_providers_and_transport_settings() {
        let p = providers(&format!("{LOCAL}{HOSTED}")).unwrap();
        let local = p.registry.get("local").unwrap();
        assert_eq!(
            (local.driver.as_str(), local.cost_basis),
            ("api-loop", CostBasis::Local)
        );
        assert!(local.allows(Role::Consolidator) && !local.allows(Role::Improver));
        let hosted = p.registry.get("hosted").unwrap();
        assert_eq!(hosted.cost_basis, CostBasis::Metered);
        assert!(hosted.allows(Role::Improver));
        assert_eq!(p.get("local").unwrap().url, "http://127.0.0.1:8080/v1/chat/completions");
        let h = p.get("hosted").unwrap();
        assert_eq!(
            (h.wire, h.url.as_str(), h.timeout, h.max_tokens),
            (
                Wire::Anthropic,
                "https://api.example.com/v1/messages",
                Duration::from_secs(30),
                2048
            )
        );
        assert_eq!(h.key_file.as_deref(), Some(std::path::Path::new("/keys/hosted.key")));
        assert!(p.for_role("hosted", Role::Improver).is_ok());
        assert!(p.for_role("local", Role::Improver).is_err());
        assert!(
            p.for_role(&crate::registry::claude_code().id, Role::Consolidator)
                .is_err(),
            "only configured providers"
        );
        let none = ApiProviders::from_section(None).unwrap();
        assert!(none.providers.is_empty());
        assert!(none.registry.all().all(|s| s.driver != "api-loop"));
    }

    // Plain HTTP reaches loopback, or only the host the owner named with allow_http; an address with credentials,
    // a query or a fragment is refused; a provider off loopback needs a key file. Errors name the key, never a value.
    #[test]
    fn endpoints_and_keys_follow_the_rules() {
        let with = |endpoint: &str, extra: &str| {
            providers(&format!(
                "[p]\npreset = \"openai-compatible\"\nendpoint = \"{endpoint}\"\nmodel = \"m\"\n\
                 roles_allowed = [\"consolidator\"]\n{extra}"
            ))
        };
        let refused = with("http://models.example.net:8000", "key_file = \"/k\"\n").unwrap_err();
        assert!(refused.contains("model_providers.p.endpoint"), "{refused}");
        assert!(!refused.contains("example.net"), "no value in the message");
        let allowed = with(
            "http://models.example.net:8000",
            "key_file = \"/k\"\nallow_http = true\n",
        )
        .unwrap();
        let p = allowed.get("p").unwrap();
        assert_eq!(p.allow_http, Some(("models.example.net".to_string(), Some(8000))));
        assert!(allowed.registry.get("p").unwrap().allow_plain_http);
        for bad in [
            "https://user:secret@api.example.com",
            "https://api.example.com?x=1",
            "https://api.example.com#f",
            "ftp://api.example.com",
            "not a url",
        ] {
            assert!(with(bad, "key_file = \"/k\"\n").is_err(), "{bad}");
        }
        assert!(
            with("https://api.example.com", "")
                .unwrap_err()
                .contains("key_file is required")
        );
        // Loopback needs a key too, unless the owner opts in; the opt-in is for a literal loopback address only.
        assert!(
            with("http://[::1]:9000", "")
                .unwrap_err()
                .contains("loopback_unauthenticated")
        );
        for literal in ["http://[::1]:9000", "http://127.0.0.1:9000"] {
            let ok = with(literal, "loopback_unauthenticated = true\n").unwrap();
            assert_eq!(ok.get("p").unwrap().key_file, None);
            assert_eq!(ok.get("p").unwrap().allow_http, None, "{literal}");
        }
        assert!(with("http://127.0.0.1:9000", "key_file = \"/k\"\n").is_ok());
        assert!(
            with(
                "https://api.example.com",
                "key_file = \"/k\"\nloopback_unauthenticated = true\n"
            )
            .is_err()
        );
        // A name is not loopback: `localhost` resolves through the name service, so it is any other host.
        assert!(with("http://localhost:8080", "loopback_unauthenticated = true\n").is_err());
        assert!(
            with("http://localhost:8080", "key_file = \"/k\"\n").is_err(),
            "plain HTTP off loopback"
        );
        let named = with("http://localhost:8080", "key_file = \"/k\"\nallow_http = true\n").unwrap();
        assert_eq!(
            named.get("p").unwrap().allow_http,
            Some(("localhost".to_string(), Some(8080)))
        );
        // The default port is pinned too.
        let default_port = with("http://models.example.net", "key_file = \"/k\"\nallow_http = true\n").unwrap();
        assert_eq!(
            default_port.get("p").unwrap().allow_http,
            Some(("models.example.net".to_string(), Some(80)))
        );
        assert!(
            with("https://api.example.com", "key_file = \"keys/k\"\n")
                .unwrap_err()
                .contains("absolute")
        );
        let metered = with(
            "https://api.example.com",
            "key_file = \"/k\"\ncost_basis = \"metered\"\naccount = \"acct\"\n",
        )
        .unwrap();
        let p = metered.get("p").unwrap();
        assert_eq!((p.cost_basis, p.account.as_deref()), (CostBasis::Metered, Some("acct")));
    }

    // Every malformed entry is refused with the provider and key it concerns.
    #[test]
    fn config_parse_errors_name_the_place() {
        let cases = [
            (
                "[p]\npreset = \"openai-compatible\"\nendpoint = \"http://127.0.0.1:1\"\nmodel = \"m\"\nroles_allowed = [\"consolidator\"]\nmodle = 1\n",
                "model_providers.p.modle",
            ),
            (
                "[p]\npreset = \"nope\"\nendpoint = \"http://127.0.0.1:1\"\nmodel = \"m\"\nroles_allowed = [\"consolidator\"]\n",
                "preset",
            ),
            (
                "[p]\npreset = \"openai-compatible\"\nendpoint = \"http://127.0.0.1:1\"\nroles_allowed = [\"consolidator\"]\n",
                "model is required",
            ),
            (
                "[p]\npreset = \"openai-compatible\"\nmodel = \"m\"\nroles_allowed = [\"consolidator\"]\n",
                "endpoint is required",
            ),
            (
                "[p]\npreset = \"openai-compatible\"\nendpoint = \"http://127.0.0.1:1\"\nmodel = \"m\"\nroles_allowed = []\n",
                "roles_allowed",
            ),
            (
                "[p]\npreset = \"openai-compatible\"\nendpoint = \"http://127.0.0.1:1\"\nmodel = \"m\"\nroles_allowed = [\"wizard\"]\n",
                "roles_allowed",
            ),
            (
                "[p]\npreset = \"openai-compatible\"\nendpoint = \"http://127.0.0.1:1\"\nmodel = \"m\"\nroles_allowed = [\"consolidator\"]\ntimeout_s = 0\n",
                "timeout_s",
            ),
            (
                "[p]\npreset = \"openai-compatible\"\nendpoint = \"http://127.0.0.1:1\"\nmodel = \"m\"\nroles_allowed = [\"consolidator\"]\nmax_tokens = 100000\n",
                "max_tokens",
            ),
            (
                "[p]\npreset = \"openai-compatible\"\nendpoint = \"http://127.0.0.1:1\"\nmodel = \"m\"\nroles_allowed = [\"consolidator\"]\ncost_basis = \"subscription\"\n",
                "cost_basis",
            ),
            (
                "[p]\npreset = \"openai-compatible\"\nendpoint = \"http://127.0.0.1:1\"\nmodel = \"m\"\nroles_allowed = [\"consolidator\"]\nallow_http = \"yes\"\n",
                "allow_http",
            ),
            (
                "[\"Bad Id\"]\npreset = \"openai-compatible\"\nendpoint = \"http://127.0.0.1:1\"\nmodel = \"m\"\nroles_allowed = [\"consolidator\"]\n",
                "not valid",
            ),
        ];
        for (text, needle) in cases {
            let error = providers(&opted_in(text)).unwrap_err();
            assert!(error.contains(needle), "{needle}: {error}");
        }
        // A built-in id cannot be redefined.
        let builtin = crate::registry::claude_code().id;
        let twice = providers(&opted_in(&format!(
            "[{builtin}]\npreset = \"openai-compatible\"\nendpoint = \"http://127.0.0.1:1\"\nmodel = \"m\"\n\
             roles_allowed = [\"consolidator\"]\n"
        )))
        .unwrap_err();
        assert!(twice.contains("defined twice"), "{twice}");
        assert!(ApiProviders::from_section(Some(&json!("x"))).is_err());
        assert!(ApiProviders::from_section(Some(&json!({"p": 1}))).is_err());
    }

    fn model_for(text: &str) -> HttpModel {
        let p = providers(text).unwrap();
        let provider = p.providers.values().next().unwrap().clone();
        HttpModel::new(provider, kordlet_testkit::sut::test_grant(), None).unwrap()
    }

    // The credential goes in the wire's own header, marked sensitive; a key file others can read is refused and no
    // request is built.
    #[cfg(unix)]
    #[test]
    fn the_key_file_must_be_private_and_lands_in_the_wires_header() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        // The real path: a temporary directory may itself be reached through a symlink (`/var` on macOS).
        let dir = std::fs::canonicalize(tmp.path()).unwrap();
        let key = dir.join("provider.key");
        std::fs::write(&key, "sk-test-0123456789abcdefghij\n").unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
        let anthropic = model_for(&format!(
            "[a]\npreset = \"anthropic-api\"\nendpoint = \"https://api.example.com\"\nmodel = \"m\"\n\
             key_file = \"{}\"\nroles_allowed = [\"consolidator\"]\n",
            key.display()
        ));
        let request = anthropic.request(&json!({})).unwrap();
        let x_api_key = request.headers.get("x-api-key").unwrap();
        assert!(x_api_key.is_sensitive());
        assert_eq!(x_api_key.to_str().unwrap(), "sk-test-0123456789abcdefghij");
        assert_eq!(request.headers.get("anthropic-version").unwrap(), ANTHROPIC_VERSION);
        assert!(request.headers.get("authorization").is_none());
        let chat = model_for(&format!(
            "[o]\npreset = \"openrouter\"\nendpoint = \"https://api.example.com/api\"\nmodel = \"m\"\n\
             key_file = \"{}\"\nroles_allowed = [\"consolidator\"]\n",
            key.display()
        ));
        let request = chat.request(&json!({})).unwrap();
        assert!(request.headers.get("authorization").unwrap().is_sensitive());
        assert_eq!(request.url.as_str(), "https://api.example.com/api/v1/chat/completions");
        // A key file reached through a symlink, or through a symlinked folder, is refused before it is read.
        let linked = dir.join("linked.key");
        std::os::unix::fs::symlink(&key, &linked).unwrap();
        let folder = dir.join("folder-link");
        std::os::unix::fs::symlink(&dir, &folder).unwrap();
        for path in [linked.clone(), folder.join("provider.key")] {
            let through = model_for(&format!(
                "[o]\npreset = \"openrouter\"\nendpoint = \"https://api.example.com/api\"\nmodel = \"m\"\n\
                 key_file = \"{}\"\nroles_allowed = [\"consolidator\"]\n",
                path.display()
            ));
            let refused = through.request(&json!({})).unwrap_err();
            assert!(refused.contains("symlink"), "{}: {refused}", path.display());
        }
        assert!(
            key_file_placed(&key).is_ok(),
            "owned by this user, no symlink on the way"
        );
        assert!(key_file_placed(std::path::Path::new("keys/k")).is_err());
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
        let refused = chat.request(&json!({})).unwrap_err();
        assert!(refused.contains("key_file is refused"), "{refused}");
        assert!(!refused.contains("sk-test"));
    }

    // A key file another user owns is refused: `/etc/hosts` belongs to the administrator on every Unix test host.
    #[cfg(unix)]
    #[test]
    fn a_key_file_another_user_owns_is_refused() {
        if kordlet_proc::peer::current_uid() == 0 {
            return;
        }
        let real = std::fs::canonicalize("/etc/hosts").unwrap();
        let refused = key_file_placed(&real).unwrap_err();
        assert!(refused.contains("another user owns it"), "{refused}");
    }

    fn forge(dir: &std::path::Path, script: Value) -> kordlet_testkit::fake_endpoint::ForgeServer {
        kordlet_testkit::fake_endpoint::ForgeServer::start(dir, &json!({"script": script})).unwrap()
    }

    fn local(url: &str, preset: &str) -> HttpModel {
        model_for(&format!(
            "[p]\npreset = \"{preset}\"\nendpoint = \"{url}\"\nmodel = \"small\"\ncost_basis = \"local\"\n\
             roles_allowed = [\"consolidator\"]\ntimeout_s = 20\nloopback_unauthenticated = true\n"
        ))
    }

    // An answer larger than a turn may read and an answer that comes too late both end the turn with what failed.
    #[test]
    fn an_oversized_or_late_answer_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let big = "x".repeat(MAX_RESPONSE_BYTES + 1024);
        let server = forge(
            dir.path(),
            json!([{"match": "POST /v1/chat/completions", "responses": [{"status": 200, "body": big}]}]),
        );
        let messages = [Message::User("x".into())];
        let oversized = local(&server.url(), "openai-compatible")
            .turn("s", &messages, Tools::Loop(&[]))
            .unwrap_err();
        assert!(oversized.contains("larger than a turn may read"), "{oversized}");
        let slow = kordlet_testkit::fake_router::RouterServer::start(
            &dir.path().join("slow"),
            &[kordlet_testkit::fake_router::RouterScript {
                answer: "delay".into(),
                choice: 0,
                probability: None,
                model: None,
                status: None,
                delay_ms: Some(4_000),
            }],
        )
        .unwrap();
        let base = slow.url().trim_end_matches("/v1/route").to_string();
        let late = model_for(&format!(
            "[p]\npreset = \"openai-compatible\"\nendpoint = \"{base}\"\nmodel = \"small\"\n\
             roles_allowed = [\"consolidator\"]\ntimeout_s = 1\nloopback_unauthenticated = true\n"
        ))
        .turn("s", &messages, Tools::Loop(&[]))
        .unwrap_err();
        assert!(late.contains("did not answer in time"), "{late}");
    }

    // Both wire formats over a loopback server: the request carries the model, the system prompt and the tools, and
    // the turn and the provider's usage come back.
    #[test]
    fn both_wire_formats_round_trip_over_loopback() {
        let dir = tempfile::tempdir().unwrap();
        let server = forge(
            dir.path(),
            json!([
                {"match": "POST /v1/messages", "responses": [{"status": 200, "body": {
                    "content": [{"type": "tool_use", "id": "t1", "name": "finish", "input": {"summary": "{}"}}],
                    "stop_reason": "tool_use", "usage": {"input_tokens": 11, "output_tokens": 3}}}]},
                {"match": "POST /v1/chat/completions", "responses": [{"status": 200, "body": {
                    "choices": [{"finish_reason": "tool_calls", "message": {"content": null, "tool_calls": [
                        {"id": "c1", "type": "function", "function": {"name": "finish", "arguments": "{\"summary\": \"ok\"}"}}]}}],
                    "usage": {"prompt_tokens": 20, "completion_tokens": 5, "cost": 0.002}}}]},
            ]),
        );
        let messages = [Message::User("consolidate this".into())];
        let (turn, usage) = local(&server.url(), "anthropic-api")
            .turn("sys", &messages, Tools::Loop(&[]))
            .unwrap();
        assert_eq!(turn.tool_calls[0].name, "finish");
        let usage = usage.unwrap();
        assert_eq!((usage.input_tokens, usage.output_tokens, usage.cost_usd), (11, 3, None));
        let improver_tools = [("propose", json!({"type": "object"}))];
        let (turn, usage) = local(&server.url(), "openai-compatible")
            .turn("sys", &messages, Tools::Named(&improver_tools))
            .unwrap();
        assert_eq!(turn.tool_calls[0].input["summary"], "ok");
        let usage = usage.unwrap();
        assert_eq!(
            (usage.input_tokens, usage.output_tokens, usage.cost_usd),
            (20, 5, Some(0.002))
        );
        assert_eq!(
            usage_of(Wire::OpenAi, &json!({"choices": []})),
            None,
            "no usage reported"
        );
        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].body["model"], "small");
        assert_eq!(requests[0].body["system"], "sys");
        assert_eq!(requests[1].body["messages"][0]["content"], "sys");
        let names: Vec<&str> = requests[1].body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["propose"], "named tools are sent exactly as given");
    }

    // A redirect is never followed, an error status and a body that is not JSON are refused, and the error says
    // what failed without the body.
    #[test]
    fn redirects_errors_and_bad_bodies_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let server = forge(
            dir.path(),
            json!([{"match": "POST /v1/chat/completions", "responses": [
                {"status": 302, "body": {"secret": "do-not-echo"}},
                {"status": 500, "body": {"secret": "do-not-echo"}},
                {"status": 200, "body": "not json"},
            ]}]),
        );
        let model = local(&server.url(), "openai-compatible");
        let messages = [Message::User("x".into())];
        let redirect = model.turn("s", &messages, Tools::Loop(&[])).unwrap_err();
        assert!(redirect.contains("redirect"), "{redirect}");
        let status = model.turn("s", &messages, Tools::Loop(&[])).unwrap_err();
        assert_eq!(status, "the provider answered 500");
        let body = model.turn("s", &messages, Tools::Loop(&[])).unwrap_err();
        assert!(body.contains("not JSON"), "{body}");
        for e in [redirect, status, body] {
            assert!(!e.contains("do-not-echo"));
        }
    }
}
