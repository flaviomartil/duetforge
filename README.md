![DuetForge](docs/assets/duetforge.webp)

# DuetForge
[![Indexed on TensorBlock MCP Index](https://mcp-index.tensorblock.co/v1/servers/github-flaviomartil-duetforge-6ee2ee70/badge.svg)](https://www.tensorblock.co/mcp/servers/github-flaviomartil-duetforge-6ee2ee70)


Run Claude Duets from your terminal, an MCP client or a local HTTP service. One Rust binary manages your browser session, queues jobs and keeps a local SQLite record so you can retry a request without submitting it twice.

[Quick start](#quick-start) · [Offline demo](#offline-demo) · [MCP setup](#mcp-mcp) · [HTTP endpoints](#http-endpoints) · [Contributing](#contributing)

## Quick start

Install [stable Rust](https://rustup.rs/) and Chrome, Chromium or Opera. For live use you need an account with access to Claude Duets. This is an independent project. Browser automation depends on the Claude web interface and can break when it changes.

```sh
git clone https://github.com/flaviomartil/duetforge.git
cd duetforge
cargo install --locked --path crates/duetforge-cli --bin duetforge
duetforge setup
duetforge login
```

Complete sign-in in the dedicated browser window. If your shell cannot find `duetforge`, add `$HOME/.cargo/bin` to PATH.

| What you want to do | Next step |
| --- | --- |
| Connect an MCP client | Use [this stdio configuration](#mcp-mcp) |
| Start the local API | Run `duetforge serve` on loopback port 8787 |
| Use the Responses API | Run `duetforge serve --api-product` |
| Explore commands | Run `duetforge --help` |

Keep the browser profile, owner key and session files private. See [security guidance](SECURITY.md) before sharing logs or connecting a browser.

## Offline demo

Try the optional [overnight runner](integrations/overnight/README.md) without an account, API keys or a Rust build. From the repo root on Linux or macOS with Python 3.10+, run

```sh
python3 integrations/overnight/runner.py --config examples/overnight/config.json --output overnight-demo --dry-run
cat overnight-demo/REPORT.md
```

Look for `demo (improve) — completed`. The [sample adapter](examples/overnight/) reads a local JSON request and returns a report without calling Claude. Use a new output directory for each run.

## Contributing

Start with the [contributor guide](CONTRIBUTING.md) or browse [good first issues](https://github.com/flaviomartil/duetforge/labels/good%20first%20issue). You can run the test suite without a Claude account. Ask questions in [the question form](https://github.com/flaviomartil/duetforge/issues/new?template=question.yml) and include a minimal, sanitized example.

## Contributors

Thanks to [everyone who has contributed](https://github.com/flaviomartil/duetforge/graphs/contributors). Documentation fixes, reproducible bug reports and tests are welcome.

## Architecture

```
                         ┌──────────────────────────────┐
   OpenAI clients /      │ duetforge-server (axum)      │
   local owner ─────────▶│  /jobs · /chat (SSE) ·       │
                         │  /v1/accounts · /v1/quota    │
                         │ duetforge-responses          │
                         │  /v1/responses* (api-product)│
                         └──────────────┬───────────────┘
                                        │ JobBackend / JobSink
                         ┌──────────────▼───────────────┐
                         │ duetforge-ledger (SQLite)    │
                         │  idempotency · 10min replay  │
                         │  60s failure · 2d GC         │
                         └──────────────┬───────────────┘
                                        │ WorkerLedger
                         ┌──────────────▼───────────────┐
                         │ duetforge-worker             │
                         │  120s reserve · 1 job/account│
                         │  5h cap · suspend on error   │
                         └──────┬───────────────┬───────┘
                                │               │
                  ┌─────────────▼─────┐  ┌──────▼──────────────┐
                  │ duetforge-api     │  │ duetforge-browser   │
                  │ internal HTTP     │  │ CDP (chromiumoxide) │
                  │ session/cookies   │  │ serial queue · login│
                  └───────────────────┘  └─────────────────────┘

   duetforge-mcp (stdio) ──▶ Duet tools (20) + forge_* (4) over
                             the same transports and ledger
   duetforge-connect ──────▶ connector spec + HTTPS proxy + OMP
   duetforge-workspace ────▶ DUETFORGE_HOME layout, orphan guard
```

A single durable `LedgerStore` (SQLite in `$DUETFORGE_HOME/ledger.sqlite`) backs the server's `JobBackend`, the Responses API's `JobSink`, the execution loop's `WorkerLedger`, and the MCP's `forge_*` tools — a job submitted on any surface is visible on all (and survives restarts).

---

## Usage

### HTTP server (`serve`)

```bash
duetforge serve                          # owner on 127.0.0.1:8787
duetforge serve --api-product            # + /v1/responses (OpenAI-compatible)
duetforge serve --port 9000 --chat-wait 45 --keyless-chat
DUETFORGE_MODE=api duetforge serve       # jobs wait for an external worker
```

In `browser` mode (default), `serve` attaches a local worker per account that executes jobs queued by the CDP driver. In `api` mode, jobs wait for the connector worker (worker-port listener — see [Known gaps](#known-gaps)).

Submit a job (the `Idempotency-Key` header takes precedence over the body):

```bash
KEY=$(cat ~/.duetforge/owner_key)
curl -s http://127.0.0.1:8787/v1/jobs \
  -H "Authorization: Bearer $KEY" -H 'Content-Type: application/json' \
  -H 'Idempotency-Key: request-1' \
  -d '{"model":"duetforge","prompt":"Summarize this text…"}'
curl -s "http://127.0.0.1:8787/v1/jobs/<id>?wait=25" -H "Authorization: Bearer $KEY"
```

Chat with wait: still-pending after `--chat-wait` returns `504 still_running` + `X-Should-Retry: true` + `Retry-After: 1` + `Location:` — repeat the same request (same key) to join/replay.

Responses (requires `--api-product`):

```bash
curl -s http://127.0.0.1:8787/v1/responses \
  -H "Authorization: Bearer $KEY" -H 'Content-Type: application/json' \
  -H 'Idempotency-Key: resp-1' \
  -d '{"model":"duetforge","input":"Explain…","background":true}'
curl -s http://127.0.0.1:8787/v1/responses/<id> -H "Authorization: Bearer $KEY"
```

### MCP (`mcp`)

```bash
duetforge mcp                  # Duet tools + forge_* over stdio (rmcp)
duetforge mcp --compat         # owner tools in the legacy client format
```

Client configuration example (Claude Code / MCP clients):

```json
{
  "mcpServers": {
    "duetforge": {
      "command": "duetforge",
      "args": ["mcp"]
    }
  }
}
```

### Browser setup

In browser mode, run `duetforge setup` once on Windows, macOS or Linux. It saves preferences in `DUETFORGE_HOME/browser.toml`. The default `auto` selection checks the system browser first, then looks for Chrome, Chromium and Opera in that order. DuetForge uses a separate `browser-profile` directory. Sign in there once with `duetforge login`. Your everyday tabs and logins stay separate.

```bash
duetforge setup --browser chrome --display native
duetforge login
duetforge mcp
```

`login` opens a visible window by default. For `mcp` and `serve`, `--display auto` looks for an existing monitor named `DuetForge` and falls back to a normal window. `--display virtual` requires that monitor or explicit coordinates. Neither option creates a display. Set `DUETFORGE_DISPLAY_BOUNDS=x,y,width,height` for both setup and runtime to override detection, for example `-1440,0,1440,900`. Window managers may ignore placement. Linux monitor detection uses `xrandr`. Use `--display headless` only when interactive verification is unnecessary.

### Attach to a dedicated browser (`DUETFORGE_BROWSER_ATTACH`)

To reuse a running browser, start a dedicated profile with a local debugging port and save the endpoint. For example, on Linux:

```bash
chromium --user-data-dir="$HOME/.duetforge/cdp-profile" --remote-debugging-address=127.0.0.1 --remote-debugging-port=9222 &
duetforge setup --browser cdp --attach http://127.0.0.1:9222
duetforge login
duetforge mcp
```

In attach mode DuetForge opens one background tab, never injects `session.json` cookies into the browser, and leaves it running on shutdown. No focus-raising CDP method is sent (`Page.bringToFront`, `Target.activateTarget`, `Browser.setWindowBounds` or `Input.*`); the page only believes it has focus through `Emulation.setFocusEmulationEnabled`. No tab is created in a headed browser that has no page: the call fails with `browser_window_required` until someone opens a window on the attached host, and succeeds on the next call. This holds for `login` too. The tab itself is created with `background: true` and `newWindow: false`, and a browser that ignores those flags can still raise the window. The variable applies to `serve`, `login` and `mcp` alike. Keep the debugging port on loopback: anyone who can reach it controls the browser.

Before a session is attached, status reads the endpoint over plain HTTP (`/json/version` and `/json/list`) and marks the answer `"source": "endpoint_probe"`. That answer is a heuristic: `ready` means a page on the provider's session route (`/duet`, or `/thread` for Muse) is open and shows no login, challenge or browser error page. It does not prove the page has rendered, the account is the expected one or the quota is free. Challenges are recognised by the Cloudflare URL markers and its English titles, so a localized interstitial without those markers goes unnoticed. Once the driver has read the session, status carries `"source": "driver"`. With no bound channel, `ready` means the session is usable for read and navigation tools; an ask sent to such a driver fails at once with `browser_channel_required` and does not hold up the reads behind it. The probe can report these codes:

| Code | Meaning |
| --- | --- |
| `ready` | A session page is open and nothing blocks it. |
| `login_required` | The only provider page is on the login route. |
| `browser_human_check_required` | A challenge page is showing. |
| `browser_page_not_ready` | No provider page on a session route. |
| `browser_navigation_failed` | A browser error page for the provider host is the only evidence. |
| `browser_window_required` | A headed browser has no window. |
| `browser_driver_unavailable` | Nothing accepts connections on the endpoint. |
| `browser_protocol_timeout` | The endpoint accepted the connection and did not answer in time. |
| `browser_driver_invalid_response` | The answer is not a usable DevTools reply. |
| `browser_url_refused` | The endpoint URL carries credentials, on any scheme. |
| `browser_starting` | The driver is bound to a channel and has not started yet. |

### CLI (`chat`, `submit`, `status`, …)

```bash
duetforge status                                   # server capabilities
duetforge submit duetforge "Summarize…" --key request-1
duetforge chat "And the second paragraph?"         # POST /v1/chat/completions
duetforge chat --stream < transcript.txt
duetforge get <job-id>
duetforge cancel <job-id>
duetforge accounts                                 # accounts, holds, 5h usage
duetforge account-pause team-a
duetforge account-resume team-a
duetforge quota
duetforge login                                    # browser: interactive login
duetforge import-cookies chrome-export.json        # api: session via cookies
```

The `duetforge-cli` binary is the CLI client (same flags and exit codes 0/1/2): `submit get cancel runs accounts account-pause account-resume quota status mcp`.

### Connector (`connect`)

```bash
duetforge connect --prepare            # installs spec/proxy/OMP and exits
duetforge connect --host connector.example.com   # prepare + serve (api-product)
```

Installs the remote connector trio in the home (`connector spec`, `https-proxy.json`, an OMP entry in `omp.json`) via `duetforge-connect`.

---

## MCP tools

20 Duet tools + 4 forge tools:

| Tool | Description |
|---|---|
| `duet_status` | Session/transport state |
| `duet_login` | Interactive login (browser) with wait |
| `duet_import_cookies` | Import a Chrome cookie export |
| `duet_logout` | Terminate the local session |
| `duet_list_channels` / `duet_create_channel` | Channels (create: api only) |
| `duet_send_message` / `duet_read_thread` | Messages and thread |
| `duet_search_history` | Search history |
| `duet_list_tasks` / `duet_get_task` / `duet_wait_for_task` | Tasks |
| `duet_list_approvals` / `duet_respond_to_approval` | Approvals |
| `duet_get_brief` | Day briefing |
| `duet_list_connectors` | Configured connectors |
| `duet_set_preferences` | Preferences (api only) |
| `duet_screenshot` / `duet_dump_page` / `duet_calibrate` | Browser diagnostics |
| `forge_submit_job` | Submit a job to the ledger (idempotent) |
| `forge_chat` | Chat turn (join/replay within 10 min) |
| `forge_job_status` | Job state |
| `forge_list_jobs` | List jobs (filter by state) |

Prompts: 3. Resources: `claude-duet://selectors`, `claude-duet://status`.

---

## HTTP endpoints

Owner (main port, owner bearer when configured; loopback):

| Method | Route | Contract |
|---|---|---|
| POST | `/jobs`, `/v1/jobs` | 201 new / 200 replay; 409 key with divergent content |
| GET | `/v1/jobs` | List (public views, no input) |
| GET | `/jobs/{id}`, `/v1/jobs/{id}` | `?wait=` 0–25s, early return on completion |
| POST | `/jobs/{id}/cancel` | `{}` or empty; canceling while running suspends the account |
| POST | `/chat`, `/chat/stream`, `/v1/chat/completions` | SSE streaming (`: waiting` every 15s, max 8 streams); `504 still_running` |
| GET | `/v1/accounts`, `/v1/accounts/{account}` | Accounts, holds, dispatches/5h |
| POST | `/v1/accounts/{account}/pause\|resume` | Manual hold / explicit resume |
| GET | `/v1/quota` | Usage per model (`remote_remaining: null` when host-inferred) |
| GET | `/v1/health`, `/v1/models`, `/v1/capabilities` | Discovery |
| POST | `/v1/responses` | OpenAI Responses (requires `--api-product`) |
| GET | `/v1/responses/{id}` · POST `…/{id}/cancel` | Recover/cancel a background response |

---

## Environment variables

[.env.example](.env.example) lists safe defaults. Export values in your shell before starting DuetForge. Keep secrets out of the checkout.


| Variable | Default | Effect |
|---|---|---|
| `DUETFORGE_HOME` | `~/.duetforge` | Private directory (ledger, key, session, profiles) |
| `DUETFORGE_PORT` | `8787` | Owner port |
| `DUETFORGE_OWNER_KEY` | — | Owner key (takes precedence over the file) |
| `DUETFORGE_MODE` | `browser` | `browser` (CDP) or `api` (internal HTTP) |
| `DUETFORGE_DUET_CAP` | — | Local cap of assignments/5h per account |
| `DUETFORGE_API_BASE` | `https://claude.ai` | Internal API base (api mode) |
| `DUETFORGE_BROWSER_ATTACH` | — | CDP endpoint of a browser you already run (e.g. `http://127.0.0.1:9222`); attaches instead of launching Chromium |
| `DUETFORGE_PROVIDER` | `duetomation` | `duetomation` or `musemation` (browser mode) |
| `DUET_COOKIE_EXPORT` | — | Auto-import cookies on MCP start |
| `DUET_LOG_LEVEL` | — | MCP log level |

Legacy `DUETOMATION_*` environment flags remain accepted by the CLI.

---

## Limits and guarantees

- Input ≤ 32 KiB UTF-8; response ≤ 64 KiB; 100 open jobs.
- Idempotency: same key + same content → existing job; divergent content → `409 idempotency_conflict`. A client that disconnects before reading doesn't consume the result (delivery is marked only on flush).
- Result replay for 10 min; repeated failure for 60 s from first delivery; keyless join/replay by canonical fingerprint.
- Worker reservation: 120 s without a body → re-offer; 1 job per account; TTL windows 5..86400 s.
- States `uncertain|quota_exhausted|login_required` (or cancel while running) suspend the account until explicit operator resume — never automatic retry, never provider switching.
- SSE: `: waiting` comment every 15 s; max 8 simultaneous streams (overflow falls back to `--chat-wait` + `504 still_running`).
- Ledger GC: 2 days. `remote_remaining` is `null` when inferred from the local cap (`--duet-cap`).
- The SQLite store keeps pending inputs, results, and dedupe marks — **no built-in encryption and no auto-delete**. Backups and disk usage are your responsibility.

---

## Crates

| Crate | Responsibility |
|---|---|
| `duetforge-core` | Types, limits, config, errors, HTTP status map |
| `duetforge-ledger` | SQLite ledger: dedupe, replay, holds, GC, Responses bindings |
| `duetforge-server` | Owner HTTP/SSE (axum): jobs, chat, accounts, quota |
| `duetforge-responses` | `/v1/responses` + OpenAI-compatible validation |
| `duetforge-chat` | Chat engine: canonical parse, join/replay, told-tracking |
| `duetforge-worker` | reserve→accept→execute→report loop, caps and suspension |
| `duetforge-api` | Internal HTTP client + session/cookies |
| `duetforge-browser` | CDP driver (chromiumoxide), serial queue, bridge, receipts |
| `duetforge-mcp` | MCP server (rmcp): 24 tools, prompts, resources |
| `duetforge-connect` | Remote connector: spec, HTTPS proxy, OMP profile, bridge |
| `duetforge-workspace` | Home layout, orphan guard, OpenAPI, release |
| `duetforge-cli` | `duetforge` and `duetforge-cli` binaries (composition/integration) |

---

## Development

```bash
cargo build --workspace
cargo test --workspace --locked
cargo check -p duetforge-server   # quick per-crate verification
```

Parity tests live in `tests/` inside each crate (limits, idempotency, errors, SSE) and run offline with fake/mock drivers — no test hits the network or a real browser (the live Chrome smoke of `duetforge-browser` is `#[ignore]`d).

`logs/` (port audit) is excluded from git — see `.gitignore`.

---

## Known gaps

- **Connector listener** (`--worker-port`, reserve/receive/report for remote workers): serve composition prepares the connector files (`connect`) and runs locally in browser mode, but the connector HTTP endpoint isn't mounted yet — jobs in `api`/`connector` mode wait for the external worker when it exists. `serve`/`connect` state this on stderr at startup.
- **Connector workspace tools** (grant-confined exec/read/write): catalog/OpenAPI are ported in `duetforge-workspace`; the confined file engine and windowed `skill_read` are future work.
- **Capabilities**: the `/v1/capabilities` document is forge-native; the legacy `connect --check` shape isn't ported.
- **Api runner**: `send_message` + thread polling is conservative — an unproven answer becomes `uncertain` (never fabricated text).
- Lossy core seam: `Job` has no model/role/workspace/TTL, so jobs rebuilt from the ledger use defaults (`duetforge`/`worker`/`none`/`created+3600s`) and `expired` is stored as `failed("expired")`.

---

## License

MIT — see [LICENSE](LICENSE).
