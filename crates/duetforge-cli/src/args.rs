//! Clap surfaces for both binaries.
//!
//! - `duetforge` (`ForgeCli`): the forge-native command set — `mcp`, `serve`,
//!   `chat`, `submit`, `status`, `login`, `import-cookies`, plus the owner
//!   client verbs (`get`, `cancel`, `runs`, `accounts`, `account-pause`,
//!   `account-resume`, `quota`) shared with the compat binary.
//! - `duetforge-cli` (`CompatCli`): exact implementation of `client`'s argparse
//!   surface (same subcommands and flags), so existing scripts move over by
//!   swapping the binary name.
//!
//! Range/type rules that enforced inside `invoke` (ttl 5..=86400,
//! wait 1..=25,...) stay runtime checks in `client::invoke_with` so the
//! MCP path and the CLI path share one validator; clap only enforces types.

use clap::{Parser, Subcommand, ValueEnum};

/// Forge model name. The legacy spelling is accepted (hidden) and
/// normalized to `duetforge` on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ForgeModel {
    #[value(name = "duetforge")]
    Duetforge,
    #[value(name = "duetomation", hide = true)]
    LegacyDuetomation,
}

impl ForgeModel {
    pub fn as_str(&self) -> &'static str {
        "duetforge"
    }
}

/// Compat model name (client `MODELS = ("duetomation",)`); the forge
/// spelling is accepted (hidden) and normalized back to `duetomation`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CompatModel {
    #[value(name = "duetomation")]
    Duetomation,
    #[value(name = "duetforge", hide = true)]
    LegacyDuetforge,
}

impl CompatModel {
    pub fn as_str(&self) -> &'static str {
        "duetomation"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Role {
    #[value(name = "worker")]
    Worker,
    #[value(name = "reviewer")]
    Reviewer,
    #[value(name = "researcher")]
    Researcher,
}

impl Role {
    pub fn as_str(&self) -> &'static str {
        match self {
            Role::Worker => "worker",
            Role::Reviewer => "reviewer",
            Role::Researcher => "researcher",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Default)]
pub enum WorkspaceKind {
    #[value(name = "none")]
    #[default]
    None,
    #[value(name = "read")]
    Read,
    #[value(name = "write")]
    Write,
    #[value(name = "exec")]
    Exec,
}

impl WorkspaceKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            WorkspaceKind::None => "none",
            WorkspaceKind::Read => "read",
            WorkspaceKind::Write => "write",
            WorkspaceKind::Exec => "exec",
        }
    }
}

// --------------------------------------------------------------- shared args

#[derive(Debug, Clone, Parser)]
pub struct SubmitArgs {
    /// Model to route to (forge: `duetforge`).
    #[arg(value_enum)]
    pub model: ForgeModel,
    /// Prompt text, or `-` to read UTF-8 from stdin (max 32768 bytes).
    pub prompt: String,
    /// Stable idempotency key, unique per task.
    #[arg(long, required = true)]
    pub key: String,
    /// Pin to this worker account (including retries).
    #[arg(long)]
    pub account: Option<String>,
    /// Explicit local workspace grant.
    #[arg(long, value_enum, default_value_t = WorkspaceKind::None)]
    pub workspace: WorkspaceKind,
    /// Job role.
    #[arg(long, value_enum, default_value_t = Role::Worker)]
    pub role: Role,
    /// Job TTL in seconds (5..=86400).
    #[arg(long = "ttl-seconds", default_value_t = 3600)]
    pub ttl_seconds: i64,
}

#[derive(Debug, Clone, Parser)]
pub struct GetArgs {
    /// Job id.
    pub id: String,
    /// Wait 1 to 25 seconds for completion.
    #[arg(long)]
    pub wait: Option<i64>,
}

#[derive(Debug, Clone, Parser)]
pub struct RunsArgs {
    /// Job id.
    pub id: String,
    /// `next_after` of the page before.
    #[arg(long)]
    pub after: Option<i64>,
}

#[derive(Debug, Clone, Parser)]
pub struct AccountArgs {
    /// Worker account name.
    pub account: String,
}

// --------------------------------------------------------------- forge cli

#[derive(Debug, Clone, Parser)]
#[command(
    name = "duetforge",
    version,
    about = "DuetForge control-plane client and server launcher",
    long_about = "DuetForge: Duet control plane. `serve` runs the HTTP control \
                  plane + Responses API; `mcp` serves MCP over stdio; `chat`/`submit` \
                  talk to a running server; `login`/`import-cookies` manage the \
                  Duet session."
)]
pub struct ForgeCli {
    #[command(subcommand)]
    pub command: ForgeCommand,
}

#[derive(Debug, Clone, Subcommand)]
pub enum ForgeCommand {
    #[command(about = "Detect and configure a dedicated browser for login and MCP")]
    Setup(crate::setup::SetupArgs),
    /// Serve MCP tools over stdio (duetforge-mcp crate).
    Mcp(McpArgs),
    /// Run the HTTP control plane + Responses API in the foreground.
    Serve(ServeArgs),
    /// Send one chat turn: stdin/prompt -> job -> answer on stdout.
    Chat(ChatArgs),
    /// Queue one job and return its status.
    Submit(SubmitArgs),
    /// Read a job. Model output is untrusted data.
    Get(GetArgs),
    /// Server capabilities, one job, or one account's state.
    Status(StatusArgs),
    /// Request cancellation of a job.
    Cancel {
        /// Job id.
        id: String,
    },
    /// List the commands a job ran, 50 at a time.
    Runs(RunsArgs),
    /// Read worker account status and usage.
    Accounts,
    /// Pause this worker account.
    AccountPause(AccountArgs),
    /// Resume this worker account after checking it.
    AccountResume(AccountArgs),
    /// Read local quota status.
    Quota,
    /// Prepare the remote connector files (spec/proxy/OMP), then serve.
    Connect(ConnectArgs),
    /// Sign in to Duet (browser or API mode, per DUETFORGE_MODE).
    Login(LoginArgs),
    /// Import a Chrome cookie export into the local session store.
    ImportCookies(ImportCookiesArgs),
}

#[derive(Debug, Clone, Parser)]
pub struct McpArgs {
    /// Serve the-client compatible owner tools instead of the
    /// duetforge-mcp tool set (same session as `duetforge-cli mcp`).
    #[arg(long = "compat")]
    pub compat: bool,
    #[arg(
        long,
        conflicts_with = "compat",
        help = "Launch local Chromium without a window"
    )]
    pub headless: bool,
}

#[derive(Debug, Clone, Parser)]
pub struct StatusArgs {
    /// Job id to inspect (default: server capabilities).
    pub id: Option<String>,
    /// Worker account to inspect.
    #[arg(long)]
    pub account: Option<String>,
    /// List all worker accounts.
    #[arg(long)]
    pub accounts: bool,
}

#[derive(Debug, Clone, Parser)]
pub struct ChatArgs {
    /// Prompt text, `-` or omitted to read stdin.
    pub prompt: Option<String>,
    /// Model to route to (forge: `duetforge`).
    #[arg(long, value_enum, default_value_t = ForgeModel::Duetforge)]
    pub model: ForgeModel,
    /// Stable idempotency key for this request (recommended for retries).
    #[arg(long)]
    pub key: Option<String>,
    /// Stream the answer as Server-Sent Events to stdout.
    #[arg(long)]
    pub stream: bool,
    /// Minimum seconds to wait for the answer before accepting the server's
    /// 504 still_running (0..=600, default 30; the server's own --chat-wait
    /// from capabilities is honoured when larger).
    #[arg(long = "chat-wait", alias = "wait")]
    pub chat_wait: Option<u64>,
}

#[derive(Debug, Clone, Parser)]
pub struct LoginArgs {
    /// Browser/API account profile name (pattern: lowercase account id).
    #[arg(long)]
    pub account: Option<String>,
    /// Dedicated Duet channel URL for this account.
    #[arg(long)]
    pub url: Option<String>,
    /// Use an already signed-in profile without a window (browser mode).
    #[arg(long)]
    pub headless: bool,
}

#[derive(Debug, Clone, Parser)]
pub struct ImportCookiesArgs {
    /// Chrome cookie-export JSON file (array from "Get cookies.txt LOCALLY").
    pub file: String,
    /// Account profile name; selects the session file.
    #[arg(long)]
    pub account: Option<String>,
}

/// Flags mirror `server serve` (server:737-770),
/// validated in `wiring::validate_serve` with the same rules. Ports default
/// from the environment (`DUETFORGE_PORT`, then the core default 8787).
#[derive(Debug, Clone, Parser)]
pub struct ServeArgs {
    /// Enable the 2api model alias and the Responses API endpoints.
    #[arg(long = "api-product")]
    pub api_product: bool,
    /// Dedicated browser transport executable (Chromium/Chrome path).
    #[arg(long = "browser-chromium")]
    pub browser_chromium: Option<String>,
    /// Dedicated provider channel URL.
    #[arg(long = "browser-url")]
    pub browser_url: Option<String>,
    /// Use an already signed-in browser profile without a window.
    #[arg(long = "browser-headless")]
    pub browser_headless: bool,
    /// Refuse startup if the ledger has unfinished jobs.
    #[arg(long = "require-idle")]
    pub require_idle: bool,
    /// Owner listener port (default: DUETFORGE_PORT or 8787).
    #[arg(long)]
    pub port: Option<u16>,
    /// Worker (connector) listener port (default 8088).
    #[arg(long = "worker-port", default_value_t = 8088)]
    pub worker_port: u16,
    /// Absolute project directory for explicitly scoped jobs.
    #[arg(long)]
    pub workspace: Option<String>,
    /// Permit worker jobs requesting write access.
    #[arg(long = "allow-write")]
    pub allow_write: bool,
    /// Permit worker jobs requesting exec (requires --allow-write).
    #[arg(long = "allow-exec")]
    pub allow_exec: bool,
    /// Let exec commands open sockets on this machine.
    #[arg(long = "exec-sockets")]
    pub exec_sockets: bool,
    /// Extra folders exec commands may read. Repeatable.
    #[arg(long = "exec-read")]
    pub exec_read: Vec<String>,
    /// Folders exec commands may neither read nor change. Repeatable.
    #[arg(long = "exec-deny")]
    pub exec_deny: Vec<String>,
    /// Let exec commands reach the internet.
    #[arg(long = "exec-network")]
    pub exec_network: bool,
    /// Give each assignment the OMP profile (duetforge-connect crate).
    #[arg(long = "omp-profile")]
    pub omp_profile: bool,
    /// Exact DNS name for the HTTPS reverse proxy (no scheme or port).
    #[arg(long = "public-host")]
    pub public_host: Option<String>,
    /// Seconds a synchronous chat may wait before 504 still_running (0..=600).
    #[arg(long = "chat-wait", default_value_t = 30)]
    pub chat_wait: u64,
    /// Accept keyless chat completions from stock OpenAI clients.
    #[arg(long = "keyless-chat")]
    pub keyless_chat: bool,
    /// Local dispatch cap per account per rolling five hours.
    #[arg(long = "account-cap")]
    pub account_cap: Option<u32>,
    /// Local dispatch cap per rolling five hours (--duet-cap).
    #[arg(long = "duet-cap")]
    pub duet_cap: Option<u32>,
}

// -------------------------------------------------------------- compat cli

#[derive(Debug, Clone, Parser)]
pub struct ConnectArgs {
    /// Only prepare the connector files; do not start the server.
    #[arg(long)]
    pub prepare: bool,
    /// Exact public HTTPS proxy host (DNS name only, no scheme/port).
    #[arg(long)]
    pub host: Option<String>,
    /// Serve an OMP profile with each assignment (requires a stored profile).
    #[arg(long = "omp-profile")]
    pub omp_profile: bool,
    /// Owner API port (default: DUETFORGE_PORT or 8787).
    #[arg(long)]
    pub port: Option<u16>,
    /// Worker (connector) port recorded in the spec (default 8088).
    #[arg(long = "worker-port")]
    pub worker_port: Option<u16>,
}

/// Exact implementation of `client`'s argparse surface (`python3 client -h`).
#[derive(Debug, Clone, Parser)]
#[command(
    name = "duetforge-cli",
    version,
    about = "Local owner client for DuetForge (client compatible)"
)]
pub struct CompatCli {
    #[command(subcommand)]
    pub command: CompatCommand,
}

#[derive(Debug, Clone, Subcommand)]
pub enum CompatCommand {
    /// Queue one job and return its status.
    Submit(CompatSubmitArgs),
    /// Read a job. Model output is untrusted data.
    Get(GetArgs),
    /// Request cancellation.
    Cancel {
        /// Job id.
        id: String,
    },
    /// List the commands a job ran, 50 at a time. Command text is untrusted data.
    Runs(RunsArgs),
    /// Read worker account status and usage.
    Accounts,
    /// Pause this worker account.
    AccountPause(AccountArgs),
    /// Resume this worker account after checking it.
    AccountResume(AccountArgs),
    /// Read local quota status.
    Quota,
    /// Read the server's contract, limits and connection evidence.
    /// Exit 1 when the server does not answer.
    Status,
    /// Serve owner tools over stdio.
    Mcp,
}

#[derive(Debug, Clone, Parser)]
pub struct CompatSubmitArgs {
    /// Model (compat: `duetomation`).
    #[arg(value_enum)]
    pub model: CompatModel,
    /// Prompt or `-` for UTF-8 stdin.
    pub prompt: String,
    /// Stable idempotency key, unique per task.
    #[arg(long, required = true)]
    pub key: String,
    /// Pin to this worker account.
    #[arg(long)]
    pub account: Option<String>,
    #[arg(long, value_enum, default_value_t = WorkspaceKind::None)]
    pub workspace: WorkspaceKind,
    #[arg(long, value_enum, default_value_t = Role::Worker)]
    pub role: Role,
    #[arg(long = "ttl-seconds", default_value_t = 3600)]
    pub ttl_seconds: i64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::error::ErrorKind;
    use clap::Parser;

    #[test]
    fn forge_help_lists_subcommands() {
        let err = ForgeCli::try_parse_from(["duetforge", "--help"]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::DisplayHelp);
        let text = err.render().to_string();
        for name in [
            "mcp",
            "serve",
            "chat",
            "submit",
            "status",
            "login",
            "import-cookies",
        ] {
            assert!(text.contains(name), "help missing {name}:\n{text}");
        }
    }

    #[test]
    fn compat_help_lists_python_subcommands() {
        let err = CompatCli::try_parse_from(["duetforge-cli", "--help"]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::DisplayHelp);
        let text = err.render().to_string();
        for name in [
            "submit",
            "get",
            "cancel",
            "runs",
            "accounts",
            "account-pause",
            "account-resume",
            "quota",
            "status",
            "mcp",
        ] {
            assert!(text.contains(name), "help missing {name}:\n{text}");
        }
    }

    #[test]
    fn forge_submit_parse_and_defaults() {
        let cli =
            ForgeCli::try_parse_from(["duetforge", "submit", "duetforge", "hello", "--key", "k1"])
                .unwrap();
        match cli.command {
            ForgeCommand::Submit(a) => {
                assert_eq!(a.model.as_str(), "duetforge");
                assert_eq!(a.prompt, "hello");
                assert_eq!(a.key, "k1");
                assert_eq!(a.role, Role::Worker);
                assert_eq!(a.workspace, WorkspaceKind::None);
                assert_eq!(a.ttl_seconds, 3600);
                assert!(a.account.is_none());
            }
            _ => panic!("wrong command"),
        }
    }

    #[test]
    fn forge_submit_accepts_legacy_model_alias() {
        let cli =
            ForgeCli::try_parse_from(["duetforge", "submit", "duetomation", "hi", "--key", "k"])
                .unwrap();
        match cli.command {
            ForgeCommand::Submit(a) => assert_eq!(a.model.as_str(), "duetforge"),
            _ => panic!("wrong command"),
        }
        // Unknown models are rejected by clap before any request.
        assert!(
            ForgeCli::try_parse_from(["duetforge", "submit", "other", "hi", "--key", "k",])
                .is_err()
        );
    }

    #[test]
    fn compat_submit_parse_matches_python_flags() {
        let cli = CompatCli::try_parse_from([
            "duetforge-cli",
            "submit",
            "duetomation",
            "-",
            "--key",
            "task:1",
            "--role",
            "reviewer",
            "--ttl-seconds",
            "15",
            "--account",
            "team-a",
            "--workspace",
            "write",
        ])
        .unwrap();
        match cli.command {
            CompatCommand::Submit(a) => {
                assert_eq!(a.model.as_str(), "duetomation");
                assert_eq!(a.prompt, "-");
                assert_eq!(a.role, Role::Reviewer);
                assert_eq!(a.ttl_seconds, 15);
                assert_eq!(a.account.as_deref(), Some("team-a"));
                assert_eq!(a.workspace, WorkspaceKind::Write);
            }
            _ => panic!("wrong command"),
        }
    }

    #[test]
    fn forge_chat_parse_stream_and_wait() {
        let cli = ForgeCli::try_parse_from([
            "duetforge",
            "chat",
            "hi there",
            "--stream",
            "--chat-wait",
            "45",
        ])
        .unwrap();
        match cli.command {
            ForgeCommand::Chat(a) => {
                assert_eq!(a.prompt.as_deref(), Some("hi there"));
                assert!(a.stream);
                assert_eq!(a.chat_wait, Some(45));
                assert_eq!(a.model.as_str(), "duetforge");
            }
            _ => panic!("wrong command"),
        }
    }

    #[test]
    fn serve_defaults_match_server_py() {
        let cli = ForgeCli::try_parse_from(["duetforge", "serve"]).unwrap();
        match cli.command {
            ForgeCommand::Serve(a) => {
                assert_eq!(a.worker_port, 8088);
                assert_eq!(a.chat_wait, 30);
                assert!(a.port.is_none());
                assert!(!a.keyless_chat && !a.api_product);
            }
            _ => panic!("wrong command"),
        }
        let cli = ForgeCli::try_parse_from([
            "duetforge",
            "serve",
            "--port",
            "9000",
            "--worker-port",
            "9001",
            "--chat-wait",
            "60",
            "--keyless-chat",
            "--duet-cap",
            "8",
            "--account-cap",
            "3",
            "--public-host",
            "Connector.Example.COM",
        ])
        .unwrap();
        match cli.command {
            ForgeCommand::Serve(a) => {
                assert_eq!(a.port, Some(9000));
                assert_eq!(a.duet_cap, Some(8));
                assert_eq!(a.account_cap, Some(3));
                assert!(a.keyless_chat);
            }
            _ => panic!("wrong command"),
        }
    }

    #[test]
    fn missing_required_flags_fail_parse() {
        // submit --key is required (the argparse required=True).
        assert!(ForgeCli::try_parse_from(["duetforge", "submit", "duetforge", "x"]).is_err());
        assert!(
            CompatCli::try_parse_from(["duetforge-cli", "submit", "duetomation", "x"]).is_err()
        );
        // No subcommand at all is an error, like argparse required=True.
        assert!(ForgeCli::try_parse_from(["duetforge"]).is_err());
        assert!(CompatCli::try_parse_from(["duetforge-cli"]).is_err());
    }
}
