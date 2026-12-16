//! Synthetic v1 controller data directories for the tests: the v1 data shape, written by this test builder from a
//! recorded v1 schema. Example data only.
//!
//! The DDL in `../fixtures/v1/` (what v1's `Store` and controller modules run) and the four review results v1's
//! controller stored were recorded from v1 before its removal and cannot be regenerated. Rows are written with the
//! SQL of v1's `Store` (`put`, `event`, `set_setting`, `upsert_transcript`) or of the module that owns the table,
//! their JSON in the form Python's `json.dumps` gives, with real time and random ids and tokens made the way v1 makes
//! them.
//!
//! The tests of `kordlet-compat-v1` and of `kordlet-cli` include this file by path, so it names no SQLite crate: the
//! connection comes from `kordlet_journal::db::open` and values are written into the SQL as literals.
#![allow(dead_code)]

use std::cell::Cell;
use std::fmt::Write as _;
use std::path::Path;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use kordlet_journal::db::{self, Mode, Pragmas, Synchronous};
use serde_json::{Value, json};

/// v1's version, as its controller records it at start (`swarmhub.__version__`).
pub const V1_VERSION: &str = "0.1.0";

/// The DDL v1's `Store` runs whenever it opens a data directory. Recorded from v1; it cannot be regenerated now that v1
/// is gone.
const STORE_DDL: &str = include_str!("../fixtures/v1/store.sql");
/// The DDL v1's controller modules run at start. Recorded from v1; it cannot be regenerated now that v1 is gone.
const MODULES_DDL: &str = include_str!("../fixtures/v1/modules.sql");
/// The `(stage, status, result)` v1's `Controller.complete` stored for four reviews. Recorded from v1; they cannot be
/// regenerated now that v1 is gone.
const REVIEWS: &str = include_str!("../fixtures/v1/reviews.jsonl");

// ---- Python values and `json.dumps` -------------------------------------------------------------------------------

/// A JSON value as Python holds it: dictionaries keep their insertion order, integers and floats differ.
#[derive(Clone, Debug, PartialEq)]
pub enum Py {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    List(Vec<Py>),
    Dict(Vec<(String, Py)>),
}

/// Builds a [`Py`] like `serde_json::json!`, keeping key order. A value is one token tree: a literal, `null`, a name,
/// a `[...]` list, a `{...}` dictionary, or any other expression in parentheses.
macro_rules! py {
    (null) => {
        Py::Null
    };
    ([ $($v:tt),* $(,)? ]) => {
        Py::List(vec![$(py!($v)),*])
    };
    ({ $($k:literal : $v:tt),* $(,)? }) => {
        Py::Dict(vec![$(($k.to_string(), py!($v))),*])
    };
    ($e:expr) => {
        Py::from($e)
    };
}

impl From<&str> for Py {
    fn from(v: &str) -> Self {
        Py::Str(v.to_string())
    }
}
impl From<String> for Py {
    fn from(v: String) -> Self {
        Py::Str(v)
    }
}
impl From<&String> for Py {
    fn from(v: &String) -> Self {
        Py::Str(v.clone())
    }
}
impl From<bool> for Py {
    fn from(v: bool) -> Self {
        Py::Bool(v)
    }
}
impl From<i32> for Py {
    fn from(v: i32) -> Self {
        Py::Int(i64::from(v))
    }
}
impl From<i64> for Py {
    fn from(v: i64) -> Self {
        Py::Int(v)
    }
}
impl From<f64> for Py {
    fn from(v: f64) -> Self {
        Py::Float(v)
    }
}
impl From<Vec<Py>> for Py {
    fn from(v: Vec<Py>) -> Self {
        Py::List(v)
    }
}
impl<T: Into<Py>> From<Option<T>> for Py {
    fn from(v: Option<T>) -> Self {
        v.map_or(Py::Null, Into::into)
    }
}

impl Py {
    /// `d[key]` of a dictionary.
    pub fn get(&self, key: &str) -> Option<&Py> {
        match self {
            Py::Dict(items) => items.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// `d[key] = value`: an existing key keeps its place, a new one goes last (what `dict.update` does).
    pub fn set(&mut self, key: &str, value: impl Into<Py>) {
        let Py::Dict(items) = self else {
            panic!("set on a value that is not a dictionary")
        };
        let value = value.into();
        match items.iter_mut().find(|(k, _)| k == key) {
            Some((_, slot)) => *slot = value,
            None => items.push((key.to_string(), value)),
        }
    }

    /// `d.update(other)`.
    pub fn update(&mut self, other: Py) {
        let Py::Dict(items) = other else {
            panic!("update from a value that is not a dictionary")
        };
        for (k, v) in items {
            self.set(&k, v);
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Py::Str(s) => Some(s),
            _ => None,
        }
    }

    /// `json.dumps(value)` (`allow_nan=True`, Python's default) or `json.dumps(value, allow_nan=False)`.
    pub fn dumps(&self, allow_nan: bool) -> Result<String, String> {
        let mut out = String::new();
        self.write(&mut out, allow_nan)?;
        Ok(out)
    }

    fn write(&self, out: &mut String, allow_nan: bool) -> Result<(), String> {
        match self {
            Py::Null => out.push_str("null"),
            Py::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Py::Int(i) => {
                let _ = write!(out, "{i}");
            }
            Py::Float(f) => {
                if !f.is_finite() && !allow_nan {
                    return Err(format!("Out of range float values are not JSON compliant: {f}"));
                }
                out.push_str(&float_repr(*f));
            }
            Py::Str(s) => write_str(out, s),
            Py::List(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    item.write(out, allow_nan)?;
                }
                out.push(']');
            }
            Py::Dict(items) => {
                out.push('{');
                for (i, (k, v)) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    write_str(out, k);
                    out.push_str(": ");
                    v.write(out, allow_nan)?;
                }
                out.push('}');
            }
        }
        Ok(())
    }

    /// `json.loads(text)`, keeping key order.
    pub fn loads(text: &str) -> Result<Py, String> {
        let mut p = Parser {
            s: text.as_bytes(),
            i: 0,
        };
        let value = p.value()?;
        p.ws();
        if p.i != p.s.len() {
            return Err(format!("extra data at {}", p.i));
        }
        Ok(value)
    }
}

/// `repr(float)`: the shortest text that reads back as the same float, with Python's exponent form.
fn float_repr(f: f64) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    // Rust's `{:?}` and Python's `repr` agree on the digits and on when to switch to an exponent (below 1e-4, from
    // 1e16 up); Python writes the exponent with a sign and at least two digits.
    let text = format!("{f:?}");
    match text.split_once('e') {
        None => text,
        Some((mantissa, exp)) => {
            let (sign, digits) = exp.strip_prefix('-').map_or(('+', exp), |d| ('-', d));
            format!("{mantissa}e{sign}{digits:0>2}")
        }
    }
}

/// A JSON string as `json.dumps` writes it with `ensure_ascii=True`.
fn write_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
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
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
        }
    }
    out.push('"');
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
}

impl Parser<'_> {
    fn ws(&mut self) {
        while self.i < self.s.len() && matches!(self.s[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    fn eat(&mut self, word: &str) -> bool {
        if self.s[self.i..].starts_with(word.as_bytes()) {
            self.i += word.len();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, c: u8) -> Result<(), String> {
        self.ws();
        if self.s.get(self.i) == Some(&c) {
            self.i += 1;
            Ok(())
        } else {
            Err(format!("expected '{}' at {}", c as char, self.i))
        }
    }

    fn value(&mut self) -> Result<Py, String> {
        self.ws();
        let Some(&c) = self.s.get(self.i) else {
            return Err("unexpected end".into());
        };
        match c {
            b'{' => {
                self.i += 1;
                let mut items = Vec::new();
                self.ws();
                if self.eat("}") {
                    return Ok(Py::Dict(items));
                }
                loop {
                    self.ws();
                    let key = self.string()?;
                    self.expect(b':')?;
                    items.push((key, self.value()?));
                    self.ws();
                    if self.eat("}") {
                        return Ok(Py::Dict(items));
                    }
                    self.expect(b',')?;
                }
            }
            b'[' => {
                self.i += 1;
                let mut items = Vec::new();
                self.ws();
                if self.eat("]") {
                    return Ok(Py::List(items));
                }
                loop {
                    items.push(self.value()?);
                    self.ws();
                    if self.eat("]") {
                        return Ok(Py::List(items));
                    }
                    self.expect(b',')?;
                }
            }
            b'"' => Ok(Py::Str(self.string()?)),
            _ if self.eat("null") => Ok(Py::Null),
            _ if self.eat("true") => Ok(Py::Bool(true)),
            _ if self.eat("false") => Ok(Py::Bool(false)),
            _ if self.eat("NaN") => Ok(Py::Float(f64::NAN)),
            _ if self.eat("Infinity") => Ok(Py::Float(f64::INFINITY)),
            _ if self.eat("-Infinity") => Ok(Py::Float(f64::NEG_INFINITY)),
            _ => self.number(),
        }
    }

    fn number(&mut self) -> Result<Py, String> {
        let start = self.i;
        while self.i < self.s.len() && matches!(self.s[self.i], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9') {
            self.i += 1;
        }
        let text = std::str::from_utf8(&self.s[start..self.i]).map_err(|e| e.to_string())?;
        if text.contains(['.', 'e', 'E']) {
            text.parse().map(Py::Float).map_err(|_| format!("bad number {text:?}"))
        } else {
            text.parse().map(Py::Int).map_err(|_| format!("bad number {text:?}"))
        }
    }

    fn hex4(&mut self) -> Result<u32, String> {
        let digits = self.s.get(self.i..self.i + 4).ok_or("short \\u escape")?;
        self.i += 4;
        u32::from_str_radix(std::str::from_utf8(digits).map_err(|e| e.to_string())?, 16).map_err(|e| e.to_string())
    }

    fn string(&mut self) -> Result<String, String> {
        if self.s.get(self.i) != Some(&b'"') {
            return Err(format!("expected a string at {}", self.i));
        }
        self.i += 1;
        let mut out = String::new();
        loop {
            let start = self.i;
            while self.i < self.s.len() && !matches!(self.s[self.i], b'"' | b'\\') {
                self.i += 1;
            }
            out.push_str(std::str::from_utf8(&self.s[start..self.i]).map_err(|e| e.to_string())?);
            let Some(&c) = self.s.get(self.i) else {
                return Err("unterminated string".into());
            };
            self.i += 1;
            if c == b'"' {
                return Ok(out);
            }
            let Some(&e) = self.s.get(self.i) else {
                return Err("unterminated escape".into());
            };
            self.i += 1;
            match e {
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'/' => out.push('/'),
                b'b' => out.push('\u{8}'),
                b'f' => out.push('\u{c}'),
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                b'u' => {
                    let mut code = self.hex4()?;
                    if (0xD800..0xDC00).contains(&code) && self.eat("\\u") {
                        let low = self.hex4()?;
                        code = 0x10000 + ((code - 0xD800) << 10) + (low.wrapping_sub(0xDC00) & 0x3FF);
                    }
                    out.push(char::from_u32(code).unwrap_or('\u{FFFD}'));
                }
                other => return Err(format!("bad escape \\{}", other as char)),
            }
        }
    }
}

// ---- time, ids and tokens, as v1 makes them -----------------------------------------------------------------------

/// `time.time()`.
pub fn time() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after 1970")
        .as_secs_f64()
}

/// `swarmhub.store.now()`: `datetime.now(timezone.utc).isoformat()`.
pub fn now() -> String {
    let us = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after 1970")
        .as_micros();
    let us = i64::try_from(us).expect("a time in range");
    isoformat(us.div_euclid(1_000_000), us.rem_euclid(1_000_000))
}

/// `datetime.fromtimestamp(t, timezone.utc).isoformat()`: the microseconds are rounded half to even.
pub fn iso(t: f64) -> String {
    let mut secs = t.trunc();
    let mut us = ((t - secs) * 1e6).round_ties_even();
    if us >= 1e6 {
        us -= 1e6;
        secs += 1.0;
    } else if us < 0.0 {
        us += 1e6;
        secs -= 1.0;
    }
    isoformat(secs as i64, us as i64)
}

/// `datetime.isoformat()` of a UTC time: the fraction only when there are microseconds.
fn isoformat(secs: i64, us: i64) -> String {
    let (days, rest) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Days to a civil date (H. Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let mut out = format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    );
    if us != 0 {
        let _ = write!(out, ".{us:06}");
    }
    out.push_str("+00:00");
    out
}

/// `secrets.token_bytes(n)`. The standard library's randomly keyed hasher is the entropy: enough for test ids.
pub fn random_bytes(n: usize) -> Vec<u8> {
    use std::hash::{BuildHasher, Hasher, RandomState};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut out = Vec::with_capacity(n + 8);
    while out.len() < n {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
        h.write_u128(SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
        out.extend_from_slice(&h.finish().to_le_bytes());
    }
    out.truncate(n);
    out
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// `swarmhub.store.uid(prefix)`: the prefix and a version 4 UUID in hex.
pub fn uid(prefix: &str) -> String {
    let mut b = random_bytes(16);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!("{prefix}-{}", hex(&b))
}

/// `secrets.token_urlsafe(n)`: URL-safe base64 of `n` random bytes, without padding.
pub fn token_urlsafe(n: usize) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let bytes = random_bytes(n);
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let v = chunk
            .iter()
            .enumerate()
            .fold(0u32, |v, (i, b)| v | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..=chunk.len() {
            out.push(ALPHABET[((v >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

/// `hashlib.sha256(bytes).hexdigest()`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    kordlet_types::hash::sha256_hex(bytes)
}

// ---- v1's Store ---------------------------------------------------------------------------------------------------

/// A value bound into v1's SQL, written as a SQL literal.
#[derive(Clone, Debug)]
pub enum Lit {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl Lit {
    fn sql(&self) -> String {
        match self {
            Lit::Null => "NULL".into(),
            Lit::Int(i) => i.to_string(),
            Lit::Real(f) => {
                assert!(f.is_finite(), "SQLite stores no {f}");
                float_repr(*f)
            }
            Lit::Text(s) => {
                assert!(!s.contains('\0'), "a NUL in SQL text");
                format!("'{}'", s.replace('\'', "''"))
            }
            Lit::Blob(b) => format!("X'{}'", hex(b)),
        }
    }

    /// How Python's sqlite3 binds a value of a dictionary.
    fn of(value: &Py) -> Result<Lit, String> {
        Ok(match value {
            Py::Null => Lit::Null,
            Py::Bool(b) => Lit::Int(i64::from(*b)),
            Py::Int(i) => Lit::Int(*i),
            Py::Float(f) => Lit::Real(*f),
            Py::Str(s) => Lit::Text(s.clone()),
            other => return Err(format!("sqlite3 cannot bind {other:?}")),
        })
    }
}

impl From<&str> for Lit {
    fn from(v: &str) -> Self {
        Lit::Text(v.to_string())
    }
}
impl From<String> for Lit {
    fn from(v: String) -> Self {
        Lit::Text(v)
    }
}
impl From<&String> for Lit {
    fn from(v: &String) -> Self {
        Lit::Text(v.clone())
    }
}
impl From<i64> for Lit {
    fn from(v: i64) -> Self {
        Lit::Int(v)
    }
}
impl From<f64> for Lit {
    fn from(v: f64) -> Self {
        Lit::Real(v)
    }
}
impl From<Vec<u8>> for Lit {
    fn from(v: Vec<u8>) -> Self {
        Lit::Blob(v)
    }
}
impl From<Option<&str>> for Lit {
    fn from(v: Option<&str>) -> Self {
        v.map_or(Lit::Null, Lit::from)
    }
}

/// The arguments of one statement.
macro_rules! lits {
    ($($e:expr),* $(,)?) => {
        &[$(Lit::from($e)),*]
    };
}

/// v1's SQL with each `?` replaced by its argument.
fn bind(sql: &str, args: &[Lit]) -> String {
    let mut parts = sql.split('?');
    let mut out = parts.next().unwrap_or_default().to_string();
    let mut args = args.iter();
    for part in parts {
        out.push_str(&args.next().expect("an argument for every placeholder").sql());
        out.push_str(part);
    }
    assert!(args.next().is_none(), "more arguments than placeholders in {sql}");
    out
}

type Exec = Box<dyn Fn(&str) -> Result<(), String>>;
type QueryText = Box<dyn Fn(&str) -> Result<Option<String>, String>>;
type QueryInt = Box<dyn Fn(&str) -> Result<i64, String>>;

/// v1's `swarmhub.store.Store` on a data directory: it runs the Store's DDL when it opens, autocommits, and writes
/// with the same statements. Dropping it closes the database.
pub struct Store {
    exec: Exec,
    text: QueryText,
    int: QueryInt,
    seq: Cell<i64>,
}

/// The pragmas of the builder's connection. v1 uses `synchronous=FULL`; durability does not change what is written,
/// so the builder skips the full syncs.
fn pragmas() -> Pragmas {
    Pragmas {
        synchronous: Synchronous::Normal,
        fs_check: |_| Ok(kordlet_proc::FsKind::Local),
        ..Pragmas::default()
    }
}

impl Store {
    /// `Store(data_dir)`.
    pub fn open(data: &Path) -> Result<Store, String> {
        if !data.exists() {
            db::private_dir(data).map_err(|e| e.to_string())?;
        }
        let conn =
            Rc::new(db::open(&data.join("controller.sqlite3"), Mode::ReadWrite, pragmas()).map_err(|e| e.to_string())?);
        let c = Rc::clone(&conn);
        let exec: Exec = Box::new(move |sql: &str| c.execute_batch(sql).map_err(|e| format!("{e}: {sql}")));
        let c = Rc::clone(&conn);
        let text: QueryText = Box::new(move |sql: &str| {
            c.query_row(sql, [], |r| r.get::<_, Option<String>>(0))
                .map_err(|e| format!("{e}: {sql}"))
        });
        let int: QueryInt = Box::new(move |sql: &str| {
            conn.query_row(sql, [], |r| r.get::<_, i64>(0))
                .map_err(|e| format!("{e}: {sql}"))
        });
        let store = Store {
            exec,
            text,
            int,
            seq: Cell::new(0),
        };
        store.exec(STORE_DDL)?;
        store
            .seq
            .set(store.int("SELECT COALESCE(MAX(seq), 0) FROM transcript")?);
        Ok(store)
    }

    /// Runs statements as they are.
    pub fn exec(&self, sql: &str) -> Result<(), String> {
        (self.exec)(sql)
    }

    /// Runs one statement with its `?` arguments.
    pub fn execute(&self, sql: &str, args: &[Lit]) -> Result<(), String> {
        self.exec(&bind(sql, args))
    }

    /// The first column of the first row, or `None` when there is no row or it is NULL.
    pub fn text(&self, sql: &str) -> Result<Option<String>, String> {
        (self.text)(&format!("SELECT ({sql})"))
    }

    pub fn int(&self, sql: &str) -> Result<i64, String> {
        (self.int)(sql)
    }

    /// `with store.transaction():`.
    pub fn transaction<T>(&self, body: impl FnOnce(&Store) -> Result<T, String>) -> Result<T, String> {
        self.exec("BEGIN IMMEDIATE")?;
        match body(self) {
            Ok(value) => {
                self.exec("COMMIT")?;
                Ok(value)
            }
            Err(e) => {
                let _ = self.exec("ROLLBACK");
                Err(e)
            }
        }
    }

    /// `Store.put(table, data)`.
    pub fn put(&self, table: &str, data: &Py) -> Result<(), String> {
        assert!(["runs", "jobs", "workers", "messages", "nodes"].contains(&table));
        let mut names = vec!["id"];
        if matches!(table, "jobs" | "messages") {
            names.push("run_id");
        }
        if matches!(table, "runs" | "jobs") {
            names.push("status");
        }
        let mut values = names
            .iter()
            .map(|k| Lit::of(data.get(k).ok_or_else(|| format!("KeyError: {k}"))?))
            .collect::<Result<Vec<_>, String>>()?;
        values.push(Lit::Text(data.dumps(false)?));
        names.push("data");
        let sql = format!(
            "INSERT INTO {table} ({}) VALUES ({}) ON CONFLICT(id) DO UPDATE SET {}",
            names.join(","),
            vec!["?"; names.len()].join(","),
            names[1..]
                .iter()
                .map(|n| format!("{n}=excluded.{n}"))
                .collect::<Vec<_>>()
                .join(",")
        );
        self.execute(&sql, &values)
    }

    /// `Store.event(kind, data, run_id)`: the new event's id.
    pub fn event(&self, kind: &str, data: &Py, run_id: Option<&str>) -> Result<i64, String> {
        self.execute(
            "INSERT INTO events(run_id,kind,data,created_at) VALUES(?,?,?,?)",
            lits![run_id, kind, data.dumps(false)?, now()],
        )?;
        self.int("SELECT last_insert_rowid()")
    }

    /// `Store.set_setting(key, value)`.
    pub fn set_setting(&self, key: &str, value: &Py) -> Result<(), String> {
        self.execute(
            "INSERT INTO settings(key,data) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET data=excluded.data",
            lits![key, value.dumps(true)?],
        )
    }

    /// `Store.upsert_transcript(job_id, run_id, entries)`: every write gets a new global seq.
    pub fn upsert_transcript(&self, job_id: &str, run_id: &str, entries: &[Py]) -> Result<(), String> {
        for entry in entries {
            self.seq.set(self.seq.get() + 1);
            let mut value = entry.clone();
            value.set("seq", self.seq.get());
            value.set("job_id", job_id);
            value.set("run_id", run_id);
            let entry_id = entry.get("id").and_then(Py::as_str).ok_or("KeyError: id")?;
            self.execute(
                "INSERT INTO transcript(job_id,entry_id,run_id,seq,data) VALUES(?,?,?,?,?) \
                 ON CONFLICT(job_id,entry_id) DO UPDATE SET seq=excluded.seq,data=excluded.data",
                lits![job_id, entry_id, run_id, self.seq.get(), value.dumps(false)?],
            )?;
        }
        Ok(())
    }
}

/// What v1's controller writes when it starts on a data directory, with the modules the builders start
/// (`Controller`, `BoardManager`, `BrainstormManager`, `HubIntake`, `SessionHistory`, `AuthManager`), in v1's order.
fn controller(data: &Path) -> Result<Store, String> {
    let s = Store::open(data)?;
    db::private_dir(&data.join("artifacts")).map_err(|e| e.to_string())?;
    s.transaction(|s| s.event("controller.started", &py!({ "version": V1_VERSION }), None))?;
    s.transaction(|s| s.set_setting("history_worker_projects", &py!({})))?;
    s.exec(MODULES_DDL)?;
    s.execute(
        "INSERT OR IGNORE INTO auth_meta(id,value) VALUES('admin_user',?)",
        lits![random_bytes(32)],
    )?;
    Ok(s)
}

// ---- the P1-13 importer's data directories -----------------------------------------------------------------------

/// The finished steps of the second run: one per failure class the classifier knows.
fn failures() -> Vec<(String, String, Py)> {
    let rows = [
        (
            "test",
            "failed",
            py!({"ok": false, "error": "command_failed", "summary": "2 tests failed",
                 "data": {"commands": [{"returncode": 1}, {"returncode": 0}]}}),
        ),
        (
            "implement",
            "failed",
            py!({"ok": false, "error": "timeout", "summary": "Timed out", "data": {"duration_s": 3600.5}}),
        ),
        (
            "implement",
            "failed",
            py!({"ok": false, "error": "lease_expired", "summary": "Lease expired"}),
        ),
        (
            "implement",
            "failed",
            py!({"ok": false, "error": "agent_failed", "summary": "Stopped",
                 "data": {"failure": {"category": "quota", "reason": "quota",
                                      "message": "You hit your limit, resets 5pm"}}}),
        ),
        (
            "plan",
            "failed",
            py!({"ok": false, "error": "agent_failed",
                 "data": {"failure": {"category": "authentication", "reason": "authentication",
                                      "message": "Not logged in"}}}),
        ),
        (
            "implement",
            "failed",
            py!({"ok": false, "error": "disk_full", "summary": "No space left on device",
                 "data": {"failure": {"reason": "disk_full", "category": "runtime"}}}),
        ),
        (
            "merge",
            "failed",
            py!({"ok": false, "error": "cancelled", "summary": "Interrupted: cancelled"}),
        ),
        (
            "implement",
            "cancelled",
            py!({"ok": false, "error": "cancelled", "summary": "Cancelled by the owner"}),
        ),
        (
            "test",
            "failed",
            py!({"ok": false, "error": "checksum_mismatch", "summary": "Bundle checksum differs"}),
        ),
        (
            "implement",
            "failed",
            py!({"ok": false, "error": "dependency_merge_conflict", "summary": "Dependency merge conflict"}),
        ),
        (
            "implement",
            "failed",
            py!({"ok": false, "error": "agent_failed",
                 "data": {"failure": {"category": "provider", "provider_code": "overloaded_error",
                                      "message": "Overloaded"}}}),
        ),
        (
            "implement",
            "failed",
            py!({"ok": false, "error": "output_limit", "summary": "Too much output"}),
        ),
        (
            "implement",
            "failed",
            py!({"ok": false, "error": "agent_failed",
                 "data": {"failure": {"category": "network", "reason": "network",
                                      "message": "stream disconnected"}}}),
        ),
        (
            "plan",
            "failed",
            py!({"ok": false, "error": "invalid_plan", "summary": "Planner returned 0 tasks"}),
        ),
        (
            "implement",
            "failed",
            py!({"ok": false, "error": "process_start_failed", "summary": "Could not start"}),
        ),
        (
            "merge",
            "failed",
            py!({"ok": false, "error": "destination_changed",
                 "summary": "Destination changed; integrate and retest"}),
        ),
        (
            "deploy",
            "failed",
            py!({"ok": false, "error": "command_failed", "summary": "Health check failed"}),
        ),
        (
            "answer",
            "failed",
            py!({"ok": false, "error": "answer_generation_failed", "summary": "No answer"}),
        ),
        (
            "implement",
            "failed",
            py!({"ok": false, "error": "incomplete_agent_stream", "summary": "Stream ended"}),
        ),
    ];
    rows.into_iter()
        .map(|(stage, status, result)| (stage.to_string(), status.to_string(), result))
        .collect()
}

/// A rejection, an approval, an unreadable verdict and a worker's invalid evidence, as v1's controller stored them
/// (recorded from v1: a scratch controller driven through plan, implement, test and review).
fn reviews() -> Result<Vec<(String, String, Py)>, String> {
    REVIEWS
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| match Py::loads(line)? {
            Py::List(mut items) if items.len() == 3 => {
                let result = items.pop().unwrap_or(Py::Null);
                let status = items.pop().and_then(|s| s.as_str().map(str::to_string));
                let stage = items.pop().and_then(|s| s.as_str().map(str::to_string));
                Ok((stage.ok_or("a stage")?, status.ok_or("a status")?, result))
            }
            other => Err(format!("not a review: {other:?}")),
        })
        .collect()
}

/// Two runs, a planned step, a running one (unless `running` is false) holding a lease valid for 90 seconds, a
/// finished step per failure class and per stored review, workers, a node, messages, settings (one holding a NaN),
/// a row in every module table, transcript entries and an artifact. `secret` is written into a result, a message and
/// an event. Returns what it built, as the importer tests read it.
pub fn build(data: &Path, secret: Option<&str>, running: bool) -> Result<Value, String> {
    std::fs::create_dir_all(data).map_err(|e| e.to_string())?;
    let secret = secret.filter(|s| !s.is_empty());
    let s = controller(data)?;
    let stamp = time();
    let mut info = json!({"jobs": 0, "events": 0});
    let mut failures = failures();
    failures.extend(reviews()?);
    let (run_id, plan_id) = s.transaction(|s| build_rows(s, stamp, secret, running, &failures, &mut info))?;
    info["run_id"] = json!(run_id);
    info["plan_job"] = json!(plan_id);
    s.upsert_transcript(
        &plan_id,
        &run_id,
        &[
            py!({"id": "e1", "kind": "message", "status": "done", "text": "Planning"}),
            py!({"id": "e2", "kind": "tool", "status": "done", "tool": {"name": "Edit"}}),
        ],
    )?;
    s.upsert_transcript(
        &plan_id,
        &run_id,
        &[py!({"id": "e1", "kind": "message", "status": "done", "text": "Planned"})],
    )?;
    let artifacts = data.join("artifacts");
    std::fs::create_dir_all(&artifacts).map_err(|e| e.to_string())?;
    std::fs::write(
        artifacts.join("artifact-1.bundle"),
        b"example bundle bytes\n".repeat(10),
    )
    .map_err(|e| e.to_string())?;
    std::fs::write(
        artifacts.join("artifact-1.json"),
        py!({"id": "artifact-1", "kind": "bundle"}).dumps(true)?,
    )
    .map_err(|e| e.to_string())?;
    info["events"] = json!(s.int("SELECT COUNT(*) FROM events")?);
    Ok(info)
}

/// The rows `build` writes in its one transaction. `info` gets the running job, the number of jobs and the id of the
/// event that carries the secret; returns the first run and its plan job.
fn build_rows(
    s: &Store,
    stamp: f64,
    secret: Option<&str>,
    running: bool,
    failures: &[(String, String, Py)],
    info: &mut Value,
) -> Result<(String, String), String> {
    let mut jobs = 0;
    let run_id = uid("run");
    let done_id = uid("run");
    s.put(
        "runs",
        &py!({"id": (&run_id), "project": "demo", "idea": "Add a feature", "source": "owner",
              "status": "implementing", "summary": "", "cycle": 1, "brain_harness": "codex",
              "ci_autofix": false, "terminal_permissions": {"merge": false, "deploy": false},
              "created_at": (now()), "updated_at": (now()), "metrics": {"dispatch_latency_ms": 1250.5}}),
    )?;
    s.put(
        "runs",
        &py!({"id": (&done_id), "project": "acme/demo", "idea": "Fix a bug", "source": "owner",
              "status": "completed", "summary": "Done", "cycle": 2, "created_at": (now()),
              "updated_at": (now()), "observed_cost_usd": (0.1 + 0.2)}),
    )?;
    s.event("run.created", &py!({"project": "demo"}), Some(&run_id))?;
    s.event("run.created", &py!({"project": "acme/demo"}), Some(&done_id))?;
    let plan_id = uid("job");
    let summary = secret.map_or_else(String::new, |x| format!("planned with {x}"));
    s.put(
        "jobs",
        &py!({"id": (&plan_id), "run_id": (&run_id), "project": "demo", "stage": "plan", "title": "Plan",
              "prompt": "Plan it", "harness": "codex", "status": "succeeded", "depends_on": [],
              "attempt": 1, "max_attempts": 3, "created_at": (now()), "started_at": (now()),
              "completed_at": (now()), "lease_token": (token_urlsafe(32)), "lease_until": (stamp - 30.25),
              "result": {"ok": true, "summary": summary,
                         "data": {"tasks": [{"id": "t1", "title": "Do it"}]}},
              "attempt_history": [{"attempt": 1, "worker_id": "worker-1", "status": "succeeded"}]}),
    )?;
    s.event("job.queued", &py!({"job_id": (&plan_id)}), Some(&run_id))?;
    s.event(
        "job.started",
        &py!({"job_id": (&plan_id), "worker_id": "worker-1"}),
        Some(&run_id),
    )?;
    s.event("job.succeeded", &py!({"job_id": (&plan_id)}), Some(&run_id))?;
    s.event("plan.accepted", &py!({"tasks": 1}), Some(&run_id))?;
    jobs += 1;
    if running {
        let live_id = uid("job");
        s.put(
            "jobs",
            &py!({"id": (&live_id), "run_id": (&run_id), "project": "demo", "stage": "implement",
                  "title": "Do it", "prompt": "Write the code", "harness": "claude", "status": "running",
                  "depends_on": [(&plan_id)], "attempt": 1, "max_attempts": 3, "worker_id": "worker-1",
                  "machine": "host-a", "lease_token": (token_urlsafe(32)),
                  "lease_until": (stamp + 90.123456), "started_at": (now()), "created_at": (now()),
                  "limits": {"timeout_s": 3600}, "attempt_history": []}),
        )?;
        s.event(
            "job.started",
            &py!({"job_id": (&live_id), "worker_id": "worker-1"}),
            Some(&run_id),
        )?;
        info["running_job"] = json!(live_id);
        jobs += 1;
    }
    for (stage, status, result) in failures {
        let job_id = uid("job");
        s.put(
            "jobs",
            &py!({"id": (&job_id), "run_id": (&done_id), "project": "acme/demo", "stage": stage,
                  "title": stage, "prompt": "p", "harness": "codex", "status": status, "depends_on": [],
                  "attempt": 1, "max_attempts": 3, "created_at": (now()), "completed_at": (now()),
                  "result": (result.clone()), "lease_token": null, "lease_until": (stamp - 600.0)}),
        )?;
        let kind = match status.as_str() {
            "failed" => "job.failed",
            "succeeded" => "job.succeeded",
            "cancelled" => "job.cancel_acknowledged",
            other => return Err(format!("KeyError: {other}")),
        };
        s.event(kind, &py!({"job_id": (&job_id)}), Some(&done_id))?;
        jobs += 1;
    }
    s.put(
        "jobs",
        &py!({"id": (uid("job")), "run_id": (&done_id), "project": "acme/demo", "stage": "review",
              "title": "Queued", "prompt": "p", "harness": "codex", "status": "queued", "depends_on": [],
              "attempt": 0, "max_attempts": 3, "created_at": (now())}),
    )?;
    jobs += 1;
    s.put(
        "workers",
        &py!({"id": "worker-1", "machine": "host-a", "harnesses": ["codex", "claude"],
              "projects": ["demo", "acme/demo"], "capacity": 2, "capabilities": ["git"],
              "version": "0.1.0", "last_seen": stamp, "registered_at": (now())}),
    )?;
    s.put(
        "workers",
        &py!({"id": "worker-2", "machine": "host-b", "harnesses": ["codex"], "projects": ["demo"],
              "capacity": 1, "last_seen": (stamp - 3600.5), "registered_at": (now())}),
    )?;
    s.put(
        "nodes",
        &py!({"id": "worker-1", "machine": "host-a", "projects": ["demo"], "enabled": true,
              "revoked": false, "credential_hash": (sha256_hex(&random_bytes(16))),
              "created_at": (now()), "created_by": "owner",
              "execution_profiles": {"codex": {"permission_mode": "read_only"}}}),
    )?;
    for i in 0..12 {
        let worker = if i % 3 != 0 { "worker-1" } else { "worker-2" };
        s.event(
            "worker.registered",
            &py!({"worker_id": worker, "machine": "host-a"}),
            None,
        )?;
    }
    let text = format!("Please hurry{}", secret.map_or_else(String::new, |x| format!(" {x}")));
    s.put(
        "messages",
        &py!({"id": (uid("msg")), "run_id": (&run_id), "role": "user", "text": text,
              "created_at": (now()), "status": "answered", "source": "agent"}),
    )?;
    s.put(
        "messages",
        &py!({"id": (uid("msg")), "run_id": (&run_id), "role": "assistant", "text": "On it",
              "created_at": (now()), "status": "answered", "source": "agent"}),
    )?;
    let mut payload = py!({"job_id": (&plan_id), "note": "deploying"});
    if let Some(x) = secret {
        payload.set("note", format!("deploying with {x}"));
    }
    info["secret_event_id"] = json!(s.event("worker.progress", &payload, Some(&run_id))?);
    s.set_setting("paused", &py!(false))?;
    s.set_setting(&format!("recovery:{done_id}"), &py!({"history": [], "waiting": {}}))?;
    s.set_setting(
        "execution_defaults",
        &py!({"codex": {"permission_mode": "full_access"}}),
    )?;
    s.set_setting("accounts:worker-1", &py!({"codex": {"observed_at": stamp}}))?;
    s.set_setting("custom:thing", &py!({"ratio": (f64::NAN), "ok": true}))?;
    s.execute(
        "INSERT INTO submissions(key,run_id,digest) VALUES(?,?,?)",
        lits!["submit-key-1", &run_id, sha256_hex(b"body")],
    )?;
    let card_id = uid("card");
    let card = py!({"id": (&card_id), "project": "demo", "title": "Add a feature", "lane": "doing",
                    "revision": 3, "run_id": (&run_id), "run_history": [{"run_id": (&run_id), "at": (now())}],
                    "created_at": (now()), "updated_at": (now())});
    s.execute(
        "INSERT INTO board_cards(id,project,data) VALUES(?,?,?)",
        lits![&card_id, "demo", card.dumps(true)?],
    )?;
    s.execute(
        "INSERT INTO board_submissions(id,card_id,digest) VALUES(?,?,?)",
        lits!["card-key-1", &card_id, sha256_hex(b"card")],
    )?;
    let draft_id = uid("draft");
    let draft = py!({"id": (&draft_id), "project": "demo", "title": "Ideas", "status": "thinking",
                     "revision": 1, "messages": [], "created_at": (now()), "updated_at": (now())});
    s.execute(
        "INSERT INTO brainstorm_drafts(id,project,data) VALUES(?,?,?)",
        lits![&draft_id, "demo", draft.dumps(true)?],
    )?;
    s.execute(
        "INSERT INTO brainstorm_requests(id,digest,data) VALUES(?,?,?)",
        lits![
            "bs-key-1",
            sha256_hex(b"bs"),
            py!({"draft_id": (&draft_id)}).dumps(true)?
        ],
    )?;
    s.execute(
        "INSERT INTO hub_intake_origins(task_id,card_id,project,source_updated_at,fingerprint,imported_at) \
         VALUES(?,?,?,?,?,?)",
        lits!["task-1", &card_id, "demo", now(), "f".repeat(64), now()],
    )?;
    s.execute(
        "INSERT INTO session_history_imports(session_key,project,card_id,run_id,updated_at,source_identity) \
         VALUES(?,?,?,?,?,?)",
        lits!["session-1", "demo", &card_id, &done_id, now(), "identity-1"],
    )?;
    s.execute(
        "INSERT INTO auth_credentials(id,name,public_key,sign_count,created_at,last_used_at) VALUES(?,?,?,?,?,?)",
        lits![
            "cred-1",
            "laptop",
            (0..77u8).collect::<Vec<u8>>(),
            4i64,
            now(),
            None::<&str>
        ],
    )?;
    s.execute(
        "INSERT INTO auth_sessions(id,token_hash,credential_id,created,last_seen,expires,revoked) \
         VALUES(?,?,?,?,?,?,?)",
        lits![
            "sess-1",
            "a".repeat(64),
            "cred-1",
            stamp,
            stamp + 1.5,
            stamp + 86400.25,
            0i64
        ],
    )?;
    info["jobs"] = json!(jobs);
    Ok((run_id, plan_id))
}

/// The shape an older v1 release wrote: only the Store's tables and an older module table, rows without the fields
/// later releases added.
pub fn old(data: &Path) -> Result<Value, String> {
    std::fs::create_dir_all(data).map_err(|e| e.to_string())?;
    let s = Store::open(data)?;
    let run_id = s.transaction(|s| {
        s.exec(
            "CREATE TABLE IF NOT EXISTS session_history_imports(
            session_key TEXT PRIMARY KEY,project TEXT NOT NULL,card_id TEXT NOT NULL,
            run_id TEXT NOT NULL,updated_at TEXT NOT NULL)",
        )?;
        let run_id = uid("run");
        s.put(
            "runs",
            &py!({"id": (&run_id), "project": "demo", "idea": "Old run", "status": "completed",
                  "created_at": (now())}),
        )?;
        s.put(
            "jobs",
            &py!({"id": (uid("job")), "run_id": (&run_id), "stage": "implement", "status": "succeeded",
                  "result": {"ok": true}}),
        )?;
        s.put(
            "workers",
            &py!({"id": "worker-1", "machine": "host-a", "last_seen": (time())}),
        )?;
        s.event("run.created", &py!({}), Some(&run_id))?;
        s.event(
            "worker.registered",
            &py!({"worker_id": "worker-1", "machine": "host-a"}),
            None,
        )?;
        s.execute(
            "INSERT INTO session_history_imports VALUES(?,?,?,?,?)",
            lits!["s-1", "demo", "card-1", &run_id, now()],
        )?;
        Ok(run_id)
    })?;
    Ok(json!({ "run_id": run_id }))
}

/// What v1's controller does next on a data directory: the running job finishes, the owner pauses (a setting
/// and an event that does not name it), a setting changes without an event, and a transcript entry is added.
pub fn mutate(data: &Path) -> Result<Value, String> {
    std::fs::create_dir_all(data).map_err(|e| e.to_string())?;
    let s = Store::open(data)?;
    let row = s
        .text("SELECT data FROM jobs WHERE status='running'")?
        .ok_or("no running job")?;
    let mut job = Py::loads(&row)?;
    let id = job.get("id").and_then(Py::as_str).ok_or("a job id")?.to_string();
    let run_id = job.get("run_id").and_then(Py::as_str).ok_or("a run id")?.to_string();
    s.transaction(|s| {
        job.set("status", "succeeded");
        job.set("completed_at", now());
        job.set("result", py!({"ok": true, "summary": "Done"}));
        s.put("jobs", &job)?;
        s.event("job.succeeded", &py!({"job_id": (&id)}), Some(&run_id))
    })?;
    s.transaction(|s| {
        // Controller.control: the setting and an event that does not name it.
        s.set_setting("paused", &py!(true))?;
        s.event("controller.paused", &py!({}), None)
    })?;
    // Management.save_accounts writes the setting without an event.
    s.transaction(|s| s.set_setting("accounts:worker-1", &py!({"codex": {"observed_at": 1.5}})))?;
    s.upsert_transcript(
        &id,
        &run_id,
        &[py!({"id": "e9", "kind": "result", "status": "done", "text": "Done"})],
    )?;
    Ok(json!({ "job": id }))
}

// ---- the P1-21 sidecar's history ------------------------------------------------------------------------------------

/// An event at an explicit time, with the events table's own SQL.
fn history_event(s: &Store, t: f64, kind: &str, run_id: Option<&str>, data: &Py) -> Result<(), String> {
    s.execute(
        "INSERT INTO events(run_id,kind,data,created_at) VALUES(?,?,?,?)",
        lits![run_id, kind, data.dumps(true)?, iso(t)],
    )
}

fn history_job(s: &Store, id: &str, run_id: &str, stage: &str, status: &str, t: f64, extra: Py) -> Result<(), String> {
    let mut title = stage.to_string();
    title[..1].make_ascii_uppercase();
    let harness = if stage == "test" { None } else { Some("claude") };
    let mut row = py!({"id": id, "run_id": run_id, "project": "demo", "stage": stage, "title": title,
                       "prompt": "p", "harness": harness, "status": status, "depends_on": [], "result": {},
                       "attempt": (if status == "queued" { 0 } else { 1 }), "max_attempts": 2,
                       "created_at": (iso(t)), "cycle": 0, "limits": {"timeout_s": 1800}, "worker_id": null,
                       "lease_token": null, "lease_until": null});
    row.update(extra);
    s.put("jobs", &row)
}

fn history_run(s: &Store, id: &str, status: &str, t: f64, idea: &str, extra: Py) -> Result<(), String> {
    let mut row = py!({"id": id, "project": "demo", "idea": idea, "source": "owner", "status": status,
                       "summary": "", "cycle": 0, "brain_harness": "codex", "created_at": (iso(t)),
                       "updated_at": (iso(t))});
    row.update(extra);
    s.put("runs", &row)
}

/// A card in flight, three blocked runs (a quota stop, a blocked dispatch, a board block with no step) and a finished
/// one, with events at explicit times over the last two hours.
pub fn history_build(data: &Path) -> Result<Value, String> {
    std::fs::create_dir_all(data).map_err(|e| e.to_string())?;
    let s = controller(data)?;
    let base = time() - 7200.0;
    s.transaction(|s| {
        history_run(
            s,
            "run-1",
            "implementing",
            base + 100.0,
            "Add CSV export",
            py!({"card_id": "card-1", "updated_at": (iso(base + 300.0))}),
        )?;
        history_job(
            s,
            "job-plan",
            "run-1",
            "plan",
            "succeeded",
            base + 100.0,
            py!({"started_at": (iso(base + 110.0)), "completed_at": (iso(base + 200.0)),
                 "worker_id": "worker-1", "machine": "host-a", "result": {"ok": true}}),
        )?;
        history_job(
            s,
            "job-impl",
            "run-1",
            "implement",
            "running",
            base + 201.0,
            py!({"started_at": (iso(base + 300.0)), "worker_id": "worker-1", "machine": "host-a",
                 "lease_until": (time() + 60.0), "depends_on": ["job-plan"]}),
        )?;
        history_job(
            s,
            "job-test",
            "run-1",
            "test",
            "queued",
            base + 201.0,
            py!({"depends_on": ["job-impl"]}),
        )?;
        for (t, kind, data) in [
            (base + 100.0, "run.created", py!({"project": "demo"})),
            (base + 100.0, "job.queued", py!({"job_id": "job-plan", "stage": "plan"})),
            (
                base + 110.0,
                "job.started",
                py!({"job_id": "job-plan", "worker_id": "worker-1", "machine": "host-a", "stage": "plan",
                     "attempt": 1}),
            ),
            (
                base + 200.0,
                "job.succeeded",
                py!({"job_id": "job-plan", "stage": "plan"}),
            ),
            (
                base + 201.0,
                "job.queued",
                py!({"job_id": "job-impl", "stage": "implement"}),
            ),
            (base + 201.0, "job.queued", py!({"job_id": "job-test", "stage": "test"})),
            (
                base + 300.0,
                "job.started",
                py!({"job_id": "job-impl", "worker_id": "worker-1", "machine": "host-a",
                     "stage": "implement", "attempt": 1}),
            ),
        ] {
            history_event(s, t, kind, Some("run-1"), &data)?;
        }
        history_event(
            s,
            base,
            "card.created",
            None,
            &py!({"card_id": "card-1", "project": "demo"}),
        )?;
        let card = py!({"id": "card-1", "project": "demo", "title": "Add CSV export", "lane": "implement",
                        "revision": 2, "run_id": "run-1", "run_history": [], "created_at": (iso(base)),
                        "updated_at": (iso(base + 300.0))});
        s.execute(
            "INSERT INTO board_cards(id,project,data) VALUES(?,?,?)",
            lits!["card-1", "demo", card.dumps(true)?],
        )?;

        // A quota stop: the step failed with a usage limit and nothing could take over.
        history_run(
            s,
            "run-2",
            "blocked",
            base + 400.0,
            "Fix the login page",
            py!({"summary": "You hit your limit", "updated_at": (iso(base + 900.0))}),
        )?;
        history_job(
            s,
            "job-q",
            "run-2",
            "implement",
            "failed",
            base + 400.0,
            py!({"started_at": (iso(base + 410.0)), "completed_at": (iso(base + 900.0)),
                 "worker_id": "worker-1", "machine": "host-a",
                 "result": {"ok": false, "error": "agent_failed", "summary": "You hit your limit",
                            "data": {"failure": {"category": "quota", "reason": "quota",
                                                 "message": "You hit your limit"}}}}),
        )?;
        for (t, kind, data) in [
            (base + 400.0, "run.created", py!({"project": "demo"})),
            (
                base + 400.0,
                "job.queued",
                py!({"job_id": "job-q", "stage": "implement"}),
            ),
            (
                base + 410.0,
                "job.started",
                py!({"job_id": "job-q", "worker_id": "worker-1", "machine": "host-a", "stage": "implement",
                     "attempt": 1}),
            ),
            (
                base + 900.0,
                "job.failed",
                py!({"job_id": "job-q", "stage": "implement"}),
            ),
            (base + 900.0, "run.blocked", py!({"summary": "You hit your limit"})),
        ] {
            history_event(s, t, kind, Some("run-2"), &data)?;
        }

        // A dispatch the controller refused before any worker saw it.
        history_run(
            s,
            "run-3",
            "blocked",
            base + 500.0,
            "Update the docs",
            py!({"summary": "Dispatch blocked before execution: workspace policy",
                 "updated_at": (iso(base + 510.0))}),
        )?;
        history_job(
            s,
            "job-d",
            "run-3",
            "implement",
            "blocked",
            base + 500.0,
            py!({"completed_at": (iso(base + 510.0)), "dispatch_blocked": true,
                 "dispatch_reason": "workspace_policy",
                 "result": {"ok": false, "error": "dispatch_blocked",
                            "summary": "Dispatch blocked before execution",
                            "data": {"failure": {"category": "configuration", "source": "dispatch",
                                                 "message": "policy"}}}}),
        )?;
        for (t, kind, data) in [
            (base + 500.0, "run.created", py!({"project": "demo"})),
            (
                base + 500.0,
                "job.queued",
                py!({"job_id": "job-d", "stage": "implement"}),
            ),
            (
                base + 510.0,
                "job.dispatch_blocked",
                py!({"job_id": "job-d", "stage": "implement", "reason": "workspace_policy"}),
            ),
            (
                base + 510.0,
                "run.blocked",
                py!({"summary": "Dispatch blocked before execution"}),
            ),
        ] {
            history_event(s, t, kind, Some("run-3"), &data)?;
        }

        // A block the board wrote with no failing step.
        history_run(
            s,
            "run-4",
            "blocked",
            base + 600.0,
            "Ship the release",
            py!({"summary": "Source merged, but deployment cannot proceed: no environment",
                 "updated_at": (iso(base + 650.0))}),
        )?;
        history_event(s, base + 600.0, "run.created", Some("run-4"), &py!({"project": "demo"}))?;
        history_event(
            s,
            base + 650.0,
            "run.blocked",
            Some("run-4"),
            &py!({"summary": "Source merged, but deployment cannot proceed"}),
        )?;

        history_run(
            s,
            "run-5",
            "completed",
            base + 700.0,
            "Update the README",
            py!({"summary": "Done", "updated_at": (iso(base + 1000.0))}),
        )?;
        history_event(s, base + 700.0, "run.created", Some("run-5"), &py!({"project": "demo"}))?;
        history_event(
            s,
            base + 1000.0,
            "run.completed",
            Some("run-5"),
            &py!({"summary": "Done"}),
        )?;

        s.put(
            "workers",
            &py!({"id": "worker-1", "machine": "host-a", "harnesses": ["claude", "codex"],
                  "projects": ["demo"], "capacity": 2, "last_seen": (time()), "registered_at": (iso(base))}),
        )?;
        s.put(
            "workers",
            &py!({"id": "worker-2", "machine": "host-b", "harnesses": ["codex"], "projects": ["demo"],
                  "capacity": 1, "last_seen": (time() - 3600.0), "registered_at": (iso(base))}),
        )?;
        s.set_setting("paused", &py!(false))
    })?;
    let events = s.int("SELECT COUNT(*) FROM events")?;
    Ok(json!({"events": events, "blocked": ["run-2", "run-3", "run-4"], "card": "card-1"}))
}

/// What v1's controller does next on the history: the running step succeeds, the test step is queued and
/// claimed (a claim grant), and one more run is blocked.
pub fn history_step(data: &Path) -> Result<Value, String> {
    std::fs::create_dir_all(data).map_err(|e| e.to_string())?;
    let s = Store::open(data)?;
    let t = time();
    s.transaction(|s| {
        let mut row = Py::loads(
            &s.text("SELECT data FROM jobs WHERE id='job-impl'")?
                .ok_or("no job-impl")?,
        )?;
        row.set("status", "succeeded");
        row.set("completed_at", iso(t));
        row.set("result", py!({"ok": true, "summary": "Implemented"}));
        s.put("jobs", &row)?;
        history_event(
            s,
            t,
            "job.succeeded",
            Some("run-1"),
            &py!({"job_id": "job-impl", "stage": "implement"}),
        )?;
        let mut test = Py::loads(
            &s.text("SELECT data FROM jobs WHERE id='job-test'")?
                .ok_or("no job-test")?,
        )?;
        test.set("status", "running");
        test.set("attempt", 1);
        test.set("worker_id", "worker-1");
        test.set("machine", "host-a");
        test.set("started_at", iso(t + 1.0));
        test.set("lease_until", t + 91.0);
        s.put("jobs", &test)?;
        history_event(
            s,
            t + 1.0,
            "job.started",
            Some("run-1"),
            &py!({"job_id": "job-test", "worker_id": "worker-1", "machine": "host-a", "stage": "test",
                  "attempt": 1}),
        )?;
        history_run(
            s,
            "run-6",
            "blocked",
            t,
            "Tidy the logs",
            py!({"summary": "You hit your limit", "updated_at": (iso(t))}),
        )?;
        history_job(
            s,
            "job-q6",
            "run-6",
            "implement",
            "failed",
            t,
            py!({"completed_at": (iso(t)), "worker_id": "worker-1",
                 "result": {"ok": false, "error": "agent_failed", "summary": "You hit your limit",
                            "data": {"failure": {"category": "quota", "reason": "quota",
                                                 "message": "You hit your limit"}}}}),
        )?;
        history_event(s, t, "run.created", Some("run-6"), &py!({"project": "demo"}))?;
        history_event(
            s,
            t,
            "run.blocked",
            Some("run-6"),
            &py!({"summary": "You hit your limit"}),
        )
    })?;
    Ok(json!({ "run": "run-6" }))
}
