// Builds the two programs that ship next to the app: the command line agent and the MCP server.
import { execSync } from "node:child_process";
import { copyFileSync, mkdirSync } from "node:fs";

const root = new URL("../", import.meta.url);
const run = (command: string) => execSync(command, { cwd: root, stdio: "inherit" });

run("cargo build --release --locked -p plexar-remote");
run("pnpm --dir mcp bundle");
mkdirSync(new URL("app/src-tauri/binaries/", root), { recursive: true });
copyFileSync(
  new URL("target/release/plexar-remote.exe", root),
  new URL("app/src-tauri/binaries/plexar-remote-x86_64-pc-windows-msvc.exe", root),
);
