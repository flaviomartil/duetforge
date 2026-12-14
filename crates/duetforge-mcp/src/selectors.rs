//! Calibration constants — implementation of
//! `selectors`.
//!
//! These are the best-effort starting points for the unpublished Duet
//! DOM/API; they exist so `duet_calibrate` and the
//! `claude-duet://selectors` resource have an in-memory view. The live
//! drivers (`duetforge-browser` / `duetforge-api`) own their copies —
//! keep them in sync when calibrating.

use serde_json::{json, Map, Value};

/// CSS selectors used by the browser driver (key order = spec order).
pub fn selectors() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "appRoot",
            r#"[data-duet-root], [data-testid="duet-root"], main [class*="duet"]"#,
        ),
        (
            "composer",
            r#"[data-testid="duet-composer"], textarea[placeholder*="message" i], textarea[placeholder*="duet" i], [contenteditable="true"][role="textbox"]"#,
        ),
        (
            "sendButton",
            r#"[data-testid="duet-send"], button[aria-label*="send" i], button[aria-label*="enviar" i]"#,
        ),
        (
            "messageItem",
            r#"[data-testid="duet-message"], [data-message-id], [class*="message-row"], [class*="MessageBubble"]"#,
        ),
        (
            "channelItem",
            r#"nav a[href*="/duet/channel"], [data-testid="duet-channel-item"], [data-channel-id]"#,
        ),
        (
            "taskItem",
            r#"[data-testid="duet-task"], [data-task-id], [class*="task-row"], [class*="TaskRow"]"#,
        ),
        (
            "approvalCard",
            r#"[data-testid="duet-approval"], [data-approval-id], [class*="approval-card"]"#,
        ),
        (
            "briefContainer",
            r#"[data-testid="duet-brief"], [class*="brief"], article"#,
        ),
        (
            "connectorItem",
            r#"[data-testid="duet-connector"], [data-connector-id], [class*="connector-row"]"#,
        ),
        (
            "searchResult",
            r#"[data-testid="duet-search-result"], a[href*="/duet/"]"#,
        ),
        (
            "loginWall",
            r#"input[type="password"], [data-testid="login"], form[action*="login"]"#,
        ),
    ]
}

/// Static SPA routes (parameterised routes live in [`route_templates`]).
pub fn routes() -> Vec<(&'static str, &'static str)> {
    vec![
        ("duet", "/duet"),
        ("tasks", "/duet/tasks"),
        ("approvals", "/duet/approvals"),
        ("brief", "/duet/brief"),
        ("connectors", "/duet/connectors"),
        ("settings", "/duet/settings"),
    ]
}

/// Parameterised routes with `{id}` / `{q}` placeholders (spec functions
/// `channel(id)` and `search(q)`, URL-encoded at call time by drivers).
pub fn route_templates() -> Vec<(&'static str, &'static str)> {
    vec![
        ("channel", "/duet/channel/{id}"),
        ("search", "/duet/search?q={q}"),
    ]
}

/// Static internal API paths (parameterised paths in [`endpoint_templates`]).
pub fn endpoints() -> Vec<(&'static str, &'static str)> {
    vec![
        ("organizations", "/api/organizations"),
        ("me", "/api/account"),
        ("channels", "/api/duet/channels"),
        ("tasks", "/api/duet/tasks"),
        ("approvals", "/api/duet/approvals"),
        ("brief", "/api/duet/brief"),
        ("connectors", "/api/duet/connectors"),
        ("preferences", "/api/duet/preferences"),
    ]
}

/// Parameterised endpoints with `{id}` / `{q}` placeholders.
pub fn endpoint_templates() -> Vec<(&'static str, &'static str)> {
    vec![
        ("channel", "/api/duet/channels/{id}"),
        ("messages", "/api/duet/channels/{id}/messages"),
        ("task", "/api/duet/tasks/{id}"),
        ("approval", "/api/duet/approvals/{id}"),
        ("search", "/api/duet/search?q={q}"),
    ]
}

fn pairs_to_map(pairs: Vec<(&str, &str)>) -> Map<String, Value> {
    pairs
        .into_iter()
        .map(|(k, v)| (k.to_string(), Value::String(v.to_string())))
        .collect()
}

/// The `{SELECTORS, ROUTES, ENDPOINTS}` in-memory view served by the
/// `claude-duet://selectors` resource. In TS, `JSON.stringify` silently
/// drops the parameterised function entries; here they appear as
/// `{placeholder}` templates so the view stays complete.
pub fn calibration_view() -> Value {
    let mut routes_map = pairs_to_map(routes());
    for (k, v) in route_templates() {
        routes_map.insert(k.to_string(), Value::String(v.to_string()));
    }
    let mut endpoints_map = pairs_to_map(endpoints());
    for (k, v) in endpoint_templates() {
        endpoints_map.insert(k.to_string(), Value::String(v.to_string()));
    }
    json!({
        "SELECTORS": pairs_to_map(selectors()),
        "ROUTES": routes_map,
        "ENDPOINTS": endpoints_map,
    })
}
