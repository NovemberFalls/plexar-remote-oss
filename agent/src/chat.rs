//! Chat with the person at the remote computer, through a chat window started as that person.
//!
//! The window is the desktop app in chat mode, `Plexar Remote.exe chat "<helper>"`, one JSON line per message each way.
//! When it cannot be started, messages still arrive as plain Windows message boxes, but nobody can answer.
use crate::Res;
use crate::service::is_service_agent;
use serde_json::{Value, json};
use std::ffi::c_void;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use windows::Win32::Foundation::*;
use windows::Win32::Security::TOKEN_QUERY;
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::RemoteDesktop::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Shell::GetUserProfileDirectoryW;
use windows::Win32::UI::WindowsAndMessaging::{MB_OK, MB_SETFOREGROUND, MB_TOPMOST, MESSAGEBOX_RESULT};
use windows::core::{HSTRING, PCWSTR, PWSTR, w};

/// Longest message taken from the window, in characters.
const LONGEST: usize = 4000;
/// Longest line read from the window, in bytes: room for LONGEST characters escaped in JSON.
const MAX_LINE: u64 = 64 << 10;
/// How long the window gets to close by itself once the helper leaves.
const GRACE_MS: u32 = 2000;

pub struct Chat {
    helper: String,
    /// `None` once the window is gone or never started: then messages go to message boxes.
    to: Option<File>,
    process: Option<OwnedHandle>,
    replies: Option<Receiver<String>>,
}

impl Chat {
    /// Never fails for want of a window: without one, `say` shows message boxes instead.
    pub fn open(helper: &str) -> Res<Chat> {
        let mut chat = Chat { helper: helper.into(), to: None, process: None, replies: None };
        if let Ok((to, from, process)) = start(helper) {
            let (tx, rx) = channel();
            std::thread::spawn(move || {
                let mut from = BufReader::new(from);
                while let Some(line) = next_line(&mut from) {
                    if let Some(text) = line.as_deref().and_then(reply)
                        && tx.send(text).is_err()
                    {
                        break;
                    }
                }
            });
            (chat.to, chat.process, chat.replies) = (Some(to), Some(process), Some(rx));
        }
        Ok(chat)
    }

    pub fn say(&mut self, text: &str) -> Res<()> {
        if let Some(to) = &mut self.to {
            let line = json!({ "from": self.helper, "text": text });
            if writeln!(to, "{line}").and_then(|_| to.flush()).is_ok() {
                return Ok(());
            }
            self.to = None;
        }
        message(&format!("{} says: {text}", self.helper))
    }

    /// Handed out once.
    pub fn replies(&mut self) -> Option<Receiver<String>> {
        self.replies.take()
    }
}

impl Drop for Chat {
    fn drop(&mut self) {
        // Closing its input tells the window the helper left.
        self.to = None;
        if let Some(process) = self.process.take() {
            // Not in the caller's thread: dropping must not wait.
            std::thread::spawn(move || {
                // SAFETY: the handle is open until this thread ends.
                unsafe {
                    if WaitForSingleObject(raw(&process), GRACE_MS) == WAIT_TIMEOUT {
                        let _ = TerminateProcess(raw(&process), 0);
                    }
                }
            });
        }
    }
}

/// The next line from the window, `Some(None)` for one longer than MAX_LINE (skipped without holding it), `None` at
/// the end. The window runs as the user, so it must not be able to make the agent hold gigabytes.
fn next_line(from: &mut impl BufRead) -> Option<Option<String>> {
    let (mut line, mut long) = (Vec::new(), false);
    loop {
        line.clear();
        if from.take(MAX_LINE).read_until(b'\n', &mut line).ok()? == 0 {
            return None;
        }
        if line.ends_with(b"\n") {
            return Some((!long).then(|| String::from_utf8_lossy(&line).into_owned()));
        }
        long = true;
    }
}

/// The text of one line from the window, or `None` for a line that is not a message.
fn reply(line: &str) -> Option<String> {
    let v: Value = serde_json::from_str(line).ok()?;
    Some(v.get("text")?.as_str()?.chars().take(LONGEST).collect())
}

/// Our end of its input, our end of its output, and the process.
fn start(helper: &str) -> Res<(File, File, OwnedHandle)> {
    let system = is_service_agent();
    let token = token(system)?;
    let exe = app(&token)?;
    if !system {
        let mut child =
            Command::new(&exe).args(["chat", helper]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
        let to = File::from(OwnedHandle::from(child.stdin.take().ok_or("no input")?));
        let from = File::from(OwnedHandle::from(child.stdout.take().ok_or("no output")?));
        return Ok((to, from, child.into()));
    }
    as_user(&token, &exe, helper)
}

/// The console user's when running as SYSTEM, else our own.
fn token(system: bool) -> Res<OwnedHandle> {
    let mut token = HANDLE::default();
    // SAFETY: the out pointer is a live local, and the handle closes itself.
    unsafe {
        if system {
            WTSQueryUserToken(WTSGetActiveConsoleSessionId(), &mut token)?;
        } else {
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
        }
    }
    Ok(owned(token))
}

/// The app installed for that user, else the one next to this program.
fn app(token: &OwnedHandle) -> Res<PathBuf> {
    let name = "Plexar Remote.exe";
    let mut size = 0u32;
    // SAFETY: the first call only asks for the size; the buffer then has room for it.
    let profile = unsafe {
        let _ = GetUserProfileDirectoryW(raw(token), None, &mut size);
        let mut buffer = vec![0u16; size as usize];
        GetUserProfileDirectoryW(raw(token), Some(PWSTR(buffer.as_mut_ptr())), &mut size)?;
        String::from_utf16_lossy(&buffer[..size.saturating_sub(1) as usize])
    };
    let installed = PathBuf::from(profile).join("AppData\\Local\\Plexar Remote").join(name);
    if installed.is_file() {
        return Ok(installed);
    }
    let beside = std::env::current_exe()?.parent().ok_or("no folder")?.join(name);
    if beside.is_file() { Ok(beside) } else { Err("the Plexar Remote app is not installed".into()) }
}

/// Starts the app as the console user. Copied from `service::as_user`, whose helpers are private to it.
fn as_user(token: &OwnedHandle, exe: &std::path::Path, helper: &str) -> Res<(File, File, OwnedHandle)> {
    let (child_in, to_child) = pipe(true)?;
    let (child_out, from_child) = pipe(false)?;
    let mut line: Vec<u16> =
        format!("{} chat {}\0", quote(&exe.display().to_string()), quote(helper)).encode_utf16().collect();
    let folder = HSTRING::from(exe.parent().ok_or("no folder")?);
    let mut made = PROCESS_INFORMATION::default();
    // SAFETY: every out pointer is a live local; the attribute list and environment block outlive the call and are
    // freed once; handles close themselves.
    unsafe {
        // Only these two handles are passed on, whatever else is open at the moment.
        let handles = [raw(&child_in), raw(&child_out)];
        let mut room = 0;
        let _ = InitializeProcThreadAttributeList(None, 1, None, &mut room);
        let mut memory = vec![0usize; room.div_ceil(size_of::<usize>())];
        let list = LPPROC_THREAD_ATTRIBUTE_LIST(memory.as_mut_ptr().cast());
        InitializeProcThreadAttributeList(Some(list), 1, None, &mut room)?;
        let (kind, size) = (PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize, size_of_val(&handles));
        let set = UpdateProcThreadAttribute(list, 0, kind, Some(handles.as_ptr().cast()), size, None, None);
        if let Err(e) = set {
            DeleteProcThreadAttributeList(list);
            return Err(e.into());
        }
        let mut start = STARTUPINFOEXW { lpAttributeList: list, ..Default::default() };
        start.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        start.StartupInfo.lpDesktop = PWSTR(w!("winsta0\\default").as_ptr().cast_mut());
        start.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        start.StartupInfo.hStdInput = handles[0];
        start.StartupInfo.hStdOutput = handles[1];
        let mut environment: *mut c_void = std::ptr::null_mut();
        let made_ok = CreateEnvironmentBlock(&mut environment, Some(raw(token)), false).and_then(|_| {
            let done = CreateProcessAsUserW(
                Some(raw(token)),
                &HSTRING::from(exe),
                Some(PWSTR(line.as_mut_ptr())),
                None,
                None,
                true,
                CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
                Some(environment.cast_const()),
                &folder,
                (&raw const start).cast(),
                &mut made,
            );
            let _ = DestroyEnvironmentBlock(environment);
            done
        });
        DeleteProcThreadAttributeList(list);
        made_ok?;
        let _ = CloseHandle(made.hThread);
    }
    Ok((to_child, from_child, owned(made.hProcess)))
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

/// Takes over a handle the caller just received and does not keep.
fn owned(h: HANDLE) -> OwnedHandle {
    // SAFETY: see above.
    unsafe { OwnedHandle::from_raw_handle(h.0) }
}

fn raw(h: &impl AsRawHandle) -> HANDLE {
    HANDLE(h.as_raw_handle())
}

/// One argument for a CreateProcess command line, read back unchanged by the C runtime's parser.
fn quote(arg: &str) -> String {
    let mut out = String::from("\"");
    let mut slashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => slashes += 1,
            '"' => {
                // Backslashes before a quote are doubled, plus one for the quote itself.
                out.extend(std::iter::repeat_n('\\', slashes * 2 + 1));
                slashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat_n('\\', slashes));
                slashes = 0;
            }
        }
        if c != '\\' {
            out.push(c);
        }
    }
    // Before the closing quote, so it is not escaped.
    out.extend(std::iter::repeat_n('\\', slashes * 2));
    out.push('"');
    out
}

/// A box on this program's session's desktop, also when SYSTEM asks. Does not wait for it to be closed.
fn message(text: &str) -> Res<()> {
    let (title, text) = (HSTRING::from("Plexar Remote"), HSTRING::from(text));
    let (mut session, mut answer) = (0, MESSAGEBOX_RESULT::default());
    // SAFETY: Windows only reads the strings, whose lengths in bytes are passed along.
    unsafe {
        ProcessIdToSessionId(GetCurrentProcessId(), &mut session)?;
        WTSSendMessageW(
            Some(WTS_CURRENT_SERVER_HANDLE),
            session,
            PCWSTR(title.as_ptr()),
            title.len() as u32 * 2,
            PCWSTR(text.as_ptr()),
            text.len() as u32 * 2,
            MB_OK | MB_SETFOREGROUND | MB_TOPMOST,
            0,
            &mut answer,
            false,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_like_the_c_runtime() {
        assert_eq!(quote("Ann"), r#""Ann""#);
        assert_eq!(quote(""), r#""""#);
        assert_eq!(quote("Ann Lee"), r#""Ann Lee""#);
        assert_eq!(quote(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(quote(r"a\b"), r#""a\b""#);
        assert_eq!(quote(r#"a\"b"#), r#""a\\\"b""#);
        assert_eq!(quote(r"end\"), r#""end\\""#);
        assert_eq!(quote(r"C:\Program Files\x.exe"), r#""C:\Program Files\x.exe""#);
    }

    #[test]
    fn reads_only_messages() {
        assert_eq!(reply(r#"{"text":"hello"}"#).as_deref(), Some("hello"));
        assert_eq!(reply("not json"), None);
        assert_eq!(reply(r#"{"text":5}"#), None);
        assert_eq!(reply(r#"{"other":"x"}"#), None);
        let long = json!({ "text": "x".repeat(5000) }).to_string();
        assert_eq!(reply(&long).map(|t| t.chars().count()), Some(LONGEST));
    }

    #[test]
    fn skips_lines_that_are_too_long() {
        let input = format!("a\n{}\nb\n", "x".repeat(MAX_LINE as usize * 3));
        let mut from = std::io::Cursor::new(input);
        assert_eq!(next_line(&mut from), Some(Some("a\n".into())));
        assert_eq!(next_line(&mut from), Some(None));
        assert_eq!(next_line(&mut from), Some(Some("b\n".into())));
        assert_eq!(next_line(&mut from), None);
    }
}
