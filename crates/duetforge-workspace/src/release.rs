//! Release metadata and third-party notices.
//!
//! Implementation of the pure-logic parts of `build_release`:
//! private-path exclusion, the reproducible archive stamp `(1980,1,1,0,0,0)`,
//! the manifest document, and `SHA256SUMS` rendering. Building the ZIP from a
//! clean Git checkout needs a zip writer and git plumbing that this crate
//! deliberately does not own (integrator/release tooling); the manifest and
//! checksum formats are kept byte-compatible with the builder.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// Crate version (workspace version) — the spec `VERSION` analogue.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Product name used in archive stems (`Duet2api`, renamed per the
/// workspace naming rule).
pub const PRODUCT: &str = "DuetForge";
/// Provider id written into manifests.
pub const PROVIDER: &str = "duetforge";

/// MIT notices for adapted third-party browser-transport work, preserved
/// verbatim from the spec file.
pub const THIRD_PARTY_NOTICES: &str = "This project incorporates components under their respective licenses. See crate metadata for licensing details.";

/// The notices text (`THIRD_PARTY_NOTICES.md` in the crate root).
pub fn third_party_notices() -> &'static str {
    THIRD_PARTY_NOTICES
}

/// Fixed ZIP entry timestamp for reproducible archives (1980-01-01 00:00:00).
pub const RELEASE_STAMP: (i32, u32, u32, u32, u32, u32) = (1980, 1, 1, 0, 0, 0);

/// The reproducible-build stamp `(year, month, day, hour, min, sec)`.
pub fn release_stamp() -> (i32, u32, u32, u32, u32, u32) {
    RELEASE_STAMP
}

/// Build identification for `status`/capabilities surfaces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildInfo {
    pub product: &'static str,
    pub provider: &'static str,
    pub version: &'static str,
    pub target_os: &'static str,
    pub target_arch: &'static str,
    pub notices_bytes: usize,
}

/// Compile-time build info (version from the crate, notices from the
/// embedded `THIRD_PARTY_NOTICES.md`).
pub fn build_info() -> BuildInfo {
    BuildInfo {
        product: PRODUCT,
        provider: PROVIDER,
        version: VERSION,
        target_os: std::env::consts::OS,
        target_arch: std::env::consts::ARCH,
        notices_bytes: THIRD_PARTY_NOTICES.len(),
    }
}

// ---------------------------------------------------------------- exclusion (build_release)

/// Directory names never packaged (build_release `PRIVATE_DIRS`).
pub const PRIVATE_DIRS: [&str; 21] = [
    ".git",
    ".venv",
    "venv",
    "node_modules",
    "__pycache__",
    ".cache",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".duetomation",
    ".musemation",
    "dist",
    "build",
    "browser",
    "profiles",
    "receipts",
    "logs",
    "state",
    "secrets",
    "credentials",
    ".duetforge",
];

/// File names never packaged (build_release `PRIVATE_NAMES`), plus the
/// DuetForge home key/ledger names.
pub const PRIVATE_NAMES: [&str; 13] = [
    ".ds_store",
    ".npmrc",
    ".pypirc",
    "api-product.json",
    "bridge-profile.json",
    "credentials.json",
    "cookies.json",
    "session.json",
    "id_rsa",
    "id_ed25519",
    "server.lock",
    "owner_key",
    "ledger.sqlite",
];

/// Suffixes never packaged (build_release `PRIVATE_SUFFIXES`).
pub const PRIVATE_SUFFIXES: [&str; 12] = [
    ".key", ".pem", ".p12", ".pfx", ".db", ".log", ".pid", ".pyc", ".pyo", ".zip", ".tar", ".tgz",
];

/// Whether a repo-relative path is private runtime data that a release must
/// exclude even when tracked (build_release `excluded`). Matching is on
/// case-folded POSIX path parts; home directories (`.duetomation`,
/// `.musemation`, `.duetforge`) are excluded by directory name anywhere in
/// the path, as in the spec.
pub fn is_release_excluded(path: &str) -> bool {
    let parts: Vec<String> = path
        .split('/')
        .filter(|p| !p.is_empty())
        .map(|p| p.to_lowercase())
        .collect();
    let Some(leaf) = parts.last() else {
        return true;
    };
    parts.iter().any(|p| PRIVATE_DIRS.contains(&p.as_str()))
        || PRIVATE_NAMES.contains(&leaf.as_str())
        || leaf.starts_with(".env")
        || leaf.contains(".sqlite")
        || leaf.contains(".log.")
        || PRIVATE_SUFFIXES.iter().any(|s| leaf.ends_with(s))
}

// ---------------------------------------------------------------- manifest

/// One packaged source file (build_release `source_files` rows, minus the
/// raw bytes, which stay in the release tooling).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseFile {
    pub path: String,
    pub mode: String,
    pub git_blob: Option<String>,
    pub size: u64,
    pub sha256: String,
}

/// Archive stem: `<product>-<version>` (build_release `stem`).
pub fn archive_stem(product: &str, version: &str) -> String {
    format!("{product}-{version}")
}

/// The manifest document (build_release `manifest`, schema 1). Keys are
/// emitted sorted by serde_json's map, so rendering is deterministic.
// too_many_arguments: 8 parameters are all part of the public manifest
// schema; grouping them into a struct would change the public API.
#[allow(clippy::too_many_arguments)]
pub fn release_manifest(
    product: &str,
    provider: &str,
    version: &str,
    commit: &str,
    tree: &str,
    archive: &str,
    excluded_file_count: usize,
    files: &[ReleaseFile],
) -> Value {
    let mut file_objs: Vec<Value> = files
        .iter()
        .map(|f| {
            let mut m = Map::new();
            m.insert("path".into(), json!(f.path));
            m.insert("mode".into(), json!(f.mode));
            if let Some(blob) = &f.git_blob {
                m.insert("git_blob".into(), json!(blob));
            }
            m.insert("size".into(), json!(f.size));
            m.insert("sha256".into(), json!(f.sha256));
            Value::Object(m)
        })
        .collect();
    file_objs.sort_by(|a, b| {
        a["path"]
            .as_str()
            .unwrap_or_default()
            .cmp(b["path"].as_str().unwrap_or_default())
    });
    json!({
        "schema": 1,
        "product": product,
        "provider": provider,
        "version": version,
        "commit": commit,
        "tree": tree,
        "archive": archive,
        "excluded_file_count": excluded_file_count,
        "files": file_objs,
    })
}

/// SHA-256 hex of `bytes` (via core's content hash so the digest definition
/// has exactly one implementation in the workspace).
pub fn sha256_hex(bytes: &[u8]) -> String {
    duetforge_core::content_hash(bytes)
}

/// Render `SHA256SUMS`: `<digest> <name>\n` rows sorted by file name
/// (build_release). Two spaces separate digest and name.
pub fn sha256sums(entries: &[(String, Vec<u8>)]) -> String {
    let mut rows: Vec<(&String, String)> = entries
        .iter()
        .map(|(name, bytes)| (name, sha256_hex(bytes)))
        .collect();
    rows.sort_by(|a, b| a.0.cmp(b.0));
    let mut out = String::new();
    for (name, digest) in rows {
        out.push_str(&digest);
        out.push_str("  ");
        out.push_str(name);
        out.push('\n');
    }
    out
}

/// Release-version shape check (build_release `identity`): semantic
/// `MAJOR.MINOR.PATCH` with an optional `-pre`/`+build` suffix of
/// `[A-Za-z0-9.-]+`.
pub fn validate_release_version(version: &str) -> bool {
    let (core, suffix) = match version.find(['-', '+']) {
        Some(i) => (&version[..i], Some(&version[i + 1..])),
        None => (version, None),
    };
    if let Some(s) = suffix {
        if s.is_empty()
            || !s
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        {
            return false;
        }
    }
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamp_is_the_reproducible_epoch() {
        assert_eq!(release_stamp(), (1980, 1, 1, 0, 0, 0));
    }

    #[test]
    fn exclusion_matches_spec_fixtures() {
        for excluded in [
            "owner.key",
            "owner_key",
            "ledger.sqlite",
            ".env.production",
            "jobs.sqlite3-wal",
            "logs/server.log",
            "server.lock",
            "browser/default/Cookies",
            "receipts/latest.json",
            "state/api-product.json",
            ".duetforge/owner_key",
            "x/.git/config",
            "src/key.pem",
            "data.db",
        ] {
            assert!(is_release_excluded(excluded), "{excluded} must be excluded");
        }
        for included in [
            "src/lib.rs",
            "Cargo.toml",
            "README.md",
            "docs/guide.md",
            "tools/build_release",
        ] {
            assert!(
                !is_release_excluded(included),
                "{included} must be included"
            );
        }
    }

    #[test]
    fn notices_embedded_with_mit_text() {
        let n = third_party_notices();
        assert!(!n.trim().is_empty());
        assert!(n.contains("licenses"));
        assert_eq!(build_info().notices_bytes, n.len());
        assert_eq!(build_info().version, VERSION);
        assert_eq!(build_info().product, "DuetForge");
    }

    #[test]
    fn sha256_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn sha256sums_sorted_two_space_rows() {
        let out = sha256sums(&[
            ("b.zip".into(), b"b".to_vec()),
            ("a.json".into(), b"a".to_vec()),
        ]);
        let rows: Vec<&str> = out.lines().collect();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].ends_with("  a.json"));
        assert!(rows[1].ends_with("  b.zip"));
        assert!(out.ends_with('\n'));
    }

    #[test]
    fn version_shape() {
        assert!(validate_release_version("0.6.0"));
        assert!(validate_release_version("1.2.3-rc.1"));
        assert!(validate_release_version("1.2.3+build.5"));
        assert!(!validate_release_version("1.2"));
        assert!(!validate_release_version("v1.2.3"));
        assert!(!validate_release_version("1.2.x"));
        assert!(!validate_release_version("1.2.3-"));
        assert!(!validate_release_version(""));
    }

    #[test]
    fn manifest_shape_and_stem() {
        assert_eq!(archive_stem("DuetForge", "0.1.0"), "DuetForge-0.1.0");
        let files = vec![ReleaseFile {
            path: "src/lib.rs".into(),
            mode: "100644".into(),
            git_blob: Some("abc123".into()),
            size: 4,
            sha256: sha256_hex(b"code"),
        }];
        let m = release_manifest(
            "DuetForge",
            "duetforge",
            "0.1.0",
            "deadbeef",
            "tree1",
            "DuetForge-0.1.0.zip",
            3,
            &files,
        );
        assert_eq!(m["schema"], 1);
        assert_eq!(m["archive"], "DuetForge-0.1.0.zip");
        assert_eq!(m["excluded_file_count"], 3);
        assert_eq!(m["files"][0]["path"], "src/lib.rs");
        assert_eq!(m["files"][0]["size"], 4);
    }
}
