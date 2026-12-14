//! Internal Duet HTTP API paths and SPA routes.
//!
//! Implementation of `ENDPOINTS` / `ROUTES` in
//! `selectors` (CALIBRATE-first: if an
//! endpoint 404s on the live product, patch here only).

/// JS `encodeURIComponent` parity: leaves `A-Z a-z 0-9 - _. ! ~ * ' ()`
/// untouched, percent-encodes every other UTF-8 byte as uppercase `%XX`.
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub fn organizations() -> &'static str {
    "/api/organizations"
}

/// Probe: cheap call that proves the session cookie works.
pub fn me() -> &'static str {
    "/api/account"
}

pub fn channels() -> &'static str {
    "/api/duet/channels"
}

pub fn channel(id: &str) -> String {
    format!("/api/duet/channels/{}", encode_uri_component(id))
}

pub fn messages(id: &str) -> String {
    format!("/api/duet/channels/{}/messages", encode_uri_component(id))
}

pub fn tasks() -> &'static str {
    "/api/duet/tasks"
}

pub fn task(id: &str) -> String {
    format!("/api/duet/tasks/{}", encode_uri_component(id))
}

pub fn approvals() -> &'static str {
    "/api/duet/approvals"
}

pub fn approval(id: &str) -> String {
    format!("/api/duet/approvals/{}", encode_uri_component(id))
}

pub fn brief() -> &'static str {
    "/api/duet/brief"
}

pub fn connectors() -> &'static str {
    "/api/duet/connectors"
}

pub fn preferences() -> &'static str {
    "/api/duet/preferences"
}

pub fn search(q: &str) -> String {
    format!("/api/duet/search?q={}", encode_uri_component(q))
}

/// Non-parameterised endpoints, for calibration probes (`duet_calibrate`).
pub fn static_endpoint_paths() -> Vec<(&'static str, &'static str)> {
    vec![
        ("organizations", organizations()),
        ("me", me()),
        ("channels", channels()),
        ("tasks", tasks()),
        ("approvals", approvals()),
        ("brief", brief()),
        ("connectors", connectors()),
        ("preferences", preferences()),
    ]
}

// ---- SPA routes (browser transport / referer) ------------------------------

pub fn duet_route() -> &'static str {
    "/duet"
}

pub fn channel_route(id: &str) -> String {
    format!("/duet/channel/{}", encode_uri_component(id))
}

pub fn tasks_route() -> &'static str {
    "/duet/tasks"
}

pub fn approvals_route() -> &'static str {
    "/duet/approvals"
}

pub fn brief_route() -> &'static str {
    "/duet/brief"
}

pub fn connectors_route() -> &'static str {
    "/duet/connectors"
}

pub fn settings_route() -> &'static str {
    "/duet/settings"
}

pub fn search_route(q: &str) -> String {
    format!("/duet/search?q={}", encode_uri_component(q))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_shapes_match_spec() {
        assert_eq!(organizations(), "/api/organizations");
        assert_eq!(me(), "/api/account");
        assert_eq!(channels(), "/api/duet/channels");
        assert_eq!(channel("chan_1"), "/api/duet/channels/chan_1");
        assert_eq!(messages("chan_1"), "/api/duet/channels/chan_1/messages");
        assert_eq!(tasks(), "/api/duet/tasks");
        assert_eq!(task("t 1"), "/api/duet/tasks/t%201");
        assert_eq!(approvals(), "/api/duet/approvals");
        assert_eq!(approval("a/b"), "/api/duet/approvals/a%2Fb");
        assert_eq!(brief(), "/api/duet/brief");
        assert_eq!(connectors(), "/api/duet/connectors");
        assert_eq!(preferences(), "/api/duet/preferences");
        assert_eq!(search("a b&c"), "/api/duet/search?q=a%20b%26c");
        assert_eq!(channel_route("x y"), "/duet/channel/x%20y");
        assert_eq!(search_route("q?"), "/duet/search?q=q%3F");
        assert_eq!(static_endpoint_paths().len(), 8);
    }

    #[test]
    fn encode_uri_component_js_parity() {
        // Unescaped set per JS encodeURIComponent.
        assert_eq!(encode_uri_component("AZaz09-_.!~*'()"), "AZaz09-_.!~*'()");
        assert_eq!(encode_uri_component(" /?&="), "%20%2F%3F%26%3D");
        // UTF-8 bytes, uppercase hex.
        assert_eq!(encode_uri_component("é"), "%C3%A9");
        assert_eq!(encode_uri_component("enviar"), "enviar");
    }
}
