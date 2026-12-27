// SPDX-License-Identifier: Apache-2.0
#![allow(unsafe_code)] // Windows calls only; each has its reason.

//! Phase 9-2: two things about keyboard input that Momiji has to ask Windows itself.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use gpui::Context;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::Input::Ime;
use windows_sys::Win32::UI::Input::KeyboardAndMouse as kb;

/// Whether `key` (a key of the key table) types a character on `layout`, or on the layout in
/// use: Windows treats Ctrl+Alt as AltGr, so on many layouts Ctrl+Alt+Q is `@`.
pub(super) fn types_text(key: &str, layout: Option<kb::HKL>) -> bool {
    let Some(rest) = key.strip_prefix("ctrl-alt-") else {
        return false;
    };
    let (shift, name) = match rest.strip_prefix("shift-") {
        Some(name) => (true, name),
        None => (false, rest),
    };
    let mut chars = name.chars();
    let (Some(char), None) = (chars.next(), chars.next()) else {
        return false; // An arrow, a function key and so on.
    };
    let Ok(unit) = u16::try_from(u32::from(char)) else {
        return false;
    };
    // SAFETY: plain calls; `state` has the documented 256 bytes and `typed` its given length.
    // Flag 4 leaves the keyboard's own state (a pending dead key) as it is.
    unsafe {
        let layout = layout.unwrap_or_else(|| kb::GetKeyboardLayout(0));
        let found = kb::VkKeyScanExW(unit, layout);
        if found == -1 {
            return false;
        }
        let vk = u32::from(found as u16 & 0xFF);
        let mut state = [0u8; 256];
        for down in [kb::VK_CONTROL, kb::VK_LCONTROL, kb::VK_MENU, kb::VK_RMENU] {
            state[usize::from(down)] = 0x80;
        }
        if shift {
            state[usize::from(kb::VK_SHIFT)] = 0x80;
        }
        let mut typed = [0u16; 8];
        let scan = kb::MapVirtualKeyExW(vk, kb::MAPVK_VK_TO_VSC, layout);
        let count = kb::ToUnicodeEx(vk, scan, state.as_ptr(), typed.as_mut_ptr(), 8, 4, layout);
        // Below zero: a dead key. Control characters are not text.
        count < 0 || (count > 0 && typed[0] >= 0x20 && typed[0] != 0x7F)
    }
}

/// Texts the input method has given so far, and whether the last one ended a composition.
static GIVEN: AtomicU32 = AtomicU32::new(0);
static COMMITTED: AtomicBool = AtomicBool::new(false);

/// The input method gave text to a field that shows a composition: the next state of it, or
/// (`commit`) its end. Such an end is not Momiji's, and the input method may already hold the
/// first letters of the next word.
pub(super) fn given_by_input_method(commit: bool) {
    COMMITTED.store(commit, Ordering::Relaxed);
    GIVEN.fetch_add(1, Ordering::Relaxed);
}

/// Called every frame with whether Momiji shows text being composed. When Momiji itself ended a
/// composition (a click, a tab, another field), the input method still holds that text and would
/// put it in again, so it is told to drop it.
pub(super) fn composition_frame<T: 'static>(
    composing: bool,
    window: &gpui::Window,
    cx: &mut Context<T>,
) {
    static WAS: AtomicBool = AtomicBool::new(false);
    if !ended_by_momiji(WAS.swap(composing, Ordering::Relaxed), composing) {
        return;
    }
    let Ok(RawWindowHandle::Win32(handle)) =
        HasWindowHandle::window_handle(window).map(|h| h.as_raw())
    else {
        return;
    };
    let hwnd = handle.hwnd.get();
    if held_text(hwnd as HWND) {
        // Outside this frame: the answer comes back as a message to the same window.
        let given = GIVEN.load(Ordering::Relaxed);
        cx.spawn(async move |_, _| {
            // Not a composition that began meanwhile.
            if GIVEN.load(Ordering::Relaxed) == given {
                drop_held_text(hwnd as HWND);
            }
        })
        .detach();
    }
}

fn ended_by_momiji(was: bool, composing: bool) -> bool {
    was && !composing && !COMMITTED.load(Ordering::Relaxed)
}

fn with_context<R>(hwnd: HWND, run: impl FnOnce(Ime::HIMC) -> R) -> Option<R> {
    // SAFETY: the window belongs to this thread; the context is released again.
    unsafe {
        let context = Ime::ImmGetContext(hwnd);
        if context.is_null() {
            return None;
        }
        let result = run(context);
        Ime::ImmReleaseContext(hwnd, context);
        Some(result)
    }
}

fn held_text(hwnd: HWND) -> bool {
    // SAFETY: a null buffer of length 0 only asks for the length.
    with_context(hwnd, |context| unsafe {
        Ime::ImmGetCompositionStringW(context, Ime::GCS_COMPSTR, std::ptr::null_mut(), 0) > 0
    })
    .unwrap_or(false)
}

fn drop_held_text(hwnd: HWND) {
    // SAFETY: a plain call with this window's context.
    with_context(hwnd, |context| unsafe {
        Ime::ImmNotifyIME(context, Ime::NI_COMPOSITIONSTR, Ime::CPS_CANCEL, 0)
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(id: &str) -> kb::HKL {
        let name: Vec<u16> = id.encode_utf16().chain([0]).collect();
        // SAFETY: a NUL-terminated layout name; the layout is not activated.
        let layout = unsafe { kb::LoadKeyboardLayoutW(name.as_ptr(), kb::KLF_NOTELLSHELL) };
        assert!(!layout.is_null(), "layout {id}");
        layout
    }

    #[test]
    fn a_commit_is_not_taken_for_an_end_by_momiji() {
        given_by_input_method(false);
        assert!(ended_by_momiji(true, false), "a click ended it");
        assert!(!ended_by_momiji(true, true) && !ended_by_momiji(false, false));
        // One message with the next word's first letter and the result: GPUI gives both.
        given_by_input_method(false);
        given_by_input_method(true);
        assert!(!ended_by_momiji(true, false));
    }

    /// P91-IA-04: the characters AltGr types on the layouts GPUI does not know stay characters;
    /// Japanese and US keyboards keep every default key.
    /// Windows loads other layouts only for a signed-in desktop, so not over SSH.
    #[test]
    #[ignore = "needs an interactive session: run with --ignored there"]
    fn altgr_characters_are_not_bound() {
        let danish = Some(layout("00000406"));
        for key in ["ctrl-alt-e", "ctrl-alt-2", "ctrl-alt-3"] {
            assert!(types_text(key, danish), "{key}");
        }
        assert!(!types_text("ctrl-alt-s", danish));
        assert!(!types_text("ctrl-e", danish) && !types_text("ctrl-alt-up", danish));
        let german = Some(layout("00000407"));
        assert!(types_text("ctrl-alt-q", german) && !types_text("ctrl-alt-s", german));
        let polish = Some(layout("00000415"));
        assert!(types_text("ctrl-alt-s", polish) && types_text("ctrl-alt-o", polish));
        for id in ["00000411", "00000409"] {
            let plain = Some(layout(id));
            for (_, key) in crate::keymap::Keymap::default().bindings() {
                assert!(!types_text(&key, plain), "{id} {key}");
            }
        }
    }
}
