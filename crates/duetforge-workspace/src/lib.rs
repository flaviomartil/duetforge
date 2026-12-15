//! duetforge-workspace — `DUETFORGE_HOME` layout, orphan guard, connector
//! OpenAPI spec, release notices, backup manifest.
//!
//! Behavioral `{workspace, connector.openapi.json,
//! the release builder, THIRD_PARTY_NOTICES.md}` + `OPERATIONS.md`, with the
//! home-layout semantics of `server` (`private`, `keys`, `create_key`) and
//! `api_product:initialize` (first-run detection, never regenerate a missing
//! key or ledger).
//!
//! Layout is owned by [`duetforge_core::Config`]: the ledger is
//! `Config::ledger_path()` (`home/ledger.sqlite`) and the owner key is
//! `Config::owner_key_path()` (`home/owner_key`). This crate resolves and
//! creates the directory and key; it never creates the SQLite ledger itself
//! (that is `duetforge-ledger`'s job, on first open of [`Workspace::ledger_path`]).

pub mod openapi;
pub mod release;

pub use openapi::{
    build_connector_openapi, connector_openapi, connector_openapi_json, validate_connector_host,
    write_connector_openapi, WorkspaceGrant,
};
pub use release::{
    archive_stem, build_info, is_release_excluded, release_manifest, release_stamp, sha256_hex,
    sha256sums, third_party_notices, validate_release_version, BuildInfo, ReleaseFile,
    RELEASE_STAMP, THIRD_PARTY_NOTICES, VERSION,
};

use std::fmt;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// Ledger file name inside home (matches `Config::ledger_path`).
pub const LEDGER_FILE: &str = "ledger.sqlite";
/// Owner-key file name inside home (matches `Config::owner_key_path`).
pub const OWNER_KEY_FILE: &str = "owner_key";

/// Legacy (the spec) file names, recognised only so an old home is never
/// mistaken for a fresh one by the orphan guard.
const LEGACY_LEDGER_FILE: &str = "jobs.sqlite3";
const LEGACY_OWNER_KEY_FILE: &str = "owner.key";

/// Max owner-key file size in bytes (`server:keys`, `client:owner_config`).
pub const MAX_OWNER_KEY_BYTES: u64 = 256;

// ---------------------------------------------------------------- errors

#[derive(Debug, thiserror::Error)]
pub enum WorkspaceError {
    #[error(
        "orphaned home {home}: ledger {ledger} exists but owner key {owner_key} is missing; \
         refusing to auto-initialise — restore the owner key from backup, or start from an empty home"
    )]
    OrphanedHome {
        home: PathBuf,
        ledger: PathBuf,
        owner_key: PathBuf,
    },
    #[error("home {0} must be a private owner directory with permissions 0700")]
    InvalidHomePermissions(PathBuf),
    #[error("home {0} is not a directory")]
    InvalidHomeNotDirectory(PathBuf),
    #[error("owner key {path} is invalid: {reason}")]
    InvalidOwnerKey { path: PathBuf, reason: String },
    #[error(
        "owner key {0} is missing; restore it from backup, or run first-time setup on an empty home"
    )]
    MissingOwnerKey(PathBuf),
    #[error("use a DNS name without a scheme, port or path: {0:?}")]
    InvalidConnectorHost(String),
    #[error("invalid workspace grant {0:?}: expected none, read, write or exec")]
    InvalidWorkspaceGrant(String),
    #[error("io error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

impl WorkspaceError {
    /// Stable machine code for the HTTP/MCP layers (spec style: snake_case words).
    pub fn code(&self) -> &'static str {
        match self {
            WorkspaceError::OrphanedHome { .. } => "orphaned_home",
            WorkspaceError::InvalidHomePermissions(_)
            | WorkspaceError::InvalidHomeNotDirectory(_) => "invalid_home",
            WorkspaceError::InvalidOwnerKey { .. } => "invalid_owner_key",
            WorkspaceError::MissingOwnerKey(_) => "missing_owner_key",
            WorkspaceError::InvalidConnectorHost(_) => "invalid_connector_host",
            WorkspaceError::InvalidWorkspaceGrant(_) => "invalid_workspace_grant",
            WorkspaceError::Io { .. } => "io_error",
        }
    }

    /// Map onto the shared error type for request paths that only know core.
    pub fn to_forge_error(&self) -> duetforge_core::ForgeError {
        duetforge_core::ForgeError::Other(format!("{}: {self}", self.code()))
    }
}

impl From<std::io::Error> for WorkspaceError {
    fn from(source: std::io::Error) -> Self {
        WorkspaceError::Io {
            path: PathBuf::new(),
            source,
        }
    }
}

fn io_err(path: &Path, source: std::io::Error) -> WorkspaceError {
    WorkspaceError::Io {
        path: path.to_path_buf(),
        source,
    }
}

pub type Result<T> = std::result::Result<T, WorkspaceError>;

// ---------------------------------------------------------------- home state

/// Classification of a home directory before any write happens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HomeState {
    /// Home does not exist yet.
    Fresh,
    /// Home exists but holds neither a ledger nor an owner key.
    Empty,
    /// Ledger and owner key both present.
    Existing,
    /// Ledger present, owner key missing. Auto-init is refused: minting a new
    /// owner key here would silently rebind existing jobs to a new credential
    /// (a pool key present but a bootstrap key missing is fatal).
    OrphanLedger,
    /// Owner key present, ledger not created yet (first setup in progress;
    /// `duetforge-ledger` creates the ledger on first open).
    OrphanKeyOnly,
}

pub fn ledger_exists(home: &Path) -> bool {
    home.join(LEDGER_FILE).exists() || home.join(LEGACY_LEDGER_FILE).exists()
}

pub fn owner_key_exists(home: &Path) -> bool {
    home.join(OWNER_KEY_FILE).exists() || home.join(LEGACY_OWNER_KEY_FILE).exists()
}

/// Pure classification; performs no writes and checks no permissions.
pub fn classify_home(home: &Path) -> HomeState {
    let has_ledger = ledger_exists(home);
    let has_key = owner_key_exists(home);
    match (has_ledger, has_key) {
        (true, true) => HomeState::Existing,
        (true, false) => HomeState::OrphanLedger,
        (false, true) => HomeState::OrphanKeyOnly,
        (false, false) => {
            if home.exists() {
                HomeState::Empty
            } else {
                HomeState::Fresh
            }
        }
    }
}

// ---------------------------------------------------------------- resolution

/// `~/.duetforge`, mirroring `duetforge_core::Config`'s home fallback.
pub fn default_home() -> PathBuf {
    let home = std::env::var("HOME")
        .ok()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/root"));
    home.join(".duetforge")
}

/// Expand a leading `~` / `~/` against `$HOME`. Absolute and relative paths
/// without a tilde are returned unchanged.
pub fn expand_tilde(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if s == "~" {
        return std::env::var("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/root"));
    }
    if let Some(rest) = s.strip_prefix("~/").or_else(|| s.strip_prefix("~\\")) {
        let base = std::env::var("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/root"));
        return base.join(rest);
    }
    path.to_path_buf()
}

/// Pure resolution: explicit path wins, then a non-empty `DUETFORGE_HOME`,
/// then the caller-supplied default.
pub fn resolve_home_with(
    explicit: Option<&Path>,
    env_home: Option<&str>,
    default: &Path,
) -> PathBuf {
    if let Some(p) = explicit {
        return expand_tilde(p);
    }
    if let Some(v) = env_home.filter(|v| !v.is_empty()) {
        return expand_tilde(Path::new(v));
    }
    default.to_path_buf()
}

/// Resolve `DUETFORGE_HOME`: explicit argument, else the env var, else
/// `duetforge_core::Config`'s loaded home (`~/.duetforge`).
pub fn resolve_home(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(p) = &explicit {
        return expand_tilde(p);
    }
    let env_home = std::env::var("DUETFORGE_HOME").ok();
    match env_home.as_deref() {
        Some(v) if !v.is_empty() => expand_tilde(Path::new(v)),
        // Present but empty: core's Config would yield an empty path; treat
        // it as unset instead.
        Some(_) => default_home(),
        None => duetforge_core::Config::load().home,
    }
}

/// Resolve the home from an already-loaded core [`duetforge_core::Config`].
pub fn resolve_home_from_config(config: &duetforge_core::Config) -> PathBuf {
    expand_tilde(&config.home)
}

// ---------------------------------------------------------------- workspace

/// A resolved, validated `DUETFORGE_HOME`.
///
/// `owner_key` is the validated key material when one is registered. handle
/// it as a secret: it is redacted in `Debug` output and never logged.
pub struct Workspace {
    pub home: PathBuf,
    pub ledger_path: PathBuf,
    pub owner_key_path: PathBuf,
    pub state: HomeState,
    pub owner_key: Option<String>,
}

impl fmt::Debug for Workspace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Workspace")
            .field("home", &self.home)
            .field("ledger_path", &self.ledger_path)
            .field("owner_key_path", &self.owner_key_path)
            .field("state", &self.state)
            .field("owner_key", &self.owner_key.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl Workspace {
    /// Classify a home directory without writing anything.
    pub fn classify(home: &Path) -> HomeState {
        classify_home(home)
    }

    /// Paths only (no permission or key validation). Pair with
    /// [`Self::open_at`] on request paths.
    pub fn resolve_at(home: &Path) -> Workspace {
        let home = expand_tilde(home);
        Workspace {
            state: classify_home(&home),
            ledger_path: home.join(LEDGER_FILE),
            owner_key_path: home.join(OWNER_KEY_FILE),
            home,
            owner_key: None,
        }
    }

    /// Resolve from a core config without any filesystem write.
    pub fn resolve_from_config(config: &duetforge_core::Config) -> Workspace {
        let ws = Workspace::resolve_at(&config.home);
        if let Some(key) = &config.owner_key {
            // Env-provided keys are validated lazily by the HTTP layer; keep
            // them out of the stored-key slot so file state stays truthful.
            let _ = key;
        }
        ws
    }

    /// Initialise a home (first-time setup). See [`initialize_home`].
    pub fn init_at(home: &Path) -> Result<Workspace> {
        initialize_home(home)
    }

    /// Initialise the home named by a core config.
    pub fn init_from_config(config: &duetforge_core::Config) -> Result<Workspace> {
        initialize_home(&config.home)
    }

    /// Open an existing home (serve path). See [`open_home`].
    pub fn open_at(home: &Path) -> Result<Workspace> {
        open_home(home)
    }

    /// Open the home named by a core config.
    pub fn open_from_config(config: &duetforge_core::Config) -> Result<Workspace> {
        open_home(&config.home)
    }

    /// Load and validate the stored owner key. An env-provided
    /// `DUETFORGE_OWNER_KEY` (core `Config::owner_key`) is *not* consulted
    /// here: this is the on-disk credential.
    pub fn load_owner_key(&self) -> Result<String> {
        read_owner_key_file(&self.owner_key_path)
            .or_else(|_| read_owner_key_file(&self.home.join(LEGACY_OWNER_KEY_FILE)))
    }

    /// Files that must be backed up (while stopped). See [`backup_items`].
    pub fn backup_items(&self) -> Vec<BackupItem> {
        backup_items(&self.home)
    }

    /// Required backup files that are missing. See [`missing_required_backup_items`].
    pub fn missing_backup_items(&self) -> Vec<BackupItem> {
        missing_required_backup_items(&self.home)
    }
}

/// First-time setup of a home: create the directory (0700) and the owner key
/// (0600) when the home is fresh or empty, and validate-and-return the
/// existing home otherwise.
///
/// Orphan guard: if a ledger exists but no owner key is registered, this
/// refuses with [`WorkspaceError::OrphanedHome`] and creates nothing — a new
/// key would silently rebind the existing ledger. Symmetrically, an existing
/// owner key is never regenerated or rotated (repeated provisioning
/// keeps the original key bytes).
///
/// The ledger file itself is not created here; `duetforge-ledger` creates
/// `ledger.sqlite` on first open. That is why a home with only a key
/// ([`HomeState::OrphanKeyOnly`]) is a valid, resumable setup state.
pub fn initialize_home(home: &Path) -> Result<Workspace> {
    let home = expand_tilde(home);
    let state = classify_home(&home);

    // Orphan guard runs before any write.
    if state == HomeState::OrphanLedger {
        return Err(orphaned_error(&home));
    }

    if state == HomeState::Fresh {
        create_private_dir(&home)?;
    } else {
        check_private_dir(&home)?;
    }

    let ws = Workspace::resolve_at(&home);
    let owner_key = match load_existing_key(&ws)? {
        Some(key) => key,
        None => {
            // Fresh or empty home, no ledger: mint the first key.
            create_owner_key(&ws.owner_key_path)?;
            ws.load_owner_key()?
        }
    };

    let mut ws = Workspace::resolve_at(&home);
    ws.owner_key = Some(owner_key);
    Ok(ws)
}

/// Open an existing home for serving: validates directory privacy and the
/// stored owner key, creates nothing. A missing key is [`WorkspaceError::MissingOwnerKey`]
/// (serve never auto-mints a key against an existing home); a ledger without
/// a key is [`WorkspaceError::OrphanedHome`].
pub fn open_home(home: &Path) -> Result<Workspace> {
    let home = expand_tilde(home);
    let state = classify_home(&home);
    if state == HomeState::OrphanLedger {
        return Err(orphaned_error(&home));
    }
    if !home.exists() {
        return Err(WorkspaceError::MissingOwnerKey(home.join(OWNER_KEY_FILE)));
    }
    check_private_dir(&home)?;
    let mut ws = Workspace::resolve_at(&home);
    match load_existing_key(&ws)? {
        Some(key) => ws.owner_key = Some(key),
        None => return Err(WorkspaceError::MissingOwnerKey(ws.owner_key_path.clone())),
    }
    Ok(ws)
}

fn orphaned_error(home: &Path) -> WorkspaceError {
    WorkspaceError::OrphanedHome {
        home: home.to_path_buf(),
        ledger: home.join(LEDGER_FILE),
        owner_key: home.join(OWNER_KEY_FILE),
    }
}

fn load_existing_key(ws: &Workspace) -> Result<Option<String>> {
    if ws.owner_key_path.exists() {
        return Ok(Some(read_owner_key_file(&ws.owner_key_path)?));
    }
    let legacy = ws.home.join(LEGACY_OWNER_KEY_FILE);
    if legacy.exists() {
        return Ok(Some(read_owner_key_file(&legacy)?));
    }
    Ok(None)
}

// ---------------------------------------------------------------- owner key

/// Read and validate an owner-key file (private regular file, owner
/// only, single link, at most 256 bytes, `[A-Za-z0-9_-]{40,128}`).
pub fn read_owner_key_file(path: &Path) -> Result<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let md = std::fs::symlink_metadata(path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                WorkspaceError::MissingOwnerKey(path.to_path_buf())
            } else {
                io_err(path, e)
            }
        })?;
        let ft = md.file_type();
        if ft.is_symlink() || !ft.is_file() {
            return Err(invalid_key(path, "not a regular file"));
        }
        if let Some(euid) = current_euid() {
            if md.uid() != euid {
                return Err(invalid_key(path, "belongs to another user"));
            }
        }
        if md.mode() & 0o077 != 0 {
            return Err(invalid_key(path, "permissions are not owner-only (0600)"));
        }
        if md.nlink() != 1 {
            return Err(invalid_key(path, "more than one hard link"));
        }
        if md.len() > MAX_OWNER_KEY_BYTES {
            return Err(invalid_key(path, "file exceeds 256 bytes"));
        }
    }
    #[cfg(not(unix))]
    {
        let md = std::fs::metadata(path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                WorkspaceError::MissingOwnerKey(path.to_path_buf())
            } else {
                io_err(path, e)
            }
        })?;
        if !md.is_file() {
            return Err(invalid_key(path, "not a regular file"));
        }
        if md.len() > MAX_OWNER_KEY_BYTES {
            return Err(invalid_key(path, "file exceeds 256 bytes"));
        }
    }

    let mut raw = Vec::new();
    let mut f = std::fs::File::open(path).map_err(|e| io_err(path, e))?;
    f.read_to_end(&mut raw).map_err(|e| io_err(path, e))?;
    if raw.len() as u64 > MAX_OWNER_KEY_BYTES {
        return Err(invalid_key(path, "file exceeds 256 bytes"));
    }
    let text = String::from_utf8(raw).map_err(|_| invalid_key(path, "not valid UTF-8"))?;
    let key = text.trim().to_string();
    if !valid_owner_key(&key) {
        return Err(invalid_key(
            path,
            "must be 40-128 characters of [A-Za-z0-9_-]",
        ));
    }
    Ok(key)
}

fn invalid_key(path: &Path, reason: &str) -> WorkspaceError {
    WorkspaceError::InvalidOwnerKey {
        path: path.to_path_buf(),
        reason: reason.to_string(),
    }
}

/// Key shape check (spec regex `[a-zA-Z0-9_-]{40,128}`, full match).
pub fn valid_owner_key(key: &str) -> bool {
    (40..=128).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

#[cfg(unix)]
fn current_euid() -> Option<u32> {
    // std has no geteuid. `/proc/self` owner is the euid on Linux. Where
    // /proc is absent (macOS) we return None and skip the owner comparison;
    // the 0700/0600 mode checks still apply.
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self").ok().map(|md| md.uid())
}

/// Create a new owner-key file with `O_EXCL` semantics (0600). Returns
/// `false` when the file already existed (never overwritten, never rotated).
pub fn create_owner_key(path: &Path) -> Result<bool> {
    let token = generate_owner_key()?;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    match opts.open(path) {
        Ok(mut f) => {
            f.write_all(token.as_bytes())
                .and_then(|()| f.write_all(b"\n"))
                .and_then(|()| f.sync_all())
                .map_err(|e| io_err(path, e))?;
            tracing::info!(path = %path.display(), "created owner key");
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(io_err(path, e)),
    }
}

/// Generate a 43-character base64url token from 32 random bytes
/// (`secrets.token_urlsafe(32)`).
pub fn generate_owner_key() -> Result<String> {
    let mut bytes = [0u8; 32];
    match fill_random(&mut bytes) {
        Ok(()) => Ok(base64url_nopad(&bytes)),
        Err(_) => {
            // Fallback mixing (non-/dev/urandom platforms): hash
            // time/pid/counter. Entropy is weaker there; /dev/urandom is the
            // norm on the supported Linux/macOS targets.
            use sha2::{Digest, Sha256};
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let mut h = Sha256::new();
            h.update(now.to_le_bytes());
            h.update(std::process::id().to_le_bytes());
            h.update(n.to_le_bytes());
            let out = h.finalize();
            Ok(base64url_nopad(&out))
        }
    }
}

fn fill_random(buf: &mut [u8]) -> std::io::Result<()> {
    let mut f = std::fs::File::open("/dev/urandom")?;
    f.read_exact(buf)
}

/// RFC 4648 base64url without padding.
pub fn base64url_nopad(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((data.len() * 4).div_ceil(3));
    for chunk in data.chunks(3) {
        let b = [
            chunk[0] as u32,
            *chunk.get(1).unwrap_or(&0) as u32,
            *chunk.get(2).unwrap_or(&0) as u32,
        ];
        let n = (b[0] << 16) | (b[1] << 8) | b[2];
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(n >> 6) as usize & 63] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[n as usize & 63] as char);
        }
    }
    out
}

// ---------------------------------------------------------------- permissions

fn create_private_dir(home: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut b = std::fs::DirBuilder::new();
        b.recursive(true).mode(0o700);
        b.create(home).map_err(|e| io_err(home, e))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(home).map_err(|e| io_err(home, e))?;
    }
    check_private_dir(home)
}

fn check_private_dir(home: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let md = std::fs::symlink_metadata(home).map_err(|e| io_err(home, e))?;
        let ft = md.file_type();
        if ft.is_symlink() {
            return Err(WorkspaceError::InvalidHomePermissions(home.to_path_buf()));
        }
        if !ft.is_dir() {
            return Err(WorkspaceError::InvalidHomeNotDirectory(home.to_path_buf()));
        }
        if let Some(euid) = current_euid() {
            if md.uid() != euid {
                return Err(WorkspaceError::InvalidHomePermissions(home.to_path_buf()));
            }
        }
        if md.mode() & 0o077 != 0 {
            return Err(WorkspaceError::InvalidHomePermissions(home.to_path_buf()));
        }
    }
    #[cfg(not(unix))]
    {
        let md = std::fs::metadata(home).map_err(|e| io_err(home, e))?;
        if !md.is_dir() {
            return Err(WorkspaceError::InvalidHomeNotDirectory(home.to_path_buf()));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- backup

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupKind {
    Ledger,
    LedgerWal,
    LedgerShm,
    OwnerKey,
}

/// One file that belongs in a stopped-home backup (back up the entire
/// private home while stopped — ledger, keys, settings, profiles; this is
/// the minimal required set the CLI checks).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupItem {
    pub path: PathBuf,
    /// File name relative to home.
    pub relative: PathBuf,
    pub kind: BackupKind,
    pub required: bool,
    pub exists: bool,
    pub bytes: Option<u64>,
}

fn backup_item(home: &Path, name: &str, kind: BackupKind, required: bool) -> BackupItem {
    let path = home.join(name);
    let (exists, bytes) = match std::fs::metadata(&path) {
        Ok(md) if md.is_file() => (true, Some(md.len())),
        _ => (false, None),
    };
    BackupItem {
        path,
        relative: PathBuf::from(name),
        kind,
        required,
        exists,
        bytes,
    }
}

/// The backup set for a home: `ledger.sqlite` and `owner_key` are always
/// listed as required (so a missing one is visible before backup starts);
/// SQLite `-wal`/`-shm` siblings are listed when present.
pub fn backup_items(home: &Path) -> Vec<BackupItem> {
    let home = expand_tilde(home);
    let mut items = vec![
        backup_item(&home, LEDGER_FILE, BackupKind::Ledger, true),
        backup_item(&home, OWNER_KEY_FILE, BackupKind::OwnerKey, true),
    ];
    for (name, kind) in [
        ("ledger.sqlite-wal", BackupKind::LedgerWal),
        ("ledger.sqlite-shm", BackupKind::LedgerShm),
    ] {
        let item = backup_item(&home, name, kind, false);
        if item.exists {
            items.push(item);
        }
    }
    items
}

/// Required backup files that are missing.
pub fn missing_required_backup_items(home: &Path) -> Vec<BackupItem> {
    backup_items(home)
        .into_iter()
        .filter(|i| i.required && !i.exists)
        .collect()
}

/// True when every required backup file is present.
pub fn backup_ready(home: &Path) -> bool {
    missing_required_backup_items(home).is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64url_matches_token_shape() {
        // 32 zero bytes -> 43 chars, all url-safe, no padding.
        let s = base64url_nopad(&[0u8; 32]);
        assert_eq!(s.len(), 43);
        assert!(s.chars().all(|c| c == 'A'));
        assert_eq!(base64url_nopad(b"f"), "Zg");
        assert_eq!(base64url_nopad(b"fo"), "Zm8");
        assert_eq!(base64url_nopad(b"foo"), "Zm9v");
    }

    #[test]
    fn valid_owner_key_shape() {
        assert!(valid_owner_key(&"a".repeat(40)));
        assert!(valid_owner_key(&"A-Z_09".repeat(10)));
        assert!(!valid_owner_key(&"a".repeat(39)));
        assert!(!valid_owner_key(&"a".repeat(129)));
        assert!(!valid_owner_key(&format!("{}!", "a".repeat(40))));
        assert!(!valid_owner_key(""));
    }

    #[test]
    fn generated_keys_are_valid_and_distinct() {
        let a = generate_owner_key().expect("gen a");
        let b = generate_owner_key().expect("gen b");
        assert!(valid_owner_key(&a));
        assert!(valid_owner_key(&b));
        assert_ne!(a, b);
        assert_eq!(a.len(), 43);
    }

    #[test]
    fn resolve_prefers_explicit_then_env_then_default() {
        let default = Path::new("/def/home");
        assert_eq!(
            resolve_home_with(Some(Path::new("/x")), Some("/env"), default),
            PathBuf::from("/x")
        );
        assert_eq!(
            resolve_home_with(None, Some("/env"), default),
            PathBuf::from("/env")
        );
        assert_eq!(
            resolve_home_with(None, Some(""), default),
            default.to_path_buf()
        );
        assert_eq!(
            resolve_home_with(None, None, default),
            default.to_path_buf()
        );
    }

    #[test]
    fn core_paths_match_constants() {
        let cfg = duetforge_core::Config {
            home: PathBuf::from("/tmp/h"),
            port: 8787,
            owner_key: None,
            mode: duetforge_core::Mode::Browser,
            duet_cap: None,
            duet_api_base: String::new(),
            chromium_args: vec![],
        };
        assert_eq!(cfg.ledger_path(), PathBuf::from("/tmp/h/ledger.sqlite"));
        assert_eq!(cfg.owner_key_path(), PathBuf::from("/tmp/h/owner_key"));
        let ws = Workspace::resolve_from_config(&cfg);
        assert_eq!(ws.ledger_path, cfg.ledger_path());
        assert_eq!(ws.owner_key_path, cfg.owner_key_path());
    }

    #[test]
    fn backup_items_always_list_required_pair() {
        let items = backup_items(Path::new("/nonexistent-home-xyz"));
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|i| i.required && !i.exists));
        assert_eq!(items[0].kind, BackupKind::Ledger);
        assert_eq!(items[1].kind, BackupKind::OwnerKey);
        assert!(!backup_ready(Path::new("/nonexistent-home-xyz")));
    }
}
