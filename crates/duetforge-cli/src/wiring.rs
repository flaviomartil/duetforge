//! Wiring from CLI args to sibling crates, plus the `chat` HTTP path.
//!
//! - `serve` composes `duetforge_server::serve` over the durable
//!   `LedgerStore` (`crate::integration`, wave 2): jobs survive restart,
//!   the Responses subtree mounts when `--api-product` is set (behind
//!   the owner guard), and in browser mode a local worker loop executes
//!   queued jobs through the CDP driver. The connector listener on
//!   `--worker-port` (remote workers) remains pending composition and is
//!   stated on stderr at startup, never hidden.
//! - `mcp` adapts `duetforge_api` transports (api mode) or the real
//!   browser driver (`BrowserMcpTransport`, browser mode) to
//!   `duetforge_mcp::transport::DuetTransport`, with a ledger+chat
//!   `ForgeBackend` for the `forge_*` tools.
//! - `login`: api mode reports an existing session; browser mode runs
//!   the interactive CDP login.
//! - `import-cookies` uses `duetforge_api::import_chrome_cookie_export`.
//!   `validate_serve` is a faithful implementation of server's `parser.error` rules
//!   and runs before any delegation.

use std::io::{Read, Write};
use std::path::PathBuf;

use serde_json::{json, Value};

use crate::args::{ChatArgs, ConnectArgs, ImportCookiesArgs, LoginArgs, McpArgs, ServeArgs};
use crate::client::{
    encode, read_prompt_limited, validate_response, ClientError, HttpRequest, InvokeError,
    OwnerTransport, MAX_WIRE,
};
use crate::validate::{valid_account, valid_public_host};

/// Everything `duetforge serve` needs, resolved from flags + environment,
/// before mapping onto `duetforge_server::ServerConfig` + `AppState` in
/// `run_serve`. Fields with no server-crate counterpart yet (`worker_port`,
/// `public_host` beyond `allowed_hosts`, workspace/exec grants, browser
/// transport options, caps) are validated here and recorded for the
/// integrator composition (see CROSS-CRATE NEEDS).
#[derive(Debug, Clone)]
pub struct ServePlan {
    pub config: duetforge_core::Config,
    pub worker_port: u16,
    pub chat_wait: u64,
    pub keyless_chat: bool,
    pub api_product: bool,
    pub duet_cap: Option<u32>,
    pub account_cap: Option<u32>,
    pub public_host: Option<String>,
    pub workspace: Option<PathBuf>,
    pub allow_write: bool,
    pub allow_exec: bool,
    pub exec_sockets: bool,
    pub exec_network: bool,
    pub exec_read: Vec<PathBuf>,
    pub exec_deny: Vec<PathBuf>,
    pub require_idle: bool,
    pub omp_profile: bool,
    pub browser_chromium: Option<PathBuf>,
    pub browser_url: Option<String>,
    pub browser_headless: bool,
}

/// Implementation of server main() serve-option validation (lines 805-830).
/// Returns `Err(message)` mirroring each `parser.error(...)` text.
pub fn validate_serve(args: &ServeArgs, home: &std::path::Path) -> Result<(), String> {
    let port = args.port.unwrap_or(8787);
    if args.chat_wait > 600
        || args.duet_cap == Some(0)
        || args.account_cap == Some(0)
        || port == 0
        || port == args.worker_port
        || args.worker_port == 0
    {
        return Err("Check the port, wait or dispatch cap.".into());
    }
    if args.browser_chromium.is_some()
        && (!args.api_product || args.workspace.is_some() || args.omp_profile)
    {
        return Err(
            "Browser mode requires --api-product and supports text without workspace or OMP tools."
                .into(),
        );
    }
    if (args.browser_url.is_some() || args.browser_headless) && args.browser_chromium.is_none() {
        return Err("Browser options require --browser-chromium.".into());
    }
    if args.allow_write && args.workspace.is_none() {
        return Err("--allow-write requires --workspace.".into());
    }
    if args.allow_exec && !args.allow_write {
        return Err("--allow-exec requires --allow-write: a command can change files.".into());
    }
    if (args.exec_sockets
        || args.exec_network
        || !args.exec_read.is_empty()
        || !args.exec_deny.is_empty())
        && !args.allow_exec
    {
        return Err(
            "--exec-sockets, --exec-network, --exec-read and --exec-deny require --allow-exec."
                .into(),
        );
    }
    if let Some(ws) = &args.workspace {
        let root = PathBuf::from(ws);
        if !root.is_absolute() || !root.is_dir() || root.is_symlink() {
            return Err("Choose an existing absolute project directory without a symlink.".into());
        }
        // realpath == normpath: the given path is already fully resolved.
        match root.canonicalize() {
            Ok(canon) if canon == root => {}
            Ok(canon) => {
                return Err(format!(
                    "Pass the resolved path without symlinked folders: {}",
                    canon.display()
                ))
            }
            Err(_) => {
                return Err(
                    "Choose an existing absolute project directory without a symlink.".into(),
                )
            }
        }
        // Keep the project separate from private storage. (The check
        // also excludes the server source tree; a compiled binary has no
        // source tree to exclude — see final report divergences.)
        let root_canon = root.canonicalize().unwrap_or_else(|_| root.clone());
        let home_canon = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());
        if root_canon == home_canon
            || root_canon.starts_with(&home_canon)
            || home_canon.starts_with(&root_canon)
        {
            return Err(
                "Keep the project separate from the server source and its private storage.".into(),
            );
        }
    }
    if let Some(host) = &args.public_host {
        let lowered = host.to_lowercase();
        if !valid_public_host(&lowered) {
            return Err("Pass the exact DNS name, without a scheme or port.".into());
        }
    }
    Ok(())
}

/// Resolve flags + `duetforge_core::Config::load()` into a `ServePlan`.
pub fn serve_plan(args: &ServeArgs) -> Result<ServePlan, String> {
    let mut config = duetforge_core::Config::load();
    if let Some(p) = args.port {
        config.port = p;
    }
    validate_serve(args, &config.home)?;
    Ok(ServePlan {
        config,
        worker_port: args.worker_port,
        chat_wait: args.chat_wait,
        keyless_chat: args.keyless_chat,
        api_product: args.api_product,
        duet_cap: args.duet_cap,
        account_cap: args.account_cap,
        public_host: args.public_host.as_ref().map(|h| h.to_lowercase()),
        workspace: args.workspace.as_ref().map(PathBuf::from),
        allow_write: args.allow_write,
        allow_exec: args.allow_exec,
        exec_sockets: args.exec_sockets,
        exec_network: args.exec_network,
        exec_read: args.exec_read.iter().map(PathBuf::from).collect(),
        exec_deny: args.exec_deny.iter().map(PathBuf::from).collect(),
        require_idle: args.require_idle,
        omp_profile: args.omp_profile,
        browser_chromium: args.browser_chromium.as_ref().map(PathBuf::from),
        browser_url: args.browser_url.clone(),
        browser_headless: args.browser_headless,
    })
}

// (not_wired helper removed: serve/mcp/login are wired to sibling crates now)

fn server_fault(message: impl Into<String>) -> InvokeError {
    InvokeError::Client(ClientError::new("server", &message.into()))
}

/// `duetforge serve`: bind the owner control plane on loopback and serve
/// until killed. Durable composition (wave 2): workspace home
/// init/open (orphan-ledger homes refuse to start), ledger-backed
/// `LedgerStore`, Responses subtree under `--api-product`, and a local
/// browser worker loop in browser mode. SIGINT/SIGTERM drain held
/// streams and stop the worker gracefully.
pub async fn run_serve(args: ServeArgs) -> Result<(), InvokeError> {
    let plan = serve_plan(&args).map_err(InvokeError::invalid)?;
    let core_config = plan.config.clone();
    let mode_str = match core_config.mode {
        duetforge_core::Mode::Browser => "browser",
        duetforge_core::Mode::Api => "api",
    };
    if core_config.mode == duetforge_core::Mode::Browser && plan.workspace.is_some() {
        return Err(InvokeError::invalid(
            "--workspace is not supported in browser mode (workspace grants are connector-only).",
        ));
    }
    // Workspace home (duetforge-workspace): fresh/empty homes are
    // initialized (0700 dir + 0600 owner key); existing homes are opened
    // validate-only; an orphan ledger (ledger without key) refuses.
    let home = core_config.home.clone();
    let ws = match duetforge_workspace::classify_home(&home) {
        duetforge_workspace::HomeState::Existing
        | duetforge_workspace::HomeState::OrphanKeyOnly => duetforge_workspace::open_home(&home),
        _ => duetforge_workspace::initialize_home(&home),
    }
    .map_err(|e| server_fault(format!("workspace home {}: {e}", home.display())))?;
    let owner_key = core_config
        .owner_key
        .clone()
        .filter(|k| !k.is_empty())
        .or_else(|| ws.owner_key.clone())
        .or_else(|| resolve_serve_owner_key(&core_config));
    if owner_key.is_none() {
        eprintln!(
            "duetforge serve: warning: no owner key resolved (DUETFORGE_OWNER_KEY or              {}); serving loopback without bearer auth",
            core_config.home.display()
        );
    }
    let ledger = duetforge_ledger::Ledger::open(&ws.ledger_path)
        .map_err(|e| server_fault(format!("ledger open failed: {e}")))?;
    if plan.require_idle {
        let unfinished = ledger
            .list_jobs(None, None, 0)
            .map_err(|e| server_fault(e.to_string()))?
            .iter()
            .filter(|j| j.state.is_open())
            .count();
        if unfinished > 0 {
            return Err(server_fault(format!(
                "ledger_not_idle: {unfinished} unfinished job(s) (--require-idle)"
            )));
        }
    }
    let store = std::sync::Arc::new(crate::integration::LedgerStore::new(
        ledger,
        mode_str,
        vec!["default".to_string()],
        plan.account_cap,
        plan.duet_cap.or(core_config.duet_cap),
    ));
    let mut allowed_hosts: Vec<String> = Vec::new();
    if let Some(host) = &plan.public_host {
        allowed_hosts.push(host.clone());
        allowed_hosts.push(format!("127.0.0.1:{}", core_config.port));
        allowed_hosts.push(format!("localhost:{}", core_config.port));
    }
    let server_config = duetforge_server::ServerConfig {
        owner_key: owner_key.clone(),
        chat_wait_secs: plan.chat_wait,
        keyless_chat: plan.keyless_chat,
        allowed_hosts,
        transport: mode_str.to_string(),
        account_cap: plan.account_cap,
        ..Default::default()
    };
    let backend: std::sync::Arc<dyn duetforge_server::JobBackend> = store.clone();
    let state = duetforge_server::AppState::new(backend, server_config)
        .map_err(|e| server_fault(e.to_string()))?;
    let mut router = duetforge_server::router(state.clone());
    if plan.api_product {
        let opts = duetforge_responses::Options {
            keyless: plan.keyless_chat,
            chat_wait_secs: plan.chat_wait,
            canonical_model: "duetforge".to_string(),
            model_alias: Some("duetomation".to_string()),
            ..Default::default()
        };
        let resp = duetforge_responses::responses_router(store.clone(), opts).layer(
            axum::middleware::from_fn_with_state(
                owner_key.clone(),
                crate::integration::responses_guard,
            ),
        );
        router = router.merge(resp);
    }
    // Local browser worker (browser mode runs one worker per account
    // locally; connector/api mode jobs wait for a remote worker).
    let mut worker: Option<
        std::sync::Arc<
            duetforge_worker::Worker<
                crate::integration::LedgerStore,
                crate::integration::BrowserRunner<duetforge_browser::cdp_driver::CdpDriver>,
            >,
        >,
    > = None;
    let mut worker_handle: Option<tokio::task::JoinHandle<()>> = None;
    if core_config.mode == duetforge_core::Mode::Browser {
        let mut dcfg = crate::integration::browser_driver_config(
            &core_config,
            plan.browser_chromium.clone(),
            plan.browser_url.clone(),
            plan.browser_headless,
        );
        crate::setup::apply(&core_config, &mut dcfg, false)?;
        let driver = std::sync::Arc::new(duetforge_browser::cdp_driver::CdpDriver::new(dcfg));
        let runner = std::sync::Arc::new(crate::integration::BrowserRunner { driver });
        match duetforge_worker::Worker::new(
            store.clone(),
            runner,
            duetforge_worker::WorkerConfig::new("default"),
        ) {
            Ok(w) => {
                let w = std::sync::Arc::new(w);
                let run_worker = w.clone();
                worker_handle = Some(tokio::spawn(async move {
                    run_worker.run().await;
                }));
                worker = Some(w);
                eprintln!("duetforge serve: local browser worker attached (account=default)");
            }
            Err(e) => {
                eprintln!("duetforge serve: warning: local worker not started: {e}");
            }
        }
    }
    let addr: std::net::SocketAddr = ([127, 0, 0, 1], core_config.port).into();
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| server_fault(format!("bind {addr} failed: {e}")))?;
    eprintln!(
        "duetforge serve: listening on http://{addr}/v1 (mode={mode_str}, ledger-backed at {}, responses={}, connector worker listener :{} pending composition)",
        ws.ledger_path.display(),
        if plan.api_product { "mounted" } else { "off" },
        plan.worker_port
    );
    use std::future::IntoFuture as _;
    let serve_fut = axum::serve(listener, router).into_future();
    tokio::pin!(serve_fut);
    tokio::select! {
        res = &mut serve_fut => {
            res.map_err(|e| server_fault(format!("serve failed: {e}")))?;
        }
        _ = shutdown_signal() => {
            eprintln!("duetforge serve: shutdown signal received; draining");
            state.begin_shutdown();
            let _ = state.drain(std::time::Duration::from_secs(5)).await;
            if let Some(w) = &worker {
                w.shutdown();
            }
            if let Some(h) = worker_handle {
                if tokio::time::timeout(std::time::Duration::from_secs(10), h).await.is_err() {
                    eprintln!("duetforge serve: worker did not stop in time; aborting");
                }
            }
        }
    }
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                match term.as_mut() {
                    Some(s) => { s.recv().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// `duetforge connect`: initialize/open the home (orphan guard), install
/// the connector trio (spec / https-proxy / OMP entry) via
/// `duetforge_connect::connect`, print the result, then — unless
/// `--prepare` — serve in api-product mode on the given ports.
/// `connect` parity, minus `--check` (its capabilities shape is the
/// The server's; the forge capabilities document is forge-native).
pub async fn run_connect(args: ConnectArgs) -> Result<(), InvokeError> {
    let connect_fault = |msg: String| InvokeError::Client(ClientError::new("connect", &msg));
    let mut config = duetforge_core::Config::load();
    if let Some(p) = args.port {
        config.port = p;
    }
    let worker_port = args.worker_port.unwrap_or(8088);
    if config.port == 0 || worker_port == 0 || config.port == worker_port {
        return Err(InvokeError::invalid(
            "Check the port: owner and worker ports must differ and be non-zero.",
        ));
    }
    if let Some(host) = &args.host {
        if !valid_public_host(&host.to_lowercase()) {
            return Err(InvokeError::invalid(
                "Pass the exact DNS name, without a scheme or port.",
            ));
        }
    }
    let home = config.home.clone();
    let ws = match duetforge_workspace::classify_home(&home) {
        duetforge_workspace::HomeState::Existing
        | duetforge_workspace::HomeState::OrphanKeyOnly => duetforge_workspace::open_home(&home),
        _ => duetforge_workspace::initialize_home(&home),
    }
    .map_err(|e| connect_fault(format!("workspace home {}: {e}", home.display())))?;
    let mut params = duetforge_connect::ConnectParams::from_core_config(&config);
    params.host = args.host.as_ref().map(|h| h.to_lowercase());
    params.worker_port = worker_port;
    params.profiled = args.omp_profile;
    let conn = duetforge_connect::connect(&params)
        .map_err(|e| connect_fault(format!("connector prepare failed: {e}")))?;
    println!(
        "{}",
        encode(&json!({
            "prepared": true,
            "spec_path": conn.spec_path.display().to_string(),
            "proxy_path": conn.proxy_path.display().to_string(),
            "omp_path": conn.omp_path.display().to_string(),
            "remote_mcp_url": conn.remote_mcp_url,
            "api_port": conn.api_port,
            "worker_port": conn.worker_port,
            "owner_key_file": ws.owner_key_path.display().to_string(),
        }))
    );
    if args.prepare {
        return Ok(());
    }
    eprintln!(
        "duetforge connect: connector prepared; starting server (api-product).          Note: the remote-worker connector listener on :{} is pending composition;          local browser-mode execution still applies when DUETFORGE_MODE=browser",
        worker_port
    );
    let serve_args = ServeArgs {
        api_product: true,
        browser_chromium: None,
        browser_url: None,
        browser_headless: false,
        require_idle: false,
        port: Some(config.port),
        worker_port,
        workspace: None,
        allow_write: false,
        allow_exec: false,
        exec_sockets: false,
        exec_read: Vec::new(),
        exec_network: false,
        exec_deny: Vec::new(),
        omp_profile: args.omp_profile,
        public_host: args.host.clone(),
        chat_wait: 30,
        keyless_chat: false,
        account_cap: None,
        duet_cap: None,
    };
    run_serve(serve_args).await
}

fn resolve_serve_owner_key(config: &duetforge_core::Config) -> Option<String> {
    if let Some(k) = &config.owner_key {
        if !k.is_empty() {
            return Some(k.clone());
        }
    }
    crate::client::owner_config_from(None, Some(&config.home.to_string_lossy()), None)
        .ok()
        .map(|c| c.token)
}

/// `duetforge mcp` (forge tool set, rmcp stdio) via
/// `duetforge_mcp::serve_stdio`. `--compat` serves the-client owner
/// tools instead. The `forge_*` tools run over the durable ledger shared
/// with `serve` (same home) plus a chat engine whose backend executes
/// through the mode's transport (browser `ask` / api send+poll).
pub async fn run_mcp_server(args: McpArgs) -> Result<(), InvokeError> {
    if args.compat {
        // Same session as `duetforge-cli mcp`; blocking stdio loop, run here
        // so `--compat` never becomes a dead flag.
        crate::mcp_compat::serve_stdio_real(&mut std::io::stdin(), &mut std::io::stdout());
        return Ok(());
    }
    let config = duetforge_core::Config::load();
    let store = duetforge_api::SessionStore::from_core_config(&config);
    let cookie_export = std::env::var("DUET_COOKIE_EXPORT")
        .ok()
        .filter(|s| !s.is_empty());
    let options = duetforge_mcp::ServeOptions { cookie_export };
    let fault = |e: String| InvokeError::Client(ClientError::new("mcp", &e));
    let ledger = duetforge_ledger::Ledger::open(config.ledger_path())
        .map_err(|e| fault(format!("ledger open failed: {e}")))?;
    let mode_str = match config.mode {
        duetforge_core::Mode::Browser => "browser",
        duetforge_core::Mode::Api => "api",
    };
    let ledger_store = crate::integration::LedgerStore::new(
        ledger,
        mode_str,
        vec!["default".to_string()],
        None,
        config.duet_cap,
    );
    let result = match config.mode {
        duetforge_core::Mode::Api => {
            let client = std::sync::Arc::new(
                duetforge_api::ApiClient::<duetforge_api::ReqwestExecutor>::from_core_config(
                    &config,
                )
                .map_err(|e| fault(e.to_string()))?,
            );
            let chat_engine = std::sync::Arc::new(duetforge_chat::ChatEngine::with_keyless(
                std::sync::Arc::new(crate::integration::ApiChatBackend {
                    client: client.clone(),
                }),
                true,
            ));
            let forge = crate::integration::LedgerForgeBackend {
                store: ledger_store,
                chat_engine: Some(chat_engine),
            };
            duetforge_mcp::serve_stdio(
                ApiTransportAdapter {
                    inner: client,
                    store,
                    mode: duetforge_core::Mode::Api,
                },
                Some(forge),
                options,
            )
            .await
        }
        duetforge_core::Mode::Browser => {
            let mut dcfg =
                crate::integration::browser_driver_config(&config, None, None, args.headless);
            crate::setup::apply(&config, &mut dcfg, false)?;
            let driver = std::sync::Arc::new(duetforge_browser::cdp_driver::CdpDriver::new(dcfg));
            let chat_engine = std::sync::Arc::new(duetforge_chat::ChatEngine::with_keyless(
                std::sync::Arc::new(crate::integration::BrowserChatBackend {
                    driver: driver.clone(),
                }),
                true,
            ));
            let forge = crate::integration::LedgerForgeBackend {
                store: ledger_store,
                chat_engine: Some(chat_engine),
            };
            let result = duetforge_mcp::serve_stdio(
                crate::integration::BrowserMcpTransport {
                    driver: driver.clone(),
                    store,
                },
                Some(forge),
                options,
            )
            .await;
            let _ = duetforge_browser::driver::BrowserDriver::close(driver.as_ref()).await;
            result
        }
    };
    result.map_err(|e| fault(e.to_string()))
}

/// `duetforge login`: succeeds when a sessionKey cookie is already
/// stored (`import-cookies` or a prior browser login). In browser mode
/// with no stored session, runs the interactive CDP login (the driver
/// polls until authenticated; credentials never enter this process).
/// Api mode has no interactive login: import cookies instead.
pub async fn run_login(args: LoginArgs) -> Result<(), InvokeError> {
    if let Some(account) = &args.account {
        if !valid_account(account) {
            return Err(InvokeError::invalid("Invalid account."));
        }
    }
    let config = duetforge_core::Config::load();
    let store = duetforge_api::SessionStore::from_core_config(&config);
    if config.mode == duetforge_core::Mode::Api && store.session_key().is_some() {
        println!(
            "{}",
            encode(&json!({
                "authenticated": true,
                "file": store.file_path().display().to_string(),
                "account": args.account,
                "mode": match config.mode {
                    duetforge_core::Mode::Api => "api",
                    duetforge_core::Mode::Browser => "browser",
                },
            }))
        );
        return Ok(());
    }
    if config.mode == duetforge_core::Mode::Browser {
        use duetforge_browser::driver::BrowserDriver as _;
        let mut dcfg = crate::integration::browser_driver_config(
            &config,
            None,
            args.url.clone(),
            args.headless,
        );
        crate::setup::apply(&config, &mut dcfg, true)?;
        let driver = duetforge_browser::cdp_driver::CdpDriver::new(dcfg);
        let login = driver.login(std::time::Duration::from_secs(120)).await;
        let _ = driver.close().await;
        return match login {
            Ok(res) if res.ok && res.saved => {
                println!(
                    "{}",
                    encode(&json!({
                        "authenticated": true,
                        "file": store.file_path().display().to_string(),
                        "account": args.account,
                        "mode": "browser",
                        "saved": res.saved,
                    }))
                );
                Ok(())
            }
            Ok(_) => Err(InvokeError::Client(ClientError::new(
                "login_required",
                "browser login did not complete within 120s; sign in to the provider page and retry",
            ))),
            Err(e) => {
                let msg = format!("browser login failed: {e}");
                Err(InvokeError::Client(ClientError::new("login_required", &msg)))
            }
        };
    }
    Err(InvokeError::Client(ClientError::new(
        "login_required",
        "no Duet session found. Import cookies (`duetforge import-cookies <chrome-export.json>`) for api mode, or run with DUETFORGE_MODE=browser for interactive login",
    )))
}

/// `duetforge import-cookies`: Chrome export -> claude.ai cookies only ->
/// storage state (0600) via `duetforge_api::import_chrome_cookie_export`.
/// Cookie values are never echoed.
pub fn run_import_cookies(args: &ImportCookiesArgs) -> Result<Value, InvokeError> {
    if let Some(account) = &args.account {
        if !valid_account(account) {
            return Err(InvokeError::invalid("Invalid account."));
        }
    }
    let config = duetforge_core::Config::load();
    let store = match &args.account {
        Some(a) => duetforge_api::SessionStore::new(config.home.join(format!("session-{a}.json"))),
        None => duetforge_api::SessionStore::from_core_config(&config),
    };
    let outcome =
        duetforge_api::import_chrome_cookie_export(std::path::Path::new(&args.file), &store);
    if !outcome.ok {
        return Err(InvokeError::invalid(
            outcome
                .error
                .unwrap_or_else(|| "cookie import failed".to_string()),
        ));
    }
    Ok(json!({
        "file": outcome.file,
        "cookie_count": outcome.cookie_count,
        "authenticated": outcome.authenticated,
        "account": args.account,
    }))
}

// ------------------------------------------------- duetforge-mcp adapter

use duetforge_mcp::transport::ToolOutcome;

/// Convert one `duetforge_api` result into an mcp `ToolOutcome`.
fn conv_outcome(
    r: Result<duetforge_api::ApiResult<Value>, duetforge_api::ApiError>,
) -> Result<ToolOutcome, duetforge_core::ForgeError> {
    match r {
        Ok(res) => Ok(ToolOutcome::wrap_api(
            duetforge_mcp::transport::ApiResult {
                ok: res.ok,
                status: Some(i64::from(res.status)),
                url: if res.url.is_empty() {
                    None
                } else {
                    Some(res.url)
                },
                error: res.error,
                data: res.data,
            },
            None,
        )),
        Err(e) => Err(e.into_forge()),
    }
}

const BROWSER_ONLY: &str = "requires browser mode (real browser driver is wired in browser mode; this adapter is the api-mode transport)";

/// Adapts a `duetforge_api` transport to `duetforge_mcp`'s `DuetTransport`.
/// Overlapping calls delegate; api-mode gaps (interactive login, screenshot,
/// page dump, calibration) return honest in-band `ok:false` outcomes per the
/// mcp trait's mode-gating contract. Integrator note: this adapter is the
/// composition point — the backend home should be duetforge-mcp or
/// duetforge-api (see CROSS-CRATE NEEDS).
struct ApiTransportAdapter<T> {
    inner: T,
    store: duetforge_api::SessionStore,
    mode: duetforge_core::Mode,
}

use duetforge_api::DuetTransport as _;

// Concrete-type impls via macro: the api trait uses plain `async fn`, whose
// futures are only provably `Send` for concrete transports (the mcp trait
// requires RPIT + Send). A generic adapter does not compile; see NEEDS.
macro_rules! impl_api_adapter {
    ($t:ty) => {
        impl duetforge_mcp::transport::DuetTransport for ApiTransportAdapter<$t> {
    fn mode(&self) -> duetforge_core::Mode {
        self.mode
    }

    fn task_poll_ms(&self) -> u64 {
        self.inner.task_poll_ms()
    }

    fn status<'a>(
        &'a self,
    ) -> impl std::future::Future<Output = Result<ToolOutcome, duetforge_core::ForgeError>> + Send + 'a
    {
        async move { conv_outcome(self.inner.status().await) }
    }

    fn login<'a>(
        &'a self,
        _wait_ms: Option<u64>,
    ) -> impl std::future::Future<Output = Result<ToolOutcome, duetforge_core::ForgeError>> + Send + 'a
    {
        async move {
            Ok(ToolOutcome::err(
                "interactive login requires the browser transport; for api mode run \
                 `duetforge import-cookies` with a Chrome cookie export",
            ))
        }
    }

    fn import_cookies<'a>(
        &'a self,
        path: &'a str,
    ) -> impl std::future::Future<Output = Result<ToolOutcome, duetforge_core::ForgeError>> + Send + 'a
    {
        async move {
            let outcome =
                duetforge_api::import_chrome_cookie_export(std::path::Path::new(path), &self.store);
            let data = serde_json::to_value(&outcome).unwrap_or(Value::Null);
            Ok(ToolOutcome {
                ok: outcome.ok,
                error: outcome.error,
                status: None,
                url: None,
                data: Some(data),
                inline_base64: None,
            })
        }
    }

    fn logout<'a>(
        &'a self,
    ) -> impl std::future::Future<Output = Result<ToolOutcome, duetforge_core::ForgeError>> + Send + 'a
    {
        async move {
            self.store.clear();
            Ok(ToolOutcome::ok(json!({"logged_out": true})))
        }
    }

    fn list_channels<'a>(
        &'a self,
    ) -> impl std::future::Future<Output = Result<ToolOutcome, duetforge_core::ForgeError>> + Send + 'a
    {
        async move { conv_outcome(self.inner.list_channels().await) }
    }

    fn create_channel<'a>(
        &'a self,
        name: &'a str,
        objective: Option<&'a str>,
    ) -> impl std::future::Future<Output = Result<ToolOutcome, duetforge_core::ForgeError>> + Send + 'a
    {
        async move { conv_outcome(self.inner.create_channel(name, objective).await) }
    }

    fn send_message<'a>(
        &'a self,
        message: &'a str,
        channel_id: Option<&'a str>,
    ) -> impl std::future::Future<Output = Result<ToolOutcome, duetforge_core::ForgeError>> + Send + 'a
    {
        async move { conv_outcome(self.inner.send_message(channel_id, message).await) }
    }

    fn read_thread<'a>(
        &'a self,
        channel_id: Option<&'a str>,
        limit: u64,
    ) -> impl std::future::Future<Output = Result<ToolOutcome, duetforge_core::ForgeError>> + Send + 'a
    {
        async move {
            let limit = u32::try_from(limit).unwrap_or(u32::MAX);
            conv_outcome(self.inner.read_thread(channel_id, limit).await)
        }
    }

    fn search_history<'a>(
        &'a self,
        query: &'a str,
        limit: u64,
    ) -> impl std::future::Future<Output = Result<ToolOutcome, duetforge_core::ForgeError>> + Send + 'a
    {
        async move {
            let limit = u32::try_from(limit).unwrap_or(u32::MAX);
            conv_outcome(self.inner.search_history(query, limit).await)
        }
    }

    fn list_tasks<'a>(
        &'a self,
        status: Option<&'a str>,
    ) -> impl std::future::Future<Output = Result<ToolOutcome, duetforge_core::ForgeError>> + Send + 'a
    {
        async move { conv_outcome(self.inner.list_tasks(status).await) }
    }

    fn get_task<'a>(
        &'a self,
        id: &'a str,
    ) -> impl std::future::Future<Output = Result<ToolOutcome, duetforge_core::ForgeError>> + Send + 'a
    {
        async move { conv_outcome(self.inner.get_task(id).await) }
    }

    fn list_approvals<'a>(
        &'a self,
    ) -> impl std::future::Future<Output = Result<ToolOutcome, duetforge_core::ForgeError>> + Send + 'a
    {
        async move { conv_outcome(self.inner.list_approvals().await) }
    }

    fn respond_to_approval<'a>(
        &'a self,
        id: &'a str,
        approve: bool,
        note: Option<&'a str>,
    ) -> impl std::future::Future<Output = Result<ToolOutcome, duetforge_core::ForgeError>> + Send + 'a
    {
        async move { conv_outcome(self.inner.respond_to_approval(id, approve, note).await) }
    }

    fn get_brief<'a>(
        &'a self,
        date: Option<&'a str>,
    ) -> impl std::future::Future<Output = Result<ToolOutcome, duetforge_core::ForgeError>> + Send + 'a
    {
        async move { conv_outcome(self.inner.get_brief(date).await) }
    }

    fn list_connectors<'a>(
        &'a self,
    ) -> impl std::future::Future<Output = Result<ToolOutcome, duetforge_core::ForgeError>> + Send + 'a
    {
        async move { conv_outcome(self.inner.list_connectors().await) }
    }

    fn set_preferences<'a>(
        &'a self,
        prefs: &'a serde_json::Map<String, Value>,
    ) -> impl std::future::Future<Output = Result<ToolOutcome, duetforge_core::ForgeError>> + Send + 'a
    {
        async move {
            let value = Value::Object(prefs.clone());
            conv_outcome(self.inner.set_preferences(&value).await)
        }
    }

    fn screenshot<'a>(
        &'a self,
        _path: Option<&'a str>,
        _inline: bool,
    ) -> impl std::future::Future<Output = Result<ToolOutcome, duetforge_core::ForgeError>> + Send + 'a
    {
        async move { Ok(ToolOutcome::err(format!("screenshot {BROWSER_ONLY}"))) }
    }

    fn dump_page<'a>(
        &'a self,
        _url: Option<&'a str>,
    ) -> impl std::future::Future<Output = Result<ToolOutcome, duetforge_core::ForgeError>> + Send + 'a
    {
        async move { Ok(ToolOutcome::err(format!("dump_page {BROWSER_ONLY}"))) }
    }

    fn calibrate<'a>(
        &'a self,
    ) -> impl std::future::Future<Output = Result<ToolOutcome, duetforge_core::ForgeError>> + Send + 'a
    {
        async move { Ok(ToolOutcome::err(format!("calibrate {BROWSER_ONLY}"))) }
    }
        }
    };
}

impl_api_adapter!(duetforge_api::ApiClient<duetforge_api::ReqwestExecutor>);
impl_api_adapter!(std::sync::Arc<duetforge_api::ApiClient<duetforge_api::ReqwestExecutor>>);
impl_api_adapter!(duetforge_api::transport::BrowserTransport);

// ------------------------------------------------------------------- chat

/// Best-effort read of the server's `--chat-wait` from `/v1/capabilities`
/// (`chat_wait_seconds`). Any failure yields `None` (caller falls back to
/// the user-supplied wait). The probe itself is capped at 5 s.
fn server_chat_wait_secs(transport: &OwnerTransport) -> Option<u64> {
    let req = HttpRequest {
        method: "GET".into(),
        path: "/v1/capabilities".into(),
        body: None,
        idempotency_key: None,
        timeout_secs: 5,
    };
    let resp = transport.execute_streaming(&req, None).ok()?;
    let value = decode_chat_body(&resp.body, &transport.token).ok()?;
    value.get("chat_wait_seconds")?.as_u64()
}

/// Build the `/v1/chat/completions` request body for one user turn.
pub fn chat_request_body(model: &str, prompt: &str, stream: bool) -> Value {
    json!({
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "stream": stream,
    })
}

/// `duetforge chat`: POST one chat completion to the running server.
/// Non-streaming answers print as compact JSON; `--stream` relays SSE
/// bytes verbatim. A 504 `still_running` surfaces the server's error code
/// (and `Location` when present) so the operator can poll/repeat safely.
pub fn run_chat(args: &ChatArgs) -> Result<(), InvokeError> {
    let chat_wait = args
        .chat_wait
        .unwrap_or(duetforge_core::limits::DEFAULT_CHAT_WAIT_SECS);
    if chat_wait > 600 {
        return Err(InvokeError::invalid(
            "chat-wait must be between 0 and 600 seconds.",
        ));
    }
    let prompt = resolve_chat_prompt(args.prompt.as_deref())?;
    let cfg = crate::client::owner_config().map_err(InvokeError::Client)?;
    let transport = OwnerTransport::from_config(&cfg);
    // The server 504s at *its* --chat-wait, not ours. Size the socket timeout
    // to outlast the server's wait (learned best-effort from capabilities)
    // so a legitimately pending answer surfaces as still_running instead of
    // a misleading local transport timeout.
    let server_wait = server_chat_wait_secs(&transport);
    let effective_wait = server_wait.map(|s| s.max(chat_wait)).unwrap_or(chat_wait);
    let req = HttpRequest {
        method: "POST".into(),
        path: "/v1/chat/completions".into(),
        body: Some(
            encode(&chat_request_body(
                args.model.as_str(),
                &prompt,
                args.stream,
            ))
            .into_bytes(),
        ),
        idempotency_key: args.key.clone(),
        timeout_secs: effective_wait + 5,
    };

    if args.stream {
        let stdout = std::io::stdout();
        let mut lock = stdout.lock();
        let resp = transport
            .execute_streaming(
                &req,
                Some(&mut |bytes: &[u8]| {
                    let _ = lock.write_all(bytes);
                    let _ = lock.flush();
                }),
            )
            .map_err(InvokeError::Client)?;
        if resp.status == 200 || resp.status == 201 {
            return Ok(());
        }
        // Streaming consumed nothing on error statuses in practice (servers
        // answer JSON errors before any SSE frame); surface the JSON error.
        return Err(chat_error(
            resp.status,
            &resp.body,
            &cfg.token,
            resp.header("Location"),
        ));
    }

    let resp = transport
        .execute_streaming(&req, None)
        .map_err(InvokeError::Client)?;
    if resp.status == 200 || resp.status == 201 {
        // Chat completions have their own shape (not a job receipt), so the
        // strict-JSON + token-leak gates apply but not the job-shape gate.
        let value = decode_chat_body(&resp.body, &cfg.token)?;
        println!("{}", encode(&value));
        return Ok(());
    }
    Err(chat_error(
        resp.status,
        &resp.body,
        &cfg.token,
        resp.header("Location"),
    ))
}

fn resolve_chat_prompt(prompt_arg: Option<&str>) -> Result<String, InvokeError> {
    match prompt_arg {
        Some(p) if p != "-" => {
            if p.trim().is_empty() || p.contains('\0') {
                return Err(InvokeError::invalid("Invalid prompt."));
            }
            Ok(p.to_string())
        }
        _ => {
            // Chat transcripts can exceed the 32 KiB job-input cap before
            // framing, but the framed prompt must fit it server-side; read
            // generously (1 MiB, chat's per-message cap) and let the
            // server judge the framed size.
            let mut buf: Vec<u8> = Vec::new();
            let mut handle = std::io::stdin().lock();
            let mut chunk = [0u8; 8192];
            loop {
                match handle.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        if buf.len() > 1024 * 1024 {
                            return Err(InvokeError::invalid("Invalid prompt."));
                        }
                    }
                    Err(_) => return Err(InvokeError::invalid("Invalid prompt.")),
                }
            }
            let text =
                String::from_utf8(buf).map_err(|_| InvokeError::invalid("Invalid prompt."))?;
            if text.trim().is_empty() || text.contains('\0') {
                return Err(InvokeError::invalid("Invalid prompt."));
            }
            Ok(text)
        }
    }
}

fn decode_chat_body(raw: &[u8], token: &str) -> Result<Value, InvokeError> {
    if raw.len() > MAX_WIRE {
        return Err(ClientError::bad_response().into());
    }
    crate::validate::strict_json_check(raw)
        .map_err(|_| InvokeError::Client(ClientError::bad_response()))?;
    let value: Value = serde_json::from_slice(raw)
        .map_err(|_| InvokeError::Client(ClientError::bad_response()))?;
    if !value.is_object() || encode(&value).contains(token) {
        return Err(InvokeError::Client(ClientError::bad_response()));
    }
    Ok(value)
}

fn chat_error(status: u16, raw: &[u8], token: &str, location: Option<&str>) -> InvokeError {
    // Reuse the shared response gate for error extraction where possible.
    // Chat-shaped success bodies never reach here.
    match validate_response(status, raw, "/v1/chat/completions", token) {
        Err(e) => {
            if e.code == "still_running" {
                let mut msg = e.message.clone();
                if let Some(loc) = location {
                    msg.push_str(&format!(" Location: {loc}"));
                }
                InvokeError::Client(ClientError::new("still_running", &msg))
            } else {
                InvokeError::Client(e)
            }
        }
        Ok(_) => InvokeError::Client(ClientError::bad_response()),
    }
}

/// Re-exported for the compat binary's `-` prompt path.
pub fn read_submit_prompt(prompt: &str) -> Result<String, InvokeError> {
    if prompt == "-" {
        read_prompt_limited(&mut std::io::stdin().lock())
    } else {
        Ok(prompt.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::ServeArgs;
    use clap::Parser;

    fn serve_args(argv: &[&str]) -> ServeArgs {
        let cli = crate::args::ForgeCli::try_parse_from(argv).unwrap();
        match cli.command {
            crate::args::ForgeCommand::Serve(a) => a,
            _ => panic!("not serve"),
        }
    }

    #[test]
    fn serve_validation_mirrors_server_py() {
        let home = std::env::temp_dir();

        let ok = serve_args(&["duetforge", "serve", "--port", "9000"]);
        assert!(validate_serve(&ok, &home).is_ok());

        let same_port = serve_args(&["duetforge", "serve", "--port", "8088"]);
        assert_eq!(
            validate_serve(&same_port, &home).unwrap_err(),
            "Check the port, wait or dispatch cap."
        );

        let long_wait = serve_args(&["duetforge", "serve", "--chat-wait", "601"]);
        assert!(validate_serve(&long_wait, &home).is_err());

        let zero_cap = serve_args(&["duetforge", "serve", "--duet-cap", "0"]);
        assert!(validate_serve(&zero_cap, &home).is_err());

        let write_no_ws = serve_args(&["duetforge", "serve", "--allow-write"]);
        assert_eq!(
            validate_serve(&write_no_ws, &home).unwrap_err(),
            "--allow-write requires --workspace."
        );

        let exec_no_write = serve_args(&["duetforge", "serve", "--allow-exec"]);
        assert!(validate_serve(&exec_no_write, &home).is_err());

        let sockets_no_exec = serve_args(&["duetforge", "serve", "--exec-sockets"]);
        assert!(validate_serve(&sockets_no_exec, &home).is_err());

        let browser_url_no_chromium =
            serve_args(&["duetforge", "serve", "--browser-url", "https://example.com"]);
        assert_eq!(
            validate_serve(&browser_url_no_chromium, &home).unwrap_err(),
            "Browser options require --browser-chromium."
        );

        let browser_no_api_product = serve_args(&[
            "duetforge",
            "serve",
            "--browser-chromium",
            "/usr/bin/chromium",
        ]);
        assert!(validate_serve(&browser_no_api_product, &home).is_err());

        let bad_host = serve_args(&["duetforge", "serve", "--public-host", "https://x.example"]);
        assert_eq!(
            validate_serve(&bad_host, &home).unwrap_err(),
            "Pass the exact DNS name, without a scheme or port."
        );

        let rel_ws = serve_args(&["duetforge", "serve", "--workspace", "relative/path"]);
        assert!(validate_serve(&rel_ws, &home).is_err());
    }

    #[test]
    fn serve_plan_resolves_defaults_and_lowercases_host() {
        let args = serve_args(&[
            "duetforge",
            "serve",
            "--port",
            "9000",
            "--public-host",
            "Connector.Example.COM",
            "--chat-wait",
            "45",
            "--keyless-chat",
        ]);
        let plan = serve_plan(&args).unwrap();
        assert_eq!(plan.config.port, 9000);
        assert_eq!(plan.worker_port, 8088);
        assert_eq!(plan.chat_wait, 45);
        assert!(plan.keyless_chat);
        assert_eq!(plan.public_host.as_deref(), Some("connector.example.com"));
    }

    #[test]
    fn chat_body_shape() {
        let body = chat_request_body("duetforge", "hello", true);
        assert_eq!(body["model"], "duetforge");
        assert_eq!(body["stream"], true);
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(body["messages"][0]["content"], "hello");
    }
}
