// SPDX-License-Identifier: Apache-2.0

//! Phase 9: where Momiji keeps its own files.
//!
//! macOS: `~/.config/momiji-editor` and `~/.local/share/momiji-editor`, as always. Windows: the
//! roaming and the local application data folder of the user, which other users cannot read.

use std::path::PathBuf;

#[cfg(windows)]
fn below(variable: &str) -> Option<PathBuf> {
    std::env::var_os(variable)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .map(|p| p.join("Momiji Editor"))
}

/// Settings, recent files and the dictionary.
pub(super) fn config_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        below("APPDATA")
    }
    #[cfg(not(windows))]
    {
        home_dir().map(|home| home.join(".config").join("momiji-editor"))
    }
}

/// Recovery data, autosaves and the session: only for this computer.
pub(super) fn data_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        below("LOCALAPPDATA").map(|p| p.join("data"))
    }
    #[cfg(not(windows))]
    {
        home_dir().map(|home| home.join(".local").join("share").join("momiji-editor"))
    }
}

/// The folder a save dialog starts in for a new document.
pub(super) fn home_dir() -> Option<PathBuf> {
    let variable = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(variable).map(PathBuf::from)
}
