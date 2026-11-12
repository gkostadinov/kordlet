//! The private conversation archive, as the controller reads it: a fixed loopback reader with a file-based credential,
//! its listing pages, and the digest-bound grants that decide which worker may read which project's history
//! (`swarmhub/private_history.py`).
//!
//! Message text never belongs in the controller's data. The controller lists metadata only (titles, counts, times and
//! the machine and project directory a conversation belongs to); the worker that answers a question resolves the text
//! itself, inside its own leased job. So this module has the listing half of v1's `ArchiveReader`
//! (`private_history.py:136-190`) and none of the message half (`read_context`) or of the worker's path discovery
//! (`HistoryPaths`), which belong to the worker.
//!
//! * [`ArchiveReader`] reads `GET /v1/sessions` from the loopback address v1 allows and nothing else: no other host or
//!   port, no redirect, no proxy (`kordlet_net::NetPolicy` has no proxy unless one is named), a bearer credential read
//!   from the file the owner named, a 512 KiB bound on the answer, and metadata strings passed through the redaction
//!   with the credential in its list. A row that does not validate is left out and does not stop its neighbours.
//! * [`validate_ref`], [`context_ref_digest`] and [`grant_allows`] are the reference a follow-up question carries to the
//!   worker, its digest, and the grant check: a binding names a project, a machine and one directory, optionally with
//!   its subtree.
//! * [`kordlet_workspace`] says whether a directory is Kordlet's own (worker state, job worktrees, managed sources).
//!
//! A listing never carries an error from the reader: [`HistoryError`] has fixed texts, so an answer's body, a header or
//! the credential can never reach a log or a status.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use kordlet_domain::projects::support::{WinPath, parse_iso, posix_normpath};
use kordlet_domain::session_history::is_node;
use kordlet_net::{Client, LiveGrant, NetError, NetPolicy, Request};
use kordlet_secrets::redact::worker_layer;
use kordlet_secrets::{Secret, file};
use kordlet_types::BoxFut;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// The one address the reader may use (`private_history.py:129`).
pub const ARCHIVE_URL: &str = "http://127.0.0.1:8785";
/// The most bytes of one answer (`MAX_RESPONSE`).
pub const MAX_RESPONSE: usize = 512 * 1024;
/// The providers whose conversations are catalogued (`PROVIDERS`).
pub const PROVIDERS: [&str; 2] = ["codex", "claude"];
/// The fields of a reference to one archived conversation (`REF_FIELDS`).
pub const REF_FIELDS: [&str; 6] = [
    "session_key",
    "machine",
    "provider",
    "source_session_id",
    "project_path",
    "updated_at",
];
/// The most rows a page lists (`list_page`).
pub const MAX_PAGE: usize = 100;
/// The longest cursor the archive may hand back (`list_page`).
pub const MAX_CURSOR: usize = 2048;
/// The most bindings a grant check reads (`grant_allows`).
pub const MAX_BINDINGS: usize = 1000;
/// The longest the reader waits for an answer, whatever the configuration says (`ArchiveReader.__init__`).
pub const MAX_TIMEOUT_S: f64 = 20.0;
/// The shortest it waits.
pub const MIN_TIMEOUT_S: f64 = 1.0;
/// The wait when the configuration names none.
pub const DEFAULT_TIMEOUT_S: f64 = 15.0;

/// Why the archive could not be read or a reference is not usable. The texts are fixed; none carries an answer, a
/// header, a path or the credential.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct HistoryError {
    pub message: &'static str,
    /// `invalid_context`, or `reader_unavailable` for a failure of the reader itself.
    pub reason: &'static str,
    /// Whether trying again later may succeed.
    pub transient: bool,
}

impl HistoryError {
    /// A refusal for a malformed or unsupported input (v1's default reason).
    pub const fn invalid(message: &'static str) -> HistoryError {
        HistoryError {
            message,
            reason: "invalid_context",
            transient: false,
        }
    }

    /// The reader is down or answered badly.
    pub const fn unavailable() -> HistoryError {
        HistoryError {
            message: "Private history reader is unavailable",
            reason: "reader_unavailable",
            transient: true,
        }
    }
}

// --------------------------------------------------------------------------------------------------- references

fn is_windows(path: &str) -> bool {
    let b = path.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/')
}

/// `ntpath.normpath` for a path with a drive and a root: separators become `\`, empty and `.` parts disappear and `..`
/// removes the part before it (at the root it does nothing).
fn nt_normpath(path: &str) -> String {
    let parsed = WinPath::parse(path);
    let mut kept: Vec<&str> = Vec::new();
    for part in &parsed.parts {
        if part == ".." {
            if kept.last().is_some_and(|last| *last != "..") {
                kept.pop();
            } else if parsed.root.is_empty() {
                kept.push("..");
            }
        } else {
            kept.push(part);
        }
    }
    let text = format!("{}{}{}", parsed.drive, parsed.root, kept.join("\\"));
    if text.is_empty() { ".".to_string() } else { text }
}

/// `private_history.project_path`: the comparable form of a project directory on a named machine. A Windows path
/// (`C:\...`) compares without case and with backslashes; any other must be absolute and compares as written.
pub fn project_path(machine: &str, value: &Value) -> Result<String, HistoryError> {
    let bad = || HistoryError::invalid("Private history project path is invalid");
    let text = value
        .as_str()
        .filter(|t| is_node(machine) && (1..=4096).contains(&t.chars().count()) && !t.chars().any(|c| (c as u32) < 32))
        .ok_or_else(bad)?;
    if is_windows(text) {
        let parsed = WinPath::parse(text);
        if !parsed.is_absolute() || parsed.drive.is_empty() {
            return Err(HistoryError::invalid("Private history project path is not absolute"));
        }
        return Ok(nt_normpath(text).to_lowercase());
    }
    if !text.starts_with('/') {
        return Err(HistoryError::invalid("Private history project path is not absolute"));
    }
    Ok(posix_normpath(text))
}

fn history_time(value: Option<&Value>) -> Result<(), HistoryError> {
    value
        .and_then(Value::as_str)
        .filter(|t| (1..=80).contains(&t.chars().count()))
        .and_then(parse_iso)
        .map(|_| ())
        .ok_or(HistoryError::invalid("Private history timestamp is invalid"))
}

fn session_key_shape(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `private_history.validate_ref`: exactly the six fields of [`REF_FIELDS`], each well formed. Answers the reference
/// as a map.
pub fn validate_ref(reference: &Value) -> Result<Map<String, Value>, HistoryError> {
    let Some(map) = reference
        .as_object()
        .filter(|m| m.len() == REF_FIELDS.len() && REF_FIELDS.iter().all(|k| m.contains_key(*k)))
    else {
        return Err(HistoryError::invalid("Private history reference has invalid fields"));
    };
    if !map["session_key"].as_str().is_some_and(session_key_shape) {
        return Err(HistoryError::invalid("Private history session reference is invalid"));
    }
    let (Some(machine), Some(provider)) = (map["machine"].as_str(), map["provider"].as_str()) else {
        return Err(HistoryError::invalid("Private history source is unsupported"));
    };
    if !is_node(machine) || !PROVIDERS.contains(&provider) {
        return Err(HistoryError::invalid("Private history source is unsupported"));
    }
    let source_ok = map["source_session_id"]
        .as_str()
        .is_some_and(|s| (1..=512).contains(&s.chars().count()) && !s.chars().any(|c| (c as u32) < 32));
    if !source_ok {
        return Err(HistoryError::invalid("Private history source session is invalid"));
    }
    project_path(machine, &map["project_path"])?;
    history_time(map.get("updated_at"))?;
    Ok(map.clone())
}

/// Python's `json.dumps(text, ensure_ascii=True)` for one string: everything outside printable ASCII is escaped
/// (`\u` and a surrogate pair above the basic plane), as is `"` and `\`.
fn ascii_json_string(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            _ => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
    }
    out.push('"');
}

/// `private_history.context_ref_digest`: the sha256 of the reference as sorted, compact, ASCII-only JSON. Two writers
/// of one reference agree on it, and any change to any field changes it. A job carries it next to the reference, so a
/// worker can tell that the reference it was handed is the one the controller bound.
pub fn context_ref_digest(reference: &Value) -> Result<String, HistoryError> {
    let map = validate_ref(reference)?;
    let mut keys: Vec<&String> = map.keys().collect();
    keys.sort();
    let mut text = String::from("{");
    for (i, key) in keys.into_iter().enumerate() {
        if i > 0 {
            text.push(',');
        }
        ascii_json_string(&mut text, key);
        text.push(':');
        ascii_json_string(&mut text, map[key].as_str().unwrap_or_default());
    }
    text.push('}');
    Ok(hex::encode(Sha256::digest(text.as_bytes())))
}

/// `private_history.grant_allows`: whether one of the owner's bindings lets a worker read the conversation `reference`
/// of `project`. A binding must name that project and the reference's machine, and either that very directory or, when
/// it says `subtree: true`, a directory below it (never a sibling that merely starts with the same letters). A
/// binding that is not an object, names a malformed path or has a `subtree` that is not a boolean grants nothing.
/// An invalid reference is an error, not a refusal.
pub fn grant_allows(bindings: &Value, project: &str, reference: &Value) -> Result<bool, HistoryError> {
    let reference = validate_ref(reference)?;
    let Some(bindings) = bindings.as_array().filter(|b| b.len() <= MAX_BINDINGS) else {
        return Ok(false);
    };
    let machine = reference["machine"].as_str().unwrap_or_default();
    let candidate = project_path(machine, &reference["project_path"])?;
    for binding in bindings {
        let Some(binding) = binding.as_object() else {
            continue;
        };
        if binding.get("project").and_then(Value::as_str) != Some(project)
            || binding.get("machine").and_then(Value::as_str) != Some(machine)
        {
            continue;
        }
        let subtree = match binding.get("subtree") {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => continue,
        };
        let Ok(root) = project_path(machine, binding.get("path").unwrap_or(&Value::Null)) else {
            continue;
        };
        let separator = if is_windows(&root) { '\\' } else { '/' };
        let below = format!("{}{separator}", root.trim_end_matches(separator));
        if candidate == root || (subtree && candidate.starts_with(&below)) {
            return Ok(true);
        }
    }
    Ok(false)
}

// -------------------------------------------------------------------------------------------- Kordlet's own paths

/// `Path.expanduser()`: a leading `~` is the home directory when one is known.
pub fn expand_user(text: &str) -> PathBuf {
    let home = || std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    if text == "~" {
        return home().map_or_else(|| PathBuf::from(text), PathBuf::from);
    }
    match (text.strip_prefix("~/").or_else(|| text.strip_prefix("~\\")), home()) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(text),
    }
}

/// `Path.resolve()` without the requirement that the path exists: the real path of the longest existing ancestor,
/// with the rest appended and `.` and `..` removed.
fn resolve(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map_or_else(|_| path.to_path_buf(), |cwd| cwd.join(path))
    };
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut base = absolute.as_path();
    loop {
        if let Ok(real) = std::fs::canonicalize(base) {
            let mut out = real;
            for part in tail.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (base.file_name(), base.parent()) {
            (Some(name), Some(parent)) => {
                tail.push(name.to_os_string());
                base = parent;
            }
            _ => return absolute,
        }
    }
}

/// `private_history.kordlet_workspace`: job worktrees, managed sources and worker state are Kordlet's, never the
/// owner's history folders. A path is Kordlet's when it names one of those places, or is one of `roots` or below one
/// (the caller names the state and worktree directories it knows).
pub fn kordlet_workspace(path: &str, roots: &[PathBuf]) -> bool {
    if kordlet_domain::projects::kordlet_workspace(path) {
        return true;
    }
    if roots.is_empty() {
        return false;
    }
    let resolved = resolve(&expand_user(path));
    roots.iter().any(|root| resolved.starts_with(root))
}

// ------------------------------------------------------------------------------------------------------ reader

/// The settings of the reader, from the `session_history` section of the configuration (`ArchiveReader.__init__`).
#[derive(Debug, Clone, PartialEq)]
pub struct ArchiveSettings {
    /// The file that holds the reader's credential (absolute).
    pub token_file: PathBuf,
    /// How long one request may take, in 1 to 20 seconds.
    pub timeout: Duration,
}

impl ArchiveSettings {
    /// Validates the section. The reader must be enabled, must use the fixed loopback address if it names one, and
    /// needs an absolute credential file. A timeout that is not a finite number is refused, and one out of range is
    /// brought into it.
    pub fn from_section(section: &Value) -> Result<ArchiveSettings, HistoryError> {
        if section.get("enabled") != Some(&Value::Bool(true)) {
            return Err(HistoryError::invalid("Private history is not enabled"));
        }
        if section.get("url").is_some_and(|u| u.as_str() != Some(ARCHIVE_URL)) {
            return Err(HistoryError::invalid(
                "Private history must use the existing loopback reader",
            ));
        }
        let token_file = section
            .get("token_file")
            .and_then(Value::as_str)
            .map(expand_user)
            .filter(|p| p.is_absolute())
            .ok_or(HistoryError::invalid(
                "Private history requires an explicit local reader credential file",
            ))?;
        let timeout = match section.get("timeout_s") {
            None => DEFAULT_TIMEOUT_S,
            Some(Value::Number(n)) => n
                .as_f64()
                .filter(|f| f.is_finite())
                .ok_or(HistoryError::invalid("Private history timeout is invalid"))?,
            Some(_) => return Err(HistoryError::invalid("Private history timeout is invalid")),
        };
        Ok(ArchiveSettings {
            token_file,
            timeout: Duration::from_secs_f64(timeout.clamp(MIN_TIMEOUT_S, MAX_TIMEOUT_S)),
        })
    }
}

/// One request for a page of the listing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListQuery {
    pub cursor: Option<String>,
    /// Only this machine's conversations.
    pub node: Option<String>,
    /// Only this provider's.
    pub provider: Option<String>,
    /// Rows per page, 1 to 100.
    pub limit: usize,
}

/// One page of the listing: validated metadata rows, never message text.
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    pub items: Vec<Value>,
    pub next_cursor: Option<String>,
    pub has_more: bool,
    pub total: Value,
    pub limit: usize,
}

/// Where a page comes from: the loopback reader in production, a scripted source in a test.
pub trait ArchiveSource: Send + Sync {
    fn list_page<'a>(&'a self, g: &'a LiveGrant, query: ListQuery) -> BoxFut<'a, Result<Page, HistoryError>>;
}

fn valid_cursor(cursor: &str) -> bool {
    (1..=MAX_CURSOR).contains(&cursor.chars().count()) && cursor.is_ascii()
}

impl ListQuery {
    /// The checks `list_page` makes before it asks.
    pub fn validate(&self) -> Result<(), HistoryError> {
        if !(1..=MAX_PAGE).contains(&self.limit) {
            return Err(HistoryError::invalid("Private history page limit must be 1–100"));
        }
        if self.node.as_deref().is_some_and(|n| !is_node(n)) {
            return Err(HistoryError::invalid("Unknown private history machine"));
        }
        if self.provider.as_deref().is_some_and(|p| !PROVIDERS.contains(&p)) {
            return Err(HistoryError::invalid("Unsupported private history provider"));
        }
        if self.cursor.as_deref().is_some_and(|c| !valid_cursor(c)) {
            return Err(HistoryError::invalid("Invalid private history cursor"));
        }
        Ok(())
    }
}

/// What the reader hands back for one row: the identity and the counts, with every string it carries passed through
/// `protect` and cut (`ArchiveReader._metadata`). `None` for a row that is not usable.
pub fn row_metadata(item: &Value, protect: &dyn Fn(&str) -> String) -> Option<Value> {
    let map = item.as_object()?;
    let mut reference = Map::new();
    for key in REF_FIELDS {
        let value = if key == "project_path" { "project" } else { key };
        reference.insert(key.to_string(), map.get(value).cloned().unwrap_or(Value::Null));
    }
    validate_ref(&Value::Object(reference)).ok()?;
    let count = match map.get("message_count") {
        Some(Value::Number(n)) => n.as_i64().filter(|c| (0..=10_000_000).contains(c))?,
        _ => return None,
    };
    let mut out = Map::new();
    for key in [
        "session_key",
        "machine",
        "provider",
        "source_session_id",
        "project",
        "updated_at",
    ] {
        out.insert(key.to_string(), map.get(key)?.clone());
    }
    out.insert("message_count".to_string(), Value::from(count));
    for key in [
        "title",
        "first_message_at",
        "last_message_at",
        "source_kind",
        "last_observed_turn_state",
        "turn_state_at",
        "scope",
        "redaction_policy",
    ] {
        match map.get(key) {
            Some(Value::String(s)) => {
                let limit = if key == "title" { 160 } else { 100 };
                let cut: String = protect(s).chars().take(limit).collect();
                out.insert(key.to_string(), Value::String(cut));
            }
            Some(Value::Null) => {
                out.insert(key.to_string(), Value::Null);
            }
            _ => {}
        }
    }
    Some(Value::Object(out))
}

/// Interprets one answer of the reader as a page (`ArchiveReader.list_page`, after the call): the rows that validate,
/// the cursor and the counts. An answer that is not an object, lists more rows than were asked for, or whose rows
/// leave the scope that was asked is refused.
pub fn parse_page(response: &Value, query: &ListQuery, protect: &dyn Fn(&str) -> String) -> Result<Page, HistoryError> {
    let invalid = |m: &'static str| HistoryError::invalid(m);
    let response = response
        .as_object()
        .ok_or(invalid("Private history reader returned an invalid response"))?;
    let rows = response
        .get("items")
        .and_then(Value::as_array)
        .filter(|rows| rows.len() <= query.limit)
        .ok_or(invalid("Private history metadata page is invalid"))?;
    let mut items = Vec::new();
    for row in rows {
        if row.get("provider").and_then(Value::as_str) == Some("gemini") {
            continue;
        }
        let Some(metadata) = row_metadata(row, protect) else {
            continue;
        };
        let machine = metadata["machine"].as_str();
        let provider = metadata["provider"].as_str();
        if query.node.as_deref().is_some_and(|n| Some(n) != machine)
            || query.provider.as_deref().is_some_and(|p| Some(p) != provider)
        {
            return Err(invalid("Private history metadata scope differs from request"));
        }
        items.push(metadata);
    }
    let next_cursor = match response.get("next_cursor") {
        None | Some(Value::Null) => None,
        Some(Value::String(c)) if valid_cursor(c) => Some(c.clone()),
        Some(_) => return Err(invalid("Private history cursor is invalid")),
    };
    let has_more = response
        .get("has_more")
        .is_some_and(kordlet_domain::entities::run::truthy);
    Ok(Page {
        items,
        next_cursor,
        has_more,
        total: response.get("total").cloned().unwrap_or(Value::Null),
        limit: query.limit,
    })
}

/// The loopback reader.
pub struct ArchiveReader {
    client: Client,
    token: Secret,
    timeout: Duration,
    base: String,
}

impl std::fmt::Debug for ArchiveReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArchiveReader").finish_non_exhaustive()
    }
}

impl ArchiveReader {
    /// Reads the credential file and builds the client. Neither opens a connection.
    pub fn connect(g: &LiveGrant, settings: &ArchiveSettings) -> Result<ArchiveReader, HistoryError> {
        let token = file::read_file(g, &settings.token_file)
            .map_err(|_| HistoryError::invalid("Private history reader credential is unavailable"))?;
        let client = Client::try_new(NetPolicy::new()).map_err(|_| HistoryError::unavailable())?;
        Ok(ArchiveReader {
            client,
            token,
            timeout: settings.timeout,
            base: ARCHIVE_URL.to_string(),
        })
    }

    /// The reader pointed at another loopback address, for a test whose fixture cannot own port 8785. Production code
    /// never calls it: the configuration cannot name another address ([`ArchiveSettings::from_section`]).
    #[doc(hidden)]
    pub fn with_base_for_tests(mut self, base: &str) -> ArchiveReader {
        self.base = base.trim_end_matches('/').to_string();
        self
    }

    /// The text with the credential and every secret-shaped string removed (`ArchiveReader.protect`).
    pub fn protect(&self, text: &str) -> String {
        let secret = self.token.expose_str().unwrap_or_default();
        worker_layer(text, &[secret]).into_owned()
    }

    fn request(&self, query: &ListQuery) -> Result<Request, NetError> {
        let mut request = Request::get(&format!("{}/v1/sessions", self.base))?;
        {
            let mut pairs = request.url.query_pairs_mut();
            pairs.append_pair("limit", &query.limit.to_string());
            if let Some(node) = &query.node {
                pairs.append_pair("node", node);
            }
            if let Some(provider) = &query.provider {
                pairs.append_pair("provider", provider);
            }
            if let Some(cursor) = &query.cursor {
                pairs.append_pair("cursor", cursor);
            }
        }
        request
            .bearer(self.token.expose_str().unwrap_or_default())?
            .header("Accept", "application/json")
            .map(|r| {
                r.timeout(self.timeout)
                    .max_body(MAX_RESPONSE)
                    .expect("application/json")
            })
    }

    async fn get(&self, g: &LiveGrant, query: &ListQuery) -> Result<Value, HistoryError> {
        let request = self.request(query).map_err(|_| HistoryError::unavailable())?;
        let response = match self.client.send(g, request).await {
            Ok(response) => response,
            Err(NetError::BodyTooLarge { .. }) => {
                return Err(HistoryError::invalid("Private history response exceeds its limit"));
            }
            Err(NetError::ContentType { .. }) => {
                return Err(HistoryError::invalid(
                    "Private history reader returned an invalid response",
                ));
            }
            Err(_) => return Err(HistoryError::unavailable()),
        };
        if response.status.as_u16() != 200 {
            return Err(if response.status.is_success() {
                HistoryError::invalid("Private history reader returned an invalid response")
            } else {
                HistoryError::unavailable()
            });
        }
        let value: Value = response.json().map_err(|_| HistoryError::unavailable())?;
        if !value.is_object() {
            return Err(HistoryError::invalid(
                "Private history reader returned an invalid response",
            ));
        }
        Ok(value)
    }
}

impl ArchiveSource for ArchiveReader {
    fn list_page<'a>(&'a self, g: &'a LiveGrant, query: ListQuery) -> BoxFut<'a, Result<Page, HistoryError>> {
        Box::pin(async move {
            query.validate()?;
            let response = self.get(g, &query).await?;
            parse_page(&response, &query, &|text| self.protect(text))
        })
    }
}

/// Builds a reader on demand from the `session_history` section; a poller that cannot reach its credential file yet
/// asks again on its next pass.
pub type Connector = Arc<dyn Fn(&LiveGrant, &Value) -> Result<Arc<dyn ArchiveSource>, HistoryError> + Send + Sync>;

/// The connector of the real reader.
pub fn default_connector() -> Connector {
    Arc::new(|g, section| {
        let settings = ArchiveSettings::from_section(section)?;
        let reader = ArchiveReader::connect(g, &settings)?;
        Ok(Arc::new(reader) as Arc<dyn ArchiveSource>)
    })
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: starts this module's service, or returns `None` when it has nothing to run. The archive is
/// read by the session-history poller (`session_history.rs`); this module is the library it uses.
pub fn service(deps: &crate::ServiceDeps) -> Option<crate::ServiceHandle> {
    let _ = deps;
    None
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const KEY: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn reference() -> Value {
        json!({"session_key": KEY, "machine": "host-a", "provider": "codex",
            "source_session_id": "source-session-id", "project_path": "/approved/demo",
            "updated_at": "2026-10-24T10:00:00+00:00"})
    }

    fn meta() -> Value {
        json!({"session_key": KEY, "machine": "host-a", "provider": "codex", "source_session_id": "source-session-id",
            "project": "/approved/demo", "updated_at": "2026-10-24T10:00:00Z", "message_count": 25,
            "title": "Approved session"})
    }

    fn keep(text: &str) -> String {
        text.to_string()
    }

    fn query(limit: usize) -> ListQuery {
        ListQuery {
            limit,
            ..ListQuery::default()
        }
    }

    #[test]
    fn a_reference_has_exactly_the_six_fields_each_well_formed() {
        assert!(validate_ref(&reference()).is_ok());
        for (key, bad) in [
            ("session_key", json!("b".repeat(63))),
            ("session_key", json!("A".repeat(64))),
            ("machine", json!("Host A")),
            ("provider", json!("gemini")),
            ("source_session_id", json!("")),
            ("source_session_id", json!("line\nbreak")),
            ("project_path", json!("relative/path")),
            ("project_path", json!(5)),
            ("updated_at", json!("2026-10-24T10:00:00")),
            ("updated_at", json!("yesterday")),
        ] {
            let mut r = reference();
            r[key] = bad.clone();
            assert!(validate_ref(&r).is_err(), "{key} = {bad}");
        }
        let mut extra = reference();
        extra["note"] = json!("x");
        assert!(validate_ref(&extra).is_err());
        let mut missing = reference();
        missing.as_object_mut().unwrap().remove("provider");
        assert!(validate_ref(&missing).is_err());
        assert!(validate_ref(&json!("a string")).is_err());
    }

    #[test]
    fn the_digest_is_canonical_and_every_field_changes_it() {
        let digest = context_ref_digest(&reference()).unwrap();
        assert_eq!(digest.len(), 64);
        let reversed: Map<String, Value> = reference()
            .as_object()
            .unwrap()
            .iter()
            .rev()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        assert_eq!(digest, context_ref_digest(&Value::Object(reversed)).unwrap());
        for (key, other) in [
            ("project_path", json!("/approved/other")),
            ("machine", json!("host-b")),
            ("provider", json!("claude")),
            ("source_session_id", json!("another-session")),
            ("updated_at", json!("2026-10-25T10:00:00+00:00")),
            ("session_key", json!("c".repeat(64))),
        ] {
            let mut r = reference();
            r[key] = other;
            assert_ne!(digest, context_ref_digest(&r).unwrap(), "{key}");
        }
    }

    #[test]
    fn the_digest_is_the_sha256_of_python_ascii_json() {
        // Computed with `hashlib.sha256(json.dumps(ref, sort_keys=True, separators=(",", ":"),
        // ensure_ascii=True).encode()).hexdigest()` for this reference (the title of the project has a non-ASCII
        // character that Python writes as an escape).
        let mut r = reference();
        r["project_path"] = json!("/approved/caf\u{e9}-\u{1f600}");
        let mut text = String::from("{");
        text.push_str(&format!(
            "\"machine\":\"host-a\",\"project_path\":\"/approved/caf\\u00e9-\\ud83d\\ude00\",\"provider\":\"codex\",\
             \"session_key\":\"{KEY}\",\"source_session_id\":\"source-session-id\",\
             \"updated_at\":\"2026-10-24T10:00:00+00:00\"}}"
        ));
        assert_eq!(
            context_ref_digest(&r).unwrap(),
            hex::encode(Sha256::digest(text.as_bytes()))
        );
    }

    #[test]
    fn grants_need_the_project_the_machine_and_the_exact_path_or_an_explicit_subtree() {
        let binding = json!({"project": "repo-one", "machine": "host-a", "path": "/approved/demo"});
        let allows = |bindings: Value, project: &str, r: &Value| grant_allows(&bindings, project, r).unwrap();
        let r = reference();
        assert!(allows(json!([binding]), "repo-one", &r));
        assert!(!allows(json!([binding]), "repo-other", &r));
        let mut other_machine = binding.clone();
        other_machine["machine"] = json!("host-b");
        assert!(!allows(json!([other_machine]), "repo-one", &r));
        let mut child = r.clone();
        child["project_path"] = json!("/approved/demo/.worktrees/one");
        assert!(
            !allows(json!([binding]), "repo-one", &child),
            "a child needs the subtree flag"
        );
        let mut subtree = binding.clone();
        subtree["subtree"] = json!(true);
        assert!(allows(json!([subtree]), "repo-one", &child));
        let mut sibling = r.clone();
        sibling["project_path"] = json!("/approved/demo-other");
        assert!(
            !allows(json!([subtree]), "repo-one", &sibling),
            "a sibling is not below the directory"
        );
        let mut loose = binding.clone();
        loose["subtree"] = json!("true");
        assert!(
            !allows(json!([loose]), "repo-one", &child),
            "a subtree flag must be a boolean"
        );
        assert!(!allows(json!(["text", 7, null]), "repo-one", &r));
        assert!(!allows(json!({"not": "a list"}), "repo-one", &r));
        assert!(!allows(
            Value::Array(vec![binding.clone(); MAX_BINDINGS + 1]),
            "repo-one",
            &r
        ));
        assert!(grant_allows(&json!([binding]), "repo-one", &json!({})).is_err());
    }

    #[test]
    fn windows_paths_compare_by_drive_without_case_and_with_either_separator() {
        let windows = json!({"session_key": KEY, "machine": "host-w", "provider": "codex",
            "source_session_id": "s", "project_path": "C:\\CODE\\Demo\\child", "updated_at": "2026-10-24T10:00:00Z"});
        let binding = |path: &str| json!({"project": "p", "machine": "host-w", "path": path, "subtree": true});
        assert!(grant_allows(&json!([binding("c:/code/demo")]), "p", &windows).unwrap());
        assert!(!grant_allows(&json!([binding("c:/code/demo-other")]), "p", &windows).unwrap());
        assert!(!grant_allows(&json!([binding("d:/code/demo")]), "p", &windows).unwrap());
        assert_eq!(
            project_path("host-w", &json!("D:\\Work\\Demo\\..\\Demo\\app")).unwrap(),
            "d:\\work\\demo\\app"
        );
        assert!(project_path("host-w", &json!("D:relative")).is_err());
        assert!(project_path("Host W", &json!("/abs")).is_err());
        assert!(project_path("host-w", &json!("/a\u{1}b")).is_err());
        assert_eq!(project_path("host-a", &json!("/a//b/./c/..")).unwrap(), "/a/b");
    }

    #[test]
    fn kordlet_s_own_directories_are_never_history_folders() {
        for own in [
            "/home/user/.config/kordlet/v2/x",
            "C:\\Users\\user\\KordletWorktrees\\job",
            "/srv/worker-state/job",
            "/srv/Managed-Sources/demo",
        ] {
            assert!(kordlet_workspace(own, &[]), "{own}");
        }
        assert!(!kordlet_workspace("/home/user/code/demo", &[]));
        let root = std::env::temp_dir().join("kordlet-p1-20-roots");
        std::fs::create_dir_all(&root).unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let inside = root.join("jobs").join("one");
        assert!(kordlet_workspace(
            &inside.to_string_lossy(),
            std::slice::from_ref(&root)
        ));
        assert!(kordlet_workspace(&root.to_string_lossy(), std::slice::from_ref(&root)));
        let outside = std::env::temp_dir().join("kordlet-p1-20-roots-other");
        assert!(!kordlet_workspace(
            &outside.to_string_lossy(),
            std::slice::from_ref(&root)
        ));
    }

    #[test]
    fn settings_need_an_enabled_section_the_fixed_address_and_an_absolute_credential_file() {
        let section = |v: Value| ArchiveSettings::from_section(&v);
        let ok = section(json!({"enabled": true, "token_file": "/private/reader.key", "timeout_s": 100})).unwrap();
        assert_eq!(ok.token_file, PathBuf::from("/private/reader.key"));
        assert_eq!(ok.timeout, Duration::from_secs(20), "the wait is bounded");
        let short = section(json!({"enabled": true, "token_file": "/private/reader.key", "timeout_s": 0.2})).unwrap();
        assert_eq!(short.timeout, Duration::from_secs(1));
        assert!(section(json!({"enabled": false, "token_file": "/k"})).is_err());
        assert!(section(json!({"enabled": "yes", "token_file": "/k"})).is_err());
        assert!(section(json!({"enabled": true})).is_err());
        assert!(section(json!({"enabled": true, "token_file": "relative.key"})).is_err());
        for url in [
            "https://127.0.0.1:8785",
            "http://localhost:8785",
            "http://127.0.0.1:8786",
            "https://remote.example.com",
        ] {
            assert!(
                section(json!({"enabled": true, "token_file": "/k/key", "url": url})).is_err(),
                "{url}"
            );
        }
        assert!(section(json!({"enabled": true, "token_file": "/k/key", "url": ARCHIVE_URL})).is_ok());
        assert!(section(json!({"enabled": true, "token_file": "/k/key", "timeout_s": true})).is_err());
        assert!(section(json!({"enabled": true, "token_file": "/k/key", "timeout_s": "5"})).is_err());
    }

    #[test]
    fn a_query_is_checked_before_anything_is_asked() {
        assert!(query(1).validate().is_ok());
        assert!(query(100).validate().is_ok());
        for limit in [0, 101] {
            assert!(query(limit).validate().is_err(), "{limit}");
        }
        for node in ["Studio PC", "../host-a", "", &"x".repeat(65)] {
            let q = ListQuery {
                node: Some(node.to_string()),
                ..query(5)
            };
            assert!(q.validate().is_err(), "{node:?}");
        }
        let q = ListQuery {
            provider: Some("gemini".into()),
            ..query(5)
        };
        assert!(q.validate().is_err());
        for cursor in ["", &"c".repeat(MAX_CURSOR + 1), "caf\u{e9}"] {
            let q = ListQuery {
                cursor: Some(cursor.to_string()),
                ..query(5)
            };
            assert!(q.validate().is_err(), "{cursor:?}");
        }
    }

    #[test]
    fn a_page_keeps_the_rows_that_validate_and_never_stops_at_a_bad_neighbour() {
        let mut broken = meta();
        broken["project"] = json!("");
        let mut gemini = meta();
        gemini["provider"] = json!("gemini");
        let mut counted = meta();
        counted["message_count"] = json!(true);
        let mut fractional = meta();
        fractional["message_count"] = json!(2.5);
        let response = json!({"items": [broken, gemini, counted, fractional, meta()], "next_cursor": null,
            "has_more": false, "total": 5});
        let page = parse_page(&response, &query(10), &keep).unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0]["project"], json!("/approved/demo"));
        assert_eq!(page.total, json!(5));
        assert!(page.next_cursor.is_none() && !page.has_more);
    }

    #[test]
    fn a_page_is_refused_when_it_is_not_an_object_lists_too_many_rows_or_leaves_its_scope() {
        assert!(parse_page(&json!([]), &query(2), &keep).is_err());
        assert!(parse_page(&json!({"items": "no"}), &query(2), &keep).is_err());
        assert!(parse_page(&json!({"items": [meta(), meta(), meta()]}), &query(2), &keep).is_err());
        let scoped = ListQuery {
            node: Some("host-b".into()),
            ..query(5)
        };
        assert!(parse_page(&json!({"items": [meta()]}), &scoped, &keep).is_err());
        let providers = ListQuery {
            provider: Some("claude".into()),
            ..query(5)
        };
        assert!(parse_page(&json!({"items": [meta()]}), &providers, &keep).is_err());
        for cursor in [
            json!(5),
            json!(""),
            json!("c".repeat(MAX_CURSOR + 1)),
            json!("caf\u{e9}"),
        ] {
            assert!(
                parse_page(&json!({"items": [], "next_cursor": cursor}), &query(2), &keep).is_err(),
                "{cursor}"
            );
        }
        let ok = parse_page(
            &json!({"items": [], "next_cursor": "next", "has_more": true}),
            &query(2),
            &keep,
        )
        .unwrap();
        assert_eq!(ok.next_cursor.as_deref(), Some("next"));
        assert!(ok.has_more);
    }

    #[test]
    fn strings_of_a_row_are_protected_then_cut() {
        let mut row = meta();
        row["title"] = json!(format!("{} {}", "t".repeat(200), "SECRET-VALUE-123456"));
        row["last_observed_turn_state"] = json!("x".repeat(300));
        row["scope"] = Value::Null;
        row["source_kind"] = json!(7);
        let protect = |text: &str| text.replace("SECRET-VALUE-123456", "[redacted]");
        let out = row_metadata(&row, &protect).unwrap();
        assert_eq!(out["title"].as_str().unwrap().chars().count(), 160);
        assert!(!out.to_string().contains("SECRET-VALUE"));
        assert_eq!(out["last_observed_turn_state"].as_str().unwrap().len(), 100);
        assert_eq!(out["scope"], Value::Null);
        assert!(out.get("source_kind").is_none(), "a value of another type is dropped");
        let mut text = meta();
        text["title"] = json!("see SECRET-VALUE-123456 here");
        assert_eq!(
            row_metadata(&text, &protect).unwrap()["title"],
            json!("see [redacted] here")
        );
        let mut counts = meta();
        for bad in [json!(-1), json!(10_000_001), json!("3"), Value::Null] {
            counts["message_count"] = bad;
            assert!(row_metadata(&counts, &keep).is_none());
        }
    }

    #[test]
    fn errors_have_fixed_texts() {
        let e = HistoryError::unavailable();
        assert_eq!(e.to_string(), "Private history reader is unavailable");
        assert!(e.transient);
        assert!(!HistoryError::invalid("x").transient);
    }
}
