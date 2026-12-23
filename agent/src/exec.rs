//! What a connected operator can ask for. `service::execute` decides which Windows user it runs as.
use crate::fleet::Level;
use crate::{Res, checks, watch};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use sysinfo::{Pid, ProcessesToUpdate, System};

pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;
pub const MAX_TIMEOUT: u64 = 300;
const MAX_OUTPUT: usize = 100_000;

#[derive(Deserialize, Serialize, Clone, Copy, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Shell {
    Powershell,
    Pwsh,
    Cmd,
    Bash,
}

#[derive(Deserialize, Serialize, Debug)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Diagnose {
        check: String,
    },
    Run {
        shell: Shell,
        command: String,
        timeout_secs: u64,
        /// As SYSTEM. Left out when false, so older agents still understand the request.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        admin: bool,
    },
    Processes {},
    Close {
        pid: u32,
        name: String,
        force: bool,
    },
    /// Turns the connection into a live view of one monitor, with mouse and keyboard. See `screen`.
    Screen {
        monitor: Option<String>,
        max_side: u32,
    },
    /// What this computer watches on its network. With a `plan`, replaces it. Only for the server; see `watch`.
    Watch {
        plan: Option<watch::Plan>,
    },
    /// Makes an action's call once, to see whether it works. Only for the server.
    WatchTry {
        action: watch::Action,
    },
}

impl Request {
    /// The least a helper must be allowed for this.
    pub fn needs(&self) -> Level {
        match self {
            Self::Diagnose { .. } | Self::Screen { .. } => Level::View,
            Self::Run { admin: false, .. } | Self::Processes {} | Self::Close { .. } => Level::Full,
            Self::Run { admin: true, .. } | Self::Watch { .. } | Self::WatchTry { .. } => Level::Admin,
        }
    }
}

pub fn execute(req: Request) -> Res<Value> {
    match req {
        Request::Diagnose { check } => {
            let mut report = checks::run(&check)?;
            crate::redact(&mut report, &std::env::var("USERPROFILE").unwrap_or_default());
            Ok(report)
        }
        Request::Run { shell, command, timeout_secs, .. } => {
            run(shell, &command, Duration::from_secs(timeout_secs.clamp(1, MAX_TIMEOUT)))
        }
        Request::Processes {} => processes(),
        Request::Close { pid, name, force } => close(pid, &name, force),
        Request::Watch { plan } => watch::plan(plan),
        Request::WatchTry { action } => watch::try_out(&action),
        Request::Screen { .. } => Err("the screen needs its own connection".into()),
    }
}

/// Absolute paths, so a program planted in the current folder or PATH is never picked up.
pub fn system32(exe: &str) -> Res<PathBuf> {
    use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
    // Asked of Windows itself: a user can change the SystemRoot variable that an administrator's copy then reads.
    let mut dir = [0u16; 260];
    // SAFETY: Windows writes at most the buffer's length.
    let n = unsafe { GetSystemDirectoryW(Some(&mut dir)) } as usize;
    let dir = dir.get(..n).filter(|d| !d.is_empty()).ok_or("Windows did not say where it is installed")?;
    Ok(PathBuf::from(String::from_utf16(dir)?).join(exe))
}

fn run(shell: Shell, command: &str, limit: Duration) -> Res<Value> {
    let programs = PathBuf::from(std::env::var("ProgramFiles")?);
    let git_bash = programs.join(r"Git\bin\bash.exe");
    let exe = match shell {
        Shell::Powershell => system32(r"WindowsPowerShell\v1.0\powershell.exe")?,
        Shell::Pwsh => programs.join(r"PowerShell\7\pwsh.exe"),
        Shell::Cmd => system32("cmd.exe")?,
        Shell::Bash if git_bash.is_file() => git_bash,
        // The WSL launcher.
        Shell::Bash => system32("bash.exe")?,
    };
    if !exe.is_file() {
        return Err(format!("{shell:?} is not installed on this machine").into());
    }
    let mut cmd = Command::new(exe);
    match shell {
        Shell::Powershell | Shell::Pwsh => {
            let utf8 = format!("[Console]::OutputEncoding=[Text.Encoding]::UTF8\n{command}");
            cmd.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", &utf8])
        }
        // cmd.exe has its own quoting rules, so pass the line through untouched.
        Shell::Cmd => cmd.raw_arg(format!("/d /s /c \"chcp 65001>nul & {command}\"")),
        Shell::Bash => cmd.args(["-lc", command]),
    };
    if let Some(home) = std::env::var_os("USERPROFILE") {
        cmd.current_dir(home);
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    let stdout = collect(child.stdout.take().unwrap());
    let stderr = collect(child.stderr.take().unwrap());

    let start = Instant::now();
    let mut timed_out = false;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if start.elapsed() > limit {
            timed_out = true;
            // Ends the whole tree; killing only the shell would leave its children running.
            let _ = quiet(&system32("taskkill.exe")?, &["/T", "/F", "/PID", &child.id().to_string()]);
            let _ = child.kill();
            break child.wait()?;
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    // A program the command launched can hold the pipes open forever, so stop reading after a short grace.
    let grace = Instant::now();
    while grace.elapsed() < Duration::from_secs(1) && !(stdout.lock().unwrap().done && stderr.lock().unwrap().done) {
        std::thread::sleep(Duration::from_millis(10));
    }
    let (out, err) = (stdout.lock().unwrap(), stderr.lock().unwrap());
    Ok(json!({
        "exit_code": status.code(),
        "timed_out": timed_out,
        "stdout": String::from_utf8_lossy(&out.data),
        "stderr": String::from_utf8_lossy(&err.data),
        "truncated": out.truncated || err.truncated,
    }))
}

#[derive(Default)]
struct Output {
    data: Vec<u8>,
    truncated: bool,
    done: bool,
}

/// Keeps reading past the cap so the command never blocks on a full pipe.
fn collect(mut pipe: impl Read + Send + 'static) -> Arc<Mutex<Output>> {
    let out = Arc::new(Mutex::new(Output::default()));
    let shared = out.clone();
    std::thread::spawn(move || {
        let mut buf = [0; 8192];
        while let Ok(n @ 1..) = pipe.read(&mut buf) {
            let mut o = shared.lock().unwrap();
            let keep = n.min(MAX_OUTPUT - o.data.len());
            o.data.extend_from_slice(&buf[..keep]);
            o.truncated |= keep < n;
        }
        shared.lock().unwrap().done = true;
    });
    out
}

fn quiet(exe: &Path, args: &[&str]) -> std::io::Result<std::process::Output> {
    Command::new(exe).args(args).stdin(Stdio::null()).creation_flags(CREATE_NO_WINDOW).output()
}

fn snapshot() -> Res<System> {
    let mut sys = System::new()?;
    sys.refresh_processes(ProcessesToUpdate::All, true);
    Ok(sys)
}

/// The 40 largest processes, plus every program Windows reports as not responding.
fn processes() -> Res<Value> {
    let hung = quiet(&system32("tasklist.exe")?, &["/FI", "STATUS eq NOT RESPONDING", "/FO", "CSV", "/NH"])?;
    let hung: Vec<u32> =
        String::from_utf8_lossy(&hung.stdout).lines().filter_map(|l| l.split("\",\"").nth(1)?.parse().ok()).collect();
    let sys = snapshot()?;
    let mut all: Vec<_> = sys.processes().values().collect();
    all.sort_by_key(|p| (!hung.contains(&p.pid().as_u32()), std::cmp::Reverse(p.memory())));
    let list: Vec<Value> = all
        .iter()
        .take(40 + hung.len())
        .map(|p| {
            let pid = p.pid().as_u32();
            json!({ "pid": pid, "name": p.name().to_string_lossy(), "memory_mib": p.memory() >> 20, "not_responding": hung.contains(&pid) })
        })
        .collect();
    Ok(json!({ "processes": list, "total": all.len() }))
}

/// The name must match because Windows reuses process IDs.
fn close(pid: u32, name: &str, force: bool) -> Res<Value> {
    let sys = snapshot()?;
    let actual = sys.process(Pid::from_u32(pid)).map(|p| p.name().to_string_lossy().into_owned());
    if !actual.is_some_and(|a| a.eq_ignore_ascii_case(name)) {
        return Err(format!("process {pid} is not {name}; list processes again").into());
    }
    let pid = pid.to_string();
    let mut args = vec!["/PID", &pid];
    if force {
        args.push("/F");
    }
    let out = quiet(&system32("taskkill.exe")?, &args)?;
    let text = if out.status.success() { &out.stdout } else { &out.stderr };
    Ok(json!({ "ok": out.status.success(), "message": String::from_utf8_lossy(text).trim() }))
}
