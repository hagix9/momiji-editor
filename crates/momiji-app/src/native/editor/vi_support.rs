// SPDX-License-Identifier: Apache-2.0
//! Phase 8-8-7: what the shared text editor offers the Vi mode.
//!
//! The Vi state and key handling live in the shell (`native/vi_mode.rs`); the editor only
//! learns, per rendered frame, which view is in a Vi NORMAL/VISUAL mode
//! ([`Editor::set_vi_command_view`]). In that view it
//! - refuses text and compositions that reach it without a keystroke (dictation, the
//!   character viewer, a stray input-method event): NORMAL never inserts text;
//! - draws the caret as a box over the character it is on.
//!
//! Selections are set through the editor's own `select` (an outline focus range still clamps
//! them) and VISUAL BLOCK shows through the editor's own rectangle.

use gpui::Context;
use momiji_core::{BytePos, Rectangle, Selection};

use super::Editor;
use crate::{AppError, ViewId};

impl Editor {
    /// The view whose caret is a Vi command caret (`None`: no Vi command mode anywhere), and
    /// in VISUAL / VISUAL LINE the caret the shell left with the Vi cursor to draw the box on
    /// (the editor's caret is the selection's exclusive end there, one cluster past it).
    pub(crate) fn set_vi_command_view(
        &mut self,
        view: Option<ViewId>,
        visual: Option<(BytePos, BytePos)>,
    ) {
        self.vi_command_view = view;
        self.vi_box = visual;
    }

    /// Whether text from the input method must be refused now (Vi NORMAL / VISUAL).
    pub(super) fn vi_refuses_text(&self) -> bool {
        self.vi_command_view == Some(self.view)
    }

    /// The cluster drawn as the Vi box for the single caret: the cluster under the caret, or
    /// in VISUAL the one under the Vi cursor while the caret is still where Vi left it (a
    /// caret moved since, by the mouse for example, is drawn where it is). At a line end the
    /// range is empty (one cell).
    pub(super) fn vi_block(
        &self,
        snapshot: &momiji_core::Snapshot,
        carets: &[BytePos],
    ) -> Option<std::ops::Range<BytePos>> {
        if !self.vi_refuses_text() || carets.len() != 1 {
            return None;
        }
        let caret = carets[0];
        let at = match self.vi_box {
            Some((left, cursor)) if left == caret && cursor.0 <= snapshot.byte_len() => cursor,
            _ => caret,
        };
        let line = snapshot.byte_to_line(at).ok()?;
        let body = snapshot.line_range(line, false).ok()?;
        if at >= body.end {
            return Some(at..at);
        }
        Some(at..snapshot.next_grapheme(at).ok()??.min(body.end))
    }

    /// gui-test: the cluster the Vi box is drawn over now (as the paint code computes it).
    #[cfg(feature = "gui-test")]
    pub(crate) fn vi_block_probe(&self) -> Option<std::ops::Range<BytePos>> {
        let snapshot = self.app.visible_snapshot(self.view).ok()?;
        let (_, carets, _) = self.selection_geometry(&snapshot);
        self.vi_block(&snapshot, &carets)
    }

    /// Text rows shown (for `Ctrl+f` and the like).
    pub(crate) fn vi_page_rows(&self) -> usize {
        self.frame
            .as_ref()
            .map_or(20, |frame| frame.rows.len().saturating_sub(2).max(1))
    }

    /// The document's line ending as text.
    pub(crate) fn vi_line_ending(&self) -> &'static str {
        self.active_line_ending().as_str()
    }

    /// Phase 8-8-7-R2 (R1-IA-01): the selections a committed Vi edit left (set by its own
    /// transaction) are shown as they are: no rectangle, scrolled to the caret. Returns them.
    pub(crate) fn vi_adopt(&mut self, cx: &mut Context<Self>) -> Vec<Selection> {
        self.rectangle = None;
        self.reveal = true;
        cx.notify();
        self.app
            .view_state(self.view)
            .map(|state| state.selections)
            .unwrap_or_default()
    }

    /// gui-test (Phase 8-8-7-R2): the VISUAL BLOCK rectangle shown.
    #[cfg(feature = "gui-test")]
    pub(crate) fn probe_rectangle(&self) -> Option<momiji_core::Rectangle> {
        self.rectangle.clone()
    }

    /// Sets the selections (and the VISUAL BLOCK rectangle) a Vi command left, and scrolls
    /// to the caret.
    pub(crate) fn vi_select(
        &mut self,
        selections: Vec<Selection>,
        rectangle: Option<Rectangle>,
        cx: &mut Context<Self>,
    ) -> Result<(), AppError> {
        self.select(selections)?;
        self.rectangle = rectangle;
        self.reveal = true;
        cx.notify();
        Ok(())
    }
}
