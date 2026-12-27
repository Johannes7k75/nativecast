//! Mouse, keyboard and clipboard for remote control.

use crate::{
    platform::SourceId,
    remote::{BUTTONS, Clipboard, Copied, Device, Input, TargetFn},
};
use anyhow::{Context, Result};
use std::sync::mpsc;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::{
            Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
            Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO},
        },
        System::DataExchange::{AddClipboardFormatListener, IsClipboardFormatAvailable, RegisterClipboardFormatW},
        UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
    core::{PCWSTR, w},
};

/// What a viewer may control: the shared monitor or window.
pub type Target = SourceId;

pub async fn open_device(target: TargetFn) -> Result<Device> {
    let input = Box::new(move |input| {
        inject(target(), input);
        true
    });
    Ok(Device { input, clipboard: open_clipboard(), repeats: true })
}

/// Without a target only things can be released.
fn inject(target: Option<Target>, input: Input) {
    let event = match input {
        Input::Move(x, y) => {
            let Some(area) = target.and_then(area) else { return };
            let point = point_in(area, x, y);
            let screen = unsafe {
                let [left, top, width, height] =
                    [SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN]
                        .map(|m| GetSystemMetrics(m));
                RECT { left, top, right: left + width, bottom: top + height }
            };
            let (dx, dy) = absolute(screen, point);
            mouse(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK, dx, dy, 0)
        }
        // Releasing is always allowed, or a button could get stuck.
        Input::Button(button, down) if !down || target.is_some_and(may_click) => button_event(button, down),
        Input::Key(code, down) if !down || target.is_some_and(|t| may_press(t, code)) => {
            let Some((scan, extended)) = scan_code(code) else { return };
            let mut flags = KEYEVENTF_SCANCODE;
            if extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            if !down {
                flags |= KEYEVENTF_KEYUP;
            }
            let ki = KEYBDINPUT { wScan: scan, dwFlags: flags, ..Default::default() };
            INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki } }
        }
        Input::Wheel(x, y) if target.is_some_and(may_click) => {
            if x != 0 {
                send(mouse(MOUSEEVENTF_HWHEEL, 0, 0, x as i32 as u32));
            }
            mouse(MOUSEEVENTF_WHEEL, 0, 0, y as i32 as u32)
        }
        _ => return,
    };
    send(event);
}

fn send(event: INPUT) {
    unsafe { SendInput(&[event], size_of::<INPUT>() as i32) };
}

fn mouse(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: u32) -> INPUT {
    let mi = MOUSEINPUT { dx, dy, mouseData: data, dwFlags: flags, ..Default::default() };
    INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi } }
}

fn button_event(button: u8, down: bool) -> INPUT {
    // Windows swaps the buttons again for people who use the left hand.
    let swapped = unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0;
    let button = if swapped && button < 2 { 1 - button } else { button };
    debug_assert!(button < BUTTONS);
    let (press, release, data) = match button {
        0 => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
        1 => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
        2 => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
        3 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, XBUTTON1),
        _ => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, XBUTTON2),
    };
    mouse(if down { press } else { release }, 0, 0, data as u32)
}

/// The part of the desktop that is being transmitted.
fn area(target: Target) -> Option<RECT> {
    let mut area = RECT::default();
    unsafe {
        match target {
            SourceId::Monitor(h) => {
                let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
                GetMonitorInfoW(HMONITOR(h as _), &mut info).as_bool().then_some(info.rcMonitor)
            }
            SourceId::Window(h) => {
                let window = HWND(h as _);
                let out = &mut area as *mut RECT as *mut _;
                // The captured picture has no invisible borders either.
                let found =
                    DwmGetWindowAttribute(window, DWMWA_EXTENDED_FRAME_BOUNDS, out, size_of::<RECT>() as u32).is_ok();
                (found && !IsIconic(window).as_bool()).then_some(area)
            }
        }
    }
}

fn point_in(area: RECT, x: u16, y: u16) -> POINT {
    let scale = |start: i32, end: i32, at: u16| start + ((end - start - 1).max(0) as f64 * at as f64 / 65535.0) as i32;
    POINT { x: scale(area.left, area.right, x), y: scale(area.top, area.bottom, y) }
}

/// `SendInput` wants 65536 steps across all monitors and rounds down.
fn absolute(screen: RECT, point: POINT) -> (i32, i32) {
    let scale = |start: i32, end: i32, at: i32| {
        let size = (end - start).max(1) as i64;
        (((at - start) as i64 * 65536 + size - 1) / size) as i32
    };
    (scale(screen.left, screen.right, point.x), scale(screen.top, screen.bottom, point.y))
}

fn process_of(window: HWND) -> u32 {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    pid
}

/// Someone who only sees one window must not type into another one. Menus and
/// dialogs of the same program are fine.
fn may_press(target: Target, code: u16) -> bool {
    match target {
        SourceId::Monitor(_) => true,
        // The Windows keys lead out of every program.
        SourceId::Window(_) if matches!(code, 125 | 126) => false,
        SourceId::Window(h) => process_of(unsafe { GetForegroundWindow() }) == process_of(HWND(h as _)),
    }
}

/// Whether the pointer is on the shared window. If another one covers it, the
/// shared window is raised, because the viewer cannot see what is in front.
fn may_click(target: Target) -> bool {
    let SourceId::Window(h) = target else { return true };
    let window = HWND(h as _);
    let is_below = || unsafe {
        let mut point = POINT::default();
        GetCursorPos(&mut point).is_ok() && process_of(WindowFromPoint(point)) == process_of(window)
    };
    is_below() || (raise(window) && is_below())
}

/// Only the program in front may bring a window forward, but everyone may make
/// one stay on top. Doing that for a moment has the same effect.
fn raise(window: HWND) -> bool {
    unsafe {
        let topmost = GetWindowLongPtrW(window, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0;
        if topmost || IsHungAppWindow(window).as_bool() {
            return false;
        }
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
        [HWND_TOPMOST, HWND_NOTOPMOST].iter().all(|order| SetWindowPos(window, Some(*order), 0, 0, 0, 0, flags).is_ok())
    }
}

/// Set 1 scan code and whether it needs the prefix E0. The Linux codes of the
/// main keys are the same numbers.
fn scan_code(code: u16) -> Option<(u16, bool)> {
    Some(match code {
        1..=83 | 86..=88 => (code, false),
        183..=193 => (code - 183 + 0x64, false), // F13 to F23
        194 => (0x76, false),
        _ => {
            let extended = match code {
                96 => 0x1c,                     // Enter on the number pad
                97 => 0x1d,                     // right Ctrl
                98 => 0x35,                     // divide
                99 => 0x37,                     // Print
                100 => 0x38,                    // right Alt
                102..=104 => code - 102 + 0x47, // Home, up, page up
                105 => 0x4b,
                106 => 0x4d,
                107..=111 => code - 107 + 0x4f, // End, down, page down, insert, delete
                113 => 0x20,                    // mute
                114 => 0x2e,
                115 => 0x30,
                125 => 0x5b, // Windows keys and menu
                126 => 0x5c,
                127 => 0x5d,
                163 => 0x19, // next, play, previous, stop
                164 => 0x22,
                165 => 0x10,
                166 => 0x24,
                _ => return None,
            };
            (extended, true)
        }
    })
}

/// Watches the clipboard without polling. The thread owns an invisible window,
/// which Windows notifies about every change.
pub fn open_clipboard() -> Option<Clipboard> {
    let (sender, copied) = unbounded_channel();
    let (ready, started) = mpsc::channel();
    std::thread::Builder::new()
        .name("clipboard".into())
        .spawn(move || {
            if let Err(e) = watch_clipboard(sender, &ready) {
                eprintln!("Zwischenablage: {e:#}");
            }
        })
        .ok()?;
    let watcher = Watcher(started.recv().ok()?);
    let write = Box::new(move |text: String| {
        // Belongs to the closure, so that the watcher ends with it.
        let _ = &watcher;
        let text = text.replace("\r\n", "\n").replace('\n', "\r\n");
        if let Err(e) = arboard::Clipboard::new().and_then(|mut c| c.set_text(text)) {
            eprintln!("Zwischenablage: {e}");
        }
    });
    Some(Clipboard { copied, write })
}

struct Watcher(isize);

impl Drop for Watcher {
    fn drop(&mut self) {
        let _ = unsafe { PostMessageW(Some(HWND(self.0 as _)), WM_CLOSE, WPARAM(0), LPARAM(0)) };
    }
}

fn watch_clipboard(copied: UnboundedSender<Copied>, ready: &mpsc::Sender<isize>) -> Result<()> {
    unsafe extern "system" fn procedure(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        unsafe {
            match message {
                // Sent, not posted. This wakes the loop below.
                WM_CLIPBOARDUPDATE => {
                    let _ = PostMessageW(Some(window), WM_APP, w, l);
                }
                WM_DESTROY => PostQuitMessage(0),
                _ => return DefWindowProcW(window, message, w, l),
            }
        }
        LRESULT(0)
    }
    let class = w!("nativecast-clipboard");
    unsafe {
        // Fails from the second time on, because it exists already.
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(procedure), lpszClassName: class, ..Default::default() });
        let parent = Some(HWND_MESSAGE);
        let window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            PCWSTR::null(),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            parent,
            None,
            None,
            None,
        )?;
        AddClipboardFormatListener(window).context("Änderungen werden nicht gemeldet")?;
        let _ = ready.send(window.0 as isize);
        if let Some(text) = clipboard_text() {
            let _ = copied.send(Copied { text, old: true });
        }
        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            if message.message == WM_APP
                && let Some(text) = clipboard_text()
            {
                let _ = copied.send(Copied { text, old: false });
            }
            DispatchMessageW(&message);
        }
    }
    Ok(())
}

/// Leaves out what password managers mark as confidential.
fn clipboard_text() -> Option<String> {
    let secret = unsafe {
        let format = RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing"));
        IsClipboardFormatAvailable(format).is_ok()
    };
    if secret {
        return None;
    }
    // Fails for anything but text.
    let text = arboard::Clipboard::new().ok()?.get_text().ok()?;
    Some(text.replace("\r\n", "\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_land_on_the_right_pixel_of_the_right_monitor() {
        // Three monitors, one of them left of the main one and one higher.
        let screen = RECT { left: -1920, top: -360, right: 5120, bottom: 1440 };
        let areas = [
            RECT { left: -1920, top: 0, right: 0, bottom: 1080 },
            RECT { left: 0, top: 0, right: 2560, bottom: 1440 },
            RECT { left: 2560, top: -360, right: 5120, bottom: 1080 },
        ];
        for area in areas {
            let corners = [(0, 0), (65535, 65535), (32768, 32768)].map(|(x, y)| point_in(area, x, y));
            assert_eq!(corners[0], POINT { x: area.left, y: area.top });
            assert_eq!(corners[1], POINT { x: area.right - 1, y: area.bottom - 1 });
            for point in corners {
                let (dx, dy) = absolute(screen, point);
                let back = |d: i32, start: i32, end: i32| start + (d as i64 * (end - start) as i64 / 65536) as i32;
                assert_eq!(back(dx, screen.left, screen.right), point.x);
                assert_eq!(back(dy, screen.top, screen.bottom), point.y);
            }
        }
    }

    #[test]
    fn scan_codes_match_the_keyboard() {
        assert_eq!(scan_code(30), Some((0x1e, false))); // A
        assert_eq!(scan_code(86), Some((0x56, false))); // the key next to the left Shift
        assert_eq!(scan_code(100), Some((0x38, true))); // AltGr
        assert_eq!(scan_code(111), Some((0x53, true))); // Delete
        assert_eq!(scan_code(194), Some((0x76, false))); // F24
        assert_eq!(scan_code(84), None);
        // No two keys share a code.
        let mut all: Vec<_> = (0..=crate::remote::MAX_KEY).filter_map(scan_code).collect();
        let count = all.len();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), count);
    }

    /// Moves the real mouse, presses real keys and replaces the clipboard.
    #[test]
    #[ignore = "takes over the desktop, only for CI"]
    fn input_and_clipboard_reach_windows() {
        let monitor = crate::platform::list_sources()[0].id;
        let area = area(monitor).unwrap();
        inject(Some(monitor), Input::Move(16384, 49151));
        std::thread::sleep(std::time::Duration::from_millis(200));
        let mut point = POINT::default();
        unsafe { GetCursorPos(&mut point).unwrap() };
        assert_eq!(point, point_in(area, 16384, 49151));

        let pressed = |key: VIRTUAL_KEY| unsafe { GetAsyncKeyState(key.0 as i32) } < 0;
        for (code, key) in [(42, VK_LSHIFT), (100, VK_RMENU), (67, VK_F9)] {
            for down in [true, false] {
                inject(Some(monitor), Input::Key(code, down));
                std::thread::sleep(std::time::Duration::from_millis(100));
                assert_eq!(pressed(key), down, "{code}");
            }
        }

        let next = |clipboard: &mut Clipboard, old: bool| {
            for _ in 0..50 {
                if let Ok(c) = clipboard.copied.try_recv()
                    && c.old == old
                {
                    return Some(c.text);
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            None
        };
        let mut clipboard = open_clipboard().unwrap();
        (clipboard.write)("Zeile 1\nZeile 2 äöü".into());
        assert_eq!(next(&mut clipboard, false).as_deref(), Some("Zeile 1\nZeile 2 äöü"));
        assert_eq!(arboard::Clipboard::new().unwrap().get_text().unwrap(), "Zeile 1\r\nZeile 2 äöü");
        assert_eq!(next(&mut open_clipboard().unwrap(), true).as_deref(), Some("Zeile 1\nZeile 2 äöü"));
    }
}
