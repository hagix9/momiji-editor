// SPDX-License-Identifier: Apache-2.0

//! Phase 9: the few words and fonts that differ between systems, each in one place.

/// The main modifier key as written in a message: `⌘` or `Ctrl+`.
#[cfg(not(windows))]
macro_rules! main_key {
    () => {
        "⌘"
    };
}
#[cfg(windows)]
macro_rules! main_key {
    () => {
        "Ctrl+"
    };
}

/// This machine.
#[cfg(not(windows))]
#[allow(unused_macros)]
macro_rules! this_machine {
    (ja) => {
        "この Mac"
    };
    (en) => {
        "this Mac"
    };
    (En) => {
        "This Mac"
    };
}
#[cfg(windows)]
#[allow(unused_macros)]
macro_rules! this_machine {
    (ja) => {
        "この PC"
    };
    (en) => {
        "this PC"
    };
    (En) => {
        "This PC"
    };
}

/// The program that shows files.
#[cfg(not(windows))]
#[allow(unused_macros)]
macro_rules! file_manager {
    (ja) => {
        "Finder"
    };
    (en) => {
        "Finder"
    };
}
#[cfg(windows)]
#[allow(unused_macros)]
macro_rules! file_manager {
    (ja) => {
        "エクスプローラー"
    };
    (en) => {
        "File Explorer"
    };
}

#[allow(unused_imports)] // Without the native window nothing shows these.
pub(crate) use {file_manager, main_key, this_machine};

/// Fixed-width fonts every installation of the system has: the normal and the alternative one.
#[allow(dead_code)]
pub(crate) const CODE_FONTS: [&str; 2] = if cfg!(windows) {
    ["Consolas", "MS Gothic"]
} else {
    ["Menlo", "Monaco"]
};
