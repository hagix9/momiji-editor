// SPDX-License-Identifier: Apache-2.0
#![allow(unsafe_code)]

//! Phase 8-9-2-R1 (gui-test builds only): puts real `NSEvent`s on this process's own event
//! queue (`-[NSApplication postEvent:atStart:]`), so a check goes through AppKit, GPUI's macOS
//! layer, its hit test and the listeners, as a user's event does.
//!
//! Only this application's own window can receive them (no global hook, no other process, no
//! accessibility permission). No additional crate: the same Objective-C runtime ABI as `pinch`.

use std::ffi::{CStr, c_char, c_void};

type Id = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct NsPoint {
    x: f64,
    y: f64,
}

#[link(name = "objc")]
#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Id;
    fn sel_registerName(name: *const c_char) -> Id;
    fn objc_msgSend();
}

fn class(name: &CStr) -> Id {
    // SAFETY: a NUL-terminated name; an unknown class gives null.
    unsafe { objc_getClass(name.as_ptr()) }
}

fn sel(name: &CStr) -> Id {
    // SAFETY: a NUL-terminated selector name.
    unsafe { sel_registerName(name.as_ptr()) }
}

/// Sends a message without arguments that returns an object (null to null is allowed).
fn get(obj: Id, name: &CStr) -> Id {
    // SAFETY: only used for the parameterless object getters below, on the main thread.
    unsafe {
        let f: unsafe extern "C" fn(Id, Id) -> Id = std::mem::transmute(objc_msgSend as *const ());
        f(obj, sel(name))
    }
}

/// The application and the number of its key window; None when this application has no key
/// window (key events would not reach it).
fn target() -> Option<(Id, isize)> {
    let app = get(class(c"NSApplication"), c"sharedApplication");
    let window = get(app, c"keyWindow");
    if window.is_null() {
        return None;
    }
    // SAFETY: `-[NSWindow windowNumber]` returns NSInteger.
    let number = unsafe {
        let f: unsafe extern "C" fn(Id, Id) -> isize =
            std::mem::transmute(objc_msgSend as *const ());
        f(window, sel(c"windowNumber"))
    };
    Some((app, number))
}

fn post(app: Id, event: Id) -> bool {
    if event.is_null() {
        return false;
    }
    // SAFETY: `-[NSApplication postEvent:atStart:]` on the main thread; AppKit retains `event`.
    unsafe {
        let f: unsafe extern "C" fn(Id, Id, Id, i8) =
            std::mem::transmute(objc_msgSend as *const ());
        f(app, sel(c"postEvent:atStart:"), event, 0);
    }
    true
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Mouse {
    Down = 1,
    Up = 2,
    Dragged = 6,
}

/// Posts a left-button event at (`x`, `y_from_bottom`) in window points. Main thread only.
pub(super) fn post_mouse(kind: Mouse, x: f64, y_from_bottom: f64) -> bool {
    let Some((app, window)) = target() else {
        return false;
    };
    // SAFETY: the argument types are those of the AppKit declaration of this class method.
    let event = unsafe {
        let f: unsafe extern "C" fn(
            Id,
            Id,
            usize,
            NsPoint,
            usize,
            f64,
            isize,
            Id,
            isize,
            isize,
            f32,
        ) -> Id = std::mem::transmute(objc_msgSend as *const ());
        f(
            class(c"NSEvent"),
            sel(c"mouseEventWithType:location:modifierFlags:timestamp:windowNumber:context:eventNumber:clickCount:pressure:"),
            kind as usize,
            NsPoint {
                x,
                y: y_from_bottom,
            },
            0,
            0.0,
            window,
            std::ptr::null_mut(),
            0,
            1,
            if kind == Mouse::Up { 0.0 } else { 1.0 },
        )
    };
    post(app, event)
}

/// Posts an Escape press and release. Main thread only.
pub(super) fn post_escape() -> bool {
    let Some((app, window)) = target() else {
        return false;
    };
    // SAFETY: the argument types are those of the AppKit declarations of these class methods;
    // the string is NUL-terminated UTF-8.
    unsafe {
        let string: unsafe extern "C" fn(Id, Id, *const c_char) -> Id =
            std::mem::transmute(objc_msgSend as *const ());
        let chars = string(
            class(c"NSString"),
            sel(c"stringWithUTF8String:"),
            c"\x1b".as_ptr(),
        );
        let key: unsafe extern "C" fn(
            Id,
            Id,
            usize,
            NsPoint,
            usize,
            f64,
            isize,
            Id,
            Id,
            Id,
            i8,
            u16,
        ) -> Id = std::mem::transmute(objc_msgSend as *const ());
        // NSEventTypeKeyDown = 10, NSEventTypeKeyUp = 11; kVK_Escape = 53.
        [10usize, 11].into_iter().all(|kind| {
            let event = key(
                class(c"NSEvent"),
                sel(c"keyEventWithType:location:modifierFlags:timestamp:windowNumber:context:characters:charactersIgnoringModifiers:isARepeat:keyCode:"),
                kind,
                NsPoint { x: 0.0, y: 0.0 },
                0,
                0.0,
                window,
                std::ptr::null_mut(),
                chars,
                chars,
                0,
                53,
            );
            post(app, event)
        })
    }
}
