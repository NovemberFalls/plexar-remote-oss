// End to end with the real programs: MCP client -> MCP server -> hub -> managed agent, all on this machine.
// Needs `cargo build --release` first. Uses a temporary PLEXAR_HOME, so your own setup is untouched.
import assert from "node:assert/strict";
import { type ChildProcess, execFileSync, spawn } from "node:child_process";
import { createDecipheriv, createHash } from "node:crypto";
import { once } from "node:events";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, before, test } from "node:test";
import { fileURLToPath } from "node:url";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StdioClientTransport } from "@modelcontextprotocol/sdk/client/stdio.js";

const bin = (name: string) => fileURLToPath(new URL(`../../target/release/${name}.exe`, import.meta.url));
const ADDR = "127.0.0.1:18787";
const HUB = `ws://${ADDR}`;
const home = mkdtempSync(join(tmpdir(), "plexar-mcp-"));
const env = { ...process.env, PLEXAR_HOME: home, PLEXAR_HUB_TOKEN: "t".repeat(32), PLEXAR_HUB_FILE: join(home, "hub.json") } as Record<string, string>;
const client = new Client({ name: "test", version: "0" });
const running: ChildProcess[] = [];

const cli = (...args: string[]) => execFileSync(bin("plexar-remote"), args, { env, encoding: "utf8" });

const sha = (label: string, text: string) => createHash("sha256").update(`${label}\0${text}`).digest();

async function takeInvite(code: string) {
  const ws = new WebSocket(`${HUB}/ws`);
  await once(ws, "open");
  ws.send(JSON.stringify({ take: sha("room-code", code).toString("hex") }));
  const [{ data }] = await once(ws, "message");
  const sealed = Buffer.from(JSON.parse(data).keys, "hex");
  const key = createDecipheriv("aes-256-gcm", sha("invite", code), sealed.subarray(0, 12)).setAuthTag(sealed.subarray(-16));
  return JSON.parse(Buffer.concat([key.update(sealed.subarray(12, -16)), key.final()]).toString());
}

async function tool(name: string, args: Record<string, unknown> = {}) {
  const r = await client.callTool({ name, arguments: args });
  return { isError: r.isError === true, text: (r.content as { text: string }[])[0].text };
}

before(async () => {
  running.push(spawn(bin("plexar-hub"), [ADDR], { env, stdio: "ignore" }));
  await new Promise((r) => setTimeout(r, 500));
  cli("server-init", HUB);
  const code = cli("invite", "test-pc", "always").trim().split("#")[1];
  // What `join` would write. Joining for real asks for an administrator's approval.
  writeFileSync(join(home, "agent.json"), JSON.stringify((await takeInvite(code)).device));
  running.push(spawn(bin("plexar-remote"), ["agent"], { env, stdio: "ignore" }));
  const server = fileURLToPath(new URL("index.ts", import.meta.url));
  await client.connect(new StdioClientTransport({ command: process.execPath, args: [server], env }));
  for (let i = 0; i < 100 && !(await tool("list_devices")).text.includes("true"); i++) {
    await new Promise((r) => setTimeout(r, 100));
  }
});

after(async () => {
  await client.close();
  for (const p of running) p.kill();
  rmSync(home, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
});

test("lists the managed machine as online", async () => {
  const { devices } = JSON.parse((await tool("list_devices")).text);
  assert.deepEqual(devices.map((d: { name: string; online: boolean }) => [d.name, d.online]), [["test-pc", true]]);
  assert.ok(!("key" in devices[0]) && !("secret" in devices[0]));
});

for (const check of ["system", "network", "devices", "watched", "onedrive", "dropbox", "excel", "teams"]) {
  test(`diagnoses ${check} remotely, redacted`, async () => {
    const { isError, text } = await tool("diagnose", { target: "test-pc", check });
    assert.equal(isError, false, text);
    assert.equal(JSON.parse(text).check, check);
    assert.doesNotMatch(text, /[\w.+-]+@[\w-]+\.\w/);
    const profile = JSON.stringify(process.env.USERPROFILE).slice(1, -1).toLowerCase();
    assert.ok(!text.toLowerCase().includes(profile), "profile path leaked");
  });
}

test("diagnoses this computer when no target is given", async () => {
  assert.equal(JSON.parse((await tool("diagnose", { check: "system" })).text).check, "system");
});

test("runs a command in each installed shell and logs it", async () => {
  for (const shell of ["powershell", "pwsh", "cmd", "bash"]) {
    const { isError, text } = await tool("run_command", { target: "test-pc", shell, command: "echo plexar-ok" });
    if (text.includes("not installed")) continue;
    assert.equal(isError, false, text);
    assert.equal(JSON.parse(text).stdout.trim(), "plexar-ok", shell);
  }
  assert.match(readFileSync(join(home, "audit.jsonl"), "utf8"), /"command":"echo plexar-ok"/);
});

test("refuses administrator commands where they are not turned on", async () => {
  const { isError, text } = await tool("run_command_as_administrator", { target: "test-pc", command: "whoami" });
  assert.equal(isError, true);
  assert.match(text, /not turned on/);
});

test("lists and closes a program", async () => {
  const ping = spawn("ping", ["-n", "60", "127.0.0.1"], { stdio: "ignore" });
  running.push(ping);
  assert.ok(JSON.parse((await tool("list_processes", { target: "test-pc" })).text).total > 5);
  const wrong = await tool("close_process", { target: "test-pc", pid: ping.pid, name: "excel.exe", force: true });
  assert.equal(wrong.isError, true);
  const right = await tool("close_process", { target: "test-pc", pid: ping.pid, name: "ping.exe", force: true });
  assert.equal(JSON.parse(right.text).ok, true, right.text);
});

test("reports unknown machines and codes as errors", async () => {
  for (const target of ["nope", "AAAAA-AAAAA-AAAAA-AAAAA"]) {
    assert.equal((await tool("list_processes", { target })).isError, true);
  }
});

test("without PLEXAR_TARGET the target stays required and no instructions are given", async () => {
  const { tools } = await client.listTools();
  assert.ok((tools.find((t) => t.name === "list_processes")!.inputSchema as { required?: string[] }).required?.includes("target"));
  assert.equal(client.getInstructions(), undefined);
});

test("with PLEXAR_TARGET every tool defaults to that computer", async () => {
  const aimed = new Client({ name: "aimed", version: "0" });
  const server = fileURLToPath(new URL("index.ts", import.meta.url));
  await aimed.connect(new StdioClientTransport({ command: process.execPath, args: [server], env: { ...env, PLEXAR_TARGET: "test-pc" } }));
  try {
    assert.match(aimed.getInstructions() ?? "", /"test-pc"/);
    const { tools } = await aimed.listTools();
    for (const t of tools.filter((t) => t.name !== "list_devices")) {
      assert.ok(!(t.inputSchema as { required?: string[] }).required?.includes("target"), t.name);
    }
    const r = await aimed.callTool({ name: "list_processes", arguments: {} });
    assert.ok(JSON.parse((r.content as { text: string }[])[0].text).total > 5);
    const other = await aimed.callTool({ name: "list_processes", arguments: { target: "nope" } });
    assert.equal(other.isError, true);
  } finally {
    await aimed.close();
  }
});
