//! Pure validation helpers matching `client`.
//!
//! Patterns (client lines 15-18):
//! KEY = `[a-zA-Z0-9._:-]{1,96}`
//! ACCOUNT = `[a-z0-9][a-z0-9_-]{0,31}`
//! JOB_ID = `[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}` (lowercase hex UUID)
//! token = `[a-zA-Z0-9_-]{40,128}`
//! Hand scanners only (no regex dep in the workspace stack).

use std::collections::HashSet;

/// client `KEY` fullmatch.
pub fn valid_key(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 96
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

/// client `ACCOUNT` fullmatch.
pub fn valid_account(s: &str) -> bool {
    let b = s.as_bytes();
    if b.is_empty() || b.len() > 32 {
        return false;
    }
    if !(b[0].is_ascii_lowercase() || b[0].is_ascii_digit()) {
        return false;
    }
    b.iter()
        .all(|&c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-')
}

/// client `JOB_ID` fullmatch: 8-4-4-4-12 lowercase hex.
pub fn valid_job_id(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, &c) in b.iter().enumerate() {
        match i {
            8 | 13 | 18 | 23 => {
                if c != b'-' {
                    return false;
                }
            }
            _ => {
                if !(c.is_ascii_digit() || (b'a'..=b'f').contains(&c)) {
                    return false;
                }
            }
        }
    }
    true
}

/// client owner token fullmatch `[a-zA-Z0-9_-]{40,128}`.
pub fn valid_owner_token(s: &str) -> bool {
    (40..=128).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// client port test: `re.fullmatch(r"[0-9]{1,5}", p)` and `1 <= int(p) <= 65535`.
/// Returns the port, or `None` when invalid. `None` input is handled by the caller
/// (default), mirroring `os.getenv("DUETOMATION_PORT", "8087")`.
pub fn parse_port(s: &str) -> Option<u16> {
    if s.is_empty() || s.len() > 5 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let v: u32 = s.parse().ok()?;
    if (1..=65535).contains(&v) {
        Some(v as u16)
    } else {
        None
    }
}

/// client submit prompt rule (invoke): non-blank, no NUL, <= 32768 UTF-8 bytes.
/// `max_bytes` is `duetforge_core::limits::INPUT_MAX_BYTES` at the call site.
pub fn valid_prompt(prompt: &str, max_bytes: usize) -> bool {
    !prompt.trim().is_empty() && !prompt.contains('\0') && prompt.len() <= max_bytes
}

/// client `server` public-host rule:
/// `re.fullmatch(r"[a-z0-9][a-z0-9.-]{0,251}[a-z0-9]", host)` (input already lowercased).
pub fn valid_public_host(s: &str) -> bool {
    let b = s.as_bytes();
    // first + last + 0..=251 middle chars -> total 2..=253
    if b.len() < 2 || b.len() > 253 {
        return false;
    }
    let edge = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    if !edge(b[0]) || !edge(b[b.len() - 1]) {
        return false;
    }
    b.iter().all(|&c| edge(c) || c == b'.' || c == b'-')
}

/// Strict JSON gate, matching client `decode`/`_unique`/`_reject_number`:
/// valid UTF-8, no duplicate object keys at any depth, no `NaN`/`Infinity`
/// constants. Returns `Err(message)` on any violation; the caller maps it to
/// `bad_response` (HTTP path) or a JSON-RPC parse error (MCP stdio path).
pub fn strict_json_check(bytes: &[u8]) -> Result<(), String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "invalid utf-8".to_string())?;
    let b = text.as_bytes();
    let mut pos = 0usize;
    check_value(b, &mut pos, 0)?;
    skip_ws(b, &mut pos);
    if pos != b.len() {
        return Err("trailing data".into());
    }
    Ok(())
}

const MAX_DEPTH: usize = 256;

fn skip_ws(b: &[u8], pos: &mut usize) {
    while *pos < b.len() && matches!(b[*pos], b' ' | b'\t' | b'\n' | b'\r') {
        *pos += 1;
    }
}

fn check_value(b: &[u8], pos: &mut usize, depth: usize) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err("too deep".into());
    }
    skip_ws(b, pos);
    match *b.get(*pos).ok_or("eof")? {
        b'{' => check_object(b, pos, depth),
        b'[' => check_array(b, pos, depth),
        b'"' => {
            decode_string(b, pos)?;
            Ok(())
        }
        b't' => check_lit(b, pos, "true"),
        b'f' => check_lit(b, pos, "false"),
        b'n' => check_lit(b, pos, "null"),
        b'N' | b'I' => Err("invalid constant".into()),
        b'-' | b'0'..=b'9' => check_number(b, pos),
        _ => Err("bad value".into()),
    }
}

fn check_object(b: &[u8], pos: &mut usize, depth: usize) -> Result<(), String> {
    *pos += 1; // '{'
    let mut seen: HashSet<String> = HashSet::new();
    skip_ws(b, pos);
    if b.get(*pos) == Some(&b'}') {
        *pos += 1;
        return Ok(());
    }
    loop {
        skip_ws(b, pos);
        if b.get(*pos) != Some(&b'"') {
            return Err("expected key".into());
        }
        let key = decode_string(b, pos)?;
        if !seen.insert(key) {
            return Err("duplicate key".into());
        }
        skip_ws(b, pos);
        if b.get(*pos) != Some(&b':') {
            return Err("expected :".into());
        }
        *pos += 1;
        check_value(b, pos, depth + 1)?;
        skip_ws(b, pos);
        match b.get(*pos) {
            Some(b',') => *pos += 1,
            Some(b'}') => {
                *pos += 1;
                return Ok(());
            }
            _ => return Err("expected , or }".into()),
        }
    }
}

fn check_array(b: &[u8], pos: &mut usize, depth: usize) -> Result<(), String> {
    *pos += 1; // '['
    skip_ws(b, pos);
    if b.get(*pos) == Some(&b']') {
        *pos += 1;
        return Ok(());
    }
    loop {
        check_value(b, pos, depth + 1)?;
        skip_ws(b, pos);
        match b.get(*pos) {
            Some(b',') => *pos += 1,
            Some(b']') => {
                *pos += 1;
                return Ok(());
            }
            _ => return Err("expected , or ]".into()),
        }
    }
}

fn check_lit(b: &[u8], pos: &mut usize, lit: &str) -> Result<(), String> {
    if b[*pos..].starts_with(lit.as_bytes()) {
        *pos += lit.len();
        Ok(())
    } else {
        Err("bad literal".into())
    }
}

fn check_number(b: &[u8], pos: &mut usize) -> Result<(), String> {
    // Grammar details are serde_json's job; consume the number token here and
    // reject obvious junk. `-Infinity` lands here: '-' then 'I' is not consumed
    // as a number continuation, and the caller sees trailing garbage.
    let start = *pos;
    if b.get(*pos) == Some(&b'-') {
        *pos += 1;
    }
    let digits_start = *pos;
    while *pos < b.len() && b[*pos].is_ascii_digit() {
        *pos += 1;
    }
    if *pos == digits_start {
        return Err("bad number".into());
    }
    if b.get(*pos) == Some(&b'.') {
        *pos += 1;
        let frac_start = *pos;
        while *pos < b.len() && b[*pos].is_ascii_digit() {
            *pos += 1;
        }
        if *pos == frac_start {
            return Err("bad number".into());
        }
    }
    if matches!(b.get(*pos), Some(b'e') | Some(b'E')) {
        *pos += 1;
        if matches!(b.get(*pos), Some(b'+') | Some(b'-')) {
            *pos += 1;
        }
        let exp_start = *pos;
        while *pos < b.len() && b[*pos].is_ascii_digit() {
            *pos += 1;
        }
        if *pos == exp_start {
            return Err("bad number".into());
        }
    }
    if *pos == start {
        return Err("bad number".into());
    }
    Ok(())
}

/// Decode a JSON string starting at the opening quote; advances past the
/// closing quote. Handles escapes incl. `\uXXXX` with surrogate pairs so that
/// duplicate-key comparison works on decoded values (client `_unique`
/// compares parsed strings).
pub fn decode_string(b: &[u8], pos: &mut usize) -> Result<String, String> {
    if b.get(*pos) != Some(&b'"') {
        return Err("expected string".into());
    }
    *pos += 1;
    let mut out = String::new();
    loop {
        let c = *b.get(*pos).ok_or("unterminated string")?;
        *pos += 1;
        match c {
            b'"' => return Ok(out),
            b'\\' => {
                let e = *b.get(*pos).ok_or("unterminated escape")?;
                *pos += 1;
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
                        let hi = hex4(b, pos)?;
                        if (0xD800..0xDC00).contains(&hi)
                            && b.get(*pos) == Some(&b'\\')
                            && b.get(*pos + 1) == Some(&b'u')
                        {
                            let save = *pos;
                            *pos += 2;
                            match hex4(b, pos) {
                                Ok(lo) if (0xDC00..0xE000).contains(&lo) => {
                                    let cp = 0x10000
                                        + (((hi - 0xD800) as u32) << 10)
                                        + (lo - 0xDC00) as u32;
                                    out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                                }
                                _ => {
                                    *pos = save;
                                    out.push('\u{FFFD}');
                                }
                            }
                        } else {
                            out.push(char::from_u32(hi as u32).unwrap_or('\u{FFFD}'));
                        }
                    }
                    _ => return Err("bad escape".into()),
                }
            }
            0x00..=0x1F => return Err("control char in string".into()),
            _ => {
                // Reassemble one UTF-8 char starting at pos-1.
                let start = *pos - 1;
                let width = utf8_width(c);
                let end = (start + width).min(b.len());
                let s = std::str::from_utf8(&b[start..end]).map_err(|_| "bad utf-8".to_string())?;
                out.push_str(s);
                *pos = end;
            }
        }
    }
}

fn utf8_width(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first >= 0xF0 {
        4
    } else if first >= 0xE0 {
        3
    } else {
        2
    }
}

fn hex4(b: &[u8], pos: &mut usize) -> Result<u16, String> {
    let mut v: u16 = 0;
    for _ in 0..4 {
        let c = *b.get(*pos).ok_or("short \\u escape")?;
        *pos += 1;
        let d = match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'f' => c - b'a' + 10,
            b'A'..=b'F' => c - b'A' + 10,
            _ => return Err("bad \\u escape".into()),
        };
        v = v * 16 + d as u16;
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_pattern() {
        assert!(valid_key("task:1"));
        assert!(valid_key(&"x".repeat(96)));
        assert!(!valid_key(&"x".repeat(97)));
        assert!(!valid_key(""));
        assert!(!valid_key("a\r\nX-Injected: true"));
        assert!(!valid_key("한"));
        assert!(!valid_key("a/b"));
    }

    #[test]
    fn account_pattern() {
        assert!(valid_account("team-a"));
        assert!(valid_account("a"));
        assert!(valid_account(&"a".repeat(32)));
        assert!(!valid_account(&"a".repeat(33)));
        assert!(!valid_account("Team"));
        assert!(!valid_account("-team"));
        assert!(!valid_account("a/../b"));
        assert!(!valid_account(""));
    }

    #[test]
    fn job_id_pattern() {
        assert!(valid_job_id("af438842-cddf-4baf-b1d0-56e3b514d8c0"));
        assert!(!valid_job_id("AF438842-CDKF-4BAF-B1D0-56E3B514D8C0"));
        assert!(!valid_job_id("../quota"));
        assert!(!valid_job_id("af438842-cddf-4baf-b1d0-56e3b514d8c0/cancel"));
        assert!(!valid_job_id("af43884-cddf-4baf-b1d0-56e3b514d8c0"));
    }

    #[test]
    fn token_and_port() {
        assert!(valid_owner_token(&"a".repeat(40)));
        assert!(valid_owner_token(&"a".repeat(128)));
        assert!(!valid_owner_token(&"a".repeat(39)));
        assert!(!valid_owner_token(&"a".repeat(129)));
        assert!(!valid_owner_token(
            "has space and more characters to reach length xx"
        ));
        assert_eq!(parse_port("8087"), Some(8087));
        assert_eq!(parse_port("1"), Some(1));
        assert_eq!(parse_port("65535"), Some(65535));
        assert_eq!(parse_port("0"), None);
        assert_eq!(parse_port("65536"), None);
        assert_eq!(parse_port("123456"), None);
        assert_eq!(parse_port("localhost"), None);
        assert_eq!(parse_port(""), None);
        assert_eq!(parse_port("80x"), None);
    }

    #[test]
    fn prompt_rules() {
        let max = 32 * 1024;
        assert!(valid_prompt("검토\n요청", max));
        assert!(!valid_prompt("   ", max));
        assert!(!valid_prompt("a\0b", max));
        assert!(!valid_prompt(&"가".repeat(10923), max)); // 32769 bytes
        assert!(valid_prompt(&"가".repeat(10922), max)); // 32766 bytes
    }

    #[test]
    fn public_host_rules() {
        assert!(valid_public_host("connector.example.com"));
        assert!(valid_public_host("a-b.example"));
        assert!(!valid_public_host("https://x.example"));
        assert!(!valid_public_host("-bad.example"));
        assert!(!valid_public_host("bad.example."));
        assert!(!valid_public_host("a"));
        assert!(!valid_public_host("UPPER.example"));
    }

    #[test]
    fn strict_json_rejects_duplicates_and_constants() {
        assert!(strict_json_check(br#"{"data":1,"data":2}"#).is_err());
        assert!(strict_json_check(br#"{"a":{"b":1,"b":2}}"#).is_err());
        assert!(strict_json_check(br#"{"x":NaN}"#).is_err());
        assert!(strict_json_check(br#"{"x":Infinity}"#).is_err());
        assert!(strict_json_check(br#"{"x":-Infinity}"#).is_err());
        assert!(strict_json_check(b"\xff").is_err());
        assert!(strict_json_check(br#"{"a":01}"#).is_ok()); // serde rejects later; shape scanner ignores leading zero
    }

    #[test]
    fn strict_json_accepts_ordinary_payloads() {
        assert!(strict_json_check(br#"{"id":"x","state":"queued","n":-1.5e3}"#).is_ok());
        assert!(strict_json_check(br#"{"s":"NaN Infinity \"quoted\""}"#).is_ok());
        assert!(strict_json_check("[1,2,{\"k\":\"v\"}]".as_bytes()).is_ok());
        assert!(strict_json_check(br#"{"A":1,"a":2}"#).is_ok());
    }

    #[test]
    fn strict_json_duplicate_after_escape_decoding() {
        // "a" and "\u0061" are the same key once decoded.
        assert!(strict_json_check(b"{\"a\":1,\"\\u0061\":2}").is_err());
    }
}
