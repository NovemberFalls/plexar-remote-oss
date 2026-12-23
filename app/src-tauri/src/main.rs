//! The desktop app. Everything it does goes through the same library as the command line and the MCP server.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use plexar_remote::agent::{self, Consent};
use plexar_remote::fleet::{self, About, Fleet, Reach};
use plexar_remote::invite::{self, Link};
use plexar_remote::operator::{self, Operator};
use plexar_remote::{BUILT_IN_HUB, exec::Request, files, screen, update};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;
use tauri::async_runtime::JoinHandle;
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::{
    AppHandle, Emitter, Manager, RunEvent, State, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent,
};
use tauri_plugin_updater::{Update, UpdaterExt};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

mod ai;
mod chat;
mod launch;

type Reply<T> = Result<T, String>;

/// The support session this computer is offering, if any.
#[derive(Default)]
struct Support(Mutex<Option<JoinHandle<()>>>);

/// Screen windows by label. A window can only reach the computer it was opened for.
#[derive(Default)]
struct Screens(Mutex<HashMap<String, Screen>>);

struct Screen {
    target: String,
    name: String,
    /// False when the window only watches.
    control: bool,
    monitor: Option<String>,
    /// Present while connected. Dropping it ends the connection.
    events: Option<UnboundedSender<String>>,
}

/// A newer version of this app that waits for the person, because something was open.
#[derive(Default)]
struct Ready(Mutex<Option<String>>);

fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// The programs installed beside the app.
fn beside(name: &str) -> Reply<PathBuf> {
    Ok(std::env::current_exe().map_err(text)?.with_file_name(name))
}

/// Never includes the hub token or a private key.
#[tauri::command]
fn state(ready: State<'_, Ready>) -> Reply<Value> {
    let operator: Option<Operator> =
        if operator::exists().map_err(text)? { Some(operator::load().map_err(text)?) } else { None };
    let managed = agent::device().map_err(text)?;
    let hub = BUILT_IN_HUB.or(operator.as_ref().map(|o| &*o.hub)).or(managed.as_ref().map(|m| &*m.hub));
    Ok(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "support_only": BUILT_IN_HUB.is_some(),
        "hub": hub,
        "update": *ready.0.lock().unwrap(),
        "helper": operator.as_ref().map(|o| json!({ "name": o.name, "server": o.is_server(), "by": o.from.as_ref().map(|f| &f.by) })),
        "managed": managed.as_ref().map(|m| json!({ "hub": m.hub, "by": m.from.as_ref().map(|f| &f.1), "admin": m.version.is_some() })),
        "invite": invited(),
        "mcp": launch::mcp_paths()?,
    }))
}

/// The installer leaves its own name here.
fn installed_from() -> Reply<PathBuf> {
    beside("installed-from.txt")
}

fn invited() -> Option<String> {
    invite::code_in_file_name(&std::fs::read_to_string(installed_from().ok()?).ok()?)
}

#[tauri::command]
fn forget_invite() -> Reply<()> {
    let file = installed_from()?;
    if file.exists() { std::fs::remove_file(file).map_err(text) } else { Ok(()) }
}

#[tauri::command]
async fn set_hub(hub: String, token: Option<String>) -> Reply<()> {
    operator::set_hub(&hub, token.as_deref()).await.map_err(text)
}

#[tauri::command]
async fn set_name(name: String) -> Reply<()> {
    operator::rename(&name).await.map_err(text)
}

#[tauri::command]
fn forget_hub() -> Reply<()> {
    operator::forget().map_err(text)
}

fn load() -> Reply<Operator> {
    operator::load().map_err(text)
}

#[tauri::command]
async fn devices() -> Reply<Value> {
    operator::devices(&load()?).await.map_err(text)
}

/// The people who may help.
#[tauri::command]
async fn people() -> Reply<Value> {
    operator::people(&load()?).await.map_err(text)
}

#[tauri::command]
fn groups() -> Reply<Vec<String>> {
    Ok(fleet::load().map_err(text)?.groups)
}

/// Makes a group when `old` is empty, otherwise renames it. `devices` are then the computers in it.
#[tauri::command]
async fn set_group(old: String, name: String, devices: Vec<String>) -> Reply<()> {
    fleet::edit(&load()?, |f| f.set_group(&old, &name, &devices)).await.map_err(text)
}

#[tauri::command]
async fn remove_group(name: String) -> Reply<()> {
    let gone = |f: &mut Fleet| {
        f.remove_group(&name);
        Some(())
    };
    edit(gone).await
}

async fn edit<T>(change: impl FnOnce(&mut Fleet) -> Option<T>) -> Reply<T> {
    let gone = "that is no longer in the list";
    fleet::edit(&load()?, |f| change(f).ok_or(gone.into())).await.map_err(text)
}

#[tauri::command]
async fn add_computer(about: About, reach: Option<Reach>) -> Reply<Link> {
    invite::computer(&load()?, about, reach).await.map_err(text)
}

#[tauri::command]
async fn add_this_computer() -> Reply<()> {
    invite::this_computer(&load()?, &beside("plexar-remote.exe")?).await.map_err(text)
}

#[tauri::command]
async fn invite_computer(id: String) -> Reply<Link> {
    invite::computer_again(&load()?, &id).await.map_err(text)
}

#[tauri::command]
async fn edit_computer(id: String, about: About) -> Reply<()> {
    edit(|f| f.devices.iter_mut().find(|d| d.id == id).map(|d| d.about = about)).await
}

#[tauri::command]
async fn remove_computer(id: String) -> Reply<()> {
    edit(|f| f.devices.iter().position(|d| d.id == id).map(|i| drop(f.devices.remove(i)))).await
}

/// With `old`, replaces that person and what they could use.
#[tauri::command]
async fn add_person(name: String, reach: Reach, old: Option<String>) -> Reply<Link> {
    invite::person(&load()?, name, reach, old.as_deref()).await.map_err(text)
}

#[tauri::command]
async fn edit_person(key: String, name: String, reach: Reach) -> Reply<()> {
    edit(|f| f.helpers.iter_mut().find(|h| h.key == key).map(|h| (h.name, h.reach) = (name, reach))).await
}

#[tauri::command]
async fn remove_person(key: String) -> Reply<()> {
    edit(|f| f.helpers.iter().position(|h| h.key == key).map(|i| drop(f.helpers.remove(i)))).await
}

#[tauri::command]
async fn save_installer(code: String, user: String) -> Reply<PathBuf> {
    tauri::async_runtime::spawn_blocking(move || update::save_installer(&code, &user).map_err(text))
        .await
        .map_err(text)?
}

#[tauri::command]
async fn call(target: String, request: Request) -> Reply<Value> {
    let op = load()?;
    let reply = operator::call(&op, &target, &request).await.map_err(text)?;
    match reply["error"].as_str() {
        Some(e) => Err(e.into()),
        None => Ok(reply),
    }
}

/// Opens a window that shows the computer's screen.
#[tauri::command]
async fn screen_open(app: AppHandle, target: String, name: String, control: Option<bool>) -> Reply<()> {
    open_screen(&app, target, name, control.unwrap_or(true), None)
}

/// What the window was opened for: which computer, whether it may control it, and whether it is a support session.
#[tauri::command]
fn screen_mode(window: WebviewWindow, screens: State<'_, Screens>) -> Reply<Value> {
    let all = screens.0.lock().unwrap();
    let s = all.get(window.label()).ok_or("this is not a screen window")?;
    Ok(json!({ "control": s.control, "target": s.target, "name": s.name, "support": s.name == "Support session" }))
}

/// Opens another of the same computer's monitors in its own window.
#[tauri::command]
async fn screen_another(window: WebviewWindow, screens: State<'_, Screens>, monitor: String) -> Reply<()> {
    let (target, name, control) = {
        let all = screens.0.lock().unwrap();
        let s = all.get(window.label()).ok_or("this is not a screen window")?;
        (s.target.clone(), s.name.clone(), s.control)
    };
    open_screen(window.app_handle(), target, name, control, Some(monitor))
}

/// Says in the title which monitor the window shows, so several windows can be told apart.
#[tauri::command]
fn screen_shows(window: WebviewWindow, screens: State<'_, Screens>, monitor: u32) -> Reply<()> {
    let name = screens.0.lock().unwrap().get(window.label()).ok_or("this is not a screen window")?.name.clone();
    window.set_title(&format!("{name} - monitor {monitor} - Plexar Remote")).map_err(text)
}

fn open_screen(app: &AppHandle, target: String, name: String, control: bool, monitor: Option<String>) -> Reply<()> {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
    let label = format!("screen-{}", NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    let screens = app.state::<Screens>();
    let title = format!("{name} - Plexar Remote");
    screens.0.lock().unwrap().insert(label.clone(), Screen { target, name, control, monitor, events: None });
    WebviewWindowBuilder::new(app, &label, WebviewUrl::App("screen.html".into()))
        .title(title)
        .inner_size(1280.0, 800.0)
        .min_inner_size(480.0, 320.0)
        .build()
        .map(drop)
        .map_err(text)
}

/// Connects and stays until the connection ends. `monitor` is what the window showed last, if anything.
#[tauri::command]
async fn screen_start(
    window: WebviewWindow,
    screens: State<'_, Screens>,
    to: Channel<InvokeResponseBody>,
    monitor: Option<String>,
    max_side: u32,
) -> Reply<()> {
    let (tx, rx) = unbounded_channel();
    let (target, monitor) = {
        let mut all = screens.0.lock().unwrap();
        let s = all.get_mut(window.label()).ok_or("this is not a screen window")?;
        s.events = Some(tx);
        (s.target.clone(), monitor.or(s.monitor.clone()))
    };
    let op = load()?;
    let ch = operator::connect(&op, &target, &Request::Screen { monitor, max_side }).await.map_err(text)?;
    screen::view(ch, |m| drop(to.send(InvokeResponseBody::Raw(m))), rx).await.map_err(text)
}

#[tauri::command]
fn screen_send(window: WebviewWindow, screens: State<'_, Screens>, events: Vec<Value>) -> Reply<()> {
    let all = screens.0.lock().unwrap();
    let to = all.get(window.label()).and_then(|s| s.events.as_ref()).ok_or("not connected")?;
    events.iter().try_for_each(|e| to.send(e.to_string())).map_err(text)
}

#[tauri::command]
fn screen_fullscreen(window: WebviewWindow, on: bool) -> Reply<()> {
    window.set_fullscreen(on).map_err(text)
}

/// Opens the main window on this computer's tools.
#[tauri::command]
fn screen_tools(window: WebviewWindow, screens: State<'_, Screens>) -> Reply<()> {
    let (target, name) = {
        let all = screens.0.lock().unwrap();
        let s = all.get(window.label()).ok_or("this is not a screen window")?;
        (s.target.clone(), s.name.clone())
    };
    let main = window.app_handle().get_webview_window("main").ok_or("the main window is closed")?;
    let _ = main.unminimize();
    main.set_focus().map_err(text)?;
    // Support sessions open their screen under this name; see main.ts.
    main.emit_to("main", "tools", json!({ "target": target, "support": name == "Support session" })).map_err(text)
}

/// The Windows clipboard format for UTF-16 text.
const CF_UNICODETEXT: u32 = 13;

/// The text on this computer's clipboard, if it holds text.
#[tauri::command]
fn clip_get() -> Reply<Option<String>> {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    // SAFETY: the clipboard stays open until closed below; the memory is only read while locked.
    unsafe {
        OpenClipboard(None).map_err(text)?;
        let out = GetClipboardData(CF_UNICODETEXT).ok().and_then(|data| {
            let mem = HGLOBAL(data.0);
            let p = GlobalLock(mem).cast::<u16>();
            if p.is_null() {
                return None;
            }
            // The text ends at its first zero, never past the block.
            let len = (0..GlobalSize(mem) / 2).take_while(|&i| *p.add(i) != 0).count();
            let t = String::from_utf16_lossy(std::slice::from_raw_parts(p, len));
            let _ = GlobalUnlock(mem);
            Some(t)
        });
        let _ = CloseClipboard();
        Ok(out)
    }
}

#[tauri::command]
fn clip_set(text: String) -> Reply<()> {
    use windows::Win32::Foundation::{GlobalFree, HANDLE};
    use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
    let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    // SAFETY: the clipboard is open until closed below; the block is filled while locked and, on success, owned by the clipboard.
    unsafe {
        OpenClipboard(None).map_err(self::text)?;
        let done = (|| {
            EmptyClipboard()?;
            let mem = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2)?;
            let dest = GlobalLock(mem).cast::<u16>();
            if dest.is_null() {
                let _ = GlobalFree(Some(mem));
                return Err(windows::core::Error::from_thread());
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), dest, wide.len());
            let _ = GlobalUnlock(mem);
            SetClipboardData(CF_UNICODETEXT, Some(HANDLE(mem.0))).inspect_err(|_| _ = GlobalFree(Some(mem))).map(drop)
        })();
        let _ = CloseClipboard();
        done.map_err(self::text)
    }
}

/// Files coming from the other computer, by window and transfer number, written as they arrive so none is held in
/// memory. Each window counts from 1.
#[derive(Default)]
struct Downloads(Mutex<HashMap<(String, u32), (std::fs::File, PathBuf)>>);

/// Characters that show nothing or turn the text around, so that "fdp.exe" can look like "exe.pdf".
fn disguises(c: char) -> bool {
    matches!(c, '\u{ad}' | '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
}

/// The folders the helper chose, with the window each was chosen in.
#[derive(Default)]
struct Chosen(Mutex<Vec<(String, PathBuf)>>);

/// Asks where to save, in Windows' own box. The page gets a number to pass to `file_begin` and never names a folder
/// itself, so a flaw in it cannot write to, say, the Startup folder.
#[tauri::command]
async fn choose_folder(window: WebviewWindow) -> Reply<Option<usize>> {
    let owner = window.hwnd().map_err(text)?.0 as usize;
    let Some(path) = tauri::async_runtime::spawn_blocking(move || pick_folder(owner)).await.map_err(text)?? else {
        return Ok(None);
    };
    let chosen = window.state::<Chosen>();
    let mut all = chosen.0.lock().unwrap();
    all.push((window.label().into(), path));
    Ok(Some(all.len() - 1))
}

fn pick_folder(owner: usize) -> Reply<Option<PathBuf>> {
    use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
    use windows::Win32::System::Com::*;
    use windows::Win32::UI::Shell::{
        FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH,
    };
    let show = || -> windows::core::Result<PathBuf> {
        // SAFETY: COM is ready on this thread; the returned string is copied and then freed once.
        unsafe {
            let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            dialog.SetOptions(dialog.GetOptions()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)?;
            dialog.SetTitle(windows::core::w!("Save to this folder"))?;
            dialog.Show(Some(HWND(owner as *mut _)))?;
            let name = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
            let path = String::from_utf16_lossy(name.as_wide());
            CoTaskMemFree(Some(name.0.cast()));
            Ok(path.into())
        }
    };
    // SAFETY: undone below, on the same thread, after everything made in between is gone.
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok().map_err(text)?;
    let picked = show();
    unsafe { CoUninitialize() };
    match picked {
        Ok(path) => Ok(Some(path)),
        Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => Ok(None),
        Err(e) => Err(text(e)),
    }
}

/// Starts a file the other computer is sending, in the folder `choose_folder` numbered. `name` is the one the helper
/// clicked in the other computer's list, so it is cleaned; anything that is not a plain file name becomes "file".
/// The file is marked as from the internet before anything is in it, so Windows warns before opening it.
#[tauri::command]
fn file_begin(
    window: WebviewWindow,
    downloads: State<'_, Downloads>,
    chosen: State<'_, Chosen>,
    id: u32,
    name: String,
    folder: usize,
) -> Reply<PathBuf> {
    let bad = |c: char| c.is_control() || disguises(c) || "<>:\"/\\|?*".contains(c);
    let cleaned: String = name.chars().map(|c| if bad(c) { '_' } else { c }).collect();
    let name = files::safe_name(cleaned.trim().trim_end_matches(['.', ' '])).unwrap_or_else(|_| "file".into());
    let dir = match chosen.0.lock().unwrap().get(folder) {
        Some((label, dir)) if label == window.label() => dir.clone(),
        _ => return Err("choose a folder first".into()),
    };
    loop {
        let path = files::unique(&dir, &name);
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(f) => {
                let mut zone = path.clone().into_os_string();
                zone.push(":Zone.Identifier");
                if std::fs::write(&zone, "[ZoneTransfer]\r\nZoneId=3\r\n").is_err() {
                    drop(f);
                    let _ = std::fs::remove_file(&path);
                    return Err("it could not be marked as downloaded, so it was not kept".into());
                }
                downloads.0.lock().unwrap().insert((window.label().into(), id), (f, path.clone()));
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(text(e)),
        }
    }
}

/// The next piece, as the request body. The transfer number comes in the `x-id` header.
#[tauri::command]
fn file_append(window: WebviewWindow, downloads: State<'_, Downloads>, request: tauri::ipc::Request<'_>) -> Reply<()> {
    let tauri::ipc::InvokeBody::Raw(data) = request.body() else { return Err("no file data".into()) };
    let id: u32 = request.headers().get("x-id").and_then(|v| v.to_str().ok()?.parse().ok()).ok_or("no transfer")?;
    let mut open = downloads.0.lock().unwrap();
    let (file, _) = open.get_mut(&(window.label().into(), id)).ok_or("that transfer has ended")?;
    std::io::Write::write_all(file, data).map_err(text)
}

/// Ends a transfer and says where the file is kept, if it is. An unfinished one is deleted.
#[tauri::command]
fn file_end(window: WebviewWindow, downloads: State<'_, Downloads>, id: u32, keep: bool) -> Reply<Option<PathBuf>> {
    let ended = downloads.0.lock().unwrap().remove(&(window.label().into(), id));
    let (file, path) = ended.ok_or("that transfer has ended")?;
    drop(file);
    if keep {
        return Ok(Some(path));
    }
    let _ = std::fs::remove_file(&path);
    Ok(None)
}

/// Shows a saved file in Explorer.
#[tauri::command]
fn show_in_folder(path: String) -> Reply<()> {
    use std::os::windows::process::CommandExt;
    // One argument, so the path is never split or read as a command.
    let explorer = PathBuf::from(std::env::var("SystemRoot").map_err(text)?).join("explorer.exe");
    std::process::Command::new(explorer).raw_arg(format!("/select,\"{path}\"")).spawn().map(drop).map_err(text)
}

/// Wraps `ai.rs`, which has no Tauri code of its own.
#[tauri::command]
fn ai_settings() -> Reply<Value> {
    ai::ai_settings()
}

#[tauri::command]
fn ai_set(provider: String, key: Option<String>, model: String, effort: String, url: String) -> Reply<()> {
    ai::ai_set(provider, key, model, effort, url)
}

#[tauri::command]
async fn ai_models(provider: String, key: Option<String>, url: String) -> Reply<Vec<Value>> {
    ai::ai_models(provider, key, url).await
}

#[tauri::command]
async fn ai_turn(target: String, messages: Value) -> Reply<Value> {
    ai::ai_turn(target, messages).await
}

/// The screen window whose keys all go to the other computer while it is in front, Windows keys included.
static IMMERSIVE: Mutex<Option<(usize, WebviewWindow)>> = Mutex::new(None);

#[tauri::command]
fn screen_immersive(window: WebviewWindow, on: bool) -> Reply<()> {
    static HOOK: std::sync::Once = std::sync::Once::new();
    HOOK.call_once(|| {
        std::thread::spawn(keyboard_hook);
    });
    let hwnd = window.hwnd().map_err(text)?.0 as usize;
    let mut now = IMMERSIVE.lock().unwrap();
    if on {
        *now = Some((hwnd, window));
    } else if now.as_ref().is_some_and(|(h, _)| *h == hwnd) {
        *now = None;
    }
    Ok(())
}

/// Keys whose press went to the other computer. A release of any other key stays here, or Windows would think a key
/// held since before is still down.
static TAKEN: Mutex<std::collections::BTreeSet<(u32, bool)>> = Mutex::new(std::collections::BTreeSet::new());

/// A low-level hook sees keys before Windows acts on them, so Alt+Tab and the Windows key can be passed on.
fn keyboard_hook() {
    use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::*;
    unsafe extern "system" fn keys(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32
            && let Some((hwnd, win)) = IMMERSIVE.lock().unwrap().as_ref()
        {
            // SAFETY: Windows passes this structure for WH_KEYBOARD_LL.
            let k = unsafe { &*(l.0 as *const KBDLLHOOKSTRUCT) };
            let front = unsafe { GetForegroundWindow() }.0 as usize == *hwnd;
            if front && k.flags.0 & LLKHF_INJECTED.0 == 0 {
                let down = matches!(w.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
                let extended = k.flags.0 & LLKHF_EXTENDED.0 != 0;
                let key = (k.scanCode, extended);
                let mut taken = TAKEN.lock().unwrap();
                let ours = down || taken.contains(&key);
                if down {
                    taken.insert(key);
                } else {
                    taken.remove(&key);
                }
                if ours {
                    let _ = win.emit_to(
                        win.label(),
                        "key",
                        json!({ "scan": k.scanCode, "extended": extended, "down": down }),
                    );
                    return LRESULT(1);
                }
            }
        }
        unsafe { CallNextHookEx(None, code, w, l) }
    }
    // SAFETY: the hook lives as long as this thread, which pumps messages for it.
    unsafe {
        if SetWindowsHookExW(WH_KEYBOARD_LL, Some(keys), None, 0).is_err() {
            return;
        }
        let mut m = MSG::default();
        while GetMessageW(&mut m, None, 0, 0).as_bool() {}
    }
}

/// What a link would do, before doing it.
#[tauri::command]
async fn read_link(link: String) -> Reply<Value> {
    let i = invite::read(&link).await.map_err(text)?;
    Ok(json!({ "by": i.from, "about": i.about, "managed": i.device, "helper": i.helper }))
}

#[tauri::command]
async fn join(link: String) -> Reply<String> {
    let news = invite::join(&link, &beside("plexar-remote.exe")?).await.map_err(text)?;
    forget_invite()?;
    Ok(news)
}

/// Async, so the window keeps working while Windows asks for approval.
#[tauri::command]
async fn unmanage() -> Reply<()> {
    agent::unmanage(&beside("plexar-remote.exe")?).map_err(text)
}

#[tauri::command]
async fn enable_admin() -> Reply<()> {
    agent::enable_admin(&beside("plexar-remote.exe")?).map_err(text)
}

/// Returns the code to read out. Progress arrives as `support` events.
#[tauri::command]
fn support_start(app: AppHandle, support: State<'_, Support>, hub: String) -> Reply<String> {
    let hub = BUILT_IN_HUB.map_or(hub, Into::into);
    let code = agent::new_support_code().map_err(text)?;
    let secret = code.replace('-', "");
    let show = {
        let app = app.clone();
        move |v: &Value| drop(app.emit("support", v))
    };
    let task = tauri::async_runtime::spawn(async move {
        agent::run_support(&hub, &secret, Consent::new(agent::ask_user, show)).await;
        let _ = app.emit("support", json!({ "ended": true }));
    });
    if let Some(old) = support.0.lock().unwrap().replace(task) {
        old.abort();
    }
    Ok(code)
}

#[tauri::command]
fn support_stop(support: State<'_, Support>) {
    if let Some(task) = support.0.lock().unwrap().take() {
        task.abort();
    }
}

/// Installs a newer version when the app starts. Later on it waits until the person says so.
async fn keep_updated(app: AppHandle) {
    let mut starting = true;
    loop {
        if let Ok(Some(new)) = newer(&app).await {
            // Nothing is open yet that closing the app could interrupt.
            if !starting || install(&app, &new).await.is_err() {
                *app.state::<Ready>().0.lock().unwrap() = Some(new.version.clone());
                let _ = app.emit("update", new.version);
            }
        }
        starting = false;
        tokio::time::sleep(Duration::from_secs(6 * 60 * 60)).await;
    }
}

async fn newer(app: &AppHandle) -> tauri_plugin_updater::Result<Option<Update>> {
    // Windows closes the app from here. Someone helping this computer may be holding a key.
    app.updater_builder().on_before_exit(screen::let_go).build()?.check().await
}

/// Ends the app, which starts again as the new version.
async fn install(app: &AppHandle, new: &Update) -> Reply<()> {
    let file = new.download(|_, _| {}, || {}).await.map_err(text)?;
    // The updater checks who signed the file, not which version it is, so an old release could pose as a new one.
    update::verify(update::KEY, &file, &new.signature, &format!("PlexarRemoteSetup_{}.exe", new.version))
        .map_err(text)?;
    let helped = app.state::<Support>().0.lock().unwrap().as_ref().is_some_and(|t| !t.inner().is_finished());
    let busy = app.webview_windows().len() > 1 || helped;
    if busy {
        return Err("Close the open screens and the support session first".into());
    }
    new.install(file).map_err(text)
}

#[tauri::command]
async fn update_now(app: AppHandle) -> Reply<()> {
    let new = newer(&app).await.map_err(text)?.ok_or("this is already the newest version")?;
    install(&app, &new).await
}

fn main() {
    let context = tauri::generate_context!();
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() == Some("chat") {
        return chat::run(args.next().unwrap_or_else(|| "Your helper".into()), context);
    }
    let single = tauri_plugin_single_instance::init(|app, _, _| {
        if let Some(w) = app.get_webview_window("main") {
            let _ = w.unminimize();
            let _ = w.set_focus();
        }
    });
    let app = tauri::Builder::default()
        .manage(Support::default())
        .manage(Screens::default())
        .manage(Ready::default())
        .manage(Downloads::default())
        .manage(Chosen::default())
        .plugin(single)
        .on_window_event(|window, event| {
            if let WindowEvent::Destroyed = event {
                window.state::<Screens>().0.lock().unwrap().remove(window.label());
                for (_, (file, path)) in
                    window.state::<Downloads>().0.lock().unwrap().extract_if(|(label, _), _| label == window.label())
                {
                    drop(file);
                    let _ = std::fs::remove_file(path);
                }
                let mut immersive = IMMERSIVE.lock().unwrap();
                if immersive.as_ref().is_some_and(|(_, w)| w.label() == window.label()) {
                    *immersive = None;
                }
            }
        });
    // The file sent to people can only offer a support session, whatever its page asks for.
    let app = if BUILT_IN_HUB.is_some() {
        app.invoke_handler(tauri::generate_handler![state, support_start, support_stop])
    } else {
        app.plugin(tauri_plugin_updater::Builder::new().build())
            .setup(|app| {
                ai::forget_leftovers();
                // Without it the app still works, with the permissions the folder already had.
                if let Err(e) = plexar_remote::keep_private() {
                    eprintln!("{e}");
                }
                tauri::async_runtime::spawn(keep_updated(app.handle().clone()));
                Ok(())
            })
            .invoke_handler(guarded(Box::new(tauri::generate_handler![
                state,
                screen_open,
                screen_mode,
                screen_another,
                screen_shows,
                screen_start,
                screen_send,
                screen_fullscreen,
                screen_tools,
                screen_immersive,
                read_link,
                join,
                forget_invite,
                set_hub,
                set_name,
                forget_hub,
                devices,
                people,
                groups,
                set_group,
                remove_group,
                add_computer,
                add_this_computer,
                invite_computer,
                edit_computer,
                remove_computer,
                add_person,
                edit_person,
                remove_person,
                save_installer,
                call,
                unmanage,
                enable_admin,
                support_start,
                support_stop,
                update_now,
                clip_get,
                clip_set,
                choose_folder,
                file_begin,
                file_append,
                file_end,
                show_in_folder,
                launch::launch_agent,
                ai_settings,
                ai_set,
                ai_models,
                ai_turn
            ])))
    };
    app.build(context).expect("the app could not start").run(|_, event| {
        // Someone helping this computer may be holding a key.
        if let RunEvent::Exit = event {
            screen::let_go();
            ai::forget_leftovers();
        }
    });
}

type Handler = Box<dyn Fn(tauri::ipc::Invoke) -> bool + Send + Sync>;

/// Refuses what a screen window has no business asking, so a flaw in the page that shows another computer's text
/// cannot reach the other computers or the settings.
fn guarded(all: Handler) -> Handler {
    Box::new(move |invoke| {
        let label = invoke.message.webview_ref().label().to_string();
        let own =
            invoke.message.webview_ref().state::<Screens>().0.lock().unwrap().get(&label).map(|s| s.target.clone());
        let asked = match invoke.message.payload() {
            tauri::ipc::InvokeBody::Json(v) => v["target"].as_str(),
            _ => None,
        };
        if may_ask(&label, own.as_deref(), invoke.message.command(), asked) {
            return all(invoke);
        }
        invoke.resolver.reject("this window may not do that");
        true
    })
}

fn may_ask(label: &str, own: Option<&str>, command: &str, target: Option<&str>) -> bool {
    const SCREEN: [&str; 12] = [
        "call",
        "clip_get",
        "clip_set",
        "choose_folder",
        "file_begin",
        "file_append",
        "file_end",
        "show_in_folder",
        "launch_agent",
        "ai_settings",
        "ai_set",
        "ai_models",
    ];
    label == "main"
        || own.is_some()
            && (command.starts_with("screen_") && command != "screen_open"
                || SCREEN.contains(&command)
                || command == "ai_turn")
            && (target.is_none() || target == own)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_screen_window_reaches_only_its_own_computer() {
        let ask = |command, target| may_ask("screen-1", Some("pc-1"), command, target);
        assert!(ask("call", Some("pc-1")) && ask("ai_turn", Some("pc-1")) && ask("screen_send", None));
        assert!(!ask("call", Some("pc-2")) && !ask("launch_agent", Some("pc-2")) && !ask("ai_turn", Some("pc-2")));
        assert!(!ask("remove_computer", None) && !ask("set_hub", None) && !ask("screen_open", Some("pc-1")));
        assert!(!may_ask("screen-1", None, "call", Some("pc-1")) && may_ask("main", None, "set_hub", None));
    }

    /// Needs a signed-in desktop: opens Windows' folder box for a moment, once to cancel and once to accept.
    #[test]
    #[ignore]
    fn the_folder_box_answers() {
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::*;
        let answer = |button: MESSAGEBOX_RESULT| {
            let press = std::thread::spawn(move || {
                for _ in 0..100 {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    // SAFETY: only finds a window by its title and posts it a button press.
                    unsafe {
                        let found = FindWindowW(None, windows::core::w!("Save to this folder"));
                        if let Ok(w) = found.and_then(|w| {
                            if IsWindowVisible(w).as_bool() { Ok(w) } else { Err(windows::core::Error::empty()) }
                        }) {
                            std::thread::sleep(std::time::Duration::from_millis(700));
                            return PostMessageW(Some(w), WM_COMMAND, WPARAM(button.0 as usize), LPARAM(0)).unwrap();
                        }
                    }
                }
                panic!("the box did not open");
            });
            let picked = pick_folder(0).unwrap();
            press.join().unwrap();
            picked
        };
        assert_eq!(answer(IDCANCEL), None);
        assert!(answer(IDOK).unwrap().is_dir());
    }

    #[test]
    fn a_name_cannot_hide_its_type() {
        assert!(
            "invoice\u{202e}fdp.exe".chars().any(disguises) && !"r\u{e9}sum\u{e9} \u{65e5}.pdf".chars().any(disguises)
        );
    }
}
