//! duetforge-connect — remote connector registration, HTTPS proxy path,
//! OMP entries and the Claude Code session bridge.
//!
//! Spec: `{connect,omp_profile,config,worker}` and
//! `claude-duet-bridge` (`duet-bridge` runner flags,
//! `README.md` tool semantics). Naming follows the DuetForge the
//! model/env strings are `duetforge` / `DUETFORGE`, never the old name.

#![allow(async_fn_in_trait)]

pub mod bridge;
pub mod connect;
pub mod jsons;
pub mod omp_profile;

pub use bridge::{
    clamp_wait_seconds, judge, BridgeConfig, BridgeError, BridgeMessage, BridgeSession,
    ChildProcessSessionBridge, SessionBridge, SessionMode, StartSessionRequest,
};
pub use connect::{
    canonical_with_host, connect, connector_spec, default_connector_tools, disconnect,
    fragment_update, omp_fragment, parse_check_report, prepare, prepare_with, probe_capabilities,
    publish, valid_connector_host, valid_host, verify_file, CheckReport, ConnectParams, Connection,
    ConnectorTool, DisconnectReport, FragmentOptions, PrepareOutcome, ACCOUNT_URL,
    DEFAULT_API_PORT, DEFAULT_WORKER_PORT, EARLIER, ENV, GUIDE, MODEL, PROXY_FILE,
};
pub use jsons::{canonical, decode_strict};
// `seen` / `seen_value` / `billing` are defined at this crate root below.
pub use omp_profile::GUIDE as OMP_GUIDE;
pub use omp_profile::{
    folder_identity, folder_identity_value, front_matter, load_profile, profile_digest,
    scan_skills, valid_skill_name, Profile, ScannedSkill, COMMAND_SKILLS, MAX_DEPTH_SKILLS,
    MAX_SKILLS, OMP_PROFILE_FILE, OMP_TOOLS, PROFILE_BYTES, PROFILE_VERSION, SKILL_BYTES,
    TEXT_EXTENSIONS,
};

use serde_json::Value;

/// Errors of this crate. `ChangedOrInvalid` mirrors the
/// `SystemExit("{file}이 변경되었거나 잘못된 형식입니다...")` guard: a file
/// the user customized is never overwritten.
#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("{0}")]
    InvalidArgument(String),
    #[error("invalid host {0:?}: use a DNS name without scheme, port or path")]
    InvalidHost(String),
    #[error("{file} was changed or is in the wrong format; original preserved, stopping")]
    ChangedOrInvalid { file: String },
    #[error("invalid file {path}: {reason} (private regular file of the owner only; no links)")]
    InvalidFile { path: String, reason: String },
    #[error("OMP profile: {0}")]
    Profile(String),
    #[error("skill_path_denied: {0}")]
    SkillDenied(String),
    #[error("skill_not_text: {0}")]
    SkillNotText(String),
    #[error("skill_changed: {0}")]
    SkillChanged(String),
    #[error("skill not found: {0}")]
    SkillNotFound(String),
    #[error("capabilities check failed: {0}")]
    Capabilities(String),
    #[error("bridge: {0}")]
    Bridge(#[from] BridgeError),
    #[error("http: {0}")]
    Http(#[from] reqwest::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

impl ConnectError {
    /// Map onto the shared core error so HTTP layers can use
    /// `duetforge_core::status::of`. User-content guards become 400s via
    /// `Other`; callers that need finer mapping match the variant first.
    pub fn into_forge_error(self) -> duetforge_core::ForgeError {
        match self {
            ConnectError::ChangedOrInvalid { .. } | ConnectError::InvalidArgument(_) => {
                duetforge_core::ForgeError::Other(self.to_string())
            }
            other => duetforge_core::ForgeError::Other(other.to_string()),
        }
    }
}

/// `connect.seen(value)`: `None` -> "기록 없음"; a non-negative int
/// (booleans are not ints) -> UTC ISO-8601 seconds; anything else is an error.
pub fn seen(value: Option<i64>) -> Result<String, ConnectError> {
    match value {
        None => Ok("기록 없음".into()),
        Some(v) if v >= 0 => Ok(format_seen(v)),
        Some(_) => Err(ConnectError::InvalidArgument(
            "seen timestamp must be a non-negative integer".into(),
        )),
    }
}

pub(crate) fn format_seen(secs: i64) -> String {
    match chrono::DateTime::from_timestamp(secs, 0) {
        Some(dt) => dt.format("%Y-%m-%dT%H:%M:%S+00:00").to_string(),
        None => format!("{secs}"),
    }
}

/// Strict variant of [`seen`] over a JSON value, for capability payloads.
pub fn seen_value(value: Option<&Value>) -> Result<String, ConnectError> {
    match value {
        None | Some(Value::Null) => Ok("기록 없음".into()),
        Some(Value::Number(n)) => match n.as_i64() {
            Some(v) if v >= 0 && n.is_i64() => Ok(format_seen(v)),
            _ => Err(ConnectError::InvalidArgument(
                "seen timestamp must be a non-negative integer".into(),
            )),
        },
        Some(_) => Err(ConnectError::InvalidArgument(
            "seen timestamp must be a non-negative integer".into(),
        )),
    }
}

/// `connect.billing(policy)`: only the two known policies print;
/// anything else is a `ValueError`.
pub fn billing(policy: &str) -> Result<String, ConnectError> {
    match policy {
        "blocked" => Ok(
            "차단 중 (blocked). Duet 전용 크레딧만 차감된다는 확인이 없어 요청을 전달하지 않습니다."
                .into(),
        ),
        "claude_plan_opt_in" => Ok(
            "기존 공유 플랜 승인이 활성화되어 있습니다. Claude 구독 한도가 사용될 수 있습니다."
                .into(),
        ),
        other => Err(ConnectError::InvalidArgument(format!(
            "unknown billing policy {other:?}"
        ))),
    }
}
