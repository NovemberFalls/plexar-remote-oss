# How Plexar Remote works

This describes version 0.12.0: the parts, how they find and trust each other, what happens during a connection, and what
the design does and does not protect against.

## 1. The short version

- Every computer dials **out** to a small relay, the **hub**. No ports are opened.
- The hub pairs a helper with a computer and copies encrypted bytes. It holds no keys and cannot read, join or start a
  session.
- One computer, the **server**, holds the list of computers and helpers. It signs a page for each computer that says who
  may connect and what they may do.
- The **computer being helped** checks that signature and enforces the rules. Nothing depends on the hub or on the
  helper's app behaving well.

```mermaid
flowchart LR
  subgraph H[Helper's computer]
    APP[App] --- MCP[MCP server for AI tools]
  end
  subgraph C[Computer being helped]
    AG[Agent] --- SVC[Optional Windows service]
  end
  HUB((Hub: blind relay))
  SRV[Server: signs the list]
  APP -- encrypted --> HUB -- encrypted --> AG
  APP -. direct UDP when possible .- AG
  SRV -- signed, sealed pages --> HUB
```

## 2. The parts

| Folder | What it is |
|---|---|
| `agent/` | Rust library and the `plexar-remote` program. All protocol, security, screen, input and command code is here. The app uses the same library. |
| `app/` | Desktop app (Tauri 2: a Rust backend with TypeScript pages in WebView2). |
| `hub/` | The hub as one Rust program, to run on your own machine. |
| `hub-worker/` | The same hub as a Cloudflare Worker with one Durable Object. The agent's test suite runs against both. |
| `mcp/` | MCP server for Claude Code, Codex and others. It runs the `plexar-remote` program. |

**Server** is a role, not a program: it is the computer whose `operator.json` holds the signing key. It only has to be on
when you change the list.

## 3. Keys and secrets

| Secret | Kind | Kept by | Used for |
|---|---|---|---|
| Identity of each computer and helper | X25519 | Its owner | Proving who is at each end |
| Server signing key | Ed25519 | The server | Signing the pages that say who may do what |
| Page secret, one per computer and helper | AES-256-GCM | The server and that one reader | Hiding page contents from the hub |
| Hub token | Shared random text, 32 characters or more | The server, helpers, the hub | Using the hub. It gives access to no computer |
| Invitation or support code | 20 characters, 100 random bits | Whoever was sent it | Opening one invitation or one support session |
| Release key | minisign (Ed25519) | The publisher, never in the repository | Signing updates |
| AI provider key | Text | The helper's own computer | Calling the AI service the helper chose |

Files are in `%LOCALAPPDATA%\PlexarRemote`:

| File | Contents |
|---|---|
| `operator.json` | Helper's or server's keys and hub token |
| `fleet.json` | The full list. Server only |
| `agent.json` | A managed computer's keys |
| `access.json`, `list.json` | The newest page seen, still signed and sealed |
| `audit.jsonl` | What helpers did on this computer |
| `ai.json` | AI provider and key |
| `watch.json` | Network monitoring settings |

At start the app and agent limit this folder to the Windows user, SYSTEM and administrators. With administrator access
on, the agent's own files are in `C:\Program Files\Plexar Remote Service\private`, which only SYSTEM and administrators
can read.

## 4. The hub

Both hubs speak one protocol over a WebSocket at `/ws`. The first message says what the connection is for:

| Message | Token needed | Effect |
|---|---|---|
| `wait` | No | An agent waits in a room |
| `connect` | Yes | Joins a helper to the agent waiting in that room |
| `get` | No | Reads one signed, sealed page |
| `put` | Yes | Stores pages, if each signature is right and each number is higher than the last |
| `offer` | Yes | Stores an invitation |
| `open` | No | Reads what an invitation does, without its keys |
| `take` | No | Hands out the invitation's keys and deletes it, in one step |
| `online` | Yes | Says which rooms have a waiting agent, and when each was last seen |

A **room** is a SHA-256 hash of a computer's public key or of a code. The hub never sees the code.

Limits: frames of 64 KiB, first message of 1 MiB, sessions of 12 hours. A helper who connects and sends nothing for
about 10 seconds is dropped (up to about 40 seconds on Cloudflare), so they cannot keep a computer busy. Rooms that belong
to nobody in a server's list, such as support codes, have their own limit of 1,000. The Cloudflare hub also limits new
connections per address.

A hacked hub can drop or delay connections, see addresses, times and amounts of data, and hold back new pages. It cannot
read sessions, forge a page or connect to a computer.

## 5. Who may do what

### The signed page

When the list changes, the server makes one page for each computer (who may connect, their level, whether to ask first)
and one for each helper (which computers they have). Each page is sealed with its reader's secret and signed with the
server's key, over the owner, the reader, a growing number and the contents.

A computer fetches its page at the start of **every** session and about every minute during one. It refuses a page with a wrong
signature or a lower number than it has seen. If the hub does not answer, it uses the newest page it has.

### Permission levels

Each helper has one level, which applies to every computer they were given. Each level includes the ones before it.

| | Look only | Control | Control, files and commands | Administrator |
|---|---|---|---|---|
| Screen, health checks, chat | Yes | Yes | Yes | Yes |
| Mouse, keyboard, clipboard, sound | | Yes | Yes | Yes |
| Files, program list, closing programs, commands as the signed-in user | | | Yes | Yes |
| Commands as administrator, Ctrl+Alt+Del, input on the lock screen and administrator prompts | | | | Yes |

- The agent enforces the level for the first request and for every event during a screen session. The app hides what is
  not allowed, but that is only for convenience.
- Keys go as positions on the keyboard. Characters typed without a key (dictation, on-screen keyboards) go as text, at the
  same level, and are dropped if the agent there is older than this feature.
- An unknown level makes the page unreadable, so it lets nobody in.
- The server's owner is always Administrator. So is someone using a support code, though a support session has no
  administrator rights to give.
- Helpers added before 0.11 keep everything (Administrator) until you change them. New ones start at Control.
- **Agents older than 0.11 ignore levels and allow everything.** Installed agents update within about 6 hours of being
  online.
- **Control is not a sandbox.** Someone with the mouse can open a terminal. If an administrator program is already open,
  and the service is on, they can use that too. Only "Look only" is a hard limit.

### Asking the person

With "Ask the person first", someone using the computer must say yes. That lasts an hour for that helper, and then the
session ends. No answer means no. If the computer is locked or nobody touched it for 10 minutes, helpers get in and the
person sees a message on return. Health checks never ask.

A bar at the top of the watched monitor says who is viewing. Pointing at it drops down **Disconnect**, which ends every
session and refuses new ones for a minute.

## 6. Adding a computer or helper

```mermaid
sequenceDiagram
  participant S as Server
  participant H as Hub
  participant C as New computer
  S->>S: Make its keys, add it to the list
  S->>H: put: signed pages
  S->>H: offer: sealed description + sealed keys
  S-->>C: Link or installer with the code (chat, email)
  C->>H: open
  H-->>C: Description
  C->>C: Person sees who invited them and agrees
  C->>H: take
  H-->>C: Keys, once, then deleted
  C->>C: Install the agent
```

- Invitations last 7 days, or 1 day when they let someone help others, because those contain the hub token.
- The code is after `#` in the link, or in the installer's file name. Browsers do not send that part to the website.
- The keys are handed out **once**. If someone else used the link first, the real person is told it was used and to report
  it. The server should then remove that entry.
- A new link for the same computer or helper ends the old keys.

## 7. A connection, step by step

1. The agent waits in its room on the hub.
2. The helper's app sends `connect` with the hub token. The hub joins the two.
3. They do a **Noise** handshake through the hub. Managed computers use `Noise_IK_25519_ChaChaPoly_BLAKE2s`, where both
   sides prove their keys. Support sessions use `Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s`, where both prove they know the
   code. The protocol version and room are bound into the handshake.
4. The agent refuses a helper whose key is not on its signed page.
5. The helper sends one request. The agent checks their level, asks the person if needed, and writes the audit log. If it
   cannot write the log, it does not run the request.
6. It runs the request and answers, or starts a screen session.

Requests: `diagnose`, `run`, `processes`, `close`, `screen`, and `watch` and `watch_try` for the server only.

### Screen sessions

The agent captures one monitor, encodes H.264 and adapts the quality to the connection. Input, clipboard, sound, files
and chat use the same encrypted channel.

A session starts on the hub and tries for 8 seconds to move to a direct **QUIC** connection. Both sides ask
`stun.cloudflare.com` for their public address and swap addresses inside the encrypted channel. The direct connection uses a
certificate made for that session, whose hash was sent over the encrypted channel, and a one-time token. The Noise
encryption continues inside it. If it fails, the session stays on the hub.

### When a session ends

- Either side closes it, or the person chooses Disconnect.
- The helper is removed or their level changes: within about a minute.
- The hour the person allowed is over.
- A support session reaches 1 hour.

A command that already started finishes, because stopping it half way could do more harm.

## 8. Windows accounts and administrator access

Without administrator access, the agent runs as the signed-in user. Windows then hides the lock screen and administrator
prompts, and ignores remote input over administrator programs.

With it, a Windows service runs the agent as SYSTEM in the session on the monitors. Commands, files and the clipboard
still run with the **signed-in user's** rights. Only `admin: true` runs as SYSTEM, and that needs the Administrator level.

## 9. AI

There are two ways to use AI. Both go through the same helper identity, so the agent applies the same level, consent and
audit log.

**The AI panel** in the viewer uses your own key for Anthropic, OpenAI, Plexar or any OpenAI-compatible address. The model
list comes from the provider. The app calls it from Rust, not from the page.

- The AI can run health checks and list programs without asking. Commands and closing programs need **Allow** each time.
  Invisible and direction-changing characters are shown, and a long command must be scrolled to its end first.
- The AI can put a command in the terminal box, but only you can run it. It never replaces text that is already there.
- `!command` runs a command yourself. The output becomes part of the conversation.
- A saved key is tied to its address and is never sent to another one.
- The conversation is kept only in memory. What is in it goes to the AI provider.

**The MCP server** gives Claude Code, Codex and others the tools `list_devices`, `diagnose`, `run_command`,
`run_command_as_administrator`, `list_processes` and `close_process`. When opened from the viewer it is limited to
that one computer. Keep your AI tool asking before each command.

Text on a remote computer can try to instruct the AI. The AI is told to treat output as data, but approval of each command
is the real protection.

## 10. The app's own windows

The main window, each screen window and the chat window are separate. A screen window can call only the commands it needs,
and only for its own computer, so a problem in the viewer does not open the rest of the app. You choose where received files go in Windows' own
folder box, so the page itself can never name a folder. They are marked as
downloaded from the internet, and unfinished ones are deleted.

## 11. Network monitoring

The server can tell a managed computer to ping devices around it and call web addresses when one goes up or down. The
computer does this itself, also when the server is off. Only the server can read or change those settings. Helpers see
device names and results, not the addresses called or any keys.

## 12. Updates

`latest.json` names the newest version, its files and their signatures. The app checks when it starts. The agent checks
after a minute, then every 6 hours, and waits until no session is running.

A file is used only if the version is higher and the signature matches the release key built into the program and names
exactly that file and version. So an old release, or the installer in place of the agent, is refused. The agent also
starts the new file once before replacing itself.

## 13. Audit log

`audit.jsonl` on the helped computer records time, helper and action: every request with its full command, the end of each
session, every file sent or received, folders listed, and Ctrl+Alt+Del. It does not record keystrokes, clipboard text or
chat. Without administrator access the signed-in user can edit it. It is not sent anywhere.

## 14. What this protects against

| Threat | Result |
|---|---|
| Hub is hacked | Cannot read or start sessions. Can block them or hold back changes |
| Hub token leaks | Can use the hub and see who is online, but opens no computer. Change the token |
| Someone else opens an invitation first | They get in as that computer or helper. The real person is told, and you remove the entry |
| Helper is removed | Out within about a minute, unless the hub is holding back pages |
| Update website is hacked | Files without the release signature are refused |
| Remote text tries to control the AI | Commands still need approval |
| **Server's `operator.json` is stolen** | **Full control of every computer.** Protect that computer above all |
| **Release key is stolen** | **Can run code on every installed copy** |

## 15. Known limits

- Keys on disk are protected by Windows file permissions, not encrypted. A program run by the same user can read them.
- Turning on administrator access starts a program from the user's own profile. Malware already running as that user could
  replace it before the Windows prompt is approved.
- The installers have no Windows code-signing certificate, so SmartScreen may warn.
- Anyone who knows a computer's public key can take its place in the hub's waiting room and make it look offline. They cannot
  read or answer anything.
- Input on an administrator prompt is blocked below the Administrator level only while Windows shows prompts on its secure
  desktop, which is the default.
- Someone who stays at the keyboard while a helper types may be counted as away and not be asked.
- Direct connections use IPv4 only. The Cloudflare hub uses one object, which suits a few thousand computers.
- There has been no external security audit.

Report a vulnerability as described in [SECURITY.md](../SECURITY.md).
