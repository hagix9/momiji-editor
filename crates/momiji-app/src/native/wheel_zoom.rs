// SPDX-License-Identifier: Apache-2.0
#![allow(unsafe_code)] // Windows calls only; each has its reason.

//! Ctrl and the wheel, and a pinch on a touchpad, change the size of the text on Windows.
//!
//! Windows turns a pinch into wheel messages that carry `MK_CONTROL`, whether or not the Ctrl
//! key is down. GPUI 0.2.2 asks the keyboard instead and would scroll, so these messages are
//! taken before GPUI sees them. They go through the same queue as the macOS pinch (`pinch`):
//! many small turns become one new size per tick. Every other message goes on unchanged.

use std::sync::atomic::{AtomicIsize, Ordering};

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging as wm;

const MK_SHIFT: usize = 0x0004;
const MK_CONTROL: usize = 0x0008;

/// The window procedure of GPUI; 0 before `install`.
static NEXT: AtomicIsize = AtomicIsize::new(0);

/// How far a wheel message zooms, in turns of one notch; `None` for a message that scrolls.
fn zoom_turns(message: u32, wparam: WPARAM) -> Option<f64> {
    if message != wm::WM_MOUSEWHEEL || wparam & (MK_CONTROL | MK_SHIFT) != MK_CONTROL {
        return None;
    }
    let turned = ((wparam >> 16) & 0xFFFF) as u16 as i16;
    Some(f64::from(turned) / f64::from(wm::WHEEL_DELTA))
}

unsafe extern "system" fn procedure(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(turns) = zoom_turns(message, wparam) {
        super::pinch::add_wheel_turns(turns);
        return 0;
    }
    let next = NEXT.load(Ordering::Relaxed);
    // SAFETY: `next` is the procedure `install` found on this window (0 is `None`, which
    // Windows answers with an error), called with the arguments Windows gave.
    unsafe {
        wm::CallWindowProcW(
            std::mem::transmute::<isize, wm::WNDPROC>(next),
            hwnd,
            message,
            wparam,
            lparam,
        )
    }
}

/// Puts `procedure` before GPUI's own for this window. Called once, on the window's thread.
pub(super) fn install(window: &gpui::Window) {
    let Ok(RawWindowHandle::Win32(handle)) =
        HasWindowHandle::window_handle(window).map(|h| h.as_raw())
    else {
        return;
    };
    let hwnd = handle.hwnd.get() as HWND;
    // SAFETY: the window belongs to this thread, so no message is handled between the calls;
    // `NEXT` is set before `procedure` can run.
    unsafe {
        let current = wm::GetWindowLongPtrW(hwnd, wm::GWLP_WNDPROC);
        let first = NEXT.compare_exchange(0, current, Ordering::Relaxed, Ordering::Relaxed);
        if current == 0 || first.is_err() {
            return;
        }
        wm::SetWindowLongPtrW(hwnd, wm::GWLP_WNDPROC, procedure as *const () as isize);
    }
}

/// gui-test only: sends one wheel message to the window, as Windows does.
#[cfg(feature = "gui-test")]
pub(super) fn send_wheel(window: &gpui::Window, delta: i16, control: bool, at: (i16, i16)) {
    if let Ok(RawWindowHandle::Win32(handle)) =
        HasWindowHandle::window_handle(window).map(|h| h.as_raw())
    {
        let keys = if control { MK_CONTROL } else { 0 };
        let wparam = (usize::from(delta as u16) << 16) | keys;
        let lparam = (isize::from(at.1) << 16) | (isize::from(at.0) & 0xFFFF);
        // SAFETY: a plain posted message with values only.
        unsafe {
            wm::PostMessageW(handle.hwnd.get() as HWND, wm::WM_MOUSEWHEEL, wparam, lparam);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wheel(delta: i16, keys: usize) -> WPARAM {
        (usize::from(delta as u16) << 16) | keys
    }

    #[test]
    fn only_a_wheel_turn_with_ctrl_zooms() {
        assert_eq!(
            zoom_turns(wm::WM_MOUSEWHEEL, wheel(120, MK_CONTROL)),
            Some(1.0)
        );
        assert_eq!(
            zoom_turns(wm::WM_MOUSEWHEEL, wheel(-30, MK_CONTROL)),
            Some(-0.25)
        );
        assert_eq!(zoom_turns(wm::WM_MOUSEWHEEL, wheel(120, 0)), None);
        assert_eq!(zoom_turns(wm::WM_MOUSEWHEEL, wheel(120, MK_SHIFT)), None);
        assert_eq!(
            zoom_turns(wm::WM_MOUSEWHEEL, wheel(120, MK_CONTROL | MK_SHIFT)),
            None
        );
        assert_eq!(zoom_turns(wm::WM_MOUSEHWHEEL, wheel(120, MK_CONTROL)), None);
    }

    #[test]
    fn a_slow_pinch_adds_up() {
        use super::super::pinch;
        let _ = pinch::take_pending_magnification();
        let mut steps = 0.0;
        for _ in 0..120 {
            pinch::add_wheel_turns(1.0 / 120.0);
            steps += pinch::take_pending_magnification() * 14.0;
        }
        assert!((0.9..=1.05).contains(&steps), "{steps}");
    }
}
