//! JSON-RPC 2.0 messages and a newline-delimited codec over byte slices (no I/O).
//!
//! Used for the Codex app-server, MCP over stdio and other line protocols. Each message is one line of JSON
//! terminated by `\n`; a `\r` before the `\n` is tolerated on input. The [`Decoder`] buffers partial lines and
//! refuses a line longer than its limit instead of growing without bound.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The protocol version string every message carries.
pub const VERSION: &str = "2.0";

/// Standard error codes.
pub mod codes {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;
}

/// A request id: a number or a string.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Id {
    Num(i64),
    Str(String),
}

/// A call that expects a response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub jsonrpc: String,
    pub id: Id,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

/// A call that expects no response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Notification {
    pub jsonrpc: String,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

/// The error object of a failed call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorObject {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// The answer to a request: exactly one of `result` and `error`. `id` is `None` (`null` on the wire) only when the
/// request's id could not be read.
#[derive(Debug, Clone, PartialEq)]
pub struct Response {
    pub id: Option<Id>,
    pub outcome: Result<Value, ErrorObject>,
}

/// Any JSON-RPC message.
#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    Request(Request),
    Notification(Notification),
    Response(Response),
}

impl Request {
    /// A request with version `2.0`.
    pub fn new(id: Id, method: &str, params: Option<Value>) -> Self {
        Request {
            jsonrpc: VERSION.to_string(),
            id,
            method: method.to_string(),
            params,
        }
    }
}

impl Notification {
    /// A notification with version `2.0`.
    pub fn new(method: &str, params: Option<Value>) -> Self {
        Notification {
            jsonrpc: VERSION.to_string(),
            method: method.to_string(),
            params,
        }
    }
}

impl Response {
    /// A successful response.
    pub fn ok(id: Id, result: Value) -> Self {
        Response {
            id: Some(id),
            outcome: Ok(result),
        }
    }

    /// A failed response.
    pub fn err(id: Option<Id>, code: i64, message: &str) -> Self {
        Response {
            id,
            outcome: Err(ErrorObject {
                code,
                message: message.to_string(),
                data: None,
            }),
        }
    }
}

/// Why bytes are not a JSON-RPC message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CodecError {
    #[error("the line is not JSON: {0}")]
    Json(String),
    #[error("the line is not a JSON-RPC 2.0 message: {0}")]
    Invalid(&'static str),
    #[error("a line is longer than {0} bytes")]
    LineTooLong(usize),
}

impl Message {
    /// The message as a JSON value.
    pub fn to_value(&self) -> Value {
        match self {
            Message::Request(r) => serde_json::to_value(r).unwrap_or(Value::Null),
            Message::Notification(n) => serde_json::to_value(n).unwrap_or(Value::Null),
            Message::Response(r) => {
                let mut out = Map::new();
                out.insert("jsonrpc".into(), VERSION.into());
                out.insert(
                    "id".into(),
                    r.id.as_ref()
                        .map_or(Value::Null, |id| serde_json::to_value(id).unwrap_or(Value::Null)),
                );
                match &r.outcome {
                    Ok(result) => out.insert("result".into(), result.clone()),
                    Err(error) => out.insert("error".into(), serde_json::to_value(error).unwrap_or(Value::Null)),
                };
                Value::Object(out)
            }
        }
    }

    /// Reads a message from a JSON value.
    pub fn from_value(value: Value) -> Result<Message, CodecError> {
        let Value::Object(map) = value else {
            return Err(CodecError::Invalid("not an object"));
        };
        if map.get("jsonrpc").and_then(Value::as_str) != Some(VERSION) {
            return Err(CodecError::Invalid("`jsonrpc` is not \"2.0\""));
        }
        let has_method = map.contains_key("method");
        let has_id = map.contains_key("id");
        if has_method {
            let value = Value::Object(map);
            return if has_id {
                serde_json::from_value(value)
                    .map(Message::Request)
                    .map_err(|_| CodecError::Invalid("bad request"))
            } else {
                serde_json::from_value(value)
                    .map(Message::Notification)
                    .map_err(|_| CodecError::Invalid("bad notification"))
            };
        }
        let id = match map.get("id") {
            None => return Err(CodecError::Invalid("neither a call nor a response")),
            Some(Value::Null) => None,
            Some(v) => Some(Id::deserialize(v).map_err(|_| CodecError::Invalid("bad id"))?),
        };
        let outcome = match (map.get("result"), map.get("error")) {
            (Some(result), None) => Ok(result.clone()),
            (None, Some(error)) => {
                Err(ErrorObject::deserialize(error).map_err(|_| CodecError::Invalid("bad error object"))?)
            }
            _ => return Err(CodecError::Invalid("a response has exactly one of result and error")),
        };
        Ok(Message::Response(Response { id, outcome }))
    }

    /// One line: compact JSON followed by `\n`.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = serde_json::to_vec(&self.to_value()).unwrap_or_default();
        out.push(b'\n');
        out
    }

    /// Reads one line (without or with its line end).
    pub fn decode_line(line: &[u8]) -> Result<Message, CodecError> {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let value: Value = serde_json::from_slice(line).map_err(|e| CodecError::Json(e.to_string()))?;
        Message::from_value(value)
    }
}

/// A newline-delimited decoder: push bytes as they arrive, take messages as lines complete.
#[derive(Debug)]
pub struct Decoder {
    buf: Vec<u8>,
    max_line: usize,
    discarding: bool,
}

impl Decoder {
    /// The default line limit: 8 MiB.
    pub const DEFAULT_MAX_LINE: usize = 8 * 1024 * 1024;

    /// A decoder that refuses lines longer than `max_line` bytes.
    pub fn new(max_line: usize) -> Self {
        Decoder {
            buf: Vec::new(),
            max_line,
            discarding: false,
        }
    }

    /// Appends received bytes.
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// The next complete message, `None` when no full line is buffered. Blank lines are skipped. A line over the
    /// limit is reported once as `LineTooLong` and its bytes are dropped up to its end.
    pub fn next_message(&mut self) -> Option<Result<Message, CodecError>> {
        loop {
            match self.buf.iter().position(|b| *b == b'\n') {
                Some(end) => {
                    let line: Vec<u8> = self.buf.drain(..=end).collect();
                    if self.discarding {
                        self.discarding = false;
                        continue;
                    }
                    if line.len() - 1 > self.max_line {
                        return Some(Err(CodecError::LineTooLong(self.max_line)));
                    }
                    if line.iter().all(|b| b.is_ascii_whitespace()) {
                        continue;
                    }
                    return Some(Message::decode_line(&line));
                }
                None => {
                    if self.buf.len() > self.max_line {
                        self.buf.clear();
                        if !self.discarding {
                            self.discarding = true;
                            return Some(Err(CodecError::LineTooLong(self.max_line)));
                        }
                    }
                    return None;
                }
            }
        }
    }

    /// Bytes buffered without a line end yet.
    pub fn pending(&self) -> usize {
        self.buf.len()
    }
}

impl Default for Decoder {
    fn default() -> Self {
        Decoder::new(Decoder::DEFAULT_MAX_LINE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn samples() -> Vec<Message> {
        vec![
            Message::Request(Request::new(Id::Num(1), "thread/start", Some(json!({"cwd": "/work"})))),
            Message::Request(Request::new(Id::Str("a".into()), "ping", None)),
            Message::Notification(Notification::new(
                "item/agentMessage/delta",
                Some(json!({"delta": "hi"})),
            )),
            Message::Response(Response::ok(Id::Num(1), json!({"ok": true}))),
            Message::Response(Response::err(None, codes::PARSE_ERROR, "parse error")),
            Message::Response(Response::err(
                Some(Id::Num(2)),
                codes::METHOD_NOT_FOUND,
                "no such method",
            )),
        ]
    }

    #[test]
    fn round_trip_every_shape() {
        for m in samples() {
            let line = m.encode();
            assert_eq!(*line.last().unwrap(), b'\n');
            assert_eq!(line.iter().filter(|b| **b == b'\n').count(), 1);
            assert_eq!(Message::decode_line(&line).unwrap(), m);
        }
    }

    #[test]
    fn decoder_reassembles_split_lines() {
        let mut stream = Vec::new();
        for m in samples() {
            stream.extend(m.encode());
        }
        stream.extend_from_slice(b"\r\n\n");
        let mut d = Decoder::default();
        let mut got = Vec::new();
        for chunk in stream.chunks(7) {
            d.push(chunk);
            while let Some(m) = d.next_message() {
                got.push(m.unwrap());
            }
        }
        assert_eq!(got, samples());
        assert_eq!(d.pending(), 0);
    }

    #[test]
    fn rejects_bad_messages() {
        for line in [
            &b"not json\n"[..],
            b"[]\n",
            b"{\"jsonrpc\":\"1.0\",\"id\":1,\"method\":\"m\"}\n",
            b"{\"jsonrpc\":\"2.0\",\"id\":1}\n",
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":1,\"error\":{\"code\":1,\"message\":\"m\"}}\n",
            b"{\"jsonrpc\":\"2.0\"}\n",
        ] {
            assert!(Message::decode_line(line).is_err(), "{}", String::from_utf8_lossy(line));
        }
    }

    #[test]
    fn overlong_lines_are_dropped_once() {
        let note = Message::Notification(Notification::new("m", None));
        let mut d = Decoder::new(64);
        d.push(&[b'x'; 100]);
        assert_eq!(d.next_message(), Some(Err(CodecError::LineTooLong(64))));
        d.push(&[b'x'; 100]);
        assert_eq!(d.next_message(), None);
        d.push(b"x\n");
        d.push(&note.encode());
        assert_eq!(d.next_message(), Some(Ok(note.clone())));
        let mut long = vec![b'y'; 70];
        long.push(b'\n');
        d.push(&long);
        d.push(&note.encode());
        assert_eq!(d.next_message(), Some(Err(CodecError::LineTooLong(64))));
        assert_eq!(d.next_message(), Some(Ok(note)));
        assert_eq!(d.next_message(), None);
    }
}
