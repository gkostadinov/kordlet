//! Canonical JSON: the one byte form that is hashed, signed and stored.
//!
//! The rules:
//!
//! * object keys are sorted by their UTF-8 bytes (which is code-point order), at every depth;
//! * no whitespace outside strings;
//! * strings are escaped minimally: `"` and `\` with a backslash, U+0008, U+0009, U+000A, U+000C and U+000D as `\b`,
//!   `\t`, `\n`, `\f` and `\r`, every other control character below U+0020 as `\u00xx` with lower-case hex, and
//!   everything else (including non-ASCII) as plain UTF-8;
//! * integers as plain decimal; other numbers as `serde_json` prints them (the shortest form that reads back as the
//!   same `f64`).
//!
//! Hashed header fields hold integers only (timestamps in microseconds, sequence numbers), so their bytes never
//! depend on float formatting. Payloads may hold floats (route propensities, usage costs), and the journal re-hashes
//! a payload after reading it back, so for any value with finite numbers
//! `canonical_json(parse(canonical_json(v))) == canonical_json(v)`. That holds only when the parser reads every
//! shortest-form float back to the same `f64`: the workspace builds `serde_json` with its `float_roundtrip`
//! feature, and the round-trip tests fail loudly without it.

use serde_json::Value;

/// Serialises a value canonically (integers only in hashed fields).
pub fn canonical_json(value: &Value) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    write_value(&mut out, value);
    out
}

/// The canonical form as a `String`.
pub fn canonical_string(value: &Value) -> String {
    let mut out = String::with_capacity(64);
    // The writer emits only valid UTF-8: keys and strings come from `String`s and everything else is ASCII.
    out.push_str(std::str::from_utf8(&canonical_json(value)).unwrap_or_default());
    out
}

fn write_value(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Null => out.extend_from_slice(b"null"),
        Value::Bool(true) => out.extend_from_slice(b"true"),
        Value::Bool(false) => out.extend_from_slice(b"false"),
        Value::Number(n) => out.extend_from_slice(n.to_string().as_bytes()),
        Value::String(s) => write_string(out, s),
        Value::Array(items) => {
            out.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write_value(out, item);
            }
            out.push(b']');
        }
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_unstable_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
            out.push(b'{');
            for (i, (key, item)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write_string(out, key);
                out.push(b':');
                write_value(out, item);
            }
            out.push(b'}');
        }
    }
}

fn write_string(out: &mut Vec<u8>, s: &str) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.push(b'"');
    let bytes = s.as_bytes();
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let escape: Option<&[u8]> = match b {
            b'"' => Some(b"\\\""),
            b'\\' => Some(b"\\\\"),
            0x08 => Some(b"\\b"),
            0x09 => Some(b"\\t"),
            0x0a => Some(b"\\n"),
            0x0c => Some(b"\\f"),
            0x0d => Some(b"\\r"),
            0x00..=0x1f => None,
            _ => continue,
        };
        out.extend_from_slice(&bytes[start..i]);
        match escape {
            Some(e) => out.extend_from_slice(e),
            None => out.extend_from_slice(&[b'\\', b'u', b'0', b'0', HEX[(b >> 4) as usize], HEX[(b & 0xf) as usize]]),
        }
        start = i + 1;
    }
    out.extend_from_slice(&bytes[start..]);
    out.push(b'"');
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn c(v: &Value) -> String {
        canonical_string(v)
    }

    #[test]
    fn sorts_keys_at_every_depth_and_drops_whitespace() {
        let v = json!({"b": 1, "a": {"z": [3, {"y": null, "x": true}], "c": false}});
        assert_eq!(c(&v), r#"{"a":{"c":false,"z":[3,{"x":true,"y":null}]},"b":1}"#);
    }

    #[test]
    fn escapes_minimally() {
        let v = json!("q\"b\\n\n t\t c\u{1} d\u{7f} \u{8}\u{c}\r é ☃ 😀");
        assert_eq!(c(&v), "\"q\\\"b\\\\n\\n t\\t c\\u0001 d\u{7f} \\b\\f\\r é ☃ 😀\"");
    }

    #[test]
    fn key_order_is_byte_order() {
        let v = json!({"é": 1, "z": 2, "Z": 3, "": 4, "a": 5});
        assert_eq!(c(&v), r#"{"":4,"Z":3,"a":5,"z":2,"é":1}"#);
    }

    #[test]
    fn integers_are_plain() {
        let v = json!([0, -1, 9007199254740993_i64, u64::MAX, i64::MIN]);
        assert_eq!(
            c(&v),
            "[0,-1,9007199254740993,18446744073709551615,-9223372036854775808]"
        );
    }

    #[test]
    fn matches_serde_json_for_strings() {
        for s in [
            "plain",
            "a\"b",
            "c\\d",
            "\u{0}\u{1f}",
            "\n\r\t\u{8}\u{c}",
            "é☃😀",
            "</script>",
        ] {
            assert_eq!(c(&json!(s)), serde_json::to_string(s).unwrap(), "{s:?}");
        }
    }

    #[test]
    fn idempotent_through_parse() {
        let v = json!({"f": 1.5, "g": 1e21, "h": 0.1, "s": "x\u{0}y", "n": [1.0, -0.0], "x": 1_175_459.750_403_457_3});
        let once = canonical_json(&v);
        let again = canonical_json(&serde_json::from_slice(&once).unwrap());
        assert_eq!(once, again);
    }
}
