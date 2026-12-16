//! `cargo xtask public-ready`: scans the tree, a revision range or standard input for private names and paths.
//!
//! ```text
//! cargo xtask public-ready                                  the files of the working tree
//! cargo xtask public-ready --history <rev-range>            the commit messages and added lines of a range
//! cargo xtask public-ready --stdin                          text piped in: pull-request bodies, card text
//! cargo xtask public-ready [--denylist <path>] [--suggest-allow]
//! ```
//!
//! Output is `path:line: rule` (`commit:path:line: rule` for a history scan, with `@message` as the path of a commit
//! message), one finding per line, and never the text that matched: a finding is a place, so the output can go to a
//! log. Line `0` means the file as a whole (its name or its kind). The exit code is 0 when nothing was found, 1 when
//! something was and 2 for a usage or configuration error.
//!
//! A tree scan reads every tracked file and every untracked file that is not ignored, as they are on disk. A history
//! scan reads `git log -p` for the range: the message of every commit and every line each commit added, so a value is
//! reported at the commit that introduced it, also when a later commit removed it. `all` as the range stands for every
//! ref. The diffs of merge commits are not read; the commits they merge are, when they are in the range.
//!
//! # Rules
//!
//! | Rule | Matches |
//! |---|---|
//! | `home-path` | a home directory of a named user, POSIX or Windows, whatever the length of the name; placeholder names such as `user`, `your-user` and `example` are fine |
//! | `mac-address` | six hex pairs, outside the all-zero, broadcast and documentation addresses |
//! | `ipv4` | a dotted quad outside loopback, the unspecified and broadcast addresses, the documentation ranges and netmasks |
//! | `email` | an address outside `example.*`, the reserved test domains and the allowlist of the policy |
//! | `domain` | a host in a URL, or a bare name under a common or private top-level domain, outside the allowlist |
//! | `private-key` | a PEM private-key block with a body |
//! | `provider-key` | the shape of a token of a code host or a model, cloud or chat provider |
//! | `url-credentials` | `scheme://user:secret@host` whose user and secret are not placeholders |
//! | `uuid` | a UUID outside a short list of documentation values |
//! | `private-artifact` | a tracked file that is a private runtime artifact (a key, a database, a log, `node_modules`) |
//! | `denylist` | an entry of the private denylist, in a line or in a file name |
//!
//! `policy/public_ready.toml` switches rules off, wholly or for paths, extends the domain, e-mail and UUID allowlists
//! and holds the line-hash allowlist: `[[allow]]` entries with a `rule` and the `sha256` of the trimmed line, so a line
//! that is acceptable stays accepted wherever it moves and nothing else does. `--suggest-allow` prints those entries
//! for the findings of a run.
//!
//! # The denylist
//!
//! The denylist holds what no pattern can find: machine and owner names, private project names, device names and
//! serials. Its path comes from `--denylist` or from `KORDLET_PUBLIC_DENYLIST`, and it must be outside the
//! repository. One entry per line; a line whose first character is `#` is a comment:
//!
//! ```text
//! name                    matches the text anywhere, ignoring case
//! word:name               matches only as a whole word
//! name => replacement     the same, and `cargo xtask card` writes the replacement in its place
//! ```
//!
//! Without a denylist the other rules still run, and a line on standard error says so.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use sha2::{Digest, Sha256};

/// The policy file, relative to the repository root.
pub const POLICY_FILE: &str = "policy/public_ready.toml";
/// The environment variable that names the denylist when `--denylist` is not given.
pub const DENYLIST_VAR: &str = "KORDLET_PUBLIC_DENYLIST";

// ------------------------------------------------------------------------------------------------------ rules

/// One thing the scanner looks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Rule {
    HomePath,
    MacAddress,
    Ipv4,
    Email,
    Domain,
    PrivateKey,
    ProviderKey,
    UrlCredentials,
    Uuid,
    PrivateArtifact,
    Denylist,
}

impl Rule {
    /// Every rule, in the order they are reported.
    pub const ALL: [Rule; 11] = [
        Rule::HomePath,
        Rule::MacAddress,
        Rule::Ipv4,
        Rule::Email,
        Rule::Domain,
        Rule::PrivateKey,
        Rule::ProviderKey,
        Rule::UrlCredentials,
        Rule::Uuid,
        Rule::PrivateArtifact,
        Rule::Denylist,
    ];

    /// The name printed in findings and used in the policy file.
    pub fn name(self) -> &'static str {
        match self {
            Rule::HomePath => "home-path",
            Rule::MacAddress => "mac-address",
            Rule::Ipv4 => "ipv4",
            Rule::Email => "email",
            Rule::Domain => "domain",
            Rule::PrivateKey => "private-key",
            Rule::ProviderKey => "provider-key",
            Rule::UrlCredentials => "url-credentials",
            Rule::Uuid => "uuid",
            Rule::PrivateArtifact => "private-artifact",
            Rule::Denylist => "denylist",
        }
    }

    /// The rule of a name in the policy file.
    pub fn from_name(name: &str) -> Option<Rule> {
        Rule::ALL.into_iter().find(|r| r.name() == name)
    }
}

// ------------------------------------------------------------------------------------------------------ policy

/// A line that is acceptable, by the hash of its trimmed text.
#[derive(Clone, Debug)]
struct AllowedLine {
    rule: Rule,
    sha256: String,
    path: Option<String>,
}

/// The contents of `policy/public_ready.toml`: which rules run where, and what is acceptable.
#[derive(Clone, Debug, Default)]
pub struct Policy {
    disabled: BTreeSet<Rule>,
    off: Vec<(Rule, Vec<String>)>,
    domains: Vec<String>,
    emails: Vec<String>,
    uuids: BTreeSet<String>,
    allow: Vec<AllowedLine>,
}

impl Policy {
    /// The policy of a repository that has no policy file: every rule on, nothing allowed beyond the built-in
    /// documentation values.
    pub fn builtin() -> Policy {
        Policy::default()
    }

    /// Reads `policy/public_ready.toml` under `root`; a missing file means the built-in policy.
    pub fn load(root: &Path) -> Result<Policy, String> {
        let path = root.join(POLICY_FILE);
        match std::fs::read_to_string(&path) {
            Ok(text) => Policy::parse(&text).map_err(|e| format!("{POLICY_FILE}: {e}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Policy::builtin()),
            Err(e) => Err(format!("cannot read {POLICY_FILE}: {e}")),
        }
    }

    /// Parses the text of a policy file. Unknown keys and rule names are errors, so a typo cannot switch a rule off.
    pub fn parse(text: &str) -> Result<Policy, String> {
        let table: toml::Table = text.parse().map_err(|e| format!("not valid TOML: {e}"))?;
        let mut policy = Policy::builtin();
        for (key, value) in &table {
            match key.as_str() {
                "rules" => {
                    for (name, on) in as_table(value, "rules")? {
                        let rule =
                            Rule::from_name(name).ok_or_else(|| format!("[rules] names the unknown rule `{name}`"))?;
                        if !on
                            .as_bool()
                            .ok_or_else(|| format!("[rules] {name} must be true or false"))?
                        {
                            policy.disabled.insert(rule);
                        }
                    }
                }
                "off" => {
                    for entry in as_array(value, "off")? {
                        let entry = as_table(entry, "[[off]]")?;
                        check_keys(entry, &["rule", "paths", "why"], "[[off]]")?;
                        let name = string_of(entry, "rule", "[[off]]")?;
                        let rule =
                            Rule::from_name(&name).ok_or_else(|| format!("[[off]] names the unknown rule `{name}`"))?;
                        let paths = strings_of(entry, "paths", "[[off]]")?;
                        policy.off.push((rule, paths));
                    }
                }
                "domains" => {
                    let table = as_table(value, "domains")?;
                    check_keys(table, &["allow"], "[domains]")?;
                    policy.domains = strings_of(table, "allow", "[domains]")?
                        .iter()
                        .map(|d| d.to_ascii_lowercase())
                        .collect();
                }
                "emails" => {
                    let table = as_table(value, "emails")?;
                    check_keys(table, &["allow"], "[emails]")?;
                    policy.emails = strings_of(table, "allow", "[emails]")?
                        .iter()
                        .map(|d| d.to_ascii_lowercase())
                        .collect();
                }
                "uuids" => {
                    let table = as_table(value, "uuids")?;
                    check_keys(table, &["allow"], "[uuids]")?;
                    policy.uuids = strings_of(table, "allow", "[uuids]")?
                        .iter()
                        .map(|d| d.to_ascii_lowercase())
                        .collect();
                }
                "allow" => {
                    for entry in as_array(value, "allow")? {
                        let entry = as_table(entry, "[[allow]]")?;
                        check_keys(entry, &["rule", "sha256", "path", "why"], "[[allow]]")?;
                        let name = string_of(entry, "rule", "[[allow]]")?;
                        let rule = Rule::from_name(&name)
                            .ok_or_else(|| format!("[[allow]] names the unknown rule `{name}`"))?;
                        let sha256 = string_of(entry, "sha256", "[[allow]]")?.to_ascii_lowercase();
                        if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
                            return Err("[[allow]] sha256 must be 64 hexadecimal digits".to_string());
                        }
                        let path = match entry.get("path") {
                            None => None,
                            Some(v) => Some(v.as_str().ok_or("[[allow]] path must be a string")?.to_string()),
                        };
                        policy.allow.push(AllowedLine { rule, sha256, path });
                    }
                }
                other => return Err(format!("unknown section `{other}`")),
            }
        }
        Ok(policy)
    }

    /// Whether a rule runs for a path.
    fn rule_on(&self, rule: Rule, path: &str) -> bool {
        !self.disabled.contains(&rule)
            && !self
                .off
                .iter()
                .any(|(r, globs)| *r == rule && globs.iter().any(|g| glob_match(g, path)))
    }

    /// Whether the exact line is accepted for the rule.
    fn line_allowed(&self, rule: Rule, path: &str, sha256: &str) -> bool {
        self.allow
            .iter()
            .any(|a| a.rule == rule && a.sha256 == sha256 && a.path.as_deref().is_none_or(|g| glob_match(g, path)))
    }
}

fn as_table<'a>(value: &'a toml::Value, what: &str) -> Result<&'a toml::Table, String> {
    value.as_table().ok_or_else(|| format!("{what} must be a table"))
}

fn as_array<'a>(value: &'a toml::Value, what: &str) -> Result<&'a Vec<toml::Value>, String> {
    value
        .as_array()
        .ok_or_else(|| format!("{what} must be an array of tables"))
}

fn check_keys(table: &toml::Table, known: &[&str], what: &str) -> Result<(), String> {
    match table.keys().find(|k| !known.contains(&k.as_str())) {
        Some(key) => Err(format!("{what} has the unknown key `{key}`")),
        None => Ok(()),
    }
}

fn string_of(table: &toml::Table, key: &str, what: &str) -> Result<String, String> {
    table
        .get(key)
        .and_then(toml::Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("{what} needs the string `{key}`"))
}

fn strings_of(table: &toml::Table, key: &str, what: &str) -> Result<Vec<String>, String> {
    let list = table
        .get(key)
        .and_then(toml::Value::as_array)
        .ok_or_else(|| format!("{what} needs the list `{key}`"))?;
    list.iter()
        .map(|v| {
            v.as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("{what} {key} holds only strings"))
        })
        .collect()
}

/// Matches a path against a pattern. `*` matches within a segment, `**` across segments, `?` one character; a
/// pattern that ends with `/` matches everything under that directory; a pattern without `/` matches the file name.
pub fn glob_match(pattern: &str, path: &str) -> bool {
    if let Some(dir) = pattern.strip_suffix('/') {
        return path.starts_with(&format!("{dir}/"));
    }
    if pattern.contains('/') {
        wild(pattern.as_bytes(), path.as_bytes())
    } else {
        wild(pattern.as_bytes(), path.rsplit('/').next().unwrap_or(path).as_bytes())
    }
}

fn wild(pattern: &[u8], text: &[u8]) -> bool {
    match pattern.first() {
        None => text.is_empty(),
        Some(b'*') if pattern.get(1) == Some(&b'*') => {
            let rest = &pattern[2..];
            let zero_dirs = rest.strip_prefix(b"/");
            (0..=text.len()).any(|k| wild(rest, &text[k..]))
                || zero_dirs.is_some_and(|r| (0..=text.len()).any(|k| wild(r, &text[k..])))
        }
        Some(b'*') => {
            let rest = &pattern[1..];
            let mut k = 0;
            loop {
                if wild(rest, &text[k..]) {
                    return true;
                }
                if k == text.len() || text[k] == b'/' {
                    return false;
                }
                k += 1;
            }
        }
        Some(b'?') => text.first().is_some_and(|c| *c != b'/') && wild(&pattern[1..], &text[1..]),
        Some(c) => text.first() == Some(c) && wild(&pattern[1..], &text[1..]),
    }
}

// ------------------------------------------------------------------------------------------------------ denylist

#[derive(Clone, Debug)]
struct DenyEntry {
    needle: String,
    word: bool,
    replacement: Option<String>,
}

/// The private list of names no pattern can find. See the module documentation for its format.
#[derive(Clone, Debug, Default)]
pub struct Denylist {
    entries: Vec<DenyEntry>,
}

impl Denylist {
    /// Parses the text of a denylist.
    pub fn parse(text: &str) -> Denylist {
        let mut entries = Vec::new();
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (name, replacement) = match line.split_once("=>") {
                Some((name, replacement)) => (name.trim(), Some(replacement.trim().to_string())),
                None => (line, None),
            };
            let (word, name) = match name.strip_prefix("word:") {
                Some(rest) => (true, rest.trim()),
                None => (false, name),
            };
            if name.is_empty() {
                continue;
            }
            entries.push(DenyEntry {
                needle: name.to_ascii_lowercase(),
                word,
                replacement,
            });
        }
        // Longer names first, so a name that contains another one is replaced as a whole.
        entries.sort_by_key(|e| std::cmp::Reverse(e.needle.len()));
        Denylist { entries }
    }

    /// Reads the denylist at `path`, which must not be inside the repository at `root`.
    pub fn load(path: &Path, root: &Path) -> Result<Denylist, String> {
        let real = std::fs::canonicalize(path).map_err(|e| format!("cannot read the denylist: {e}"))?;
        let repo = std::fs::canonicalize(root).map_err(|e| format!("cannot resolve the repository: {e}"))?;
        if real.starts_with(&repo) {
            return Err(
                "the denylist is inside the repository; keep it outside, where it is never committed".to_string(),
            );
        }
        let text = std::fs::read_to_string(&real).map_err(|e| format!("cannot read the denylist: {e}"))?;
        Ok(Denylist::parse(&text))
    }

    /// The denylist named by `--denylist` or by the environment, if any.
    pub fn configured(explicit: Option<&str>, root: &Path) -> Result<Option<Denylist>, String> {
        let from_env = std::env::var(DENYLIST_VAR).ok().filter(|v| !v.is_empty());
        match explicit.map(str::to_string).or(from_env) {
            Some(path) => Denylist::load(Path::new(&path), root).map(Some),
            None => Ok(None),
        }
    }

    /// Whether any entry occurs in the text.
    pub fn hits(&self, text: &str) -> bool {
        if self.entries.is_empty() {
            return false;
        }
        let lower = text.to_ascii_lowercase();
        self.entries.iter().any(|e| find_entry(&lower, e, 0).is_some())
    }

    /// The text with every entry that has a replacement replaced; the others stay.
    pub fn rewrite(&self, text: &str) -> String {
        let mut out = text.to_string();
        for entry in &self.entries {
            let Some(replacement) = &entry.replacement else {
                continue;
            };
            let mut result = String::with_capacity(out.len());
            let lower = out.to_ascii_lowercase();
            let mut at = 0;
            while let Some(found) = find_entry(&lower, entry, at) {
                result.push_str(&out[at..found]);
                result.push_str(replacement);
                at = found + entry.needle.len();
            }
            result.push_str(&out[at..]);
            out = result;
        }
        out
    }
}

/// The first occurrence of an entry at or after `from` in already lower-cased text.
fn find_entry(lower: &str, entry: &DenyEntry, from: usize) -> Option<usize> {
    let bytes = lower.as_bytes();
    let mut at = from;
    while let Some(off) = lower.get(at..)?.find(&entry.needle) {
        let start = at + off;
        let end = start + entry.needle.len();
        let bounded = !entry.word
            || ((start == 0 || !is_alnum(bytes[start - 1])) && (end >= bytes.len() || !is_alnum(bytes[end])));
        if bounded {
            return Some(start);
        }
        at = start + 1;
        while !lower.is_char_boundary(at) {
            at += 1;
        }
    }
    None
}

// ------------------------------------------------------------------------------------------------------ scanner

/// Bytes that count as part of a word: letters, digits and anything outside ASCII.
fn is_alnum(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b >= 0x80
}

fn is_word(b: u8) -> bool {
    is_alnum(b) || b == b'_'
}

/// The scanner: a policy and, when there is one, the denylist.
pub struct Scanner<'a> {
    policy: &'a Policy,
    denylist: Option<&'a Denylist>,
}

/// The scan of one file, line by line. Lines of one file go through one `FileScan` so that a key block spread over
/// several lines is seen as one.
pub struct FileScan<'s> {
    scanner: &'s Scanner<'s>,
    path: String,
    code: bool,
    enabled: [bool; 11],
    pem: Option<Pem>,
    found: Vec<(u32, Rule)>,
}

struct Pem {
    line: u32,
    sha256: String,
    base64: usize,
}

impl<'a> Scanner<'a> {
    pub fn new(policy: &'a Policy, denylist: Option<&'a Denylist>) -> Scanner<'a> {
        Scanner { policy, denylist }
    }

    /// Starts the scan of one file.
    pub fn file(&self, path: &str) -> FileScan<'_> {
        let mut enabled = [false; 11];
        for (slot, rule) in enabled.iter_mut().zip(Rule::ALL) {
            *slot = self.policy.rule_on(rule, path);
        }
        FileScan {
            scanner: self,
            path: path.to_string(),
            code: is_code_file(path),
            enabled,
            pem: None,
            found: Vec::new(),
        }
    }

    /// The findings that depend on a path alone: a private artifact, or a private name in the file name.
    pub fn check_path(&self, path: &str) -> Vec<(u32, Rule)> {
        let mut found = Vec::new();
        if self.policy.rule_on(Rule::PrivateArtifact, path)
            && is_private_artifact(path)
            && !self.policy.line_allowed(Rule::PrivateArtifact, path, &line_hash(path))
        {
            found.push((0, Rule::PrivateArtifact));
        }
        if self.policy.rule_on(Rule::Denylist, path)
            && self.denylist.is_some_and(|d| d.hits(path))
            && !self.policy.line_allowed(Rule::Denylist, path, &line_hash(path))
        {
            found.push((0, Rule::Denylist));
        }
        found
    }

    /// Scans a whole text, numbering its lines from 1.
    pub fn scan_text(&self, path: &str, text: &str) -> Vec<(u32, Rule)> {
        let mut scan = self.file(path);
        for (n, line) in (1u32..).zip(text.lines()) {
            scan.line(n, line);
        }
        scan.finish()
    }
}

impl FileScan<'_> {
    fn on(&self, rule: Rule) -> bool {
        self.enabled[Rule::ALL.iter().position(|r| *r == rule).unwrap_or(0)]
    }

    fn flag(&mut self, n: u32, text: &str, rule: Rule, hash: &mut Option<String>) {
        let hash = hash.get_or_insert_with(|| line_hash(text));
        if !self.scanner.policy.line_allowed(rule, &self.path, hash) {
            self.found.push((n, rule));
        }
    }

    /// Scans one line. `n` is its line number in the file.
    pub fn line(&mut self, n: u32, text: &str) {
        let policy = self.scanner.policy;
        let mut hash: Option<String> = None;
        if self.on(Rule::PrivateKey) {
            self.feed_pem(n, text, &mut hash);
        }
        if self.on(Rule::HomePath) && has_home_path(text) {
            self.flag(n, text, Rule::HomePath, &mut hash);
        }
        if self.on(Rule::MacAddress) && has_mac_address(text) {
            self.flag(n, text, Rule::MacAddress, &mut hash);
        }
        if self.on(Rule::Ipv4) && has_ipv4(text) {
            self.flag(n, text, Rule::Ipv4, &mut hash);
        }
        if self.on(Rule::Email) && has_email(text, policy) {
            self.flag(n, text, Rule::Email, &mut hash);
        }
        let want_domain = self.on(Rule::Domain);
        let want_creds = self.on(Rule::UrlCredentials);
        if (want_domain || want_creds) && text.contains("://") {
            let urls = scan_urls(text, policy);
            if want_domain && urls.domain {
                self.flag(n, text, Rule::Domain, &mut hash);
            }
            if want_creds && urls.credentials {
                self.flag(n, text, Rule::UrlCredentials, &mut hash);
            }
        }
        if self.on(Rule::Domain)
            && !self.found.last().is_some_and(|f| *f == (n, Rule::Domain))
            && has_bare_domain(text, policy, self.code)
        {
            self.flag(n, text, Rule::Domain, &mut hash);
        }
        if self.on(Rule::ProviderKey) && has_provider_key(text) {
            self.flag(n, text, Rule::ProviderKey, &mut hash);
        }
        if self.on(Rule::Uuid) && has_uuid(text, policy) {
            self.flag(n, text, Rule::Uuid, &mut hash);
        }
        if self.on(Rule::Denylist) && self.scanner.denylist.is_some_and(|d| d.hits(text)) {
            self.flag(n, text, Rule::Denylist, &mut hash);
        }
    }

    /// Marks a break in the lines of the file: the next line does not follow the last one.
    pub fn gap(&mut self) {
        self.pem = None;
    }

    /// The findings, in line order.
    pub fn finish(mut self) -> Vec<(u32, Rule)> {
        self.found.sort();
        self.found.dedup();
        self.found
    }

    fn feed_pem(&mut self, n: u32, text: &str, hash: &mut Option<String>) {
        if let Some(pem) = &mut self.pem {
            let line = text.trim();
            if line.starts_with("-----") {
                self.pem = None;
            } else if is_base64_line(line) {
                pem.base64 += line.len();
                if pem.base64 >= PEM_BODY_MIN {
                    let (line_no, sha256) = (pem.line, std::mem::take(&mut pem.sha256));
                    self.pem = None;
                    if !self.scanner.policy.line_allowed(Rule::PrivateKey, &self.path, &sha256) {
                        self.found.push((line_no, Rule::PrivateKey));
                    }
                }
            } else if !line.contains(':') {
                // Header lines of an encrypted key (`Proc-Type: ...`) may sit between the marker and the body.
                self.pem = None;
            }
        }
        let Some(begin) = text.find("-----BEGIN ") else { return };
        let after_begin = &text[begin + "-----BEGIN ".len()..];
        let Some(label_end) = after_begin.find("-----") else {
            return;
        };
        let label = &after_begin[..label_end];
        if !(label.ends_with("PRIVATE KEY") || label.ends_with("PRIVATE KEY BLOCK")) {
            return;
        }
        let rest = &after_begin[label_end + 5..];
        let base64 = base64_run(rest);
        if base64 >= PEM_BODY_MIN {
            self.flag(n, text, Rule::PrivateKey, hash);
        } else {
            self.pem = Some(Pem {
                line: n,
                sha256: line_hash(text),
                base64,
            });
        }
    }
}

/// How many base64 characters make a private-key block: a header alone, as tests and documents mention it, is not one.
const PEM_BODY_MIN: usize = 80;

fn is_base64_line(line: &str) -> bool {
    !line.is_empty()
        && line
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
}

/// The number of base64 characters at the start of `text`, skipping whitespace and the escapes `\n` and `\r`.
fn base64_run(text: &str) -> usize {
    let b = text.as_bytes();
    let (mut i, mut count) = (0, 0);
    while i < b.len() {
        match b[i] {
            c if c.is_ascii_alphanumeric() || matches!(c, b'+' | b'/' | b'=') => count += 1,
            b' ' | b'\t' | b'\r' | b'\n' => {}
            b'\\' if matches!(b.get(i + 1), Some(b'n' | b'r')) => i += 1,
            _ => break,
        }
        i += 1;
    }
    count
}

/// The hash a line has in the allowlist: SHA-256 of its trimmed text, in lower-case hexadecimal.
pub fn line_hash(text: &str) -> String {
    let digest = Sha256::digest(text.trim().as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Source files, where a bare dotted name is far more often code than a host name.
fn is_code_file(path: &str) -> bool {
    const CODE: &[&str] = &[
        "rs", "py", "js", "mjs", "cjs", "ts", "tsx", "jsx", "swift", "kt", "kts", "java", "c", "cc", "cpp", "h", "hpp",
        "go", "rb", "php", "cs", "m", "mm",
    ];
    path.rsplit_once('.')
        .is_some_and(|(_, ext)| CODE.contains(&ext.to_ascii_lowercase().as_str()))
}

/// Files that are private runtime artifacts, by suffix or directory name (the list of v1's public-readiness check,
/// whose state directory was `.swarmhub`).
fn is_private_artifact(path: &str) -> bool {
    const SUFFIXES: &[&str] = &[
        ".key", ".sqlite", ".sqlite3", ".bundle", ".tgz", ".log", ".pem", ".p12", ".pfx",
    ];
    const DIRS: &[&str] = &[
        "node_modules",
        ".expo",
        ".playwright-cli",
        "__pycache__",
        "keys",
        "secrets",
        ".swarmhub",
    ];
    let name = path.rsplit('/').next().unwrap_or(path);
    (name.starts_with(".env") && name != ".env.example")
        || SUFFIXES.iter().any(|s| name.ends_with(s))
        || path.split('/').any(|part| DIRS.contains(&part))
}

// ------------------------------------------------------------------------------------------------------ matchers

/// Names that stand for a user and are fine in a home-directory path.
const HOME_PLACEHOLDERS: &[&str] = &[
    "your-user",
    "example",
    "user",
    "person",
    "owner",
    "username",
    "yourname",
    "your-name",
    "runner",
    "shared",
    "public",
    "default",
    "linuxbrew",
];

/// A home directory of a named user: `/Users/<name>/`, `/home/<name>/`, `C:\Users\<name>\`.
fn has_home_path(line: &str) -> bool {
    let b = line.as_bytes();
    for i in 0..b.len() {
        match b[i] {
            b'/' => {
                let rest = &b[i..];
                let left_ok = i == 0 || !(is_word(b[i - 1]) || matches!(b[i - 1], b'.' | b'-'));
                if left_ok {
                    for marker in [&b"/Users/"[..], &b"/home/"[..]] {
                        if rest.starts_with(marker) && named_dir(&rest[marker.len()..]) {
                            return true;
                        }
                    }
                }
            }
            b'\\' => {
                let rest = &b[i..];
                let slashes = rest.iter().take_while(|c| **c == b'\\').count();
                if slashes <= 2 {
                    let after = &rest[slashes..];
                    if after.len() >= 5 && after[..5].eq_ignore_ascii_case(b"Users") {
                        let seps = after[5..].iter().take_while(|c| **c == b'\\').count();
                        if (1..=2).contains(&seps) && named_dir(&after[5 + seps..]) {
                            return true;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    false
}

/// A user name that starts a path segment and is followed by a separator, and is not a placeholder.
fn named_dir(rest: &[u8]) -> bool {
    if !rest.first().is_some_and(u8::is_ascii_alphabetic) {
        return false;
    }
    let len = rest
        .iter()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
        .count();
    if !matches!(rest.get(len), Some(b'/' | b'\\')) {
        return false;
    }
    let name = String::from_utf8_lossy(&rest[..len]).to_ascii_lowercase();
    !HOME_PLACEHOLDERS.contains(&name.as_str())
}

/// Six hex pairs joined by `:` or `-`, outside the all-zero, broadcast and documentation addresses.
fn has_mac_address(line: &str) -> bool {
    let b = line.as_bytes();
    let sep_hex = |at: usize| at + 1 < b.len() && matches!(b[at], b':' | b'-') && b[at + 1].is_ascii_hexdigit();
    let mut i = 0;
    while i + 17 <= b.len() {
        let start_ok = i == 0
            || !(is_alnum(b[i - 1]) || (matches!(b[i - 1], b':' | b'-') && i >= 2 && b[i - 2].is_ascii_hexdigit()));
        if start_ok && b[i].is_ascii_hexdigit() {
            let window = &b[i..i + 17];
            let sep = window[2];
            let shaped = matches!(sep, b':' | b'-')
                && (0..6).all(|g| window[g * 3].is_ascii_hexdigit() && window[g * 3 + 1].is_ascii_hexdigit())
                && (0..5).all(|g| window[g * 3 + 2] == sep);
            let end = i + 17;
            let end_ok = end >= b.len() || !(is_alnum(b[end]) || sep_hex(end));
            if shaped && end_ok && !mac_allowed(window) {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn mac_allowed(window: &[u8]) -> bool {
    let hex: String = window
        .iter()
        .filter(|c| c.is_ascii_hexdigit())
        .map(|c| c.to_ascii_lowercase() as char)
        .collect();
    hex == "000000000000" || hex == "ffffffffffff" || hex.starts_with("00005e0053") || hex.starts_with("00005e9010")
}

/// A dotted quad outside loopback, the unspecified and broadcast addresses, the documentation ranges and netmasks.
fn has_ipv4(line: &str) -> bool {
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if !b[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        let mut stop = i;
        while stop < b.len() && (b[stop].is_ascii_digit() || b[stop] == b'.') {
            stop += 1;
        }
        let mut end = stop;
        while end > start && b[end - 1] == b'.' {
            end -= 1;
        }
        let before_ok = start == 0 || !(is_word(b[start - 1]) || b[start - 1] == b'.');
        let after_ok = stop >= b.len() || !is_word(b[stop]);
        if before_ok
            && after_ok
            && let Some(octets) = parse_quad(&line[start..end])
            && !ipv4_allowed(octets)
        {
            return true;
        }
        i = stop;
    }
    false
}

fn parse_quad(token: &str) -> Option<[u8; 4]> {
    let mut octets = [0u8; 4];
    let mut parts = token.split('.');
    for slot in &mut octets {
        let part = parts.next()?;
        if part.is_empty() || part.len() > 3 || (part.len() > 1 && part.starts_with('0')) {
            return None;
        }
        *slot = part.parse().ok()?;
    }
    parts.next().is_none().then_some(octets)
}

fn ipv4_allowed(o: [u8; 4]) -> bool {
    let is_mask = {
        let value = u32::from_be_bytes(o);
        value.leading_ones() + value.trailing_zeros() == 32
    };
    o[0] == 127
        || o == [0, 0, 0, 0]
        || o == [255, 255, 255, 255]
        || o[..3] == [192, 0, 2]
        || o[..3] == [198, 51, 100]
        || o[..3] == [203, 0, 113]
        || is_mask
}

/// 8-4-4-4-12 hex digits outside the documentation values.
fn has_uuid(line: &str, policy: &Policy) -> bool {
    const BUILTIN: &[&str] = &[
        "00000000-0000-0000-0000-000000000000",
        "ffffffff-ffff-ffff-ffff-ffffffffffff",
        "123e4567-e89b-12d3-a456-426614174000",
        "f81d4fae-7dec-11d0-a765-00a0c91e6bf6",
        "6ba7b810-9dad-11d1-80b4-00c04fd430c8",
        "6ba7b811-9dad-11d1-80b4-00c04fd430c8",
        "6ba7b812-9dad-11d1-80b4-00c04fd430c8",
        "6ba7b814-9dad-11d1-80b4-00c04fd430c8",
        "c232ab00-9414-11ec-b3c8-9f6bdeced846",
        "5df41881-3aed-3515-88a7-2f4a814cf09e",
        "919108f7-52d1-4320-9bac-f847db4148a8",
        "2ed6657d-e927-568b-95e1-2665a8aea6a2",
        "1ec9414c-232a-6b00-b3c8-9f6bdeced846",
        "017f22e2-79b0-7cc3-98c4-dc0c0c07398f",
    ];
    let b = line.as_bytes();
    let mut i = 0;
    while i + 36 <= b.len() {
        let w = &b[i..i + 36];
        let shaped = w.iter().enumerate().all(|(k, c)| match k {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        });
        let before_ok = i == 0 || !is_word(b[i - 1]);
        let after_ok = i + 36 >= b.len() || !is_word(b[i + 36]);
        if shaped && before_ok && after_ok {
            let uuid = String::from_utf8_lossy(w).to_ascii_lowercase();
            if !BUILTIN.contains(&uuid.as_str()) && !policy.uuids.contains(&uuid) {
                return true;
            }
            i += 36;
            continue;
        }
        i += 1;
    }
    false
}

/// The shapes of tokens of the code hosts and the model, cloud and chat providers.
struct KeyShape {
    prefix: &'static str,
    body: fn(u8) -> bool,
    min: usize,
    exact: bool,
}

fn alnum(c: u8) -> bool {
    c.is_ascii_alphanumeric()
}
fn alnum_underscore(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}
fn alnum_dash(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'-'
}
fn alnum_underscore_dash(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-')
}
fn upper_digit(c: u8) -> bool {
    c.is_ascii_uppercase() || c.is_ascii_digit()
}

const KEY_SHAPES: &[KeyShape] = &[
    KeyShape {
        prefix: "ghp_",
        body: alnum,
        min: 30,
        exact: false,
    },
    KeyShape {
        prefix: "gho_",
        body: alnum,
        min: 30,
        exact: false,
    },
    KeyShape {
        prefix: "ghu_",
        body: alnum,
        min: 30,
        exact: false,
    },
    KeyShape {
        prefix: "ghs_",
        body: alnum,
        min: 30,
        exact: false,
    },
    KeyShape {
        prefix: "ghr_",
        body: alnum,
        min: 30,
        exact: false,
    },
    KeyShape {
        prefix: "github_pat_",
        body: alnum_underscore,
        min: 40,
        exact: false,
    },
    KeyShape {
        prefix: "sk-",
        body: alnum_underscore_dash,
        min: 40,
        exact: false,
    },
    KeyShape {
        prefix: "AKIA",
        body: upper_digit,
        min: 16,
        exact: true,
    },
    KeyShape {
        prefix: "ASIA",
        body: upper_digit,
        min: 16,
        exact: true,
    },
    KeyShape {
        prefix: "xoxb-",
        body: alnum_dash,
        min: 20,
        exact: false,
    },
    KeyShape {
        prefix: "xoxp-",
        body: alnum_dash,
        min: 20,
        exact: false,
    },
    KeyShape {
        prefix: "xoxa-",
        body: alnum_dash,
        min: 20,
        exact: false,
    },
    KeyShape {
        prefix: "xoxr-",
        body: alnum_dash,
        min: 20,
        exact: false,
    },
    KeyShape {
        prefix: "xoxs-",
        body: alnum_dash,
        min: 20,
        exact: false,
    },
    KeyShape {
        prefix: "AIza",
        body: alnum_underscore_dash,
        min: 35,
        exact: true,
    },
    KeyShape {
        prefix: "sk_live_",
        body: alnum,
        min: 24,
        exact: false,
    },
    KeyShape {
        prefix: "rk_live_",
        body: alnum,
        min: 24,
        exact: false,
    },
    KeyShape {
        prefix: "npm_",
        body: alnum,
        min: 36,
        exact: true,
    },
    KeyShape {
        prefix: "hf_",
        body: alnum,
        min: 34,
        exact: false,
    },
];

fn has_provider_key(line: &str) -> bool {
    let b = line.as_bytes();
    for shape in KEY_SHAPES {
        for (at, _) in line.match_indices(shape.prefix) {
            if at > 0 && is_word(b[at - 1]) {
                continue;
            }
            let body = &b[at + shape.prefix.len()..];
            let len = body.iter().take_while(|c| (shape.body)(**c)).count();
            let ends = body.get(len).is_none_or(|c| !is_word(*c));
            let sized = if shape.exact {
                len == shape.min && ends
            } else {
                len >= shape.min
            };
            if sized {
                return true;
            }
        }
    }
    has_jwt(line)
}

/// Three base64url parts, the first two of which start like the JSON `{"`.
fn has_jwt(line: &str) -> bool {
    let b = line.as_bytes();
    let part = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-');
    for (at, _) in line.match_indices("eyJ") {
        if at > 0 && (is_word(b[at - 1]) || b[at - 1] == b'.') {
            continue;
        }
        let mut cursor = at;
        let mut ok = true;
        for k in 0..3 {
            let len = b[cursor..].iter().take_while(|c| part(**c)).count();
            let starts = k == 2 || b[cursor..].starts_with(b"eyJ");
            if len < 10 || !starts {
                ok = false;
                break;
            }
            cursor += len;
            if k < 2 {
                if b.get(cursor) != Some(&b'.') {
                    ok = false;
                    break;
                }
                cursor += 1;
            }
        }
        if ok {
            return true;
        }
    }
    false
}

/// The hosts of well-known documentation and reserved names are never findings.
fn domain_allowed(policy: &Policy, host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host == "localhost" {
        return true;
    }
    let labels: Vec<&str> = host.split('.').collect();
    if let Some(last) = labels.last()
        && matches!(*last, "test" | "example" | "invalid" | "localhost")
    {
        return true;
    }
    if labels.len() >= 2 && labels[..labels.len() - 1].contains(&"example") {
        return true;
    }
    policy
        .domains
        .iter()
        .any(|d| host == *d || host.strip_suffix(d.as_str()).is_some_and(|rest| rest.ends_with('.')))
}

/// Characters that mark the text as a template or a placeholder rather than a literal value.
fn has_template(text: &str) -> bool {
    text.bytes()
        .any(|c| matches!(c, b'$' | b'{' | b'}' | b'<' | b'>' | b'%' | b'*' | b'[' | b']'))
}

struct UrlHits {
    domain: bool,
    credentials: bool,
}

/// Every `scheme://authority` of a line: the host must be allowed, and a password in it must be a placeholder.
fn scan_urls(line: &str, policy: &Policy) -> UrlHits {
    const PLACEHOLDERS: &[&str] = &["user", "username", "token", "password", "secret"];
    let b = line.as_bytes();
    let mut hits = UrlHits {
        domain: false,
        credentials: false,
    };
    let mut from = 0;
    while let Some(off) = line[from..].find("://") {
        let at = from + off;
        from = at + 3;
        let mut scheme = at;
        while scheme > 0 && (b[scheme - 1].is_ascii_alphanumeric() || matches!(b[scheme - 1], b'+' | b'-' | b'.')) {
            scheme -= 1;
        }
        if scheme == at || !b[scheme].is_ascii_alphabetic() {
            continue;
        }
        let mut end = from;
        while end < b.len()
            && !(b[end].is_ascii_whitespace()
                || matches!(
                    b[end],
                    b'/' | b'?' | b'#' | b'\\' | b'"' | b'\'' | b'<' | b'>' | b'(' | b')' | b',' | b';' | b'|' | b'`'
                ))
        {
            end += 1;
        }
        let authority = &line[from..end];
        let (userinfo, hostport) = match authority.rsplit_once('@') {
            Some((u, h)) => (Some(u), h),
            None => (None, authority),
        };
        let host = match hostport.rsplit_once(':') {
            Some((h, port)) if port.bytes().all(|c| c.is_ascii_digit()) => h,
            _ => hostport,
        };
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        let host_checkable =
            !host.is_empty() && !has_template(&host) && host.contains('.') && parse_quad(&host).is_none();
        if host_checkable && !domain_allowed(policy, &host) {
            hits.domain = true;
        }
        if let Some((user, secret)) = userinfo.and_then(|u| u.split_once(':'))
            && !user.is_empty()
            && !secret.is_empty()
            && !has_template(user)
            && !has_template(secret)
        {
            let placeholder = PLACEHOLDERS.contains(&user.to_ascii_lowercase().as_str())
                && PLACEHOLDERS.contains(&secret.to_ascii_lowercase().as_str());
            let documentation = host == "localhost" || (host.contains('.') && domain_allowed(policy, &host));
            if !placeholder && !documentation {
                hits.credentials = true;
            }
        }
    }
    hits
}

/// Top-level domains under which a bare dotted name counts as a host name. Names under `.md`, `.sh`, `.rs`, `.py`,
/// `.app`, `.so` and the like are file names far more often, and are left to URLs and the denylist.
const BARE_TLDS: &[&str] = &[
    "com",
    "net",
    "org",
    "io",
    "dev",
    "ai",
    "cloud",
    "xyz",
    "local",
    "lan",
    "internal",
    "corp",
    "intranet",
    "localdomain",
];

/// A bare host name such as `nas.example.net`, outside URLs. In a source file only a quoted name counts.
fn has_bare_domain(line: &str, policy: &Policy, code: bool) -> bool {
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if !b[i].is_ascii_alphanumeric() {
            i += 1;
            continue;
        }
        let start = i;
        let mut stop = i;
        while stop < b.len() && (b[stop].is_ascii_alphanumeric() || matches!(b[stop], b'.' | b'-' | b'_')) {
            stop += 1;
        }
        i = stop;
        let before = if start == 0 { None } else { Some(b[start - 1]) };
        if before.is_some_and(|c| is_alnum(c) || matches!(c, b'.' | b'-' | b'_' | b'@' | b'$' | b'%' | b'{' | b'<')) {
            continue;
        }
        if code && !before.is_some_and(|c| matches!(c, b'"' | b'\'' | b'`')) {
            continue;
        }
        let token = line[start..stop].trim_end_matches(['.', '-']);
        if token.contains('_') || !token.contains('.') {
            continue;
        }
        let after = b.get(stop);
        if matches!(after, Some(b'(')) || (matches!(after, Some(b':')) && b.get(stop + 1) == Some(&b':')) {
            continue;
        }
        let labels: Vec<&str> = token.split('.').collect();
        let valid = labels.iter().all(|l| {
            !l.is_empty()
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        });
        let tld = labels.last().map(|l| l.to_ascii_lowercase()).unwrap_or_default();
        if valid && BARE_TLDS.contains(&tld.as_str()) && !domain_allowed(policy, token) {
            return true;
        }
    }
    false
}

/// An e-mail address outside the reserved and the allowed domains.
fn has_email(line: &str, policy: &Policy) -> bool {
    let b = line.as_bytes();
    for (at, _) in line.match_indices('@') {
        let mut local = at;
        while local > 0
            && (b[local - 1].is_ascii_alphanumeric() || matches!(b[local - 1], b'.' | b'_' | b'%' | b'+' | b'-'))
        {
            local -= 1;
        }
        while local < at && b[local] == b'.' {
            local += 1;
        }
        if local == at || in_url_authority(line, at) {
            continue;
        }
        let mut stop = at + 1;
        while stop < b.len() && (b[stop].is_ascii_alphanumeric() || matches!(b[stop], b'.' | b'-')) {
            stop += 1;
        }
        let domain = line[at + 1..stop].trim_end_matches(['.', '-']).to_ascii_lowercase();
        let labels: Vec<&str> = domain.split('.').collect();
        let shaped = labels.len() >= 2
            && labels.iter().all(|l| !l.is_empty())
            && labels
                .last()
                .is_some_and(|t| t.len() >= 2 && t.bytes().all(|c| c.is_ascii_alphabetic()));
        if !shaped {
            continue;
        }
        let address = format!("{}@{domain}", line[local..at].to_ascii_lowercase());
        if !email_allowed(policy, &address, &domain) {
            return true;
        }
    }
    false
}

/// Whether the `@` at `at` separates the user information of a URL from its host: that is the URL's business, not an
/// e-mail address (`scan_urls` checks the host and the password).
fn in_url_authority(line: &str, at: usize) -> bool {
    line[..at].rfind("://").is_some_and(|scheme| {
        !line[scheme + 3..at].bytes().any(|c| {
            c.is_ascii_whitespace()
                || matches!(
                    c,
                    b'/' | b'?' | b'#' | b'\\' | b'"' | b'\'' | b'<' | b'>' | b'(' | b')' | b'`'
                )
        })
    })
}

fn email_allowed(policy: &Policy, address: &str, domain: &str) -> bool {
    if domain_allowed_reserved(domain) {
        return true;
    }
    policy.emails.iter().any(|entry| match entry.strip_prefix('@') {
        Some(d) => domain == d || domain.strip_suffix(d).is_some_and(|rest| rest.ends_with('.')),
        None => entry == address,
    })
}

/// `example.*`, the reserved test domains and `localhost`: the part of `domain_allowed` that needs no policy.
fn domain_allowed_reserved(domain: &str) -> bool {
    domain_allowed(&Policy::builtin(), domain)
}

// ------------------------------------------------------------------------------------------------------ findings

/// One finding: a place and a rule. It never holds the text that matched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    /// The commit, for a history scan.
    pub commit: Option<String>,
    pub path: String,
    pub line: u32,
    pub rule: Rule,
}

impl Finding {
    /// `path:line: rule` or `commit:path:line: rule`.
    pub fn display(&self) -> String {
        match &self.commit {
            Some(commit) => format!("{commit}:{}:{}: {}", self.path, self.line, self.rule.name()),
            None => format!("{}:{}: {}", self.path, self.line, self.rule.name()),
        }
    }
}

/// The `[[allow]]` entry that would accept the finding, built from the text of its line, never printing the text.
fn suggestion(rule: Rule, text: &str) -> String {
    format!(
        "[[allow]]\nrule = \"{}\"\nsha256 = \"{}\"\n",
        rule.name(),
        line_hash(text)
    )
}

// ------------------------------------------------------------------------------------------------------ modes

/// Runs the scanner.
pub fn run(args: &[String]) -> ExitCode {
    match run_inner(args) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("public-ready: {error}");
            ExitCode::from(2)
        }
    }
}

const USAGE: &str = "usage: public-ready [--history <rev-range> [--report <private path>]] [--stdin] [--denylist <path>] [--suggest-allow]";

#[derive(Default)]
struct Options {
    history: Option<String>,
    stdin: bool,
    denylist: Option<String>,
    suggest: bool,
    report: Option<String>,
}

fn parse_args(args: &[String]) -> Result<Option<Options>, String> {
    let mut options = Options::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--history" => {
                let range = iter.next().ok_or("--history needs a revision range")?;
                if range.starts_with('-') {
                    return Err("--history needs a revision range, not an option".to_string());
                }
                options.history = Some(range.clone());
            }
            "--stdin" => options.stdin = true,
            "--denylist" => options.denylist = Some(iter.next().ok_or("--denylist needs a path")?.clone()),
            "--suggest-allow" => options.suggest = true,
            "--report" => options.report = Some(iter.next().ok_or("--report needs a path")?.clone()),
            "--help" | "-h" => {
                println!("{USAGE}\n\nrules: {}", Rule::ALL.map(Rule::name).join(", "));
                return Ok(None);
            }
            other => return Err(format!("unknown argument `{other}`\n{USAGE}")),
        }
    }
    if options.stdin && options.history.is_some() {
        return Err(format!("--stdin and --history exclude each other\n{USAGE}"));
    }
    if options.report.is_some() && options.history.is_none() {
        return Err(format!("--report goes with --history\n{USAGE}"));
    }
    Ok(Some(options))
}

fn run_inner(args: &[String]) -> Result<ExitCode, String> {
    let Some(options) = parse_args(args)? else {
        return Ok(ExitCode::SUCCESS);
    };
    let root = git_root()?;
    let policy = Policy::load(&root)?;
    let denylist = Denylist::configured(options.denylist.as_deref(), &root)?;
    if denylist.is_none() {
        eprintln!("public-ready: no denylist configured (set {DENYLIST_VAR}); private names are not checked");
    }
    let scanner = Scanner::new(&policy, denylist.as_ref());
    let mut suggestions: Vec<String> = Vec::new();
    let (findings, scanned) = if options.stdin {
        let mut bytes = Vec::new();
        std::io::stdin()
            .read_to_end(&mut bytes)
            .map_err(|e| format!("cannot read standard input: {e}"))?;
        let text = String::from_utf8_lossy(&bytes);
        let findings = stdin_findings(&scanner, &text, &mut suggestions);
        (findings, "standard input".to_string())
    } else if let Some(range) = &options.history {
        let (findings, commits) = scan_history(&root, range, &scanner, &mut suggestions)?;
        if let Some(path) = &options.report {
            let path = private_path(&root, path)?;
            let text = history_report(range, commits, &findings, denylist.is_some());
            write_private(&path, &text)?;
            eprintln!("public-ready: history report written ({} findings)", findings.len());
        }
        (findings, format!("{commits} commits"))
    } else {
        let (findings, files) = scan_tree(&root, &scanner, &mut suggestions)?;
        (findings, format!("{files} files"))
    };
    for finding in &findings {
        println!("{}", finding.display());
    }
    if options.suggest {
        suggestions.sort();
        suggestions.dedup();
        for entry in &suggestions {
            println!("\n{entry}");
        }
    }
    if findings.is_empty() {
        println!("public-ready: {scanned} scanned, no findings");
        Ok(ExitCode::SUCCESS)
    } else {
        eprintln!(
            "public-ready: {} findings in {scanned}; the text that matched is not printed",
            findings.len()
        );
        Ok(ExitCode::FAILURE)
    }
}

/// A report path must be private: absolute, and outside the repository (a report in the tree could be committed).
pub fn private_path(root: &Path, path: &str) -> Result<PathBuf, String> {
    let p = PathBuf::from(path);
    if !p.is_absolute() {
        return Err("--report needs an absolute path outside the repository".to_string());
    }
    let canon_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let parent = p.parent().ok_or("--report needs a file path")?;
    let canon_parent = parent
        .canonicalize()
        .map_err(|_| "the report's directory does not exist".to_string())?;
    if canon_parent.starts_with(&canon_root) || p.starts_with(root) {
        return Err("--report must be outside the repository".to_string());
    }
    Ok(p)
}

fn write_private(path: &Path, text: &str) -> Result<(), String> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|e| format!("cannot write the report: {e}"))?;
    file.write_all(text.as_bytes())
        .map_err(|e| format!("cannot write the report: {e}"))
}

/// The history report: per rule, the commits, files and lines that publishing the kept history would publish, and
/// the commit messages; never the text that matched. It ends with the owner's one open question.
pub fn history_report(range: &str, commits: usize, findings: &[Finding], denylist_checked: bool) -> String {
    use std::collections::BTreeSet;
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(out, "# History scan report\n");
    let _ = writeln!(
        out,
        "Range `{range}`: {commits} commits scanned, {} findings. A finding is a place (commit, file, line and rule); \
         the text that matched is never shown.\n",
        findings.len()
    );
    let _ = writeln!(
        out,
        "History is kept as it is, by the owner's decision of 2026-10-30: this report states exactly what publishing \
         the kept history would publish. Nothing here rewrites history or exports a fresh tree.\n"
    );
    if !denylist_checked {
        let _ = writeln!(
            out,
            "**The private denylist was not configured for this run: private names were not checked.**\n"
        );
    }
    let _ = writeln!(out, "## Summary by rule\n");
    let _ = writeln!(out, "| Rule | Findings | Commits | Files | In commit messages |");
    let _ = writeln!(out, "|---|---:|---:|---:|---:|");
    for rule in Rule::ALL {
        let of: Vec<&Finding> = findings.iter().filter(|f| f.rule == rule).collect();
        if of.is_empty() {
            continue;
        }
        let commits: BTreeSet<&str> = of.iter().filter_map(|f| f.commit.as_deref()).collect();
        let files: BTreeSet<&str> = of
            .iter()
            .filter(|f| f.path != "@message")
            .map(|f| f.path.as_str())
            .collect();
        let messages = of.iter().filter(|f| f.path == "@message").count();
        let _ = writeln!(
            out,
            "| `{}` | {} | {} | {} | {} |",
            rule.name(),
            of.len(),
            commits.len(),
            files.len(),
            messages
        );
    }
    let _ = writeln!(out, "\n## Findings\n");
    for rule in Rule::ALL {
        let of: Vec<&Finding> = findings.iter().filter(|f| f.rule == rule).collect();
        if of.is_empty() {
            continue;
        }
        let _ = writeln!(out, "### `{}`\n", rule.name());
        for f in of {
            let commit = f.commit.as_deref().unwrap_or("-");
            let short = &commit[..commit.len().min(12)];
            let _ = writeln!(out, "- `{short}` `{}:{}`", f.path, f.line);
        }
        let _ = writeln!(out);
    }
    let named: Vec<&Finding> = findings.iter().filter(|f| f.rule == Rule::Denylist).collect();
    let commits: BTreeSet<&str> = named.iter().filter_map(|f| f.commit.as_deref()).collect();
    let files: BTreeSet<&str> = named
        .iter()
        .filter(|f| f.path != "@message")
        .map(|f| f.path.as_str())
        .collect();
    let messages = named.iter().filter(|f| f.path == "@message").count();
    let _ = writeln!(out, "## The open question for the owner\n");
    let _ = writeln!(
        out,
        "{} lines, in {} commits, {} files and {} commit messages, name the private product (rule `denylist`). \
         Publishing the kept history publishes them. Two options:\n",
        named.len(),
        commits.len(),
        files.len(),
        messages
    );
    let _ = writeln!(out, "1. **Accept them**: the history is published as it is.");
    let _ = writeln!(
        out,
        "2. **A targeted rewrite** of those commits only, which the owner authorises separately; nothing here does it."
    );
    out
}

/// The root of the repository the working directory is in.
pub(crate) fn git_root() -> Result<PathBuf, String> {
    let output = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot start git: {e}"))?;
    if !output.status.success() {
        return Err("not inside a git repository".to_string());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(PathBuf::from(text.trim_end_matches(['\n', '\r'])))
}

fn git_output(root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot start git: {e}"))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(format!(
            "`git {}` failed: {}",
            args.first().copied().unwrap_or_default(),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

/// Findings in a piece of text that has no path: the lines of a pull-request body or of a card.
pub fn stdin_findings(scanner: &Scanner<'_>, text: &str, suggestions: &mut Vec<String>) -> Vec<Finding> {
    let lines: Vec<&str> = text.lines().collect();
    scanner
        .scan_text("<stdin>", text)
        .into_iter()
        .map(|(line, rule)| {
            suggestions.push(suggestion(
                rule,
                lines.get(line as usize - 1).copied().unwrap_or_default(),
            ));
            Finding {
                commit: None,
                path: "<stdin>".to_string(),
                line,
                rule,
            }
        })
        .collect()
}

/// Scans the files of the working tree: every tracked file and every untracked file that is not ignored.
fn scan_tree(
    root: &Path,
    scanner: &Scanner<'_>,
    suggestions: &mut Vec<String>,
) -> Result<(Vec<Finding>, usize), String> {
    let listing = git_output(root, &["ls-files", "-z", "--cached", "--others", "--exclude-standard"])?;
    let mut names: Vec<String> = listing
        .split(|b| *b == 0)
        .filter(|n| !n.is_empty())
        .map(|n| String::from_utf8_lossy(n).into_owned())
        .collect();
    names.sort();
    names.dedup();
    let mut findings = Vec::new();
    let mut scanned = 0;
    for name in &names {
        let full = root.join(name);
        let Ok(meta) = std::fs::symlink_metadata(&full) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        scanned += 1;
        for (line, rule) in scanner.check_path(name) {
            findings.push(Finding {
                commit: None,
                path: name.clone(),
                line,
                rule,
            });
        }
        let bytes = std::fs::read(&full).map_err(|e| format!("cannot read `{name}`: {e}"))?;
        if bytes.iter().take(4096).any(|b| *b == 0) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = text.lines().collect();
        for (line, rule) in scanner.scan_text(name, &text) {
            suggestions.push(suggestion(
                rule,
                lines.get(line as usize - 1).copied().unwrap_or_default(),
            ));
            findings.push(Finding {
                commit: None,
                path: name.clone(),
                line,
                rule,
            });
        }
    }
    Ok((findings, scanned))
}

/// Scans the commits of a range: their messages, and every line they added. `all` stands for every ref.
fn scan_history(
    root: &Path,
    range: &str,
    scanner: &Scanner<'_>,
    suggestions: &mut Vec<String>,
) -> Result<(Vec<Finding>, usize), String> {
    let range = if range == "all" { "--all" } else { range };
    let mut findings = Vec::new();
    // Messages: `<sha> NUL <message> 0x01`, one record per commit.
    let messages = git_output(
        root,
        &[
            "-c",
            "log.showSignature=false",
            "log",
            "--format=%H%x00%B%x01",
            range,
            "--",
        ],
    )?;
    let mut commits = 0;
    for record in messages.split(|b| *b == 1) {
        let text = String::from_utf8_lossy(record);
        let text = text.trim_start_matches('\n');
        let Some((sha, message)) = text.split_once('\0') else {
            continue;
        };
        commits += 1;
        let short = short_sha(sha);
        let lines: Vec<&str> = message.lines().collect();
        for (line, rule) in scanner.scan_text("@message", message) {
            suggestions.push(suggestion(
                rule,
                lines.get(line as usize - 1).copied().unwrap_or_default(),
            ));
            findings.push(Finding {
                commit: Some(short.clone()),
                path: "@message".to_string(),
                line,
                rule,
            });
        }
    }
    scan_patches(root, range, scanner, suggestions, &mut findings)?;
    Ok((findings, commits))
}

fn short_sha(sha: &str) -> String {
    sha.trim().chars().take(12).collect()
}

/// Streams `git log -p` for the range and scans the added lines of every file of every commit.
fn scan_patches(
    root: &Path,
    range: &str,
    scanner: &Scanner<'_>,
    suggestions: &mut Vec<String>,
    findings: &mut Vec<Finding>,
) -> Result<(), String> {
    let mut child = Command::new("git")
        .args([
            "-c",
            "core.quotepath=off",
            "-c",
            "log.showSignature=false",
            "-c",
            "diff.noprefix=false",
            "-c",
            "diff.mnemonicPrefix=false",
            "log",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--diff-filter=AMT",
            "--format=%x01%H",
            "-p",
            "-U0",
            range,
            "--",
        ])
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot start git: {e}"))?;
    let stdout = child.stdout.take().ok_or("cannot read the output of git")?;
    // Standard error is drained on its own thread, so a chatty git can never fill the pipe while this reads the patch.
    let stderr = child.stderr.take();
    let drain = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(mut stderr) = stderr {
            let _ = stderr.read_to_string(&mut text);
        }
        text
    });
    let mut reader = BufReader::new(stdout);
    let mut patch = PatchScan::new(scanner, findings, suggestions);
    let mut raw = Vec::new();
    loop {
        raw.clear();
        let read = reader
            .read_until(b'\n', &mut raw)
            .map_err(|e| format!("cannot read the output of git: {e}"))?;
        if read == 0 {
            break;
        }
        while matches!(raw.last(), Some(b'\n' | b'\r')) {
            raw.pop();
        }
        patch.feed(&String::from_utf8_lossy(&raw));
    }
    patch.finish();
    let status = child.wait().map_err(|e| format!("cannot wait for git: {e}"))?;
    let error = drain.join().unwrap_or_default();
    if !status.success() {
        return Err(format!("`git log` failed: {}", error.trim()));
    }
    Ok(())
}

/// The state of reading a patch stream: which commit, which file, which line of the new file.
struct PatchScan<'s, 'b> {
    scanner: &'s Scanner<'s>,
    findings: &'b mut Vec<Finding>,
    suggestions: &'b mut Vec<String>,
    commit: String,
    file: Option<PatchFile<'s>>,
    in_hunk: bool,
    next_line: u32,
}

struct PatchFile<'s> {
    path: String,
    scan: FileScan<'s>,
    texts: Vec<(u32, String)>,
}

impl<'s, 'b> PatchScan<'s, 'b> {
    fn new(scanner: &'s Scanner<'s>, findings: &'b mut Vec<Finding>, suggestions: &'b mut Vec<String>) -> Self {
        PatchScan {
            scanner,
            findings,
            suggestions,
            commit: String::new(),
            file: None,
            in_hunk: false,
            next_line: 0,
        }
    }

    fn feed(&mut self, line: &str) {
        if let Some(sha) = line.strip_prefix('\u{1}') {
            self.close_file();
            self.commit = short_sha(sha);
        } else if let Some(rest) = line.strip_prefix("diff --git ") {
            self.close_file();
            if let Some(path) = path_of_diff_header(rest) {
                for (n, rule) in self.scanner.check_path(&path) {
                    self.findings.push(Finding {
                        commit: Some(self.commit.clone()),
                        path: path.clone(),
                        line: n,
                        rule,
                    });
                }
                self.file = Some(PatchFile {
                    scan: self.scanner.file(&path),
                    path,
                    texts: Vec::new(),
                });
            }
            self.in_hunk = false;
        } else if line.starts_with("@@") {
            self.in_hunk = true;
            if let Some(file) = &mut self.file {
                file.scan.gap();
            }
            self.next_line = new_start_of_hunk(line).unwrap_or(1);
        } else if self.in_hunk
            && let Some(text) = line.strip_prefix('+')
        {
            if let Some(file) = &mut self.file {
                file.scan.line(self.next_line, text);
                file.texts.push((self.next_line, text.to_string()));
            }
            self.next_line += 1;
        }
    }

    fn close_file(&mut self) {
        let Some(file) = self.file.take() else { return };
        for (line, rule) in file.scan.finish() {
            let text = file
                .texts
                .iter()
                .find(|(n, _)| *n == line)
                .map(|(_, t)| t.as_str())
                .unwrap_or_default();
            self.suggestions.push(suggestion(rule, text));
            self.findings.push(Finding {
                commit: Some(self.commit.clone()),
                path: file.path.clone(),
                line,
                rule,
            });
        }
    }

    fn finish(mut self) {
        self.close_file();
    }
}

/// The path in `a/<path> b/<path>` (no renames, so both are the same), also when git quoted it.
fn path_of_diff_header(rest: &str) -> Option<String> {
    if let Some(quoted) = rest.strip_prefix('"') {
        let end = quoted.find("\" ")?;
        return Some(unquote(&quoted[..end]).strip_prefix("a/")?.to_string());
    }
    let len = rest.len().checked_sub(5)?;
    if len % 2 != 0 {
        return None;
    }
    let half = len / 2;
    rest.get(2..2 + half).map(str::to_string)
}

/// Undoes the C-style quoting git applies to unusual file names.
fn unquote(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

/// The first line of the new file in a hunk header `@@ -a,b +c,d @@`.
fn new_start_of_hunk(header: &str) -> Option<u32> {
    let plus = header.split_whitespace().find(|part| part.starts_with('+'))?;
    let start = plus[1..].split(',').next()?;
    let n: u32 = start.parse().ok()?;
    // A hunk that adds nothing names the line before it; an added line is the next one.
    let count: u32 = plus[1..].split(',').nth(1).and_then(|c| c.parse().ok()).unwrap_or(1);
    Some(if count == 0 { n + 1 } else { n })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Text assembled from pieces, so that this file holds no text that the rules match.
    fn join(parts: &[&str]) -> String {
        parts.concat()
    }

    fn scan(text: &str) -> Vec<Rule> {
        let policy = Policy::builtin();
        let scanner = Scanner::new(&policy, None);
        scanner
            .scan_text("notes.txt", text)
            .into_iter()
            .map(|(_, r)| r)
            .collect()
    }

    fn scan_with(policy: &Policy, path: &str, text: &str) -> Vec<(u32, Rule)> {
        Scanner::new(policy, None).scan_text(path, text)
    }

    #[test]
    fn public_ready_home_paths_of_any_length_are_found() {
        for name in ["a", "ab", "marguerite", "x1.y_z-w"] {
            let posix = join(&["cd /", "Users", "/", name, "/work"]);
            assert_eq!(scan(&posix), vec![Rule::HomePath], "{posix}");
            let linux = join(&["cd /", "home", "/", name, "/work"]);
            assert_eq!(scan(&linux), vec![Rule::HomePath], "{linux}");
            let windows = join(&["C:\\", "Users", "\\", name, "\\work"]);
            assert_eq!(scan(&windows), vec![Rule::HomePath], "{windows}");
            let escaped = join(&["C:\\\\", "Users", "\\\\", name, "\\\\work"]);
            assert_eq!(scan(&escaped), vec![Rule::HomePath], "{escaped}");
        }
    }

    #[test]
    fn public_ready_home_path_placeholders_and_non_paths_pass() {
        for name in ["user", "your-user", "example", "Example", "person", "owner"] {
            assert!(scan(&join(&["/", "Users", "/", name, "/work"])).is_empty(), "{name}");
            assert!(
                scan(&join(&["C:\\", "Users", "\\", name, "\\work"])).is_empty(),
                "{name}"
            );
        }
        assert!(scan(&join(&["see crates/ho", "me/models/ and the /home/ page"])).is_empty());
        assert!(scan(&join(&["/", "Users", "/", "$USER", "/work"])).is_empty());
    }

    #[test]
    fn public_ready_mac_addresses_are_found_except_documentation_ones() {
        assert_eq!(
            scan(&join(&["link ", "3c:22:fb", ":1a:2b:3c up"])),
            vec![Rule::MacAddress]
        );
        assert_eq!(scan(&join(&["3C-22-FB", "-1A-2B-3C"])), vec![Rule::MacAddress]);
        assert!(scan("00:00:00:00:00:00 ff:ff:ff:ff:ff:ff 00:00:5e:00:53:af").is_empty());
        assert!(
            scan("12:34:56:78:9a:bc:de:f0").is_empty(),
            "an eight-pair identifier is not a MAC address"
        );
    }

    #[test]
    fn public_ready_ipv4_outside_documentation_ranges_is_found() {
        let lan = join(&["host ", "192", ".168.", "1.20"]);
        assert_eq!(scan(&lan), vec![Rule::Ipv4]);
        assert_eq!(scan(&join(&["10", ".0.0.", "7:8080"])), vec![Rule::Ipv4]);
        assert_eq!(
            scan(&join(&["a 8.8", ".4.4."])),
            vec![Rule::Ipv4],
            "a sentence may end with the address"
        );
        for fine in [
            "127.0.0.1",
            "127.1.2.3",
            "0.0.0.0",
            "255.255.255.255",
            "255.255.255.0",
            "192.0.2.14",
            "198.51.100.9",
            "203.0.113.200",
        ] {
            assert!(scan(fine).is_empty(), "{fine}");
        }
        assert!(scan("version 1.2.3 and v1.2.3.4 and x86_64 and 1.2.3.4.5 and 01.02.03.04").is_empty());
    }

    /// A host name that is not documentation, assembled so that this file does not spell it.
    fn vendor() -> String {
        join(&["vendor", "-host", ".net"])
    }

    #[test]
    fn public_ready_email_outside_example_domains_is_found() {
        assert_eq!(
            scan(&join(&["mail ", "alice", "@", "corp-mail", ".net"])),
            vec![Rule::Email]
        );
        assert_eq!(scan(&join(&["a", "@", "box", ".local"])), vec![Rule::Email]);
        for fine in [
            "alice@example.com",
            "bob@mail.example.org",
            "carol@example.co.uk",
            "dave@host.test",
            "@scope/pkg@1.2.3",
            "user@host",
            "x@localhost",
        ] {
            assert!(scan(fine).is_empty(), "{fine}");
        }
    }

    #[test]
    fn public_ready_email_allowlist_takes_exact_addresses_and_domains() {
        let v = vendor();
        let policy = Policy::parse(&format!(
            "[emails]\nallow = [\"noreply@{v}\", \"@users.noreply.{v}\", \"git@{v}\"]\n"
        ))
        .expect("a valid policy");
        let ok = |text: &str| scan_with(&policy, "n.txt", text).is_empty();
        assert!(ok(&format!("Co-Authored-By: Bot <noreply@{v}>")));
        assert!(ok(&join(&["1+person", "@", "users.noreply.", &v])));
        assert!(ok(&format!("git@{v}:acme/demo.git")));
        assert!(!ok(&format!("other@{v}")));
    }

    #[test]
    fn public_ready_domains_in_urls_and_bare_names_are_found_outside_the_allowlist() {
        let v = vendor();
        let policy = Policy::parse(&format!("[domains]\nallow = [\"{v}\"]\n")).expect("a valid policy");
        let found = |path: &str, text: &str| {
            scan_with(&policy, path, text)
                .into_iter()
                .map(|(_, r)| r)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            found("n.md", &join(&["see https://", "intranet-wiki", ".corp.net", "/page"])),
            vec![Rule::Domain]
        );
        assert_eq!(
            found("n.md", &join(&["ssh ", "nas", ".local", " now"])),
            vec![Rule::Domain]
        );
        assert_eq!(
            found("n.md", &join(&["ssh://", "build", ".lan", "/x"])),
            vec![Rule::Domain]
        );
        assert_eq!(
            found("n.md", &join(&["note", ".dev", " is a host name"])),
            vec![Rule::Domain]
        );
        for fine in [
            format!("https://{v}/a"),
            format!("https://docs.{v}/a"),
            "https://example.com/a".to_string(),
            "https://a.example.org:8443/".to_string(),
            "http://localhost:8080/api".to_string(),
            "http://host-a:8080/api".to_string(),
            "https://{host}/api and https://${HOST}.net/api".to_string(),
            "see README.md, run.sh, main.rs, Node.js and foo.info".to_string(),
        ] {
            let hits = found("n.md", &fine);
            assert!(hits.is_empty(), "{fine}: {hits:?}");
        }
    }

    #[test]
    fn public_ready_bare_names_in_source_files_count_only_when_quoted() {
        let policy = Policy::builtin();
        let code = join(&[
            "let n = self.",
            "net",
            ".send(); // see api",
            ".corp.net",
            "\nlet h = \"db",
            ".corp.net",
            "\";\n",
        ]);
        let found = scan_with(&policy, "src/lib.rs", &code);
        assert_eq!(found, vec![(2, Rule::Domain)]);
    }

    #[test]
    fn public_ready_url_user_information_is_not_an_email_address() {
        let host = vendor();
        assert!(scan("https://user:token@example.com/x").is_empty());
        assert_eq!(scan(&join(&["https://bob@", &host, "/x"])), vec![Rule::Domain]);
        assert_eq!(
            scan(&join(&["https://bob:p", "w@", &host, "/x"])),
            vec![Rule::Domain, Rule::UrlCredentials]
        );
        assert_eq!(scan(&join(&["bob@", &host])), vec![Rule::Email]);
    }

    #[test]
    fn public_ready_credentials_in_urls_must_be_placeholders() {
        let host = join(&["git-host", ".io"]);
        let leak = join(&["clone https://", "robot:s3cr3tvalue", "@", &host, "/acme/demo"]);
        let rules = scan(&leak);
        assert!(
            rules.contains(&Rule::UrlCredentials) && rules.contains(&Rule::Domain),
            "{rules:?}"
        );
        for fine in [
            "https://user:token@example.com/x".to_string(),
            "https://user:password@github.invalid/x".to_string(),
            format!("https://x:${{TOKEN}}@{host}/x"),
            format!("https://x:{{token}}@{host}/x"),
            "https://bot:hunter2@localhost:8080/x".to_string(),
        ] {
            assert!(!scan(&fine).contains(&Rule::UrlCredentials), "{fine}");
        }
    }

    #[test]
    fn public_ready_private_key_blocks_need_a_body() {
        let body = "A".repeat(64);
        let header = join(&["-----BEGIN ", "OPENSSH PRIVATE KEY", "-----"]);
        let footer = join(&["-----END ", "OPENSSH PRIVATE KEY", "-----"]);
        let block = format!("{header}\n{body}\n{body}\n{footer}\n");
        let policy = Policy::builtin();
        assert_eq!(scan_with(&policy, "k.txt", &block), vec![(1, Rule::PrivateKey)]);
        let inline = format!("\"{header}\\n{body}{body}\\n{footer}\"");
        assert_eq!(scan_with(&policy, "k.json", &inline), vec![(1, Rule::PrivateKey)]);
        let mention = format!("The line {header} starts a key.\n{footer}\n");
        assert!(
            scan_with(&policy, "k.md", &mention).is_empty(),
            "a header alone is a mention, not a key"
        );
        let public = join(&["-----BEGIN ", "PUBLIC KEY", "-----\n"]) + &body + "\n" + &body + "\n";
        assert!(scan_with(&policy, "k.pub", &public).is_empty());
    }

    #[test]
    fn public_ready_provider_key_shapes_are_found() {
        let tokens = [
            join(&["gh", "p_", &"a1".repeat(18)]),
            join(&["github", "_pat_", &"Ab_9".repeat(14)]),
            join(&["s", "k-", "proj-", &"Xy9_".repeat(12)]),
            join(&["AK", "IA", "ABCDEFGHIJKLMNOP"]),
            join(&["xo", "xb-", "123456789012-abcdefghijklmnop"]),
            join(&["AI", "za", &"Qw3-".repeat(8), "Qw3"]),
            join(&[
                "ey",
                "J",
                "hbGciOiJIUzI1NiJ9.",
                "ey",
                "J",
                "zdWIiOiIxMjM0NTY3ODkwIn0.",
                "dBjftJeZ4CVPmB92K27uhbUJU1p1r",
            ]),
        ];
        for token in tokens {
            assert_eq!(
                scan(&format!("key = {token}")),
                vec![Rule::ProviderKey],
                "{}",
                token.len()
            );
        }
        assert!(scan("the risk-assessment-for-the-whole-deployment-pipeline-is-not-a-key-at-all").is_empty());
        assert!(scan("task-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").is_empty());
        assert!(scan("ghp_short and AKIAshort and sk-short").is_empty());
    }

    #[test]
    fn public_ready_uuids_pass_only_as_documentation_values() {
        let real = join(&["id ", "9b2f7c1e", "-4d3a-4b8e-", "a1c5-0f6e7d8c9b0a"]);
        assert_eq!(scan(&real), vec![Rule::Uuid]);
        assert!(scan("00000000-0000-0000-0000-000000000000 and F81D4FAE-7DEC-11D0-A765-00A0C91E6BF6").is_empty());
        assert!(
            scan("a 123e4567-e89b-12d3-a456-4266141740001 b").is_empty(),
            "a longer hex run is not a UUID"
        );
        let policy = Policy::parse(&format!("[uuids]\nallow = [\"{}\"]\n", &real[3..])).expect("a valid policy");
        assert!(scan_with(&policy, "n.txt", &real).is_empty());
    }

    #[test]
    fn public_ready_private_artifacts_follow_the_v1_suffix_and_directory_list() {
        for path in [
            ".env",
            ".env.local",
            "state/app.sqlite",
            "keys/id",
            "a/node_modules/x.js",
            "c.pem",
            "t.tgz",
            "x.log",
            "a/__pycache__/m.pyc",
        ] {
            assert!(is_private_artifact(path), "{path}");
        }
        for path in [
            ".env.example",
            "src/lib.rs",
            "docs/keyboard.md",
            "crates/kordlet-secrets/src/slots.rs",
        ] {
            assert!(!is_private_artifact(path), "{path}");
        }
    }

    #[test]
    fn public_ready_policy_switches_rules_per_path_and_allows_lines_by_hash() {
        let line = join(&["see ", "198", ".18.", "0.7 here"]);
        let text = format!("{line}\nsecond line\n");
        let policy = Policy::builtin();
        assert_eq!(scan_with(&policy, "docs/a.md", &text), vec![(1, Rule::Ipv4)]);
        let off = Policy::parse("[[off]]\nrule = \"ipv4\"\npaths = [\"docs/\", \"*.snap\"]\n").expect("valid");
        assert!(scan_with(&off, "docs/a.md", &text).is_empty());
        assert!(scan_with(&off, "x/y.snap", &text).is_empty());
        assert_eq!(scan_with(&off, "src/a.md", &text).len(), 1);
        let allow = Policy::parse(&format!(
            "[[allow]]\nrule = \"ipv4\"\nsha256 = \"{}\"\n",
            line_hash(&format!("   {line}  "))
        ))
        .expect("valid");
        assert!(
            scan_with(&allow, "any/where.md", &text).is_empty(),
            "the hash covers the trimmed line"
        );
        let other_rule = Policy::parse(&format!(
            "[[allow]]\nrule = \"uuid\"\nsha256 = \"{}\"\n",
            line_hash(&line)
        ))
        .expect("valid");
        assert_eq!(
            scan_with(&other_rule, "a.md", &text).len(),
            1,
            "an entry allows its own rule only"
        );
        let scoped = Policy::parse(&format!(
            "[[allow]]\nrule = \"ipv4\"\nsha256 = \"{}\"\npath = \"docs/**\"\n",
            line_hash(&line)
        ))
        .expect("valid");
        assert!(scan_with(&scoped, "docs/x/y.md", &text).is_empty());
        assert_eq!(scan_with(&scoped, "src/y.md", &text).len(), 1);
    }

    #[test]
    fn public_ready_policy_errors_name_the_problem() {
        for (text, needle) in [
            ("[rules]\nipv5 = false\n", "unknown rule"),
            ("[rules]\nuuid = \"no\"\n", "true or false"),
            ("[oops]\n", "unknown section"),
            ("[domains]\nallow = [1]\n", "only strings"),
            ("[[allow]]\nrule = \"uuid\"\nsha256 = \"abc\"\n", "64 hexadecimal"),
            ("[[off]]\nrule = \"uuid\"\npaths = []\nextra = 1\n", "unknown key"),
            ("not toml [", "not valid TOML"),
        ] {
            let error = Policy::parse(text).expect_err(text);
            assert!(error.contains(needle), "{text}: {error}");
        }
        assert!(
            Policy::parse("[rules]\nuuid = false\n")
                .expect("valid")
                .disabled
                .contains(&Rule::Uuid)
        );
    }

    #[test]
    fn public_ready_globs_match_segments_and_directories() {
        assert!(glob_match("docs/", "docs/a/b.md"));
        assert!(!glob_match("docs/", "mydocs/a.md"));
        assert!(glob_match("*.lock", "a/b/Cargo.lock"));
        assert!(glob_match("docs/*.md", "docs/a.md"));
        assert!(!glob_match("docs/*.md", "docs/x/a.md"));
        assert!(glob_match("docs/**", "docs/x/a.md"));
        assert!(glob_match("**/a.md", "a.md"));
        assert!(glob_match("**/a.md", "x/y/a.md"));
        assert!(glob_match("crates/*/src/lib.rs", "crates/k/src/lib.rs"));
        assert!(glob_match("a?c.txt", "abc.txt") && !glob_match("a?c.txt", "a/c.txt"));
    }

    #[test]
    fn public_ready_denylist_entries_match_names_words_and_rewrite() {
        let list = Denylist::parse("# comment\n\nZebraCorn\nword:ace => Neutral\nplanet nine => host-a\n");
        assert!(list.hits("the zebracorn project"));
        assert!(list.hits("an ACE of spades") && !list.hits("a place of peace"));
        assert!(list.hits("PLANET NINE is down"));
        assert!(!list.hits("nothing here"));
        assert_eq!(
            list.rewrite("Ace and ace, planet Nine; zebracorn"),
            "Neutral and Neutral, host-a; zebracorn"
        );
        let policy = Policy::builtin();
        let scanner = Scanner::new(&policy, Some(&list));
        assert_eq!(
            scanner.scan_text("a.txt", "x\nthe zebracorn\n"),
            vec![(2, Rule::Denylist)]
        );
        assert_eq!(scanner.check_path("docs/zebracorn-notes.md"), vec![(0, Rule::Denylist)]);
        assert!(scanner.check_path("docs/notes.md").is_empty());
    }

    #[test]
    fn public_ready_the_denylist_must_live_outside_the_repository() {
        let repo = crate::TempDir::new("pr-deny-repo");
        let outside = crate::TempDir::new("pr-deny-out");
        repo.write("deny.txt", "name\n");
        outside.write("deny.txt", "name\n");
        let error = Denylist::load(&repo.path().join("deny.txt"), repo.path()).expect_err("inside the repository");
        assert!(error.contains("inside the repository"), "{error}");
        assert!(Denylist::load(&outside.path().join("deny.txt"), repo.path()).is_ok());
        assert!(Denylist::load(&outside.path().join("missing.txt"), repo.path()).is_err());
    }

    #[test]
    fn public_ready_hunk_headers_and_diff_paths_parse() {
        assert_eq!(new_start_of_hunk("@@ -3,2 +10,4 @@ fn x()"), Some(10));
        assert_eq!(new_start_of_hunk("@@ -3 +7 @@"), Some(7));
        assert_eq!(new_start_of_hunk("@@ -3,2 +9,0 @@"), Some(10));
        assert_eq!(
            path_of_diff_header("a/src/lib.rs b/src/lib.rs").as_deref(),
            Some("src/lib.rs")
        );
        assert_eq!(
            path_of_diff_header("a/with space.md b/with space.md").as_deref(),
            Some("with space.md")
        );
        assert_eq!(
            path_of_diff_header("\"a/t\\tab.md\" \"b/t\\tab.md\"").as_deref(),
            Some("t\tab.md")
        );
    }

    #[test]
    fn public_ready_findings_print_places_never_text() {
        let finding = Finding {
            commit: Some("0123456789ab".to_string()),
            path: "src/a.rs".to_string(),
            line: 7,
            rule: Rule::Uuid,
        };
        assert_eq!(finding.display(), "0123456789ab:src/a.rs:7: uuid");
        let tree = Finding {
            commit: None,
            ..finding
        };
        assert_eq!(tree.display(), "src/a.rs:7: uuid");
        let planted = join(&["10", ".9.8.", "7"]);
        let suggested = suggestion(Rule::Ipv4, &planted);
        assert!(!suggested.contains(&planted) && suggested.contains(&line_hash(&planted)));
    }

    #[test]
    fn the_history_report_counts_places_never_text_and_ends_with_the_owners_question() {
        let finding = |commit: &str, path: &str, line: u32, rule: Rule| Finding {
            commit: Some(commit.to_string()),
            path: path.to_string(),
            line,
            rule,
        };
        let findings = vec![
            finding("aaaaaaaaaaaaaaaaaaaa", "docs/a.md", 3, Rule::Denylist),
            finding("aaaaaaaaaaaaaaaaaaaa", "@message", 1, Rule::Denylist),
            finding("bbbbbbbbbbbbbbbbbbbb", "src/b.rs", 9, Rule::Denylist),
            finding("bbbbbbbbbbbbbbbbbbbb", "src/b.rs", 10, Rule::Ipv4),
        ];
        let report = history_report("origin/main..HEAD", 7, &findings, true);
        assert!(report.contains("7 commits scanned, 4 findings"));
        assert!(report.contains("| `denylist` | 3 | 2 | 2 | 1 |"), "{report}");
        assert!(report.contains("| `ipv4` | 1 | 1 | 1 | 0 |"));
        assert!(
            report.contains("- `aaaaaaaaaaaa` `docs/a.md:3`"),
            "short commits and places"
        );
        assert!(
            report.contains("3 lines, in 2 commits, 2 files and 1 commit messages, name the private product"),
            "{report}"
        );
        assert!(report.contains("**Accept them**") && report.contains("**A targeted rewrite**"));
        assert!(
            report.trim_end().ends_with("nothing here does it."),
            "the question ends the report"
        );
        let unchecked = history_report("all", 0, &[], false);
        assert!(unchecked.contains("private names were not checked"));
    }

    #[test]
    fn the_report_goes_only_to_a_private_path_and_only_with_history() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(
            parse_args(&args(&["--report", "/tmp/r.md"])).is_err(),
            "only with --history"
        );
        let parsed = parse_args(&args(&["--history", "all", "--report", "/tmp/r.md"]))
            .unwrap()
            .unwrap();
        assert_eq!(parsed.report.as_deref(), Some("/tmp/r.md"));
        let base = std::env::temp_dir().join(format!("public-ready-report-{}", std::process::id()));
        let (repo, outside) = (base.join("repo"), base.join("outside"));
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        assert!(private_path(&repo, "relative.md").is_err());
        let inside = repo.join("report.md");
        assert!(
            private_path(&repo, &inside.to_string_lossy()).is_err(),
            "never inside the repository"
        );
        let fine = outside.join("report.md");
        assert_eq!(private_path(&repo, &fine.to_string_lossy()).unwrap(), fine);
        write_private(&fine, "x").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&fine).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(&base);
    }
}
