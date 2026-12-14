//! Strict JSON decode + canonical/pretty encode.
//!
//! Ports `client.decode` (duplicate keys and non-JSON constants rejected),
//! `connect.canonical` (sorted keys, `ensure_ascii=False`, compact separators)
//! and the `json.dump(..., indent=2)` shape used by `connect.publish`.
//! Keys are always emitted sorted, regardless of `serde_json` feature flags.

use crate::ConnectError;
use serde_json::{Map, Number, Value};

pub type Result<T> = std::result::Result<T, ConnectError>;

const MAX_DEPTH: usize = 256;

/// Decode UTF-8 JSON strictly: duplicate object keys, `NaN`/`Infinity`,
/// trailing data and excessive nesting are errors (`client.decode`).
pub fn decode_strict(raw: &[u8]) -> Result<Value> {
    let text = std::str::from_utf8(raw)
        .map_err(|_| ConnectError::InvalidArgument("input is not UTF-8".into()))?;
    let mut p = Parser {
        bytes: text.as_bytes(),
        pos: 0,
    };
    let v = p.value(0)?;
    p.ws();
    if p.pos != p.bytes.len() {
        return Err(invalid("trailing data after JSON value"));
    }
    Ok(v)
}

fn invalid(msg: &str) -> ConnectError {
    ConnectError::InvalidArgument(format!("invalid JSON: {msg}"))
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn ws(&mut self) {
        while self.pos < self.bytes.len()
            && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\n' | b'\r')
        {
            self.pos += 1;
        }
    }
    fn peek(&self) -> Result<u8> {
        self.bytes
            .get(self.pos)
            .copied()
            .ok_or_else(|| invalid("unexpected end"))
    }
    fn value(&mut self, depth: usize) -> Result<Value> {
        if depth > MAX_DEPTH {
            return Err(invalid("JSON nesting too deep"));
        }
        self.ws();
        match self.peek()? {
            b'{' => self.object(depth),
            b'[' => self.array(depth),
            b'"' => Ok(Value::String(self.string()?)),
            b't' => self.lit("true", Value::Bool(true)),
            b'f' => self.lit("false", Value::Bool(false)),
            b'n' => self.lit("null", Value::Null),
            b'-' | b'0'..=b'9' => self.number(),
            _ => Err(invalid("unexpected character")),
        }
    }
    fn lit(&mut self, word: &str, val: Value) -> Result<Value> {
        if self.bytes[self.pos..].starts_with(word.as_bytes()) {
            self.pos += word.len();
            Ok(val)
        } else {
            Err(invalid("bad literal"))
        }
    }
    fn object(&mut self, depth: usize) -> Result<Value> {
        self.pos += 1; // {
        let mut map = Map::new();
        self.ws();
        if self.peek()? == b'}' {
            self.pos += 1;
            return Ok(Value::Object(map));
        }
        loop {
            self.ws();
            if self.peek()? != b'"' {
                return Err(invalid("object key must be a string"));
            }
            let key = self.string()?;
            if map.contains_key(&key) {
                return Err(invalid("duplicate JSON field"));
            }
            self.ws();
            if self.peek()? != b':' {
                return Err(invalid("expected ':' in object"));
            }
            self.pos += 1;
            let val = self.value(depth + 1)?;
            map.insert(key, val);
            self.ws();
            match self.peek()? {
                b',' => self.pos += 1,
                b'}' => {
                    self.pos += 1;
                    return Ok(Value::Object(map));
                }
                _ => return Err(invalid("expected ',' or '}' in object")),
            }
        }
    }
    fn array(&mut self, depth: usize) -> Result<Value> {
        self.pos += 1; // [
        let mut items = Vec::new();
        self.ws();
        if self.peek()? == b']' {
            self.pos += 1;
            return Ok(Value::Array(items));
        }
        loop {
            items.push(self.value(depth + 1)?);
            self.ws();
            match self.peek()? {
                b',' => self.pos += 1,
                b']' => {
                    self.pos += 1;
                    return Ok(Value::Array(items));
                }
                _ => return Err(invalid("expected ',' or ']' in array")),
            }
        }
    }
    fn string(&mut self) -> Result<String> {
        // assumes current byte is '"'
        self.pos += 1;
        let mut out: Vec<u8> = Vec::new();
        loop {
            let b = self.peek()?;
            match b {
                b'"' => {
                    self.pos += 1;
                    break;
                }
                b'\\' => {
                    self.pos += 1;
                    let e = self.peek()?;
                    self.pos += 1;
                    match e {
                        b'"' => out.push(b'"'),
                        b'\\' => out.push(b'\\'),
                        b'/' => out.push(b'/'),
                        b'b' => out.push(0x08),
                        b'f' => out.push(0x0C),
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'u' => {
                            let cp = self.hex4()?;
                            let ch = if (0xD800..0xDC00).contains(&cp) {
                                // high surrogate: a low surrogate must follow
                                if self.bytes[self.pos..].starts_with(b"\\u") {
                                    self.pos += 2;
                                    let lo = self.hex4()?;
                                    if !(0xDC00..0xE000).contains(&lo) {
                                        return Err(invalid("bad surrogate pair"));
                                    }
                                    let c = 0x10000
                                        + (((cp - 0xD800) as u32) << 10)
                                        + (lo as u32 - 0xDC00);
                                    char::from_u32(c).ok_or_else(|| invalid("bad code point"))?
                                } else {
                                    return Err(invalid("lone surrogate"));
                                }
                            } else if (0xDC00..0xE000).contains(&cp) {
                                return Err(invalid("lone surrogate"));
                            } else {
                                char::from_u32(cp as u32)
                                    .ok_or_else(|| invalid("bad code point"))?
                            };
                            let mut buf = [0u8; 4];
                            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                        }
                        _ => return Err(invalid("bad escape")),
                    }
                }
                0x00..=0x1F => return Err(invalid("control byte in string")),
                _ => {
                    out.push(b);
                    self.pos += 1;
                }
            }
        }
        String::from_utf8(out).map_err(|_| invalid("string is not UTF-8"))
    }
    fn hex4(&mut self) -> Result<u16> {
        let mut v: u16 = 0;
        for _ in 0..4 {
            let b = self.peek()?;
            self.pos += 1;
            let d = match b {
                b'0'..=b'9' => b - b'0',
                b'a'..=b'f' => b - b'a' + 10,
                b'A'..=b'F' => b - b'A' + 10,
                _ => return Err(invalid("bad \\u escape")),
            };
            v = (v << 4) | d as u16;
        }
        Ok(v)
    }
    fn number(&mut self) -> Result<Value> {
        let start = self.pos;
        if self.peek()? == b'-' {
            self.pos += 1;
        }
        match self.peek()? {
            b'0' => self.pos += 1,
            b'1'..=b'9' => {
                while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                    self.pos += 1;
                }
            }
            _ => return Err(invalid("bad number")),
        }
        if self.pos < self.bytes.len() && self.bytes[self.pos] == b'.' {
            self.pos += 1;
            if self.pos >= self.bytes.len() || !self.bytes[self.pos].is_ascii_digit() {
                return Err(invalid("bad number fraction"));
            }
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
        }
        if self.pos < self.bytes.len() && matches!(self.bytes[self.pos], b'e' | b'E') {
            self.pos += 1;
            if self.pos < self.bytes.len() && matches!(self.bytes[self.pos], b'+' | b'-') {
                self.pos += 1;
            }
            if self.pos >= self.bytes.len() || !self.bytes[self.pos].is_ascii_digit() {
                return Err(invalid("bad number exponent"));
            }
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
        }
        let tok =
            std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|_| invalid("bad number"))?;
        tok.parse::<Number>()
            .map(Value::Number)
            .map_err(|_| invalid("bad number"))
    }
}

fn write_json_string(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Canonical JSON: sorted keys, raw non-ASCII, caller-chosen separators.
/// `connect.canonical` uses `(",", ":")`; `omp_profile._digest` uses the
/// `json.dumps` defaults `(", ", ": ")`.
pub fn canonical_with_separators(v: &Value, item_sep: &str, key_sep: &str) -> String {
    let mut out = String::new();
    write_canonical(v, item_sep, key_sep, &mut out);
    out
}

fn write_canonical(v: &Value, item_sep: &str, key_sep: &str, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => write_json_string(s, out),
        Value::Array(items) => {
            out.push('[');
            for (i, it) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(item_sep);
                }
                write_canonical(it, item_sep, key_sep, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    out.push_str(item_sep);
                }
                write_json_string(k, out);
                out.push_str(key_sep);
                write_canonical(&map[*k], item_sep, key_sep, out);
            }
            out.push('}');
        }
    }
}

/// `connect.canonical(spec)`: compact separators.
pub fn canonical(v: &Value) -> String {
    canonical_with_separators(v, ",", ":")
}

/// `json.dump(data, indent=2, ensure_ascii=False)` shape (sorted keys).
pub fn pretty(v: &Value) -> String {
    let mut out = String::new();
    write_pretty(v, 0, &mut out);
    out
}

fn write_pretty(v: &Value, indent: usize, out: &mut String) {
    match v {
        Value::Array(items) if !items.is_empty() => {
            let pad = "  ".repeat(indent + 1);
            let close_pad = "  ".repeat(indent);
            out.push_str("[\n");
            for (i, it) in items.iter().enumerate() {
                out.push_str(&pad);
                write_pretty(it, indent + 1, out);
                if i + 1 < items.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str(&close_pad);
            out.push(']');
        }
        Value::Object(map) if !map.is_empty() => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let pad = "  ".repeat(indent + 1);
            let close_pad = "  ".repeat(indent);
            out.push_str("{\n");
            for (i, k) in keys.iter().enumerate() {
                out.push_str(&pad);
                write_json_string(k, out);
                out.push_str(": ");
                write_pretty(&map[*k], indent + 1, out);
                if i + 1 < keys.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str(&close_pad);
            out.push('}');
        }
        _ => write_canonical(v, ",", ": ", out),
    }
}
