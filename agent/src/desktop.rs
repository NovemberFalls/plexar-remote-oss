//! Windows shows the lock screen and administrator prompts on a desktop of their own. A thread sees and controls
//! only the desktop it is on, so it has to follow. Only SYSTEM may enter that other desktop.
use crate::Res;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::StationsAndDesktops::*;
use windows::Win32::System::Threading::GetCurrentThreadId;

/// Puts the thread back where it was when dropped.
pub struct Follow {
    first: HDESK,
    now: Option<(HDESK, Vec<u16>)>,
}

impl Follow {
    pub fn new() -> Res<Self> {
        // SAFETY: the returned handle is the thread's own and needs no closing.
        Ok(Self { first: unsafe { GetThreadDesktop(GetCurrentThreadId()) }?, now: None })
    }

    /// Moves this thread to the desktop on the monitors. The thread must not own a window.
    /// `true` means it changed. An error means Windows does not let this program in.
    pub fn follow(&mut self) -> Res<bool> {
        const GENERIC_ALL: DESKTOP_ACCESS_FLAGS = DESKTOP_ACCESS_FLAGS(0x1000_0000);
        // SAFETY: the handle is closed unless it is kept, and the name buffer's size is passed along.
        unsafe {
            let desk = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, GENERIC_ALL)?;
            let mut name = vec![0u16; 64];
            let size = size_of_val(&name[..]) as u32;
            let named = GetUserObjectInformationW(HANDLE(desk.0), UOI_NAME, Some(name.as_mut_ptr().cast()), size, None);
            if named.is_err() || self.now.as_ref().is_some_and(|(_, n)| *n == name) {
                let _ = CloseDesktop(desk);
                return Ok(named.map(|()| false)?);
            }
            if let Err(e) = SetThreadDesktop(desk) {
                let _ = CloseDesktop(desk);
                return Err(e.into());
            }
            if let Some((old, _)) = self.now.replace((desk, name)) {
                let _ = CloseDesktop(old);
            }
            Ok(true)
        }
    }
}

impl Follow {
    /// Whether this thread is on the desktop of the lock screen and administrator prompts.
    pub fn is_secure(&self) -> bool {
        self.now.as_ref().is_some_and(|(_, name)| {
            let end = name.iter().position(|c| *c == 0).unwrap_or(name.len());
            !String::from_utf16_lossy(&name[..end]).eq_ignore_ascii_case("Default")
        })
    }
}

impl Drop for Follow {
    fn drop(&mut self) {
        if let Some((desk, _)) = self.now.take() {
            // SAFETY: the process keeps `first` open, and `desk` is ours to close.
            unsafe {
                let _ = SetThreadDesktop(self.first);
                let _ = CloseDesktop(desk);
            }
        }
    }
}
