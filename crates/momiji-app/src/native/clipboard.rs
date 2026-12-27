// SPDX-License-Identifier: Apache-2.0
//! Phase 8-8-6 (privacy): the one place the app reads or writes the
//! clipboard.
//!
//! In a `gui-test` build the clipboard is an in-process store, so GUI harnesses never read,
//! keep or change the user's real system clipboard. Product builds (no `gui-test`) use the
//! system clipboard as before.

use gpui::{App, ClipboardItem};

#[cfg(feature = "gui-test")]
static TEST_CLIPBOARD: std::sync::Mutex<Option<ClipboardItem>> = std::sync::Mutex::new(None);

/// The clipboard contents (the isolated test store in `gui-test` builds).
pub(crate) fn read(cx: &App) -> Option<ClipboardItem> {
    #[cfg(feature = "gui-test")]
    {
        let _ = cx;
        TEST_CLIPBOARD
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
    #[cfg(not(feature = "gui-test"))]
    {
        cx.read_from_clipboard()
    }
}

/// Replaces the clipboard contents (the isolated test store in `gui-test` builds).
pub(crate) fn write(cx: &App, item: ClipboardItem) {
    #[cfg(feature = "gui-test")]
    {
        let _ = cx;
        *TEST_CLIPBOARD
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(item);
    }
    #[cfg(not(feature = "gui-test"))]
    {
        cx.write_to_clipboard(item);
    }
}
