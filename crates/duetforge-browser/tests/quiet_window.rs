//! Wire-level guard for an attached browser. A scripted CDP endpoint
//! records every method the driver sends and every HTTP path it requests,
//! so any call that could raise, activate, move or open a window fails here.

use duetforge_browser::cdp_driver::CdpDriver;
use duetforge_browser::driver::{BrowserDriver, DriverConfig, Provider};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use tungstenite::{accept, Message};

const RAISING_METHODS: &[&str] = &[
    "Page.bringToFront",
    "Target.activateTarget",
    "Browser.setWindowBounds",
    "Input.dispatchMouseEvent",
    "Input.dispatchKeyEvent",
    "Input.dispatchTouchEvent",
    "Input.insertText",
];

#[derive(Default)]
struct Wire {
    methods: Vec<(String, Value)>,
    http: Vec<String>,
}

struct FakeChrome {
    port: u16,
    wire: Arc<Mutex<Wire>>,
}

struct Target {
    id: String,
    url: String,
}

struct Script {
    targets: Vec<Target>,
    created: usize,
    loaders: usize,
}

fn target_info(t: &Target) -> Value {
    json!({
        "targetId": t.id, "type": "page", "title": "", "url": t.url,
        "attached": false, "canAccessOpener": false,
    })
}

fn frame(t: &Target, loader: &str) -> Value {
    json!({
        "id": format!("F-{}", t.id), "loaderId": loader, "url": t.url,
        "domainAndRegistry": "", "securityOrigin": "", "mimeType": "text/html",
        "secureContextType": "Secure", "crossOriginIsolatedContextType": "NotIsolated",
        "gatedAPIFeatures": [],
    })
}

fn event(method: &str, params: Value, session: Option<&str>) -> Value {
    let mut v = json!({"method": method, "params": params});
    if let Some(s) = session {
        v["sessionId"] = json!(s);
    }
    v
}

fn lifecycle(t: &Target, loader: &str, session: &str, names: &[&str]) -> Vec<Value> {
    names
        .iter()
        .map(|name| {
            event(
                "Page.lifecycleEvent",
                json!({
                    "frameId": format!("F-{}", t.id), "loaderId": loader,
                    "name": name, "timestamp": 1.0,
                }),
                Some(session),
            )
        })
        .collect()
}

fn evaluate(expression: &str, url: &str) -> Value {
    let value = if expression.contains("const grab") {
        json!({"url": url, "title": "", "headings": [], "inputs": [], "buttons": [], "links": [], "keyed": []})
    } else if expression.contains("readyState") || expression.contains("some(el =>") {
        json!(true)
    } else if expression.contains("data-channel-id") {
        json!([{"id": "chan_abcdefgh", "name": "bott", "href": "/duet/chan_abcdefgh"}])
    } else {
        json!([])
    };
    let kind = if value.is_boolean() {
        "boolean"
    } else {
        "object"
    };
    json!({"result": {"type": kind, "value": value}})
}

impl Script {
    fn reply(&mut self, msg: &Value) -> Vec<Value> {
        let id = msg["id"].clone();
        let session = msg["sessionId"].as_str().map(str::to_string);
        let params = &msg["params"];
        let target_of = |script: &Script, session: &Option<String>| -> Option<usize> {
            let tid = session.as_deref()?.strip_prefix("S-")?;
            script.targets.iter().position(|t| t.id == tid)
        };
        let ok = |result: Value| {
            let mut v = json!({"id": id, "result": result});
            if let Some(s) = &session {
                v["sessionId"] = json!(s);
            }
            v
        };
        match msg["method"].as_str().unwrap_or("") {
            "Target.setDiscoverTargets" => {
                let mut out = vec![ok(json!({}))];
                for t in &self.targets {
                    out.push(event(
                        "Target.targetCreated",
                        json!({"targetInfo": target_info(t)}),
                        None,
                    ));
                }
                out
            }
            "Target.attachToTarget" => {
                let tid = params["targetId"].as_str().unwrap_or("").to_string();
                let sid = format!("S-{tid}");
                let info = self
                    .targets
                    .iter()
                    .find(|t| t.id == tid)
                    .map(target_info)
                    .unwrap_or(Value::Null);
                vec![
                    ok(json!({"sessionId": sid})),
                    event(
                        "Target.attachedToTarget",
                        json!({"sessionId": sid, "targetInfo": info, "waitingForDebugger": false}),
                        None,
                    ),
                ]
            }
            "Target.createTarget" => {
                self.created += 1;
                let t = Target {
                    id: format!("NEW{}", self.created),
                    url: "about:blank".into(),
                };
                let out = vec![
                    event(
                        "Target.targetCreated",
                        json!({"targetInfo": target_info(&t)}),
                        None,
                    ),
                    ok(json!({"targetId": t.id})),
                ];
                self.targets.push(t);
                out
            }
            "Page.close" | "Target.closeTarget" => {
                let mut out = vec![ok(json!({}))];
                if let Some(i) = target_of(self, &session) {
                    let t = self.targets.remove(i);
                    out.push(event(
                        "Target.targetDestroyed",
                        json!({"targetId": t.id}),
                        None,
                    ));
                }
                out
            }
            "Page.getFrameTree" => match target_of(self, &session) {
                Some(i) => vec![ok(
                    json!({"frameTree": {"frame": frame(&self.targets[i], "L0")}}),
                )],
                None => vec![ok(json!({}))],
            },
            "Page.setLifecycleEventsEnabled" => {
                let mut out = vec![ok(json!({}))];
                if let (Some(i), Some(s)) = (target_of(self, &session), &session) {
                    out.extend(lifecycle(
                        &self.targets[i],
                        "L0",
                        s,
                        &["init", "DOMContentLoaded", "load"],
                    ));
                }
                out
            }
            "Page.createIsolatedWorld" => vec![ok(json!({"executionContextId": 1}))],
            "Page.navigate" => {
                self.loaders += 1;
                let loader = format!("L{}", self.loaders);
                let mut out = Vec::new();
                if let (Some(i), Some(s)) = (target_of(self, &session), &session) {
                    self.targets[i].url =
                        params["url"].as_str().unwrap_or("about:blank").to_string();
                    let t = &self.targets[i];
                    out.push(ok(
                        json!({"frameId": format!("F-{}", t.id), "loaderId": loader}),
                    ));
                    out.push(event(
                        "Page.frameNavigated",
                        json!({"frame": frame(t, &loader), "type": "Navigation"}),
                        Some(s),
                    ));
                    out.extend(lifecycle(
                        t,
                        &loader,
                        s,
                        &["init", "DOMContentLoaded", "load"],
                    ));
                } else {
                    out.push(ok(json!({})));
                }
                out
            }
            "Runtime.evaluate" => {
                let url = target_of(self, &session)
                    .map(|i| self.targets[i].url.clone())
                    .unwrap_or_default();
                vec![ok(evaluate(
                    params["expression"].as_str().unwrap_or(""),
                    &url,
                ))]
            }
            "Page.captureScreenshot" => vec![ok(json!({"data": "cG5nIGJ5dGVz"}))],
            _ => vec![ok(json!({}))],
        }
    }
}

fn serve_websocket(stream: TcpStream, wire: Arc<Mutex<Wire>>, pages: Vec<(String, String)>) {
    let Ok(mut ws) = accept(stream) else { return };
    let mut script = Script {
        targets: pages
            .into_iter()
            .map(|(id, url)| Target { id, url })
            .collect(),
        created: 0,
        loaders: 0,
    };
    while let Ok(message) = ws.read() {
        let Message::Text(text) = message else {
            continue;
        };
        let Ok(msg) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        wire.lock().unwrap().methods.push((
            msg["method"].as_str().unwrap_or("").to_string(),
            msg["params"].clone(),
        ));
        for out in script.reply(&msg) {
            if ws.send(Message::Text(out.to_string())).is_err() {
                return;
            }
        }
    }
}

fn serve_http(mut stream: TcpStream, wire: &Mutex<Wire>, port: u16, pages: &[(String, String)]) {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).unwrap_or(0) == 0 {
            return;
        }
        head.push(byte[0]);
    }
    let first = String::from_utf8_lossy(&head)
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    wire.lock().unwrap().http.push(first.clone());
    if !first.ends_with("HTTP/1.1") {
        return;
    }
    let body = match first.split_whitespace().nth(1) {
        Some("/json/version") => json!({
            "Browser": "Chrome/159.0.0.0",
            "Protocol-Version": "1.3",
            "User-Agent": "Mozilla/5.0",
            "V8-Version": "15.9",
            "WebKit-Version": "537.36",
            "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/browser/fake"),
        }),
        Some("/json/list") => Value::Array(
            pages
                .iter()
                .map(|(id, url)| json!({"id": id, "type": "page", "url": url, "title": "Duet"}))
                .collect(),
        ),
        _ => json!({}),
    }
    .to_string();
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type:application/json; charset=UTF-8\r\nContent-Length:{}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(reply.as_bytes());
}

impl FakeChrome {
    fn spawn(pages: Vec<(&str, &str)>) -> Self {
        let pages: Vec<(String, String)> = pages
            .into_iter()
            .map(|(id, url)| (id.to_string(), url.to_string()))
            .collect();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let wire = Arc::new(Mutex::new(Wire::default()));
        let shared = wire.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut peek = [0u8; 64];
                let n = stream.peek(&mut peek).unwrap_or(0);
                let is_socket = String::from_utf8_lossy(&peek[..n]).contains("/devtools/");
                let (wire, pages) = (shared.clone(), pages.clone());
                std::thread::spawn(move || {
                    if is_socket {
                        serve_websocket(stream, wire, pages)
                    } else {
                        serve_http(stream, &wire, port, &pages)
                    }
                });
            }
        });
        FakeChrome { port, wire }
    }

    fn driver(&self, channel: Option<&str>) -> CdpDriver {
        let base = std::env::temp_dir().join(format!(
            "duetforge-quiet-window-{}-{}",
            std::process::id(),
            self.port
        ));
        std::fs::create_dir_all(&base).unwrap();
        let mut cfg = DriverConfig::new(
            Provider::Duetomation,
            base.join("profile"),
            base.join("receipts"),
        );
        cfg.attach = Some(format!("http://127.0.0.1:{}", self.port));
        cfg.channel = channel.map(str::to_string);
        cfg.timeout = std::time::Duration::from_secs(5);
        CdpDriver::new(cfg)
    }

    fn methods(&self) -> Vec<(String, Value)> {
        self.wire.lock().unwrap().methods.clone()
    }

    fn http(&self) -> Vec<String> {
        self.wire.lock().unwrap().http.clone()
    }
}

fn assert_quiet(chrome: &FakeChrome) {
    for (method, _) in chrome.methods() {
        assert!(
            !RAISING_METHODS.contains(&method.as_str()),
            "window-raising CDP method sent: {method}"
        );
    }
    for line in chrome.http() {
        let path = line.split_whitespace().nth(1).unwrap_or("");
        assert!(
            path == "/json/version" || path == "/json/list",
            "unexpected DevTools HTTP request: {line}"
        );
    }
    for (method, params) in chrome.methods() {
        if method == "Target.createTarget" {
            assert_eq!(
                params["background"],
                json!(true),
                "foreground tab: {params}"
            );
            assert_eq!(params["newWindow"], json!(false), "new window: {params}");
        }
    }
}

#[tokio::test]
async fn status_never_opens_a_session_on_the_browser() {
    let chrome = FakeChrome::spawn(vec![("OWNER", "https://claude.ai/duet/chan_abcdefgh")]);
    let status = chrome.driver(None).status().await;
    assert!(status.ready, "{status:?}");
    assert!(
        chrome.methods().is_empty(),
        "status sent CDP: {:?}",
        chrome.methods()
    );
    assert_quiet(&chrome);
}

#[tokio::test]
async fn tool_flow_never_raises_or_opens_a_window() {
    let chrome = FakeChrome::spawn(vec![("OWNER", "https://claude.ai/duet/chan_abcdefgh")]);
    let driver = chrome.driver(None);

    assert!(driver.status().await.ready);
    let channels = driver.list_channels().await.unwrap();
    assert_eq!(channels.len(), 1);
    driver.read_thread(Some("chan_abcdefgh"), 5).await.unwrap();
    let dump = driver.dump_page(None).await.unwrap();
    assert!(dump.url.contains("claude.ai"));
    let shot = driver.screenshot(false).await.unwrap();
    assert_eq!(shot, b"png bytes");
    driver.close().await.unwrap();

    let methods = chrome.methods();
    let names: Vec<&str> = methods.iter().map(|(m, _)| m.as_str()).collect();
    assert_eq!(
        names
            .iter()
            .filter(|m| **m == "Target.createTarget")
            .count(),
        1,
        "one background tab per session: {names:?}"
    );
    assert!(names.contains(&"Page.navigate"), "{names:?}");
    assert!(names.contains(&"Page.captureScreenshot"), "{names:?}");
    assert!(
        methods
            .iter()
            .any(|(m, p)| m == "Emulation.setFocusEmulationEnabled" && p["enabled"] == json!(true)),
        "page focus must be emulated, not real: {names:?}"
    );
    assert_quiet(&chrome);
}
