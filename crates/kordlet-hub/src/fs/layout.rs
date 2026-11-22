//! The hub-v1 on-disk layout and its primitives (R:agent-hub sections 4 and 5).
//!
//! Byte compatibility with the reference CLI comes from here:
//!
//! * [`Json`] keeps object keys in the order they were read or set, the way a Python `dict` does (an assignment to
//!   an existing key keeps its position; a duplicate key in a file keeps the first position and the last value);
//! * [`Json::pretty`] writes `json.dumps(value, ensure_ascii=False, indent=2)` and [`Json::compact_ascii`] the
//!   default `json.dumps(value)`, with Python's float spelling (`1e-05`, `1e+16`, `NaN`, `Infinity`);
//! * [`parse`] reads what `json.loads` reads (strict strings, `NaN`/`Infinity`, integers of any size);
//! * [`HubError`] prints what `str(error)` prints for the exceptions the reference reports (`[Errno 17] File exists:
//!   '<path>'`, `'key'`, the `ValueError` texts);
//! * [`write_json`] publishes a file the reference's way: an exclusive `.NAME.<hex>.tmp` beside it, flushed and
//!   synced, then renamed over the target (tried again when a concurrent replace of the same file on an SMB mount
//!   got in the way), and the temp file removed whatever happens;
//! * ids are `YYYYMMDDTHHMMSSffffffZ-<32 hex>` ([`event_id`]) and times `datetime.isoformat()` in UTC ([`now_iso`]).

use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A JSON value with ordered object keys and integers kept as written.
#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    /// An integer in canonical decimal form (any size, as Python reads it).
    Int(String),
    Float(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Obj),
}

/// A JSON object: keys in insertion order, each once.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Obj(pub Vec<(String, Json)>);

impl Obj {
    pub fn new() -> Obj {
        Obj(Vec::new())
    }

    pub fn get(&self, key: &str) -> Option<&Json> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    /// Sets a key: in place when it exists, at the end otherwise (Python `d[k] = v`).
    pub fn set(&mut self, key: &str, value: Json) {
        match self.0.iter_mut().find(|(k, _)| k == key) {
            Some(slot) => slot.1 = value,
            None => self.0.push((key.to_string(), value)),
        }
    }

    /// `dict.update(other)`.
    pub fn update(&mut self, other: &Obj) {
        for (k, v) in &other.0 {
            self.set(k, v.clone());
        }
    }

    pub fn contains(&self, key: &str) -> bool {
        self.get(key).is_some()
    }
}

/// Builds an object from pairs in order.
pub fn obj(pairs: Vec<(&str, Json)>) -> Json {
    let mut o = Obj::new();
    for (k, v) in pairs {
        o.set(k, v);
    }
    Json::Obj(o)
}

/// A string value.
pub fn s(text: &str) -> Json {
    Json::Str(text.to_string())
}

/// A string value, or `null` for `None`.
pub fn opt(text: Option<&str>) -> Json {
    text.map_or(Json::Null, s)
}

/// An integer value.
pub fn int(n: i64) -> Json {
    Json::Int(n.to_string())
}

/// A list of strings.
pub fn strs(items: &[String]) -> Json {
    Json::Arr(items.iter().map(|i| s(i)).collect())
}

impl Json {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_obj(&self) -> Option<&Obj> {
        match self {
            Json::Obj(o) => Some(o),
            _ => None,
        }
    }

    pub fn as_obj_mut(&mut self) -> Option<&mut Obj> {
        match self {
            Json::Obj(o) => Some(o),
            _ => None,
        }
    }

    /// Python `value[key]` on what JSON can hold: `KeyError` when missing, `TypeError` when not an object.
    pub fn at(&self, key: &str) -> Result<&Json, HubError> {
        match self {
            Json::Obj(o) => o.get(key).ok_or_else(|| HubError::Key(key.to_string())),
            Json::Arr(_) => Err(HubError::Type(
                "list indices must be integers or slices, not str".into(),
            )),
            Json::Str(_) => Err(HubError::Type("string indices must be integers, not 'str'".into())),
            other => Err(HubError::Type(format!(
                "'{}' object is not subscriptable",
                other.py_type()
            ))),
        }
    }

    /// Python's name of this value's type.
    pub fn py_type(&self) -> &'static str {
        match self {
            Json::Null => "NoneType",
            Json::Bool(_) => "bool",
            Json::Int(_) => "int",
            Json::Float(_) => "float",
            Json::Str(_) => "str",
            Json::Arr(_) => "list",
            Json::Obj(_) => "dict",
        }
    }

    /// Whether this is the string `text` (Python `value == text`).
    pub fn is(&self, text: &str) -> bool {
        self.as_str() == Some(text)
    }

    /// `json.dumps(self, ensure_ascii=False, indent=2)`.
    pub fn pretty(&self) -> String {
        let mut out = String::new();
        self.write_pretty(&mut out, 0);
        out
    }

    /// `json.dumps(self)`: `, ` and `: ` separators, non-ASCII escaped.
    pub fn compact_ascii(&self) -> String {
        let mut out = String::new();
        self.write_compact(&mut out);
        out
    }

    fn write_pretty(&self, out: &mut String, level: usize) {
        match self {
            Json::Arr(items) if !items.is_empty() => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    newline(out, level + 1);
                    item.write_pretty(out, level + 1);
                }
                newline(out, level);
                out.push(']');
            }
            Json::Obj(o) if !o.0.is_empty() => {
                out.push('{');
                for (i, (k, v)) in o.0.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    newline(out, level + 1);
                    escape(out, k, false);
                    out.push_str(": ");
                    v.write_pretty(out, level + 1);
                }
                newline(out, level);
                out.push('}');
            }
            other => other.write_scalar(out, false),
        }
    }

    fn write_compact(&self, out: &mut String) {
        match self {
            Json::Arr(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    item.write_compact(out);
                }
                out.push(']');
            }
            Json::Obj(o) => {
                out.push('{');
                for (i, (k, v)) in o.0.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    escape(out, k, true);
                    out.push_str(": ");
                    v.write_compact(out);
                }
                out.push('}');
            }
            other => other.write_scalar(out, true),
        }
    }

    fn write_scalar(&self, out: &mut String, ascii: bool) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(true) => out.push_str("true"),
            Json::Bool(false) => out.push_str("false"),
            Json::Int(n) => out.push_str(n),
            Json::Float(f) => out.push_str(&py_float(*f)),
            Json::Str(s) => escape(out, s, ascii),
            Json::Arr(_) => out.push_str("[]"),
            Json::Obj(_) => out.push_str("{}"),
        }
    }
}

fn newline(out: &mut String, level: usize) {
    out.push('\n');
    for _ in 0..level {
        out.push_str("  ");
    }
}

/// A string as Python's JSON encoder writes it.
fn escape(out: &mut String, text: &str, ascii: bool) {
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
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c if ascii && (c as u32) > 0x7e => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Python's `repr(float)`, as `json.dumps` spells a float.
pub fn py_float(f: f64) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    if f == 0.0 {
        return if f.is_sign_negative() {
            "-0.0".into()
        } else {
            "0.0".into()
        };
    }
    // Rust's `{:e}` is the shortest representation that reads back: `1.2345e-7`.
    let e = format!("{:e}", f.abs());
    let (mantissa, exp) = e.split_once('e').unwrap_or((&e, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let sign = if f < 0.0 { "-" } else { "" };
    if (-4..16).contains(&exp) {
        let body = if exp >= 0 {
            let point = (exp + 1) as usize;
            if digits.len() <= point {
                format!("{}{}.0", digits, "0".repeat(point - digits.len()))
            } else {
                format!("{}.{}", &digits[..point], &digits[point..])
            }
        } else {
            format!("0.{}{}", "0".repeat((-exp - 1) as usize), digits)
        };
        format!("{sign}{body}")
    } else {
        let (first, rest) = digits.split_at(1);
        let frac = if rest.is_empty() {
            String::new()
        } else {
            format!(".{rest}")
        };
        let esign = if exp < 0 { '-' } else { '+' };
        format!("{sign}{first}{frac}e{esign}{:02}", exp.abs())
    }
}

/// Why a document is not JSON, worded as `json.JSONDecodeError`.
#[derive(Debug, Clone, PartialEq)]
pub struct JsonError(pub String);

impl fmt::Display for JsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Reads JSON as `json.loads` does.
pub fn parse(text: &str) -> Result<Json, JsonError> {
    let chars: Vec<char> = text.chars().collect();
    let mut p = Parser { c: &chars, i: 0 };
    if chars.first() == Some(&'\u{feff}') {
        return Err(JsonError(
            "Unexpected UTF-8 BOM (decode using utf-8-sig): line 1 column 1 (char 0)".into(),
        ));
    }
    p.ws();
    let v = p.value()?;
    p.ws();
    if p.i < chars.len() {
        return Err(p.err("Extra data", p.i));
    }
    Ok(v)
}

struct Parser<'a> {
    c: &'a [char],
    i: usize,
}

impl Parser<'_> {
    fn err(&self, msg: &str, at: usize) -> JsonError {
        let before = &self.c[..at.min(self.c.len())];
        let line = before.iter().filter(|c| **c == '\n').count() + 1;
        let col = match before.iter().rposition(|c| *c == '\n') {
            Some(nl) => at - nl,
            None => at + 1,
        };
        JsonError(format!("{msg}: line {line} column {col} (char {at})"))
    }

    fn ws(&mut self) {
        while self.i < self.c.len() && matches!(self.c[self.i], ' ' | '\t' | '\n' | '\r') {
            self.i += 1;
        }
    }

    fn starts(&self, word: &str) -> bool {
        let w: Vec<char> = word.chars().collect();
        self.c.len() >= self.i + w.len() && self.c[self.i..self.i + w.len()] == w[..]
    }

    fn value(&mut self) -> Result<Json, JsonError> {
        let Some(&c) = self.c.get(self.i) else {
            return Err(self.err("Expecting value", self.i));
        };
        match c {
            '{' => self.object(),
            '[' => self.array(),
            '"' => self.string().map(Json::Str),
            'n' if self.starts("null") => {
                self.i += 4;
                Ok(Json::Null)
            }
            't' if self.starts("true") => {
                self.i += 4;
                Ok(Json::Bool(true))
            }
            'f' if self.starts("false") => {
                self.i += 5;
                Ok(Json::Bool(false))
            }
            'N' if self.starts("NaN") => {
                self.i += 3;
                Ok(Json::Float(f64::NAN))
            }
            'I' if self.starts("Infinity") => {
                self.i += 8;
                Ok(Json::Float(f64::INFINITY))
            }
            '-' if self.starts("-Infinity") => {
                self.i += 9;
                Ok(Json::Float(f64::NEG_INFINITY))
            }
            '-' | '0'..='9' => self.number(),
            _ => Err(self.err("Expecting value", self.i)),
        }
    }

    fn number(&mut self) -> Result<Json, JsonError> {
        let start = self.i;
        let digit = |p: &Self| p.c.get(p.i).is_some_and(char::is_ascii_digit);
        if self.c.get(self.i) == Some(&'-') {
            self.i += 1;
        }
        if !digit(self) {
            return Err(self.err("Expecting value", start));
        }
        if self.c[self.i] == '0' {
            self.i += 1;
        } else {
            while digit(self) {
                self.i += 1;
            }
        }
        let mut float = false;
        if self.c.get(self.i) == Some(&'.') && self.c.get(self.i + 1).is_some_and(char::is_ascii_digit) {
            float = true;
            self.i += 1;
            while digit(self) {
                self.i += 1;
            }
        }
        if matches!(self.c.get(self.i), Some('e' | 'E')) {
            let save = self.i;
            self.i += 1;
            if matches!(self.c.get(self.i), Some('+' | '-')) {
                self.i += 1;
            }
            if digit(self) {
                float = true;
                while digit(self) {
                    self.i += 1;
                }
            } else {
                self.i = save;
            }
        }
        let text: String = self.c[start..self.i].iter().collect();
        if float {
            Ok(Json::Float(text.parse().unwrap_or(f64::NAN)))
        } else {
            let canon = if text == "-0" { "0".to_string() } else { text };
            Ok(Json::Int(canon))
        }
    }

    fn string(&mut self) -> Result<String, JsonError> {
        let start = self.i;
        self.i += 1;
        let mut out = String::new();
        loop {
            let Some(&c) = self.c.get(self.i) else {
                return Err(self.err("Unterminated string starting at", start));
            };
            match c {
                '"' => {
                    self.i += 1;
                    return Ok(out);
                }
                '\\' => {
                    let Some(&e) = self.c.get(self.i + 1) else {
                        return Err(self.err("Unterminated string starting at", start));
                    };
                    let simple = match e {
                        '"' => Some('"'),
                        '\\' => Some('\\'),
                        '/' => Some('/'),
                        'b' => Some('\u{8}'),
                        'f' => Some('\u{c}'),
                        'n' => Some('\n'),
                        'r' => Some('\r'),
                        't' => Some('\t'),
                        _ => None,
                    };
                    if let Some(ch) = simple {
                        out.push(ch);
                        self.i += 2;
                        continue;
                    }
                    if e != 'u' {
                        return Err(self.err("Invalid \\escape", self.i));
                    }
                    let unit = self
                        .hex4(self.i + 2)
                        .ok_or_else(|| self.err("Invalid \\uXXXX escape", self.i))?;
                    self.i += 6;
                    let ch = if (0xd800..0xdc00).contains(&unit)
                        && self.c.get(self.i) == Some(&'\\')
                        && self.c.get(self.i + 1) == Some(&'u')
                        && let Some(low) = self.hex4(self.i + 2)
                        && (0xdc00..0xe000).contains(&low)
                    {
                        self.i += 6;
                        char::from_u32(0x10000 + ((unit - 0xd800) << 10) + (low - 0xdc00))
                    } else {
                        char::from_u32(unit)
                    };
                    out.push(ch.unwrap_or('\u{fffd}'));
                }
                c if (c as u32) < 0x20 => return Err(self.err("Invalid control character at", self.i)),
                c => {
                    out.push(c);
                    self.i += 1;
                }
            }
        }
    }

    fn hex4(&self, at: usize) -> Option<u32> {
        let h: String = self.c.get(at..at + 4)?.iter().collect();
        if h.len() == 4 && h.chars().all(|c| c.is_ascii_hexdigit()) {
            u32::from_str_radix(&h, 16).ok()
        } else {
            None
        }
    }

    fn array(&mut self) -> Result<Json, JsonError> {
        self.i += 1;
        let mut items = Vec::new();
        self.ws();
        if self.c.get(self.i) == Some(&']') {
            self.i += 1;
            return Ok(Json::Arr(items));
        }
        loop {
            self.ws();
            items.push(self.value()?);
            self.ws();
            match self.c.get(self.i) {
                Some(',') => self.i += 1,
                Some(']') => {
                    self.i += 1;
                    return Ok(Json::Arr(items));
                }
                _ => return Err(self.err("Expecting ',' delimiter", self.i)),
            }
        }
    }

    fn object(&mut self) -> Result<Json, JsonError> {
        self.i += 1;
        let mut o = Obj::new();
        self.ws();
        if self.c.get(self.i) == Some(&'}') {
            self.i += 1;
            return Ok(Json::Obj(o));
        }
        loop {
            self.ws();
            if self.c.get(self.i) != Some(&'"') {
                return Err(self.err("Expecting property name enclosed in double quotes", self.i));
            }
            let key = self.string()?;
            self.ws();
            if self.c.get(self.i) != Some(&':') {
                return Err(self.err("Expecting ':' delimiter", self.i));
            }
            self.i += 1;
            self.ws();
            let v = self.value()?;
            o.set(&key, v);
            self.ws();
            match self.c.get(self.i) {
                Some(',') => self.i += 1,
                Some('}') => {
                    self.i += 1;
                    return Ok(Json::Obj(o));
                }
                _ => return Err(self.err("Expecting ',' delimiter", self.i)),
            }
        }
    }
}

/// An error as the reference reports it: its text is Python's `str(error)`.
#[derive(Debug, Clone, PartialEq)]
pub enum HubError {
    /// `ValueError(text)`.
    Value(String),
    /// `KeyError(key)`: printed `'key'`.
    Key(String),
    /// `OSError`: `[Errno n] strerror: 'path'`.
    Os { errno: i32, strerror: String, path: String },
    /// `json.JSONDecodeError` (and `UnicodeDecodeError`).
    Decode(String),
    /// An exception the reference does not catch (`TypeError`, `AttributeError`): exit 1.
    Type(String),
    /// A lock is held: the error of `mkdir` plus who holds it (additive keys).
    Held {
        error: Box<HubError>,
        holder: Json,
        since: Json,
        stale: bool,
    },
}

impl fmt::Display for HubError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HubError::Value(t) | HubError::Decode(t) | HubError::Type(t) => f.write_str(t),
            HubError::Key(k) => write!(f, "{}", py_repr(k)),
            HubError::Os { errno, strerror, path } => write!(f, "[Errno {errno}] {strerror}: {}", py_repr(path)),
            HubError::Held { error, .. } => error.fmt(f),
        }
    }
}

impl HubError {
    pub fn value(text: impl Into<String>) -> HubError {
        HubError::Value(text.into())
    }

    /// An I/O error on `path`, worded as Python's `OSError`.
    pub fn io(e: &std::io::Error, path: &Path) -> HubError {
        let path = path.to_string_lossy().into_owned();
        match e.raw_os_error() {
            Some(errno) => {
                let text = std::io::Error::from_raw_os_error(errno).to_string();
                let strerror = text
                    .rsplit_once(" (os error")
                    .map_or(text.as_str(), |(s, _)| s)
                    .to_string();
                HubError::Os { errno, strerror, path }
            }
            None => HubError::Os {
                errno: 0,
                strerror: e.to_string(),
                path,
            },
        }
    }

    /// Whether this is `FileNotFoundError`.
    pub fn not_found(&self) -> bool {
        matches!(self, HubError::Os { errno: 2, .. })
    }

    /// Whether this is `FileExistsError`.
    pub fn exists(&self) -> bool {
        matches!(self, HubError::Os { errno: 17, .. })
    }
}

/// Python's `repr(str)` for the common cases: single quotes unless the text has one and no double quote.
pub fn py_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::new();
    out.push(quote);
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// The id grammar: `[A-Za-z0-9][A-Za-z0-9_.-]{0,159}`.
pub const ID_ERROR: &str = "IDs must contain only letters, numbers, dots, underscores or dashes";

/// Checks an id.
pub fn identifier(value: &str) -> Result<&str, HubError> {
    let mut chars = value.chars();
    let first = chars.next().is_some_and(|c| c.is_ascii_alphanumeric());
    let rest = chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    if first && rest && value.len() <= 160 {
        Ok(value)
    } else {
        Err(HubError::value(ID_ERROR))
    }
}

/// Checks a JSON value as an id (a non-string is not one).
pub fn identifier_json(value: &Json) -> Result<&str, HubError> {
    value
        .as_str()
        .ok_or_else(|| HubError::value(ID_ERROR))
        .and_then(identifier)
}

/// The current time in microseconds since the epoch.
pub fn now_us() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_micros()).unwrap_or(i64::MAX))
}

/// `datetime.fromtimestamp(us, timezone.utc).isoformat()`: `2026-11-14T10:20:30.123456+00:00`, the fraction left
/// out when it is zero.
pub fn iso(us: i64) -> String {
    let z = kordlet_types::time::rfc3339(kordlet_types::time::TsUs(us));
    let base = z.trim_end_matches('Z');
    let base = base.strip_suffix(".000000").unwrap_or(base);
    format!("{base}+00:00")
}

/// `now()` of the reference.
pub fn now_iso() -> String {
    iso(now_us())
}

/// `event_id()` of the reference: `YYYYMMDDTHHMMSSffffffZ-<32 hex>`.
pub fn event_id() -> String {
    let z = kordlet_types::time::rfc3339(kordlet_types::time::TsUs(now_us()));
    let digits: String = z.chars().filter(char::is_ascii_digit).collect();
    // YYYYMMDDHHMMSSffffff
    let (date, time) = digits.split_at(8.min(digits.len()));
    format!("{date}T{time}Z-{}", hex(16))
}

/// `n` random bytes as lowercase hex (`uuid.uuid4().hex` is 16).
pub fn hex(n: usize) -> String {
    let mut bytes = vec![0u8; n];
    random(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn random(buf: &mut [u8]) {
    #[cfg(unix)]
    {
        use std::io::Read;
        if let Ok(mut f) = std::fs::File::open("/dev/urandom")
            && f.read_exact(buf).is_ok()
        {
            return;
        }
    }
    // The standard library's hasher keys come from the system's random source.
    use std::hash::{BuildHasher, Hasher};
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    for chunk in buf.chunks_mut(8) {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        h.write_i64(now_us());
        h.write_u32(std::process::id());
        let v = h.finish().to_le_bytes();
        chunk.copy_from_slice(&v[..chunk.len()]);
    }
}

/// Parses `datetime.fromisoformat(text)` relative to now: the age in seconds. `Err` with Python's text when the
/// text is not an ISO time, or has no offset (an aware minus a naive time is a `TypeError`).
pub fn age_seconds(value: &Json, now: i64) -> Result<f64, HubError> {
    let Some(text) = value.as_str() else {
        return Err(HubError::Type("fromisoformat: argument must be str".into()));
    };
    match kordlet_types::time::parse_rfc3339(text) {
        Some(ts) => Ok((now - ts.0) as f64 / 1e6),
        None if kordlet_types::time::parse_rfc3339(&format!("{text}+00:00")).is_some() => Err(HubError::Type(
            "can't subtract offset-naive and offset-aware datetimes".into(),
        )),
        None => Err(HubError::value(format!("Invalid isoformat string: {}", py_repr(text)))),
    }
}

/// Python's `round(x)` for a float: to the nearest integer, halves to even.
pub fn py_round(x: f64) -> i64 {
    let r = x.round();
    let r = if (x - x.trunc()).abs() == 0.5 && (r as i64) % 2 != 0 {
        r - x.signum()
    } else {
        r
    };
    r as i64
}

/// `Path(root)` as Python normalises it: repeated and trailing slashes and `.` components dropped.
pub fn normalise_root(root: &str) -> String {
    let lead = if root.starts_with("//") && !root.starts_with("///") {
        "//"
    } else if root.starts_with('/') {
        "/"
    } else {
        ""
    };
    let parts: Vec<&str> = root.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    let joined = format!("{lead}{}", parts.join("/"));
    if joined.is_empty() { ".".into() } else { joined }
}

/// `read(path)` of the reference: three tries 50 ms apart on a decode error or a missing file, any other I/O error
/// at once.
pub fn read_json(path: &Path) -> Result<Json, HubError> {
    read_json_tries(path, 3)
}

/// One read, no retry (the indexer: an unreadable file is counted, not waited for).
pub fn read_json_once(path: &Path) -> Result<Json, HubError> {
    read_json_tries(path, 1)
}

fn read_json_tries(path: &Path, tries: u32) -> Result<Json, HubError> {
    let mut attempt = 0;
    loop {
        let result = match std::fs::read(path) {
            Ok(bytes) => match String::from_utf8(bytes) {
                Ok(text) => parse(&text).map_err(|e| HubError::Decode(e.0)),
                Err(e) => Err(HubError::Decode(format!(
                    "'utf-8' codec can't decode byte 0x{:02x} in position {}: invalid start byte",
                    e.as_bytes().get(e.utf8_error().valid_up_to()).copied().unwrap_or(0),
                    e.utf8_error().valid_up_to()
                ))),
            },
            Err(e) => Err(HubError::io(&e, path)),
        };
        match result {
            Err(e) if (matches!(e, HubError::Decode(_)) || e.not_found()) && attempt + 1 < tries => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(50));
            }
            other => return other,
        }
    }
}

/// Reads a text file (`Path.read_text`).
pub fn read_text(path: &Path) -> Result<String, HubError> {
    let bytes = std::fs::read(path).map_err(|e| HubError::io(&e, path))?;
    String::from_utf8(bytes).map_err(|e| {
        HubError::Decode(format!(
            "'utf-8' codec can't decode byte 0x{:02x} in position {}: invalid start byte",
            e.as_bytes().get(e.utf8_error().valid_up_to()).copied().unwrap_or(0),
            e.utf8_error().valid_up_to()
        ))
    })
}

thread_local! {
    static CANCEL: std::cell::RefCell<Option<std::sync::Arc<std::sync::atomic::AtomicBool>>> =
        const { std::cell::RefCell::new(None) };
}

/// Ties this thread's writes to a cancel flag: once it is set (the caller's bound ran out and it was told
/// "unavailable"), every later write, `mkdir` and lock wait on this thread fails instead of landing behind the
/// caller's back. A write already blocked in the file system cannot be stopped, as with the reference.
pub fn set_cancel(flag: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>) {
    CANCEL.with(|c| *c.borrow_mut() = flag);
}

/// `Err` when this thread's call was cancelled.
pub fn check_cancel() -> Result<(), HubError> {
    let cancelled = CANCEL.with(|c| {
        c.borrow()
            .as_ref()
            .is_some_and(|f| f.load(std::sync::atomic::Ordering::SeqCst))
    });
    if cancelled {
        Err(HubError::value("The call ran out of time and was cancelled"))
    } else {
        Ok(())
    }
}

/// `write(path, value)` of the reference: parents created, an exclusive `.NAME.<hex>.tmp` written with the pretty
/// JSON and a newline, flushed and synced, renamed over `path`; the temp file never left behind.
pub fn write_json(path: &Path, value: &Json) -> Result<(), HubError> {
    check_cancel()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| HubError::io(&e, parent))?;
    }
    write_json_in(path, value)
}

/// [`write_json`] into a folder that must already exist: no parent is created, so a write can never make a tree
/// where the share was (a share that went away fails the write instead).
pub fn write_json_in(path: &Path, value: &Json) -> Result<(), HubError> {
    check_cancel()?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp = path.with_file_name(format!(".{name}.{}.tmp", hex(16)));
    let result = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|e| HubError::io(&e, &temp))?;
        let mut text = value.pretty();
        text.push('\n');
        f.write_all(text.as_bytes())
            .and_then(|()| f.flush())
            .and_then(|()| kordlet_proc::fs::sync_file(&f))
            .map_err(|e| HubError::io(&e, &temp))?;
        drop(f);
        rename_over(&temp, path, |from, to| std::fs::rename(from, to))
    })();
    if temp.exists() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

/// How often [`rename_over`] tries; the waits between tries add up to 450 ms.
const RENAME_TRIES: u64 = 10;

/// Renames the temp file over `path`, trying again when a concurrent replace of the same file got in the way.
///
/// A rename over an existing file is atomic on a local disk and on a Linux CIFS mount, but the macOS SMB client
/// replaces in steps, so while other writers replace the same file (sessions of one agent refreshing its
/// registration at once) its rename fails now and then with `EEXIST`, `EBUSY` or `ENOENT`, although the temp file
/// is still there. The reference fails the verb then, before it publishes anything. Trying again is safe: every
/// file written this way is replaced whole and the last writer wins, and exclusion never relies on it (that is
/// `mkdir`). Any other error, or the temp file gone, ends at once.
fn rename_over(
    temp: &Path,
    path: &Path,
    mut rename: impl FnMut(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), HubError> {
    let mut attempt = 0;
    loop {
        match rename(temp, path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                let raced = raced_rename(&e) && temp.exists();
                attempt += 1;
                if !raced || attempt >= RENAME_TRIES {
                    return Err(HubError::io(&e, temp));
                }
                check_cancel()?;
                std::thread::sleep(Duration::from_millis(10 * attempt));
            }
        }
    }
}

/// Whether a failed rename is one a concurrent replace of the same file causes on the macOS SMB client ([`rename_over`]):
/// `EEXIST`, `EBUSY` or `ENOENT`, read as the kinds the standard library gives them, on Unix only. Elsewhere none is.
fn raced_rename(e: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    cfg!(unix)
        && matches!(
            e.kind(),
            ErrorKind::AlreadyExists | ErrorKind::ResourceBusy | ErrorKind::NotFound
        )
}

/// `Path.mkdir()` (no parents): `FileExistsError` when it exists.
pub fn mkdir(path: &Path) -> Result<(), HubError> {
    check_cancel()?;
    std::fs::create_dir(path).map_err(|e| HubError::io(&e, path))
}

/// The files `dir.glob("*.json")` lists, sorted: names ending in `.json` that do not start with a dot.
pub fn glob_json(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            (name.ends_with(".json") && !name.starts_with('.')).then(|| e.path())
        })
        .collect();
    out.sort();
    out
}

/// `path.stem`: the file name without its last suffix.
pub fn stem(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    match name.rsplit_once('.') {
        Some((base, _)) if !base.is_empty() => base.to_string(),
        _ => name,
    }
}

/// The sha256 of a resource name: its directory under `resources/`.
pub fn resource_dir(name: &str) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(name.as_bytes()))
}

/// `value["key"]` for reading known shapes: `null` when absent or not an object.
impl std::ops::Index<&str> for Json {
    type Output = Json;

    fn index(&self, key: &str) -> &Json {
        static NULL: Json = Json::Null;
        self.as_obj().and_then(|o| o.get(key)).unwrap_or(&NULL)
    }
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
    use super::*;

    #[test]
    fn json_is_written_and_read_the_way_python_does() {
        let v = parse(r#"{"b": 1, "a": [1, 2.5, {"x": null}], "c": {}, "d": [], "b": "é\n\u001f😀", "big": 123456789012345678901234567890}"#)
            .unwrap();
        assert_eq!(
            v.pretty(),
            "{\n  \"b\": \"é\\n\\u001f😀\",\n  \"a\": [\n    1,\n    2.5,\n    {\n      \"x\": null\n    }\n  ],\n  \"c\": {},\n  \"d\": [],\n  \"big\": 123456789012345678901234567890\n}",
            "key order kept, a duplicate keeps its first place and its last value"
        );
        assert_eq!(
            v.compact_ascii(),
            r#"{"b": "\u00e9\n\u001f\ud83d\ude00", "a": [1, 2.5, {"x": null}], "c": {}, "d": [], "big": 123456789012345678901234567890}"#
        );
        for (f, py) in [
            (1.0, "1.0"),
            (0.1, "0.1"),
            (1e-5, "1e-05"),
            (1e16, "1e+16"),
            (1e15, "1000000000000000.0"),
            (123.456, "123.456"),
            (-2.5e-7, "-2.5e-07"),
            (0.0001, "0.0001"),
            (1.2345678901234568e17, "1.2345678901234568e+17"),
        ] {
            assert_eq!(py_float(f), py, "{f}");
        }
        assert_eq!(parse("-0").unwrap(), Json::Int("0".into()));
        assert_eq!(parse("NaN").unwrap().pretty(), "NaN");
        for (bad, msg) in [
            ("", "Expecting value: line 1 column 1 (char 0)"),
            ("{\"a\" 1}", "Expecting ':' delimiter: line 1 column 6 (char 5)"),
            ("[1,]", "Expecting value: line 1 column 4 (char 3)"),
            ("{} x", "Extra data: line 1 column 4 (char 3)"),
            ("\"a\nb\"", "Invalid control character at: line 1 column 3 (char 2)"),
            (
                "{'a': 1}",
                "Expecting property name enclosed in double quotes: line 1 column 2 (char 1)",
            ),
        ] {
            assert_eq!(parse(bad).unwrap_err().0, msg, "{bad:?}");
        }
    }

    #[test]
    fn errors_ids_times_and_paths_read_as_python_prints_them() {
        let e = HubError::Os {
            errno: 17,
            strerror: "File exists".into(),
            path: "/hub/resources/ab".into(),
        };
        assert_eq!(e.to_string(), "[Errno 17] File exists: '/hub/resources/ab'");
        assert_eq!(HubError::Key("agent".into()).to_string(), "'agent'");
        assert_eq!(py_repr("it's"), "\"it's\"");
        assert!(identifier("macbook-0aeaa80c382c").is_ok());
        assert!(identifier(&"a".repeat(160)).is_ok());
        for bad in ["", "-a", "a/b", "a b", &"a".repeat(161)] {
            assert!(identifier(bad).is_err(), "{bad}");
        }
        assert_eq!(iso(1_794_609_384_864_234), "2026-11-13T22:36:24.864234+00:00");
        assert_eq!(
            iso(1_794_609_384_000_000),
            "2026-11-13T22:36:24+00:00",
            "no fraction at zero"
        );
        let id = event_id();
        assert_eq!(id.len(), 22 + 1 + 32);
        assert_eq!(&id[8..9], "T");
        assert_eq!(&id[21..23], "Z-");
        assert_eq!(normalise_root("/mnt//share/./AGENTS/"), "/mnt/share/AGENTS");
        assert_eq!(normalise_root(""), ".");
        assert_eq!(
            (py_round(2.5), py_round(3.5), py_round(-2.5), py_round(2.4)),
            (2, 4, -2, 2)
        );
        let now = 1_794_609_384_000_000;
        assert_eq!(age_seconds(&s("2026-11-13T22:36:14+00:00"), now).unwrap(), 10.0);
        assert!(matches!(
            age_seconds(&s("2026-11-13T22:36:14"), now),
            Err(HubError::Type(_))
        ));
        assert_eq!(
            age_seconds(&s("yesterday"), now).unwrap_err().to_string(),
            "Invalid isoformat string: 'yesterday'"
        );
        assert_eq!(stem(Path::new("/r/a.b.json")), "a.b");
    }

    #[test]
    fn a_write_publishes_the_whole_file_and_leaves_no_temp_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("deep/state.json");
        write_json(&path, &obj(vec![("status", s("queued")), ("owner", Json::Null)])).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\n  \"status\": \"queued\",\n  \"owner\": null\n}\n"
        );
        let left: Vec<_> = std::fs::read_dir(path.parent().unwrap()).unwrap().flatten().collect();
        assert_eq!(left.len(), 1);
        assert!(mkdir(&tmp.path().join("deep")).unwrap_err().exists());
        assert!(read_json(&tmp.path().join("missing.json")).unwrap_err().not_found());
    }

    // Unix errnos: only a Unix rename is tried again (`raced_rename`).
    #[cfg(unix)]
    #[test]
    fn a_rename_that_raced_another_replace_is_tried_again_and_any_other_failure_is_reported_at_once() {
        let tmp = tempfile::tempdir().unwrap();
        let temp = tmp.path().join(".a.json.1.tmp");
        let path = tmp.path().join("a.json");
        std::fs::write(&temp, "{}\n").unwrap();
        // EEXIST, EBUSY and ENOENT while the temp file is still there: tried again until the rename goes through.
        let mut failures = vec![17, 16, 2];
        let mut calls = 0;
        rename_over(&temp, &path, |from, to| {
            calls += 1;
            match failures.pop() {
                Some(errno) => Err(std::io::Error::from_raw_os_error(errno)),
                None => std::fs::rename(from, to),
            }
        })
        .unwrap();
        assert_eq!(calls, 4);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}\n");
        // A race that never ends: a bounded number of tries, then the reference's error on the temp file.
        std::fs::write(&temp, "{}\n").unwrap();
        let mut calls = 0;
        let err = rename_over(&temp, &path, |_, _| {
            calls += 1;
            Err(std::io::Error::from_raw_os_error(17))
        })
        .unwrap_err();
        assert_eq!(calls, RENAME_TRIES);
        assert!(err.exists());
        assert!(err.to_string().ends_with(&py_repr(&temp.to_string_lossy())));
        // Another error, or the temp file gone: reported at once.
        let mut calls = 0;
        let err = rename_over(&temp, &path, |_, _| {
            calls += 1;
            Err(std::io::Error::from_raw_os_error(13))
        })
        .unwrap_err();
        assert_eq!((calls, err.to_string().starts_with("[Errno 13]")), (1, true));
        std::fs::remove_file(&temp).unwrap();
        let mut calls = 0;
        let err = rename_over(&temp, &path, |from, to| {
            calls += 1;
            std::fs::rename(from, to)
        })
        .unwrap_err();
        assert_eq!((calls, err.not_found()), (1, true));
    }

    // SANDBOX-NETNS-REVIEW-02 (LOW): the raced errnos are read by kind, on Unix only, not as raw numbers that mean other
    // things elsewhere; a permission or other failure is never one.
    #[test]
    fn only_the_unix_kinds_of_a_raced_rename_are_tried_again() {
        use std::io::{Error, ErrorKind};
        for kind in [ErrorKind::AlreadyExists, ErrorKind::ResourceBusy, ErrorKind::NotFound] {
            assert_eq!(raced_rename(&Error::from(kind)), cfg!(unix), "{kind:?}");
        }
        for kind in [ErrorKind::PermissionDenied, ErrorKind::Other, ErrorKind::CrossesDevices] {
            assert!(!raced_rename(&Error::from(kind)), "{kind:?}");
        }
    }
}
