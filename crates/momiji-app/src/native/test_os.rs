// SPDX-License-Identifier: Apache-2.0

//! Phase 9-3 (`#[cfg(feature = "gui-test")]` ONLY): what the scenes need from the system, in one
//! place, so that the same scenes run on macOS and Windows.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::process::{Command, Stdio};

use gpui::Keystroke;

/// The keystroke that does on this system what `mac` does on macOS: the default key of the same
/// command, else the same key with Ctrl for ⌘. The scenes are written with the macOS keys.
pub(super) fn key(mac: &str) -> Keystroke {
    Keystroke::parse(&key_text(mac)).expect("valid keystroke")
}

pub(super) fn key_text(mac: &str) -> String {
    if !cfg!(windows) {
        return mac.to_owned();
    }
    if let Some(here) = crate::keymap::same_command_here(mac) {
        return here.to_owned();
    }
    match mac {
        "cmd-up" => "ctrl-home".to_owned(),
        "cmd-down" => "ctrl-end".to_owned(),
        "cmd-left" => "home".to_owned(),
        "cmd-right" => "end".to_owned(),
        _ => mac.replace("cmd-", "ctrl-"),
    }
}

/// The resident memory now: RSS on macOS, the working set on Windows (not the same measure).
#[cfg(unix)]
pub(super) fn rss_kib() -> Option<u64> {
    let out = Command::new("/bin/ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

#[cfg(windows)]
#[allow(unsafe_code)] // One Windows call.
pub(super) fn rss_kib() -> Option<u64> {
    use windows_sys::Win32::System::{ProcessStatus as ps, Threading::GetCurrentProcess};
    let mut counters = ps::PROCESS_MEMORY_COUNTERS::default();
    // SAFETY: the pseudo handle needs no closing; `counters` is writable for its size.
    let ok = unsafe {
        ps::GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut counters,
            std::mem::size_of_val(&counters) as u32,
        )
    };
    (ok != 0).then_some(counters.WorkingSetSize as u64 / 1024)
}

pub(super) fn rss_mib() -> f64 {
    rss_kib().map_or(-1.0, |k| k as f64 / 1024.0)
}

/// Another program: a shell that runs `script` in `dir`. On Windows it is the `sh` of Git for
/// Windows (`MOMIJI_TEST_SH` names another one).
pub(super) fn shell(script: &str, dir: &Path) -> Command {
    let mut command = if cfg!(windows) {
        let sh = std::env::var_os("MOMIJI_TEST_SH")
            .unwrap_or_else(|| r"C:\Program Files\Git\bin\sh.exe".into());
        Command::new(sh)
    } else {
        Command::new("/bin/sh")
    };
    command
        .args(["-c", script])
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    command
}

pub(super) fn write_at(file: &File, bytes: &[u8], offset: u64) -> io::Result<usize> {
    #[cfg(unix)]
    return std::os::unix::fs::FileExt::write_at(file, bytes, offset);
    #[cfg(windows)]
    return std::os::windows::fs::FileExt::seek_write(file, bytes, offset);
}

/// A new file only this user can read (on Windows: with the rights of its folder).
pub(super) fn new_private_file() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

/// Takes the right to read (a file without `r`) or to write (a folder without `w`) from this
/// user, or gives it back. On Windows this is one entry for everybody in the access list.
#[cfg(unix)]
pub(super) fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
}

#[cfg(windows)]
pub(super) fn set_mode(path: &Path, mode: u32) {
    let icacls = |args: &[&str]| {
        use std::os::windows::process::CommandExt;
        let _ = Command::new("icacls")
            .arg(path)
            .args(args)
            .creation_flags(0x0800_0000)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    };
    icacls(&["/remove:d", "*S-1-1-0"]);
    if mode & 0o400 == 0 {
        icacls(&["/deny", "*S-1-1-0:(RD)"]);
    } else if mode & 0o200 == 0 {
        icacls(&["/deny", "*S-1-1-0:(WD,AD,DC)"]);
    }
}

/// Changes only the permissions of a file: its mode, on Windows the read-only attribute.
pub(super) fn change_permissions(path: &Path) {
    #[cfg(unix)]
    set_mode(path, 0o600);
    #[cfg(windows)]
    if let Ok(meta) = std::fs::metadata(path) {
        let mut p = meta.permissions();
        p.set_readonly(true);
        let _ = std::fs::set_permissions(path, p);
    }
}

/// A folder that leads to another one and needs no special right (Windows only).
pub(super) fn junction(to: &Path, link: &Path) {
    if cfg!(windows) {
        let _ = Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .args([link, to])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Windows makes a symbolic link only for users with a special right, so this can fail there.
pub(super) fn symlink(to: &Path, link: &Path) -> io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::symlink(to, link);
    #[cfg(windows)]
    return if to.is_dir() {
        std::os::windows::fs::symlink_dir(to, link)
    } else {
        std::os::windows::fs::symlink_file(to, link)
    };
}

/// The number that names a file on its volume.
pub(super) fn file_number(path: &Path) -> Option<u64> {
    #[cfg(windows)]
    use momiji_storage::os_meta::metadata;
    #[cfg(unix)]
    use std::{fs::metadata, os::unix::fs::MetadataExt};
    metadata(path).ok().map(|m| m.ino())
}

/// The items with a standard selector, and their keys, in the menu bar AppKit really shows. The system's own
/// panels (Open, Save, Go to Folder) reach their text fields only through `cut:`, `copy:`,
/// `paste:` and `selectAll:`. The clipboard is not touched.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)] // Read-only AppKit getters.
pub(super) fn menu_edit_commands(_: &gpui::App) -> Vec<(String, String)> {
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, Sel};
    use objc2::{class, msg_send};
    use objc2_foundation::NSString;
    fn walk(menu: &AnyObject, found: &mut Vec<(String, String)>) {
        // SAFETY: documented NSMenu and NSMenuItem getters, on the main thread, with index in range.
        unsafe {
            let count: isize = msg_send![menu, numberOfItems];
            for index in 0..count {
                let item: Retained<AnyObject> = msg_send![menu, itemAtIndex: index];
                let action: Option<Sel> = msg_send![&*item, action];
                let key: Retained<NSString> = msg_send![&*item, keyEquivalent];
                if let Some(action) = action {
                    let name = action.name().to_string_lossy().into_owned();
                    let modifiers: usize = msg_send![&*item, keyEquivalentModifierMask];
                    // Command alone; the lower 16 bits depend on the device.
                    let command = modifiers & 0xffff_0000 == 1 << 20;
                    found.push((
                        name,
                        format!("{}{key}", if command { "cmd-" } else { "?-" }),
                    ));
                }
                let submenu: Option<Retained<AnyObject>> = msg_send![&*item, submenu];
                if let Some(submenu) = submenu {
                    walk(&submenu, found);
                }
            }
        }
    }
    let mut found = Vec::new();
    // SAFETY: as above; the shared application exists while the harness runs.
    let menu: Option<Retained<AnyObject>> = unsafe {
        let app: Retained<AnyObject> = msg_send![class!(NSApplication), sharedApplication];
        msg_send![&*app, mainMenu]
    };
    if let Some(menu) = menu {
        walk(&menu, &mut found);
    }
    // AppKit may add items of its own to the Edit menu.
    found.retain(|(name, _)| ["cut:", "copy:", "paste:", "selectAll:"].contains(&name.as_str()));
    found.sort();
    found
}

/// Windows draws its own menu bar: only that the same four items carry the standard command (the
/// keys here are fixed text, not read).
#[cfg(not(target_os = "macos"))]
pub(super) fn menu_edit_commands(cx: &gpui::App) -> Vec<(String, String)> {
    use gpui::{OsAction, OwnedMenuItem};
    fn walk(items: &[OwnedMenuItem], found: &mut Vec<(String, String)>) {
        for item in items {
            match item {
                OwnedMenuItem::Submenu(menu) => walk(&menu.items, found),
                OwnedMenuItem::Action {
                    os_action: Some(command),
                    ..
                } => {
                    let (name, key) = match command {
                        OsAction::Cut => ("cut:", "cmd-x"),
                        OsAction::Copy => ("copy:", "cmd-c"),
                        OsAction::Paste => ("paste:", "cmd-v"),
                        OsAction::SelectAll => ("selectAll:", "cmd-a"),
                        OsAction::Undo | OsAction::Redo => ("other", ""),
                    };
                    found.push((name.into(), key.into()));
                }
                _ => {}
            }
        }
    }
    let mut found = Vec::new();
    for menu in cx.get_menus().unwrap_or_default() {
        walk(&menu.items, &mut found);
    }
    found.sort();
    found
}

/// Phase 9-5-R1: the open file panel of the system, and where AppKit sends a menu command.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)] // AppKit calls on the main thread; each value is checked before its use.
pub(super) mod panel {
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, Bool, Sel};
    use objc2::{class, msg_send};
    use objc2_foundation::NSString;

    fn app() -> Retained<AnyObject> {
        // SAFETY: the shared application exists while the scene runs.
        unsafe { msg_send![class!(NSApplication), sharedApplication] }
    }

    fn class_of(object: Option<&AnyObject>) -> String {
        object.map_or("nil".into(), |o| {
            o.class().name().to_string_lossy().into_owned()
        })
    }

    fn open_panel() -> Option<Retained<AnyObject>> {
        // SAFETY: getters; the index is below the count.
        unsafe {
            let windows: Retained<AnyObject> = msg_send![&*app(), windows];
            let count: usize = msg_send![&*windows, count];
            (0..count).find_map(|i| {
                let window: Retained<AnyObject> = msg_send![&*windows, objectAtIndex: i];
                let file_panel: Bool = msg_send![&*window, isKindOfClass: class!(NSSavePanel)];
                let visible: Bool = msg_send![&*window, isVisible];
                (file_panel.as_bool() && visible.as_bool()).then_some(window)
            })
        }
    }

    pub(in crate::native) fn is_open() -> bool {
        open_panel().is_some()
    }

    /// The panel is the main and the key window: this program is in front and the panel has the keys.
    pub(in crate::native) fn has_the_keys() -> bool {
        // SAFETY: getters that may give nil.
        unsafe {
            let key: Option<Retained<AnyObject>> = msg_send![&*app(), keyWindow];
            let main: Option<Retained<AnyObject>> = msg_send![&*app(), mainWindow];
            [key, main]
                .iter()
                .all(|w| class_of(w.as_deref()).ends_with("Panel"))
        }
    }

    /// Class names only: nothing that the panel shows is read.
    pub(in crate::native) fn front() -> String {
        // SAFETY: getters that may give nil.
        unsafe {
            let active: Bool = msg_send![&*app(), isActive];
            let key: Option<Retained<AnyObject>> = msg_send![&*app(), keyWindow];
            let main: Option<Retained<AnyObject>> = msg_send![&*app(), mainWindow];
            let first: Option<Retained<AnyObject>> =
                key.as_ref().and_then(|w| msg_send![&**w, firstResponder]);
            format!(
                "active={} key={} main={} first_responder={}",
                active.as_bool(),
                class_of(key.as_deref()),
                class_of(main.as_deref()),
                class_of(first.as_deref())
            )
        }
    }

    fn find(menu: &AnyObject, key: &str, shift: bool) -> Option<Retained<AnyObject>> {
        // SAFETY: getters; the index is below the count. `update` validates the items as AppKit
        // does before it runs a key of the menu.
        unsafe {
            let _: () = msg_send![menu, update];
            let count: isize = msg_send![menu, numberOfItems];
            for index in 0..count {
                let item: Retained<AnyObject> = msg_send![menu, itemAtIndex: index];
                let submenu: Option<Retained<AnyObject>> = msg_send![&*item, submenu];
                if let Some(found) = submenu.and_then(|m| find(&m, key, shift)) {
                    return Some(found);
                }
                let its_key: Retained<NSString> = msg_send![&*item, keyEquivalent];
                let modifiers: usize = msg_send![&*item, keyEquivalentModifierMask];
                let want = (1 << 20) | if shift { 1 << 17 } else { 0 };
                if its_key.to_string() == key && modifiers & 0xffff_0000 == want {
                    return Some(item);
                }
            }
            None
        }
    }

    /// Looks up the menu item with this key and its target. With `run` its action is always given to
    /// GPUI's application delegate, the only way of a menu command into a document: also when the
    /// item is disabled or a field of the panel would take it. Never to a panel's field.
    pub(in crate::native) fn send(key: &str, shift: bool, run: bool) -> (String, bool) {
        // SAFETY: getters that may give nil; the action is sent with its own menu item.
        unsafe {
            let app = app();
            let menu: Option<Retained<AnyObject>> = msg_send![&*app, mainMenu];
            let Some(item) = menu.and_then(|m| find(&m, key, shift)) else {
                return ("no_item".into(), false);
            };
            let enabled: Bool = msg_send![&*item, isEnabled];
            let action: Option<Sel> = msg_send![&*item, action];
            let nil: Option<&AnyObject> = None;
            let target: Option<Retained<AnyObject>> =
                msg_send![&*app, targetForAction: action, to: nil, from: &*item];
            let name = class_of(target.as_deref());
            let what = format!("target={name} enabled={}", enabled.as_bool());
            let ours: Option<Retained<AnyObject>> = msg_send![&*app, delegate];
            let ours = ours.filter(|d| class_of(Some(&**d)) == "GPUIApplicationDelegate");
            let (true, Some(ours)) = (run, ours) else {
                return (what, false);
            };
            let sent: Bool = msg_send![&*app, sendAction: action, to: &*ours, from: &*item];
            (what, sent.as_bool())
        }
    }

    /// A key press of the keyboard's own kind, through the whole path of the application. Only for
    /// Select All, Undo and Redo: the other commands could change the user's clipboard.
    pub(in crate::native) fn press(key: &str, shift: bool) -> bool {
        use objc2_foundation::NSPoint;
        let code: u16 = match key {
            "a" => 0,
            "z" => 6,
            _ => return false,
        };
        let text = NSString::from_str(key);
        let modifiers: usize = (1 << 20) | if shift { 1 << 17 } else { 0 };
        // SAFETY: a key-down event (type 10) for the key window, sent on the main thread.
        unsafe {
            let app = app();
            let Some(window): Option<Retained<AnyObject>> = msg_send![&*app, keyWindow] else {
                return false;
            };
            let number: isize = msg_send![&*window, windowNumber];
            let nil: Option<&AnyObject> = None;
            let event: Option<Retained<AnyObject>> = msg_send![
                class!(NSEvent), keyEventWithType: 10usize, location: NSPoint::new(0., 0.),
                modifierFlags: modifiers, timestamp: 0f64, windowNumber: number, context: nil,
                characters: &*text, charactersIgnoringModifiers: &*text, isARepeat: false,
                keyCode: code
            ];
            let Some(event) = event else { return false };
            let _: () = msg_send![&*app, sendEvent: &*event];
        }
        true
    }

    pub(in crate::native) fn cancel() -> bool {
        let Some(panel) = open_panel() else {
            return false;
        };
        // SAFETY: what the panel's own Cancel button does.
        unsafe {
            let nil: Option<&AnyObject> = None;
            let _: () = msg_send![&*panel, cancel: nil];
        }
        true
    }
}

/// Ends this process as a kill from outside does: no destructor, no exit handler and, unlike an
/// abort, no crash report of the system.
#[allow(unsafe_code)] // One system call.
pub(super) fn kill_this_process() -> ! {
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn raise(signal: std::ffi::c_int) -> std::ffi::c_int;
        }
        // SAFETY: `raise` takes no pointer; 9 is SIGKILL.
        unsafe { raise(9) };
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
        // SAFETY: the pseudo handle of this process is always valid.
        unsafe { TerminateProcess(GetCurrentProcess(), 9) };
    }
    loop {
        std::thread::park();
    }
}
