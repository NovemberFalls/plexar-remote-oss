//! The person at the computer: are they there, do they agree, and what did they miss.
use crate::Res;
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{LazyLock, Mutex, Once};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTS_CURRENT_SERVER_HANDLE, WTSSendMessageW};
use windows::Win32::System::StationsAndDesktops::*;
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR};

const AWAY: Duration = Duration::from_secs(10 * 60);
const AGREED_FOR: Duration = Duration::from_secs(60 * 60);
/// So a refused helper cannot keep opening prompts.
const REFUSED_FOR: Duration = Duration::from_secs(60);
const ANSWER_SECS: u32 = 60;

/// Told when the person clicks Disconnect. Ends every session.
pub static DISCONNECT: Notify = Notify::const_new();

/// When the person last touched the mouse or keyboard. `None` while the computer is locked.
static TOUCHED: Mutex<Option<Instant>> = Mutex::new(None);
/// Windows' clock at the last input played back for a helper, which does not count as the person.
static PLAYED: AtomicU32 = AtomicU32::new(0);
/// Helpers who connected while nobody was there.
static MISSED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

#[derive(Default)]
struct Answers {
    agreed: HashMap<String, Instant>,
    refused: HashMap<String, Instant>,
}

static ANSWERS: LazyLock<Mutex<Answers>> = LazyLock::new(Mutex::default);

/// When the person last clicked Disconnect.
static PAUSED: Mutex<Option<Instant>> = Mutex::new(None);

/// Call after playing back input.
pub fn played() {
    // SAFETY: no pointers involved.
    PLAYED.store(unsafe { GetTickCount() }, Ordering::Relaxed);
}

fn last_input() -> Option<u32> {
    let mut info = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    // SAFETY: the size field is set.
    unsafe { GetLastInputInfo(&mut info) }.as_bool().then_some(info.dwTime)
}

#[derive(PartialEq)]
enum Desktop {
    Theirs,
    /// The lock screen, the sign-in screen, or an administrator prompt.
    Secure,
}

fn desktop() -> Desktop {
    // SAFETY: the handle is closed once, and the buffer's size is passed along.
    unsafe {
        let Ok(desk) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) else {
            return Desktop::Secure;
        };
        let mut name = [0u16; 64];
        let size = size_of_val(&name) as u32;
        let named = GetUserObjectInformationW(HANDLE(desk.0), UOI_NAME, Some(name.as_mut_ptr().cast()), size, None);
        let _ = CloseDesktop(desk);
        let name = String::from_utf16_lossy(&name);
        let theirs = named.is_ok() && name.trim_end_matches('\0').eq_ignore_ascii_case("default");
        if theirs { Desktop::Theirs } else { Desktop::Secure }
    }
}

/// Windows tells a locked session apart from one that shows an administrator prompt.
fn locked() -> bool {
    use windows::Win32::System::RemoteDesktop::*;
    if desktop() == Desktop::Theirs {
        return false;
    }
    let (mut data, mut size) = (windows::core::PWSTR::null(), 0);
    // SAFETY: Windows allocates the struct, which is read once and then freed.
    unsafe {
        let asked = WTSQuerySessionInformationW(
            Some(WTS_CURRENT_SERVER_HANDLE),
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut data,
            &mut size,
        );
        if asked.is_err() || data.is_null() {
            return true;
        }
        let info = data.0.cast::<WTSINFOEXW>().read_unaligned();
        WTSFreeMemory(data.0.cast());
        const UNLOCKED: i32 = 1;
        let level = info.Data.WTSInfoExLevel1;
        level.SessionFlags != UNLOCKED || level.UserName[0] == 0
    }
}

/// Keeps track of the person from now on, and tells them what they missed when they come back.
pub fn watch() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let mut seen = last_input();
        // SAFETY: no pointers involved.
        let idle = |at: u32| Duration::from_millis(unsafe { GetTickCount() }.wrapping_sub(at).into());
        let touched = seen.filter(|_| !locked()).and_then(|at| Instant::now().checked_sub(idle(at)));
        *TOUCHED.lock().unwrap() = touched;
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(1));
                let now = last_input();
                if locked() {
                    *TOUCHED.lock().unwrap() = None;
                } else if now != seen && !now.is_some_and(is_played) {
                    *TOUCHED.lock().unwrap() = Some(Instant::now());
                    welcome_back();
                }
                seen = now;
            }
        });
    });
}

/// Windows stamps the input a moment before or after we note the time.
fn is_played(at: u32) -> bool {
    at.wrapping_sub(PLAYED.load(Ordering::Relaxed)).wrapping_add(50) <= 100
}

fn welcome_back() {
    let missed = std::mem::take(&mut *MISSED.lock().unwrap());
    if !missed.is_empty() {
        let names = missed.into_iter().collect::<Vec<_>>().join(", ");
        let text = format!("{names} connected to this computer while you were away.");
        let _ = message(&text, MB_OK | MB_ICONINFORMATION, 0, false);
    }
}

fn is_there() -> bool {
    TOUCHED.lock().unwrap().is_some_and(|t| t.elapsed() < AWAY)
}

/// On the desktop of this program's session, also when SYSTEM asks. `secs` of 0 waits for ever.
fn message(text: &str, style: MESSAGEBOX_STYLE, secs: u32, wait: bool) -> Res<MESSAGEBOX_RESULT> {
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
            style | MB_SETFOREGROUND | MB_TOPMOST,
            secs,
            &mut answer,
            wait,
        )?;
    }
    Ok(answer)
}

/// Whether a helper may go on. The person is asked when they are there and `ask` is set.
pub async fn may_connect(key: &str, name: &str, ask: bool) -> bool {
    watch();
    if PAUSED.lock().unwrap().is_some_and(|at| at.elapsed() < REFUSED_FOR) {
        return false;
    }
    if !is_there() {
        MISSED.lock().unwrap().insert(name.into());
        return true;
    }
    if !ask {
        return true;
    }
    let text = format!(
        "{name} wants to help on this computer.\n\nIf you allow it, they can see and control your screen, run \
         commands, see what you copy, and send, open and take your files for the next hour. You can stop them at any time by pointing at the bar at the top of \
         the screen and clicking Disconnect.\n\nAllow {name} to connect?"
    );
    let style = MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2;
    agree(key, move || message(&text, style, ANSWER_SECS, true).is_ok_and(|a| a == IDYES)).await
}

async fn agree(key: &str, ask: impl FnOnce() -> bool + Send + 'static) -> bool {
    // Held while a prompt is open, so requests that arrive together share its answer.
    static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one = ONE.lock().await;
    {
        let answers = ANSWERS.lock().unwrap();
        if answers.refused.get(key).is_some_and(|at| at.elapsed() < REFUSED_FOR) {
            return false;
        }
        if answers.agreed.get(key).is_some_and(|at| at.elapsed() < AGREED_FOR) {
            return true;
        }
    }
    let yes = tokio::task::spawn_blocking(ask).await.unwrap_or(false);
    let mut answers = ANSWERS.lock().unwrap();
    if yes { &mut answers.agreed } else { &mut answers.refused }.insert(key.into(), Instant::now());
    yes
}

/// Whether the person's "yes" to this helper has run out. Not when nobody was asked.
pub fn lapsed(key: &str) -> bool {
    ANSWERS.lock().unwrap().agreed.get(key).is_some_and(|at| at.elapsed() >= AGREED_FOR)
}

/// Ends every session. Everyone has to wait a minute, and helpers who were allowed then ask again.
pub fn disconnect() {
    *PAUSED.lock().unwrap() = Some(Instant::now());
    take_back();
    DISCONNECT.notify_waiters();
}

fn take_back() {
    let mut answers = ANSWERS.lock().unwrap();
    for (key, _) in std::mem::take(&mut answers.agreed) {
        answers.refused.insert(key, Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    #[tokio::test]
    async fn one_answer_counts_until_the_person_disconnects() {
        let asked = Arc::new(AtomicUsize::new(0));
        let ask = |answer: bool| {
            let asked = asked.clone();
            move || {
                asked.fetch_add(1, Ordering::SeqCst);
                answer
            }
        };
        let (a, b) = tokio::join!(agree("al", ask(true)), agree("al", ask(true)));
        assert!(a && b && agree("al", ask(false)).await);
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        assert!(!agree("bo", ask(false)).await && !agree("bo", ask(true)).await);
        assert_eq!(asked.load(Ordering::SeqCst), 2);
        take_back();
        assert!(!agree("al", ask(true)).await);
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }
}
