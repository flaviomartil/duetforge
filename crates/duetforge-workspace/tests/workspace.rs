//! Parity tests for home init / orphan guard / openapi / backup.
//! Temp dirs are hand-rolled (no tempfile dep in the workspace).

use duetforge_workspace::{
    backup_items, backup_ready, classify_home, initialize_home, missing_required_backup_items,
    open_home, HomeState, WorkspaceError,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

struct TempHome(PathBuf);

impl TempHome {
    fn new(tag: &str) -> TempHome {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("duetforge-ws-{}-{tag}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp root");
        // Owner-only root so private-dir checks on children are meaningful.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        TempHome(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
    fn home(&self) -> PathBuf {
        self.0.join(".duetforge")
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write_file(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("parent");
    }
    std::fs::write(path, bytes).expect("write");
}

#[cfg(unix)]
fn chmod(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod");
}

const FAKE_KEY: &str = "Ab3dEf6hJkLmNoPqRsTuVwXyZ0123456789_-extra-pad35"; // >=40 url-safe

#[test]
fn fresh_init_creates_private_home_and_key_but_not_ledger() {
    let t = TempHome::new("fresh");
    let home = t.home();
    assert_eq!(classify_home(&home), HomeState::Fresh);

    let ws = initialize_home(&home).expect("init");
    assert_eq!(ws.home, home);
    assert_eq!(ws.ledger_path, home.join("ledger.sqlite"));
    assert_eq!(ws.owner_key_path, home.join("owner_key"));
    assert!(home.is_dir());
    assert!(ws.owner_key_path.is_file());
    // Ledger is duetforge-ledger's to create, not ours.
    assert!(!ws.ledger_path.exists());
    let key = ws.owner_key.expect("owner key loaded");
    assert!(duetforge_workspace::valid_owner_key(&key));
    assert_eq!(key.len(), 43);

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let md = std::fs::metadata(&home).unwrap();
        assert_eq!(md.mode() & 0o077, 0, "home must be 0700");
        let kmd = std::fs::metadata(&ws.owner_key_path).unwrap();
        assert_eq!(kmd.mode() & 0o077, 0, "key must be 0600");
    }
    // Untouched ledger shows up as a required-but-missing backup item.
    let missing = missing_required_backup_items(&home);
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0].relative, PathBuf::from("ledger.sqlite"));
    assert!(!backup_ready(&home));
}

#[test]
fn init_is_idempotent_and_never_rotates_the_key() {
    let t = TempHome::new("idem");
    let home = t.home();
    let first = initialize_home(&home).expect("first init");
    let key_bytes = std::fs::read(&first.owner_key_path).unwrap();

    let second = initialize_home(&home).expect("second init");
    assert_eq!(second.owner_key, first.owner_key);
    assert_eq!(std::fs::read(&second.owner_key_path).unwrap(), key_bytes);
    // Key-only state is still resumable (ledger not yet created).
    assert_eq!(classify_home(&home), HomeState::OrphanKeyOnly);
}

#[test]
fn orphan_ledger_refuses_auto_init_and_creates_nothing() {
    let t = TempHome::new("orphan");
    let home = t.home();
    std::fs::create_dir_all(&home).unwrap();
    #[cfg(unix)]
    chmod(&home, 0o700);
    write_file(&home.join("ledger.sqlite"), b"not a real db");
    assert_eq!(classify_home(&home), HomeState::OrphanLedger);

    // init path
    let err = initialize_home(&home).unwrap_err();
    match &err {
        WorkspaceError::OrphanedHome {
            ledger, owner_key, ..
        } => {
            assert!(ledger.ends_with("ledger.sqlite"));
            assert!(owner_key.ends_with("owner_key"));
        }
        other => panic!("expected OrphanedHome, got {other:?}"),
    }
    assert_eq!(err.code(), "orphaned_home");
    let msg = err.to_string();
    assert!(msg.contains("restore the owner key from backup"), "{msg}");
    // Nothing was minted against the existing ledger.
    assert!(!home.join("owner_key").exists());

    // open path refuses too, with the same guard.
    let err = open_home(&home).unwrap_err();
    assert_eq!(err.code(), "orphaned_home");
    assert!(!home.join("owner_key").exists());
}

#[test]
fn missing_key_on_serve_is_an_error_not_a_mint() {
    let t = TempHome::new("missing");
    let home = t.home();
    std::fs::create_dir_all(&home).unwrap();
    #[cfg(unix)]
    chmod(&home, 0o700);
    // Ledger + key both absent: open must not auto-create.
    let err = open_home(&home).unwrap_err();
    assert_eq!(err.code(), "missing_owner_key");
    assert!(!home.join("owner_key").exists());
    // But a nonexistent home is also missing-key, never created by open.
    let err = open_home(&t.path().join("nope")).unwrap_err();
    assert_eq!(err.code(), "missing_owner_key");
}

#[test]
fn existing_key_is_validated_and_never_regenerated() {
    let t = TempHome::new("keyval");
    let home = t.home();
    std::fs::create_dir_all(&home).unwrap();
    #[cfg(unix)]
    chmod(&home, 0o700);
    let key_path = home.join("owner_key");
    write_file(&key_path, format!("{FAKE_KEY}\n").as_bytes());
    #[cfg(unix)]
    chmod(&key_path, 0o600);

    let ws = initialize_home(&home).expect("init with pre-seeded key");
    assert_eq!(ws.owner_key.as_deref(), Some(FAKE_KEY));
    assert_eq!(
        std::fs::read_to_string(&key_path).unwrap().trim(),
        FAKE_KEY,
        "key bytes must be preserved"
    );

    // Corrupt the key: both init and open must refuse, bytes untouched.
    write_file(&key_path, b"short\n");
    #[cfg(unix)]
    chmod(&key_path, 0o600);
    assert_eq!(
        initialize_home(&home).unwrap_err().code(),
        "invalid_owner_key"
    );
    assert_eq!(open_home(&home).unwrap_err().code(), "invalid_owner_key");
    assert_eq!(std::fs::read(&key_path).unwrap(), b"short\n");
}

#[test]
fn loose_key_permissions_are_refused() {
    let t = TempHome::new("loosekey");
    let home = t.home();
    std::fs::create_dir_all(&home).unwrap();
    #[cfg(unix)]
    chmod(&home, 0o700);
    let key_path = home.join("owner_key");
    write_file(&key_path, format!("{FAKE_KEY}\n").as_bytes());
    #[cfg(unix)]
    chmod(&key_path, 0o644);
    let err = open_home(&home).unwrap_err();
    assert_eq!(err.code(), "invalid_owner_key");
    assert!(err.to_string().contains("0600"), "{err}");
}

#[test]
fn loose_home_permissions_are_refused() {
    let t = TempHome::new("loosehome");
    let home = t.home();
    std::fs::create_dir_all(&home).unwrap();
    write_file(&home.join("ledger.sqlite"), b"db");
    write_file(&home.join("owner_key"), format!("{FAKE_KEY}\n").as_bytes());
    #[cfg(unix)]
    {
        chmod(&home.join("owner_key"), 0o600);
        chmod(&home, 0o755);
    }
    #[cfg(unix)]
    {
        let err = open_home(&home).unwrap_err();
        assert_eq!(err.code(), "invalid_home");
        assert!(err.to_string().contains("0700"), "{err}");
    }
}

#[test]
fn backup_lists_ledger_and_key_and_tracks_wal_siblings() {
    let t = TempHome::new("backup");
    let home = t.home();
    let ws = initialize_home(&home).expect("init");
    write_file(&ws.ledger_path, b"db-bytes");
    write_file(&home.join("ledger.sqlite-wal"), b"wal");
    write_file(&home.join("ledger.sqlite-shm"), b"shm");

    assert!(backup_ready(&home));
    let items = backup_items(&home);
    let kinds: Vec<_> = items.iter().map(|i| i.kind).collect();
    assert_eq!(kinds.len(), 4);
    assert_eq!(kinds[0], duetforge_workspace::BackupKind::Ledger);
    assert_eq!(kinds[1], duetforge_workspace::BackupKind::OwnerKey);
    assert_eq!(kinds[2], duetforge_workspace::BackupKind::LedgerWal);
    assert_eq!(kinds[3], duetforge_workspace::BackupKind::LedgerShm);
    assert!(items.iter().all(|i| i.exists));
    assert_eq!(items[0].bytes, Some(8));
    // Method form agrees.
    assert_eq!(ws.backup_items().len(), 4);
    assert!(ws.missing_backup_items().is_empty());

    std::fs::remove_file(&ws.owner_key_path).unwrap();
    assert!(!backup_ready(&home));
    let missing = missing_required_backup_items(&home);
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0].kind, duetforge_workspace::BackupKind::OwnerKey);
}


#[test]
fn openapi_grants_add_workspace_routes_with_identity() {
    use duetforge_workspace::{build_connector_openapi, WorkspaceGrant};
    let read = build_connector_openapi("h.example", WorkspaceGrant::Read, false).unwrap();
    let paths = read["paths"].as_object().unwrap();
    assert!(paths.contains_key("/work/workspace_read"));
    assert!(paths.contains_key("/work/workspace_list"));
    assert!(!paths.contains_key("/work/workspace_write"));
    assert!(!paths.contains_key("/work/workspace_exec"));

    let exec = build_connector_openapi("h.example", WorkspaceGrant::Exec, true).unwrap();
    let paths = exec["paths"].as_object().unwrap();
    assert!(paths.contains_key("/work/workspace_exec"));
    assert!(paths.contains_key("/work/skill_read"));
    let req = paths["/work/workspace_read"]["post"]["requestBody"]["content"]["application/json"]
        ["schema"]
        .clone();
    assert_eq!(req["required"][0], "id");
    assert_eq!(req["required"][1], "ticket");
    assert_eq!(req["required"][2], "path");
    assert_eq!(
        exec["info"]["description"],
        duetforge_workspace::openapi::OMP_GUIDE
    );

    // Invalid host surfaces the spec message.
    let err =
        build_connector_openapi("https://h.example", WorkspaceGrant::None, false).unwrap_err();
    assert_eq!(err.code(), "invalid_connector_host");
    assert!(err.to_string().contains("DNS name"), "{err}");
}

#[test]
fn json_rendering_is_pretty_with_trailing_newline() {
    let s = duetforge_workspace::connector_openapi_json(
        "connector.example.com",
        duetforge_workspace::WorkspaceGrant::None,
        false,
    )
    .unwrap();
    assert!(
        s.starts_with("{\n  \"components\""),
        "sorted pretty JSON: {s:.80}"
    );
    assert!(s.ends_with("}\n"));
    let parsed: serde_json::Value = serde_json::from_str(&s).unwrap();
    assert_eq!(parsed["info"]["title"], "DuetForge");
}

#[test]
fn config_round_trip_uses_core_paths() {
    let t = TempHome::new("config");
    let home = t.home();
    let cfg = duetforge_core::Config {
        home: home.clone(),
        port: 8787,
        owner_key: None,
        mode: duetforge_core::Mode::Browser,
        duet_cap: None,
        duet_api_base: String::new(),
        chromium_args: vec![],
    };
    let ws = duetforge_workspace::Workspace::init_from_config(&cfg).expect("init from config");
    assert_eq!(ws.ledger_path, cfg.ledger_path());
    assert_eq!(ws.owner_key_path, cfg.owner_key_path());
    let opened = duetforge_workspace::Workspace::open_from_config(&cfg).expect("open");
    assert_eq!(opened.owner_key, ws.owner_key);
    // Debug must not leak the key.
    let dbg = format!("{ws:?}");
    assert!(!dbg.contains(ws.owner_key.as_deref().unwrap()));
    assert!(dbg.contains("<redacted>"));
}
