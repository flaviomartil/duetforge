//! Focus-steal prevention for the headed CDP driver (macOS).
//!
//! Root causes this module works around (verified against
//! chromiumoxide 0.7.0 sources):
//!
//! * `Page::screenshot` (chromiumoxide handler/page.rs) prepends
//!   `Target.activateTarget`, which makes the Chromium window key on
//!   macOS. The driver sends `Page.captureScreenshot` directly instead
//!   (see `cdp_driver.rs`).
//! * `Target.createTarget` defaults to a foreground target; on macOS a
//!   foreground window activation follows. [`new_target_params`] pins
//!   `background:true` + `new_window:false`.
//! * A GUI Chromium launched from a CLI process activates itself at
//!   startup. [`restore_frontmost`] hands focus back to the app that was
//!   frontmost before launch, but only when it can prove the front app
//!   actually changed (pure decision in [`focus_restore_plan`]).
//!
//! On macOS both the frontmost-app query (`lsappinfo front` +
//! `lsappinfo info -only bundleid <ASN>`) and the hand-back
//! (`open -b <bundle_id>`) go through LaunchServices, so neither needs
//! Automation nor Accessibility permission (no TCC prompt). Every child
//! process runs with a short timeout and `kill_on_drop(true)`, and every
//! bundle id is checked by [`is_valid_bundle_id`] before use.
//!
//! What does *not* steal focus: `HTMLElement.focus()` in page JS
//! (`page_js` COMPOSE/RESPOND_APPROVAL/SEND_IN_PAGE). Per the HTML spec
//! it only sets `document.activeElement` and fires focus events — it
//! never performs OS window activation (that requires transient user
//! activation). So the fix for "DOM focus must work while the window is
//! backgrounded" is `Emulation.setFocusEmulationEnabled`, which fakes
//! page focus inside the renderer without touching the OS window.
//!
//! Interactive login decision: `CdpDriver::login()` deliberately does
//! NOT re-activate the Chromium window. `start()` already handed focus
//! back after launch; headed login expects the operator to click the
//! browser window once to type their password, and `duetforge setup
//! --display virtual` keeps that window on the virtual monitor anyway.
//! Re-stealing focus from the operator's app on every login would
//! reintroduce the bug in the one flow where human attention is
//! actually wanted.

use chromiumoxide::cdp::browser_protocol::page::Viewport;
use chromiumoxide::cdp::browser_protocol::target::CreateTargetParams;
#[cfg(target_os = "macos")]
use std::time::Duration;

const MAX_BUNDLE_ID_LEN: usize = 255;

#[cfg(target_os = "macos")]
const MACOS_TOOL_TIMEOUT: Duration = Duration::from_secs(2);

/// Target creation that cannot activate the browser window:
/// `background:true` keeps the new tab in the background and
/// `new_window:false` forces a tab in the existing window (a new
/// window would become key on macOS). Chrome-only CDP flags, harmless
/// elsewhere.
pub fn new_target_params(url: &str) -> CreateTargetParams {
    let mut params = CreateTargetParams::new(url);
    params.background = Some(true);
    params.new_window = Some(false);
    params
}

/// Clip for a full-page screenshot built from `Page.getLayoutMetrics`
/// `cssContentSize` — the same geometry chromiumoxide's
/// `Page::screenshot` uses, minus the focus-stealing activation it
/// prepends. Rejects non-finite or non-positive metrics.
pub fn full_page_clip(width: f64, height: f64) -> Option<Viewport> {
    if width.is_finite() && height.is_finite() && width > 0. && height > 0. {
        Some(Viewport {
            x: 0.,
            y: 0.,
            width,
            height,
            scale: 1.,
        })
    } else {
        None
    }
}

/// Whether `id` is a plausible macOS bundle identifier: non-empty, at
/// most [`MAX_BUNDLE_ID_LEN`] bytes, only `[A-Za-z0-9.-]`, and not
/// starting with `-` (so it can never be parsed as a CLI flag).
pub fn is_valid_bundle_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_BUNDLE_ID_LEN
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

/// Parse the ASN printed by `lsappinfo front` (e.g. `"ASN:0x0-0x1f01f:"`
/// or `ASN:0x0-0x1f01f:`) into the bare `ASN:...` app-specifier accepted
/// by `lsappinfo info`. Empty or malformed output yields `None`.
pub fn parse_lsappinfo_asn(output: &str) -> Option<String> {
    let trimmed = output.trim();
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(trimmed)
        .trim();
    let rest = unquoted.strip_prefix("ASN:")?;
    if rest.is_empty()
        || rest.len() > 128
        || !rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b':' || b == b'-')
    {
        return None;
    }
    Some(unquoted.to_string())
}

/// Extract the bundle identifier from `lsappinfo info -only bundleid
/// <ASN>` output, normally `"CFBundleIdentifier"="com.apple.Terminal"`.
/// Tolerates whitespace around `=`, unquoted keys/values, empty lines,
/// and `[ NULL ]` (apps with no bundle identifier). The extracted value
/// must pass [`is_valid_bundle_id`].
pub fn parse_lsappinfo_bundle_id(output: &str) -> Option<String> {
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() || is_null_value(line) {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = unquote(key.trim());
        if !key.eq_ignore_ascii_case("CFBundleIdentifier") && !key.eq_ignore_ascii_case("bundleID")
        {
            continue;
        }
        let value = value.trim();
        if is_null_value(value) {
            return None;
        }
        let value = unquote(value);
        return is_valid_bundle_id(value).then(|| value.to_string());
    }
    None
}

fn is_null_value(s: &str) -> bool {
    let s = s.trim();
    s.eq_ignore_ascii_case("null")
        || (s.starts_with('[')
            && s.ends_with(']')
            && s[1..s.len() - 1].trim().eq_ignore_ascii_case("null"))
}

fn unquote(s: &str) -> &str {
    s.strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(s)
        .trim()
}

/// Pure decision for the post-launch focus hand-back: return the bundle
/// id to re-activate, or `None` to leave the front app alone.
///
/// * headless: never (no window exists that could steal focus).
/// * previous app unknown/invalid: skip — activating by guess could
///   raise the wrong app.
/// * frontmost unchanged: Chromium never became key, nothing to undo.
/// * frontmost changed: launch (or the navigation that followed) took
///   focus — hand it back to the pre-launch app.
pub fn focus_restore_plan(
    headless: bool,
    previous: Option<&str>,
    frontmost: Option<&str>,
) -> Option<String> {
    if headless {
        return None;
    }
    let prev = previous?.trim();
    if !is_valid_bundle_id(prev) {
        return None;
    }
    let changed = match frontmost {
        Some(cur) => cur.trim() != prev,
        // Cannot observe the front app (lsappinfo missing, failed or
        // timed out): assume the headed launch took focus.
        None => true,
    };
    changed.then(|| prev.to_string())
}

/// Decode standard (RFC 4648, with padding) base64. Hand-rolled to keep
/// the crate dependency-free; `Page.captureScreenshot` returns strict
/// base64, so anything else is a protocol error, not data.
pub fn base64_decode(input: &str) -> Option<Vec<u8>> {
    const TBL: [u8; 256] = build_decode_table();
    let bytes = input.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks(4) {
        let pad = chunk.iter().rev().take_while(|&&b| b == b'=').count();
        let mut acc: u32 = 0;
        for (i, &b) in chunk.iter().enumerate() {
            let v = if b == b'=' {
                if i < 4 - pad {
                    return None; // padding only allowed at the tail
                }
                0
            } else {
                let v = TBL[b as usize];
                if v == 0xFF {
                    return None;
                }
                v as u32
            };
            acc = (acc << 6) | v;
        }
        out.push((acc >> 16) as u8);
        if pad < 2 {
            out.push((acc >> 8) as u8);
        }
        if pad < 1 {
            out.push(acc as u8);
        }
    }
    Some(out)
}

const fn build_decode_table() -> [u8; 256] {
    let mut t = [0xFFu8; 256];
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut i = 0;
    while i < 64 {
        t[alphabet[i] as usize] = i as u8;
        i += 1;
    }
    t
}

/// Run a macOS system tool with a hard timeout, no stdin and
/// `kill_on_drop(true)` so a stuck system service cannot hang `launch()`
/// or `start()`. Errors and timeouts are logged at debug level only.
#[cfg(target_os = "macos")]
async fn run_macos_tool(program: &str, args: &[&str]) -> Option<std::process::Output> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    match tokio::time::timeout(MACOS_TOOL_TIMEOUT, cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => Some(out),
        Ok(Ok(out)) => {
            tracing::debug!(
                program,
                status = ?out.status,
                stderr = %String::from_utf8_lossy(&out.stderr),
                "focus: macOS tool exited with error"
            );
            None
        }
        Ok(Err(e)) => {
            tracing::debug!(program, error = %e, "focus: macOS tool spawn failed");
            None
        }
        Err(_) => {
            tracing::debug!(
                program,
                timeout = ?MACOS_TOOL_TIMEOUT,
                "focus: macOS tool timed out"
            );
            None
        }
    }
}

/// Bundle id of the frontmost application (macOS only), read from
/// LaunchServices via `lsappinfo front` followed by `lsappinfo info
/// -only bundleid <ASN>`. Neither command sends Apple Events, so no
/// Automation or Accessibility permission is required. `None` on any
/// failure or timeout — callers must treat focus restore as best-effort.
#[cfg(target_os = "macos")]
pub async fn frontmost_bundle_id() -> Option<String> {
    let front = run_macos_tool("/usr/bin/lsappinfo", &["front"]).await?;
    let asn = parse_lsappinfo_asn(&String::from_utf8_lossy(&front.stdout))?;
    let info = run_macos_tool(
        "/usr/bin/lsappinfo",
        &["info", "-only", "bundleid", asn.as_str()],
    )
    .await?;
    parse_lsappinfo_bundle_id(&String::from_utf8_lossy(&info.stdout))
}

/// Re-activate the app that was frontmost before Chromium launched via
/// `open -b <bundle_id>` (LaunchServices activation, no Apple Events and
/// no Automation permission). Invalid ids, spawn failures and timeouts
/// are debug-level only: focus restore must never break the launch.
#[cfg(target_os = "macos")]
async fn activate_bundle_id(bundle: &str) {
    if !is_valid_bundle_id(bundle) {
        tracing::debug!(%bundle, "focus restore: refusing invalid bundle id");
        return;
    }
    let _ = run_macos_tool("/usr/bin/open", &["-b", bundle]).await;
}

/// Hand focus back after a headed launch. No-op on non-macOS targets
/// and on headless/attach configs (nothing was launched that could
/// steal focus).
#[cfg(target_os = "macos")]
pub async fn restore_frontmost(headless: bool, previous: Option<String>) {
    let Some(prev) = previous else {
        return;
    };
    let frontmost = frontmost_bundle_id().await;
    if let Some(bundle) = focus_restore_plan(headless, Some(&prev), frontmost.as_deref()) {
        activate_bundle_id(&bundle).await;
    }
}

#[cfg(not(target_os = "macos"))]
pub async fn restore_frontmost(_headless: bool, _previous: Option<String>) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_target_params_stays_in_background() {
        let params = new_target_params("about:blank");
        assert_eq!(params.background, Some(true));
        assert_eq!(params.new_window, Some(false));
        // Wire format as Chromium will see it.
        let v = serde_json::to_value(&params).unwrap();
        assert_eq!(v["url"], serde_json::json!("about:blank"));
        assert_eq!(v["background"], serde_json::json!(true));
        assert_eq!(v["newWindow"], serde_json::json!(false));
        assert!(v.get("forTab").is_none());
    }

    #[test]
    fn full_page_clip_from_layout_metrics() {
        let clip = full_page_clip(1440.5, 9000.).unwrap();
        assert_eq!((clip.x, clip.y, clip.scale), (0., 0., 1.));
        assert_eq!(clip.width, 1440.5);
        assert_eq!(clip.height, 9000.);
        assert!(full_page_clip(f64::NAN, 10.).is_none());
        assert!(full_page_clip(f64::INFINITY, 10.).is_none());
        assert!(full_page_clip(0., 10.).is_none());
        assert!(full_page_clip(-5., 10.).is_none());
    }

    #[test]
    fn focus_restore_plan_cases() {
        // Headless never restores, even with a known previous app.
        assert_eq!(
            focus_restore_plan(true, Some("com.apple.Terminal"), Some("com.google.Chrome")),
            None
        );
        // Unknown previous app: nothing safe to activate.
        assert_eq!(
            focus_restore_plan(false, None, Some("com.google.Chrome")),
            None
        );
        assert_eq!(
            focus_restore_plan(false, Some("  "), Some("com.google.Chrome")),
            None
        );
        // Front app unchanged: launch did not steal focus, leave it.
        assert_eq!(
            focus_restore_plan(
                false,
                Some("com.apple.Terminal"),
                Some("com.apple.Terminal")
            ),
            None
        );
        // Front app changed (Chromium took focus): hand it back.
        assert_eq!(
            focus_restore_plan(false, Some("com.apple.Terminal"), Some("com.google.Chrome")),
            Some("com.apple.Terminal".to_string())
        );
        // Frontmost query failed: assume the launch took focus.
        assert_eq!(
            focus_restore_plan(false, Some("com.apple.Terminal"), None),
            Some("com.apple.Terminal".to_string())
        );
        // Whitespace around bundle ids is trimmed before comparing.
        assert_eq!(
            focus_restore_plan(
                false,
                Some(" com.apple.Terminal "),
                Some(" com.apple.Terminal ")
            ),
            None
        );
        // Invalid previous bundle ids are never restored.
        for bad in [
            "[ NULL ]",
            "-a",
            "com.apple.Terminal\"; evil",
            "com apple.Terminal",
            "com/apple/Terminal",
        ] {
            assert_eq!(
                focus_restore_plan(false, Some(bad), Some("com.google.Chrome")),
                None,
                "expected invalid bundle id to be skipped: {bad:?}"
            );
            assert_eq!(focus_restore_plan(false, Some(bad), None), None);
        }
        let too_long = "a".repeat(MAX_BUNDLE_ID_LEN + 1);
        assert_eq!(
            focus_restore_plan(false, Some(&too_long), Some("com.google.Chrome")),
            None
        );
    }

    #[test]
    fn is_valid_bundle_id_accepts_plausible_ids() {
        for good in [
            "com.apple.Terminal",
            "com.google.Chrome",
            "org.mozilla.firefox",
            "com.apple.Safari",
            "a",
            "A1.b-2.c",
        ] {
            assert!(is_valid_bundle_id(good), "expected valid: {good:?}");
        }
        assert!(is_valid_bundle_id(&"a".repeat(MAX_BUNDLE_ID_LEN)));
    }

    #[test]
    fn is_valid_bundle_id_rejects_bad_input() {
        for bad in [
            "",
            " ",
            "com.apple.Terminal\n",
            "com apple.Terminal",
            "com/apple/Terminal",
            "com.apple.Terminal;open -a Calculator",
            "\"com.apple.Terminal\"",
            "com.apple.Terminal$(id)",
            "com.apple.Terminal|id",
            "[ NULL ]",
            "[NULL]",
            "-a",
            "--args",
            "com.\u{00e9}.app",
        ] {
            assert!(!is_valid_bundle_id(bad), "expected invalid: {bad:?}");
        }
        assert!(!is_valid_bundle_id(&"a".repeat(MAX_BUNDLE_ID_LEN + 1)));
    }

    #[test]
    fn parse_lsappinfo_bundle_id_cases() {
        assert_eq!(
            parse_lsappinfo_bundle_id("\"CFBundleIdentifier\"=\"com.apple.Terminal\""),
            Some("com.apple.Terminal".to_string())
        );
        assert_eq!(
            parse_lsappinfo_bundle_id("\"CFBundleIdentifier\"=\"com.google.Chrome\"\n"),
            Some("com.google.Chrome".to_string())
        );
        assert_eq!(
            parse_lsappinfo_bundle_id("  \"CFBundleIdentifier\" = \"org.mozilla.firefox\" \n"),
            Some("org.mozilla.firefox".to_string())
        );
        assert_eq!(
            parse_lsappinfo_bundle_id("CFBundleIdentifier=com.apple.Safari"),
            Some("com.apple.Safari".to_string())
        );
        assert_eq!(
            parse_lsappinfo_bundle_id("bundleID=\"com.apple.TextEdit\""),
            Some("com.apple.TextEdit".to_string())
        );
        for none_case in [
            "",
            "   \n\n",
            "[ NULL ]",
            "[NULL]",
            "null",
            "\"CFBundleIdentifier\"=[ NULL ]",
            "\"CFBundleIdentifier\" = [ NULL ]\n",
            "\"CFBundleIdentifier\"=\"\"",
            "\"CFBundleIdentifier\"=\"[ NULL ]\"",
            "\"CFBundleIdentifier\"=\"com.apple.Terminal\"; rm -rf",
            "\"CFBundleIdentifier\"=\"com apple.Terminal\"",
            "\"CFBundleIdentifier\"=\"com.apple.Terminal\" extra",
            "\"CFBundleName\"=\"Terminal\"",
            "lsappinfo: unknown option",
        ] {
            assert_eq!(
                parse_lsappinfo_bundle_id(none_case),
                None,
                "expected None for {none_case:?}"
            );
        }
    }

    #[test]
    fn parse_lsappinfo_asn_cases() {
        assert_eq!(
            parse_lsappinfo_asn("ASN:0x0-0x1f01f:\n"),
            Some("ASN:0x0-0x1f01f:".to_string())
        );
        assert_eq!(
            parse_lsappinfo_asn("\"ASN:0x0-0x10010:\"\n"),
            Some("ASN:0x0-0x10010:".to_string())
        );
        assert_eq!(
            parse_lsappinfo_asn("  ASN:0x0-0x5a85a8:  "),
            Some("ASN:0x0-0x5a85a8:".to_string())
        );
        for none_case in [
            "",
            "   \n",
            "[ NULL ]",
            "ASN:",
            "PID:1234",
            "ASN:0x0-0x1f01f;id",
            "-a",
        ] {
            assert_eq!(
                parse_lsappinfo_asn(none_case),
                None,
                "expected None for {none_case:?}"
            );
        }
    }

    #[test]
    fn base64_decode_round_trips() {
        assert_eq!(base64_decode("TWFu").unwrap(), b"Man");
        assert_eq!(base64_decode("TWE=").unwrap(), b"Ma");
        assert_eq!(base64_decode("TQ==").unwrap(), b"M");
        assert_eq!(base64_decode("").unwrap(), b"");
        // PNG magic as returned by Page.captureScreenshot.
        assert_eq!(
            base64_decode("iVBORw0KGgo=").unwrap(),
            [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
        );
        assert!(base64_decode("TWF").is_none()); // bad length
        assert!(base64_decode("TW=F").is_none()); // padding mid-chunk
        assert!(base64_decode("T W F u").is_none()); // whitespace rejected
        assert!(base64_decode("####").is_none()); // outside alphabet
    }

    /// Regression guard: the CDP driver must never route through the
    /// focus-stealing CDP entry points. `chromiumoxide::Page::screenshot`
    /// sends `Target.activateTarget` and `Page::bring_to_front` sends
    /// `Page.bringToFront`; both activate the Chromium window on macOS.
    /// Reads `cdp_driver.rs` and fails if any of those identifiers
    /// appear outside comments.
    #[test]
    fn driver_source_never_steals_focus() {
        const SRC: &str = include_str!("cdp_driver.rs");
        let stripped = strip_comments(SRC);
        for bad in [
            "ActivateTargetParams",
            "BringToFrontParams",
            "bring_to_front",
            "bringToFront",
            ".activate(",
            "Page::screenshot",
            "page.screenshot(",
        ] {
            assert!(
                !stripped.contains(bad),
                "cdp_driver.rs uses focus-stealing CDP path: {bad}"
            );
        }
    }

    /// Remove `//` line comments and `/* */` block comments. String
    /// literals in cdp_driver.rs contain `//` only inside URLs, which
    /// never carry the forbidden identifiers above, so line stripping is
    /// sufficient there.
    fn strip_comments(src: &str) -> String {
        let mut out = String::with_capacity(src.len());
        let mut chars = src.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '/' && chars.peek() == Some(&'/') {
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
            } else if c == '/' && chars.peek() == Some(&'*') {
                chars.next();
                let mut prev = '\0';
                for c in chars.by_ref() {
                    if prev == '*' && c == '/' {
                        break;
                    }
                    prev = c;
                }
            } else {
                out.push(c);
            }
        }
        out
    }
}
