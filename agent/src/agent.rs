//! The machine being helped. Managed machines trust the list their server signs; see `fleet` and `presence`.
//! Support sessions trust a one-time code and must be approved by the person at the screen.
use crate::exec::{CREATE_NO_WINDOW, Request};
use crate::fleet::{self, Access, Level, Person, Source};
use crate::service::{self, Shown};
use crate::wire::{Channel, Secret, Ws, check_hub, hub_connect, new_code, next_binary, parse_code, unhex_key};
use crate::{Res, home, presence, read_config, screen, update, watch, write_config};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::{Mutex, Notify};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

const SUPPORT_LIFETIME: Duration = Duration::from_secs(60 * 60);
const IDLE: Duration = Duration::from_secs(10 * 60);
const RETRY: Duration = Duration::from_secs(5);
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

#[derive(Deserialize, Serialize, Clone)]
pub struct Managed {
    pub hub: String,
    pub private: String,
    pub public: String,
    /// Missing in a setup from before 0.5.0. Nobody can connect then, until the computer joins again.
    #[serde(default)]
    pub from: Option<Source>,
}

/// How the computer decides whether a helper may go on.
/// How often a running session looks whether its helper may still be here.
const CHECK_AGAIN: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 60 });

enum Asks {
    Support(Arc<Consent>),
    /// With where to look for changes while the session runs.
    Managed(Access, Managed),
}

pub struct Consent {
    ask: Box<dyn Fn() -> bool + Send + Sync>,
    /// Shows the person what is happening: `{"ready"}`, `{"problem"}`, or the audit record of a request.
    show: Box<dyn Fn(&Value) + Send + Sync>,
    /// With when it was last used: a "Yes" is forgotten after IDLE without a connection, so a leaked code cannot
    /// slip back in unasked later in the hour.
    answer: Mutex<Option<(bool, Instant)>>,
    denied: Notify,
}

impl Consent {
    pub fn new(
        ask: impl Fn() -> bool + Send + Sync + 'static,
        show: impl Fn(&Value) + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self { ask: Box::new(ask), show: Box::new(show), answer: Mutex::new(None), denied: Notify::new() })
    }

    /// Asks once. The lock makes simultaneous requests wait for the same answer.
    async fn granted(self: &Arc<Self>) -> bool {
        let mut answer = self.answer.lock().await;
        let yes = match *answer {
            Some((yes, at)) if !yes || at.elapsed() < IDLE => yes,
            _ => {
                let me = self.clone();
                let asked = tokio::task::spawn_blocking(move || (me.ask)());
                matches!(timeout(Duration::from_secs(60), asked).await, Ok(Ok(true)))
            }
        };
        *answer = Some((yes, Instant::now()));
        if !yes {
            self.denied.notify_one();
        }
        yes
    }
}

/// Waits on the hub until an operator connects, then returns the socket and their first message.
async fn wait(hub: &str, room: &str, ready: impl Fn()) -> Res<(Ws, Vec<u8>)> {
    let mut ws = hub_connect(hub, json!({ "wait": room })).await?;
    ready();
    let first = next_binary(Some(&mut ws.0), &mut ws.1).await?;
    Ok((ws, first))
}

/// Dropping this future ends the session and every connection in it.
pub async fn run_support(hub: &str, code: &str, consent: Arc<Consent>) {
    let room = Secret::Code(code).room();
    // Outside `accept`, so a refusal can still be delivered after the loop stops.
    let mut sessions = JoinSet::new();
    let accept = async {
        loop {
            match wait(hub, &room, || (consent.show)(&json!({ "ready": true }))).await {
                Ok((ws, first)) => {
                    let (code, consent) = (code.to_string(), consent.clone());
                    sessions.spawn(async move {
                        let asks = Asks::Support(consent.clone());
                        if let Err(e) = session(ws, &first, &Secret::Code(&code), asks).await {
                            (consent.show)(&json!({ "problem": format!("Connection ended: {e}") }));
                        }
                    });
                }
                Err(e) => {
                    (consent.show)(&json!({ "problem": format!("Not connected ({e}). Trying again in 5 seconds.") }));
                    sleep(RETRY).await;
                }
            }
        }
    };
    tokio::select! {
        _ = accept => {}
        _ = sleep(SUPPORT_LIFETIME) => {}
        // Leaves time for the refusal to reach the operator.
        _ = consent.denied.notified() => sleep(Duration::from_secs(1)).await,
    }
}

/// `load` runs again for every session, so removing the config takes effect immediately.
/// Once the config is gone the agent exits.
pub async fn run_managed(load: impl Fn() -> Res<Managed> + Sync) -> Res<()> {
    loop {
        let cfg = load()?;
        let room = fleet::room(&cfg.public)?;
        let changed = async {
            loop {
                sleep(Duration::from_secs(5)).await;
                match load() {
                    // Joining again gives this computer new keys.
                    Ok(now) if now.public != cfg.public => return Ok(()),
                    Ok(_) => {}
                    Err(e) => return Err(e),
                }
            }
        };
        let waited = tokio::select! {
            w = wait(&cfg.hub, &room, || {}) => w,
            c = changed => match c {
                Ok(()) => continue,
                Err(e) => return Err(e),
            },
        };
        match waited {
            Ok((ws, first)) => {
                let cfg = load()?;
                tokio::spawn(async move {
                    if let Err(e) = managed_session(ws, &first, &cfg).await {
                        eprintln!("Session ended: {e}");
                    }
                });
            }
            Err(e) => {
                eprintln!("Not connected ({e}). Trying again in 5 seconds.");
                sleep(RETRY).await;
            }
        }
    }
}

async fn managed_session(ws: Ws, first: &[u8], cfg: &Managed) -> Res<()> {
    let from = cfg.from.as_ref().ok_or("this computer has no server yet")?;
    // Asked again for every session, and every minute during one, so a helper who was removed is soon out.
    let access: Access = fleet::fetch(&cfg.hub, from, &cfg.public, "access.json").await?;
    let (private, device) = (unhex_key(&cfg.private)?, unhex_key(&cfg.public)?);
    session(ws, first, &Secret::Key { private: &private, device: &device }, Asks::Managed(access, cfg.clone())).await
}

async fn session(ws: Ws, first: &[u8], secret: &Secret<'_>, asks: Asks) -> Res<()> {
    let people: &[Person] = if let Asks::Managed(a, _) = &asks { &a.people } else { &[] };
    let keys: Vec<String> = people.iter().map(|p| p.key.clone()).collect();
    let (mut ch, key) = Channel::accept(ws, first, secret, &keys).await?;
    let person = people.iter().find(|p| Some(&p.key) == key.as_ref());
    let who = person.map_or("Your support person", |p| &p.name).to_string();
    let req: Request = serde_json::from_value(timeout(Duration::from_secs(15), ch.recv()).await??)?;
    let watching = matches!(req, Request::Watch { .. } | Request::WatchTry { .. });
    // The server's owner is always first in the list it signs.
    let server = matches!(&asks, Asks::Managed(a, _) if a.people.first().is_some_and(|p| Some(&p.key) == key.as_ref()));
    if watching && !server {
        return ch.finish(&json!({ "error": "only the server can change what this computer watches" })).await;
    }
    // Someone with a support code was allowed everything by the person who read it out.
    let level = person.map_or(Level::Admin, |p| p.level);
    if level < req.needs() {
        return ch.finish(&json!({ "error": "you were not given access to do that on this computer" })).await;
    }
    // An update waits until this is over.
    let _busy = update::busy();
    let allowed = match &asks {
        Asks::Support(consent) => ch.keep_alive(consent.granted()).await,
        // The health checks read a fixed list of facts, so they never disturb anyone.
        // Neither does watching the network, which only the server can set up.
        Asks::Managed(..) if watching || matches!(req, Request::Diagnose { .. }) => true,
        Asks::Managed(a, _) => {
            ch.keep_alive(presence::may_connect(key.as_deref().unwrap_or_default(), &who, a.ask)).await
        }
    };
    if !allowed {
        return ch.finish(&json!({ "error": "the person at that computer did not allow the connection" })).await;
    }
    // Logged before running, and a failure to log stops the request.
    let record = audit(key.as_deref().unwrap_or("support-code"), &who, &req)?;
    if let Asks::Support(consent) = &asks {
        (consent.show)(&record);
    }
    let log = Log { operator: key.clone().unwrap_or_else(|| "support-code".into()), name: who.clone() };
    let end = log.clone();
    let work = async {
        if let Request::Screen { monitor, max_side } = req {
            return screen::serve(ch, who, monitor, max_side, log, level).await;
        }
        let result = ch.keep_alive(tokio::task::spawn_blocking(move || service::execute(req))).await?;
        ch.finish(&result.unwrap_or_else(|e| json!({ "error": e.to_string() }))).await
    };
    let done = tokio::select! {
        done = work => done,
        why = ends(&asks, key.as_deref().unwrap_or_default(), level) => Err(why.into()),
        () = presence::DISCONNECT.notified() => {
            if let Asks::Support(consent) = &asks {
                consent.denied.notify_one();
            }
            Err("the person at this computer disconnected".into())
        }
    };
    let _ = end.write(&json!({ "op": "end" }));
    done
}

/// Waits until a helper may no longer be here: removed from the list, or past the hour the person allowed.
async fn ends(asks: &Asks, key: &str, level: Level) -> &'static str {
    let Asks::Managed(_, cfg) = asks else { return std::future::pending().await };
    let Some(from) = &cfg.from else { return "this computer has no server any more" };
    loop {
        sleep(CHECK_AGAIN).await;
        // The kept list is used when the hub does not answer, so an error means there is no list any more.
        match fleet::fetch::<Access>(&cfg.hub, from, &cfg.public, "access.json").await {
            Ok(now) if !now.people.iter().any(|p| p.key == key) => {
                return "this helper no longer has access to this computer";
            }
            Ok(now) if now.people.iter().any(|p| p.key == key && p.level != level) => {
                return "what this helper may do has changed; connect again";
            }
            Ok(now) if now.ask && presence::lapsed(key) => {
                return "the hour the person allowed is over; connect again to ask for more";
            }
            Ok(_) => {}
            Err(_) => return "this computer is no longer in the server's list",
        }
    }
}

/// Writes what one helper does to the audit log.
#[derive(Clone)]
pub struct Log {
    operator: String,
    name: String,
}

impl Log {
    pub fn write(&self, request: &Value) -> Res<Value> {
        let time = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?.as_secs();
        let record = json!({ "unix_time": time, "operator": self.operator, "name": self.name, "request": request });
        std::fs::create_dir_all(home()?)?;
        let mut log = std::fs::OpenOptions::new().create(true).append(true).open(home()?.join("audit.jsonl"))?;
        log.write_all(format!("{record}\n").as_bytes())?;
        Ok(record)
    }
}

fn audit(operator: &str, name: &str, req: &Request) -> Res<Value> {
    let request = match req {
        // Without the keys they hold.
        Request::Watch { plan } => json!({ "op": "watch", "changed": plan.is_some() }),
        Request::WatchTry { action } => json!({ "op": "watch_try", "action": action.name }),
        _ => serde_json::to_value(req)?,
    };
    Log { operator: operator.into(), name: name.into() }.write(&request)
}

// ---- commands ----

#[link(name = "user32")]
unsafe extern "system" {
    fn MessageBoxW(owner: *mut std::ffi::c_void, text: *const u16, caption: *const u16, kind: u32) -> i32;
}

pub fn ask_user() -> bool {
    const YES_NO: u32 = 0x4;
    const WARNING: u32 = 0x30;
    const DEFAULT_NO: u32 = 0x100;
    const FOREGROUND_TOPMOST: u32 = 0x1_0000 | 0x4_0000;
    const YES: i32 = 6;
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let text = wide(
        "Someone with your support code wants to connect to this computer.\n\n\
         If you allow it, they can see and control your screen. They and the AI assistant they use can \
         run commands, see and change your files, see what you copy, send and take files, and close programs for up to \
         1 hour. They will not ask again unless nobody has connected for 10 minutes.\n\n\
         Only allow this if YOU contacted support. If someone called you unexpectedly, choose No.\n\n\
         Allow the connection?",
    );
    let caption = wide("Plexar Remote - allow remote access?");
    let kind = YES_NO | WARNING | DEFAULT_NO | FOREGROUND_TOPMOST;
    // SAFETY: both strings are NUL-terminated and outlive the call; a null owner is allowed.
    unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), kind) == YES }
}

/// The code as people read it out: `ABCDE-FGHJK-...`.
pub fn new_support_code() -> Res<String> {
    let code = new_code()?;
    Ok((0..code.len()).step_by(5).map(|i| &code[i..i + 5]).collect::<Vec<_>>().join("-"))
}

pub async fn support(hub: &str) -> Res<()> {
    let shown = new_support_code()?;
    println!("Plexar Remote support\n\nYour code:  {shown}\n");
    println!("Give it only to the support person you contacted. You will be asked before anyone connects.");
    println!("Everything they do is listed below. Close this window to end the session.\n");
    // JSON escaping also stops a command from writing control codes to this window.
    let show = |v: &Value| {
        if v["ready"].is_null() {
            println!("{v}")
        }
    };
    run_support(hub, &parse_code(&shown).expect("just made"), Consent::new(ask_user, show)).await;
    println!("The support session has ended.");
    // A prompt nobody answered is still on screen; exiting removes it.
    std::process::exit(0)
}

pub async fn managed() -> Res<()> {
    if let Err(e) = crate::keep_private() {
        eprintln!("The settings folder could not be protected: {e}");
    }
    presence::watch();
    watch::keep();
    let ended = tokio::select! {
        r = run_managed(|| read_config("agent.json")) => r,
        () = update::keep() => Ok(()),
    };
    // The program exits now, before the session's own thread could do this.
    screen::let_go();
    ended
}

/// Makes this computer managed, with administrator access when Windows gets an administrator's approval.
/// Returns whether it did. `program` is the command line exe.
pub fn enroll(program: &Path, cfg: &Managed) -> Res<bool> {
    check_hub(&cfg.hub)?;
    let new = cfg.from.as_ref().ok_or("the link is incomplete; ask for a new one")?;
    check_owner(&new.owner)?;
    write_config("agent.json", cfg)?;
    let Err(e) = enable_admin(program) else { return Ok(true) };
    if service::shown().is_some() {
        // The service keeps running with its old settings.
        std::fs::remove_file(home()?.join("agent.json"))?;
        return Err(e);
    }
    install(program)?;
    Ok(false)
}

/// A computer has one server.
pub fn check_owner(owner: &str) -> Res<()> {
    if device()?.and_then(|d| d.from).is_some_and(|(now, _)| now != owner) {
        return Err("someone else already manages this computer. Stop managed access first".into());
    }
    Ok(())
}

/// Copies `program` into the user's profile and starts it, now and whenever they sign in.
fn install(program: &Path) -> Res<()> {
    let exe = home()?.join("plexar-remote.exe");
    // Windows refuses to overwrite a running program. That one already reads the new settings by itself.
    match std::fs::copy(program, &exe) {
        Ok(_) => {}
        Err(_) if exe.exists() => return Ok(()),
        Err(e) => return Err(format!("could not copy the program: {e}").into()),
    }
    run_key()?.set_value("PlexarRemote", &format!("\"{}\" start", exe.display()))?;
    start(&exe)
}

/// How this computer is managed, if it is.
pub fn device() -> Res<Option<Shown>> {
    if let Some(s) = service::shown() {
        return Ok(Some(s));
    }
    if !home()?.join("agent.json").exists() {
        return Ok(None);
    }
    Ok(Some(Shown::new(&read_config("agent.json")?, None)))
}

/// Turns administrator access on, with the settings in `agent.json`. Windows asks an administrator first.
pub fn enable_admin(program: &Path) -> Res<()> {
    let config = home()?.join("agent.json");
    service::elevate(program, &["service-install", config.to_str().ok_or("unusual folder name")?])?;
    // The service has taken over, with the same device key.
    uninstall()
}

/// Ends managed access, with or without administrator access.
pub fn unmanage(program: &Path) -> Res<()> {
    if service::shown().is_some() { service::elevate(program, &["service-remove"]) } else { uninstall() }
}

fn uninstall() -> Res<()> {
    match run_key()?.delete_value("PlexarRemote") {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    // The running agent rereads this file for every session, so access ends here.
    std::fs::remove_file(home()?.join("agent.json"))?;
    watch::forget(&home()?);
    Ok(())
}

fn run_key() -> Res<winreg::RegKey> {
    Ok(winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER).create_subkey(RUN_KEY)?.0)
}

/// Starts the managed agent without a console window.
pub fn start(exe: &Path) -> Res<()> {
    Command::new(exe)
        .arg("agent")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    Ok(())
}
