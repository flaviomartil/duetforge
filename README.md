# DuetForge

**The Rust engine for Claude Duets:** a single binary that exposes your claude.ai Duets as a complete *control plane* — local HTTP API with an idempotent job ledger, SSE chat, OpenAI-compatible Responses API, CDP browser bridge, remote connector, and a stdio MCP server with 24 tools.

---

## Why DuetForge?

Managing Duets shouldn't require a Node runtime, hundreds of MB of Playwright, and three different implementations of the same contract. DuetForge condenses everything into a 12-crate workspace (~41.5k lines of Rust), organized around four pillars:

1. **Single binary, tokio everywhere** — `cargo build` and you're done: HTTP control plane, SSE, Responses API, and MCP stdio in one process. Browser via native CDP (chromiumoxide), no Playwright. Two provider transports: internal HTTP API (`api`) and CDP browser (`browser`).
2. **Idempotent job ledger** — SQLite-backed: same key + same body = same job (replay), divergent body = `409`, no key = grouped by the canonical conversation fingerprint. Response replay 10 min, failure replay 60 s, GC after 2 days. Delivery is marked only on flush — a client that disconnects before reading doesn't consume the result. `POST /jobs` requires an `Idempotency-Key`; `504 still_running` comes with `X-Should-Retry: true`.
3. **Three API faces, one core** — `/jobs` + `/chat` + `/chat/stream` (SSE with a `: waiting` comment every 15 s, `error` and `still_running` in-stream, max 8 streams), `/v1/responses` in the OpenAI format (`--api-product`, `background: true`), and stdio MCP with 24 tools (`duet_*` for sessions/channels/tasks/approvals and `forge_*` for jobs/chat) over the same ledger.
4. **Real operations** — worker with a 120 s reservation, 1 job per account, local dispatch cap per 5 h, automatic suspension on `uncertain`/`quota_exhausted`/`login_required`, explicit `account-pause/resume`, `connect` that installs the remote connector trio (spec/proxy/OMP), browser or API login, Chrome cookie import, and a home directory with `owner_key` 0600 plus an orphan guard (a home with a ledger but no key won't start — it restores the backup).

---

## Quick Start (3 steps)

```bash
# 1. Build the workspace (12 crates) and install the binary
cargo build --release && cp target/release/duetforge ~/.local/bin/

# 2. Log in to your Duet (interactive browser or API, per DUETFORGE_MODE)
duetforge login

# 3. Start the control plane (+ OpenAI-compatible Responses API)
duetforge serve --api-product
```

> **MCP in any client:** point a stdio server at `duetforge mcp` — the `duet_*` tools operate the local session and `forge_*` talk to the running server.

> **Orphan home:** on the first `serve`/`connect`, `$DUETFORGE_HOME` (default `~/.duetforge`, mode `0700`) receives the owner key (`owner_key`, `0600`, 43 characters).

---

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

## Installation

Requires a stable Rust toolchain (edition 2021) and, for browser mode, an installed Chromium/Chrome.

```bash
git clone https://github.com/flaviomartil/duetforge
cd duetforge
cargo build --release
cp target/release/duetforge ~/.local/bin/
```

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
      "args": ["mcp"],
      "env": { "DUETFORGE_HOME": "/home/you/.duetforge", "DUETFORGE_MODE": "browser" }
    }
  }
}
```

### Attach to your own browser (`DUETFORGE_BROWSER_ATTACH`)

By default the browser transport launches a dedicated Chromium with its own profile. To drive a browser you already use and are signed in to, start it with a debugging port and point DuetForge at it:

```bash
chromium --remote-debugging-port=9222          # or Chrome, Opera, Brave, Edge
DUETFORGE_BROWSER_ATTACH=http://127.0.0.1:9222 duetforge serve --api-product
```

In attach mode DuetForge opens one tab in that browser, never injects `session.json` cookies into it, and leaves the browser running on shutdown. The variable applies to `serve`, `login` and `mcp` alike. Keep the debugging port on loopback: anyone who can reach it controls the browser.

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
cargo test --workspace     # 376 tests, offline (fake/mock drivers)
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