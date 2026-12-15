//! SessionBridge tests: runner flags, `judge`, and the child-process
//! implementation driven by a fake `claude` stand-in (the bridge
//! runner uses stand-ins the same way — `DUET_BRIDGE_CLAUDE`).

use duetforge_connect::bridge::*;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

static N: AtomicUsize = AtomicUsize::new(0);

struct TempRoot(PathBuf);
impl TempRoot {
    fn new(tag: &str) -> Self {
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "duetforge-bridge-test-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempRoot(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    p
}

#[test]
fn flags_match_runner_shape() {
    let cfg = BridgeConfig::default();
    let read = read_only_flags(&cfg);
    let pos =
        |flags: &[String], needle: &str| flags.iter().position(|f| f == needle).expect(needle);
    assert_eq!(read[pos(&read, "--permission-mode") + 1], "dontAsk");
    assert!(read.iter().any(|f| f == "--strict-mcp-config"));
    assert_eq!(read[pos(&read, "--allowedTools") + 1], "Read");
    assert!(read.iter().any(|f| f == "Bash") && read.iter().any(|f| f == "--disallowedTools"));
    let settings: serde_json::Value =
        serde_json::from_str(&read[pos(&read, "--settings") + 1]).unwrap();
    assert_eq!(settings["env"]["ENABLE_CLAUDEAI_MCP_SERVERS"], "false");
    assert!(read.iter().any(|f| f.contains("You are read-only")));
    // the bridge token never enters the child settings env
    let mut cfg2 = BridgeConfig::default();
    cfg2.env.insert("DUET_BRIDGE_TOKEN".into(), "secret".into());
    let settings2: serde_json::Value = serde_json::from_str(
        &read_only_flags(&cfg2)[pos(&read_only_flags(&cfg2), "--settings") + 1],
    )
    .unwrap();
    assert!(settings2["env"].get("DUET_BRIDGE_TOKEN").is_none());

    let work = work_flags(&cfg);
    assert_eq!(work[pos(&work, "--permission-mode") + 1], "auto");
    let wsettings: serde_json::Value =
        serde_json::from_str(&work[pos(&work, "--settings") + 1]).unwrap();
    assert_eq!(wsettings["permissions"]["denyInsteadOfPrompting"], true);
}

#[test]
fn judge_table() {
    assert_eq!(judge(0, " answer ", "", 10).unwrap(), "answer");
    assert!(matches!(
        judge(-1, "", "", 10),
        Err(BridgeError::Timeout { secs: 10 })
    ));
    assert!(matches!(
        judge(1, "", "please run /login", 10),
        Err(BridgeError::AuthRequired)
    ));
    assert!(matches!(
        judge(1, "OAuth token expired", "", 10),
        Err(BridgeError::AuthRequired)
    ));
    assert!(matches!(
        judge(3, "", "boom", 10),
        Err(BridgeError::Failed { code: 3, .. })
    ));
    assert!(matches!(
        judge(0, "  ", "", 10),
        Err(BridgeError::EmptyOutput)
    ));
    assert_eq!(clamp_wait_seconds(999), 45);
    assert_eq!(clamp_wait_seconds(0), 0);
    assert_eq!(clamp_wait_seconds(12), 12);
}

#[tokio::test(flavor = "current_thread")]
async fn child_process_bridge_lifecycle() {
    let tmp = TempRoot::new("life");
    let ws = tmp.path().join("proj");
    std::fs::create_dir_all(&ws).unwrap();
    // fake claude: swallow stdin, print a fixed reply
    let fake = write_script(
        tmp.path(),
        "fake-claude",
        "#!/bin/sh\ncat >/dev/null\necho 'hello from claude'\n",
    );
    let cfg = BridgeConfig {
        program: fake.display().to_string(),
        ..Default::default()
    };
    let mut bridge = ChildProcessSessionBridge::new(cfg);

    let session = bridge
        .start_session(StartSessionRequest::new("main", ws.clone()))
        .await
        .expect("start");
    assert!(session.connected);
    assert_eq!(session.mode, SessionMode::Read);
    let listed = bridge.list_sessions().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, session.id);

    let reply = bridge
        .send_message(&session.id, "say hello", 30)
        .await
        .expect("send");
    assert_eq!(reply.text, "hello from claude");
    assert_eq!(reply.role, "assistant");

    // inbox: start reply + send reply; reading drains
    let inbox = bridge.read_messages(None).await.unwrap();
    assert_eq!(inbox.len(), 2);
    assert!(bridge.read_messages(None).await.unwrap().is_empty());

    assert!(bridge.end_session(&session.id).await.unwrap());
    assert!(!bridge.end_session(&session.id).await.unwrap());
    assert!(matches!(
        bridge.send_message(&session.id, "again", 5).await,
        Err(BridgeError::UnknownSession(_))
    ));
    assert!(bridge.list_sessions().await.unwrap().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn child_process_bridge_auth_failure_and_off_switch() {
    let tmp = TempRoot::new("auth");
    let ws = tmp.path().join("proj");
    std::fs::create_dir_all(&ws).unwrap();
    let fake = write_script(
        tmp.path(),
        "fake-claude-auth",
        "#!/bin/sh\ncat >/dev/null\necho 'please run /login' >&2\nexit 3\n",
    );
    let off = tmp.path().join("duet-bridge.OFF");
    let cfg = BridgeConfig {
        program: fake.display().to_string(),
        off_file: Some(off.clone()),
        ..Default::default()
    };
    let mut bridge = ChildProcessSessionBridge::new(cfg);

    std::fs::write(&off, "").unwrap();
    assert!(matches!(
        bridge
            .start_session(StartSessionRequest::new("x", ws.clone()))
            .await,
        Err(BridgeError::Disabled)
    ));
    std::fs::remove_file(&off).unwrap();
    assert!(matches!(
        bridge
            .start_session(StartSessionRequest::new("x", ws.clone()))
            .await,
        Err(BridgeError::AuthRequired)
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn child_process_bridge_missing_workspace_and_program() {
    let tmp = TempRoot::new("missing");
    let cfg = BridgeConfig {
        program: tmp.path().join("no-such-program").display().to_string(),
        ..Default::default()
    };
    let mut bridge = ChildProcessSessionBridge::new(cfg);
    assert!(matches!(
        bridge
            .start_session(StartSessionRequest::new("x", tmp.path().join("gone")))
            .await,
        Err(BridgeError::NoWorkspace(_))
    ));
    let ws = tmp.path().to_path_buf();
    assert!(matches!(
        bridge
            .start_session(StartSessionRequest::new("x", ws))
            .await,
        Err(BridgeError::Spawn(_))
    ));
    // named workspace lookup
    let mut cfg = BridgeConfig {
        program: tmp.path().join("no-such-program").display().to_string(),
        ..Default::default()
    };
    cfg.workspaces
        .insert("proj".into(), tmp.path().to_path_buf());
    let mut bridge2 = ChildProcessSessionBridge::new(cfg);
    assert!(matches!(
        bridge2
            .start_session(StartSessionRequest::named_workspace("x", "proj"))
            .await,
        Err(BridgeError::Spawn(_))
    ));
    assert!(matches!(
        bridge2
            .start_session(StartSessionRequest::named_workspace("x", "nope"))
            .await,
        Err(BridgeError::NoWorkspace(_))
    ));
}
