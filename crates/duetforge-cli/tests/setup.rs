use serde_json::{json, Value};
use std::{fs, path::Path, process::Command};

fn setup(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_duetforge"));
    cmd.arg("setup")
        .env("DUETFORGE_HOME", home)
        .env_remove("DUETFORGE_BROWSER_ATTACH")
        .env_remove("DUETFORGE_DISPLAY_BOUNDS");
    cmd
}

fn save(cmd: &mut Command) -> Value {
    let output = cmd.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

fn reject(cmd: &mut Command) {
    let output = cmd.output().unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(output.stdout.is_empty());
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["code"], "invalid_arguments");
}

fn config(home: &Path) -> toml::Table {
    fs::read_to_string(home.join("browser.toml"))
        .unwrap()
        .parse()
        .unwrap()
}

#[test]
fn attach_selects_cdp_and_persists_normalized_endpoint() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("new-home");
    let result = save(
        setup(&home)
            .env("DUETFORGE_BROWSER_ATTACH", "http://localhost:9222")
            .args(["--attach", "http://127.0.0.1:9333/"]),
    );
    assert_eq!(result["config"], json!(home.join("browser.toml")));
    duetforge_workspace::open_home(&home).unwrap();
    assert_eq!(result["browser"], "cdp");
    assert_eq!(result["display"], "attached");
    let saved = config(&home);
    assert_eq!(saved["browser"].as_str(), Some("cdp"));
    assert_eq!(saved["display"].as_str(), Some("auto"));
    assert_eq!(saved["attach"].as_str(), Some("http://127.0.0.1:9333"));
}

#[test]
fn cdp_requires_a_valid_endpoint_before_creating_config() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    reject(setup(home).args(["--browser", "cdp"]));
    reject(
        setup(home)
            .args(["--browser", "cdp"])
            .env("DUETFORGE_BROWSER_ATTACH", "http://example.org:9222"),
    );
    assert!(!home.join("browser.toml").exists());
}

#[test]
fn invalid_setup_preserves_existing_config() {
    let dir = tempfile::tempdir().unwrap();
    let home = &dir.path().join("new-home");
    save(
        setup(home)
            .args(["--browser", "cdp"])
            .env("DUETFORGE_BROWSER_ATTACH", "http://[::1]:9222"),
    );
    assert_eq!(config(home)["attach"].as_str(), Some("http://[::1]:9222"));
    let path = home.join("browser.toml");
    let original = fs::read(&path).unwrap();
    for args in [
        &["--attach", "http://example.org:9222"][..],
        &["--attach", "http://localhost:65536"],
        &["--attach", "http://localhost:9222/?debug=1"],
        &["--attach", "http://localhost:9222", "--browser", "chrome"],
        &["--attach", "http://localhost:9222", "--display", "headless"],
    ] {
        reject(setup(home).args(args));
        assert_eq!(fs::read(&path).unwrap(), original, "{args:?}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn virtual_display_validates_bounds_and_replaces_cdp_settings() {
    let dir = tempfile::tempdir().unwrap();
    let home = &dir.path().join("new-home");
    let chromium = dir.path().join("chromium");
    std::os::unix::fs::symlink("/bin/true", &chromium).unwrap();
    let virtual_setup = |bounds: &str| {
        let mut cmd = setup(home);
        cmd.env("PATH", dir.path())
            .env("DUETFORGE_DISPLAY_BOUNDS", bounds)
            .args(["--browser", "chromium", "--display", "virtual"]);
        cmd
    };
    reject(&mut virtual_setup("0,0,0,1080"));
    assert!(!home.join("browser.toml").exists());
    save(setup(home).args(["--attach", "http://localhost:9222"]));
    let result = save(&mut virtual_setup("-1920,0,1920,1080"));
    assert_eq!(result["executable"], json!(chromium));
    assert_eq!(result["bounds"], json!([-1920, 0, 1920, 1080]));
    let saved = config(home);
    assert_eq!(saved["browser"].as_str(), Some("chromium"));
    assert_eq!(saved["display"].as_str(), Some("virtual"));
    assert!(!saved.contains_key("attach"));
}
