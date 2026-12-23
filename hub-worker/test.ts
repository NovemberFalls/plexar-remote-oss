// Runs the agent's own test suite against this Worker instead of the Rust hub.
import { spawn } from "node:child_process";
import { once } from "node:events";
import { unstable_dev } from "wrangler";

const worker = await unstable_dev("src/index.ts", {
  config: "wrangler.toml",
  vars: { HUB_TOKEN: "test-token-that-is-long-enough-0000" },
  logLevel: "warn",
  experimental: { disableExperimentalWarning: true, testMode: false },
});
const env = { ...process.env, PLEXAR_TEST_HUB: `ws://127.0.0.1:${worker.port}` };
const [code] = await once(spawn("cargo", ["test", "-p", "plexar-remote"], { cwd: "..", env, stdio: "inherit" }), "exit");
await worker.stop();
process.exit(code ?? 1);
