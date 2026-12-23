//! The clipboard on the remote computer, as text, so copied text can move between the two machines.
use crate::Res;
use std::time::Duration;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::CF_UNICODETEXT;

/// Whoever else is using the clipboard lets go within moments, so a few short tries are enough.
struct Open;

impl Open {
    fn new() -> Res<Open> {
        for _ in 0..10 {
            // SAFETY: no window is passed, so the clipboard belongs to this thread until `Open` drops.
            if unsafe { OpenClipboard(None) }.is_ok() {
                return Ok(Open);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Err("the clipboard is busy".into())
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: this thread opened the clipboard in `new`.
        let _ = unsafe { CloseClipboard() };
    }
}

/// The text on the clipboard, or None when it holds something else (a picture, files).
pub fn get() -> Res<Option<String>> {
    let _open = Open::new()?;
    // SAFETY: the clipboard is open; the global memory is only read while locked, and stays owned by the clipboard.
    unsafe {
        let Ok(data) = GetClipboardData(CF_UNICODETEXT.0 as u32) else { return Ok(None) };
        let mem = HGLOBAL(data.0);
        let text = GlobalLock(mem).cast::<u16>();
        if text.is_null() {
            return Ok(None);
        }
        // The text ends at its first zero, never past the block that was allocated.
        let room = GlobalSize(mem) / size_of::<u16>();
        let len = (0..room).take_while(|&i| *text.add(i) != 0).count();
        let out = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        let _ = GlobalUnlock(mem);
        Ok(Some(out))
    }
}

/// Replaces the clipboard with `text`.
pub fn set(text: &str) -> Res<()> {
    let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    let _open = Open::new()?;
    // SAFETY: the clipboard is open; the block is filled while locked, and on success the clipboard owns it.
    unsafe {
        EmptyClipboard()?;
        let mem = GlobalAlloc(GMEM_MOVEABLE, wide.len() * size_of::<u16>())?;
        let dest = GlobalLock(mem).cast::<u16>();
        if dest.is_null() {
            let _ = GlobalFree(Some(mem));
            return Err("could not reach the clipboard memory".into());
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), dest, wide.len());
        let _ = GlobalUnlock(mem);
        if let Err(e) = SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(mem.0))) {
            let _ = GlobalFree(Some(mem));
            return Err(e.into());
        }
    }
    Ok(())
}

/// Changes every time anything is put on the clipboard, so polling it costs nothing.
pub fn sequence() -> u32 {
    // SAFETY: takes no arguments and reads a counter.
    unsafe { GetClipboardSequenceNumber() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "needs a desktop"]
    fn set_then_get_round_trips() {
        let before = sequence();
        set("héllo plexar").unwrap();
        assert_ne!(sequence(), before);
        assert_eq!(get().unwrap().as_deref(), Some("héllo plexar"));
    }
}
