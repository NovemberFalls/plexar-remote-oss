// A window showing one monitor of another computer. The agent's side is agent/src/screen.rs.
import { Channel, invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { startRail, type RailInfo } from "./rail";
import "./styles.css";

interface Monitor { id: string; x: number; y: number; width: number; height: number; primary: boolean }
interface Info extends RailInfo {
  /** What the agent can do beyond pictures and input. Older agents send none. */
  features?: string[];
  level?: string;
  clip?: string;
  sound?: { rate: number; channels: number };
  sound_error?: string;
  monitors?: Monitor[];
  watching?: string;
  width?: number;
  height?: number;
  cursor?: string;
  blocked?: true;
  problem?: string;
  error?: string;
  /** The agent answers pings. Older agents end the connection on one. */
  ping?: true;
  pong?: number;
  /** Pictures and input no longer go through the hub. */
  path?: "direct";
}

const KEY_PICTURE = 2;
const SOUND = 3;
const FILE_DATA = 4;
const $ = <T extends HTMLElement>(id: string) => document.getElementById(id) as T;
const canvas = $<HTMLCanvasElement>("picture");
const paint = canvas.getContext("2d", { alpha: false, desynchronized: true })!;
const map = $("map");
const note = $("note");
const sharp = $<HTMLInputElement>("sharp");
const everyMonitor = $<HTMLButtonElement>("all");
const popOut = $<HTMLButtonElement>("pop");
const controlBox = $<HTMLInputElement>("control");

/** Whether this window may send input. A convenience for the helper, not a permission. */
let control = true;
let features = new Set<string>();

const say = (text: string) => { note.textContent = text; note.hidden = text === ""; };
const maxSide = () => (sharp.checked ? 3840 : 1920);

// ---- to the other computer ----

type Event = { t: string } & Record<string, unknown>;
let queue: Event[] = [];
let sending = false;

/** One call at a time keeps the order. Mouse moves that pile up meanwhile collapse into the latest. */
async function send(e: Event) {
  if (!control && ["move", "button", "wheel", "key", "char"].includes(e.t)) return;
  if (e.t === "move" && queue.at(-1)?.t === "move") queue.pop();
  queue.push(e);
  if (sending) return;
  sending = true;
  while (queue.length) {
    const events = queue;
    queue = [];
    // Fails only between connections, when there is nobody to send to.
    await invoke("screen_send", { events }).catch(() => {});
  }
  sending = false;
}

// ---- pictures ----

let decoder: VideoDecoder | undefined;
let format = "";
let owed = 0;

/** Tells the agent it may send more, unless this computer is falling behind. */
function answer() {
  if (owed > 0 && (decoder?.decodeQueueSize ?? 0) <= 3) {
    for (; owed > 0; owed--) void send({ t: "shown" });
  }
}

/** The codec name comes from the stream's own header: profile, limits and level follow the byte 0x67. */
function codecOf(data: Uint8Array) {
  for (let i = 0; i + 7 < data.length; i++) {
    if (data[i] === 0 && data[i + 1] === 0 && data[i + 2] === 1 && (data[i + 3] & 31) === 7) {
      return "avc1." + [...data.subarray(i + 4, i + 7)].map((b) => b.toString(16).padStart(2, "0")).join("");
    }
  }
  return "";
}

function startDecoder(codec: string) {
  if (decoder && decoder.state !== "closed") decoder.close();
  format = codec;
  decoder = new VideoDecoder({
    output: (frame) => {
      if (canvas.width !== frame.displayWidth || canvas.height !== frame.displayHeight) {
        canvas.width = frame.displayWidth;
        canvas.height = frame.displayHeight;
      }
      paint.drawImage(frame, 0, 0);
      frame.close();
      seen.frames++;
      canvas.dataset.shown = String(Number(canvas.dataset.shown ?? 0) + 1);
    },
    error: () => {
      format = "";
      answer();
      void send({ t: "refresh" });
    },
  });
  decoder.ondequeue = answer;
  decoder.configure({
    codec,
    optimizeForLatency: true,
    colorSpace: { primaries: "bt709", transfer: "bt709", matrix: "bt709", fullRange: false },
  });
}

let clock = 0;
function picture(data: Uint8Array, key: boolean) {
  owed++;
  seen.bytes += data.length;
  if (key) {
    const codec = codecOf(data);
    if (codec && codec !== format) startDecoder(codec);
  }
  if (format && decoder?.state === "configured") {
    decoder.decode(new EncodedVideoChunk({ type: key ? "key" : "delta", timestamp: (clock += 33_333), data }));
  }
  answer();
}

// ---- stats ----

const stats = $("stats");
const showStats = $<HTMLInputElement>("showstats");
const seen = { frames: 0, bytes: 0 };
let pings = false;
let rtt: number | undefined;
let path = "hub";
showStats.checked = localStorage.getItem("stats") === "on";
stats.hidden = !showStats.checked;
showStats.onchange = () => {
  localStorage.setItem("stats", showStats.checked ? "on" : "off");
  stats.hidden = !showStats.checked;
  canvas.focus();
};
setInterval(() => {
  if (showStats.checked) {
    const ms = rtt === undefined ? (pings ? "…" : "n/a (older agent)") : `${Math.round(rtt)} ms`;
    stats.textContent = `${ms} via ${path} · ${seen.frames} fps · ${(seen.bytes * 8 / 1e6).toFixed(1)} Mbit/s · ${canvas.width}×${canvas.height}`;
    if (pings) void send({ t: "ping", at: performance.now() });
  }
  seen.frames = seen.bytes = 0;
}, 1000);

$("tools").onclick = () => void invoke("screen_tools");

// ---- monitors ----

let monitors: Monitor[] = [];
let watching: string | null = null;

function drawMap() {
  const left = Math.min(...monitors.map((m) => m.x));
  const top = Math.min(...monitors.map((m) => m.y));
  const width = Math.max(...monitors.map((m) => m.x + m.width)) - left;
  const height = Math.max(...monitors.map((m) => m.y + m.height)) - top;
  const scale = Math.min(40 / height, 260 / width);
  map.style.width = `${width * scale}px`;
  map.style.height = `${height * scale}px`;
  map.replaceChildren(...monitors.map((m, i) => {
    const b = document.createElement("button");
    b.type = "button";
    b.textContent = String(i + 1);
    b.title = `Monitor ${i + 1}${m.primary ? " (main)" : ""}, ${m.width} x ${m.height}. Ctrl+click opens it in its own window.`;
    b.setAttribute("aria-label", `Monitor ${i + 1}`);
    b.setAttribute("aria-pressed", String(m.id === watching));
    Object.assign(b.style, {
      left: `${(m.x - left) * scale}px`, top: `${(m.y - top) * scale}px`,
      width: `${m.width * scale - 2}px`, height: `${m.height * scale - 2}px`,
    });
    b.onclick = (e) => {
      if (e.ctrlKey) void invoke("screen_another", { monitor: m.id });
      else void send({ t: "watch", monitor: m.id, max_side: maxSide() });
      canvas.focus();
    };
    return b;
  }));
  map.hidden = monitors.length < 2;
  everyMonitor.hidden = monitors.length < 2;
  popOut.hidden = monitors.length < 2;
}

/** Gives the monitor shown here its own window, and moves this window on to the next one. */
popOut.onclick = async () => {
  const i = monitors.findIndex((m) => m.id === watching);
  await invoke("screen_another", { monitor: monitors[i].id });
  void send({ t: "watch", monitor: monitors[(i + 1) % monitors.length].id, max_side: maxSide() });
};
everyMonitor.onclick = async () => {
  for (const m of monitors) if (m.id !== watching) await invoke("screen_another", { monitor: m.id });
};
sharp.onchange = () => { void send({ t: "watch", monitor: watching, max_side: maxSide() }); canvas.focus(); };

// ---- connection ----

/** Returns true when trying again makes no sense. */
function onInfo(i: Info) {
  if (i.error || i.problem) { say((i.error ?? i.problem)!); return i.error !== undefined; }
  if (i.blocked) say("Windows is showing its lock screen or an administrator prompt there. Someone at that computer has to answer it, unless administrator access is turned on there. The picture returns by itself.");
  if (i.cursor) canvas.style.cursor = control ? i.cursor : "default";
  if (i.ping) pings = true;
  if (i.path) path = i.path;
  if (i.pong !== undefined) rtt = performance.now() - i.pong;
  if (i.clip !== undefined) { remoteClip = i.clip; takeClipboard(); }
  if (i.sound_error) { soundBox.checked = false; stopSound(); say(i.sound_error); }
  if (i.monitors) {
    features = new Set(i.features ?? []);
    if (i.ping) features.add("ping");
    if (i.level === "view" && !controlBox.disabled) {
      controlBox.disabled = true;
      controlBox.checked = false;
      controlBox.dispatchEvent(new Event("change"));
    }
    applyFeatures();
    if (soundBox.checked) void send({ t: "sound", on: true });
    say("");
    monitors = i.monitors;
    watching = i.watching!;
    drawMap();
    void invoke("screen_shows", { monitor: monitors.findIndex((m) => m.id === watching) + 1 });
  }
  rail?.info(i);
  return false;
}

async function connect() {
  for (let refused = false; !refused;) {
    say("Connecting… Someone at that computer may have to allow it first.");
    owed = 0;
    format = "";
    pings = false;
    rtt = undefined;
    path = "hub";
    rail?.reconnected();
    const channel = new Channel<ArrayBuffer>();
    channel.onmessage = (message) => {
      const data = new Uint8Array(message);
      const text = () => new TextDecoder().decode(data[0] === 0 ? data.subarray(1) : data);
      // An older agent, or one that refused, answers with plain JSON.
      if (data[0] === 0 || data[0] === 0x7b) refused = onInfo(JSON.parse(text()) as Info) || refused;
      else if (data[0] === SOUND) play(data.subarray(1));
      else if (data[0] === FILE_DATA) rail?.fileData(data);
      else picture(data.subarray(1), data[0] === KEY_PICTURE);
    };
    const reason = await invoke("screen_start", { to: channel, monitor: watching, maxSide: maxSide() })
      .then(() => "The connection ended.", String);
    if (refused) return;
    say(`${reason.replace(/\.?$/, ".")} Trying again…`);
    await new Promise((r) => setTimeout(r, 3000));
  }
}

// ---- mouse and keyboard ----

const at = (e: MouseEvent) => {
  const r = canvas.getBoundingClientRect();
  return { t: "move", x: (e.clientX - r.left) / r.width, y: (e.clientY - r.top) / r.height };
};
// Bits in `buttons` for each `button`: left, middle, right, back, forward.
const BIT = [1, 4, 2, 8, 16];
const press = (e: PointerEvent) => {
  void send(at(e));
  void send({ t: "button", button: e.button, down: (e.buttons & BIT[e.button]) !== 0 });
};
// A second button pressed while one is held arrives as a move with `button` set, not as pointerdown.
canvas.onpointermove = (e) => { if (e.button >= 0 && e.button < BIT.length) press(e); else void send(at(e)); };
// Cancelling pointerdown also stops mousedown and mouseup, so buttons are read from pointer events only.
canvas.onpointerdown = (e) => {
  e.preventDefault();
  canvas.focus();
  // Keeps a drag going when it leaves the picture.
  canvas.setPointerCapture(e.pointerId);
  if (e.button < BIT.length) press(e);
};
canvas.onpointerup = (e) => { if (e.button < BIT.length) press(e); };
canvas.oncontextmenu = (e) => e.preventDefault();
canvas.addEventListener("wheel", (e) => {
  e.preventDefault();
  // Browsers count 100 pixels per notch and downwards; Windows counts 120 and upwards.
  const steps = (v: number) => Math.round(v * (e.deltaMode === 1 ? 40 : 1.2));
  void send({ t: "wheel", x: steps(e.deltaX), y: -steps(e.deltaY) });
}, { passive: false });

/** Positions on a standard keyboard (scan code set 1). The second list needs the "extended" mark. */
const KEYS: Record<string, number> = {
  Escape: 0x01, Minus: 0x0c, Equal: 0x0d, Backspace: 0x0e, Tab: 0x0f, BracketLeft: 0x1a, BracketRight: 0x1b, Enter: 0x1c,
  ControlLeft: 0x1d, Semicolon: 0x27, Quote: 0x28, Backquote: 0x29, ShiftLeft: 0x2a, Backslash: 0x2b, Comma: 0x33,
  Period: 0x34, Slash: 0x35, ShiftRight: 0x36, NumpadMultiply: 0x37, AltLeft: 0x38, Space: 0x39, CapsLock: 0x3a,
  ScrollLock: 0x46, Numpad7: 0x47, Numpad8: 0x48, Numpad9: 0x49, NumpadSubtract: 0x4a, Numpad4: 0x4b, Numpad5: 0x4c,
  Numpad6: 0x4d, NumpadAdd: 0x4e, Numpad1: 0x4f, Numpad2: 0x50, Numpad3: 0x51, Numpad0: 0x52, NumpadDecimal: 0x53,
  IntlBackslash: 0x56, F11: 0x57, F12: 0x58, IntlRo: 0x73, IntlYen: 0x7d,
};
["QWERTYUIOP", "ASDFGHJKL", "ZXCVBNM"].forEach((row, r) =>
  [...row].forEach((c, i) => { KEYS[`Key${c}`] = [0x10, 0x1e, 0x2c][r] + i; }));
[..."1234567890"].forEach((c, i) => { KEYS[`Digit${c}`] = 0x02 + i; });
for (let i = 1; i <= 10; i++) KEYS[`F${i}`] = 0x3a + i;
for (let i = 13; i <= 23; i++) KEYS[`F${i}`] = 0x57 + i;
const EXTENDED: Record<string, number> = {
  NumpadEnter: 0x1c, ControlRight: 0x1d, NumpadDivide: 0x35, PrintScreen: 0x37, AltRight: 0x38, NumLock: 0x45, Home: 0x47,
  ArrowUp: 0x48, PageUp: 0x49, ArrowLeft: 0x4b, ArrowRight: 0x4d, End: 0x4f, ArrowDown: 0x50, PageDown: 0x51, Insert: 0x52,
  Delete: 0x53, MetaLeft: 0x5b, MetaRight: 0x5c, ContextMenu: 0x5d, AudioVolumeMute: 0x20, AudioVolumeDown: 0x2e,
  AudioVolumeUp: 0x30,
};

function key(code: string, down: boolean) {
  const extended = code in EXTENDED;
  const scan = extended ? EXTENDED[code] : KEYS[code];
  if (scan !== undefined) void send({ t: "key", scan, extended, down });
}
// Dictation tools and on-screen keyboards type characters without a key: `code` is empty and only keypress has the character.
canvas.onkeydown = (e) => { if (e.code) { e.preventDefault(); key(e.code, true); } };
canvas.onkeypress = (e) => { e.preventDefault(); if (e.charCode && features.has("char")) void send({ t: "char", unit: e.charCode }); };
canvas.onkeyup = (e) => { e.preventDefault(); key(e.code, false); };
const letGo = () => void send({ t: "let_go" });
canvas.onblur = () => { letGo(); capture(); };
canvas.onfocus = () => capture();
addEventListener("blur", letGo);
addEventListener("focus", () => {
  if (!document.getElementById("rail")!.contains(document.activeElement)) canvas.focus();
  takeClipboard();
  void shareClipboard();
});

/** Combinations that this computer's own Windows would otherwise keep for itself. */
const combos = $<HTMLSelectElement>("keys");
combos.onchange = () => {
  const codes = combos.value.split("+");
  const sas = combos.value === "sas";
  combos.selectedIndex = 0;
  if (sas) { void send({ t: "sas" }); canvas.focus(); return; }
  for (const c of codes) key(c, true);
  for (const c of codes.reverse()) key(c, false);
  canvas.focus();
};

// ---- every key goes there, Windows keys and Alt+Tab included: in full screen, or with "All keys" on ----

const allKeys = $<HTMLInputElement>("allkeys");
allKeys.checked = localStorage.getItem("allkeys") === "on";
/** Outside full screen only while the picture has focus, so typing in the side panel stays here. */
function capture() {
  const whole = document.documentElement.classList.contains("fullscreen");
  void invoke("screen_immersive", { on: control && (whole || allKeys.checked && document.activeElement === canvas) });
}
allKeys.onchange = () => {
  localStorage.setItem("allkeys", allKeys.checked ? "on" : "off");
  if (allKeys.checked) brieflySay("Alt+Tab, the Windows key and other shortcuts now work on the other computer. Ctrl+Alt+Shift+F turns this off.");
  canvas.focus();
  capture();
};
function brieflySay(text: string) {
  say(text);
  setTimeout(() => { if (note.textContent === text) say(""); }, 4000);
}

const full = $("full");
const held = new Set<number>();
async function fullScreen(on: boolean) {
  document.documentElement.classList.toggle("fullscreen", on);
  held.clear();
  letGo();
  capture();
  await invoke("screen_fullscreen", { on });
  full.textContent = on ? "Leave full screen" : "Full screen";
  if (on && control) brieflySay("All keys now go to the other computer. Ctrl+Alt+Shift+F leaves full screen.");
  canvas.focus();
}
full.onclick = () => void fullScreen(!document.documentElement.classList.contains("fullscreen"));
// Scan codes: Ctrl, Alt, Shift, F.
const LEAVE = [0x1d, 0x38, 0x2a, 0x21];
void listen<{ scan: number; extended: boolean; down: boolean }>("key", ({ payload: k }) => {
  if (k.down) held.add(k.scan); else held.delete(k.scan);
  if (k.down && LEAVE.every((s) => held.has(s))) {
    if (document.documentElement.classList.contains("fullscreen")) return void fullScreen(false);
    held.clear();
    letGo();
    allKeys.click();
    return;
  }
  void send({ t: "key", ...k });
});

// ---- take control, clipboard and sound ----

let lastClip = "";
/** Text from the other computer's clipboard not yet put on this one. */
let remoteClip: string | undefined;
const clipBox = $<HTMLInputElement>("clipsync");
/** Off until the helper turns it on: either way, clipboard text can carry passwords or a command to paste. */
const syncing = () => control && clipBox.checked && features.has("clip");
/** Only while this window is in front, so the other side cannot swap the helper's clipboard behind their back. */
function takeClipboard() {
  if (remoteClip === undefined || !syncing() || !document.hasFocus()) return;
  lastClip = remoteClip;
  remoteClip = undefined;
  void invoke("clip_set", { text: lastClip }).catch(() => {});
}
/** Sends this computer's clipboard text to the other one when it changed since last time. */
async function shareClipboard() {
  if (!syncing() || !document.hasFocus()) return;
  const text = await invoke<string | null>("clip_get").catch(() => null);
  if (text && text !== lastClip && new TextEncoder().encode(text).length <= 1 << 20) {
    lastClip = text;
    void send({ t: "clip", text });
  }
}

const soundBox = $<HTMLInputElement>("sound");
let audio: AudioContext | undefined;
let playAt = 0;
function stopSound() {
  void audio?.close();
  audio = undefined;
  void send({ t: "sound", on: false });
}
soundBox.onchange = () => {
  if (soundBox.checked) {
    audio = new AudioContext({ sampleRate: 48000 });
    playAt = 0;
    void send({ t: "sound", on: true });
  } else stopSound();
  canvas.focus();
};
/** 20 ms of 16-bit stereo, played after a jitter buffer of about 80 ms. A packet more than 300 ms late is dropped. */
function play(pcm: Uint8Array) {
  if (!audio || pcm.length < 4) return;
  const samples = new Int16Array(pcm.slice().buffer, 0, pcm.length >> 1);
  const frames = samples.length >> 1;
  const now = audio.currentTime;
  if (playAt < now) playAt = now + 0.08;
  if (playAt - now > 0.3) return;
  const buffer = audio.createBuffer(2, frames, 48000);
  for (let c = 0; c < 2; c++) {
    const out = buffer.getChannelData(c);
    for (let i = 0; i < frames; i++) out[i] = samples[i * 2 + c] / 32768;
  }
  const source = audio.createBufferSource();
  source.buffer = buffer;
  source.connect(audio.destination);
  source.start(playAt);
  playAt += frames / 48000;
}

function applyFeatures() {
  $("soundbox").hidden = !features.has("sound");
  $("clipbox").hidden = !control || !features.has("clip");
  $("sas").hidden = !features.has("sas");
  rail?.features();
}
function applyControl() {
  controlBox.checked = control;
  combos.disabled = !control;
  $("allbox").hidden = !control;
  canvas.style.cursor = control ? "" : "default";
  $("clipbox").hidden = !control || !features.has("clip");
  letGo();
}
clipBox.onchange = () => {
  takeClipboard();
  void shareClipboard();
  canvas.focus();
};
controlBox.onchange = () => {
  control = controlBox.checked;
  applyControl();
  capture();
  void shareClipboard();
  canvas.focus();
};

let rail: ReturnType<typeof startRail> | undefined;
document.documentElement.dataset.theme = localStorage.getItem("theme") ?? "dark";
void invoke<{ control: boolean; target: string; name: string }>("screen_mode").then((mode) => {
  control = mode.control;
  canvas.setAttribute("aria-label", `Screen of ${mode.name}`);
  applyControl();
  rail = startRail({
    target: mode.target,
    name: mode.name,
    send: (events) => invoke("screen_send", { events: [events] }),
    features: () => features,
  });
  canvas.focus();
  void connect();
});
