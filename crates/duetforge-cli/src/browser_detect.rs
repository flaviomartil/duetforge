use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
};

const BROWSERS: [&str; 3] = ["chrome", "chromium", "opera"];

pub(crate) fn detect(adapter: &str) -> Result<PathBuf, String> {
    let default = if adapter == "auto" {
        default_browser()
    } else {
        None
    };
    select(adapter, default, installed)
}

fn select(
    adapter: &str,
    default: Option<&str>,
    find: impl Fn(&str) -> Option<PathBuf>,
) -> Result<PathBuf, String> {
    let mut order = BROWSERS;
    let choices = match adapter {
        "auto" => {
            order.sort_by_key(|name| Some(*name) != default);
            &order[..]
        }
        name if BROWSERS.contains(&name) => std::slice::from_ref(&adapter),
        _ => return Err(format!("Unsupported browser adapter: {adapter}")),
    };
    choices
        .iter()
        .find_map(|name| find(name))
        .ok_or_else(|| format!("No executable browser found for {adapter}"))
}

fn identify(id: &str) -> Option<&'static str> {
    let id = id.trim().to_ascii_lowercase();
    let id = id.strip_suffix(".desktop").unwrap_or(&id);
    match id {
        "google-chrome" | "google-chrome-stable" | "com.google.chrome" | "chrome" => Some("chrome"),
        "chromium"
        | "chromium-browser"
        | "chromium_chromium"
        | "org.chromium.chromium"
        | "chromiumhtm"
        | "chromiumhtml" => Some("chromium"),
        "opera" | "opera-stable" | "com.opera.opera" | "com.operasoftware.opera" => Some("opera"),
        s if s.starts_with("chromehtml") => Some("chrome"),
        s if s.starts_with("operastable") => Some("opera"),
        _ => None,
    }
}

fn default_browser() -> Option<&'static str> {
    #[cfg(target_os = "macos")]
    let output = Command::new("/usr/bin/osascript").args(["-l", "JavaScript", "-e",
        "ObjC.import('AppKit'); $.NSBundle.bundleWithURL($.NSWorkspace.sharedWorkspace.URLForApplicationToOpenURL($.NSURL.URLWithString('https://example.org'))).bundleIdentifier.js"
    ]).output().ok()?;
    #[cfg(windows)]
    let output = PathBuf::from(env::var_os("SystemRoot")?).join("System32/reg.exe");
    #[cfg(windows)]
    let output = Command::new(output)
        .args([
            "query",
            r"HKCU\Software\Microsoft\Windows\Shell\Associations\UrlAssociations\https\UserChoice",
            "/v",
            "ProgId",
        ])
        .output()
        .ok()?;
    #[cfg(not(any(windows, target_os = "macos")))]
    let output = Command::new("xdg-settings")
        .args(["get", "default-web-browser"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    identify(
        std::str::from_utf8(&output.stdout)
            .ok()?
            .split_whitespace()
            .last()?,
    )
}

fn executable(path: &Path) -> bool {
    if !path.is_absolute() || !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(windows)]
    {
        use std::io::Read;
        let mut magic = [0; 2];
        path.extension()
            .is_some_and(|s| s.eq_ignore_ascii_case(std::ffi::OsStr::new("exe")))
            && std::fs::File::open(path)
                .and_then(|mut f| f.read_exact(&mut magic))
                .is_ok()
            && magic == *b"MZ"
    }
}

fn installed(name: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    let (dirs, files): (Vec<PathBuf>, &[&str]) = (
        [
            "LOCALAPPDATA",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "ProgramW6432",
        ]
        .into_iter()
        .filter_map(env::var_os)
        .map(PathBuf::from)
        .collect(),
        match name {
            "chrome" => &["Google/Chrome/Application/chrome.exe"],
            "chromium" => &[
                "Chromium/Application/chrome.exe",
                "Chromium/Application/chromium.exe",
            ],
            _ => &[
                "Programs/Opera/opera.exe",
                "Programs/Opera/launcher.exe",
                "Opera/opera.exe",
                "Opera/launcher.exe",
            ],
        },
    );
    #[cfg(target_os = "macos")]
    let (dirs, files): (Vec<PathBuf>, &[&str]) = (
        env::var_os("HOME")
            .map(|h| PathBuf::from(h).join("Applications"))
            .into_iter()
            .chain([PathBuf::from("/Applications")])
            .collect(),
        match name {
            "chrome" => &["Google Chrome.app/Contents/MacOS/Google Chrome"],
            "chromium" => &["Chromium.app/Contents/MacOS/Chromium"],
            _ => &["Opera.app/Contents/MacOS/Opera"],
        },
    );
    #[cfg(not(any(windows, target_os = "macos")))]
    let (dirs, files): (Vec<PathBuf>, &[&str]) = (
        env::split_paths(&env::var_os("PATH").unwrap_or_default())
            .chain(
                [
                    "/usr/bin",
                    "/usr/local/bin",
                    "/snap/bin",
                    "/opt/google/chrome",
                ]
                .map(PathBuf::from),
            )
            .collect(),
        match name {
            "chrome" => &["google-chrome", "google-chrome-stable"],
            "chromium" => &["chromium", "chromium-browser"],
            _ => &["opera", "opera-stable"],
        },
    );
    dirs.iter()
        .flat_map(|dir| files.iter().map(move |file| dir.join(file)))
        .find(|path| executable(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_system_defaults() {
        assert_eq!(identify("google-chrome.desktop\n"), Some("chrome"));
        assert_eq!(identify("org.chromium.Chromium"), Some("chromium"));
        assert_eq!(identify("OperaStable"), Some("opera"));
        assert_eq!(identify("FirefoxURL"), None);
    }

    #[test]
    fn prefers_available_default_then_falls_back() {
        let find = |name: &str| (name != "chrome").then(|| PathBuf::from(name));
        assert_eq!(
            select("auto", Some("opera"), find).unwrap(),
            Path::new("opera")
        );
        assert_eq!(
            select("auto", Some("chrome"), find).unwrap(),
            Path::new("chromium")
        );
        assert!(select("chrome", Some("opera"), find).is_err());
        assert!(select("auto", None, |_| None).is_err());
        assert!(detect("unknown").is_err());
    }

    #[test]
    fn validates_files() {
        let binary = env::current_exe().unwrap();
        assert!(executable(&binary));
        assert!(!executable(binary.parent().unwrap()));
        assert!(!executable(&binary.join("missing")));
        let source = Path::new(file!());
        let source = source
            .canonicalize()
            .or_else(|_| {
                Path::new("src")
                    .join(source.file_name().unwrap())
                    .canonicalize()
            })
            .unwrap();
        assert!(!executable(&source));
    }
}
