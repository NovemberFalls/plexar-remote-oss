// The Rust hub (../hub) as a Cloudflare Worker, speaking the same protocol. A blind relay: it pairs an operator
// with a waiting agent and copies encrypted bytes between them. It also keeps the server's signed pages and its
// invitations, all sealed. It holds no keys and logs nothing.
import { DurableObject } from "cloudflare:workers";
import latest from "../public/latest.json";

interface Env {
  HUB: DurableObjectNamespace<Hub>;
  LIMIT: RateLimit;
  HUB_TOKEN?: string;
}

/** Who may reach one computer, or what one helper may reach. The data is sealed. */
interface Page { owner: string; name: string; seq: number; data: string; sig: string }
/** When a computer or helper first and last reached the hub, in seconds. Kept only for those in a server's list. */
interface Seen { first: number; last: number }
/** `data` says what the link does, `keys` is what it takes to do it and is handed out once. */
interface Offer { room: string; data: string; keys: string; expires: number }

/** Kept on the socket, because the object's memory is cleared while every connection is quiet. */
interface Info {
  id: string;
  since: number;
  /** An agent waiting for an operator. */
  room?: string;
  /** The agent's room, also during a session. */
  agent?: string;
  /** The socket at the other end of a session. */
  peer?: string;
  /** Waiting in a room that is in no server's list, such as a support code's. */
  stranger?: boolean;
  /** An operator who was connected and has said nothing yet, which keeps the agent from everyone else. */
  silent?: boolean;
}

const MAX_FRAME = 65_535;
/** The first message may carry a whole list. */
const MAX_HELLO = 1 << 20;
const MAX_SOCKETS = 10_000;
/** Anyone can open these, so they must not crowd out the computers in a server's list. */
const MAX_STRANGERS = 1_000;
const HELLO_MS = 10_000;
const DEAD_MS = 75_000;
const SESSION_MS = 12 * 60 * 60_000;
const SWEEP_MS = 30_000;
const ROOM = /^[0-9a-f]{64}$/i;

const info = (ws: WebSocket) => ws.deserializeAttachment() as Info;

function sameToken(given: unknown, real: string): boolean {
  const [a, b] = [new TextEncoder().encode(typeof given === "string" ? given : ""), new TextEncoder().encode(real)];
  return a.byteLength === b.byteLength && crypto.subtle.timingSafeEqual(a, b);
}

const unhex = (s: string) => Uint8Array.from(s.match(/../g) ?? [], (b) => parseInt(b, 16));
const pageAt = (owner: unknown, name: unknown) => `page/${owner}/${name}`;
const seenAt = (room: unknown) => `seen/${room}`;
const offerAt = (room: unknown) => `offer/${room}`;
const now = () => Date.now() / 1000;

/** Signed by the owner it names, so the hub token alone does not let anyone replace another server's pages. */
async function isReal(p: Page): Promise<boolean> {
  if (!ROOM.test(p.owner) || !ROOM.test(p.name) || !/^[0-9a-f]{128}$/i.test(p.sig) || !Number.isSafeInteger(p.seq)) return false;
  const text = new TextEncoder().encode(`plexar-remote/page/1\n${p.owner}\n${p.name}\n${p.seq}\n${p.data}`);
  const key = await crypto.subtle.importKey("raw", unhex(p.owner), { name: "Ed25519" }, false, ["verify"]);
  return crypto.subtle.verify("Ed25519", key, unhex(p.sig), text);
}

// shortcut: one object serves the whole hub and scans its sockets. Split it by room past a few thousand machines.
export class Hub extends DurableObject<Env> {
  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    // Answered without waking the object, so waiting agents cost nothing.
    ctx.setWebSocketAutoResponse(new WebSocketRequestResponsePair("ping", "pong"));
  }

  async fetch(): Promise<Response> {
    if (this.ctx.getWebSockets().length >= MAX_SOCKETS) return new Response("full", { status: 503 });
    const { 0: client, 1: server } = new WebSocketPair();
    const id = crypto.randomUUID();
    this.ctx.acceptWebSocket(server, [id]);
    server.serializeAttachment({ id, since: Date.now() } satisfies Info);
    await this.sweepLater();
    return new Response(null, { status: 101, webSocket: client });
  }

  async webSocketMessage(ws: WebSocket, msg: string | ArrayBuffer): Promise<void> {
    const me = info(ws);
    if (me.peer) {
      if (typeof msg === "string" || msg.byteLength > MAX_FRAME) return this.end(ws);
      const [peer] = this.ctx.getWebSockets(me.peer);
      if (peer?.readyState !== WebSocket.OPEN) return this.end(ws);
      if (me.silent) ws.serializeAttachment({ ...me, silent: undefined } satisfies Info);
      return peer.send(msg);
    }
    if (me.room || typeof msg !== "string" || msg.length > MAX_HELLO) return this.end(ws);
    let hello: Record<string, unknown> | null;
    try {
      hello = JSON.parse(msg);
    } catch {
      return this.end(ws);
    }
    if (typeof hello?.wait === "string" && ROOM.test(hello.wait)) {
      // A newer socket replaces the old one, so a reconnect is not blocked by a dead connection.
      const stranger = !(await this.ctx.storage.get(seenAt(hello.wait)));
      const waiting = this.waiting();
      if (stranger && !waiting.has(hello.wait) && [...waiting.values()].filter((w) => info(w).stranger).length >= MAX_STRANGERS) return this.end(ws);
      waiting.get(hello.wait)?.close(1000, "replaced");
      ws.serializeAttachment({ id: me.id, since: Date.now(), room: hello.wait, agent: hello.wait, stranger } satisfies Info);
      return this.touch(hello.wait);
    }
    // These need no token. A page is sealed, and an invitation's room is known only to its link.
    if (hello?.get) {
      const { owner, name } = hello.get as Page;
      // A helper's app has no other contact without a token.
      await this.touch(name, now(), 300);
      return this.answer(ws, { page: (await this.ctx.storage.get(pageAt(owner, name))) ?? null });
    }
    if (hello?.open) {
      const offer = await this.ctx.storage.get<Offer>(offerAt(hello.open));
      // Links from before 0.11 have their keys in `data`, which anyone could read again.
      return this.answer(ws, { data: offer?.keys && offer.expires > now() ? offer.data : null });
    }
    if (hello?.take) {
      const at = offerAt(hello.take);
      // Read and removed as one step, so two people with the same link never both get the keys.
      const offer = await this.ctx.storage.transaction(async (all) => {
        const found = await all.get<Offer>(at);
        if (found) await all.delete(at);
        return found;
      });
      return this.answer(ws, { keys: offer && offer.expires > now() ? (offer.keys ?? null) : null });
    }
    if (!sameToken(hello?.token, this.env.HUB_TOKEN!)) return this.answer(ws, { error: "wrong hub token" });
    const waiting = this.waiting();
    if (Array.isArray(hello?.online)) {
      const seen = await Promise.all(hello.online.map((r) => this.ctx.storage.get<Seen>(seenAt(r))));
      return this.answer(ws, { online: hello.online.map((r) => waiting.has(r)), seen: seen.map((s) => s ?? null) });
    }
    if (Array.isArray(hello?.put)) return this.answer(ws, await this.put(hello.put));
    if (hello?.offer) return this.answer(ws, await this.offer(hello.offer as Offer));
    const agent = waiting.get(hello?.connect as string);
    if (!agent) return this.answer(ws, { error: "that machine is offline, or the code is wrong or expired" });
    const [since, other] = [Date.now(), info(agent)];
    agent.serializeAttachment({ id: other.id, since, peer: me.id, agent: other.agent } satisfies Info);
    ws.serializeAttachment({ id: me.id, since, peer: other.id, silent: true } satisfies Info);
    ws.send(JSON.stringify({ ok: true }));
    await this.sweepLater();
  }

  private async put(pages: Page[]): Promise<object> {
    if (!(await Promise.all(pages.map(isReal))).every(Boolean)) return { error: "the list is damaged" };
    const refused = { error: "the hub has a newer list" };
    return this.ctx.storage.transaction(async (all) => {
      for (const p of pages) {
        const old = await all.get<Page>(pageAt(p.owner, p.name));
        if (old && old.seq >= p.seq) {
          all.rollback();
          return refused;
        }
        await all.put(pageAt(p.owner, p.name), p);
        if (!old) await all.put(seenAt(p.name), { first: 0, last: 0 } satisfies Seen);
      }
      return { ok: true };
    });
  }

  private async offer(offer: Offer): Promise<object> {
    if (!ROOM.test(offer.room) || typeof offer.data !== "string" || typeof offer.keys !== "string") return { error: "the invitation is damaged" };
    for (const [at, old] of await this.ctx.storage.list<Offer>({ prefix: "offer/" })) {
      if (old.expires <= now()) await this.ctx.storage.delete(at);
    }
    await this.ctx.storage.put(offerAt(offer.room), offer);
    return { ok: true };
  }

  /** `every` skips the write when the last one is that recent. Strangers' rooms are not kept. */
  private async touch(room: string, at = now(), every = 0): Promise<void> {
    const old = await this.ctx.storage.get<Seen>(seenAt(room));
    if (!old || (old.first && at - old.last <= every)) return;
    await this.ctx.storage.put(seenAt(room), { first: old.first || Math.round(at), last: Math.round(at) } satisfies Seen);
  }

  async webSocketClose(ws: WebSocket): Promise<void> {
    const { agent } = info(ws);
    this.end(ws);
    if (agent) await this.touch(agent);
  }

  webSocketError(ws: WebSocket): Promise<void> {
    return this.webSocketClose(ws);
  }

  async alarm(): Promise<void> {
    const now = Date.now();
    let busy = false;
    for (const ws of this.ctx.getWebSockets()) {
      const { room, peer, since, silent } = info(ws);
      if (room || ws.readyState !== WebSocket.OPEN) continue;
      if (now - since > (peer && !silent ? SESSION_MS : HELLO_MS)) this.end(ws);
      else busy = true;
    }
    if (busy) await this.sweepLater();
  }

  /** Agents ready to be connected to, by room. Closes those that stopped pinging, such as a PC that lost power. */
  private waiting(): Map<string, WebSocket> {
    const found = new Map<string, WebSocket>();
    for (const ws of this.ctx.getWebSockets()) {
      const { room, since } = info(ws);
      if (!room || ws.readyState !== WebSocket.OPEN) continue;
      const seen = Math.max(since, this.ctx.getWebSocketAutoResponseTimestamp(ws)?.getTime() ?? 0);
      if (Date.now() - seen > DEAD_MS) {
        // From here on its closing says nothing about when it was last there.
        ws.serializeAttachment({ ...info(ws), room: undefined, agent: undefined } satisfies Info);
        ws.close(1001, "silent");
        void this.touch(room, seen / 1000);
      }
      else found.set(room, ws);
    }
    return found;
  }

  private answer(ws: WebSocket, reply: unknown): void {
    ws.send(JSON.stringify(reply));
    ws.close(1000);
  }

  /** Closes a connection and the one at the other end of its session. */
  private end(ws: WebSocket): void {
    const { peer } = info(ws);
    for (const s of [ws, ...(peer ? this.ctx.getWebSockets(peer) : [])]) {
      if (s.readyState === WebSocket.OPEN) s.close(1000);
    }
  }

  private async sweepLater(): Promise<void> {
    if ((await this.ctx.storage.getAlarm()) === null) await this.ctx.storage.setAlarm(Date.now() + SWEEP_MS);
  }
}

export default {
  async fetch(req: Request, env: Env): Promise<Response> {
    const { pathname } = new URL(req.url);
    if ((env.HUB_TOKEN ?? "").length < 32) return new Response("HUB_TOKEN is missing or too short", { status: 503 });
    if (pathname === "/health") return new Response("ok");
    // Passed through instead of redirected, so the page behind a join link may name the file.
    // The second name is for websites: the browser saves the file under it, and it always means the newest version.
    if (pathname === "/download" || pathname === "/PlexarRemoteSetup.exe") return fetch(latest.platforms["windows-x86_64"].url);
    if (pathname !== "/ws") return new Response("not found", { status: 404 });
    if (req.headers.get("Upgrade")?.toLowerCase() !== "websocket") return new Response("upgrade required", { status: 426 });
    const key = req.headers.get("CF-Connecting-IP") ?? "local";
    if (!(await env.LIMIT.limit({ key })).success) return new Response("too many connections", { status: 429 });
    return env.HUB.get(env.HUB.idFromName("hub")).fetch(req);
  },
};
