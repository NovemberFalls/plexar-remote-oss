//! Administrator access. A Windows service keeps one agent running as SYSTEM in whatever session is on the monitors,
//! so the lock screen and administrator prompts can be seen and answered. Everyday requests still run as the
//! signed-in user, in a child process; only requests marked `admin` run as SYSTEM.
//!
//! Everything lives in Program Files, where only administrators can write. `private` is closed to everyone else.
use crate::agent::Managed;
use crate::exec::{self, Request};
use crate::wire::{check_hub, unhex_key};
use crate::{Res, read_config, update, watch, write_config};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::ffi::c_void;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use windows::Win32::Foundation::*;
use windows::Win32::Security::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::JobObjects::*;
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};
use windows::Win32::System::Services::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Shell::*;
use windows::core::{HSTRING, PCWSTR, PWSTR, w};

const NAME: PCWSTR = w!("PlexarRemote");
/// The argument that marks the agent the service starts.
const AGENT: &str = "service-agent";
const NO_SESSION: u32 = u32::MAX;

/// What anyone on this computer may know about its managed access. Never the private key.
#[derive(Deserialize, Serialize, Clone)]
pub struct Shown {
    pub hub: String,
    pub public: String,
    /// The server's signing key, and its owner in words.
    #[serde(default)]
    pub from: Option<(String, String)>,
    /// Set when administrator access is on.
    pub version: Option<String>,
}

impl Shown {
    pub fn new(cfg: &Managed, version: Option<String>) -> Self {
        let from = cfg.from.as_ref().map(|f| (f.owner.clone(), f.by.clone()));
        Self { hub: cfg.hub.clone(), public: cfg.public.clone(), from, version }
    }
}

fn folder() -> Res<PathBuf> {
    // Asked from Windows: the environment belongs to the user who starts the installer.
    // SAFETY: the returned string is copied, then freed once.
    unsafe {
        let p = SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, None)?;
        let path = p.to_string();
        CoTaskMemFree(Some(p.0.cast()));
        Ok(Path::new(&path?).join("Plexar Remote Service"))
    }
}

/// `None` when administrator access is off.
pub fn shown() -> Option<Shown> {
    serde_json::from_str(&std::fs::read_to_string(folder().ok()?.join("status.json")).ok()?).ok()
}

// ---- turning it on and off ----

/// Runs `program` with one of the `service-*` commands after Windows asks the person at this computer. Waits for it.
pub fn elevate(program: &Path, args: &[&str]) -> Res<()> {
    let args = args.iter().map(|a| format!("\"{a}\"")).collect::<Vec<_>>().join(" ");
    let (file, args) = (HSTRING::from(program), HSTRING::from(args));
    let mut run = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(args.as_ptr()),
        ..Default::default()
    };
    let mut code = 1;
    // SAFETY: the strings outlive the call, and the process handle is closed once.
    unsafe {
        ShellExecuteExW(&mut run).map_err(|_| "Windows did not get approval from an administrator")?;
        WaitForSingleObject(run.hProcess, INFINITE);
        let _ = GetExitCodeProcess(run.hProcess, &mut code);
        let _ = CloseHandle(run.hProcess);
    }
    if code == 0 {
        return Ok(());
    }
    let why = std::fs::read_to_string(folder()?.join("error.txt")).unwrap_or_default();
    Err(format!("that did not work. {why}").into())
}

/// The commands `elevate` runs. A failure is left where the app can read it.
pub fn elevated(args: &[&str]) -> Res<()> {
    let dir = folder()?;
    // Also keeps `read_config` away from the user's own files.
    // SAFETY: on Windows this is safe with other threads running.
    unsafe { std::env::set_var("PLEXAR_HOME", dir.join("private")) };
    let done = match args {
        ["service-install", config] => install(&dir, config),
        ["service-remove"] => remove(&dir),
        _ => Err("unknown command".into()),
    };
    if let Err(e) = &done {
        let _ = std::fs::write(dir.join("error.txt"), e.to_string());
    }
    done
}

/// Installs, or replaces the program and settings.
fn install(dir: &Path, config: &str) -> Res<()> {
    let cfg: Managed = serde_json::from_str(&std::fs::read_to_string(config)?)?;
    check_hub(&cfg.hub)?;
    let from = cfg.from.as_ref().ok_or("this computer has no server yet")?;
    for key in [&cfg.private, &cfg.public, &from.owner, &from.secret] {
        unhex_key(key)?;
    }
    let private = dir.join("private");
    std::fs::create_dir_all(&private)?;
    // SYSTEM and Administrators, and nothing inherited.
    let closed = Command::new(exec::system32("icacls.exe")?)
        .arg(&private)
        .args(["/inheritance:r", "/grant:r", "*S-1-5-18:(OI)(CI)F", "*S-1-5-32-544:(OI)(CI)F"])
        .creation_flags(exec::CREATE_NO_WINDOW)
        .output()?;
    if !closed.status.success() {
        return Err("could not protect the settings folder".into());
    }
    stop()?;
    let exe = dir.join("plexar-remote.exe");
    // The stopped agent may need a moment to let go of its file.
    let mut tries = 0;
    while let Err(e) = std::fs::copy(std::env::current_exe()?, &exe) {
        tries += 1;
        if tries > 20 {
            return Err(format!("could not copy the program: {e}").into());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    write_config("agent.json", &cfg)?;
    // What the user's own agent watched goes on. Without that, the service keeps its own.
    let watched = Path::new(config).with_file_name(watch::PLAN);
    if watched.exists() {
        std::fs::copy(watched, private.join(watch::PLAN))?;
    }
    let command = HSTRING::from(format!("\"{}\" service", exe.display()));
    // SAFETY: plain calls; every string and struct outlives its call.
    unsafe {
        let manager = Service(OpenSCManagerW(None, None, SC_MANAGER_CREATE_SERVICE)?);
        let service = match OpenServiceW(manager.0, NAME, SERVICE_ALL_ACCESS) {
            Ok(s) => Service(s),
            Err(_) => Service(CreateServiceW(
                manager.0,
                NAME,
                w!("Plexar Remote"),
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                &command,
                None,
                None,
                None,
                None,
                None,
            )?),
        };
        let text = w!("Lets the helpers you chose see, control and administer this computer.");
        let about = SERVICE_DESCRIPTIONW { lpDescription: PWSTR(text.as_ptr().cast_mut()) };
        ChangeServiceConfig2W(service.0, SERVICE_CONFIG_DESCRIPTION, Some((&raw const about).cast()))?;
        let mut again = [SC_ACTION { Type: SC_ACTION_RESTART, Delay: 5000 }];
        let failure = SERVICE_FAILURE_ACTIONSW {
            dwResetPeriod: 86400,
            cActions: 1,
            lpsaActions: again.as_mut_ptr(),
            ..Default::default()
        };
        ChangeServiceConfig2W(service.0, SERVICE_CONFIG_FAILURE_ACTIONS, Some((&raw const failure).cast()))?;
        StartServiceW(service.0, None)?;
    }
    // Ctrl+Alt+Del is a nicety: the service works without it.
    if let Err(e) = crate::sas::allow() {
        eprintln!("could not allow Ctrl+Alt+Del: {e}");
    }
    let _ = std::fs::remove_file(dir.join("error.txt"));
    tell(dir)
}

fn tell(dir: &Path) -> Res<()> {
    let shown = Shown::new(&read_config("agent.json")?, Some(env!("CARGO_PKG_VERSION").into()));
    Ok(std::fs::write(dir.join("status.json"), serde_json::to_string_pretty(&shown)?)?)
}

fn remove(dir: &Path) -> Res<()> {
    stop()?;
    // SAFETY: plain calls on handles that close themselves.
    unsafe {
        let manager = Service(OpenSCManagerW(None, None, SC_MANAGER_CONNECT)?);
        if let Ok(s) = OpenServiceW(manager.0, NAME, SERVICE_ALL_ACCESS) {
            DeleteService(Service(s).0)?;
        }
    }
    // The audit log stays.
    std::fs::remove_file(dir.join("private").join("agent.json"))?;
    watch::forget(&dir.join("private"));
    std::fs::remove_file(dir.join("status.json"))?;
    let _ = std::fs::remove_file(dir.join("plexar-remote.exe"));
    Ok(())
}

struct Service(SC_HANDLE);
impl Drop for Service {
    fn drop(&mut self) {
        // SAFETY: opened by us and closed once.
        let _ = unsafe { CloseServiceHandle(self.0) };
    }
}

/// Does nothing when the service is not there.
fn stop() -> Res<()> {
    // SAFETY: plain calls on handles that close themselves.
    unsafe {
        let manager = Service(OpenSCManagerW(None, None, SC_MANAGER_CONNECT)?);
        let Ok(service) = OpenServiceW(manager.0, NAME, SERVICE_ALL_ACCESS).map(Service) else { return Ok(()) };
        let mut status = SERVICE_STATUS::default();
        // Fails when it is already stopped, which the loop then sees.
        let _ = ControlService(service.0, SERVICE_CONTROL_STOP, &mut status);
        for _ in 0..100 {
            QueryServiceStatus(service.0, &mut status)?;
            if status.dwCurrentState == SERVICE_STOPPED {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    Err("the Plexar Remote service did not stop".into())
}

// ---- the service itself ----

static STOP: AtomicBool = AtomicBool::new(false);

/// What Windows starts. Returns when the service has stopped.
pub fn run() -> Res<()> {
    let mut name: Vec<u16> = "PlexarRemote\0".encode_utf16().collect();
    let table = [
        SERVICE_TABLE_ENTRYW { lpServiceName: PWSTR(name.as_mut_ptr()), lpServiceProc: Some(service_main) },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: the table ends with an empty entry and outlives the call.
    Ok(unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }?)
}

unsafe extern "system" fn control(code: u32, _: u32, _: *mut c_void, _: *mut c_void) -> u32 {
    if matches!(code, SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN) {
        STOP.store(true, Ordering::SeqCst);
    }
    NO_ERROR.0
}

unsafe extern "system" fn service_main(_: u32, _: *mut PWSTR) {
    // SAFETY: the handler is a plain function that lives as long as the program.
    let Ok(handle) = (unsafe { RegisterServiceCtrlHandlerExW(NAME, Some(control), None) }) else { return };
    let report = |state, exit| {
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN,
            dwWin32ExitCode: exit,
            ..Default::default()
        };
        // SAFETY: the handle stays valid for the life of the service.
        let _ = unsafe { SetServiceStatus(handle, &status) };
    };
    report(SERVICE_RUNNING, 0);
    let exit = u32::from(supervise().is_err());
    report(SERVICE_STOPPED, exit);
}

/// Keeps one agent in the session that is on the monitors. That session changes when people sign in or out.
fn supervise() -> Res<()> {
    let dir = folder()?;
    // SAFETY: on Windows this is safe with other threads running. The agent inherits it.
    unsafe { std::env::set_var("PLEXAR_HOME", dir.join("private")) };
    // An update may have changed the version.
    let _ = tell(&dir);
    let job = job()?;
    let mut agent: Option<(u32, OwnedHandle)> = None;
    while !STOP.load(Ordering::SeqCst) {
        // SAFETY: no pointers involved.
        let session = unsafe { WTSGetActiveConsoleSessionId() };
        if !agent.as_ref().is_some_and(|(s, p)| *s == session && running(p)) {
            if let Some((_, old)) = agent.take() {
                // Leaving without a word counts as a crash, so Windows starts the service again, with the new program.
                if exit_code(&old) == update::REPLACED {
                    std::process::exit(update::REPLACED as i32);
                }
                end(&old);
            }
            if session != NO_SESSION {
                // Fails for a moment while a session is being made. The next turn tries again.
                agent = start_agent(session, &job).ok().map(|p| (session, p));
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    if let Some((_, p)) = agent {
        end(&p);
    }
    Ok(())
}

/// Ends the agent if the service dies. Programs the agent starts are not part of it, so an update started from a
/// remote terminal is not cut off half way.
fn job() -> Res<OwnedHandle> {
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK;
    // SAFETY: the size matches the struct.
    unsafe {
        let job = owned(CreateJobObjectW(None, None)?);
        let size = size_of_val(&limits) as u32;
        SetInformationJobObject(raw(&job), JobObjectExtendedLimitInformation, (&raw const limits).cast(), size)?;
        Ok(job)
    }
}

/// Takes over a handle the caller just received and does not keep.
fn owned(h: HANDLE) -> OwnedHandle {
    // SAFETY: see above.
    unsafe { OwnedHandle::from_raw_handle(h.0) }
}

fn raw(h: &impl AsRawHandle) -> HANDLE {
    HANDLE(h.as_raw_handle())
}

fn running(process: &OwnedHandle) -> bool {
    // SAFETY: the handle is open.
    unsafe { WaitForSingleObject(raw(process), 0) == WAIT_TIMEOUT }
}

fn exit_code(process: &OwnedHandle) -> u32 {
    let mut code = 0;
    // SAFETY: the handle is open.
    let _ = unsafe { GetExitCodeProcess(raw(process), &mut code) };
    code
}

/// shortcut: a key a helper holds at this very moment stays down, add a stop signal if that is ever seen.
fn end(process: &OwnedHandle) {
    // SAFETY: the handle is open.
    unsafe {
        let _ = TerminateProcess(raw(process), 0);
        WaitForSingleObject(raw(process), 5000);
    }
}

fn start_agent(session: u32, job: &OwnedHandle) -> Res<OwnedHandle> {
    // SAFETY: every out pointer is a live local, and handles close themselves.
    unsafe {
        let (mut mine, mut token) = (HANDLE::default(), HANDLE::default());
        OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut mine)?;
        let mine = owned(mine);
        DuplicateTokenEx(raw(&mine), TOKEN_ALL_ACCESS, None, SecurityImpersonation, TokenPrimary, &mut token)?;
        let token = owned(token);
        SetTokenInformation(raw(&token), TokenSessionId, (&raw const session).cast(), 4)?;
        let start = STARTUPINFOW { cb: size_of::<STARTUPINFOW>() as u32, lpDesktop: desktop(), ..Default::default() };
        let made = spawn(&token, AGENT, false, CREATE_SUSPENDED, &start, None)?;
        // Outside the job it could outlive the service, so then it does not run at all.
        if let Err(e) = AssignProcessToJobObject(raw(job), raw(&made.process)) {
            end(&made.process);
            return Err(e.into());
        }
        ResumeThread(raw(&made.thread));
        Ok(made.process)
    }
}

fn desktop() -> PWSTR {
    // Windows only reads it.
    PWSTR(w!("winsta0\\default").as_ptr().cast_mut())
}

struct Made {
    process: OwnedHandle,
    thread: OwnedHandle,
}

/// Starts this same program under another token.
///
/// # Safety
/// `environment` must be a block from Windows, and the handles in `start` must be open.
unsafe fn spawn(
    token: &OwnedHandle,
    argument: &str,
    inherit: bool,
    flags: PROCESS_CREATION_FLAGS,
    start: *const STARTUPINFOW,
    environment: Option<*const c_void>,
) -> Res<Made> {
    let exe = std::env::current_exe()?;
    let folder = HSTRING::from(exe.parent().ok_or("no folder")?);
    let mut line: Vec<u16> = format!("\"{}\" {argument}\0", exe.display()).encode_utf16().collect();
    let mut made = PROCESS_INFORMATION::default();
    // SAFETY: the strings outlive the call; the rest is the caller's promise.
    unsafe {
        CreateProcessAsUserW(
            Some(raw(token)),
            &HSTRING::from(exe.as_path()),
            Some(PWSTR(line.as_mut_ptr())),
            None,
            None,
            inherit,
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT | flags,
            environment,
            &folder,
            start,
            &mut made,
        )?;
    }
    Ok(Made { process: owned(made.hProcess), thread: owned(made.hThread) })
}

// ---- requests ----

pub fn is_service_agent() -> bool {
    std::env::args().nth(1).as_deref() == Some(AGENT)
}

/// Runs a request with the rights it asked for.
pub fn execute(req: Request) -> Res<Value> {
    match (&req, is_service_agent()) {
        (Request::Run { admin: true, .. }, false) => Err("administrator access is not turned on at that computer. \
             Someone there can turn it on in Plexar Remote, under Managed access."
            .into()),
        (Request::Run { admin: true, .. }, true) | (_, false) => exec::execute(req),
        // These read nothing of the user's, so they also work while nobody is signed in.
        (Request::Diagnose { check }, true) if check == "devices" || check == "watched" => exec::execute(req),
        // The agent itself does the watching.
        (Request::Watch { .. } | Request::WatchTry { .. }, true) => exec::execute(req),
        _ => as_user(&req),
    }
}

/// OneDrive, Teams and the rest keep their settings per user, and a user's command must not gain rights by accident.
fn as_user(req: &Request) -> Res<Value> {
    let nobody =
        "nobody is signed in to Windows there. View the screen to sign in, or run the command as administrator.";
    // SAFETY: every out pointer is a live local; the environment block is freed once; handles close themselves.
    unsafe {
        let mut token = HANDLE::default();
        WTSQueryUserToken(WTSGetActiveConsoleSessionId(), &mut token).map_err(|_| nobody)?;
        let token = owned(token);
        let (child_in, mut to_child) = pipe(true)?;
        let (child_out, from_child) = pipe(false)?;
        // Only these two handles are passed on, whatever else is open at the moment.
        let handles = [raw(&child_in), raw(&child_out)];
        let mut room = 0;
        let _ = InitializeProcThreadAttributeList(None, 1, None, &mut room);
        let mut memory = vec![0usize; room.div_ceil(size_of::<usize>())];
        let list = LPPROC_THREAD_ATTRIBUTE_LIST(memory.as_mut_ptr().cast());
        InitializeProcThreadAttributeList(Some(list), 1, None, &mut room)?;
        let (kind, size) = (PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize, size_of_val(&handles));
        UpdateProcThreadAttribute(list, 0, kind, Some(handles.as_ptr().cast()), size, None, None)?;
        let mut start = STARTUPINFOEXW { lpAttributeList: list, ..Default::default() };
        start.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        start.StartupInfo.lpDesktop = desktop();
        start.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        start.StartupInfo.hStdInput = handles[0];
        start.StartupInfo.hStdOutput = handles[1];

        let mut environment = std::ptr::null_mut();
        CreateEnvironmentBlock(&mut environment, Some(raw(&token)), false)?;
        let info = (&raw const start).cast();
        let made = spawn(&token, "exec", true, EXTENDED_STARTUPINFO_PRESENT, info, Some(environment));
        let _ = DestroyEnvironmentBlock(environment);
        DeleteProcThreadAttributeList(list);
        made?;
        drop((child_in, child_out));
        // One line each way: a program the command leaves running could hold the pipe open for ever.
        writeln!(to_child, "{}", serde_json::to_string(req)?)?;
        let mut line = String::new();
        BufReader::new(from_child.take(8 << 20)).read_line(&mut line)?;
        Ok(serde_json::from_str(&line).map_err(|_| "the command's helper program stopped unexpectedly")?)
    }
}

/// The child's end, then ours. Only the child's end can be inherited.
fn pipe(child_reads: bool) -> Res<(File, File)> {
    let (mut read, mut write) = (HANDLE::default(), HANDLE::default());
    // SAFETY: both handles were just made and are owned here.
    unsafe {
        CreatePipe(&mut read, &mut write, None, 0)?;
        let (read, write) = (File::from(owned(read)), File::from(owned(write)));
        let (child, ours) = if child_reads { (read, write) } else { (write, read) };
        SetHandleInformation(raw(&child), HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT)?;
        Ok((child, ours))
    }
}

/// The child `as_user` starts: one request in, one answer out.
pub fn exec_child() -> Res<()> {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let reply = serde_json::from_str(&line).map_err(Into::into).and_then(exec::execute);
    println!("{}", reply.unwrap_or_else(|e| json!({ "error": e.to_string() })));
    Ok(())
}
