// The window the person at a computer sees when someone is helping them. The other end is app/src-tauri/src/chat.rs.
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import "./styles.css";

const $ = <T extends HTMLElement>(id: string) => document.getElementById(id) as T;
const log = $("log");
const box = $<HTMLTextAreaElement>("text");
const send = $<HTMLButtonElement>("send");

// chat.rs puts the helper's name on the window before the page runs.
const helper = (window as unknown as { __HELPER__?: string }).__HELPER__ || "Your helper";
$("title").textContent = `${helper} from Plexar Remote`;

function add(text: string, mine: boolean) {
  const row = document.createElement("div");
  row.className = mine ? "msg mine" : "msg";
  if (!mine) {
    const who = document.createElement("span");
    who.className = "who";
    who.textContent = helper;
    row.append(who);
  }
  row.append(document.createTextNode(text));
  log.append(row);
  log.scrollTop = log.scrollHeight;
}

async function submit() {
  const text = box.value.trim();
  if (!text || box.disabled) return;
  box.value = "";
  add(text.slice(0, 4000), true);
  await invoke("chat_send", { text }).catch(() => {});
}

$("form").addEventListener("submit", (e) => { e.preventDefault(); void submit(); });
box.addEventListener("keydown", (e) => {
  if (e.key === "Enter" && !e.shiftKey && !e.isComposing) { e.preventDefault(); void submit(); }
});

const listening = [listen<{ from: string; text: string }>("chat", (e) => add(String(e.payload.text), false)), listen("chat_end", () => {
  const status = $("status");
  status.textContent = `${helper} left the chat.`;
  status.hidden = false;
  box.disabled = send.disabled = true;
})];
void Promise.all(listening).then(() => invoke("chat_ready"));
box.focus();
