# Plexar Remote

AI-first, self-hosted remote support for Windows, and part of the Plexar ecosystem. A helper, or an AI assistant working
for them, can look at a computer, fix it and talk to the person using it, without a third-party service in the middle.
You run the small server yourself. Licensed under AGPL-3.0. How it works: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Features

- View a screen, or take control with mouse and keyboard. "View screen" and "Remote control" are separate buttons, and
  control can be switched on and off while connected. Several monitors, each can pop out into its own window.
- A side panel in the viewer with Chat (with the person at the computer), AI (ask an assistant about that computer),
  Tools (health checks, programs, terminal) and Files.
  The AI takes your own API key: Anthropic, OpenAI, Plexar or any OpenAI-compatible address. You pick the model and effort.
  It asks before it runs a command, or puts one in the terminal for you to run; type `!command` to run one yourself.
- "All keys" and full screen send Alt+Tab, the Windows key and other shortcuts to that computer.
- Clipboard sync, file transfer in both directions with a file browser and a choice of folder on either side, sound from the remote computer, and Ctrl+Alt+Del (needs
  administrator access on that computer).
- Administrator access: a Windows service that also sees the lock screen and administrator prompts.
- Network: any managed computer can keep pinging the devices around it. You name them on the server, see what is up or
  down, and have web addresses (APIs) called when a device goes down or comes back.
- Open Claude Code, Codex or Plexar Studio aimed at one computer from the viewer, through the bundled MCP server.
- Personal installers and join links, groups, helpers who reach only what they were given, at one of four
  levels (look only, control, files and commands, administrator), "Ask the person first",
  health checks, shells (PowerShell, pwsh, cmd, bash), closing programs, support codes, online status and automatic
  updates.

## Architecture

Every computer and helper dials out to a hub. The hub pairs them and copies encrypted bytes; it cannot read them. Traffic
is end to end with Noise. One computer, the server, keeps the list of computers and helpers and signs a page of it for
each computer, so the hub cannot let anyone in.

| Folder | What it is |
|---|---|
| `app/` | The desktop app, for helpers and for the people they help |
| `agent/` | Library behind the app, and the `plexar-remote` command line program |
| `hub/` | The small server both sides connect to, as one program to run yourself |
| `hub-worker/` | The same server as a Cloudflare Worker |
| `mcp/` | The MCP server, installed with the app |

## Build

Needs Rust, Node 24 or newer and pnpm.

```powershell
pnpm --dir mcp install
pnpm --dir app install
cd app
pnpm build            # target\release\bundle\nsis\Plexar Remote_<version>_x64-setup.exe
pnpm dev              # run it while you work on it
```

Tests: `cargo fmt`, `cargo clippy -- -D warnings`, `cargo test` (add `-- --ignored` on a signed-in desktop to stream the real screen), then `cargo build --release` and `pnpm --dir mcp test`. `pnpm --dir hub-worker test` runs the
agent's tests against the Cloudflare hub.

## Set up

1. **Hub.** The token is a random secret of at least 32 characters. Pick one way to run it.

   On Cloudflare: set your own address in `hub-worker/wrangler.toml`, then in `hub-worker/` run:

   ```sh
   pnpm install
   pnpm run deploy
   pnpm wrangler secret put HUB_TOKEN   # the hub refuses connections until this is set
   ```

   On your own server, behind an HTTPS proxy that forwards `/ws` as a WebSocket. Build it with
   `cargo build --release -p plexar-hub`. It keeps its data in `PLEXAR_HUB_FILE`, or `plexar-hub.json` beside it.

   ```sh
   PLEXAR_HUB_TOKEN=... plexar-hub 127.0.0.1:8787
   ```

2. **The server.** One computer keeps the list of computers and people. Install the app there, open Settings, and enter
   the hub address and token. Back up `%LOCALAPPDATA%\PlexarRemote\operator.json` and `fleet.json` somewhere safe: without
   them nobody can change the list, and every computer has to join again.
3. **Computers.** Computers > Add computer makes an installer, or a link, that works once within 7 days. It already
   holds the computer's name, user, type, group and location. The person opens it, sees who invited them and what that
   allows, and approves one administrator prompt. The server does not have to be on.
   Make groups first with New group, or while adding a computer. The list shows when each installer was made, when that
   computer first connected, and when it was last seen. The hub keeps those times, so they are right even when the server
   was off.
4. **People.** People > Add person makes a link for a helper and sets what they may do and on which groups or computers. Nobody
   else can control anything. For your own laptop, tick "Can control other computers" when you add it.
5. **Devices on a network.** Network > Watch a network. Choose a managed computer there that is always on, then find
   devices or add them by address. That computer does the pinging, every 30 seconds unless you change it, and makes the
   API calls itself, also while the server is off. A device is down after 3 pings without an answer. A call that could not
   connect is tried again for about 6 minutes, unless the device changes again first; one that arrived is never repeated.
   If the whole site loses power or internet nothing there can call out, so watch its public address from another site.
   **Map** draws that network as a tree, with solid lines for cable and dashed ones for Wi-Fi. Computers with Plexar
   Remote report their own connection. For everything else choose the device and set it, with the switch or access point
   it connects to: a ping cannot tell cable from Wi-Fi.
6. **AI assistant.** Copy the command from the app's AI tools page. It needs Node 24 or newer.

| The computer is | With "Ask the person first" | Without |
|---|---|---|
| In use | They must say yes, which lasts an hour. No answer means no | Helpers get in |
| Locked, or untouched for 10 minutes | Helpers get in. The person sees a message when they return | The same |

Health checks never ask. They read a fixed list of facts.

The command line program does the same jobs; run `plexar-remote` to list its commands.

## Using your own hub and update feed

The official defaults point at `remote.plexar.tech`. To use your own:

- Hub address: set `PLEXAR_HUB` (for example `wss://hub.example.com`) when you build, or edit `HOME_HUB` in `agent/src/lib.rs`.
- Update feed: set `PLEXAR_FEED` (the address of your `latest.json`) when you build, and put the same address in
  `plugins.updater.endpoints` in `app/src-tauri/tauri.conf.json`.
- Update key: make your own with `pnpm tauri signer generate`, then replace the public key in `tauri.conf.json` and
  `KEY` in `agent/src/update.rs`. Also change `SITE` and `BUCKET` in `app/release.ts` and the route in
  `hub-worker/wrangler.toml`.

## Release

Installed copies update themselves: the app when it starts, and the managed agent within 6 hours, between sessions.

1. Once: `pnpm tauri signer generate -w ~/.tauri/plexar-remote.key` in `app/`. Put the public key in
   `app/src-tauri/tauri.conf.json` and `agent/src/update.rs`, with your own address for `latest.json` (see above). **Back the private key up.** Whoever has it can run code on every installed computer, and
   without it no installed copy can ever be updated again.
2. Raise the version in `agent/Cargo.toml`, `app/src-tauri/Cargo.toml`, `app/package.json` and `mcp/src/index.ts`.
3. In `app/`, `pnpm release` builds and signs everything. Try the result, then `pnpm release publish` puts it online.

## Help someone who has nothing installed

Build the file to send once. It has your hub compiled in and can only offer a support session:

```powershell
cd app
pnpm build:support wss://hub.example.com    # target\support\release\Plexar Support.exe
```

They open it and read you the code. They must click Yes before anything runs. Access ends after an hour or when
they close it. A command already running at that moment may still finish. It needs the WebView2 runtime, which
Windows 11 includes.

## Security

- Whoever can read the server's `%LOCALAPPDATA%\PlexarRemote\operator.json` controls every managed PC, completely where
  administrator access is on. That includes any program its user runs, and the server itself if it is in the list.
- The server signs who may reach each computer. Computers check that signature, so the hub cannot let anyone in. It can
  hold back a change: a computer then keeps using the newest list it has seen.
- A helper who is removed, or whose level changes, loses open connections within about a minute. They still know the hub token, which lets
  them use the hub but not reach a computer. Change the token to end that too, then send the other helpers new links.
- A link or installer is as good as a password until it is used. It hands out its keys once. If somebody hears that
  their link was already used, remove that computer or person and send a new one. Links for helpers also hold the hub token.
- Traffic is encrypted end to end with Noise. The hub cannot read it or issue commands.
- A screen session starts on the hub and moves to a direct connection (UDP) when the two networks allow it. Both computers
  then learn each other's network addresses, and both ask `stun.cloudflare.com` for their own. Otherwise it stays on the
  hub. "Stats" in the screen window says which one is in use.
- Requests, file transfers, Ctrl+Alt+Del and the end of each session are logged in `audit.jsonl` on the helped PC, beside
  the agent's settings. Keystrokes, clipboard text and chat are not. Without
  administrator access, the signed-in user or a command can edit that file.
- A bar on the controlled monitor says who is viewing it, with a Disconnect button that drops down from it. It ends the connection, but a command
  that is already running may still finish.
- "Ask the person first" guards against surprises, not against a hostile helper: someone with administrator access can
  change anything on that computer, including this program.
- Administrator access is a Windows service in `C:\Program Files\Plexar Remote Service`. Its key and audit log are
  readable only by administrators. Commands still run as the signed-in user unless "Run as administrator" is chosen,
  and the AI needs a separate tool for that, `run_command_as_administrator`.
- Without administrator access, Windows ignores remote input while an administrator program is in front, and hides the
  lock screen and administrator prompts. Someone at that PC has to answer those.
- Ctrl+Alt+Del works only with administrator access on that computer. Without it, PCs that demand it before sign-in cannot be unlocked remotely.
- The computer enforces each helper's level. Control is not a sandbox: whoever has the mouse can open a terminal. Agents
  older than 0.11 ignore levels and allow everything, until they update.
- The app limits its settings folder to you, administrators and Windows. A program you run can still read the keys in it.
- Output goes to the AI provider your MCP client uses. `diagnose` hides email names and the profile path.
  Its `devices` check lists the names and addresses of everything on that computer's network.
  `run_command` output is **not** redacted.
- Only the server can change or read what a computer watches. Those settings, with any API keys in them, are kept in
  `watch.json` beside the agent's settings: closed to everyone but administrators with administrator access on, readable
  by the signed-in user without it. Helpers and AI tools see the devices and results, never the addresses called or keys.
- Keep your MCP client asking before `run_command`, `run_command_as_administrator` and `close_process`.
- Removing the app does not stop managed access, because the agent runs on its own. Use Stop managed access first.

## Roadmap

macOS and Linux, a signed installer, alerts by email and phone, tags and ticketing.

## Contributing and licence

See [CONTRIBUTING.md](CONTRIBUTING.md), [SECURITY.md](SECURITY.md) and [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).
Plexar Remote is free software under the [GNU Affero General Public License v3.0 only](LICENSE).
