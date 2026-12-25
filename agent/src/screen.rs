//! Streams one monitor at a time and plays back the operator's mouse and keyboard.
//! Watching several monitors at once means several connections, each with its own stream.
use crate::Res;
use crate::capture::{Capture, Monitor, fit, monitors};
use crate::desktop::Follow;
use crate::direct::{self, Step};
use crate::encode::Encoder;
use crate::fleet::Level;
pub use crate::input::let_go;
use crate::input::{HANDS, Input, cursor, nudge};
use crate::pace::Pace;
use crate::sound::Sound;
use crate::wire::{Channel, PING};
use crate::{chat, clip, files, sas};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{interval, timeout};
use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_LITE, MFStartup};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::Power::{ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState};
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext};

const FPS: u32 = 60;
/// Pictures sent after the last change, because the first ones are blurry.
const SHARPEN: u32 = 24;
/// Pieces of a file on their way at once.
const IN_FLIGHT: u32 = 8;
/// The viewer says it is still there every 10 s.
const VIEWER_GONE: Duration = Duration::from_secs(30);
/// The first byte of each message to the viewer.
const INFO: u8 = 0;
const PICTURE: u8 = 1;
const KEY_PICTURE: u8 = 2;
const SOUND: u8 = 3;
const FILE_DATA: u8 = 4;
/// What this agent can do beyond pictures, announced so a viewer never sends an event an older agent would refuse.
const FEATURES: [&str; 8] = ["ping", "char", "clip", "files", "folders", "sound", "sas", "chat"];
/// Per feature, the least a helper must be allowed.
const fn needs(feature: &str) -> Level {
    match feature.as_bytes() {
        b"ping" | b"chat" => Level::View,
        b"char" | b"clip" | b"sound" => Level::Control,
        b"files" | b"folders" => Level::Full,
        _ => Level::Admin,
    }
}
const MAX_CLIP: usize = 1 << 20;
const MAX_FILE: u64 = 2 << 30;
const MAX_PIECE: usize = 256 << 10;
/// Small, because a picture waits behind every piece that is already on its way.
const PIECE: usize = 32 << 10;
const MAX_CHAT: usize = 4000;
/// Files moving at once in each direction. Each holds a file open, and each one sent holds a thread.
const MAX_TRANSFERS: usize = 16;

#[derive(Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum Control {
    /// The viewer has shown one picture.
    Shown,
    /// The viewer needs a picture that does not depend on earlier ones.
    Refresh,
    /// Switch to another monitor, or send another size.
    Watch { monitor: Option<String>, max_side: u32 },
}

#[derive(Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum Other {
    Alive,
    /// The viewer lost focus.
    LetGo,
    /// Answered with `pong` and the same number, so the viewer can time the round trip.
    Ping {
        at: f64,
    },
    /// Text for the remote clipboard.
    Clip {
        text: String,
    },
    /// A file is coming to this computer.
    Put {
        id: u32,
        name: String,
        size: u64,
        /// Downloads\Plexar Remote when left out.
        #[serde(default)]
        folder: Option<String>,
    },
    /// The next piece of it, in base64.
    Chunk {
        id: u32,
        data: String,
    },
    /// Stop a transfer in either direction.
    Cancel {
        id: u32,
    },
    List {
        path: String,
    },
    /// Send a file from this computer.
    Get {
        id: u32,
        path: String,
    },
    /// The viewer has received one piece of a file.
    Got {
        id: u32,
    },
    Sound {
        on: bool,
    },
    /// Ctrl+Alt+Del.
    Sas,
    Chat {
        text: String,
    },
    /// Where the viewer can be reached without the hub.
    Direct {
        addrs: Vec<SocketAddr>,
    },
}

impl Other {
    fn needs(&self) -> Level {
        needs(match self {
            Self::Alive | Self::LetGo | Self::Ping { .. } | Self::Direct { .. } => "ping",
            Self::Chat { .. } => "chat",
            Self::Clip { .. } => "clip",
            Self::Sound { .. } => "sound",
            Self::Put { .. } | Self::Chunk { .. } | Self::Cancel { .. } | Self::List { .. } => "files",
            Self::Get { .. } | Self::Got { .. } => "files",
            Self::Sas => "sas",
        })
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Event {
    Input(Input),
    Control(Control),
    Other(Other),
}

/// Runs until either side leaves. Dropping it stops both threads and lets go of every key.
pub async fn serve(
    ch: Channel,
    who: String,
    monitor: Option<String>,
    max_side: u32,
    log: Log,
    level: Level,
) -> Res<()> {
    let (mut tx, mut rx) = ch.split();
    let (out, mut pictures) = mpsc::channel(2);
    let pong = out.clone();
    let mut helpers = Helpers::new(&out, &who, log, level);
    let (steps, mut todo) = mpsc::channel(2);
    let (theirs, viewer) = oneshot::channel();
    let mut theirs = Some(theirs);
    let arrives = rx.will_move();
    let meet = async {
        if let Err(e) = direct::host(viewer, steps, arrives).await {
            eprintln!("Staying on the hub: {e}");
        }
        std::future::pending::<Res<()>>().await
    };
    let (control, controls) = channel();
    let (hands, inputs) = channel::<Option<Input>>();
    let watching = std::sync::Arc::new(Mutex::new(None));
    let shared = watching.clone();
    std::thread::spawn(move || play(&inputs, &shared, level));
    std::thread::spawn(move || {
        if let Err(e) = stream(&out, &controls, &watching, &who, monitor, max_side, level) {
            let _ = out.blocking_send(info(&json!({ "problem": e.to_string() })));
        }
    });
    let send = async {
        let mut tick = interval(PING);
        loop {
            tokio::select! {
                p = pictures.recv() => match p {
                    Some(p) => tx.send(&p).await?,
                    None => return Res::Ok(()),
                },
                Some(s) = todo.recv() => match s {
                    Step::Say(v) => tx.send(&info(&v)).await?,
                    Step::Move(direct) => tx.switch(direct).await?,
                },
                _ = tick.tick() => tx.ping().await?,
            }
        }
    };
    let receive = async {
        loop {
            let message = timeout(VIEWER_GONE, rx.recv()).await.map_err(|_| "the viewer stopped answering")??;
            match serde_json::from_slice(&message)? {
                // A viewer that only looks sends none, so there is nothing to answer.
                Event::Input(_) if level < Level::Control => {}
                Event::Input(i) => hands.send(Some(i))?,
                Event::Other(Other::LetGo) => hands.send(None)?,
                Event::Other(Other::Alive) => {}
                // Behind any queued picture, as the viewer would feel it. Dropped when the queue is full.
                Event::Other(Other::Ping { at }) => drop(pong.try_send(info(&json!({ "pong": at })))),
                Event::Other(Other::Direct { addrs }) => drop(theirs.take().map(|t| t.send(addrs))),
                Event::Other(o) => helpers.handle(o),
                Event::Control(c) => control.send(c).map_err(|_| "the picture stopped")?,
            }
        }
    };
    tokio::select! { r = send => r, r = receive => r, r = meet => r }
}

fn info(v: &Value) -> Vec<u8> {
    let mut m = vec![INFO];
    m.extend(v.to_string().into_bytes());
    m
}

/// For threads that may wait: a viewer that left ends the wait with an error, which is ignored.
fn tell(out: &mpsc::Sender<Vec<u8>>, v: &Value) {
    let _ = out.blocking_send(info(v));
}

/// Clipboard, files, sound, Ctrl+Alt+Del and chat. All of it waits on disks, drivers or other programs, so none of it
/// runs on the receive loop. Dropping this ends every thread it started.
struct Helpers {
    out: mpsc::Sender<Vec<u8>>,
    uploads: Sender<Upload>,
    tasks: Sender<Task>,
    /// Pieces the viewer has received, per file being sent. Closing one stops that file.
    gets: HashMap<u32, Sender<()>>,
    /// One clone per thread sending a file, so the count of those still running is known.
    sending: Arc<()>,
    log: Log,
    level: Level,
}

impl Helpers {
    fn new(out: &mpsc::Sender<Vec<u8>>, who: &str, log: Log, level: Level) -> Self {
        let last = Arc::new(Mutex::new(String::new()));
        let (uploads, upload_rx) = channel();
        let (tasks, task_rx) = channel();
        let (o, l) = (out.clone(), last.clone());
        if level >= needs("clip") {
            std::thread::spawn(move || watch_clip(&o, &l));
        }
        let o = out.clone();
        std::thread::spawn(move || save_files(&o, &upload_rx));
        let (o, who) = (out.clone(), who.to_string());
        std::thread::spawn(move || run_tasks(&o, &task_rx, &last, &who));
        Self { out: out.clone(), uploads, tasks, gets: HashMap::new(), sending: Arc::new(()), log, level }
    }

    fn handle(&mut self, event: Other) {
        if self.level < event.needs() {
            return tell_later(
                &self.out,
                json!({ "problem": "you were not given access to do that on this computer" }),
            );
        }
        let note = match &event {
            Other::Put { name, size, folder, .. } => {
                Some(json!({ "op": "file_received", "file": name, "size": size, "folder": folder }))
            }
            Other::Get { path, .. } => Some(json!({ "op": "file_sent", "file": path })),
            Other::List { path } => Some(json!({ "op": "folder_listed", "folder": path })),
            Other::Sas => Some(json!({ "op": "ctrl_alt_del" })),
            _ => None,
        };
        // As with requests: what cannot be logged is not done.
        if let Some(note) = note
            && self.log.write(&note).is_err()
        {
            return tell_later(&self.out, json!({ "problem": "that could not be logged, so it was not done" }));
        }
        // A send fails only when its thread is gone, which means the session is ending.
        match event {
            Other::Clip { text } if text.len() <= MAX_CLIP => drop(self.tasks.send(Task::Clip(text))),
            Other::Put { id, name, size, folder } => drop(self.uploads.send(Upload::Put { id, name, size, folder })),
            Other::Chunk { id, data } => drop(self.uploads.send(Upload::Chunk { id, data })),
            Other::Cancel { id } => {
                self.gets.remove(&id);
                drop(self.uploads.send(Upload::Cancel(id)));
            }
            Other::List { path } => drop(self.tasks.send(Task::List(path))),
            Other::Get { id, .. } if Arc::strong_count(&self.sending) > MAX_TRANSFERS => {
                tell_later(&self.out, json!({ "file_error": { "id": id, "error": "too many files are on their way" } }))
            }
            Other::Get { id, path } => {
                let (acks, ack_rx) = channel();
                self.gets.insert(id, acks);
                let (out, busy) = (self.out.clone(), self.sending.clone());
                std::thread::spawn(move || {
                    let _busy = busy;
                    if let Err(e) = send_file(&out, id, &path, &ack_rx) {
                        tell(&out, &json!({ "file_error": { "id": id, "error": e.to_string() } }));
                    }
                });
            }
            Other::Got { id } => {
                if self.gets.get(&id).is_some_and(|a| a.send(()).is_err()) {
                    self.gets.remove(&id);
                }
            }
            Other::Sound { on } => drop(self.tasks.send(Task::Sound(on))),
            Other::Sas => drop(self.tasks.send(Task::Sas)),
            Other::Chat { text } if text.chars().count() <= MAX_CHAT => drop(self.tasks.send(Task::Chat(text))),
            Other::Chat { .. } => tell_later(&self.out, json!({ "chat_error": "that message is too long" })),
            Other::Clip { .. } => tell_later(&self.out, json!({ "problem": "clipboard text over 1 MiB was not sent" })),
            // The viewer's own mistake: nothing to do, and ending the session would help no one.
            Other::Alive | Other::LetGo | Other::Ping { .. } | Other::Direct { .. } => {}
        }
    }
}

/// From the receive loop, which must not wait: the message is dropped when the queue is full.
fn tell_later(out: &mpsc::Sender<Vec<u8>>, v: Value) {
    drop(out.try_send(info(&v)));
}

/// As the person at the screen, so it shows what they may see.
fn listing(path: &str) -> Value {
    files::as_user()
        .and_then(|_me| files::list(path))
        .unwrap_or_else(|e| json!({ "path": path, "parent": null, "entries": [], "error": e.to_string() }))
}

/// Tells the viewer when the text on this computer's clipboard changes, unless the viewer put it there.
fn watch_clip(out: &mpsc::Sender<Vec<u8>>, last: &Mutex<String>) {
    let mut desk = Follow::new().ok();
    let mut seen = clip::sequence();
    while !out.is_closed() {
        std::thread::sleep(Duration::from_millis(500));
        if let Some(d) = &mut desk {
            let _ = d.follow();
        }
        let now = clip::sequence();
        if now == seen {
            continue;
        }
        seen = now;
        let Ok(Some(text)) = clip::get() else { continue };
        if text.len() <= MAX_CLIP && *last.lock().unwrap() != text {
            tell(out, &json!({ "clip": text }));
        }
    }
}

enum Task {
    Clip(String),
    List(String),
    Sound(bool),
    Sas,
    Chat(String),
}

/// One thread for the small jobs, so a slow one never holds up the connection. Ends when the session does.
fn run_tasks(out: &mpsc::Sender<Vec<u8>>, tasks: &Receiver<Task>, last: &Mutex<String>, who: &str) {
    let mut desk = Follow::new().ok();
    let (mut sound, mut chat, mut replies) = (None::<Sound>, None::<chat::Chat>, None::<Receiver<String>>);
    loop {
        match tasks.recv_timeout(Duration::from_millis(200)) {
            Ok(Task::Clip(text)) => {
                if let Some(d) = &mut desk {
                    let _ = d.follow();
                }
                // Remembered first, so the change it causes is not sent back.
                *last.lock().unwrap() = text.clone();
                let _ = clip::set(&text);
            }
            Ok(Task::List(path)) => tell(out, &json!({ "listing": listing(&path) })),
            Ok(Task::Sound(false)) => sound = None,
            Ok(Task::Sound(true)) if sound.is_none() => sound = start_sound(out),
            Ok(Task::Sound(true)) => {}
            Ok(Task::Sas) => {
                if let Err(e) = sas::send() {
                    tell(out, &json!({ "problem": e.to_string() }));
                }
            }
            Ok(Task::Chat(text)) => {
                if chat.is_none() {
                    match chat::Chat::open(who) {
                        Ok(mut c) => (replies, chat) = (c.replies(), Some(c)),
                        Err(e) => tell(out, &json!({ "chat_error": e.to_string() })),
                    }
                }
                if let Some(Err(e)) = chat.as_mut().map(|c| c.say(&text)) {
                    tell(out, &json!({ "chat_error": e.to_string() }));
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        while let Some(text) = replies.as_ref().and_then(|r| r.try_recv().ok()) {
            tell(out, &json!({ "chat": { "from": "them", "text": text } }));
        }
    }
}

/// Frames go out through the same queue as the pictures, but a full queue drops them: sound must never delay a picture.
fn start_sound(out: &mpsc::Sender<Vec<u8>>) -> Option<Sound> {
    let ready = Arc::new(AtomicBool::new(false));
    let (frames, go) = (out.clone(), ready.clone());
    let started = Sound::start(move |frame| {
        if go.load(Ordering::Relaxed) {
            let mut m = vec![SOUND];
            m.extend(frame);
            drop(frames.try_send(m));
        }
    });
    match started {
        Ok(s) => {
            tell(out, &json!({ "sound": { "rate": 48000, "channels": 2 } }));
            ready.store(true, Ordering::Relaxed);
            Some(s)
        }
        Err(e) => {
            tell(out, &json!({ "sound_error": e.to_string() }));
            None
        }
    }
}

enum Upload {
    Put { id: u32, name: String, size: u64, folder: Option<String> },
    Chunk { id: u32, data: String },
    Cancel(u32),
}

/// A file being received. Unless it finishes, it is deleted.
struct Incoming {
    file: std::fs::File,
    path: std::path::PathBuf,
    size: u64,
    got: u64,
}

/// As the person at the screen: if their folder was swapped for a link meanwhile, SYSTEM must not delete through it.
fn discard(i: Incoming) {
    drop(i.file);
    if let Ok(_me) = files::as_user() {
        let _ = std::fs::remove_file(i.path);
    }
}

/// Writes received files into the chosen folder, or Downloads\Plexar Remote. What is left when the viewer goes is deleted.
fn save_files(out: &mpsc::Sender<Vec<u8>>, uploads: &Receiver<Upload>) {
    let mut open: HashMap<u32, Incoming> = HashMap::new();
    while let Ok(up) = uploads.recv() {
        let fail = |id: u32, e: String| tell(out, &json!({ "file_error": { "id": id, "error": e } }));
        match up {
            Upload::Put { id, name, size, folder } => {
                open.remove(&id).into_iter().for_each(discard);
                if open.len() >= MAX_TRANSFERS {
                    fail(id, "too many files are on their way".into());
                    continue;
                }
                match begin(&name, size, folder.as_deref()) {
                    Ok(i) if size == 0 => finish(out, id, i),
                    Ok(i) => drop(open.insert(id, i)),
                    Err(e) => fail(id, e.to_string()),
                }
            }
            Upload::Chunk { id, data } => {
                let Some(mut i) = open.remove(&id) else { continue };
                match add(&mut i, &data) {
                    Ok(()) if i.got == i.size => finish(out, id, i),
                    Ok(()) => drop(open.insert(id, i)),
                    Err(e) => {
                        discard(i);
                        fail(id, e.to_string());
                    }
                }
            }
            Upload::Cancel(id) => drop(open.remove(&id).map(discard)),
        }
    }
    open.into_values().for_each(discard);
}

fn begin(name: &str, size: u64, folder: Option<&str>) -> Res<Incoming> {
    if size > MAX_FILE {
        return Err("that file is bigger than 2 GB".into());
    }
    let _me = files::as_user()?;
    let dir = files::destination(folder)?;
    let path = files::unique(&dir, &files::safe_name(name)?);
    Ok(Incoming { file: std::fs::File::create_new(&path)?, path, size, got: 0 })
}

fn add(i: &mut Incoming, data: &str) -> Res<()> {
    let bytes = unbase64(data).ok_or("a piece of the file was damaged")?;
    if bytes.len() > MAX_PIECE || i.got + bytes.len() as u64 > i.size {
        return Err("the file is bigger than it said".into());
    }
    i.file.write_all(&bytes)?;
    i.got += bytes.len() as u64;
    Ok(())
}

fn finish(out: &mpsc::Sender<Vec<u8>>, id: u32, i: Incoming) {
    let path = i.path.to_string_lossy().into_owned();
    match i.file.sync_all() {
        Ok(()) => tell(out, &json!({ "file_saved": { "id": id, "path": path } })),
        Err(e) => {
            discard(i);
            tell(out, &json!({ "file_error": { "id": id, "error": e.to_string() } }));
        }
    }
}

/// Standard base64 with padding. None for anything else.
fn unbase64(s: &str) -> Option<Vec<u8>> {
    let s = s.as_bytes();
    if !s.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    for (n, quad) in s.chunks(4).enumerate() {
        let last = (n + 1) * 4 == s.len();
        let pad = quad.iter().rev().take_while(|&&c| c == b'=').count();
        if pad > if last { 2 } else { 0 } {
            return None;
        }
        let mut bits = 0u32;
        for &c in &quad[..4 - pad] {
            let v = match c {
                b'A'..=b'Z' => c - b'A',
                b'a'..=b'z' => c - b'a' + 26,
                b'0'..=b'9' => c - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => return None,
            };
            bits = bits << 6 | u32::from(v);
        }
        bits <<= 6 * pad as u32;
        out.extend_from_slice(&bits.to_be_bytes()[1..4 - pad]);
    }
    Some(out)
}

/// Sends one file in pieces, never more than IN_FLIGHT ahead of what the viewer has acknowledged, so pictures keep
/// flowing. Ends quietly when the viewer cancels (the acknowledgements stop).
fn send_file(out: &mpsc::Sender<Vec<u8>>, id: u32, path: &str, acks: &Receiver<()>) -> Res<()> {
    let mut file = {
        let _me = files::as_user()?;
        files::open(path)?
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err("that is not a file".into());
    }
    if meta.len() > MAX_FILE {
        return Err("that file is bigger than 2 GB".into());
    }
    let name = std::path::Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    out.blocking_send(info(&json!({ "file": { "id": id, "name": name, "size": meta.len() } })))?;
    let mut ahead = 0;
    let mut piece = vec![0u8; PIECE];
    loop {
        while acks.try_recv().is_ok() {
            ahead -= 1;
        }
        while ahead >= IN_FLIGHT {
            // A viewer that stops acknowledging but stays connected must not hold this thread and file for ever.
            if acks.recv_timeout(VIEWER_GONE).is_err() {
                return Ok(());
            }
            ahead -= 1;
        }
        let n = file.read(&mut piece)?;
        if n == 0 {
            break;
        }
        let mut m = vec![FILE_DATA];
        m.extend(id.to_le_bytes());
        m.extend(&piece[..n]);
        out.blocking_send(m)?;
        ahead += 1;
    }
    out.blocking_send(info(&json!({ "file_done": { "id": id } })))?;
    Ok(())
}

/// True pixel sizes and positions, also on displays Windows scales.
fn use_real_pixels() {
    // SAFETY: affects only this thread.
    unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

/// Its own thread, so typing never waits for a picture. `None` means let go of everything.
fn play(inputs: &Receiver<Option<Input>>, on: &Mutex<Option<Monitor>>, level: Level) {
    use_real_pixels();
    let Ok(mut desk) = Follow::new() else { return };
    while let Ok(input) = inputs.recv() {
        // Refused on the lock screen without administrator access, where Windows ignores input anyway.
        let _ = desk.follow();
        if desk.is_secure() && level < Level::Admin {
            continue;
        }
        match (input, &*on.lock().unwrap()) {
            (Some(i), Some(m)) => HANDS.lock().unwrap().act(&i, m),
            (None, _) => let_go(),
            _ => {}
        }
    }
    let_go();
}

fn stream(
    out: &mpsc::Sender<Vec<u8>>,
    controls: &Receiver<Control>,
    watching: &Mutex<Option<Monitor>>,
    who: &str,
    mut wanted: Option<String>,
    mut max_side: u32,
    level: Level,
) -> Res<()> {
    use_real_pixels();
    // SAFETY: this thread's own setup. The display stays awake until the thread ends.
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        MFStartup(MF_VERSION, MFSTARTUP_LITE)?;
        SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
    }
    let mut desk = Follow::new()?;
    let _ = desk.follow();
    // Wakes monitors that have gone dark.
    nudge();
    let (mut pace, mut blocked) = (Pace::new(0), false);
    // Each turn opens the display again: after a switch, a resolution change, or an administrator prompt.
    loop {
        // The lock screen and administrator prompts let only SYSTEM in.
        let allowed = desk.follow().is_ok();
        let all = monitors();
        let chosen = all.iter().find(|m| Some(&m.id) == wanted.as_ref()).or(all.iter().find(|m| m.primary));
        let Some(m) = chosen.or(all.first()).cloned() else {
            return Err("this computer has no monitor connected".into());
        };
        let size = fit(&m, max_side.clamp(640, 3840));
        let Some(mut capture) = allowed.then(|| Capture::open(&m, size).ok()).flatten() else {
            if !blocked {
                blocked = true;
                out.blocking_send(info(&json!({ "blocked": true })))?;
            }
            match controls.recv_timeout(Duration::from_millis(500)) {
                Ok(Control::Shown) => pace.shown(Instant::now()),
                Ok(Control::Watch { monitor, max_side: s }) => (wanted, max_side) = (monitor.or(wanted), s),
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
                _ => {}
            }
            continue;
        };
        blocked = false;
        wanted = Some(m.id.clone());
        *watching.lock().unwrap() = Some(m.clone());
        let _banner = banner::Banner::show(m.clone(), who);
        pace.limit(bitrate(size));
        let mut rate = pace.bitrate();
        let mut encoder = Encoder::new(size, FPS, rate)?;
        out.blocking_send(info(&json!({
            "monitors": all, "watching": m.id, "width": size.0, "height": size.1, "ping": true,
            "features": FEATURES.into_iter().filter(|f| level >= needs(f)).collect::<Vec<_>>(), "level": level,
        })))?;

        let (mut key, mut changed, mut sharpen, mut shape, mut checked) = (true, true, SHARPEN, "", Instant::now());
        'watch: loop {
            let started = Instant::now();
            loop {
                // With enough pictures on their way, there is nothing to do until the viewer answers.
                let wait = Duration::from_millis(if pace.ready(Instant::now()) { 0 } else { 100 });
                match controls.recv_timeout(wait) {
                    Ok(Control::Shown) => pace.shown(Instant::now()),
                    Ok(Control::Refresh) => (key, changed) = (true, true),
                    Ok(Control::Watch { monitor, max_side: s }) => {
                        (wanted, max_side) = (monitor.or(wanted), s);
                        break 'watch;
                    }
                    Err(RecvTimeoutError::Timeout) => break,
                    Err(RecvTimeoutError::Disconnected) => return Ok(()),
                }
            }
            let now = cursor();
            if now != shape {
                shape = now;
                out.blocking_send(info(&json!({ "cursor": shape })))?;
            }
            // The lock screen or a prompt came or went, or a monitor was added, removed, moved or resized.
            if checked.elapsed() > Duration::from_millis(500) {
                checked = Instant::now();
                if !matches!(desk.follow(), Ok(false)) || monitors() != all {
                    break;
                }
            }
            if !pace.ready(Instant::now()) {
                continue;
            }
            match capture.next(if changed || sharpen > 0 { 0 } else { 50 }) {
                Ok(true) => (changed, sharpen) = (true, SHARPEN),
                Ok(false) => {}
                Err(_) => break,
            }
            if changed || sharpen > 0 {
                if !changed {
                    sharpen -= 1;
                }
                changed = false;
                if pace.bitrate() != rate {
                    rate = pace.bitrate();
                    encoder.set_bitrate(rate)?;
                }
                let (data, is_key) = encoder.encode(capture.picture(), key)?;
                if !data.is_empty() {
                    let mut message = vec![if is_key { KEY_PICTURE } else { PICTURE }];
                    message.extend(data);
                    pace.sent(Instant::now());
                    out.blocking_send(message)?;
                    key = false;
                }
                std::thread::sleep(Duration::from_secs(1).div_f64(FPS.into()).saturating_sub(started.elapsed()));
            }
        }
    }
}

/// Enough for readable text while scrolling: about 8 Mbit/s at 1920x1200.
fn bitrate((w, h): (u32, u32)) -> u32 {
    w * h * 7 / 2
}

/// Tells whoever sits at this computer that someone is watching. It does not appear in the stream.
use crate::agent::Log;

mod banner {
    use crate::capture::Monitor;
    use crate::desktop::Follow;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::{HSTRING, w};

    /// Lives on its own thread, because a thread that owns a window cannot follow Windows to another desktop.
    pub struct Banner(Arc<AtomicBool>);

    impl Banner {
        pub fn show(m: Monitor, who: &str) -> Self {
            let text = format!("{who} is viewing this screen  \u{25be}");
            let gone = Arc::new(AtomicBool::new(false));
            let stop = gone.clone();
            std::thread::spawn(move || {
                super::use_real_pixels();
                let Ok(mut desk) = Follow::new() else { return };
                let _ = desk.follow();
                let Some((window, button, font)) = open(&m, &text) else { return };
                let mut down = false;
                while !stop.load(Ordering::Relaxed) {
                    pump(button);
                    if (pointed(window) || down && pointed(button)) != down {
                        down = !down;
                        // SAFETY: this thread's own window.
                        let _ = unsafe { ShowWindow(button, if down { SW_SHOWNOACTIVATE } else { SW_HIDE }) };
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                // SAFETY: both were made by this thread and are not used again.
                unsafe {
                    let _ = DestroyWindow(window);
                    let _ = DestroyWindow(button);
                    let _ = DeleteObject(font.into());
                }
            });
            Self(gone)
        }
    }

    impl Drop for Banner {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    /// Whether the mouse is over a window. The bar lets clicks through, so Windows never tells it.
    fn pointed(w: HWND) -> bool {
        let (mut at, mut r) = (POINT::default(), RECT::default());
        // SAFETY: both are written by Windows and read after.
        unsafe { GetCursorPos(&mut at).is_ok() && GetWindowRect(w, &mut r).is_ok() && PtInRect(&r, at).as_bool() }
    }

    /// The text, and a button that drops down from it while the mouse is there. The stream does show the button, so
    /// that the viewer does not click it by accident.
    fn open(m: &Monitor, text: &str) -> Option<(HWND, HWND, HFONT)> {
        let top = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let style = top | WS_EX_TRANSPARENT | WS_EX_LAYERED;
        // Centred text: SS_CENTER and SS_CENTERIMAGE.
        let kind = WS_POPUP | WS_BORDER | WINDOW_STYLE(0x1 | 0x200);
        let line = (m.height / 40).clamp(24, 60);
        let (width, button_width) = (line * (text.chars().count() as i32 * 36 / 100 + 2), line * 5);
        let left = m.x + (m.width - width) / 2;
        let text = HSTRING::from(text);
        let (size, normal) = (line * 6 / 10, DEFAULT_CHARSET);
        let (out, clip, smooth) = (OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY);
        // SAFETY: both are built-in window classes, so no window procedure of ours is involved.
        unsafe {
            let w = CreateWindowExW(style, w!("STATIC"), &text, kind, 0, 0, 0, 0, None, None, None, None).ok()?;
            let _ = SetLayeredWindowAttributes(w, COLORREF(0), 235, LWA_ALPHA);
            let _ = SetWindowDisplayAffinity(w, WDA_EXCLUDEFROMCAPTURE);
            let font = CreateFontW(size, 0, 0, 0, 600, 0, 0, 0, normal, out, clip, smooth, 0, w!("Segoe UI"));
            SendMessageW(w, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
            let flags = SWP_NOACTIVATE | SWP_SHOWWINDOW;
            let _ = SetWindowPos(w, Some(HWND_TOPMOST), left, m.y, width, line, flags);
            let b = CreateWindowExW(top, w!("BUTTON"), w!("Disconnect"), WS_POPUP, 0, 0, 0, 0, None, None, None, None);
            let Ok(b) = b else {
                let _ = DestroyWindow(w);
                return None;
            };
            SendMessageW(b, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
            let under = left + (width - button_width) / 2;
            let _ = SetWindowPos(b, Some(HWND_TOPMOST), under, m.y + line, button_width, line * 5 / 4, SWP_NOACTIVATE);
            Some((w, b, font))
        }
    }

    /// `cargo test -- --ignored drops_down`: needs a signed-in desktop, and moves the mouse for a second.
    #[test]
    #[ignore]
    fn disconnect_drops_down_from_the_bar() {
        super::use_real_pixels();
        let m = crate::capture::monitors().into_iter().next().unwrap();
        let text = "Test helper is viewing this screen  \u{25be}";
        let _banner = Banner::show(m.clone(), "Test helper");
        let wait = || std::thread::sleep(Duration::from_millis(300));
        let mut was = POINT::default();
        // SAFETY: plain calls; both windows live as long as the banner.
        unsafe {
            GetCursorPos(&mut was).unwrap();
            wait();
            let bar = FindWindowW(w!("STATIC"), &HSTRING::from(text)).unwrap();
            let button = FindWindowW(w!("BUTTON"), w!("Disconnect")).unwrap();
            let mut seen = vec![];
            let mut r = RECT::default();
            SetCursorPos(m.x + 5, m.y + m.height / 2).unwrap();
            wait();
            seen.push(IsWindowVisible(button).as_bool());
            for w in [bar, button] {
                GetWindowRect(w, &mut r).unwrap();
                SetCursorPos((r.left + r.right) / 2, (r.top + r.bottom) / 2).unwrap();
                wait();
                seen.push(IsWindowVisible(button).as_bool());
            }
            SetCursorPos(m.x + 5, m.y + m.height / 2).unwrap();
            wait();
            seen.push(IsWindowVisible(button).as_bool());
            let _ = SetCursorPos(was.x, was.y);
            assert_eq!(seen, [false, true, true, false]);
        }
    }

    fn pump(button: HWND) {
        let mut m = MSG::default();
        // SAFETY: handles only this thread's own messages.
        unsafe {
            while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&m);
                if m.hwnd == button && m.message == WM_LBUTTONUP {
                    crate::presence::disconnect();
                }
            }
        }
    }
}

/// The operator's side. Messages from the agent go to `show`; `events` carries JSON from the viewer.
/// Ends when `events` closes or the other side leaves.
pub async fn view(ch: Channel, show: impl Fn(Vec<u8>), mut events: mpsc::UnboundedReceiver<String>) -> Res<()> {
    let (mut tx, mut rx) = ch.split();
    let (steps, mut todo) = mpsc::channel(2);
    let (offers, offer) = oneshot::channel();
    let mut offers = Some(offers);
    let arrives = rx.will_move();
    let meet = async {
        // Failing is normal on some networks. The hub keeps carrying the session.
        let _ = direct::join(offer, steps, arrives).await;
        std::future::pending::<Res<()>>().await
    };
    let send = async {
        let (mut ping, mut alive) = (interval(PING), interval(VIEWER_GONE / 3));
        loop {
            tokio::select! {
                e = events.recv() => match e {
                    Some(e) => tx.send(e.as_bytes()).await?,
                    None => return Res::Ok(()),
                },
                Some(s) = todo.recv() => match s {
                    Step::Say(v) => tx.send(v.to_string().as_bytes()).await?,
                    Step::Move(direct) => {
                        tx.switch(direct).await?;
                        show(info(&json!({ "path": "direct" })));
                    }
                },
                _ = alive.tick() => tx.send(br#"{"t":"alive"}"#).await?,
                _ = ping.tick() => tx.ping().await?,
            }
        }
    };
    let receive = async {
        loop {
            let message = rx.recv().await?;
            // Only the agent's offer starts like this; everything else is for the window.
            if message.starts_with(b"\0{\"direct\":") {
                let mut v: Value = serde_json::from_slice(&message[1..])?;
                if let (Some(to), Ok(offer)) = (offers.take(), serde_json::from_value(v["direct"].take())) {
                    let _ = to.send(offer);
                }
                continue;
            }
            show(message);
        }
    };
    tokio::select! { r = send => r, r = receive => r, r = meet => r }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::Gdi;

    #[test]
    fn viewer_messages_are_understood() {
        let read = |s: &str| serde_json::from_str::<Event>(s);
        assert!(matches!(read(r#"{"t":"move","x":0.5,"y":1}"#), Ok(Event::Input(Input::Move { .. }))));
        assert!(matches!(read(r#"{"t":"char","unit":233}"#), Ok(Event::Input(Input::Char { unit: 233 }))));
        assert!(matches!(read(r#"{"t":"shown"}"#), Ok(Event::Control(Control::Shown))));
        assert!(matches!(read(r#"{"t":"watch","monitor":null,"max_side":1920}"#), Ok(Event::Control(_))));
        assert!(matches!(read(r#"{"t":"let_go"}"#), Ok(Event::Other(Other::LetGo))));
        assert!(matches!(read(r#"{"t":"ping","at":12.5}"#), Ok(Event::Other(Other::Ping { .. }))));
        for ok in [
            r#"{"t":"clip","text":"hi"}"#,
            r#"{"t":"put","id":1,"name":"a.txt","size":3}"#,
            r#"{"t":"put","id":1,"name":"a.txt","size":3,"folder":"C:\\a"}"#,
            r#"{"t":"chunk","id":1,"data":"YWJj"}"#,
            r#"{"t":"cancel","id":1}"#,
            r#"{"t":"list","path":""}"#,
            r#"{"t":"get","id":2,"path":"C:\\a.txt"}"#,
            r#"{"t":"got","id":2}"#,
            r#"{"t":"sound","on":true}"#,
            r#"{"t":"sas"}"#,
            r#"{"t":"chat","text":"hello"}"#,
            r#"{"t":"direct","addrs":["192.168.1.2:5000"]}"#,
        ] {
            assert!(matches!(read(ok), Ok(Event::Other(_))), "{ok}");
        }
        assert!(read(r#"{"t":"run"}"#).is_err());
        assert!(read(r#"{"t":"clipboard","text":"x"}"#).is_err());
    }

    #[test]
    fn each_event_needs_its_level() {
        let needs = |s: &str| match serde_json::from_str(s).unwrap() {
            Event::Other(o) => o.needs(),
            _ => panic!("{s}"),
        };
        assert_eq!(needs(r#"{"t":"chat","text":"hi"}"#), Level::View);
        assert_eq!(needs(r#"{"t":"clip","text":"hi"}"#), Level::Control);
        assert_eq!(needs(r#"{"t":"get","id":1,"path":"C:\\a"}"#), Level::Full);
        assert_eq!(needs(r#"{"t":"list","path":""}"#), Level::Full);
        assert_eq!(needs(r#"{"t":"sas"}"#), Level::Admin);
    }

    #[test]
    fn base64_is_decoded_strictly() {
        assert_eq!(unbase64("").unwrap(), b"");
        assert_eq!(unbase64("YQ==").unwrap(), b"a");
        assert_eq!(unbase64("YWI=").unwrap(), b"ab");
        assert_eq!(unbase64("YWJj").unwrap(), b"abc");
        assert_eq!(unbase64("+/8=").unwrap(), [0xfb, 0xff]);
        for bad in ["YQ=", "Y===", "YQ==YWJj", "YW*j", "YWJ"] {
            assert!(unbase64(bad).is_none(), "{bad}");
        }
    }

    /// `cargo test -- --ignored --nocapture measures`: needs a signed-in desktop. Prints how each monitor performs.
    #[test]
    #[ignore]
    fn measures_every_monitor() {
        use_real_pixels();
        // SAFETY: this thread's own setup.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
            MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
        }
        for m in monitors() {
            for side in [1920, 2560, 3840] {
                let size = fit(&m, side);
                for (name, c) in [("best", Capture::open(&m, size)), ("gdi", Gdi::open(&m, size).map(Capture::Gdi))] {
                    let run = || -> Res<String> {
                        let mut c = c?;
                        let (t, mut count) = (Instant::now(), 0);
                        while t.elapsed() < Duration::from_millis(500) {
                            count += u32::from(c.next(50)?);
                        }
                        let kind = if matches!(c, Capture::Dxgi(_)) { "dxgi" } else { "gdi" };
                        if let Ok(dir) = std::env::var("PLEXAR_TEST_PICTURES") {
                            let file = format!("{dir}/{}-{}x{}-{name}.nv12", &m.id[4..], size.0, size.1);
                            std::fs::write(file, c.picture())?;
                        }
                        let mut e = Encoder::new(size, FPS, bitrate(size))?;
                        let (first, key) = e.encode(c.picture(), true)?;
                        assert!(key && first.starts_with(&[0, 0, 0, 1]), "{:?}", &first[..first.len().min(8)]);
                        let t = Instant::now();
                        let sizes: Vec<usize> =
                            (0..20).map(|_| e.encode(c.picture(), false).unwrap().0.len()).collect();
                        assert!(sizes.iter().all(|s| *s > 0), "a picture did not come straight out: {sizes:?}");
                        Ok(format!(
                            "{kind}, {count} changes in 0.5 s, encode {:?}, first {} KB",
                            t.elapsed() / 20,
                            first.len() / 1024
                        ))
                    };
                    println!("{} {}x{} as {size:?} {name}: {:?}", m.id, m.width, m.height, run());
                }
            }
        }
    }
}
