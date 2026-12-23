// `pnpm release` builds and signs. `pnpm release publish` puts that online, and installed copies then update themselves.
import { execFileSync, execSync } from "node:child_process";
import { copyFileSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const BUCKET = "plexar-downloads";
const SITE = "https://downloads.plexar.tech";
// Whoever has this file can update every installed copy. Without it, no installed copy can ever be updated again.
const key = process.env.PLEXAR_RELEASE_KEY ?? join(homedir(), ".tauri", "plexar-remote.key");

const root = fileURLToPath(new URL("../", import.meta.url));
const app = join(root, "app");
const { version } = JSON.parse(readFileSync(join(app, "package.json"), "utf8"));
const out = join(root, "target", "publish");
const list = join(root, "hub-worker", "public", "latest.json");
const env = { ...process.env, TAURI_SIGNING_PRIVATE_KEY: readFileSync(key, "utf8"), TAURI_SIGNING_PRIVATE_KEY_PASSWORD: process.env.TAURI_SIGNING_PRIVATE_KEY_PASSWORD ?? "" };

if (process.argv[2] === "publish") await publish();
else build();

/** The signature covers the file's name, which holds the version. */
function sign(from: string, name: string) {
  const file = join(out, name);
  copyFileSync(from, file);
  execFileSync(process.execPath, [join(app, "node_modules/@tauri-apps/cli/tauri.js"), "signer", "sign", file], { env, stdio: "ignore" });
  return { url: `${SITE}/remote/${name}`, signature: readFileSync(`${file}.sig`, "utf8").trim() };
}

function build() {
  // Without the key: a build runs code from every dependency.
  execSync("pnpm tauri build", { cwd: app, stdio: "inherit" });
  rmSync(out, { recursive: true, force: true });
  mkdirSync(out, { recursive: true });
  const release = join(root, "target", "release");
  const says = execFileSync(join(release, "plexar-remote.exe"), ["version"], { encoding: "utf8" }).trim();
  if (says !== version) throw new Error(`the agent says it is ${says}, not ${version}: raise every version together`);
  const agent = sign(join(release, "plexar-remote.exe"), `plexar-remote_${version}.exe`);
  const installer = sign(join(release, "bundle", "nsis", `Plexar Remote_${version}_x64-setup.exe`), `PlexarRemoteSetup_${version}.exe`);
  const latest = { version, pub_date: new Date().toISOString(), platforms: { "windows-x86_64": installer }, agent };
  writeFileSync(list, `${JSON.stringify(latest, null, 2)}\n`);
  console.log(`\n${version} is ready in target\\publish. Try it, then run: pnpm release publish`);
}

/** The list goes online last, once each file is really there. */
async function publish() {
  const hub = join(root, "hub-worker");
  for (const name of [`plexar-remote_${version}.exe`, `PlexarRemoteSetup_${version}.exe`]) {
    const file = join(out, name);
    execSync(`pnpm wrangler r2 object put ${BUCKET}/remote/${name} --file "${file}" --remote`, { cwd: hub, stdio: "inherit" });
    const online = await fetch(`${SITE}/remote/${name}`);
    if (!online.ok || !Buffer.from(await online.arrayBuffer()).equals(readFileSync(file))) throw new Error(`${name} did not arrive intact`);
  }
  execSync("pnpm run deploy", { cwd: hub, stdio: "inherit" });
}
