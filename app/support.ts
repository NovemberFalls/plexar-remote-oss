// Builds the single file to send to someone with nothing installed. Usage: pnpm build:support wss://hub.example.com
import { execSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const hub = process.argv[2];
if (!hub || !/^(wss:\/\/[^\s/]+|ws:\/\/127\.0\.0\.1:\d+)$/.test(hub)) {
  throw new Error("give your hub address, for example: pnpm build:support wss://hub.example.com");
}
// A separate target folder keeps this build from replacing the normal programs.
const target = fileURLToPath(new URL("../target/support", import.meta.url));
execSync("pnpm tauri build --no-bundle --config src-tauri/support.conf.json", {
  cwd: new URL(".", import.meta.url),
  stdio: "inherit",
  env: { ...process.env, PLEXAR_HUB_URL: hub, CARGO_TARGET_DIR: target },
});
console.log(`\nSend this file: ${target}\\release\\Plexar Support.exe`);
