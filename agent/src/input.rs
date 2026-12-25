//! Mouse and keyboard. Without administrator access, Windows ignores these while a program running as administrator
//! is in front.
use crate::capture::Monitor;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Input {
    /// Where on the monitor, from 0 to 1.
    Move {
        x: f64,
        y: f64,
    },
    Button {
        button: u8,
        down: bool,
    },
    /// 120 is one notch of a wheel.
    Wheel {
        x: i32,
        y: i32,
    },
    /// The key's position on the keyboard, so the controlled computer's own layout decides the letter.
    Key {
        scan: u16,
        extended: bool,
        down: bool,
    },
    /// One UTF-16 unit typed without a key, as dictation tools and on-screen keyboards do. An emoji takes two.
    Char {
        unit: u16,
    },
}

/// Remembers what is held down, so that a lost connection cannot leave a key stuck.
#[derive(Default)]
pub struct Hands {
    keys: HashSet<(u16, bool)>,
    buttons: HashSet<u8>,
}

impl Hands {
    pub fn act(&mut self, input: &Input, on: &Monitor) {
        match *input {
            Input::Move { x, y } => {
                // SAFETY: no pointers involved.
                let [left, top, w, h] = [SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN]
                    .map(|m| unsafe { GetSystemMetrics(m) });
                let flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
                mouse(spot(x, on.x, on.width, left, w), spot(y, on.y, on.height, top, h), 0, flags);
            }
            Input::Button { button, down } => {
                let (press, release, data) = match button {
                    0 => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
                    1 => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
                    2 => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
                    3 | 4 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, i32::from(button - 2)),
                    _ => return,
                };
                if down {
                    self.buttons.insert(button)
                } else {
                    self.buttons.remove(&button)
                };
                mouse(0, 0, data, if down { press } else { release });
            }
            Input::Wheel { x, y } => {
                if y != 0 {
                    mouse(0, 0, y, MOUSEEVENTF_WHEEL);
                }
                if x != 0 {
                    mouse(0, 0, x, MOUSEEVENTF_HWHEEL);
                }
            }
            Input::Key { scan, extended, down } => {
                if down {
                    self.keys.insert((scan, extended))
                } else {
                    self.keys.remove(&(scan, extended))
                };
                key(scan, extended, down);
            }
            Input::Char { unit } => {
                keyboard(unit, KEYEVENTF_UNICODE);
                keyboard(unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP);
            }
        }
    }

    pub fn release_all(&mut self) {
        for (scan, extended) in self.keys.drain() {
            key(scan, extended, false);
        }
        let nowhere = Monitor { id: String::new(), x: 0, y: 0, width: 1, height: 1, primary: true };
        for button in self.buttons.clone() {
            self.act(&Input::Button { button, down: false }, &nowhere);
        }
    }
}

/// Shared by all sessions, so that it can also be cleared just before the program exits.
pub static HANDS: LazyLock<Mutex<Hands>> = LazyLock::new(Mutex::default);

pub fn let_go() {
    HANDS.lock().unwrap().release_all();
}

/// Windows wants 0 to 65535 across all monitors together. Aiming at the middle of a pixel lands on that pixel.
fn spot(at: f64, start: i32, size: i32, all_start: i32, all_size: i32) -> i32 {
    let pixel = start - all_start + (at.clamp(0.0, 1.0) * f64::from(size - 1)).round() as i32;
    ((f64::from(pixel) + 0.5) * 65536.0 / f64::from(all_size.max(1))) as i32
}

/// Moves the mouse one step and back, which wakes the monitors.
pub fn nudge() {
    mouse(1, 0, 0, MOUSEEVENTF_MOVE);
    mouse(-1, 0, 0, MOUSEEVENTF_MOVE);
}

fn mouse(dx: i32, dy: i32, data: i32, flags: MOUSE_EVENT_FLAGS) {
    let mi = MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: flags, ..Default::default() };
    send(INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi } });
}

fn key(scan: u16, extended: bool, down: bool) {
    let mut flags = KEYEVENTF_SCANCODE;
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    keyboard(scan, flags);
}

fn keyboard(scan: u16, flags: KEYBD_EVENT_FLAGS) {
    let ki = KEYBDINPUT { wScan: scan, dwFlags: flags, ..Default::default() };
    send(INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki } });
}

fn send(input: INPUT) {
    // SAFETY: one fully initialised INPUT and its true size.
    unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
    crate::presence::played();
}

/// The pointer's current shape as a CSS cursor name. Custom pointers count as an arrow.
pub fn cursor() -> &'static str {
    let shapes = [
        (IDC_IBEAM, "text"),
        (IDC_HAND, "pointer"),
        (IDC_WAIT, "wait"),
        (IDC_APPSTARTING, "progress"),
        (IDC_CROSS, "crosshair"),
        (IDC_NO, "not-allowed"),
        (IDC_SIZEALL, "move"),
        (IDC_SIZENS, "ns-resize"),
        (IDC_SIZEWE, "ew-resize"),
        (IDC_SIZENWSE, "nwse-resize"),
        (IDC_SIZENESW, "nesw-resize"),
    ];
    let mut info = CURSORINFO { cbSize: size_of::<CURSORINFO>() as u32, ..Default::default() };
    // SAFETY: the size field is set; system cursors are shared and need no release.
    unsafe {
        if GetCursorInfo(&mut info).is_err() {
            return "default";
        }
        let same = |id| LoadCursorW(None, id).is_ok_and(|c| c == info.hCursor);
        shapes.into_iter().find(|(id, _)| same(*id)).map_or("default", |(_, name)| name)
    }
}

#[cfg(test)]
mod tests {
    use super::spot;

    #[test]
    fn corners_land_on_the_right_pixel_of_the_right_monitor() {
        // A 3840 wide monitor that starts at -1920, on a desktop 9600 wide that starts at -3840.
        let pixel = |at| (i64::from(spot(at, -1920, 3840, -3840, 9600)) * 9600 / 65536) as i32 - 3840;
        assert_eq!((pixel(0.0), pixel(1.0), pixel(9.0)), (-1920, 1919, 1919));
    }
}
