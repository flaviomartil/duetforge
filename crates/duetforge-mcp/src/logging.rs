//! Implementation of `logging`.
//!
//! MCP stdio servers must keep stdout clean (it carries JSON-RPC), so every
//! log line goes to stderr as one JSON object: `{ts, level, msg,...extra}`.
//! Level threshold comes from `DUET_LOG_LEVEL` (default `info`), exactly as
//! in the TS spec; unknown values fall back to `info`.

use serde_json::{Map, Value};
use std::io::Write as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Debug = 10,
    Info = 20,
    Warn = 30,
    Error = 40,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Debug => "debug",
            Level::Info => "info",
            Level::Warn => "warn",
            Level::Error => "error",
        }
    }
}

/// Parse a level name the way TS does: exact lowercase names only,
/// anything else falls back to `info` (threshold 20).
pub fn parse_level(name: &str) -> Level {
    match name {
        "debug" => Level::Debug,
        "warn" => Level::Warn,
        "error" => Level::Error,
        // "info" and every unknown value.
        _ => Level::Info,
    }
}

/// Configured threshold: `DUET_LOG_LEVEL` env, default `info`.
pub fn threshold() -> Level {
    match std::env::var("DUET_LOG_LEVEL") {
        Ok(v) => parse_level(&v),
        Err(_) => Level::Info,
    }
}

pub fn should_log(level: Level) -> bool {
    level >= threshold()
}

/// Emit one JSON log line to stderr when `level` passes the threshold.
/// `extra` fields are merged after `ts`/`level`/`msg`, mirroring `log()`.
pub fn log(level: Level, msg: &str, extra: Map<String, Value>) {
    if !should_log(level) {
        return;
    }
    let mut line = Map::new();
    line.insert(
        "ts".to_string(),
        Value::String(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
    );
    line.insert(
        "level".to_string(),
        Value::String(level.as_str().to_string()),
    );
    line.insert("msg".to_string(), Value::String(msg.to_string()));
    for (k, v) in extra {
        line.insert(k, v);
    }
    let text = serde_json::to_string(&Value::Object(line)).unwrap_or_else(|_| "{}".to_string());
    let mut stderr = std::io::stderr().lock();
    let _ = writeln!(stderr, "{text}");
}

pub fn debug(msg: &str, extra: Map<String, Value>) {
    log(Level::Debug, msg, extra);
}

pub fn info(msg: &str, extra: Map<String, Value>) {
    log(Level::Info, msg, extra);
}

pub fn warn(msg: &str, extra: Map<String, Value>) {
    log(Level::Warn, msg, extra);
}

pub fn error(msg: &str, extra: Map<String, Value>) {
    log(Level::Error, msg, extra);
}

/// Build an `extra` map from key/value pairs (keeps call sites terse).
pub fn extra(pairs: Vec<(&str, Value)>) -> Map<String, Value> {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}
