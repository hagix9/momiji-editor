// SPDX-License-Identifier: Apache-2.0
#![allow(unsafe_code)] // Windows calls only; each has its reason.

//! Phase 9-3 (gui-test builds only): the Windows side of `os_events`. Posts real mouse and key
//! messages to this process's own window, so a check goes through GPUI's Windows layer, its hit
//! test and the listeners. No other window and no other process receives anything.

use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::WindowsAndMessaging as wm;

/// `MK_LBUTTON`: the left button is down.
const LEFT: usize = 1;

/// The visible top-level window of this (the main) thread.
fn target() -> Option<HWND> {
    unsafe extern "system" fn found(window: HWND, out: LPARAM) -> i32 {
        // SAFETY: `out` is the address of `window` below, alive for the whole enumeration.
        unsafe {
            if wm::IsWindowVisible(window) == 0 {
                return 1;
            }
            *(out as *mut HWND) = window;
        }
        0
    }
    let mut window: HWND = std::ptr::null_mut();
    // SAFETY: the callback only runs during this call.
    unsafe {
        wm::EnumThreadWindows(GetCurrentThreadId(), Some(found), &raw mut window as LPARAM);
    }
    (!window.is_null()).then_some(window)
}

fn post(window: HWND, message: u32, w: usize, l: isize) -> bool {
    // SAFETY: a plain call on a window of this thread; the arguments are numbers.
    unsafe { wm::PostMessageW(window, message, w, l) != 0 }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Mouse {
    Down,
    Up,
    Dragged,
}

/// Posts a left-button event at (`x`, `y_from_bottom`) in window points. Main thread only.
pub(super) fn post_mouse(kind: Mouse, x: f64, y_from_bottom: f64) -> bool {
    let Some(window) = target() else {
        return false;
    };
    let mut client = RECT::default();
    // SAFETY: plain calls; `client` is writable.
    let scale = unsafe {
        wm::GetClientRect(window, &mut client);
        f64::from(windows_sys::Win32::UI::HiDpi::GetDpiForWindow(window)) / 96.0
    };
    let x = (x * scale).round() as i32;
    let y = client.bottom - (y_from_bottom * scale).round() as i32;
    let at = ((y << 16) | (x & 0xFFFF)) as isize;
    match kind {
        Mouse::Down => post(window, wm::WM_LBUTTONDOWN, LEFT, at),
        Mouse::Up => post(window, wm::WM_LBUTTONUP, 0, at),
        Mouse::Dragged => post(window, wm::WM_MOUSEMOVE, LEFT, at),
    }
}

/// Posts an Escape press and release. Main thread only.
pub(super) fn post_escape() -> bool {
    // Scan code 1; bits 30 and 31 say "was down, goes up".
    target().is_some_and(|window| {
        post(window, wm::WM_KEYDOWN, 0x1B, 0x0001_0001)
            && post(window, wm::WM_KEYUP, 0x1B, 0xC001_0001u32 as i32 as isize)
    })
}
