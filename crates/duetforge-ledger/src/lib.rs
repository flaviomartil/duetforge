//! duetforge-ledger — durable SQLite job ledger with idempotency.
//!
//! Behavioral `ledger` (+ `API.md`,
//! `OPERATIONS.md`, `test_ledger`, and the auto-key replay windows
//! of `test_openai_clients`). Ported semantics:
//!
//! - Same idempotency key + same content hash returns the existing job;
//!   same key + divergent content is `ForgeError::ContentConflict`
//!   (`409 idempotency_conflict` — see divergence note below).
//! - An explicit `Idempotency-Key` takes precedence over the content hash:
//!   with a key, dedupe is by key only; without one, dedupe is by
//!   `content_hash` under the auto-key replay windows.
//! - Replay: a completed answer replays for `RESULT_CACHE_SECS` (600s) from
//!   `ended_at`; a failure repeats for `FAILURE_CACHE_SECS` (60s) from the
//!   first delivery (`delivered_at`). A failure never delivered does not
//!   start its window, so a retry cannot cause a second send (
//!   `auto_key`/`told`). Explicit-key submissions replay their job
//!   regardless of these windows, as `submit()` does.
//! - `delivered` is only recorded when the caller reports a successful
//!   write flush to the client; a client that closes early does not
//!   consume the result/failure.
//! - At most `MAX_OPEN_JOBS` (100) open jobs (`duetforge_core::limits`);
//!   input ≤ 32 KiB, answer ≤ 64 KiB, both as UTF-8 bytes.
//! - Per-account assignment holds: suspend/resume, auto-suspend on
//!   `uncertain|quota_exhausted|login_required` outcomes and on cancel of a
//!   running job. A `manual` hold is not overwritten by a non-manual one
//!   (`_hold_account`).
//! - `recent_assignments(account, hours)` counts assignments (accepted /
//!   running transitions) inside a rolling window, for `--duet-cap`.
//! - `gc_expired` drops finished jobs older than `LEDGER_GC_SECS` (2 days).
//!
//! Divergences from the spec, by necessity of the fixed core crate:
//!
//! - The SQLite schema follows `duetforge_core::Job` (plus internal
//!   `ended_at`/`delivered_at`/`assigned_at` columns), `user_version = 1`.
//!   The ledger files (v2/v3, different columns) are not readable.
//! - `core::status::of(ContentConflict)` is 409 (fixed at integration;
//!   Parity).
//! - deadlines/TTL expiry (queued → expired) has no core field;
//!   reservation expiry (`reserve_expiry`) is ported, job TTL is not.
//! - Core `JobState::is_open` counts `uncertain|quota_exhausted|
//! login_required` as open; the open-job count follows core, whereas
//!   The `ACTIVE_JOBS` counted only queued/offered/running.
//!
//! The ledger file must be a private regular file (0600, one hard link,
//! owned by the current user) — as in `_check`. Identity
//! (device+inode) is re-verified before every operation, so replacing or
//! hardlinking the file mid-run fails closed instead of silently resetting.

use duetforge_core::{limits, Config, ForgeError, Job, JobState};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

/// Default worker account (`DEFAULT_ACCOUNT`).
pub const DEFAULT_ACCOUNT: &str = "default";

/// Clock returning unix seconds. Injectable for tests (`clock=...`).
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

fn system_clock() -> Clock {
    Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    })
}

// ---------------------------------------------------------------- errors

fn db_err(e: rusqlite::Error) -> ForgeError {
    ForgeError::Ledger(duetforge_core::rusqlite_stub::Error(e.to_string()))
}

fn other(msg: impl Into<String>) -> ForgeError {
    ForgeError::Other(msg.into())
}

// ---------------------------------------------------------------- validation

/// Input must be non-empty (after trim), NUL-free, ≤ 32 KiB UTF-8.
pub fn validate_input(body: &str) -> Result<(), ForgeError> {
    if body.trim().is_empty() || body.contains('\0') {
        return Err(other("invalid_input"));
    }
    let got = body.len();
    if got > limits::INPUT_MAX_BYTES {
        return Err(ForgeError::InputTooLarge {
            limit: limits::INPUT_MAX_BYTES,
            got,
        });
    }
    Ok(())
}

/// Answer must be non-empty (after trim), NUL-free, ≤ 64 KiB UTF-8.
pub fn validate_answer(answer: &str) -> Result<(), ForgeError> {
    if answer.trim().is_empty() || answer.contains('\0') {
        return Err(other("invalid_answer"));
    }
    let got = answer.len();
    if got > limits::ANSWER_MAX_BYTES {
        return Err(ForgeError::AnswerTooLarge {
            limit: limits::ANSWER_MAX_BYTES,
            got,
        });
    }
    Ok(())
}

///: `[a-zA-Z0-9._:-]{1,96}`.
pub fn valid_idempotency_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 96
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
}

///: `[a-z0-9][a-z0-9_-]{0,31}`.
pub fn valid_account(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit() => {}
        _ => return false,
    }
    name.len() <= 32
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

fn state_name(s: JobState) -> &'static str {
    match s {
        JobState::Pending => "pending",
        JobState::Reserved => "reserved",
        JobState::Running => "running",
        JobState::Done => "done",
        JobState::Failed => "failed",
        JobState::Cancelled => "cancelled",
        JobState::Uncertain => "uncertain",
        JobState::QuotaExhausted => "quota_exhausted",
        JobState::LoginRequired => "login_required",
    }
}

fn parse_state(s: &str) -> Result<JobState, ForgeError> {
    Ok(match s {
        "pending" => JobState::Pending,
        "reserved" => JobState::Reserved,
        "running" => JobState::Running,
        "done" => JobState::Done,
        "failed" => JobState::Failed,
        "cancelled" => JobState::Cancelled,
        "uncertain" => JobState::Uncertain,
        "quota_exhausted" => JobState::QuotaExhausted,
        "login_required" => JobState::LoginRequired,
        _ => return Err(db_err(rusqlite::Error::InvalidQuery)),
    })
}

/// States after which `ended_at` is set (`FINAL`).
fn is_ended(s: JobState) -> bool {
    matches!(
        s,
        JobState::Done
            | JobState::Failed
            | JobState::Cancelled
            | JobState::Uncertain
            | JobState::QuotaExhausted
            | JobState::LoginRequired
    )
}

// ---------------------------------------------------------------- outcome

/// Result of `get_or_create_job`: a freshly created job, or the existing
/// job found by idempotency key / content hash.
#[derive(Debug, Clone)]
pub enum GetOrCreate {
    Created(Job),
    Existing(Job),
}

impl GetOrCreate {
    pub fn job(self) -> Job {
        match self {
            GetOrCreate::Created(j) | GetOrCreate::Existing(j) => j,
        }
    }
    pub fn is_created(&self) -> bool {
        matches!(self, GetOrCreate::Created(_))
    }
}

// ---------------------------------------------------------------- row

struct RowJob {
    job: Job,
    ended_at: Option<i64>,
    delivered_at: Option<i64>,
    assigned_at: Option<i64>,
}

const COLS: &str = "id,idem,idempotency_key,content_hash,account,state,input,answer,error,\
                    created_at,updated_at,ended_at,delivered_at,assigned_at,reserve_expiry";

fn row_to_job(row: &rusqlite::Row<'_>) -> Result<RowJob, ForgeError> {
    let state_s: String = row.get("state").map_err(db_err)?;
    Ok(RowJob {
        job: Job {
            id: row.get("id").map_err(db_err)?,
            content_hash: row.get("content_hash").map_err(db_err)?,
            idempotency_key: row.get("idempotency_key").map_err(db_err)?,
            account: row.get("account").map_err(db_err)?,
            state: parse_state(&state_s)?,
            input: row.get("input").map_err(db_err)?,
            answer: row.get("answer").map_err(db_err)?,
            error: row.get("error").map_err(db_err)?,
            created_at: row.get("created_at").map_err(db_err)?,
            updated_at: row.get("updated_at").map_err(db_err)?,
            reserve_expiry: row.get("reserve_expiry").map_err(db_err)?,
        },
        ended_at: row.get("ended_at").map_err(db_err)?,
        delivered_at: row.get("delivered_at").map_err(db_err)?,
        assigned_at: row.get("assigned_at").map_err(db_err)?,
    })
}

fn query_job(
    conn: &Connection,
    sql: &str,
    p: &[&dyn rusqlite::ToSql],
) -> Result<Option<RowJob>, ForgeError> {
    let mut stmt = conn.prepare(sql).map_err(db_err)?;
    let mut rows = stmt.query(p).map_err(db_err)?;
    match rows.next().map_err(db_err)? {
        Some(r) => Ok(Some(row_to_job(r)?)),
        None => Ok(None),
    }
}

fn job_by_id(conn: &Connection, id: &str) -> Result<RowJob, ForgeError> {
    let sql = format!("SELECT {COLS} FROM jobs WHERE id=?");
    match query_job(conn, &sql, params![id])? {
        Some(r) => Ok(r),
        None => Err(ForgeError::NotFound(id.to_string())),
    }
}

/// Auto-key replay rule (`auto_key`): unfinished jobs always join;
/// a completed job replays for RESULT_CACHE_SECS from `ended_at`; any
/// other finished job repeats for FAILURE_CACHE_SECS from first delivery,
/// and indefinitely until first delivered.
fn replayable(row: &RowJob, now: i64) -> bool {
    match row.ended_at {
        None => true,
        Some(ended) => {
            if row.job.state == JobState::Done {
                now - ended < limits::RESULT_CACHE_SECS as i64
            } else {
                match row.delivered_at {
                    None => true,
                    Some(d) => now - d < limits::FAILURE_CACHE_SECS as i64,
                }
            }
        }
    }
}

fn hold_sql(conn: &Connection, account: &str, reason: &str, now: i64) -> Result<(), ForgeError> {
    // A manual hold survives non-manual reports (`_hold_account`).
    conn.execute(
        "INSERT INTO account_holds(account,reason,suspended_at) VALUES(?,?,?) \
         ON CONFLICT(account) DO UPDATE SET reason=excluded.reason,suspended_at=excluded.suspended_at \
         WHERE excluded.reason='manual' OR account_holds.reason<>'manual'",
        params![account, reason, now],
    )
    .map_err(db_err)?;
    Ok(())
}

/// Map a hold reason to the error a new submission for that account gets.
fn suspended_error(reason: &str) -> ForgeError {
    match reason {
        "quota_exhausted" => ForgeError::QuotaExhausted,
        "login_required" => ForgeError::LoginRequired,
        r => ForgeError::Other(format!("account_suspended:{r}")),
    }
}

// ---------------------------------------------------------------- inner

struct Inner {
    path: Option<PathBuf>,
    conn: Mutex<Connection>,
    clock: Clock,
    identity: Option<(u64, u64)>,
}

impl Inner {
    fn now(&self) -> i64 {
        (self.clock)()
    }

    fn check_identity(&self) -> Result<(), ForgeError> {
        if let (Some(path), Some(id)) = (&self.path, self.identity) {
            let cur = file_identity(path)?;
            if cur != id {
                return Err(other("ledger file changed"));
            }
        }
        Ok(())
    }

    fn lock(&self) -> Result<MutexGuard<'_, Connection>, ForgeError> {
        self.check_identity()?;
        self.conn.lock().map_err(|_| other("ledger lock poisoned"))
    }

    fn read<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, ForgeError>,
    ) -> Result<T, ForgeError> {
        let conn = self.lock()?;
        f(&conn)
    }

    fn write<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, ForgeError>,
    ) -> Result<T, ForgeError> {
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let r = f(&tx);
        match r {
            Ok(v) => {
                tx.commit().map_err(db_err)?;
                Ok(v)
            }
            Err(e) => Err(e), // drop rolls back
        }
    }

    fn hold_reason(&self, conn: &Connection, account: &str) -> Result<Option<String>, ForgeError> {
        conn.query_row(
            "SELECT reason FROM account_holds WHERE account=?",
            params![account],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(db_err)
    }
}

// ---------------------------------------------------------------- public

/// Durable job ledger. `Clone` shares one connection (mutex-serialized);
/// safe to share across threads/tasks.
#[derive(Clone)]
pub struct Ledger {
    inner: Arc<Inner>,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS jobs(
  id TEXT PRIMARY KEY,
  idem TEXT NOT NULL UNIQUE,
  idempotency_key TEXT,
  content_hash TEXT NOT NULL,
  account TEXT NOT NULL DEFAULT 'default',
  state TEXT NOT NULL,
  input TEXT NOT NULL,
  answer TEXT,
  error TEXT,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  ended_at INTEGER,
  delivered_at INTEGER,
  assigned_at INTEGER,
  reserve_expiry INTEGER
);
CREATE INDEX IF NOT EXISTS idx_jobs_content_hash ON jobs(content_hash);
CREATE INDEX IF NOT EXISTS idx_jobs_state ON jobs(state);
CREATE INDEX IF NOT EXISTS idx_jobs_account_assigned ON jobs(account,assigned_at);
CREATE INDEX IF NOT EXISTS idx_jobs_ended ON jobs(ended_at);
CREATE TABLE IF NOT EXISTS account_holds(
  account TEXT PRIMARY KEY,
  reason TEXT NOT NULL,
  suspended_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS response_bindings(
  job_id TEXT PRIMARY KEY,
  settings TEXT NOT NULL,
  fingerprint TEXT NOT NULL,
  auto_key TEXT
);
";

fn connect(path: &Path) -> Result<Connection, ForgeError> {
    let conn = Connection::open(path).map_err(db_err)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(db_err)?;
    Ok(conn)
}

fn user_version(conn: &Connection) -> Result<i64, ForgeError> {
    conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
        .map_err(db_err)
}

/// Verify a pre-existing ledger file: private regular file, created by a
/// current (duetforge) release, integrity ok. Never silently resets.
fn verify_existing(conn: &Connection) -> Result<(), ForgeError> {
    let ok: String = conn
        .query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0))
        .map_err(db_err)?;
    if ok != "ok" {
        return Err(other("damaged ledger"));
    }
    if user_version(conn)? != 1 {
        return Err(other("unrecognized ledger version"));
    }
    Ok(())
}

#[cfg(unix)]
fn current_uid() -> Option<u32> {
    // `libc` is not a workspace dep; /proc/self/status suffices on Linux.
    let s = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in s.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            return rest.split_whitespace().next()?.parse().ok();
        }
    }
    None
}

#[cfg(unix)]
fn file_identity(path: &Path) -> Result<(u64, u64), ForgeError> {
    let md =
        std::fs::metadata(path).map_err(|e| other(format!("ledger file inaccessible: {e}")))?;
    if !md.is_file() {
        return Err(other("ledger is not a regular file"));
    }
    if md.mode() & 0o077 != 0 {
        return Err(other("unsafe ledger file permissions"));
    }
    if md.nlink() != 1 {
        return Err(other("unsafe ledger file (hardlinked)"));
    }
    if let Some(uid) = current_uid() {
        if md.uid() != uid {
            return Err(other("ledger not owned by current user"));
        }
    }
    Ok((md.dev(), md.ino()))
}

#[cfg(not(unix))]
fn file_identity(path: &Path) -> Result<(u64, u64), ForgeError> {
    let _ = path;
    Err(other("ledger requires a unix filesystem"))
}

impl Ledger {
    // ------------------------------------------------------------ opening

    fn from_conn(
        path: Option<PathBuf>,
        conn: Connection,
        clock: Clock,
    ) -> Result<Ledger, ForgeError> {
        let identity = match &path {
            Some(p) => Some(file_identity(p)?),
            None => None,
        };
        Ok(Ledger {
            inner: Arc::new(Inner {
                path,
                conn: Mutex::new(conn),
                clock,
                identity,
            }),
        })
    }

    fn make_parent_private(path: &Path) -> Result<(), ForgeError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| other(format!("cannot create ledger directory: {e}")))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ =
                        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
                }
            }
        }
        Ok(())
    }

    fn create_file_private(path: &Path, must_be_new: bool) -> Result<(), ForgeError> {
        Self::make_parent_private(path)?;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true);
        if must_be_new {
            opts.create_new(true);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        opts.open(path)
            .map_err(|e| other(format!("cannot create ledger file: {e}")))?;
        Ok(())
    }

    /// Create a fresh ledger at `path` (fails if the file already exists),
    /// mirroring `Ledger(path, create=True)` (0600, `exist_ok=False`).
    pub fn create(path: impl AsRef<Path>) -> Result<Ledger, ForgeError> {
        Self::create_with_clock(path, system_clock())
    }

    pub fn create_with_clock(path: impl AsRef<Path>, clock: Clock) -> Result<Ledger, ForgeError> {
        let path = path.as_ref().to_path_buf();
        Self::create_file_private(&path, true)?;
        let conn = connect(&path)?;
        conn.execute_batch(SCHEMA).map_err(db_err)?;
        conn.pragma_update(None, "user_version", 1)
            .map_err(db_err)?;
        Self::from_conn(Some(path), conn, clock)
    }

    /// Open an existing ledger, refusing missing/unrecognized/damaged
    /// files instead of resetting them (loss-of-db behavior).
    pub fn open_existing(path: impl AsRef<Path>) -> Result<Ledger, ForgeError> {
        Self::open_existing_with_clock(path, system_clock())
    }

    pub fn open_existing_with_clock(
        path: impl AsRef<Path>,
        clock: Clock,
    ) -> Result<Ledger, ForgeError> {
        let path = path.as_ref().to_path_buf();
        file_identity(&path)?;
        let conn = connect(&path)?;
        verify_existing(&conn)?;
        conn.execute_batch(SCHEMA).map_err(db_err)?; // additive migrations
        Self::from_conn(Some(path), conn, clock)
    }

    /// Open or create: a missing file is created privately with the
    /// schema; an existing file must pass `verify_existing`.
    pub fn open(path: impl AsRef<Path>) -> Result<Ledger, ForgeError> {
        Self::open_with_clock(path, system_clock())
    }

    pub fn open_with_clock(path: impl AsRef<Path>, clock: Clock) -> Result<Ledger, ForgeError> {
        let path = path.as_ref().to_path_buf();
        if !path.exists() {
            return Self::create_with_clock(&path, clock);
        }
        Self::open_existing_with_clock(&path, clock)
    }

    /// `DUETFORGE_HOME/ledger.sqlite` (creating the private home dir).
    pub fn open_default() -> Result<Ledger, ForgeError> {
        Self::open_default_with_clock(system_clock())
    }

    pub fn open_default_with_clock(clock: Clock) -> Result<Ledger, ForgeError> {
        Self::open_with_clock(Config::load().ledger_path(), clock)
    }

    pub fn from_config(config: &Config) -> Result<Ledger, ForgeError> {
        Self::open_with_clock(config.ledger_path(), system_clock())
    }

    /// Ephemeral in-memory ledger (tests).
    pub fn in_memory() -> Result<Ledger, ForgeError> {
        Self::in_memory_with_clock(system_clock())
    }

    pub fn in_memory_with_clock(clock: Clock) -> Result<Ledger, ForgeError> {
        let conn = Connection::open_in_memory().map_err(db_err)?;
        conn.execute_batch(SCHEMA).map_err(db_err)?;
        conn.pragma_update(None, "user_version", 1)
            .map_err(db_err)?;
        Self::from_conn(None, conn, clock)
    }

    /// Current time from the ledger clock (integration: replay-window
    /// math must compare against the same clock that stamped rows).
    pub fn now(&self) -> i64 {
        self.inner.now()
    }

    /// Path of the underlying file, if any.
    pub fn path(&self) -> Option<&Path> {
        self.inner.path.as_deref()
    }

    // ------------------------------------------------------------ jobs

    /// Create-or-join a job. `idempotency_key` (the `Idempotency-Key`
    /// header) takes precedence over `content_hash`: with a key, dedupe
    /// is by (hashed) key and divergent content is a conflict; without
    /// one, dedupe is by content hash under the replay windows.
    /// `content_hash` may be empty, in which case it is computed from
    /// `body` via `duetforge_core::content_hash`.
    pub fn get_or_create_job(
        &self,
        idempotency_key: Option<&str>,
        content_hash: &str,
        body: &str,
    ) -> Result<GetOrCreate, ForgeError> {
        self.get_or_create_job_with_account(idempotency_key, content_hash, body, DEFAULT_ACCOUNT)
    }

    pub fn get_or_create_job_with_account(
        &self,
        idempotency_key: Option<&str>,
        content_hash: &str,
        body: &str,
        account: &str,
    ) -> Result<GetOrCreate, ForgeError> {
        validate_input(body)?;
        if let Some(k) = idempotency_key {
            if !valid_idempotency_key(k) {
                return Err(other("invalid_idempotency_key"));
            }
        }
        if !valid_account(account) {
            return Err(other("invalid_account"));
        }
        let hash = if content_hash.is_empty() {
            duetforge_core::content_hash(body.as_bytes())
        } else {
            content_hash.to_string()
        };
        let body = body.to_string();
        let key = idempotency_key.map(str::to_string);
        let account = account.to_string();
        self.inner.write(|conn| {
            let now = self.inner.now();
            let by_col = |col: &str, v: &str| -> Result<Option<RowJob>, ForgeError> {
                let sql = format!("SELECT {COLS} FROM jobs WHERE {col}=? ORDER BY created_at DESC,rowid DESC LIMIT 1");
                query_job(conn, &sql, params![v])
            };
            let dedupe_idem: String = match &key {
                Some(k) => {
                    let idem = duetforge_core::content_hash(k.as_bytes());
                    if let Some(old) = by_col("idem", &idem)? {
                        if old.job.content_hash != hash {
                            return Err(ForgeError::ContentConflict);
                        }
                        return Ok(GetOrCreate::Existing(old.job));
                    }
                    idem
                }
                None => {
                    if let Some(old) = by_col("content_hash", &hash)? {
                        if replayable(&old, now) {
                            return Ok(GetOrCreate::Existing(old.job));
                        }
                    }
                    format!("auto:{}", uuid::Uuid::new_v4())
                }
            };
            if let Some(reason) = self.inner.hold_reason(conn, &account)? {
                return Err(suspended_error(&reason));
            }
            let open: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM jobs WHERE state NOT IN ('done','failed','cancelled')",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .map_err(db_err)?;
            if open >= limits::MAX_OPEN_JOBS as i64 {
                return Err(ForgeError::TooManyOpenJobs {
                    max: limits::MAX_OPEN_JOBS,
                });
            }
            let id = uuid::Uuid::new_v4().to_string();
            conn.execute(
                "INSERT INTO jobs(id,idem,idempotency_key,content_hash,account,state,input,\
                 created_at,updated_at) VALUES(?,?,?,?,?,'pending',?,?,?)",
                params![id, dedupe_idem, key, hash, account, body, now, now],
            )
            .map_err(db_err)?;
            Ok(GetOrCreate::Created(job_by_id(conn, &id)?.job))
        })
    }

    /// Convenience: compute the content hash from `body` internally.
    pub fn get_or_create_job_for_body(
        &self,
        idempotency_key: Option<&str>,
        body: &str,
    ) -> Result<GetOrCreate, ForgeError> {
        self.get_or_create_job(idempotency_key, "", body)
    }

    pub async fn get_or_create_job_async(
        &self,
        idempotency_key: Option<String>,
        content_hash: String,
        body: String,
    ) -> Result<GetOrCreate, ForgeError> {
        let ledger = self.clone();
        tokio::task::spawn_blocking(move || {
            ledger.get_or_create_job(idempotency_key.as_deref(), &content_hash, &body)
        })
        .await
        .map_err(|e| other(format!("ledger task failed: {e}")))?
    }

    /// Fetch a job by id, or `NotFound`.
    pub fn get_job(&self, job_id: &str) -> Result<Job, ForgeError> {
        self.inner.read(|conn| Ok(job_by_id(conn, job_id)?.job))
    }

    /// Latest job stored under this (raw) idempotency key, if any.
    pub fn get_by_idempotency_key(&self, key: &str) -> Result<Option<Job>, ForgeError> {
        let idem = duetforge_core::content_hash(key.as_bytes());
        self.inner.read(|conn| {
            let sql = format!("SELECT {COLS} FROM jobs WHERE idem=?");
            Ok(query_job(conn, &sql, params![idem])?.map(|r| r.job))
        })
    }

    /// Latest job stored under this content hash, if any.
    pub fn find_by_content_hash(&self, hash: &str) -> Result<Option<Job>, ForgeError> {
        self.inner.read(|conn| {
            let sql = format!(
                "SELECT {COLS} FROM jobs WHERE content_hash=? ORDER BY created_at DESC,rowid DESC LIMIT 1"
            );
            Ok(query_job(conn, &sql, params![hash])?.map(|r| r.job))
        })
    }

    // ------------------------------------------------------------ results

    /// Record a successful answer. `delivered=true` only when the write
    /// to the client flushed; otherwise the answer is stored but the
    /// first-delivery clock (replay/failure windows) has not started.
    /// Re-recording the same answer replays the stored job.
    pub fn record_result(
        &self,
        job_id: &str,
        answer: &str,
        delivered: bool,
    ) -> Result<Job, ForgeError> {
        validate_answer(answer)?;
        self.record_outcome(job_id, JobState::Done, Some(answer), None, delivered)
    }

    /// Record a failure (generic). Use `record_outcome` for
    /// `quota_exhausted|login_required|uncertain`, which also suspend
    /// the job's account.
    pub fn record_failure(
        &self,
        job_id: &str,
        error: &str,
        delivered: bool,
    ) -> Result<Job, ForgeError> {
        if error.trim().is_empty() || error.contains('\0') {
            return Err(other("invalid_error"));
        }
        self.record_outcome(job_id, JobState::Failed, None, Some(error), delivered)
    }

    pub async fn record_result_async(
        &self,
        job_id: String,
        answer: String,
        delivered: bool,
    ) -> Result<Job, ForgeError> {
        let ledger = self.clone();
        tokio::task::spawn_blocking(move || ledger.record_result(&job_id, &answer, delivered))
            .await
            .map_err(|e| other(format!("ledger task failed: {e}")))?
    }

    pub async fn record_failure_async(
        &self,
        job_id: String,
        error: String,
        delivered: bool,
    ) -> Result<Job, ForgeError> {
        let ledger = self.clone();
        tokio::task::spawn_blocking(move || ledger.record_failure(&job_id, &error, delivered))
            .await
            .map_err(|e| other(format!("ledger task failed: {e}")))?
    }

    /// General finish transition. Terminal replay with identical
    /// outcome/answer/error returns the stored job; divergent terminal
    /// writes are `ContentConflict` (`stale_or_conflicting_result`).
    pub fn record_outcome(
        &self,
        job_id: &str,
        state: JobState,
        answer: Option<&str>,
        error: Option<&str>,
        delivered: bool,
    ) -> Result<Job, ForgeError> {
        if state == JobState::Done {
            match answer {
                Some(a) => validate_answer(a)?,
                None => return Err(other("invalid_answer")),
            }
        } else if answer.is_some() {
            return Err(other("output_not_allowed"));
        }
        let job_id = job_id.to_string();
        let answer = answer.map(str::to_string);
        let error = error.map(str::to_string);
        self.inner.write(|conn| {
            let now = self.inner.now();
            let row = job_by_id(conn, &job_id)?;
            if row.ended_at.is_some() {
                let same =
                    row.job.state == state && row.job.answer == answer && row.job.error == error;
                if !same {
                    return Err(ForgeError::ContentConflict);
                }
                if delivered && row.delivered_at.is_none() {
                    conn.execute(
                        "UPDATE jobs SET delivered_at=? WHERE id=?",
                        params![now, job_id],
                    )
                    .map_err(db_err)?;
                }
                return Ok(job_by_id(conn, &job_id)?.job);
            }
            conn.execute(
                "UPDATE jobs SET state=?,answer=?,error=?,ended_at=?,updated_at=?,delivered_at=? \
                 WHERE id=?",
                params![
                    state_name(state),
                    answer,
                    error,
                    now,
                    now,
                    if delivered { Some(now) } else { None },
                    job_id
                ],
            )
            .map_err(db_err)?;
            if state.suspends_assignment() {
                hold_sql(conn, &row.job.account, state_name(state), now)?;
            }
            Ok(job_by_id(conn, &job_id)?.job)
        })
    }

    /// Mark the first delivery of a stored result/failure (`told_at`).
    /// The earliest delivery wins; later calls do not move the window.
    pub fn mark_delivered(&self, job_id: &str) -> Result<Job, ForgeError> {
        let job_id = job_id.to_string();
        self.inner.write(|conn| {
            let _ = job_by_id(conn, &job_id)?;
            conn.execute(
                "UPDATE jobs SET delivered_at=COALESCE(delivered_at,?) WHERE id=?",
                params![self.inner.now(), job_id],
            )
            .map_err(db_err)?;
            Ok(job_by_id(conn, &job_id)?.job)
        })
    }

    /// First-delivery timestamp of a job, if it has been delivered.
    pub fn delivered_at(&self, job_id: &str) -> Result<Option<i64>, ForgeError> {
        self.inner
            .read(|conn| Ok(job_by_id(conn, job_id)?.delivered_at))
    }

    /// Assignment (first running) timestamp of a job, if any.
    pub fn assigned_at(&self, job_id: &str) -> Result<Option<i64>, ForgeError> {
        self.inner
            .read(|conn| Ok(job_by_id(conn, job_id)?.assigned_at))
    }

    /// End timestamp of a finished job, if any.
    pub fn ended_at(&self, job_id: &str) -> Result<Option<i64>, ForgeError> {
        self.inner
            .read(|conn| Ok(job_by_id(conn, job_id)?.ended_at))
    }

    // ------------------------------------------------------------ state

    fn transition(
        &self,
        job_id: &str,
        f: impl FnOnce(&Connection, &RowJob, i64) -> Result<(), ForgeError>,
    ) -> Result<Job, ForgeError> {
        let job_id = job_id.to_string();
        self.inner.write(|conn| {
            let now = self.inner.now();
            let row = job_by_id(conn, &job_id)?;
            f(conn, &row, now)?;
            Ok(job_by_id(conn, &job_id)?.job)
        })
    }

    /// Reserved → expires at `expires_at` (unix secs). Re-reserving an
    /// already reserved job extends it (`offer` re-offer).
    pub fn mark_reserved(&self, job_id: &str, expires_at: i64) -> Result<Job, ForgeError> {
        self.transition(job_id, |conn, row, now| {
            if !matches!(row.job.state, JobState::Pending | JobState::Reserved) {
                return Err(other("invalid_state_transition"));
            }
            conn.execute(
                "UPDATE jobs SET state='reserved',reserve_expiry=?,updated_at=? WHERE id=?",
                params![expires_at, now, row.job.id],
            )
            .map_err(db_err)?;
            Ok(())
        })
    }

    /// Pending/Reserved → Running; stamps `assigned_at` once (the
    /// dispatch instant `--duet-cap` counts).
    pub fn mark_running(&self, job_id: &str) -> Result<Job, ForgeError> {
        self.transition(job_id, |conn, row, now| {
            if row.ended_at.is_some() {
                return Err(other("invalid_state_transition"));
            }
            conn.execute(
                "UPDATE jobs SET state='running',reserve_expiry=NULL,\
                 assigned_at=COALESCE(assigned_at,?),updated_at=? WHERE id=?",
                params![now, now, row.job.id],
            )
            .map_err(db_err)?;
            Ok(())
        })
    }

    /// Generic state change for worker/server drivers. Ended states
    /// stamp `ended_at`; suspending states hold the account.
    pub fn set_state(&self, job_id: &str, state: JobState) -> Result<Job, ForgeError> {
        self.transition(job_id, |conn, row, now| {
            if row.ended_at.is_some() && row.job.state != state {
                return Err(other("invalid_state_transition"));
            }
            conn.execute(
                "UPDATE jobs SET state=?,updated_at=?,\
                 ended_at=CASE WHEN ? THEN COALESCE(ended_at,?) ELSE ended_at END,\
                 assigned_at=CASE WHEN ?='running' THEN COALESCE(assigned_at,?) ELSE assigned_at END,\
                 reserve_expiry=CASE WHEN ?='reserved' THEN reserve_expiry ELSE NULL END \
                 WHERE id=?",
                params![
                    state_name(state),
                    now,
                    is_ended(state) as i64,
                    now,
                    state_name(state),
                    now,
                    state_name(state),
                    row.job.id
                ],
            )
            .map_err(db_err)?;
            if state.suspends_assignment() {
                hold_sql(conn, &row.job.account, state_name(state), now)?;
            }
            Ok(())
        })
    }

    /// Cancel a job. Cancelling a running job suspends its account with
    /// `uncertain` (`cancel` + AGENTS.md rule); cancelling a
    /// queued/reserved job does not. Terminal jobs are returned as-is.
    pub fn cancel_job(&self, job_id: &str) -> Result<Job, ForgeError> {
        self.transition(job_id, |conn, row, now| {
            if row.ended_at.is_some() {
                return Ok(());
            }
            if row.job.state == JobState::Running {
                hold_sql(conn, &row.job.account, "uncertain", now)?;
            }
            conn.execute(
                "UPDATE jobs SET state='cancelled',ended_at=?,updated_at=?,reserve_expiry=NULL WHERE id=?",
                params![now, now, row.job.id],
            )
            .map_err(db_err)?;
            Ok(())
        })
    }

    /// Reservations past `reserve_expiry` fall back to pending
    /// (`_expire` offered → queued). Returns rows expired.
    pub fn expire_reservations(&self) -> Result<usize, ForgeError> {
        self.inner.write(|conn| {
            let now = self.inner.now();
            let n = conn
                .execute(
                    "UPDATE jobs SET state='pending',reserve_expiry=NULL,updated_at=? \
                     WHERE state='reserved' AND reserve_expiry<=?",
                    params![now, now],
                )
                .map_err(db_err)?;
            Ok(n)
        })
    }

    // ------------------------------------------------------------ accounts / cap

    /// Suspend an account's assignment with `reason`. A `manual` hold
    /// is not overwritten by a non-manual reason (and vice versa a new
    /// manual hold overwrites).
    pub fn suspend_account(&self, account: &str, reason: &str) -> Result<(), ForgeError> {
        if !valid_account(account) {
            return Err(other("invalid_account"));
        }
        if reason.trim().is_empty() {
            return Err(other("invalid_reason"));
        }
        let account = account.to_string();
        let reason = reason.to_string();
        self.inner
            .write(|conn| hold_sql(conn, &account, &reason, self.inner.now()))
    }

    /// Alias using the task wording.
    pub fn suspend_assignment(&self, account: &str, reason: &str) -> Result<(), ForgeError> {
        self.suspend_account(account, reason)
    }

    /// Resume an account: clears its hold. Does not retry old jobs.
    pub fn resume_account(&self, account: &str) -> Result<(), ForgeError> {
        let account = account.to_string();
        self.inner.write(|conn| {
            conn.execute(
                "DELETE FROM account_holds WHERE account=?",
                params![account],
            )
            .map_err(db_err)?;
            Ok(())
        })
    }

    /// Alias using the task wording.
    pub fn resume_assignment(&self, account: &str) -> Result<(), ForgeError> {
        self.resume_account(account)
    }

    /// Current hold reason for an account, if suspended.
    pub fn suspended_reason(&self, account: &str) -> Result<Option<String>, ForgeError> {
        self.inner
            .read(|conn| self.inner.hold_reason(conn, account))
    }

    pub fn is_suspended(&self, account: &str) -> Result<bool, ForgeError> {
        Ok(self.suspended_reason(account)?.is_some())
    }

    /// Assignments (jobs that reached running) for `account` with
    /// `assigned_at > now - hours`, newest first — the `--duet-cap`
    /// rolling-window count source.
    pub fn recent_assignments(&self, account: &str, hours: i64) -> Result<Vec<Job>, ForgeError> {
        if hours <= 0 {
            return Err(other("invalid_window_hours"));
        }
        let account = account.to_string();
        self.inner.read(|conn| {
            let since = self.inner.now() - hours * 3600;
            let sql = format!(
                "SELECT {COLS} FROM jobs WHERE account=? AND assigned_at IS NOT NULL AND assigned_at>? \
                 ORDER BY assigned_at DESC,created_at DESC"
            );
            let mut stmt = conn.prepare(&sql).map_err(db_err)?;
            let mut rows = stmt.query(params![account, since]).map_err(db_err)?;
            let mut out = Vec::new();
            while let Some(r) = rows.next().map_err(db_err)? {
                out.push(row_to_job(r)?.job);
            }
            Ok(out)
        })
    }

    /// Count form of `recent_assignments`.
    pub fn recent_assignment_count(&self, account: &str, hours: i64) -> Result<i64, ForgeError> {
        if hours <= 0 {
            return Err(other("invalid_window_hours"));
        }
        let account = account.to_string();
        self.inner.read(|conn| {
            let since = self.inner.now() - hours * 3600;
            conn.query_row(
                "SELECT COUNT(*) FROM jobs WHERE account=? AND assigned_at IS NOT NULL AND assigned_at>?",
                params![account, since],
                |r| r.get::<_, i64>(0),
            )
            .map_err(db_err)
        })
    }

    // ------------------------------------------------------------ counts / gc

    /// Open jobs (not done/failed/cancelled) — the 100-job ceiling input.
    pub fn open_jobs_count(&self) -> Result<i64, ForgeError> {
        self.inner.read(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM jobs WHERE state NOT IN ('done','failed','cancelled')",
                [],
                |r| r.get::<_, i64>(0),
            )
            .map_err(db_err)
        })
    }

    pub fn count_open_jobs(&self) -> Result<i64, ForgeError> {
        self.open_jobs_count()
    }

    /// Garbage-collect finished jobs ended more than `LEDGER_GC_SECS`
    /// (2 days) ago. Open jobs are never collected. Returns rows deleted.
    pub fn gc_expired(&self) -> Result<usize, ForgeError> {
        self.inner.write(|conn| {
            let cutoff = self.inner.now() - limits::LEDGER_GC_SECS as i64;
            let n = conn
                .execute(
                    "DELETE FROM jobs WHERE ended_at IS NOT NULL AND ended_at<? \
                     AND state NOT IN ('pending','reserved','running')",
                    params![cutoff],
                )
                .map_err(db_err)?;
            Ok(n)
        })
    }

    pub fn gc(&self) -> Result<usize, ForgeError> {
        self.gc_expired()
    }

    // ------------------------------------------------------------ listing (integration)

    /// List jobs oldest-first, optionally filtered by account and/or
    /// state. `limit == 0` means no limit. Integration surface for the
    /// server list route, the MCP `forge_list_jobs` tool, and the worker
    /// reservation scan.
    pub fn list_jobs(
        &self,
        account: Option<&str>,
        state: Option<JobState>,
        limit: usize,
    ) -> Result<Vec<Job>, ForgeError> {
        self.inner.read(|conn| {
            let mut sql = format!("SELECT {COLS} FROM jobs WHERE 1=1");
            if account.is_some() {
                sql.push_str(" AND account=?");
            }
            if state.is_some() {
                sql.push_str(" AND state=?");
            }
            sql.push_str(" ORDER BY created_at ASC,rowid ASC");
            if limit > 0 {
                sql.push_str(" LIMIT ?");
            }
            let mut stmt = conn.prepare(&sql).map_err(db_err)?;
            let mut params_vec: Vec<&dyn rusqlite::ToSql> = Vec::new();
            let account_s;
            let state_s;
            if let Some(a) = account {
                account_s = a.to_string();
                params_vec.push(&account_s);
            }
            if let Some(s) = state {
                state_s = state_name(s).to_string();
                params_vec.push(&state_s);
            }
            let limit_v = limit as i64;
            if limit > 0 {
                params_vec.push(&limit_v);
            }
            let mut rows = stmt.query(params_vec.as_slice()).map_err(db_err)?;
            let mut out = Vec::new();
            while let Some(row) = rows.next().map_err(db_err)? {
                out.push(row_to_job(row)?.job);
            }
            Ok(out)
        })
    }

    /// Oldest pending jobs for one account (worker reservation scan).
    pub fn pending_jobs(&self, account: &str, limit: usize) -> Result<Vec<Job>, ForgeError> {
        self.list_jobs(Some(account), Some(JobState::Pending), limit)
    }

    /// Bind Responses settings to a job (`responses_api._remember`).
    /// Re-binding with the same fingerprint replays the stored binding;
    /// a different fingerprint is `ContentConflict`. Returns the stored
    /// `(settings_json, fingerprint, auto_key)`.
    pub fn bind_response(
        &self,
        job_id: &str,
        settings_json: &str,
        fingerprint: &str,
        auto_key: Option<&str>,
    ) -> Result<(String, String, Option<String>), ForgeError> {
        let job_id = job_id.to_string();
        let settings_json = settings_json.to_string();
        let fingerprint = fingerprint.to_string();
        let auto_key = auto_key.map(str::to_string);
        self.inner.write(|conn| {
            let _ = job_by_id(conn, &job_id)?;
            let existing: Option<(String, String, Option<String>)> = conn
                .query_row(
                    "SELECT settings,fingerprint,auto_key FROM response_bindings WHERE job_id=?",
                    params![job_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(db_err)?;
            if let Some((s, fp, ak)) = existing {
                if fp != fingerprint {
                    return Err(ForgeError::ContentConflict);
                }
                return Ok((s, fp, ak));
            }
            conn.execute(
                "INSERT INTO response_bindings(job_id,settings,fingerprint,auto_key) VALUES(?,?,?,?)",
                params![job_id, settings_json, fingerprint, auto_key],
            )
            .map_err(db_err)?;
            let row: (String, String, Option<String>) = conn
                .query_row(
                    "SELECT settings,fingerprint,auto_key FROM response_bindings WHERE job_id=?",
                    params![job_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .map_err(db_err)?;
            Ok(row)
        })
    }

    /// Load a Responses binding (`responses_api._load`); `None` when the
    /// job was not created through the Responses API.
    pub fn load_response(
        &self,
        job_id: &str,
    ) -> Result<Option<(String, String, Option<String>)>, ForgeError> {
        self.inner.read(|conn| {
            conn.query_row(
                "SELECT settings,fingerprint,auto_key FROM response_bindings WHERE job_id=?",
                params![job_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(db_err)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn async_wrappers_smoke() {
        let ledger = Ledger::in_memory().unwrap();
        let created = ledger
            .get_or_create_job_async(Some("k1".into()), String::new(), "hello".into())
            .await
            .unwrap();
        let job = created.job();
        let done = ledger
            .record_result_async(job.id.clone(), "answer".into(), true)
            .await
            .unwrap();
        assert_eq!(done.answer.as_deref(), Some("answer"));
    }
}
