#!/usr/bin/env node
/**
 * Smoke test: spawns the MCP server over stdio and verifies the full
 * handshake — initialize, tools/list, prompts/list, resources/list.
 * Exits 0 on success, 1 on any failure.
 */
import { spawn } from "node:child_process";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const stateDir = mkdtempSync(join(tmpdir(), "duet-smoke-"));

const srv = spawn(process.execPath, [join(root, "dist", "index.js")], {
  cwd: root,
  stdio: ["pipe", "pipe", "pipe"],
  env: { ...process.env, DUET_STATE_DIR: stateDir },
});

let stderr = "";
srv.stderr.on("data", (d) => {
  stderr += d.toString();
});

const send = (obj) => srv.stdin.write(JSON.stringify(obj) + "\n");

let buf = "";
const messages = [];
srv.stdout.on("data", (d) => {
  buf += d.toString();
  let idx;
  while ((idx = buf.indexOf("\n")) !== -1) {
    const line = buf.slice(0, idx).trim();
    buf = buf.slice(idx + 1);
    if (line) {
      try {
        messages.push(JSON.parse(line));
      } catch {
        /* ignore non-JSON */
      }
    }
  }
});

const failures = [];
const check = (label, cond, detail = "") => {
  if (cond) {
    console.log(`  ok   ${label}`);
  } else {
    failures.push(label);
    console.log(`  FAIL ${label}${detail ? " — " + detail : ""}`);
  }
};

send({
  jsonrpc: "2.0",
  id: 1,
  method: "initialize",
  params: {
    protocolVersion: "2024-11-05",
    capabilities: {},
    clientInfo: { name: "smoke", version: "0.0.0" },
  },
});

setTimeout(() => {
  send({ jsonrpc: "2.0", method: "notifications/initialized" });
  send({ jsonrpc: "2.0", id: 2, method: "tools/list", params: {} });
  send({ jsonrpc: "2.0", id: 3, method: "prompts/list", params: {} });
  send({ jsonrpc: "2.0", id: 4, method: "resources/list", params: {} });
}, 300);

setTimeout(() => {
  srv.kill("SIGTERM");
  const byId = (id) => messages.find((m) => m.id === id);
  const init = byId(1);
  const tools = byId(2);
  const prompts = byId(3);
  const resources = byId(4);

  console.log("duetforge smoke test");
  check(
    "initialize returns serverInfo",
    Boolean(init?.result?.serverInfo?.name),
    init?.error ? JSON.stringify(init.error) : "missing response",
  );
  check(
    "protocol version echoed",
    init?.result?.protocolVersion === "2024-11-05",
    String(init?.result?.protocolVersion),
  );
  check(
    "tools/list returns 20 tools",
    tools?.result?.tools?.length === 20,
    `got ${tools?.result?.tools?.length ?? "none"}`,
  );
  const names = (tools?.result?.tools ?? []).map((t) => t.name);
  check(
    "core tools present",
    ["duet_status", "duet_send_message", "duet_list_channels", "duet_login"].every((n) =>
      names.includes(n),
    ),
    names.join(","),
  );
  const tool = (tools?.result?.tools ?? []).find((t) => t.name === "duet_send_message");
  check(
    "tool schemas have inputSchema",
    Boolean(tool?.inputSchema),
    "missing inputSchema",
  );
  check(
    "prompts/list returns prompts",
    (prompts?.result?.prompts?.length ?? 0) > 0,
    `got ${prompts?.result?.prompts?.length ?? "none"}`,
  );
  check(
    "resources/list returns resources",
    (resources?.result?.resources?.length ?? 0) > 0,
    `got ${resources?.result?.resources?.length ?? "none"}`,
  );
  const rpcErrors = messages.filter((m) => m.error);
  check("no RPC errors", rpcErrors.length === 0, rpcErrors.map((e) => e.error.message).join("; "));

  rmSync(stateDir, { recursive: true, force: true });

  if (failures.length) {
    console.error(`\n${failures.length} failure(s). stderr tail:`);
    console.error(stderr.split("\n").slice(-5).join("\n"));
    process.exit(1);
  }
  console.log("\nall checks passed");
  process.exit(0);
}, 2000);
