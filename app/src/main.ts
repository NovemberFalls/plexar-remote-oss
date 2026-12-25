import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import "./styles.css";

interface Managed { hub: string; by: string | null; admin: boolean }
/** This app's right to control others. The server decides who else has one. */
interface Helping { name: string; server: boolean; by: string | null }
interface AppState {
  version: string;
  support_only: boolean;
  hub: string | null;
  /** A newer version, waiting. */
  update: string | null;
  helper: Helping | null;
  managed: Managed | null;
  /** The code in the name of the installer that put this app here. */
  invite: string | null;
  mcp: [script: string, program: string];
}
interface About { name: string; user: string; kind: string; group: string; location: string; ask: boolean }
/** Times are in seconds, 0 for never or unknown. Only the server gets the last three. */
interface Device extends About {
  level: Level; online: boolean; this_computer: boolean; first_seen: number; last_seen: number;
  id?: string; created?: number; invited_until?: number;
}
type Level = "view" | "control" | "full" | "admin";
interface Reach { level: Level; all: boolean; groups: string[]; devices: string[] }
interface Person { key: string; name: string; reach: Reach; created: number; first_seen: number; last_seen: number }
interface Link { link: string; code: string; days: number }
interface Invite { by: string; about: About | null; managed: boolean; helper: boolean }
interface Program { pid: number; name: string; memory_mib: number; not_responding: boolean }
interface RunResult { exit_code: number | null; timed_out: boolean; stdout: string; stderr: string; truncated: boolean }
interface Report { findings: { severity: string; message: string }[]; facts: unknown }
/** Times are in seconds. `up` is null until the device was heard from, or failed often enough. */
interface Watched { id: string; name: string; address: string; up: boolean | null; since: number; ping_ms: number | null; link: Wire | null; via: string | null; elsewhere: boolean }
type Wire = "cable" | "wifi";
/** Missing from agents before 0.10, null while the computer is on no network. */
interface Place { address: string; link: Wire | null; router: string | null; router_mac: string | null }
interface Happening { time: number; kind: "up" | "down" | "called" | "failed"; device: string; text: string }
interface Target { id: string; name: string; address: string; every_secs: number; misses: number; link?: Wire; via?: string }
interface Action {
  name: string; when: string; all: boolean; devices: string[]; method: string; url: string; headers: [string, string][]; body: string;
}
interface Plan { devices: Target[]; actions: Action[] }
interface Found { address: string; name: string | null; mac: string; router: boolean; answers_ping: boolean; ping_ms: number | null }
interface SupportEvent {
  ready?: true;
  ended?: true;
  problem?: string;
  unix_time?: number;
  request?: { op: string; check?: string; shell?: string; command?: string; name?: string; pid?: number };
}

// ---- small DOM helpers. Text from other machines only ever becomes text nodes, never HTML. ----

type Child = Node | string | null | false;

function h<K extends keyof HTMLElementTagNameMap>(tag: K, cls = "", ...kids: Child[]): HTMLElementTagNameMap[K] {
  const e = document.createElement(tag);
  if (cls) e.className = cls;
  e.append(...kids.filter((k) => k !== null && k !== false));
  return e;
}

const ICONS = {
  mark: '<rect x="3" y="4" width="18" height="12" rx="2.5"/><path d="M9 20h6M12 16v4M8 11.5a5.6 5.6 0 0 1 8 0M10.6 13.4a2 2 0 0 1 2.8 0"/>',
  computers: '<rect x="3" y="4" width="18" height="12" rx="2"/><path d="M8 20h8M12 16v4"/>',
  code: '<circle cx="8" cy="15" r="4"/><path d="m10.8 12.2 8.2-8.2M16 7l3 3M14 9l2 2"/>',
  help: '<circle cx="12" cy="12" r="9"/><path d="M9.5 9.5a2.5 2.5 0 1 1 3.5 2.3c-.6.3-1 .9-1 1.6V14M12 17h.01"/>',
  managed: '<path d="M12 3 4 6v6c0 4.5 3.2 8 8 9 4.8-1 8-4.5 8-9V6z"/><path d="m9 12 2 2 4-4"/>',
  ai: '<path d="M9 7V3M15 7V3M7 7h10v4a5 5 0 0 1-10 0zM12 16v5"/>',
  join: '<path d="M10 14a4 4 0 0 0 6 .4l3-3a4 4 0 0 0-5.7-5.7l-1.2 1.2M14 10a4 4 0 0 0-6-.4l-3 3a4 4 0 0 0 5.7 5.7l1.2-1.2"/>',
  network: '<rect x="9" y="3" width="6" height="5" rx="1.5"/><rect x="3" y="16" width="6" height="5" rx="1.5"/><rect x="15" y="16" width="6" height="5" rx="1.5"/><path d="M12 8v4M6 16v-4h12v4"/>',
  people: '<circle cx="9" cy="8" r="3.5"/><path d="M2.5 20a6.5 6.5 0 0 1 13 0M16 4.8a3.5 3.5 0 0 1 0 6.4M18 14.2a6.5 6.5 0 0 1 3.5 5.8"/>',
  settings: '<path d="M4 7h10M18 7h2M4 17h2M10 17h10"/><circle cx="16" cy="7" r="2"/><circle cx="8" cy="17" r="2"/>',
  theme: '<circle cx="12" cy="12" r="4"/><path d="M12 2v2M12 20v2M2 12h2M20 12h2M4.9 4.9l1.4 1.4M17.7 17.7l1.4 1.4M4.9 19.1l1.4-1.4M17.7 6.3l1.4-1.4"/>',
  collapse: '<rect x="3" y="4" width="18" height="16" rx="3"/><path d="M9 4v16"/>',
};

function icon(name: keyof typeof ICONS) {
  const t = document.createElement("template");
  t.innerHTML = `<svg class="ico" viewBox="0 0 24 24" aria-hidden="true">${ICONS[name]}</svg>`;
  return t.content.firstElementChild!;
}

const plain = (e: unknown) => String(e instanceof Error ? e.message : e);

const toastEl = document.getElementById("toast")!;
let toastTimer: number | undefined;
function toast(message: string) {
  toastEl.textContent = message;
  toastEl.classList.add("show");
  clearTimeout(toastTimer);
  toastTimer = window.setTimeout(() => toastEl.classList.remove("show"), 3500);
}

/** Disabled while its work runs. A failure is shown as a toast unless the work handles it. */
function button(label: string, cls: string, work: () => unknown, of?: string) {
  const b = h("button", `btn ${cls}`, label);
  if (of) b.setAttribute("aria-label", `${label} ${of}`);
  b.type = "button";
  b.onclick = async () => {
    b.disabled = true;
    try { await work(); } catch (e) { toast(plain(e)); } finally { b.disabled = false; }
  };
  return b;
}

/** The first click asks, the second acts. */
function confirmButton(label: string, ask: string, work: () => unknown) {
  let armed: number | undefined;
  const reset = () => { clearTimeout(armed); armed = undefined; b.textContent = label; };
  const b = button(label, "danger", async () => {
    if (armed === undefined) {
      b.textContent = ask;
      armed = window.setTimeout(reset, 5000);
      return;
    }
    reset();
    await work();
  });
  return b;
}

const copyButton = (value: string) =>
  button("Copy", "", async () => { await navigator.clipboard.writeText(value); toast("Copied"); });

const copyBox = (value: string) => h("div", "copybox", h("code", "", value), copyButton(value));

function field(label: string, hint: string, control: HTMLInputElement | HTMLTextAreaElement, set: Partial<HTMLInputElement> = {}) {
  Object.assign(control, { spellcheck: false, autocomplete: "off" }, set);
  return h("label", "field", h("span", "", label), control, hint ? h("span", "hint", hint) : null);
}

function form(submit: string, fields: HTMLElement[], work: () => Promise<unknown>) {
  const error = h("p", "error");
  error.setAttribute("role", "alert");
  const b = h("button", "btn primary", submit);
  const f = h("form", "form", ...fields, error, h("div", "row", b));
  f.onsubmit = async (ev) => {
    ev.preventDefault();
    b.disabled = true;
    error.textContent = "";
    try { await work(); } catch (e) { error.textContent = plain(e); } finally { b.disabled = false; }
  };
  return f;
}

const card = (title: string, ...kids: Child[]) => h("section", "card", h("h2", "", title), ...kids);
const p = (text: string, cls = "muted") => h("p", cls, text);

// ---- shell ----

let app!: AppState;
const refresh = async () => { app = await invoke<AppState>("state"); };
const isServer = () => app.helper?.server === true;

type Page = "computers" | "network" | "people" | "code" | "join" | "help" | "managed" | "ai" | "settings";
const PAGES: Record<Page, { label: string; icon: keyof typeof ICONS; render: () => void }> = {
  computers: { label: "Computers", icon: "computers", render: computers },
  network: { label: "Network", icon: "network", render: network },
  people: { label: "People", icon: "people", render: people },
  code: { label: "Connect with a code", icon: "code", render: connect },
  join: { label: "Join with a link", icon: "join", render: joinPage },
  help: { label: "Get help", icon: "help", render: getHelp },
  managed: { label: "Managed access", icon: "managed", render: managedAccess },
  ai: { label: "AI tools", icon: "ai", render: aiTools },
  settings: { label: "Settings", icon: "settings", render: settings },
};

const shell = document.getElementById("app")!;
const title = h("h1");
const actions = h("div", "actions");
const body = h("main", "body glass");
const updateBar = h("div", "updatebar glass");
updateBar.setAttribute("role", "status");
const navButtons = new Map<Page, HTMLButtonElement>();
/** Stops the last page's timer. */
let leave = () => {};

function navItem(label: string, name: keyof typeof ICONS, click: () => void) {
  const b = h("button", "nav-item", icon(name), h("span", "label", label));
  b.type = "button";
  b.title = label;
  b.setAttribute("aria-label", label);
  b.onclick = click;
  return b;
}

function show(heading: string, page: Page, content: Child[], top: HTMLElement[] = []) {
  leave();
  leave = () => {};
  title.textContent = heading;
  actions.replaceChildren(...top);
  body.replaceChildren(...content.filter((k) => k !== null && k !== false));
  body.scrollTop = 0;
  for (const [id, b] of navButtons) {
    if (id === page) b.setAttribute("aria-current", "page");
    else b.removeAttribute("aria-current");
  }
}

const go = (page: Page) => PAGES[page].render();

function setTheme(theme: string) {
  document.documentElement.dataset.theme = theme;
  localStorage.setItem("theme", theme);
}

function showUpdate() {
  updateBar.replaceChildren(...(app.update ? [
    p(`Version ${app.update} is ready. The app closes and opens again.`),
    button("Update now", "primary", () => invoke("update_now")),
  ] : []));
}

/** Again after joining or leaving, because only the server has the People page. */
function buildShell() {
  navButtons.clear();
  showUpdate();
  setTheme(localStorage.getItem("theme") ?? "dark");
  const main = h("div", "main", h("header", "topbar glass", title, actions), updateBar, body);
  if (app.support_only) {
    shell.classList.add("solo");
    shell.replaceChildren(main);
    return;
  }
  const group = (label: string, pages: Page[]) => {
    const nav = h("nav", "nav", h("p", "nav-label label", label));
    nav.setAttribute("aria-label", label);
    for (const id of pages) {
      const b = navItem(PAGES[id].label, PAGES[id].icon, () => go(id));
      navButtons.set(id, b);
      nav.append(b);
    }
    return nav;
  };
  const toggle = navItem("Collapse", "collapse", () => collapse(!shell.classList.contains("collapsed")));
  toggle.title = "Collapse sidebar (Ctrl+B)";
  toggle.id = "collapse";
  const collapse = (on: boolean) => {
    shell.classList.toggle("collapsed", on);
    toggle.setAttribute("aria-expanded", String(!on));
    localStorage.setItem("rail", on ? "collapsed" : "open");
  };
  collapse(localStorage.getItem("rail") === "collapsed");
  const foot = group("This app", ["ai", "settings"]);
  foot.classList.add("foot");
  foot.append(
    navItem("Light or dark", "theme", () => setTheme(document.documentElement.dataset.theme === "dark" ? "light" : "dark")),
    toggle,
  );
  const brand = h("div", "brand", icon("mark"), h("span", "label", "Plexar Remote"), h("span", "pill label", "Alpha"));
  shell.replaceChildren(
    h("aside", "rail glass", brand, group("Help others", isServer() ? ["computers", "network", "people", "code"] : ["computers", "network", "code"]), group("This computer", ["join", "help", "managed"]), foot),
    main,
  );
}

addEventListener("keydown", (e) => {
  if (e.ctrlKey && e.key.toLowerCase() === "b") { e.preventDefault(); document.getElementById("collapse")?.click(); }
});

// ---- helping others ----

const needHub = () =>
  h("div", "empty", h("h2", "", "Connect to your hub first"),
    p("The hub is the small server that links your computers. Use a join link from a computer that is already connected, or enter the hub's address and token."),
    h("div", "row", button("Join with a link", "primary", () => go("join")), button("Open settings", "", () => go("settings"))));

/** Asks Windows for approval, so the person must be at this computer. */
const addThisComputer = () => button("Add this computer", "", async () => {
  toast("Windows asks for your approval");
  await invoke("add_this_computer");
  await refresh();
  computers();
  toast("Added. Your other computers can now reach this one.");
});

const mayAddThis = () => isServer() && !app.managed?.by;

const when = (secs: number) => new Date(secs * 1000).toLocaleString([], { dateStyle: "medium", timeStyle: "short" });

/** "5 minutes ago". The exact time is in the history line. */
function ago(secs: number) {
  const past = Math.max(0, Date.now() / 1000 - secs);
  const say = new Intl.RelativeTimeFormat("en", { numeric: "auto" });
  if (past < 60) return "just now";
  if (past < 3600) return say.format(-Math.floor(past / 60), "minute");
  if (past < 86400) return say.format(-Math.floor(past / 3600), "hour");
  return say.format(-Math.floor(past / 86400), "day");
}

function status(d: Device) {
  if (d.online) return "Online";
  if (d.invited_until) return d.invited_until * 1000 > Date.now() ? "Waiting to be installed" : "The installer has expired";
  return d.last_seen ? `Last seen ${ago(d.last_seen)}` : "Offline";
}

/** What became of the installer. */
function history(d: Device) {
  if (d.id === undefined || !d.created) return "";
  const made = `${d.this_computer ? "Added" : "Installer made"} ${when(d.created)}`;
  if (d.first_seen) return `${made} · First connected ${when(d.first_seen)}`;
  return d.invited_until ? `${made} · Not connected yet · ${d.invited_until * 1000 > Date.now() ? "Expires" : "Expired"} ${when(d.invited_until)}` : made;
}

const SORTS: Record<string, (a: Device, b: Device) => number> = {
  name: (a, b) => a.name.localeCompare(b.name),
  seen: (a, b) => Number(b.online) - Number(a.online) || (a.online ? 0 : b.last_seen - a.last_seen) || a.name.localeCompare(b.name),
};

const reachable = (d: Device) => !d.this_computer && !d.invited_until;

function computers() {
  if (!app.helper) return show("Computers", "computers", [needHub()]);
  const list = h("div", "rows");
  const note = p("Loading…");
  const sort = h("select");
  sort.append(new Option("Name, A to Z", "name"), new Option("Last seen", "seen"));
  sort.value = localStorage.getItem("sort") ?? "name";
  const bar = h("div", "row", h("label", "sort", "Sort by", sort));
  const row = (d: Device) => h("div", "item",
    h("span", d.online ? "dot on" : "dot"),
    h("div", "grow", h("strong", "", d.name), h("span", "muted", [status(d), d.user, d.location].filter(Boolean).join(" · ")), h("span", "hint", history(d))),
    d.this_computer && h("span", "pill", "This computer"),
    reachable(d) && button("View screen", "", () => viewScreen(d.name, d.name, false), d.name),
    reachable(d) && d.level !== "view" && button("Remote control", d.online ? "primary" : "", () => viewScreen(d.name, d.name, true), d.name),
    reachable(d) && button("Tools", "", () => machine(d.name, false), d.name),
    d.id !== undefined && button("Edit", "", () => editComputer(d), d.name));
  const draw = (devices: Device[], groups: string[]) => {
    bar.hidden = devices.length < 2;
    note.textContent = devices.length || groups.length ? "" : isServer() ? "No computers yet. Add one to get an installer you can send, or make your groups first." : `${app.helper!.by} has not given you any computers yet.`;
    const inGroup = Map.groupBy(devices, (d) => d.group);
    const names = unique([...groups, ...inGroup.keys()]);
    if (inGroup.has("")) names.push("");
    list.replaceChildren(...names.map((g) => {
      const here = (inGroup.get(g) ?? []).sort(SORTS[sort.value]);
      const part = h("section", "rows",
        names.length > 1 || g ? h("div", "group", h("h2", "", g || "No group"), h("span", "muted", String(here.length)),
          isServer() && g !== "" && button("Edit group", "", () => editGroup(g, devices), g)) : null,
        ...here.map(row),
        here.length ? null : p("No computers in this group yet."));
      part.setAttribute("aria-label", g || "No group");
      return part;
    }));
  };
  show("Computers", "computers", [bar, note, list], [
    ...(mayAddThis() ? [addThisComputer()] : []),
    ...(isServer() ? [button("New group", "", async () => editGroup("", await getDevices())), button("Add computer", "primary", () => addComputer())] : []),
  ]);
  let gone = false;
  let shown = "";
  let latest: [Device[], string[]] = [[], []];
  const load = async () => {
    try {
      const found = await Promise.all([getDevices(), getGroups()]);
      // The clock alone changes nothing to see, except once a minute.
      const key = JSON.stringify([found, Math.floor(Date.now() / 60_000)], (k, v) => k === "last_seen" ? Math.floor(v / 60) : v);
      // Redrawing an unchanged list would take away the button someone is about to click.
      if (gone || key === shown) return;
      shown = key;
      latest = found;
      draw(...latest);
    } catch (e) {
      if (gone) return;
      shown = "";
      list.replaceChildren();
      note.textContent = `Cannot reach the hub: ${plain(e)}`;
    }
  };
  sort.onchange = () => { localStorage.setItem("sort", sort.value); draw(...latest); };
  bar.hidden = true;
  void load();
  const timer = setInterval(load, 10_000);
  leave = () => { gone = true; clearInterval(timer); };
}

async function editGroup(old: string, devices: Device[]) {
  const name = h("input");
  const members = picker("Computers in it", "No computers yet. You can add them later.", "None", devices.map((d) => ({ value: d.id!, label: d.name, note: d.group && d.group !== old ? `now in ${d.group}` : "" })),
    old ? devices.filter((d) => d.group === old).map((d) => d.id!) : []);
  show(old || "New group", "computers", [
    card(old ? "Group" : "New group", form(old ? "Save" : "Create group", [
      field("Name", "", name, { value: old, required: true, maxLength: 60, placeholder: "Leadership" }), members.el,
      p("A computer is in one group at a time."),
    ], async () => {
      await invoke("set_group", { old, name: name.value, devices: members.value() });
      computers();
      toast(old ? "Saved" : "Group created");
    })),
    old !== "" && card("Remove", p("Its computers stay in your list, without a group. People who reached them through this group no longer can."),
      h("div", "row", confirmButton("Remove group", "Remove it now?", async () => {
        await invoke("remove_group", { name: old });
        computers();
      }))),
  ], [button("Back", "", computers)]);
  name.focus();
}

const viewScreen = (target: string, name: string, control: boolean) => invoke("screen_open", { target, name, control });
const getGroups = () => isServer() ? invoke<string[]>("groups") : Promise.resolve([]);
const getDevices = async () => (await invoke<{ devices: Device[] }>("devices")).devices;

const KINDS = ["Laptop", "Desktop", "Server", "Virtual machine"];
const unique = (list: string[]) => [...new Set(list.filter(Boolean))].sort((a, b) => a.localeCompare(b));

/** A text field that suggests what was used before. */
function suggest(label: string, hint: string, value: string, known: string[]) {
  const input = h("input");
  const list = h("datalist");
  list.id = `list-${label.toLowerCase().replace(/\W/g, "-")}`;
  list.append(...known.map((k) => new Option(k, k)));
  const el = field(label, hint, input, { value, maxLength: 60 });
  input.setAttribute("list", list.id);
  el.append(list);
  return { el, input };
}

/** A switch with its label, on one line. */
function toggle(label: string, on: boolean) {
  const box = h("input");
  box.type = "checkbox";
  box.setAttribute("role", "switch");
  box.checked = on;
  return { el: h("label", "check", label, box), box };
}

interface Choice { value: string; label: string; note?: string }

/** A dropdown that takes several choices. `add` offers to name a new one. */
function picker(label: string, empty: string, none: string, choices: Choice[], chosen: string[], add?: string) {
  const picked = new Set(chosen);
  choices = choices.toSorted((a, b) => a.label.localeCompare(b.label));
  const open = h("button", "select");
  const list = h("div", "menu");
  const name = h("span", "", label);
  const id = `pick-${label.toLowerCase().replace(/\W/g, "-")}`;
  open.type = "button";
  open.id = id;
  name.id = `${id}-label`;
  open.setAttribute("aria-labelledby", `${name.id} ${id}`);
  open.setAttribute("aria-haspopup", "true");
  // Closes by itself on Escape or a click elsewhere, and is never cut off by the page.
  list.popover = "auto";
  open.popoverTargetElement = list;
  list.setAttribute("role", "group");
  list.setAttribute("aria-labelledby", name.id);
  const say = () => {
    const names = choices.filter((c) => picked.has(c.value)).map((c) => c.label);
    open.textContent = names.length > 2 ? `${names.length} chosen` : names.join(", ") || (choices.length ? none : empty);
  };
  const draw = () => {
    list.replaceChildren(...choices.map((c) => {
      const box = h("input");
      box.type = "checkbox";
      box.checked = picked.has(c.value);
      box.onchange = () => { if (box.checked) picked.add(c.value); else picked.delete(c.value); say(); };
      return h("label", "option", box, h("span", "grow", c.label), c.note ? h("span", "hint", c.note) : null);
    }));
    if (add) {
      const fresh = h("input");
      Object.assign(fresh, { placeholder: add, maxLength: 60, autocomplete: "off" });
      fresh.setAttribute("aria-label", add);
      const take = () => {
        const value = fresh.value.trim();
        if (!value) return;
        const known = choices.find((c) => c.value.toLowerCase() === value.toLowerCase());
        if (!known) choices.push({ value, label: value });
        picked.add(known?.value ?? value);
        say();
        draw();
        list.querySelector<HTMLInputElement>(".adder input")?.focus();
      };
      fresh.onkeydown = (e) => { if (e.key === "Enter") { e.preventDefault(); take(); } };
      list.append(h("div", "adder", fresh, button("Add", "", take)));
    }
  };
  const place = () => {
    const at = open.getBoundingClientRect();
    const below = innerHeight - at.bottom - 16;
    const up = below < 200 && at.top > below;
    list.style.left = `${at.left}px`;
    list.style.width = `${at.width}px`;
    list.style.maxHeight = `${Math.min(320, up ? at.top - 16 : below)}px`;
    list.style.top = up ? "auto" : `${at.bottom + 4}px`;
    list.style.bottom = up ? `${innerHeight - at.top + 4}px` : "auto";
  };
  list.addEventListener("beforetoggle", (e) => { if ((e as ToggleEvent).newState === "open") place(); });
  list.addEventListener("toggle", (e) => {
    const on = (e as ToggleEvent).newState === "open";
    open.setAttribute("aria-expanded", String(on));
    const follow = () => list.hidePopover();
    if (on) {
      list.querySelector("input")?.focus();
      body.addEventListener("scroll", follow, { once: true });
      addEventListener("resize", follow, { once: true });
    }
  });
  open.disabled = !choices.length && !add;
  draw();
  say();
  return { el: h("div", "field", name, open, list), value: () => [...picked] };
}

/** One group out of those that exist, or a new one. */
function groupField(now: string, groups: string[]) {
  const select = h("select");
  const fresh = h("input");
  const NEW = "\n";
  select.append(new Option("No group", ""), ...unique([...groups, now]).map((g) => new Option(g, g)), new Option("New group…", NEW));
  select.value = now;
  Object.assign(fresh, { maxLength: 60, placeholder: "Name of the new group", hidden: true, autocomplete: "off" });
  fresh.setAttribute("aria-label", "Name of the new group");
  select.onchange = () => { fresh.hidden = select.value !== NEW; if (!fresh.hidden) fresh.focus(); };
  return {
    el: h("div", "field", h("label", "field", h("span", "", "Group"), select), fresh),
    value: () => select.value === NEW ? fresh.value : select.value,
  };
}

/** The name follows the type and user until someone changes it by hand. */
function aboutFields(a: About, devices: Device[], groups: string[]) {
  const user = h("input");
  const name = h("input");
  const kind = suggest("Type", "", a.kind, unique([...KINDS, ...devices.map((d) => d.kind)]));
  const group = groupField(a.group, groups);
  const place = suggest("Location", "", a.location, unique(devices.map((d) => d.location)));
  const ask = toggle("Ask the person first", a.ask);
  const userField = field("Who uses it", "", user, { value: a.user, maxLength: 60, placeholder: "Alberto" });
  const nameField = field("Name", "Filled in from the type and user. Change it if you like.", name, { value: a.name, maxLength: 60, required: true });
  const made = () => [kind.input.value.trim(), user.value.trim()].filter(Boolean).join(" - ");
  let own = a.name !== "" && a.name !== made();
  const follow = () => { if (!own) name.value = made(); };
  user.oninput = kind.input.oninput = follow;
  name.oninput = () => { own = name.value !== ""; };
  return {
    fields: [
      h("div", "pair", userField, kind.el), h("div", "pair", group.el, place.el), nameField,
    ],
    ask: ask.el,
    askHint: p("Applies while they are using it. When it is locked, or nobody has touched it for 10 minutes, you get in without asking and they see a message when they return. Health checks never ask.", "hint"),
    value: (): About => ({ name: name.value, user: user.value, kind: kind.input.value, group: group.value(), location: place.input.value, ask: ask.box.checked }),
  };
}

const LEVELS: Record<Level, [name: string, means: string]> = {
  view: ["Look only", "See the screen, run health checks and chat. No mouse or keyboard."],
  control: ["Control", "Also the mouse, keyboard, clipboard and sound. Whoever has the mouse can do what the person at the computer can, so give this only to people you trust with that."],
  full: ["Control, files and commands", "Also send and take files, close programs and run commands as the person who is signed in."],
  admin: ["Administrator", "Also run commands as administrator, and use the lock screen and administrator prompts."],
};

function reachFields(now: Reach, devices: Device[], groups: string[]) {
  const level = h("select");
  for (const [value, [label]] of Object.entries(LEVELS)) level.append(new Option(label, value));
  level.value = now.level;
  const means = p("", "hint");
  const explain = () => { means.textContent = LEVELS[level.value as Level][1]; };
  level.onchange = explain;
  explain();
  const all = toggle("Every computer, also ones added later", now.all);
  const byGroup = picker("Groups", "No groups yet", "No groups", unique([...groups, ...now.groups]).map((g) => {
    const count = devices.filter((d) => d.group === g).length;
    return { value: g, label: g, note: count === 1 ? "1 computer" : `${count} computers` };
  }), now.groups, "New group");
  const single = picker("Single computers", "No computers yet", "No single computers", devices.map((d) => ({ value: d.id!, label: d.name, note: d.group })), now.devices);
  const picks = h("div", "rows", h("div", "pair", byGroup.el, single.el),
    p("They reach only what you choose here. You can choose a group before it has computers, and change all of this later under People.", "hint"));
  const sync = () => { picks.hidden = all.box.checked; };
  all.box.onchange = sync;
  sync();
  return {
    el: h("div", "rows", h("label", "field", h("span", "", "What they may do"), level), means, all.el, picks),
    value: (): Reach => ({ level: level.value as Level, all: all.box.checked, groups: byGroup.value(), devices: single.value() }),
  };
}

const NOTHING: Reach = { level: "control", all: false, groups: [], devices: [] };

async function addComputer() {
  const [devices, groups] = await Promise.all([getDevices(), getGroups()]);
  const about = aboutFields({ name: "", user: "", kind: "Laptop", group: "", location: "", ask: true }, devices, groups);
  const both = toggle("Can control other computers", false);
  const reach = reachFields(NOTHING, devices, groups);
  const box = h("div", "sub", reach.el);
  const sync = () => { box.hidden = !both.box.checked; };
  both.box.onchange = sync;
  sync();
  show("Add computer", "computers", [card("The computer",
    form("Create installer", [...about.fields, h("div", "pair", about.ask, both.el), about.askHint, box], async () => {
      const a = about.value();
      handOver(a.name, a.user, await invoke<Link>("add_computer", { about: a, reach: both.box.checked ? reach.value() : null }), computers);
    }))], [button("Back", "", computers)]);
}

/** Shows a new invitation. Its code cannot be shown again. */
function handOver(name: string, user: string, { link, code, days }: Link, back: () => void) {
  const saved = p("");
  show(name, "computers", [card("Send one of these",
    p("They open it, see who invited them, and approve it once. You do not need to be online."),
    h("h3", "", "Installer file"),
    h("div", "row", button("Save installer", "primary", async () => {
      saved.textContent = "Downloading…";
      try { saved.textContent = `Saved as ${await invoke<string>("save_installer", { code, user })}`; } catch (e) { saved.textContent = ""; throw e; }
    })), saved,
    p("Do not rename the file: its name holds the invitation. Many mail services block programs, so a shared folder or chat works better."),
    h("h3", "", "Or a link"), copyBox(link),
    p(`Both work once, for ${days === 1 ? "24 hours" : `${days} days`}. Send them privately, like a password.`, "notice"))],
  [button("Done", "", back)]);
}

async function editComputer(d: Device) {
  const about = aboutFields(d, ...await Promise.all([getDevices(), getGroups()]));
  const id = d.id!;
  show(d.name, "computers", [
    card("Details", history(d) !== "" && p(history(d)), form("Save", [...about.fields, about.ask, about.askHint], async () => {
      await invoke("edit_computer", { id, about: about.value() });
      computers();
      toast("Saved");
    })),
    !d.this_computer && card("New installer",
      p("For when the old one expired, or Windows was installed again. The computer can no longer be reached until the new one is opened there."),
      h("div", "row", confirmButton("Create a new installer", "End the old one?", async () =>
        handOver(d.name, d.user, await invoke<Link>("invite_computer", { id }), computers)))),
    card("Remove", p("Nobody can connect to it any more. Plexar Remote stays installed there."),
      h("div", "row", confirmButton("Remove computer", "Remove it now?", async () => {
        await invoke("remove_computer", { id });
        computers();
      }))),
  ], [button("Back", "", computers)]);
}

async function people() {
  if (!isServer()) return go("computers");
  const [helpers, devices, groups] = await Promise.all([invoke<Person[]>("people"), getDevices(), getGroups()]);
  const reaches = (r: Reach) => r.all ? "Every computer"
    : [...r.groups, ...devices.filter((d) => r.devices.includes(d.id!)).map((d) => d.name)].join(", ") || "No computers";
  show("People", "people", [
    p("Only people you add here can control computers. Everyone else can only receive help."),
    h("div", "rows",
      h("div", "item", h("div", "grow", h("strong", "", app.helper!.name), h("span", "muted", "Every computer, and this list")), h("span", "pill", "You")),
      ...helpers.map((x) => h("div", "item", h("div", "grow", h("strong", "", x.name), h("span", "muted", `${LEVELS[x.reach.level][0]} · ${reaches(x.reach)}`),
          h("span", "hint", [x.created && `Link made ${when(x.created)}`, x.first_seen ? `First used ${when(x.first_seen)} · Last active ${ago(x.last_seen)}` : "Link not used yet"].filter(Boolean).join(" · "))),
        button("Edit", "", () => editPerson(x, devices, groups), x.name)))),
  ], [button("Add person", "primary", () => addPerson(devices, groups))]);
}

function addPerson(devices: Device[], groups: string[]) {
  const name = h("input");
  const reach = reachFields(NOTHING, devices, groups);
  show("Add person", "people", [card("Who may help, and where",
    form("Create link", [field("Name", "People see this name when they connect", name, { required: true, maxLength: 60 }), reach.el], async () => {
      handOver(name.value, name.value, await invoke<Link>("add_person", { name: name.value, reach: reach.value(), old: null }), people);
    }))], [button("Back", "", people)]);
  name.focus();
}

function editPerson(x: Person, devices: Device[], groups: string[]) {
  const name = h("input");
  const reach = reachFields(x.reach, devices, groups);
  show(x.name, "people", [
    card("What they can use", form("Save", [field("Name", "", name, { value: x.name, required: true, maxLength: 60 }), reach.el], async () => {
      await invoke("edit_person", { key: x.key, name: name.value, reach: reach.value() });
      await people();
      toast("Saved");
    })),
    card("New link", p("For a new computer, or a link that expired. Their old computer can no longer control anything."),
      h("div", "row", confirmButton("Create a new link", "End the old one?", async () =>
        handOver(x.name, x.name, await invoke<Link>("add_person", { name: x.name, reach: x.reach, old: x.key }), people)))),
    card("Remove", p("They lose every computer at once. A connection that is open right now ends within a minute or two. A command that is already running finishes."),
      h("div", "row", confirmButton("Remove person", "Remove them now?", async () => {
        await invoke("remove_person", { key: x.key });
        await people();
      }))),
  ], [button("Back", "", people)]);
}

function connect() {
  if (!app.helper) return show("Connect with a code", "code", [needHub()]);
  const code = h("input", "mono");
  show("Connect with a code", "code", [card("Help someone with nothing installed",
    p("They open the support file you sent and read you the code. A warning then appears on their screen, and nothing runs until they click Yes."),
    form("Connect", [field("Support code", "", code, { required: true, placeholder: "ABCDE-FGHJK-MNPQR-STVWX" })],
      async () => machine(code.value.trim(), true)))]);
  code.focus();
}

/** `target` is a computer's name, or a support code. */
function machine(target: string, support: boolean) {
  const ask = <T>(request: object) => invoke<T>("call", { target, request });
  const panel = h("div", "panel");
  const tabs = h("div", "seg");
  for (const [label, render] of [["Health checks", checks], ["Programs", programs], ["Terminal", terminal]] as const) {
    const b = h("button", "", label);
    b.type = "button";
    b.onclick = () => {
      for (const t of tabs.children) t.setAttribute("aria-pressed", String(t === b));
      render();
    };
    tabs.append(b);
  }
  show(support ? "Support session" : target, support ? "code" : "computers", [
    support && p("Your first request opens a warning on their screen. Ask them to click Yes.", "notice"),
    tabs, panel,
  ], [
    button("View screen", "", () => viewScreen(target, support ? "Support session" : target, false)),
    button("Remote control", "primary", () => viewScreen(target, support ? "Support session" : target, true)),
    button("Back", "", support ? connect : computers),
  ]);
  (tabs.firstElementChild as HTMLButtonElement).click();

  function checks() {
    const out = h("div", "panel");
    const list = [["system", "Windows"], ["network", "Network"], ["devices", "Devices nearby"], ["onedrive", "OneDrive"], ["dropbox", "Dropbox"], ["excel", "Excel"], ["teams", "Teams"]];
    const cards = new Map<string, HTMLElement>();
    const buttons = list.map(([check, label]) => button(label, "", async () => {
      const result = card(label, p("Checking…"));
      cards.get(check)?.remove();
      cards.set(check, result);
      out.prepend(result);
      try {
        const r = await ask<Report>({ op: "diagnose", check });
        result.replaceChildren(h("h2", "", label),
          ...(r.findings.length ? r.findings.map((f) => p(f.message, "notice")) : [p("No problems found.", "good")]),
          h("details", "", h("summary", "", "Details"), facts(r.facts)));
      } catch (e) { result.replaceChildren(h("h2", "", label), p(plain(e), "error")); }
    }));
    panel.replaceChildren(p("These only read settings. They change nothing."), h("div", "row", ...buttons), out);
  }

  function programs() {
    const list = h("div", "rows");
    const row = (x: Program) => {
      const close = async (force: boolean) => {
        const r = await ask<{ ok: boolean; message: string }>({ op: "close", pid: x.pid, name: x.name, force });
        toast(r.message);
        if (r.ok && force) item.remove();
      };
      const item = h("div", "item",
        h("div", "grow", h("strong", "", x.name), h("span", "muted", `${x.memory_mib} MB · process ${x.pid}`)),
        x.not_responding && h("span", "pill warn", "Not responding"),
        button("Close", "", () => close(false)),
        confirmButton("Force close", "Lose unsaved work?", () => close(true)));
      return item;
    };
    const load = async () => {
      list.replaceChildren(p("Loading…"));
      try {
        list.replaceChildren(...(await ask<{ processes: Program[] }>({ op: "processes" })).processes.map(row));
      } catch (e) { list.replaceChildren(p(plain(e), "error")); }
    };
    const refreshList = button("Refresh", "", load);
    panel.replaceChildren(h("div", "row", p("Programs that stopped responding come first, then the largest."), refreshList), list);
    refreshList.click();
  }

  function terminal() {
    const log = h("div", "terminal");
    log.setAttribute("role", "log");
    const choose = h("select");
    choose.setAttribute("aria-label", "Shell");
    for (const [value, label] of [["powershell", "PowerShell"], ["pwsh", "PowerShell 7"], ["cmd", "Command Prompt"], ["bash", "Bash"]]) {
      choose.append(new Option(label, value));
    }
    const input = h("textarea", "mono");
    Object.assign(input, { rows: 1, spellcheck: false, placeholder: "Type a command", title: "Enter runs it, Shift+Enter adds a line" });
    input.setAttribute("aria-label", "Command");
    const { el: adminToggle, box: admin } = toggle("Run as administrator (full rights over that computer)", false);
    const run = button("Run", "primary small", async () => {
      const command = input.value.trim();
      if (!command) return;
      input.value = "";
      const out = h("pre", "", "Running…");
      log.append(h("div", "entry", h("pre", "typed", `${choose.selectedOptions[0].text}${admin.checked ? " (administrator)" : ""}> ${command}`), out));
      log.scrollTop = log.scrollHeight;
      try {
        const r = await ask<RunResult>({ op: "run", shell: choose.value, command, timeout_secs: 120, admin: admin.checked });
        const notes = [
          r.timed_out && "Stopped after 2 minutes.",
          !r.timed_out && r.exit_code !== 0 && `Exit code ${r.exit_code}.`,
          r.truncated && "Output was too long and has been cut.",
        ].filter(Boolean).join(" ");
        out.replaceChildren(r.stdout, h("span", "stderr", r.stderr), h("span", "muted", notes));
        if (!out.textContent) out.textContent = "Done, no output.";
      } catch (e) { out.replaceChildren(h("span", "stderr", plain(e))); }
      log.scrollTop = log.scrollHeight;
    });
    input.onkeydown = (e) => {
      if (e.key === "Enter" && !e.shiftKey && !e.isComposing) { e.preventDefault(); run.click(); }
    };
    panel.replaceChildren(
      p("Runs as the signed-in user. Each command starts fresh in their user folder."),
      support ? "" : adminToggle,
      h("div", "term", log, h("div", "cmd", input), h("div", "termbar", choose, run)));
    input.focus();
  }
}

// ---- devices on other networks. The computer there does the pinging, so it goes on while this app is closed. ----

/** Which computers watch something. Only these are asked again and again. */
const watching = {
  all: () => new Set<string>(JSON.parse(localStorage.getItem("watching") ?? "[]")),
  set(name: string, on: boolean) {
    const now = watching.all();
    if (on) now.add(name); else now.delete(name);
    localStorage.setItem("watching", JSON.stringify([...now]));
  },
};

async function watched(target: string) {
  try {
    return (await invoke<{ facts: { devices: Watched[]; events: Happening[]; this_computer?: Place | null } }>("call", { target, request: { op: "diagnose", check: "watched" } })).facts;
  } catch (e) {
    throw plain(e).includes("unknown check") ? new Error(`${target} has an older version that cannot watch devices. It updates by itself within 6 hours`) : e;
  }
}

function watchedRow(d: Watched) {
  const state = d.up === null ? "Not known yet" : d.up ? `Up${d.ping_ms === null ? "" : ` · ${d.ping_ms} ms`}` : "Down";
  return h("div", "item", h("span", d.up === null ? "dot" : d.up ? "dot on" : "dot down"),
    h("div", "grow", h("strong", "", d.name), h("span", "muted", d.address)),
    h("span", d.up === false ? "error" : "muted", state),
    d.since > 0 && h("span", "hint", `since ${when(d.since)}`));
}

function happened(e: Happening) {
  const what = e.kind === "up" ? "came up" : e.kind === "down" ? "went down" : e.text;
  return h("p", e.kind === "failed" || e.kind === "down" ? "error" : "muted", `${when(e.time)}  ${e.device} ${what}`);
}

/** One computer's part of the page. Only the lists are redrawn, so the button stays put. */
function site(name: string) {
  const count = h("span", "muted");
  const list = h("div", "rows");
  const log = h("div", "facts-list");
  const history = h("details", "", h("summary", "", "What happened"), log);
  history.hidden = true;
  const el = h("section", "rows", h("div", "group", h("h2", "", name), count,
    h("div", "actions", button("Map", "", () => map(name), name), isServer() && button("Set up", "", () => setUp(name), name))), list, history);
  el.setAttribute("aria-label", name);
  return {
    el,
    draw(devices: Watched[], events: Happening[]) {
      const down = devices.filter((d) => d.up === false).length;
      count.textContent = down ? `${down} of ${devices.length} down` : `${devices.length} watched`;
      list.replaceChildren(...devices.toSorted((a, b) => Number(b.up === false) - Number(a.up === false) || a.name.localeCompare(b.name)).map(watchedRow));
      log.replaceChildren(...events.map(happened));
      history.hidden = !events.length;
    },
    fail(text: string) {
      count.textContent = "";
      list.replaceChildren(p(text, "error"));
    },
  };
}

function network() {
  if (!app.helper) return show("Network", "network", [needHub()]);
  const note = p("Loading…");
  const list = h("div", "rows");
  const sites = new Map<string, ReturnType<typeof site>>();
  show("Network", "network", [note, list], isServer() ? [button("Watch a network", "primary", chooseSite)] : []);
  let timer: number | undefined;
  let gone = false;
  let first = true;
  const place = (name: string) => {
    let s = sites.get(name);
    if (!s) {
      sites.set(name, s = site(name));
      list.replaceChildren(...[...sites].sort(([a], [b]) => a.localeCompare(b)).map(([, x]) => x.el));
    }
    return s;
  };
  const drop = (name: string) => { sites.get(name)?.el.remove(); sites.delete(name); };
  const look = async (d: Device) => {
    const known = watching.all().has(d.name);
    if (!d.online) {
      if (known) place(d.name).fail("This computer is offline, so nothing is known about the devices around it.");
      return;
    }
    try {
      const { devices, events } = await watched(d.name);
      if (gone) return;
      watching.set(d.name, devices.length > 0);
      if (devices.length) place(d.name).draw(devices, events); else drop(d.name);
    } catch (e) {
      if (!gone && known) place(d.name).fail(plain(e));
    }
  };
  const load = async () => {
    try {
      const devices = (await getDevices()).filter((d) => !d.invited_until);
      if (gone) return;
      for (const name of [...sites.keys()]) if (!devices.some((d) => d.name === name)) drop(name);
      // A computer that was set up elsewhere, or renamed, is found when the page opens.
      const all = watching.all();
      await Promise.all(devices.filter((d) => first || all.has(d.name)).map(look));
      first = false;
      note.textContent = sites.size ? "" : isServer()
        ? "No devices are watched yet. Choose a computer that is always on, and it keeps pinging the devices on its network, also while this app is closed."
        : `No devices are watched yet. ${app.helper!.by} can set that up.`;
    } catch (e) {
      note.textContent = `Cannot reach the hub: ${plain(e)}`;
    }
    if (!gone) timer = window.setTimeout(load, 15_000);
  };
  leave = () => { gone = true; clearTimeout(timer); };
  void load();
}

async function chooseSite() {
  const devices = (await getDevices()).filter((d) => d.online);
  const choose = h("select");
  choose.append(...devices.map((d) => new Option([d.name, d.location].filter(Boolean).join(" · "), d.name)));
  show("Watch a network", "network", [devices.length
    ? card("Which computer should do the pinging?",
      p("It has to be on the same network as the devices, and always on. When it is off, nothing is watched there."),
      form("Continue", [h("label", "field", h("span", "", "Computer"), choose)], () => setUp(choose.value)))
    : card("No computer is online", p("Add a computer on that network first, under Computers. To use this one, choose Add this computer there."))],
  [button("Back", "", network)]);
}

const savePlan = async (target: string, plan: Plan, back: (target: string) => unknown = setUp) => {
  await invoke("call", { target, request: { op: "watch", plan } });
  await back(target);
  toast("Saved");
};

async function setUp(target: string) {
  await watched(target);
  const plan = await invoke<Plan>("call", { target, request: { op: "watch", plan: null } });
  watching.set(target, plan.devices.length > 0);
  const whenText: Record<string, string> = { down: "When down", up: "When back up", both: "When down or back up" };
  const names = (a: Action) => a.all ? "every device" : plan.devices.filter((d) => a.devices.includes(d.id)).map((d) => d.name).join(", ") || "no devices";
  show(target, "network", [
    card("Devices", p(`${target} pings these, also while this app is closed.`),
      h("div", "rows", ...plan.devices.toSorted((a, b) => a.name.localeCompare(b.name)).map((d) => h("div", "item",
        h("div", "grow", h("strong", "", d.name), h("span", "muted", `${d.address} · every ${d.every_secs} seconds · down after ${d.misses} without an answer`)),
        button("Edit", "", () => editTarget(target, plan, d), d.name)))),
      h("div", "row", button("Find devices", "primary", () => findDevices(target, plan)), button("Add by address", "", () => editTarget(target, plan)))),
    card("API actions", p(`${target} calls these web addresses when a device goes down or comes back.`),
      h("div", "rows", ...plan.actions.map((a, i) => h("div", "item",
        h("div", "grow", h("strong", "", a.name), h("span", "muted", `${whenText[a.when]}, for ${names(a)}`)),
        button("Edit", "", () => editAction(target, plan, i), `action ${a.name}`)))),
      h("div", "row", button("Add action", "", () => editAction(target, plan)))),
  ], [button("Back", "", network)]);
}

const NEW_TARGET = { every_secs: 30, misses: 3 };

async function findDevices(target: string, plan: Plan) {
  show("Find devices", "network", [p("Searching the network. This takes up to 20 seconds…")], [button("Back", "", () => setUp(target))]);
  let here = true;
  leave = () => { here = false; };
  let found: Found[];
  try {
    found = (await invoke<{ facts: { devices: Found[] } }>("call", { target, request: { op: "diagnose", check: "devices" } })).facts.devices;
  } catch (e) {
    if (here) body.replaceChildren(p(plain(e), "error"));
    return;
  }
  if (!here) return;
  const fresh = found.filter((d) => !plan.devices.some((x) => x.address === d.address));
  const silent = fresh.filter((d) => !d.answers_ping);
  const rows = fresh.filter((d) => d.answers_ping).map((d) => {
    const box = h("input");
    const name = h("input");
    box.type = "checkbox";
    box.setAttribute("aria-label", `Watch ${d.address}`);
    Object.assign(name, { value: d.name ?? (d.router ? "Router" : ""), placeholder: "Name", maxLength: 60 });
    name.setAttribute("aria-label", `Name for ${d.address}`);
    name.oninput = () => { box.checked = true; };
    return { d, box, name, el: h("div", "item pickable", box, name, h("span", "muted", `${d.address} · ${d.mac} · ${d.ping_ms} ms`)) };
  });
  body.replaceChildren(card("Choose what to watch",
    p("Tick the devices and give them names. Give them a fixed address in the router: a device that gets a new address looks down."),
    silent.length > 0 && p(`Left out, because they ignore pings and would always look down: ${silent.map((d) => d.name ?? d.address).join(", ")}.`, "hint"),
    rows.length ? form("Watch these", rows.map((r) => r.el), async () => {
      const chosen = rows.filter((r) => r.box.checked);
      if (!chosen.length) throw new Error("Tick at least one device");
      const more = chosen.map(({ d, name }) => ({ id: crypto.randomUUID(), name: name.value.trim() || d.address, address: d.address, ...NEW_TARGET }));
      await savePlan(target, { ...plan, devices: [...plan.devices, ...more] });
    }) : p("No other devices that answer pings were found.")));
}

function select(label: string, options: [string, string][], value: string) {
  const s = h("select");
  s.append(...options.map(([v, text]) => new Option(text, v)));
  s.value = value;
  return { el: h("label", "field", h("span", "", label), s), s };
}

interface Spot { name: string; address: string; up: boolean | null; link: Wire | null; via?: string | null; id?: string; elsewhere?: boolean; note?: string }

const WIRE = { cable: "Cable", wifi: "Wi-Fi" };

function map(name: string) {
  const note = p("Loading…");
  const key = h("div", "row legend", ...(["cable", "wifi", ""] as const).map((l) => h("span", `muted ${l}`, l ? WIRE[l] : "Not known")));
  const tree = h("div", "map");
  key.hidden = true;
  const everything = button("Show every device", "", async () => {
    note.textContent = "Searching the network. This takes up to 20 seconds…";
    try {
      found = (await invoke<{ facts: { devices: Found[] } }>("call", { target: name, request: { op: "diagnose", check: "devices" } })).facts.devices;
    } finally { if (!gone) draw(); }
  });
  show(`Map of ${name}`, "network", [note, key, tree], [everything, button("Back", "", network)]);
  let timer: number | undefined;
  let gone = false;
  let found: Found[] = [];
  let seen: Awaited<ReturnType<typeof watched>> | undefined;
  let drawn = "";
  /** Other computers with Plexar Remote, which know their own connection. */
  let peers: (Place & { name: string })[] = [];

  const edit = async (s: Spot) => {
    const plan = await invoke<Plan>("call", { target: name, request: { op: "watch", plan: null } });
    editTarget(name, plan, plan.devices.find((d) => d.id === s.id), map, s);
  };

  function draw() {
    const me = seen?.this_computer;
    if (!seen || !me) {
      note.textContent = !seen ? "" : me === null ? `${name} is not on a network right now.`
        : `${name} has an older version that cannot draw a map. It updates by itself within 6 hours.`;
      return;
    }
    const spots: Spot[] = seen.devices.map((d) => ({ ...d }));
    const at = (address: string) => spots.find((s) => s.address === address);
    const add = (s: Spot) => {
      const old = at(s.address);
      if (old) old.link ??= s.link; else spots.push(s);
    };
    add({ ...me, name, up: true, note: "does the pinging" });
    for (const x of peers) if (x.router_mac && x.router_mac === me.router_mac) add({ ...x, up: true });
    for (const d of found) add({ name: d.name ?? (d.address === me.router ? "Router" : d.address), address: d.address, up: null, link: null, note: "not watched" });
    let router = me.router ? at(me.router) : undefined;
    if (!router) spots.push(router = { name: "Router", address: me.router ?? "", up: null, link: null, note: "not watched" });

    const text = JSON.stringify(spots.map((s) => [s.id, s.name, s.address, s.up, s.link, s.via, s.note]));
    const here = spots.filter((s) => s !== router && !s.elsewhere);
    const count = (l: Wire | null) => here.filter((s) => s.link === l).length;
    note.textContent = `${count("cable")} on cable, ${count("wifi")} on Wi-Fi, ${count(null)} not known.${isServer() ? " Choose a device to name it or to set how it is connected." : ""}`;
    key.hidden = false;
    // Drawn again only when something changed, so the keyboard keeps its place.
    if (text === drawn) return;
    drawn = text;
    const parent = (s: Spot) => s.elsewhere ? undefined : spots.find((x) => x !== s && x.id !== undefined && x.id === s.via && !x.elsewhere) ?? router;
    const branch = (s: Spot): HTMLElement => {
      const state = s.up === null ? "" : s.up ? "up" : "down";
      const box = h(isServer() && s.address ? "button" : "div", `spot ${state}`,
        h("span", s.up === null ? "dot" : s.up ? "dot on" : "dot down"),
        h("span", "grow", h("strong", "", s.name),
          h("span", "hint", [s.address !== s.name && s.address, s.link && WIRE[s.link], s.up === false && "down", s.note].filter(Boolean).join(" · "))));
      if (box instanceof HTMLButtonElement) { box.type = "button"; box.onclick = () => edit(s).catch((e) => toast(plain(e))); }
      return h("li", s === router ? "" : s.link ?? "", box, limbs(spots.filter((x) => x !== router && parent(x) === s)));
    };
    const limbs = (all: Spot[]) => all.length > 0 && h("ul", "", ...all.toSorted((a, b) =>
      (a.link ?? "z").localeCompare(b.link ?? "z") || a.name.localeCompare(b.name, undefined, { numeric: true })).map(branch));
    tree.replaceChildren(h("ul", "", h("li", "", h("div", "spot", h("strong", "", "Internet")),
      h("ul", "", branch(router), ...spots.filter((s) => s.elsewhere && s !== router).map(branch)))));
  }

  const load = async () => {
    try {
      const now = await watched(name);
      if (gone) return;
      seen = now;
      draw();
    } catch (e) {
      if (gone) return;
      note.textContent = plain(e);
    }
    timer = window.setTimeout(load, 15_000);
  };
  leave = () => { gone = true; clearTimeout(timer); };
  void load();
  void (async () => {
    const others = (await getDevices()).filter((d) => d.online && d.name !== name);
    await Promise.all(others.map(async (d) => {
      const place = (await watched(d.name).catch(() => null))?.this_computer;
      if (place) peers.push({ ...place, name: d.name });
    }));
    if (!gone && seen) draw();
  })().catch(() => {});
}

function editTarget(target: string, plan: Plan, old?: Target, back: (target: string) => unknown = setUp, start?: Pick<Target, "name" | "address">) {
  const name = h("input");
  const address = h("input");
  const every = h("input");
  const misses = h("input");
  const link = select("Connection", [["", "Not known"], ["cable", "Cable"], ["wifi", "Wi-Fi"]], old?.link ?? "");
  const behind = (d: Target): boolean => d === old || plan.devices.some((x) => x.id === d.via && behind(x));
  const others = plan.devices.filter((d) => !behind(d)).toSorted((a, b) => a.name.localeCompare(b.name));
  const via = select("Connected to", [["", "The router"], ...others.map((d): [string, string] => [d.id, d.name])], others.some((d) => d.id === old?.via) ? old!.via! : "");
  show(old?.name ?? "Add device", "network", [
    card("Device", form("Save", [
      h("div", "pair", field("Name", "", name, { value: old?.name ?? start?.name ?? "", required: true, maxLength: 60, placeholder: "Front door camera" }),
        field("Address", "An IPv4 address or a network name", address, { value: old?.address ?? start?.address ?? "", required: true, placeholder: "192.168.1.20" })),
      h("div", "pair", link.el, via.el),
      p("These two are for the map. Computers with Plexar Remote report their own connection.", "hint"),
      h("div", "pair", field("Ping every, in seconds", "", every, { type: "number", min: "5", max: "86400", value: String(old?.every_secs ?? NEW_TARGET.every_secs), required: true }),
        field("Down after", "Pings in a row without an answer", misses, { type: "number", min: "1", max: "100", value: String(old?.misses ?? NEW_TARGET.misses), required: true })),
    ], () => {
      const d: Target = { id: old?.id ?? crypto.randomUUID(), name: name.value.trim(), address: address.value.trim(), every_secs: every.valueAsNumber, misses: misses.valueAsNumber, link: link.s.value as Wire || undefined, via: via.s.value || undefined };
      return savePlan(target, { ...plan, devices: [...plan.devices.filter((x) => x !== old), d] }, back);
    })),
    old !== undefined && card("Stop watching", h("div", "row", confirmButton("Remove device", "Remove it now?", () =>
      savePlan(target, { devices: plan.devices.filter((x) => x !== old).map((x) => x.via === old.id ? { ...x, via: undefined } : x), actions: plan.actions.map((a) => ({ ...a, devices: a.devices.filter((id) => id !== old.id) })) }, back)))),
  ], [button("Back", "", () => back(target))]);
  name.focus();
}

function editAction(target: string, plan: Plan, at = plan.actions.length) {
  const old = plan.actions[at] as Action | undefined;
  const name = h("input");
  const url = h("input");
  const headers = h("textarea", "mono");
  const content = h("textarea", "mono");
  const moment = select("When", [["down", "A device goes down"], ["up", "A device comes back up"], ["both", "Both"]], old?.when ?? "down");
  const method = select("Method", ["GET", "POST", "PUT", "PATCH", "DELETE"].map((m) => [m, m]), old?.method ?? "POST");
  const all = toggle("Every device, also ones added later", old?.all ?? true);
  const some = picker("Only these devices", "No devices yet", "None", plan.devices.map((d) => ({ value: d.id, label: d.name, note: d.address })), old?.devices ?? []);
  const sync = () => { some.el.hidden = all.box.checked; };
  all.box.onchange = sync;
  sync();
  headers.rows = 2;
  content.rows = 4;
  const read = (): Action => ({
    name: name.value.trim(), when: moment.s.value, all: all.box.checked, devices: some.value(), method: method.s.value, url: url.value.trim(),
    headers: headers.value.split("\n").filter((l) => l.trim()).map((l) => {
      const i = l.indexOf(":");
      if (i < 1) throw new Error("Write each header as Name: value");
      return [l.slice(0, i).trim(), l.slice(i + 1).trim()];
    }),
    body: content.value,
  });
  const result = p("");
  result.setAttribute("role", "status");
  show(old?.name ?? "Add action", "network", [
    card("API action", form("Save", [
      h("div", "pair", field("Name", "", name, { value: old?.name ?? "", required: true, maxLength: 60, placeholder: "Tell the team" }), moment.el),
      all.el, some.el,
      h("div", "pair", method.el, field("Web address", `${target} calls it, so an address on its own network works too`, url, { value: old?.url ?? "", required: true, placeholder: "https://…" })),
      field("Headers", "One on each line, for example Authorization: Bearer …", headers, { value: old?.headers.map(([k, v]) => `${k}: ${v}`).join("\n") ?? "" }),
      field("Body", "Sent as JSON unless a Content-Type header says otherwise", content, { value: old?.body ?? '{"text": "{name} ({address}) is {state}"}' }),
      p("You can use {name}, {address}, {state}, {time} and {computer} in the web address and the body.", "hint"),
    ], () => savePlan(target, { ...plan, actions: plan.actions.toSpliced(at, 1, read()) })),
    h("div", "row", confirmButton("Send a test", "Really call it now?", async () => {
      result.textContent = "Calling…";
      try {
        const r = await invoke<{ ok: boolean; message: string }>("call", { target, request: { op: "watch_try", action: read() } });
        result.className = r.ok ? "good" : "error";
        result.textContent = r.message;
      } catch (e) { result.className = "error"; result.textContent = plain(e); }
    }), result)),
    old !== undefined && card("Remove", h("div", "row", confirmButton("Remove action", "Remove it now?", () =>
      savePlan(target, { ...plan, actions: plan.actions.toSpliced(at, 1) })))),
  ], [button("Back", "", () => setUp(target))]);
  name.focus();
}

/** Shows any report as nested name and value pairs. */
function facts(v: unknown): HTMLElement {
  if (Array.isArray(v)) return v.length ? h("div", "facts-list", ...v.map(facts)) : h("span", "muted", "None");
  if (v !== null && typeof v === "object") {
    return h("dl", "facts", ...Object.entries(v).flatMap(([k, x]) => [h("dt", "", k.replaceAll("_", " ").replace(/ gib$/, " (GB)").replace(/ mib$/, " (MB)")), h("dd", "", facts(x))]));
  }
  return h("span", "", v === null ? "Not found" : v === true ? "Yes" : v === false ? "No" : String(v));
}

// ---- this computer ----

/** Lives outside the page, so moving around the app does not end a session. */
let session: { code: string; status: string; log: string[] } | null = null;
let lastEnd = "";

function describe(e: SupportEvent) {
  const r = e.request!;
  const what = r.op === "run" ? `Ran in ${r.shell}: ${r.command}`
    : r.op === "diagnose" ? `Checked ${r.check}`
    : r.op === "screen" ? "Started viewing and controlling your screen"
    : r.op === "close" ? `Closed ${r.name} (process ${r.pid})`
    : "Listed running programs";
  return `${new Date(e.unix_time! * 1000).toLocaleTimeString()}  ${what}`;
}

function onSupport(e: SupportEvent) {
  if (!session) return;
  if (e.ready) session.status = "Ready. Waiting for your support person.";
  else if (e.problem) session.status = e.problem;
  else if (e.request) session.log.unshift(describe(e));
  else if (e.ended) { session = null; lastEnd = "The support session has ended. Nobody can connect now."; }
  if (title.textContent === PAGES.help.label) getHelp();
}

function getHelp() {
  if (session) {
    const { code, status, log } = session;
    show("Get help", "help", [
      h("section", "card center", h("h2", "", "Your support code"),
        h("p", "bigcode", code), copyButton(code), p(status),
        p("Give it only to the support person you contacted. You will be asked before anyone connects. The session ends after 1 hour or when you close this app."),
        button("End session", "danger", async () => {
          await invoke("support_stop");
          session = null;
          lastEnd = "You ended the session. A command that was already running may still finish.";
          getHelp();
        })),
      card("What they have done", log.length ? h("pre", "activity", log.join("\n")) : p("Nothing yet.")),
    ]);
    return;
  }
  const hub = h("input");
  show("Get help", "help", [card("Let someone help you",
    lastEnd !== "" && p(lastEnd, "notice"),
    p("You get a one-time code to read to your support person. They can see and control your screen, run commands, see and change files, and close programs on this computer, but only after you click Yes."),
    p("Only do this if you contacted them. If someone called you unexpectedly, stop here.", "notice"),
    form("Get a code", app.hub ? [] : [field("Hub address", "Ask your support person for this", hub, { required: true, placeholder: "wss://hub.example.com" })], async () => {
      // Set first: the hub can answer before the code comes back.
      session = { code: "", status: "Connecting…", log: [] };
      try {
        session.code = await invoke<string>("support_start", { hub: app.hub ?? hub.value.trim() });
      } catch (e) { session = null; throw e; }
      lastEnd = "";
      getHelp();
    }))]);
}

function joinPage() {
  const link = h("textarea", "mono");
  link.rows = 2;
  show("Join with a link", "join", [card("Join with a link",
    p("Paste the link you were sent. You see what it does before anything changes."),
    form("Continue", [field("Join link", "", link, { required: true, placeholder: "https://…/join#…" })], () => confirmJoin(link.value)))]);
  link.focus();
}

async function confirmJoin(link: string) {
  const { by, about, managed, helper } = await invoke<Invite>("read_link", { link });
  const news = p("");
  show(`${by} invited you`, "join", [card(managed ? `Let ${by} help on this computer?` : "Help on other computers?",
    managed && p(`${by}, and the helpers they choose, will be able to see and control this screen, run commands and open files here.`, "notice"),
    managed && p(about?.ask
      ? "While you are using this computer, they have to ask you first, and your yes lasts an hour. When it is locked or nobody has touched it for 10 minutes, they can connect without asking, and you see a message when you return."
      : "They can connect at any time without asking you."),
    managed && p("A bar at the top of the screen shows who is viewing it. Point at it to disconnect them. They can check this computer's health without asking."),
    managed && p(`It will be listed as ${about?.name}${about?.group ? ` in ${about.group}` : ""}.`),
    managed && p("Windows asks for an administrator's approval. It lets them help at the lock screen and with administrator prompts."),
    helper && p(`You will be able to control the computers ${by} gave you.`),
    p(`Only continue if you know ${by} and expected this.`),
    h("div", "row", button(managed ? "Allow" : "Join", "primary", async () => {
      news.textContent = "Joining…";
      try {
        const done = await invoke<string>("join", { link });
        await refresh();
        buildShell();
        go(helper ? "computers" : "managed");
        toast(done);
      } catch (e) { news.textContent = `${plain(e)}.`; }
    }), button("Cancel", "", async () => {
      await invoke("forget_invite");
      joinPage();
    })),
    news)]);
}

function managedAccess() {
  const m = app.managed;
  if (!m?.by) {
    show("Managed access", "managed", [card("Nobody manages this computer",
      mayAddThis() ? p("Add it to your list to reach it from your other computers, also when it is locked. Windows asks for your approval once.") : p("With a join link from someone you trust, they can help you here."),
      h("div", "row", mayAddThis() ? addThisComputer() : button("Join with a link", "primary", () => go("join"))))]);
    return;
  }
  show("Managed access", "managed", [
    card(`Managed by ${m.by}`,
      p(`${m.by} decides who can connect to this computer. A bar at the top of the screen shows who is viewing it. Point at it to disconnect them.`),
      p("Removing the Plexar Remote app does not stop managed access. Stop it here first."),
      h("div", "row", confirmButton("Stop managed access", "Stop it now?", async () => {
        await invoke("unmanage");
        await refresh();
        managedAccess();
        toast("Nobody can connect any more");
      }))),
    card("Administrator access", ...(m.admin ? [
      p("On. Helpers can sign in from the lock screen, answer administrator prompts and run commands with full rights. It starts with Windows, before anyone signs in.", "good"),
    ] : [
      p("Without this, helpers are shut out whenever this computer is locked, restarted or showing an administrator prompt."),
      p("Turning it on gives them full control of this computer, including every user's files. Windows asks an administrator to approve it once.", "notice"),
      h("div", "row", button("Turn on administrator access", "primary", async () => {
        await invoke("enable_admin");
        await refresh();
        managedAccess();
        toast("Administrator access is on");
      })),
    ])),
  ]);
}

// ---- this app ----

function aiTools() {
  const [script, program] = app.mcp;
  const config = { mcpServers: { "plexar-remote": { command: "node", args: [script, program] } } };
  show("AI tools", "ai", [
    card("Let an AI assistant help with support",
      p("It can list your computers, run the health checks, close programs and run commands, on managed computers and with support codes. Administrator commands are a separate tool, so your assistant can ask about them separately."),
      p("Keep your assistant asking before it runs a command or closes a program. Command output goes to your AI provider and can contain private information.", "notice")),
    card("Claude Code", p("Run this once. It needs Node.js 24 or newer."), copyBox(`claude mcp add plexar-remote -- node "${script}" "${program}"`)),
    card("Other assistants", p("Add this to the assistant's MCP settings."), copyBox(JSON.stringify(config, null, 2))),
  ]);
}

async function settings() {
  const hub = h("input");
  const token = h("input");
  const name = h("input");
  const me = app.helper;
  show("Settings", "settings", [
    isServer() && card("Your name", p("People see it when you connect to their computer."),
      form("Save", [field("Name", "", name, { value: me!.name, required: true, maxLength: 60 })], async () => {
        await invoke("set_name", { name: name.value });
        await refresh();
        toast("Saved");
      })),
    (!me || me.server) && card("Hub",
      p(me ? "This computer is the server: it keeps the list of computers and people." : "Only for the one computer that will manage the others, the server. Everyone else uses a join link."),
      form("Save", [
        field("Hub address", "", hub, { required: true, value: app.hub ?? "", placeholder: "wss://hub.example.com" }),
        field("Hub token", me ? "Saved. Leave empty to keep it." : "The secret your hub was started with", token, { type: "password", required: !me }),
      ], async () => {
        await invoke("set_hub", { hub: hub.value.trim(), token: token.value.trim() || null });
        await refresh();
        buildShell();
        settings();
        toast("Connected to the hub and saved");
      })),
    me && card("Forget this hub",
      p(me.server ? "This app stops managing every computer in your list. A copy of your keys stays on this computer." : `This app can no longer control the computers ${me.by} gave you.`),
      h("div", "row", confirmButton("Forget this hub", "Forget it now?", async () => {
        await invoke("forget_hub");
        await refresh();
        buildShell();
        settings();
      }))),
    card("About", p(`Plexar Remote ${app.version}. New versions install by themselves when the app starts.`)),
  ]);
}

// ---- start ----

try {
  await refresh();
  buildShell();
  await listen<SupportEvent>("support", (e) => onSupport(e.payload));
  await listen<string>("update", (e) => { app.update = e.payload; showUpdate(); });
  // The Tools button in a screen window.
  await listen<{ target: string; support: boolean }>("tools", (e) => machine(e.payload.target, e.payload.support));
  go(app.support_only ? "help" : app.helper ? "computers" : app.managed?.by ? "managed" : "join");
  // Opened by an installer that was made for this computer.
  if (app.invite) await confirmJoin(app.invite).catch((e) => toast(plain(e)));
} catch (e) {
  document.body.append(p(`Plexar Remote could not start: ${plain(e)}`, "fatal"));
}
