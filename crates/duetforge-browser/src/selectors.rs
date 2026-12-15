//! Implementation of `selectors`.
//!
//! CALIBRATION FILE — every assumption about the Duet UI / API lives here,
//! exactly as in the TS original. Values are byte-identical to the spec;
//! only this file needs to change when Anthropic ships UI updates.

/// JS `encodeURIComponent`: leaves `A-Z a-z 0-9 - _. ! ~ * ' ()` intact,
/// percent-encodes everything else as UTF-8 bytes.
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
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

/// Routes of the Duet web app (SPA paths). Implementation of `ROUTES`.
pub mod routes {
    use super::encode_uri_component;

    pub const DUET: &str = "/duet";

    /// One conversation channel.
    pub fn channel(id: &str) -> String {
        let base = if id.starts_with("chan_") {
            DUET
        } else {
            "/duet/channel"
        };
        format!("{base}/{}", encode_uri_component(id))
    }

    pub const TASKS: &str = "/duet/tasks";
    pub const APPROVALS: &str = "/duet/approvals";
    pub const BRIEF: &str = "/duet/brief";
    pub const CONNECTORS: &str = "/duet/connectors";
    pub const SETTINGS: &str = "/duet/settings";

    pub fn search(q: &str) -> String {
        format!("/duet/search?q={}", encode_uri_component(q))
    }
}

/// CSS selectors used by the browser driver. Implementation of `SELECTORS`.
#[allow(clippy::module_name_repetitions, clippy::module_inception)] // name mirrors the public `selectors` namespace
pub mod selectors {
    /// Root marker proving we landed inside Duet and not a login wall.
    pub const APP_ROOT: &str =
        r#"[data-duet-root], [data-testid="duet-root"], main [class*="duet"]"#;
    /// The message composer (textarea or contenteditable).
    pub const COMPOSER: &str = r#"[data-testid="messages-composer"] textarea, [data-testid="duet-composer"], textarea[placeholder*="message" i], textarea[placeholder*="duet" i], [contenteditable="true"][role="textbox"]"#;
    pub const SEND_BUTTON: &str = r#"[data-testid="duet-send"], button[aria-label="send" i], button[aria-label="send message" i], button[aria-label="enviar" i], button[aria-label="enviar mensagem" i], button[aria-label="보내기"]"#;
    /// One rendered message inside the thread.
    pub const MESSAGE_ITEM: &str = r#"[data-testid="messages-thread"] [data-row-bubble], [data-testid="duet-message"], [data-message-id], [class*="message-row"], [class*="MessageBubble"]"#;
    /// One channel in the sidebar / channel list.
    pub const CHANNEL_ITEM: &str = r#"nav a[href^="/duet/chan_"], nav a[href*="/duet/channel"], [data-testid="duet-channel-item"], [data-channel-id]"#;
    /// One row in the task list.
    pub const TASK_ITEM: &str =
        r#"[data-testid="duet-task"], [data-task-id], [class*="task-row"], [class*="TaskRow"]"#;
    /// A pending approval card ("Duet wants to send an email...").
    pub const APPROVAL_CARD: &str =
        r#"[data-testid="duet-approval"], [data-approval-id], [class*="approval-card"]"#;
    /// Morning-brief container.
    pub const BRIEF_CONTAINER: &str = r#"[data-testid="duet-brief"], [class*="brief"], article"#;
    /// Connector / connected-app row.
    pub const CONNECTOR_ITEM: &str =
        r#"[data-testid="duet-connector"], [data-connector-id], [class*="connector-row"]"#;
    /// Search-result row.
    pub const SEARCH_RESULT: &str = r#"[data-testid="duet-search-result"], a[href*="/duet/"]"#;
    /// Login wall: presence means we are NOT authenticated.
    pub const LOGIN_WALL: &str =
        r#"input[type="password"], [data-testid="login"], form[action*="login"]"#;

    /// All (name, selector) pairs in TS declaration order — the
    /// `probeSelectors` / `calibrate` report shape.
    pub const ALL: [(&str, &str); 11] = [
        ("appRoot", APP_ROOT),
        ("composer", COMPOSER),
        ("sendButton", SEND_BUTTON),
        ("messageItem", MESSAGE_ITEM),
        ("channelItem", CHANNEL_ITEM),
        ("taskItem", TASK_ITEM),
        ("approvalCard", APPROVAL_CARD),
        ("briefContainer", BRIEF_CONTAINER),
        ("connectorItem", CONNECTOR_ITEM),
        ("searchResult", SEARCH_RESULT),
        ("loginWall", LOGIN_WALL),
    ];
}

/// Internal HTTP API paths used by the `api` driver (kept here because the
/// TS calibration file owns them; the api crate consumes the same values).
/// `{org}`/`{id}` are substituted by the caller. Implementation of `ENDPOINTS`.
pub mod endpoints {
    use super::encode_uri_component;

    pub const ORGANIZATIONS: &str = "/api/organizations";
    /// Probe: cheap call that proves the session cookie works.
    pub const ME: &str = "/api/account";
    pub const CHANNELS: &str = "/api/duet/channels";

    pub fn channel(id: &str) -> String {
        format!("/api/duet/channels/{}", encode_uri_component(id))
    }

    pub fn messages(id: &str) -> String {
        format!("/api/duet/channels/{}/messages", encode_uri_component(id))
    }

    pub const TASKS: &str = "/api/duet/tasks";

    pub fn task(id: &str) -> String {
        format!("/api/duet/tasks/{}", encode_uri_component(id))
    }

    pub const APPROVALS: &str = "/api/duet/approvals";

    pub fn approval(id: &str) -> String {
        format!("/api/duet/approvals/{}", encode_uri_component(id))
    }

    pub const BRIEF: &str = "/api/duet/brief";
    pub const CONNECTORS: &str = "/api/duet/connectors";
    pub const PREFERENCES: &str = "/api/duet/preferences";

    pub fn search(q: &str) -> String {
        format!("/api/duet/search?q={}", encode_uri_component(q))
    }
}

/// Composer selectors actually observed live, from
/// `browser_driver.mjs` (`pageFacts`/`compose`).
/// The TS `SELECTORS.composer` above remains the primary calibration
/// value; the ask flow (bridge driver) uses these.
pub const DUET_COMPOSER_SELECTORS: [&str; 4] = [
    r##"textarea[aria-label^="#"][aria-label$=" 채널에 메시지를 입력하세요"]"##,
    r#"textarea[placeholder^="Message #"]"#,
    r#"textarea[aria-label^="Message"]"#,
    r#"textarea[placeholder^="Message"]"#,
];

/// Login-wall selectors observed in `pageFacts` (browser_driver.mjs).
pub const FACTS_LOGIN_SELECTORS: [&str; 4] = [
    r#"input[type="email"]"#,
    r#"input[type="password"]"#,
    r#"a[href="/login"]"#,
    r#"[data-testid="login-button"]"#,
];
