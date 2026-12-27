// SPDX-License-Identifier: Apache-2.0

use std::{collections::BTreeMap, ops::Range};

use gpui::{
    App as GpuiApp, Bounds, ClipboardItem, Context, CursorStyle, DispatchPhase, Element, ElementId,
    ElementInputHandler, Entity, EntityInputHandler, FocusHandle, Focusable, GlobalElementId,
    Hitbox, HitboxBehavior, Hsla, InspectorElementId, InteractiveElement as _, IntoElement,
    KeyDownEvent, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ParentElement as _, Pixels, Point, Render, ScrollWheelEvent, SharedString, Style, Styled as _,
    Subscription, UTF16Selection, Window, div, fill, point, px, relative, size,
};
use momiji_core::{BytePos, Column, LineIndex, Rectangle, Selection, Snapshot, Utf16Pos};
use momiji_storage::LineEnding;

use crate::{App, AppError, CommandArgs, CommandId, ViewId};

mod layout;
use layout::{Decorations, Frame, scalar_distance, scalar_window_start};
pub(crate) mod multicursor;
pub(super) mod scrollbar;
mod vi_support;
use scrollbar::{Hit, Metrics};

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct EditorStyle {
    pub(crate) background: Hsla,
    pub(crate) foreground: Hsla,
    pub(crate) gutter_background: Hsla,
    pub(crate) gutter_foreground: Hsla,
    pub(crate) ruler_background: Hsla,
    pub(crate) ruler_foreground: Hsla,
    pub(crate) ruler_border: Hsla,
    pub(crate) ruler_caret: Hsla,
    pub(crate) selection: Hsla,
    pub(crate) caret: Hsla,
    pub(crate) current_line_bg: Hsla,
    pub(crate) current_line_underline: Hsla,
    pub(crate) search_match_bg: Hsla,
    pub(crate) bracket_match_bg: Hsla,
    pub(crate) bookmark_color: Hsla,
    pub(crate) whitespace_color: Hsla,
    pub(crate) eol_color: Hsla,
    pub(crate) syntax_keyword: Hsla,
    pub(crate) syntax_comment: Hsla,
    pub(crate) syntax_string: Hsla,
    pub(crate) syntax_number: Hsla,
    pub(crate) syntax_type: Hsla,
    pub(crate) font_family: SharedString,
    pub(crate) font_size: Pixels,
    pub(crate) tab_width: usize,
    pub(crate) wrap: bool,
    pub(crate) show_ruler: bool,
    pub(crate) show_line_numbers: bool,
    pub(crate) show_spaces: bool,
    pub(crate) show_fullwidth_spaces: bool,
    pub(crate) show_tabs: bool,
    pub(crate) show_newlines: bool,
    pub(crate) show_eof: bool,
    pub(crate) highlight_current_line: bool,
    pub(crate) match_brackets: bool,
    pub(crate) syntax_highlight: bool,
    /// Phase 8-8-4 B-1: Enter copies the indentation (spaces and tabs) of the line.
    pub(crate) auto_indent: bool,
    /// Phase 8-8-4 B-2: Tab and Indent use `tab_width` spaces instead of a tab.
    pub(crate) indent_with_spaces: bool,
    /// Phase 8-9-1 D8: the active tab shows Markdown with an editor (edit only or split): Enter
    /// continues and ends lists.
    pub(crate) markdown_lists: bool,
}

impl Default for EditorStyle {
    fn default() -> Self {
        let t = super::theme::active();
        Self {
            background: t.paper,
            foreground: t.text,
            gutter_background: t.gutter,
            gutter_foreground: t.secondary,
            ruler_background: t.ruler_bg,
            ruler_foreground: t.ruler_fg,
            ruler_border: t.ruler_border,
            ruler_caret: t.ruler_caret,
            selection: t.selection,
            caret: t.caret,
            current_line_bg: t.current_line_bg,
            current_line_underline: t.current_line_underline,
            search_match_bg: t.search_match,
            bracket_match_bg: t.bracket_match,
            bookmark_color: t.bookmark,
            whitespace_color: t.whitespace,
            eol_color: t.eol,
            syntax_keyword: t.syntax_keyword,
            syntax_comment: t.syntax_comment,
            syntax_string: t.syntax_string,
            syntax_number: t.syntax_number,
            syntax_type: t.syntax_type,
            font_family: layout::numberless_font(),
            font_size: px(15.),
            tab_width: 4,
            wrap: false,
            show_ruler: true,
            show_line_numbers: true,
            show_spaces: false,
            show_fullwidth_spaces: false,
            show_tabs: false,
            show_newlines: false,
            show_eof: false,
            highlight_current_line: true,
            match_brackets: true,
            syntax_highlight: true,
            auto_indent: true,
            indent_with_spaces: false,
            markdown_lists: false,
        }
    }
}

impl EditorStyle {
    fn row_height(&self) -> Pixels {
        self.font_size * 1.65
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum EditorAction {
    Cut,
    Copy,
    Paste,
    Undo,
    Redo,
    SelectAll,
    SelectLine,
    DeleteForward,
    Backspace,
    Newline,
    Tab,
    /// Phase 8-8-4 B-10: selects the word at every caret.
    SelectWord,
    /// Phase 8-8-4 B-10: collapses to a single caret at the first selection's head.
    Deselect,
    /// Phase 8-8-4 B-3: copies / cuts the whole lines touched by the selections.
    CopyLines,
    CutLines,
}

#[derive(Clone, Copy, Default)]
struct Viewport {
    top: BytePos,
    horizontal: usize,
}

/// gui-test only (Phase 8-8-2): what `Editor::scrollbar_probe` reports.
#[cfg(feature = "gui-test")]
pub(crate) struct ScrollbarProbe {
    pub vertical: (Bounds<Pixels>, Option<Bounds<Pixels>>, Metrics),
    pub horizontal: Option<(Bounds<Pixels>, Option<Bounds<Pixels>>, Metrics)>,
    pub corner: Option<Bounds<Pixels>>,
    pub dragging: bool,
}

/// Phase 8-8-2: one scrollbar track as laid out for the current frame.
#[derive(Clone, Copy, Debug)]
struct Bar {
    vertical: bool,
    track: Bounds<Pixels>,
    metrics: Metrics,
}

impl Bar {
    fn length(&self) -> f32 {
        let size = if self.vertical {
            self.track.size.height
        } else {
            self.track.size.width
        };
        f32::from(size)
    }

    fn along(&self, position: Point<Pixels>) -> f32 {
        f32::from(if self.vertical {
            position.y - self.track.top()
        } else {
            position.x - self.track.left()
        })
    }
}

/// Phase 8-8-2: scrollbars of the current frame. Derived from the view's scroll state on
/// every paint; it is never a second copy of the scroll position.
#[derive(Clone, Copy, Debug)]
struct Scrollbars {
    view: ViewId,
    vertical: Bar,
    horizontal: Option<Bar>,
    corner: Option<Bounds<Pixels>>,
}

impl Scrollbars {
    fn hit(&self, position: Point<Pixels>) -> Option<(Bar, Option<Hit>)> {
        std::iter::once(self.vertical)
            .chain(self.horizontal)
            .find(|bar| bar.track.contains(&position))
            .map(|bar| (bar, bar.metrics.hit(bar.length(), bar.along(position))))
            .or_else(|| {
                self.corner
                    .filter(|corner| corner.contains(&position))
                    .map(|_| (self.vertical, None))
            })
    }
}

#[derive(Clone, Copy, Debug)]
struct ScrollbarDrag {
    view: ViewId,
    /// The bar as it was when the drag started; its metrics stay fixed during the drag so
    /// that the thumb does not drift when the horizontal limit changes under it.
    bar: Bar,
    grab: f32,
}

/// Cache key of the horizontal scroll limit: revision, first and last visible line,
/// columns and tab width (Phase 8-8-2).
type HorizontalLimitKey = (
    momiji_core::Revision,
    usize,
    usize,
    usize,
    usize,
    Option<Range<BytePos>>,
    bool,
);

#[derive(Clone)]
enum Drag {
    Linear(BytePos),
    Word(Range<BytePos>),
    Line(Range<BytePos>),
    Rectangle {
        line: LineIndex,
        column: Column,
    },
    /// Phase 8-8-6: a ⌘-click added a caret at `anchor`; dragging extends only that one.
    Additional {
        anchor: BytePos,
        base: Vec<Selection>,
    },
}

#[derive(Clone)]
pub(super) struct ComparisonRow {
    pub line: Option<LineIndex>,
    pub background: Hsla,
    pub intraline_background: Hsla,
    pub intraline: Vec<Range<BytePos>>,
}

#[derive(Clone)]
pub(super) struct ComparisonViewport {
    pub rows: Vec<ComparisonRow>,
    pub horizontal: usize,
}

pub(crate) struct Editor {
    pub(crate) app: App,
    pub(crate) view: ViewId,
    pub(crate) focus: FocusHandle,
    pub(crate) style: EditorStyle,
    viewports: BTreeMap<ViewId, Viewport>,
    /// Per-view outline focus range (one node is edited at a time) on the single shared `Document` (B-P5-R1-03).
    focus_ranges: BTreeMap<ViewId, Range<BytePos>>,
    frame: Option<Frame>,
    comparison_frames: BTreeMap<ViewId, Frame>,
    comparison_viewport: Option<ComparisonViewport>,
    drag: Option<Drag>,
    rectangle: Option<Rectangle>,
    line_endings: BTreeMap<ViewId, LineEnding>,
    focus_subscription: Option<Subscription>,
    scroll_remainder: Point<Pixels>,
    scrollbars: Option<Scrollbars>,
    scrollbar_drag: Option<ScrollbarDrag>,
    horizontal_limit_cache: Option<(HorizontalLimitKey, usize)>,
    /// gui-test only (Phase 8-8-2 foreground p95): sequence number, completion time and
    /// first painted line / horizontal offset of the last normal-editor paint.
    #[cfg(feature = "gui-test")]
    pub(crate) paint_probe: (
        u64,
        Option<std::time::Instant>,
        Option<(LineIndex, usize, BytePos)>,
    ),
    reveal: bool,
    pub(crate) search_matches: Vec<Range<BytePos>>,
    pub(crate) isolated: bool,
    pub(crate) last_error: Option<AppError>,
    /// Phase 8-8-4 B-9: overwrite mode (typed characters replace the following ones).
    overwrite: bool,
    /// Phase 8-8-6: multiple cursors, keyboard rectangles, IME with several targets and
    /// background bulk edits (`editor/multicursor.rs`).
    pub(crate) multi: multicursor::MultiState,
    /// Phase 8-8-7: the view in a Vi NORMAL / VISUAL mode, set by the shell every frame
    /// (`editor/vi_support.rs`).
    vi_command_view: Option<ViewId>,
    /// Phase 8-8-7: in VISUAL / VISUAL LINE, (the caret the shell left, the Vi cursor): the
    /// box is drawn on the Vi cursor while the caret is still there.
    vi_box: Option<(BytePos, BytePos)>,
    /// Phase 10-4: text typed while the files named at start are opening. While this is `Some`,
    /// keys change no document (`startup_input.rs`).
    pub(crate) held_input: Option<String>,
}

impl Editor {
    pub(crate) fn new(mut app: App, view: ViewId, cx: &mut Context<Self>) -> Self {
        let last_error = app.focus(view).err();
        Self {
            app,
            view,
            focus: cx.focus_handle(),
            style: EditorStyle::default(),
            viewports: BTreeMap::new(),
            focus_ranges: BTreeMap::new(),
            frame: None,
            comparison_frames: BTreeMap::new(),
            comparison_viewport: None,
            drag: None,
            rectangle: None,
            line_endings: BTreeMap::new(),
            focus_subscription: None,
            scroll_remainder: point(px(0.), px(0.)),
            scrollbars: None,
            scrollbar_drag: None,
            horizontal_limit_cache: None,
            #[cfg(feature = "gui-test")]
            paint_probe: (0, None, None),
            reveal: true,
            search_matches: Vec::new(),
            isolated: false,
            last_error,
            overwrite: false,
            multi: multicursor::MultiState::default(),
            vi_command_view: None,
            vi_box: None,
            held_input: None,
        }
    }

    pub(crate) fn close_view(&mut self, view: ViewId) {
        self.app.close_native_view(view);
        self.comparison_frames.remove(&view);
        self.viewports.remove(&view);
        self.focus_ranges.remove(&view);
        self.line_endings.remove(&view);
    }

    /// Sets or clears the per-view outline focus range (B-P5-R1-03).
    /// Restricts rendering, scrolling, selection, and editing to `range` on the single
    /// shared `Document` without creating a separate buffer or Undo history.
    pub(crate) fn set_focus_range(
        &mut self,
        range: Option<Range<BytePos>>,
        cx: &mut Context<Self>,
    ) {
        let prev = self.focus_ranges.get(&self.view).cloned();
        if prev == range {
            return;
        }
        match range {
            Some(r) => {
                self.focus_ranges.insert(self.view, r.clone());
                if let Ok(snapshot) = self.app.snapshot(self.view) {
                    let clamped = clamp_range_to_snapshot(&snapshot, r);
                    self.focus_ranges.insert(self.view, clamped.clone());
                    if let Ok(state) = self.app.view_state(self.view) {
                        let out_of_bounds = state.selections.iter().any(|s| {
                            s.anchor < clamped.start
                                || s.anchor > clamped.end
                                || s.head < clamped.start
                                || s.head > clamped.end
                        });
                        if out_of_bounds {
                            let _ = self.app.dispatch(
                                self.view,
                                CommandId::SetSelection,
                                CommandArgs::Selections(vec![Selection::caret(clamped.start)]),
                            );
                        }
                        if state.viewport < clamped.start || state.viewport > clamped.end {
                            let _ = self.app.set_viewport(self.view, clamped.start);
                            let vp = self.viewports.entry(self.view).or_default();
                            vp.top = clamped.start;
                            vp.horizontal = 0;
                        }
                    }
                }
            }
            None => {
                self.focus_ranges.remove(&self.view);
            }
        }
        self.reveal = true;
        cx.notify();
    }

    pub(crate) fn focus_range(&self) -> Option<Range<BytePos>> {
        self.focus_ranges.get(&self.view).cloned()
    }

    fn effective_focus_range(&self, snapshot: &Snapshot) -> Option<Range<BytePos>> {
        self.focus_ranges
            .get(&self.view)
            .cloned()
            .map(|r| clamp_range_to_snapshot(snapshot, r))
    }

    fn effective_visible_focus_range(&self, visible: &Snapshot) -> Option<Range<BytePos>> {
        let mut r = self.focus_ranges.get(&self.view)?.clone();
        if self.composing()
            && let Ok(committed) = self.app.snapshot(self.view)
        {
            let delta = visible.byte_len() as isize - committed.byte_len() as isize;
            if delta > 0 {
                r.end = BytePos(r.end.0.saturating_add(delta as usize));
            }
        }
        Some(clamp_range_to_snapshot(visible, r))
    }

    /// Computes whether inserting non-empty text into an empty focused node (`focus.start == focus.end`)
    /// requires a trailing newline to avoid colliding with a subsequent node on the same line.
    ///
    /// When one outline node is edited, `focus.start` sits immediately after the heading marker (e.g. `# `)
    /// on line 0 (the title line), so a leading newline must NEVER be inserted before the title;
    /// a trailing newline is only needed if the next byte is neither EOF nor already a line break.
    fn empty_focus_newline_guards(
        &self,
        snapshot: &Snapshot,
        focus: &Range<BytePos>,
    ) -> (bool, bool) {
        if focus.start != focus.end {
            return (false, false);
        }
        let pos = focus.start;
        let need_trailing = pos.0 < snapshot.byte_len() && {
            let next = BytePos(pos.0 + 1);
            !snapshot
                .text(pos..next)
                .is_ok_and(|c| c == "\n" || c == "\r")
        };
        (false, need_trailing)
    }

    fn newline_str(&self) -> &'static str {
        match self.active_line_ending() {
            LineEnding::Lf => "\n",
            LineEnding::CrLf => "\r\n",
            LineEnding::Cr => "\r",
        }
    }

    fn adjust_focus_after_empty_body_insert(
        &mut self,
        insert_pos: BytePos,
        leading_len: usize,
        text_len: usize,
    ) {
        if let Some(r) = self.focus_ranges.get_mut(&self.view)
            && let Ok(snap) = self.app.snapshot(self.view)
        {
            let new_start = BytePos(insert_pos.0 + leading_len);
            let new_end = BytePos(new_start.0 + text_len);
            *r = clamp_range_to_snapshot(&snap, new_start..new_end);
        }
    }

    fn adjust_focus_end_after_edit(&mut self, old_len: usize) {
        let Some(r) = self.focus_ranges.get_mut(&self.view) else {
            return;
        };
        if let Ok(snap) = self.app.snapshot(self.view) {
            let new_len = snap.byte_len();
            let delta = new_len as isize - old_len as isize;
            let next_end = if delta >= 0 {
                r.end.0.saturating_add(delta as usize)
            } else {
                r.end.0.saturating_sub(delta.unsigned_abs()).max(r.start.0)
            };
            *r = clamp_range_to_snapshot(&snap, r.start..BytePos(next_end));
        }
    }

    #[cfg(feature = "gui-test")]
    pub(crate) fn rendered_line_range(&self) -> Option<(LineIndex, LineIndex)> {
        let frame = self.frame.as_ref()?;
        let first = frame.rows.first()?.line;
        let last = frame.rows.last()?.line;
        Some((first, last))
    }

    pub(crate) fn switch_view(
        &mut self,
        view: ViewId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), AppError> {
        self.show_view(view, cx)?;
        self.focus.focus(window);
        Ok(())
    }

    /// Shows another view; nothing of the old one (selection drag, rectangle) stays. The focus
    /// stays where it is.
    pub(crate) fn show_view(
        &mut self,
        view: ViewId,
        cx: &mut Context<Self>,
    ) -> Result<(), AppError> {
        if self.app.view_state(self.view).is_ok() {
            self.app.ime_cancel(self.view)?;
        }
        self.app.focus(view)?;
        self.view = view;
        self.frame = None;
        self.comparison_viewport = None;
        self.reveal = false;
        self.drag = None;
        self.rectangle = None;
        self.last_error = None;
        self.scroll_remainder = point(px(0.), px(0.));
        self.scrollbars = None;
        self.scrollbar_drag = None;
        cx.notify();
        Ok(())
    }

    /// Phase 8-10-2: shows `view`, a newer text of the shown view, and closes the old one. The
    /// selection and the scroll position go to where `place` puts them; the focus stays.
    pub(crate) fn show_newer_text(
        &mut self,
        view: ViewId,
        place: impl Fn(usize) -> usize,
        cx: &mut Context<Self>,
    ) -> Result<(), AppError> {
        let old = self.view;
        let selections = self.app.view_state(old).map(|s| s.selections);
        let top = self.viewports.get(&old).map_or(BytePos(0), |vp| vp.top);
        self.show_view(view, cx)?;
        let moved = |at: BytePos| BytePos(place(at.0));
        for s in selections.iter().flatten().take(1) {
            let _ = self.select(vec![Selection {
                anchor: moved(s.anchor),
                head: moved(s.head),
            }]);
        }
        let snapshot = self.app.snapshot(view)?;
        if let Ok(line) = snapshot.byte_to_line(moved(top))
            && let Ok(span) = snapshot.line_range(line, false)
        {
            self.viewports.entry(view).or_default().top = span.start;
            let _ = self.app.set_viewport(view, span.start);
        }
        self.close_view(old);
        Ok(())
    }

    /// gui-test only (Phase 8-9-2): scrolls the shown view so that `top` is its first line, as
    /// the wheel does (the caret does not move).
    #[cfg(feature = "gui-test")]
    pub(crate) fn test_scroll_to(&mut self, top: BytePos, cx: &mut Context<Self>) {
        self.viewports.entry(self.view).or_default().top = top;
        let _ = self.app.set_viewport(self.view, top);
        cx.notify();
    }

    /// gui-test only (Phase 8-9-2): the first byte the shown view displays.
    #[cfg(feature = "gui-test")]
    pub(crate) fn test_view_top(&self) -> Option<BytePos> {
        self.viewports.get(&self.view).map(|vp| vp.top)
    }

    /// Phase 8-9-2 (R1-IA-04): drops a pending caret reveal, so that the next layout keeps the
    /// view's own scroll position (used after a tab switch re-applies the focus range and style).
    pub(crate) fn clear_reveal(&mut self) {
        self.reveal = false;
    }

    /// Phase 8-10-1: a pointer drag (text selection or scrollbar) is going on.
    pub(crate) fn pointer_selecting(&self) -> bool {
        self.drag.is_some() || self.scrollbar_drag.is_some()
    }

    /// Phase 8-10-1: the text behind `views` was replaced by its file's new content: every
    /// view keeps its place, and nothing scrolls to the caret.
    pub(crate) fn external_text_replaced(
        &mut self,
        views: &[ViewId],
        map: &crate::external_reload::PositionMap,
    ) {
        for view in views {
            if let Some(viewport) = self.viewports.get_mut(view) {
                viewport.top = map.map_line_start(viewport.top);
            }
            if let Some(range) = self.focus_ranges.get_mut(view) {
                *range = map.map(range.start)..map.map(range.end);
            }
            self.line_endings.remove(view);
        }
        if views.contains(&self.view) {
            self.rectangle = None;
            self.horizontal_limit_cache = None;
            self.reveal = false;
        }
    }

    pub(crate) fn set_style(&mut self, mut style: EditorStyle, cx: &mut Context<Self>) {
        style.tab_width = style.tab_width.clamp(1, 32);
        style.font_size = style.font_size.clamp(px(10.), px(36.));
        if self.style != style {
            if style.wrap && !self.style.wrap {
                // Phase 8-8-2: with wrapping on nothing scrolls sideways; drop the
                // horizontal offsets so turning wrapping off later starts at the line start.
                for viewport in self.viewports.values_mut() {
                    viewport.horizontal = 0;
                }
                if self.scrollbar_drag.is_some_and(|drag| !drag.bar.vertical) {
                    self.scrollbar_drag = None;
                }
            }
            self.horizontal_limit_cache = None;
            self.style = style;
            self.reveal = true;
            cx.notify();
        }
    }

    pub(crate) fn dispatch_command(
        &mut self,
        command: CommandId,
        args: CommandArgs,
        cx: &mut Context<Self>,
    ) -> Result<crate::CommandResult, AppError> {
        if self.composing() {
            self.unmark_composition()?;
        }
        // Phase 8-8-6 (Stage E): a bulk command on a large document (or with many selections
        // or a large text) is prepared in the background; the GUI keeps responding.
        if self.wants_background(command, &args) {
            let result = self.start_bulk_edit(command, args, cx);
            self.last_error = None;
            cx.notify();
            return result;
        }
        // Phase 8-8-6-R1: a large undo or redo is prepared in the background as well; the step
        // stays in the history until its commit.
        if let (CommandId::Undo | CommandId::Redo, CommandArgs::None) = (command, &args) {
            let forward = command == CommandId::Redo;
            if self.wants_background_replay(forward) {
                self.rectangle = None;
                let result = self.start_bulk_replay(forward, cx);
                self.last_error = None;
                cx.notify();
                return result;
            }
        }
        self.rectangle = None;
        let result = self.app.dispatch(self.view, command, args);
        match &result {
            Ok(_) => {
                self.last_error = None;
                self.reveal = true;
            }
            Err(AppError::CopyCommitInProgress) => {
                self.last_error = Some(AppError::CopyCommitInProgress);
            }
            Err(_) => {
                self.last_error = None;
            }
        }
        cx.notify();
        result
    }

    pub(crate) fn set_search_matches(
        &mut self,
        matches: Vec<Range<BytePos>>,
        cx: &mut Context<Self>,
    ) {
        self.search_matches = matches;
        cx.notify();
    }

    pub(crate) fn set_line_ending(&mut self, ending: LineEnding) {
        self.line_endings.insert(self.view, ending);
    }

    fn active_line_ending(&self) -> LineEnding {
        if let Some(&ending) = self.line_endings.get(&self.view) {
            return ending;
        }
        if let Ok(endings) = self.app.line_endings(self.view) {
            if endings.crlf > 0 && endings.lf == 0 && endings.cr == 0 {
                return LineEnding::CrLf;
            }
            if endings.cr > 0 && endings.lf == 0 && endings.crlf == 0 {
                return LineEnding::Cr;
            }
        }
        LineEnding::Lf
    }

    #[cfg(feature = "gui-test")]
    pub(super) fn comparison_point(
        &self,
        view: ViewId,
        position: BytePos,
    ) -> Option<Point<Pixels>> {
        let frame = if view == self.view {
            self.frame
                .as_ref()
                .or_else(|| self.comparison_frames.get(&view))
        } else {
            self.comparison_frames.get(&view)
        }?;
        let rect = frame.rect_for_byte(position)?;
        Some(point(rect.left(), rect.top() + frame.height / 2.))
    }

    /// gui-test only (Phase 8-8-2): the scrollbars of the last painted frame, as
    /// `(track, thumb rectangle, metrics)` per bar, and whether a thumb is being dragged.
    #[cfg(feature = "gui-test")]
    pub(crate) fn scrollbar_probe(&self) -> Option<ScrollbarProbe> {
        let bars = self.scrollbars.filter(|bars| bars.view == self.view)?;
        let describe = |bar: Bar| {
            let thumb = bar.metrics.thumb(bar.length()).map(|(start, len)| {
                if bar.vertical {
                    Bounds::new(
                        point(bar.track.left(), bar.track.top() + px(start)),
                        size(bar.track.size.width, px(len)),
                    )
                } else {
                    Bounds::new(
                        point(bar.track.left() + px(start), bar.track.top()),
                        size(px(len), bar.track.size.height),
                    )
                }
            });
            (bar.track, thumb, bar.metrics)
        };
        Some(ScrollbarProbe {
            vertical: describe(bars.vertical),
            horizontal: bars.horizontal.map(describe),
            corner: bars.corner,
            dragging: self.scrollbar_drag.is_some(),
        })
    }

    /// gui-test only (Phase 8-8-2): the editor's own mouse handling for one event, as the
    /// element's listeners run it after the window's hit test: press and release go to
    /// `mouse_down` / `mouse_up`, a move with the left button held to the window-level
    /// drag listener's body, a wheel event to `scroll`. (GPUI 0.2.2 does not let an
    /// application inject a `PlatformInput`; the OS event path is checked in the real GUI.)
    #[cfg(feature = "gui-test")]
    pub(crate) fn handle_test_input(
        &mut self,
        event: &gpui::PlatformInput,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            gpui::PlatformInput::MouseDown(e) => self.mouse_down(e, window, cx),
            gpui::PlatformInput::MouseUp(e) => self.mouse_up(e, window, cx),
            gpui::PlatformInput::MouseMove(e) => {
                if e.dragging() {
                    self.scrollbar_drag_to(e.position, cx);
                }
            }
            gpui::PlatformInput::ScrollWheel(e) => self.scroll(e, window, cx),
            _ => {}
        }
    }

    /// gui-test only (Phase 8-8-2): the horizontal offset of the current view.
    #[cfg(feature = "gui-test")]
    pub(crate) fn horizontal_offset(&self) -> usize {
        self.viewports
            .get(&self.view)
            .map_or(0, |viewport| viewport.horizontal)
    }

    /// gui-test only (Phase 8-8-2): the rectangle of the character at `position` in the
    /// last painted frame and the right edge of the text area.
    #[cfg(feature = "gui-test")]
    pub(crate) fn painted_rect(&self, position: BytePos) -> Option<(Bounds<Pixels>, Pixels)> {
        let frame = self.frame.as_ref()?;
        Some((frame.rect_for_byte(position)?, frame.bounds.right()))
    }

    #[cfg(feature = "gui-test")]
    pub(crate) fn frame_metrics(&self) -> (usize, usize, f32) {
        self.frame.as_ref().map_or((0, 0, 0.0), |frame| {
            (
                frame.rows.len(),
                frame.glyph_count(),
                f32::from(frame.max_row_width()),
            )
        })
    }

    #[cfg(feature = "gui-test")]
    pub(crate) fn frame_bounds(&self) -> Option<Bounds<Pixels>> {
        self.frame.as_ref().map(|frame| frame.bounds)
    }

    /// Revision of the snapshot used to build the most recently prepainted frame.
    /// Lets the acceptance harness prove the target revision was actually rendered,
    /// not merely that some next-frame callback fired.
    #[cfg(feature = "gui-test")]
    pub(crate) fn frame_revision(&self) -> Option<momiji_core::Revision> {
        self.frame.as_ref().map(|frame| frame.revision)
    }

    #[cfg(feature = "gui-test")]
    pub(crate) fn layout_now(&mut self, bounds: Bounds<Pixels>, window: &Window) -> usize {
        let frame = self.make_frame(bounds, window);
        let rows = frame.as_ref().map_or(0, |f| f.rows.len());
        self.frame = frame;
        rows
    }

    #[cfg(feature = "gui-test")]
    pub(crate) fn set_rectangle_for_test(&mut self, rectangle: Option<Rectangle>) {
        self.rectangle = rectangle;
    }

    fn report(&mut self, result: Result<(), AppError>, reveal: bool, cx: &mut Context<Self>) {
        self.settle_multi_composition();
        self.last_error = result.err();
        self.reveal |= reveal && self.last_error.is_none();
        cx.notify();
    }

    /// Phase 8-8-2: whether a rectangle selection is active (for the status bar).
    pub(crate) fn has_rectangle(&self) -> bool {
        self.rectangle.is_some()
    }

    pub(crate) fn rectangle_has_width(&self) -> bool {
        (self.rectangle.as_ref()).is_some_and(|r| r.columns.start < r.columns.end)
    }

    #[cfg(feature = "gui-test")]
    pub(crate) fn last_error_for_test(&self) -> Option<&AppError> {
        self.last_error.as_ref()
    }

    #[cfg(feature = "gui-test")]
    pub(crate) fn rectangle_for_test(&self) -> Option<Rectangle> {
        self.rectangle.clone()
    }

    /// Phase 8-8-4 A-4: puts the caret at the start of `line` (clamped to the last line) of the
    /// shown view, through `select` so an outline focus range still clamps it.
    pub(crate) fn caret_to_line(
        &mut self,
        line: LineIndex,
        cx: &mut Context<Self>,
    ) -> Result<(), AppError> {
        let snapshot = self.app.snapshot(self.view)?;
        let clamped = LineIndex(line.0.min(snapshot.line_count().saturating_sub(1)));
        let pos = snapshot.line_range(clamped, false)?.start;
        self.rectangle = None;
        self.select(vec![Selection::caret(pos)])?;
        self.reveal = true;
        cx.notify();
        Ok(())
    }

    /// Phase 8-8-4 B-9.
    pub(crate) fn overwrite(&self) -> bool {
        self.overwrite
    }

    pub(crate) fn set_overwrite(&mut self, on: bool, cx: &mut Context<Self>) {
        self.overwrite = on;
        cx.notify();
    }

    /// Display column of `pos` in its line (tabs to the next stop, East Asian wide = 2).
    fn display_column(&self, snapshot: &Snapshot, pos: BytePos) -> Result<usize, AppError> {
        let line = snapshot.byte_to_line(pos)?;
        let start = snapshot.line_range(line, false)?.start;
        let width = self.style.tab_width.max(1);
        let mut col = 0usize;
        for ch in snapshot.text(start..pos)?.chars() {
            if ch == '\t' {
                col += width - col % width;
            } else {
                col += unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            }
        }
        Ok(col)
    }

    /// Phase 8-8-4: true when an editing shortcut must not change this document (read-only).
    fn read_only(&self) -> Result<bool, AppError> {
        Ok(self.app.view_state(self.view)?.read_only)
    }

    /// Phase 8-8-4 B-3: copies the whole lines touched by the selections (a line break is
    /// added after a last line that has none, so pasting gives whole lines).
    fn copy_lines(&self, cx: &mut Context<Self>) -> Result<bool, AppError> {
        let snapshot = self.app.snapshot(self.view)?;
        // Inside an outline node body a whole line may include the heading marker outside the
        // focus range: line copy / cut does nothing there, as before (source review M2).
        if self.effective_focus_range(&snapshot).is_some() {
            return Ok(false);
        }
        let selections = self.app.view_state(self.view)?.selections;
        let mut text = String::new();
        for range in momiji_core::ops::whole_line_ranges(&snapshot, &selections)? {
            text.push_str(&snapshot.text(range)?);
        }
        if text.is_empty() {
            return Ok(false);
        }
        if !text.ends_with(['\n', '\r']) {
            text.push_str(self.newline_str());
        }
        crate::native::clipboard::write(cx, ClipboardItem::new_string(text));
        Ok(true)
    }

    fn cut_lines(&mut self, cx: &mut Context<Self>) -> Result<(), AppError> {
        if self.read_only()? {
            return Err(momiji_core::EditError::ReadOnly.into());
        }
        if self.copy_lines(cx)? {
            self.rectangle = None;
            self.app
                .dispatch(self.view, CommandId::DeleteLines, CommandArgs::None)?;
        }
        Ok(())
    }

    /// Phase 8-8-4 B-1: Enter with auto-indent. Every selection becomes a line break followed
    /// by the indentation (spaces / tabs, unchanged) before it on its line, in one transaction.
    /// Falls back to a plain line break when no selection has indentation, with a rectangle,
    /// or inside an outline focus range.
    fn newline_with_indent(&mut self) -> Result<(), AppError> {
        let newline = self.newline_str();
        let snapshot = self.app.snapshot(self.view)?;
        // Phase 8-9-1 D8: in Markdown, a list item continues (or an empty one ends the list),
        // all selections in one transaction. Not with a rectangle or an outline focus range.
        if self.style.markdown_lists
            && self.rectangle.is_none()
            && self.effective_focus_range(&snapshot).is_none()
        {
            let state = self.app.view_state(self.view)?;
            if let Some(tx) = momiji_core::markdown_edit::list_newline(
                &snapshot,
                &state.selections,
                newline,
                self.style.auto_indent,
            )? {
                if state.read_only {
                    return Err(momiji_core::EditError::ReadOnly.into());
                }
                self.app.apply_document(state.document, tx)?;
                return Ok(());
            }
        }
        if !self.style.auto_indent
            || self.rectangle.is_some()
            || self.effective_focus_range(&snapshot).is_some()
        {
            self.rectangle = None;
            return self.replace_inner(newline);
        }
        let state = self.app.view_state(self.view)?;
        let mut selections = state.selections.clone();
        selections.sort_by_key(|s| s.range().start);
        let indents = selections
            .iter()
            .map(|s| momiji_core::ops::leading_indent_before(&snapshot, s.range().start))
            .collect::<Result<Vec<_>, _>>()?;
        if indents.iter().all(String::is_empty) {
            return self.replace_inner(newline);
        }
        if state.read_only {
            return Err(momiji_core::EditError::ReadOnly.into());
        }
        let mut edits = Vec::with_capacity(selections.len());
        let mut carets = Vec::with_capacity(selections.len());
        let mut delta: isize = 0;
        for (sel, indent) in selections.iter().zip(&indents) {
            let range = sel.range();
            let replacement = format!("{newline}{indent}");
            let start = (range.start.0 as isize + delta) as usize;
            carets.push(Selection::caret(BytePos(start + replacement.len())));
            delta += replacement.len() as isize - (range.end.0 - range.start.0) as isize;
            edits.push(momiji_core::Edit { range, replacement });
        }
        self.app.apply_document(
            state.document,
            momiji_core::Transaction {
                edits,
                selections: Some(carets),
            },
        )?;
        Ok(())
    }

    /// Phase 8-9-1 D8: wraps every selection in `marker` (or unwraps it), one transaction.
    pub(crate) fn markdown_toggle_inline(
        &mut self,
        marker: &str,
        cx: &mut Context<Self>,
    ) -> Result<(), AppError> {
        if self.rectangle.is_some() {
            return Err(momiji_core::EditError::InvalidRange.into());
        }
        let snapshot = self.app.snapshot(self.view)?;
        let state = self.app.view_state(self.view)?;
        if state.read_only {
            return Err(momiji_core::EditError::ReadOnly.into());
        }
        let tx =
            momiji_core::markdown_edit::toggle_inline_marker(&snapshot, &state.selections, marker)?;
        self.app.apply_document(state.document, tx)?;
        self.reveal = true;
        cx.notify();
        Ok(())
    }

    /// Phase 8-8-4 B-2: Tab. A selection over several lines (by the line-operation rule: a
    /// selection that ends at the start of a line does not take that line) indents those
    /// lines; otherwise a tab, or spaces up to the next tab stop, is typed.
    fn tab_key(&mut self) -> Result<(), AppError> {
        let width = self.style.tab_width.max(1);
        if self.rectangle.is_some() {
            let unit = if self.style.indent_with_spaces {
                " ".repeat(width)
            } else {
                "\t".to_owned()
            };
            return self.replace_inner(&unit);
        }
        let snapshot = self.app.snapshot(self.view)?;
        let state = self.app.view_state(self.view)?;
        let mut multi_line = false;
        for sel in &state.selections {
            let r = sel.range();
            if r.is_empty() {
                continue;
            }
            let first = snapshot.byte_to_line(r.start)?;
            let mut last = snapshot.byte_to_line(r.end)?;
            if last > first && snapshot.line_range(last, false)?.start == r.end {
                last = LineIndex(last.0 - 1);
            }
            if last > first {
                multi_line = true;
                break;
            }
        }
        if multi_line {
            self.app.dispatch(
                self.view,
                CommandId::Indent,
                CommandArgs::Indent {
                    tab_width: width,
                    use_spaces: self.style.indent_with_spaces,
                },
            )?;
            return Ok(());
        }
        if !self.style.indent_with_spaces || self.effective_focus_range(&snapshot).is_some() {
            return self.replace_inner("\t");
        }
        if state.read_only {
            return Err(momiji_core::EditError::ReadOnly.into());
        }
        let mut selections = state.selections.clone();
        selections.sort_by_key(|s| s.range().start);
        let mut edits = Vec::with_capacity(selections.len());
        let mut carets = Vec::with_capacity(selections.len());
        let mut delta: isize = 0;
        for sel in &selections {
            let range = sel.range();
            let col = self.display_column(&snapshot, range.start)?;
            let replacement = " ".repeat(width - col % width);
            let start = (range.start.0 as isize + delta) as usize;
            carets.push(Selection::caret(BytePos(start + replacement.len())));
            delta += replacement.len() as isize - (range.end.0 - range.start.0) as isize;
            edits.push(momiji_core::Edit { range, replacement });
        }
        self.app.apply_document(
            state.document,
            momiji_core::Transaction {
                edits,
                selections: Some(carets),
            },
        )?;
        Ok(())
    }

    /// Phase 8-8-4 B-9: typed text in overwrite mode (see `plan_overwrite_input`).
    fn overwrite_input(&mut self, text: &str) -> Result<(), AppError> {
        let state = self.app.view_state(self.view)?;
        if state.read_only {
            return Err(momiji_core::EditError::ReadOnly.into());
        }
        let snapshot = self.app.snapshot(self.view)?;
        let tx = momiji_core::ops::plan_overwrite_input(&snapshot, &state.selections, text)?;
        self.app.apply_document(state.document, tx)?;
        Ok(())
    }

    /// Phase 10-4: starts (`Some`) or ends the holding of typed text; returns what was held.
    pub(crate) fn hold_input(&mut self, held: Option<String>) -> Option<String> {
        self.app.files_opening = held.is_some();
        std::mem::replace(&mut self.held_input, held)
    }

    /// Phase 10-4: a key that would change the document, while typed text is held.
    fn hold_key(&mut self, key: &str, modifiers: &gpui::Modifiers) -> bool {
        let vi = self.vi_refuses_text();
        let Some(held) = &mut self.held_input else {
            return false;
        };
        if deletes_word(key, modifiers).is_some() {
            return true;
        }
        if modifiers.platform || modifiers.control || modifiers.alt {
            return false;
        }
        match key {
            _ if vi => {}
            "backspace" => {
                let last = unicode_segmentation::UnicodeSegmentation::graphemes(&**held, true)
                    .next_back()
                    .map_or(0, str::len);
                held.truncate(held.len() - last);
            }
            "enter" | "return" => held.push('\n'),
            "tab" if !modifiers.shift && self.style.indent_with_spaces => {
                held.push_str(&" ".repeat(self.style.tab_width.max(1)));
            }
            "tab" if !modifiers.shift => held.push('\t'),
            "delete" | "tab" => {}
            _ => return false,
        }
        matches!(key, "backspace" | "enter" | "return" | "tab" | "delete")
    }

    /// Phase 10-4: enters the held text at the caret of `view`, as one step of the history. A
    /// selection the user did not see at the time is not replaced.
    pub(crate) fn enter_held(
        &mut self,
        view: ViewId,
        text: &str,
        cx: &mut Context<Self>,
    ) -> Result<(), AppError> {
        let caret = self
            .app
            .view_state(view)?
            .selections
            .first()
            .map(|s| s.head);
        let caret = vec![Selection::caret(caret.unwrap_or(BytePos(0)))];
        let select = CommandArgs::Selections(caret);
        (self.app).dispatch(view, CommandId::SetSelection, select)?;
        if view == self.view {
            self.rectangle = None;
            self.replace_inner(&text.replace('\n', self.newline_str()))?;
            self.reveal = true;
        } else {
            let text = CommandArgs::Text(text.to_owned());
            self.app.dispatch(view, CommandId::ReplaceSelection, text)?;
        }
        cx.notify();
        Ok(())
    }

    pub(super) fn composing(&self) -> bool {
        self.app.composition.is_some()
    }

    fn select(&mut self, mut selections: Vec<Selection>) -> Result<(), AppError> {
        if let Ok(snapshot) = self.app.snapshot(self.view)
            && let Some(focus) = self.effective_focus_range(&snapshot)
        {
            for sel in &mut selections {
                sel.anchor = clamp_byte_to_range(&snapshot, sel.anchor, &focus);
                sel.head = clamp_byte_to_range(&snapshot, sel.head, &focus);
            }
        }
        self.app
            .dispatch(
                self.view,
                CommandId::SetSelection,
                CommandArgs::Selections(selections),
            )
            .map(|_| ())
    }

    fn replace_inner(&mut self, text: &str) -> Result<(), AppError> {
        let old_len = self
            .app
            .snapshot(self.view)
            .map_or(0, |snap| snap.byte_len());
        if let Some(focus) = self
            .app
            .snapshot(self.view)
            .ok()
            .and_then(|snap| self.effective_focus_range(&snap))
        {
            // Clamp all selections strictly inside focus_range before editing (B-P5-R1-03).
            if let Ok(state) = self.app.view_state(self.view) {
                let any_outside = state.selections.iter().any(|s| {
                    let r = s.range();
                    r.start < focus.start || r.end > focus.end
                });
                if any_outside {
                    self.select(state.selections)?;
                }
            }
            if self.rectangle.is_some() {
                self.rectangle = None;
            }
            // Empty focused node body: guard heading/next-node boundaries with newline in a single transaction.
            if focus.start == focus.end && !text.is_empty() {
                let snapshot = self.app.snapshot(self.view)?;
                let (need_leading, need_trailing) =
                    self.empty_focus_newline_guards(&snapshot, &focus);
                if need_leading || need_trailing {
                    let nl = self.newline_str();
                    let mut payload = String::with_capacity(
                        text.len()
                            + nl.len() * (usize::from(need_leading) + usize::from(need_trailing)),
                    );
                    let leading_len = if need_leading {
                        payload.push_str(nl);
                        nl.len()
                    } else {
                        0
                    };
                    payload.push_str(text);
                    if need_trailing && !text.ends_with('\n') && !text.ends_with('\r') {
                        payload.push_str(nl);
                    }
                    let state = self.app.view_state(self.view)?;
                    let caret_pos = BytePos(focus.start.0 + leading_len + text.len());
                    self.app.apply_document(
                        state.document,
                        momiji_core::Transaction {
                            edits: vec![momiji_core::Edit {
                                range: focus.start..focus.start,
                                replacement: payload,
                            }],
                            selections: Some(vec![Selection::caret(caret_pos)]),
                        },
                    )?;
                    self.adjust_focus_after_empty_body_insert(focus.start, leading_len, text.len());
                    return Ok(());
                }
            }
        }
        if let Some(rectangle) = self.rectangle.clone() {
            let state = self.app.view_state(self.view)?;
            let snapshot = self.app.snapshot(self.view)?;
            let mut rows: Vec<_> = text.lines().collect();
            if rows.is_empty() {
                rows.push("");
            }
            let row_count = rectangle.rows.end.0 - rectangle.rows.start.0;
            if rows.len() > 1 && rows.len() != row_count {
                return Err(momiji_core::EditError::InvalidRectangle.into());
            }
            let transaction =
                rectangle.replacement_transaction(&snapshot, self.style.tab_width, |row| {
                    if rows.len() == 1 { rows[0] } else { rows[row] }
                })?;
            self.app.apply_document(state.document, transaction)?;
            self.rectangle = None;
        } else {
            self.app.dispatch(
                self.view,
                CommandId::ReplaceSelection,
                CommandArgs::Text(text.to_owned()),
            )?;
        }
        self.adjust_focus_end_after_edit(old_len);
        Ok(())
    }

    fn copy(&self, cx: &mut Context<Self>) -> Result<bool, AppError> {
        let snapshot = self.app.snapshot(self.view)?;
        let text = if let Some(rectangle) = &self.rectangle {
            rectangle.copy(&snapshot, self.style.tab_width)?.join("\n")
        } else {
            let selected = self.app.view_state(self.view)?.selections;
            let nonempty = selected
                .iter()
                .filter(|selection| !selection.range().is_empty());
            nonempty
                .map(|selection| snapshot.text(selection.range()))
                .collect::<Result<Vec<_>, _>>()?
                .join("\n")
        };
        if text.is_empty() {
            return Ok(false);
        }
        crate::native::clipboard::write(cx, ClipboardItem::new_string(text));
        Ok(true)
    }

    fn action_inner(
        &mut self,
        action: EditorAction,
        cx: &mut Context<Self>,
    ) -> Result<(), AppError> {
        if self.isolated
            && matches!(
                action,
                EditorAction::Copy | EditorAction::Cut | EditorAction::Paste
            )
        {
            return Ok(());
        }
        if self.composing() {
            self.unmark_composition()?;
        }
        match action {
            EditorAction::Copy => {
                // Phase 8-8-4 B-3: with nothing selected, Copy takes the whole lines.
                if !self.copy(cx)? && self.rectangle.is_none() {
                    self.copy_lines(cx)?;
                }
            }
            EditorAction::Cut => {
                if !self.app.view_state(self.view)?.read_only {
                    if self.copy(cx)? {
                        self.replace_inner("")?;
                    } else if self.rectangle.is_none() {
                        self.cut_lines(cx)?;
                    }
                }
            }
            EditorAction::CopyLines => {
                self.copy_lines(cx)?;
            }
            EditorAction::CutLines => self.cut_lines(cx)?,
            EditorAction::SelectWord => {
                let snapshot = self.app.snapshot(self.view)?;
                let selections = self
                    .app
                    .view_state(self.view)?
                    .selections
                    .into_iter()
                    .map(|selection| {
                        let word = momiji_core::ops::word_range_at(&snapshot, selection.head)?;
                        Ok(Selection {
                            anchor: word.start,
                            head: word.end,
                        })
                    })
                    .collect::<Result<Vec<_>, AppError>>()?;
                self.rectangle = None;
                self.select(selections)?;
            }
            EditorAction::Deselect => {
                let head = self
                    .app
                    .view_state(self.view)?
                    .selections
                    .first()
                    .map_or(BytePos(0), |s| s.head);
                self.rectangle = None;
                self.select(vec![Selection::caret(head)])?;
            }
            EditorAction::Paste => {
                if let Some(text) = crate::native::clipboard::read(cx).and_then(|item| item.text())
                {
                    self.paste_text(&text, cx)?;
                }
            }
            EditorAction::Undo | EditorAction::Redo => {
                let forward = action == EditorAction::Redo;
                let command = if forward {
                    CommandId::Redo
                } else {
                    CommandId::Undo
                };
                self.rectangle = None;
                // Phase 8-8-6-R1: a large step is prepared in the background (it stays in
                // the history until its commit); a small one is applied at once as before.
                if self.wants_background_replay(forward) {
                    self.start_bulk_replay(forward, cx)?;
                } else {
                    self.app.dispatch(self.view, command, CommandArgs::None)?;
                }
            }
            EditorAction::SelectAll => {
                self.rectangle = None;
                let snapshot = self.app.snapshot(self.view)?;
                let (anchor, head) = if let Some(focus) = self.effective_focus_range(&snapshot) {
                    (focus.start, focus.end)
                } else {
                    (BytePos(0), BytePos(snapshot.byte_len()))
                };
                self.select(vec![Selection { anchor, head }])?;
            }
            EditorAction::SelectLine => {
                let snapshot = self.app.snapshot(self.view)?;
                let selections = self
                    .app
                    .view_state(self.view)?
                    .selections
                    .into_iter()
                    .map(|selection| {
                        snapshot.line_selection(snapshot.byte_to_line(selection.head)?)
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                self.rectangle = None;
                self.select(selections)?;
            }
            EditorAction::DeleteForward => self.delete(true, false)?,
            EditorAction::Backspace => self.delete(false, false)?,
            EditorAction::Newline => self.newline_with_indent()?,
            EditorAction::Tab => self.tab_key()?,
        }
        Ok(())
    }

    pub(crate) fn action(
        &mut self,
        action: EditorAction,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let result = self.action_inner(action, cx);
        let reveal = !matches!(
            action,
            EditorAction::Copy | EditorAction::CopyLines | EditorAction::SelectAll
        );
        self.report(result, reveal, cx);
    }

    /// Deletes the selections; from a caret, one character or up to the next word boundary.
    pub(super) fn delete(&mut self, forward: bool, word: bool) -> Result<(), AppError> {
        if self.rectangle.is_some() {
            return self.replace_inner("");
        }
        let state = self.app.view_state(self.view)?;
        if state.read_only {
            return Err(momiji_core::EditError::ReadOnly.into());
        }
        let snapshot = self.app.snapshot(self.view)?;
        let old_len = snapshot.byte_len();
        let focus = self.effective_focus_range(&snapshot);
        let mut selections = state.selections;
        for selection in &mut selections {
            if selection.range().is_empty() {
                if let Some(ref f) = focus {
                    if !forward && selection.head <= f.start {
                        continue;
                    }
                    if forward && selection.head >= f.end {
                        continue;
                    }
                }
                let head = selection.head;
                let next = match (forward, word) {
                    (true, false) => snapshot.next_grapheme(head)?,
                    (false, false) => snapshot.previous_grapheme(head)?,
                    (true, true) => Some(momiji_core::ops::next_word_boundary(&snapshot, head)?),
                    (false, true) => {
                        Some(momiji_core::ops::previous_word_boundary(&snapshot, head)?)
                    }
                };
                let next_pos = next.unwrap_or(head);
                selection.head = if let Some(ref f) = focus {
                    clamp_byte_to_range(&snapshot, next_pos, f)
                } else {
                    next_pos
                };
            } else if let Some(ref f) = focus {
                selection.anchor = clamp_byte_to_range(&snapshot, selection.anchor, f);
                selection.head = clamp_byte_to_range(&snapshot, selection.head, f);
            }
        }
        // Planning an explicit transaction keeps the original caret/selection in the undo entry.
        selections.sort_by_key(|selection| selection.range().start);
        let mut ranges: Vec<Range<BytePos>> = Vec::new();
        for selection in selections {
            let current = selection.range();
            if let Some(previous) = ranges.last_mut()
                && previous.end >= current.start
            {
                previous.end = previous.end.max(current.end);
            } else {
                ranges.push(current);
            }
        }
        let mut deleted = 0;
        let mut edits = Vec::new();
        let mut carets = Vec::new();
        for range in ranges {
            carets.push(Selection::caret(BytePos(range.start.0 - deleted)));
            if !range.is_empty() {
                deleted += range.end.0 - range.start.0;
                edits.push(momiji_core::Edit {
                    range,
                    replacement: String::new(),
                });
            }
        }
        if edits.is_empty() {
            return Ok(());
        }
        crate::move_carets_past_crlf(snapshot, &edits, &mut carets)?;
        self.app.apply_document(
            state.document,
            momiji_core::Transaction {
                edits,
                selections: Some(carets),
            },
        )?;
        self.adjust_focus_end_after_edit(old_len);
        Ok(())
    }

    fn move_selections(
        &mut self,
        key: &str,
        extend: bool,
        line_edge: bool,
        word: bool,
    ) -> Result<(), AppError> {
        let snapshot = self.app.snapshot(self.view)?;
        let mut selections = self.app.view_state(self.view)?.selections;
        for selected in &mut selections {
            let head = selected.head;
            let line = snapshot.byte_to_line(head)?;
            let body = snapshot.line_range(line, false)?;
            let target = match key {
                "left" if line_edge => body.start,
                "right" if line_edge => body.end,
                "left" if word => momiji_core::ops::previous_word_boundary(&snapshot, head)?,
                "right" if word => momiji_core::ops::next_word_boundary(&snapshot, head)?,
                "left" if !extend && !selected.range().is_empty() => selected.range().start,
                "right" if !extend && !selected.range().is_empty() => selected.range().end,
                "left" => snapshot.previous_grapheme(head)?.unwrap_or(head),
                "right" => snapshot.next_grapheme(head)?.unwrap_or(head),
                "home" => body.start,
                "end" => body.end,
                "up" | "down" if line_edge => {
                    if key == "up" {
                        BytePos(0)
                    } else {
                        BytePos(snapshot.byte_len())
                    }
                }
                "up" | "down" | "pageup" | "pagedown" => {
                    self.vertical_target(&snapshot, line, head, key)?
                }
                _ => head,
            };
            if !extend {
                selected.anchor = target;
            }
            selected.head = target;
        }
        self.rectangle = None;
        self.select(selections)
    }

    fn vertical_target(
        &self,
        snapshot: &Snapshot,
        current_line: LineIndex,
        head: BytePos,
        key: &str,
    ) -> Result<BytePos, AppError> {
        let backward = matches!(key, "up" | "pageup");
        let skip = if matches!(key, "pageup" | "pagedown") {
            self.frame
                .as_ref()
                .map_or(12, |frame| frame.rows.len().saturating_sub(1).max(1))
        } else {
            1
        };
        if let Some(frame) = &self.frame
            && let Some(current) = frame.row_index_for_byte(head)
        {
            let offset = if backward {
                current.checked_sub(skip)
            } else {
                Some(current + skip)
            };
            if let Some(row) = offset.and_then(|index| frame.rows.get(index)) {
                return Ok(row.byte_at(frame.rows[current].x_for_byte(head)));
            }
            if self.style.wrap
                && !backward
                && skip == 1
                && let Some(next_start) = frame.rows[current].next
                && next_start < frame.rows[current].line_end
            {
                let column = scalar_distance(snapshot, frame.rows[current].start, head);
                return Ok(scalar_window_start(
                    snapshot,
                    next_start..frame.rows[current].line_end,
                    column,
                ));
            }
        }
        let next_line = if backward {
            current_line.0.saturating_sub(skip)
        } else {
            current_line
                .0
                .saturating_add(skip)
                .min(snapshot.line_count() - 1)
        };
        // Phase 8-8-6 (B-2): outside the laid-out rows (other carets off screen) the display
        // column is kept (wide characters and tabs counted, never split).
        let column = snapshot.logical_column(head, self.style.tab_width)?;
        Ok(momiji_core::multicursor::byte_at_column(
            snapshot,
            LineIndex(next_line),
            column,
            self.style.tab_width,
        )?)
    }

    pub(super) fn key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.as_str();
        let modifiers = event.keystroke.modifiers;
        // AppKit receives composing events first. Any unhandled composing event
        // must not move or delete the committed document beneath the overlay.
        if self.composing() {
            if key == "escape" {
                let result = self.app.ime_cancel(self.view);
                self.report(result, true, cx);
                cx.stop_propagation();
            }
            return;
        }
        // Phase 8-8-6 (B-1/F-2): Esc cancels a running bulk edit, else returns to a single
        // cursor (the composition, handled above, comes first).
        if key == "escape" && !modifiers.platform && !modifiers.control && !modifiers.alt {
            if self.cancel_bulk_edit(cx) {
                cx.stop_propagation();
                return;
            }
            if self.has_multiple_cursors() {
                let result = self.single_cursor(cx).map(|_| ());
                self.report(result, true, cx);
                cx.stop_propagation();
                return;
            }
        }
        if self.hold_key(key, &modifiers) {
            cx.stop_propagation();
            return;
        }
        // Phase 9-3: Ctrl+Backspace / Ctrl+Delete, as in other Windows editors.
        if let Some(forward) = deletes_word(key, &modifiers) {
            if !self.vi_refuses_text() {
                let result = self.delete(forward, true);
                self.report(result, true, cx);
            }
            cx.stop_propagation();
            return;
        }
        // Phase 8-8-5: ⌘X/C/V/A/Z come only from the keymap (the shell's Cut/Copy/Paste/
        // SelectAll/Undo/Redo bindings), so a key the user moved or removed no longer runs the
        // old command here.
        let action = if modifiers.platform {
            None
        } else if !modifiers.control && !modifiers.alt {
            match key {
                "backspace" => Some(EditorAction::Backspace),
                "delete" => Some(EditorAction::DeleteForward),
                "enter" | "return" => Some(EditorAction::Newline),
                "tab" if !modifiers.shift => Some(EditorAction::Tab),
                _ => None,
            }
        } else {
            None
        };
        if !modifiers.platform
            && !modifiers.control
            && !modifiers.alt
            && key == "tab"
            && modifiers.shift
        {
            let tab_width = self.style.tab_width;
            let res = self
                .dispatch_command(CommandId::Unindent, CommandArgs::TabWidth(tab_width), cx)
                .map(|_| ());
            self.report(res, true, cx);
            cx.stop_propagation();
            return;
        }
        if let Some(action) = action {
            self.action(action, window, cx);
            cx.stop_propagation();
        } else if matches!(
            key,
            "left" | "right" | "up" | "down" | "home" | "end" | "pageup" | "pagedown"
        ) {
            let (key, line_edge, word) = caret_motion(key, &modifiers);
            let result = self.move_selections(key, modifiers.shift, line_edge, word);
            self.report(result, true, cx);
            cx.stop_propagation();
        }
        // Printable keystrokes are delivered through the native input context.
    }

    pub(super) fn mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.comparison_frame_is_stale() {
            cx.notify();
            return;
        }
        // Phase 8-8-2: a press on a scrollbar scrolls only. It keeps the focus where it is
        // (`prevent_default` stops the editor's own focus-on-press), and like the wheel it
        // first commits an IME composition into this document as it stands.
        if let Some((bar, hit)) = self
            .scrollbars
            .filter(|bars| bars.view == self.view && self.comparison_viewport.is_none())
            .and_then(|bars| bars.hit(event.position))
        {
            window.prevent_default();
            cx.stop_propagation();
            if let Err(error) = self.unmark_composition() {
                self.report(Err(error), false, cx);
                return;
            }
            self.scrollbar_press(bar, hit, cx);
            return;
        }
        self.focus.focus(window);
        let commit = self.unmark_composition();
        if commit.is_err() {
            self.report(commit, false, cx);
            return;
        }
        let Some(frame) = &self.frame else {
            return;
        };
        let Some(row) = frame.row_at(event.position.y) else {
            return;
        };
        let byte = row.byte_at(event.position.x);
        let line = row.line;
        let column = Column(row.column_at(event.position.x, frame.cell).min(65_536));
        let mut selections = match self.app.view_state(self.view) {
            Ok(state) => state.selections,
            Err(error) => {
                self.report(Err(error), false, cx);
                return;
            }
        };
        let first = selections
            .first()
            .copied()
            .unwrap_or(Selection::caret(byte));
        self.rectangle = None;
        let result = if event.modifiers.secondary() {
            // Phase 8-8-6 (B-1): ⌘-click on an existing caret / selection removes it; else
            // a caret is added and a drag extends only that new selection.
            if let Some(removed) = self.remove_cursor_at(byte) {
                self.drag = None;
                removed
            } else {
                self.drag = Some(Drag::Additional {
                    anchor: byte,
                    base: selections.clone(),
                });
                selections.push(Selection::caret(byte));
                self.select(selections)
            }
        } else if event.click_count >= 3 {
            self.app
                .snapshot(self.view)
                .and_then(|snapshot| Ok(snapshot.line_selection(line)?))
                .and_then(|selection| {
                    self.drag = Some(Drag::Line(selection.range()));
                    self.select(vec![selection])
                })
        } else if event.click_count == 2 {
            self.app
                .snapshot(self.view)
                .and_then(|snapshot| Ok(momiji_core::ops::word_range_at(&snapshot, byte)?))
                .and_then(|word| {
                    self.drag = Some(Drag::Word(word.clone()));
                    self.select(vec![Selection {
                        anchor: word.start,
                        head: word.end,
                    }])
                })
        } else if event.modifiers.alt {
            self.drag = Some(Drag::Rectangle { line, column });
            self.select(vec![Selection::caret(byte)])
        } else {
            let anchor = if event.modifiers.shift {
                first.anchor
            } else {
                byte
            };
            self.drag = Some(Drag::Linear(anchor));
            self.select(vec![Selection { anchor, head: byte }])
        };
        self.report(result, false, cx);
    }

    /// A right click at `position`, before its menu opens. Inside what is selected (also a
    /// rectangle or one of several selections) nothing changes; elsewhere the caret goes there.
    /// Returns whether the menu may open.
    pub(super) fn context_press(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.comparison_frame_is_stale() || self.composing() {
            return false;
        }
        if self
            .scrollbars
            .filter(|bars| bars.view == self.view)
            .is_some_and(|bars| bars.hit(position).is_some())
        {
            return false;
        }
        let Some(frame) = &self.frame else {
            return false;
        };
        let Some(row) = frame.row_at(position.y) else {
            return false;
        };
        let Ok(state) = self.app.view_state(self.view) else {
            return false;
        };
        let byte = row.byte_at(position.x);
        // A press selects the nearest boundary; what is under the pointer is decided by the cell.
        let on_row = position.y < row.origin.y + frame.height;
        let inside = on_row
            && if let Some(rectangle) = &self.rectangle {
                let columns = &rectangle.columns;
                rectangle.rows.contains(&row.line)
                    && if columns.is_empty() {
                        // One caret in every row.
                        row.column_at(position.x, frame.cell) == columns.start.0
                    } else {
                        let cell = row.column_at(position.x - frame.cell / 2., frame.cell);
                        columns.contains(&Column(cell))
                    }
            } else {
                state.selections.iter().any(|selection| {
                    let range = selection.range();
                    if range.is_empty() {
                        return range.start == byte;
                    }
                    range.start <= row.end
                        && range.end > row.start
                        && (range.start <= row.start || position.x >= row.x_for_byte(range.start))
                        && (range.end > row.end || position.x < row.x_for_byte(range.end))
                })
            };
        self.focus.focus(window);
        self.drag = None;
        if !inside {
            self.rectangle = None;
            let result = self.select(vec![Selection::caret(byte)]);
            self.report(result, false, cx);
        }
        true
    }

    pub(super) fn mouse_drag(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.comparison_frame_is_stale() {
            return;
        }
        let Some(drag) = self.drag.clone() else {
            return;
        };
        if !event.dragging() {
            return;
        }
        let Some(frame) = &self.frame else {
            return;
        };
        let Some(row) = frame.row_at(event.position.y) else {
            return;
        };
        let target = row.byte_at(event.position.x);
        let target_line = row.line;
        let target_col = Column(row.column_at(event.position.x, frame.cell).min(65_536));
        let result = match drag {
            Drag::Linear(anchor) => self.select(vec![Selection {
                anchor,
                head: target,
            }]),
            Drag::Additional { anchor, mut base } => {
                base.push(Selection {
                    anchor,
                    head: target,
                });
                self.select(base)
            }
            Drag::Word(anchor_word) => self
                .app
                .snapshot(self.view)
                .and_then(|snapshot| Ok(momiji_core::ops::word_range_at(&snapshot, target)?))
                .and_then(|cur_word| {
                    let (anchor, head) = if cur_word.start < anchor_word.start {
                        (anchor_word.end, cur_word.start)
                    } else {
                        (anchor_word.start, cur_word.end)
                    };
                    self.select(vec![Selection { anchor, head }])
                }),
            Drag::Line(anchor_line) => self
                .app
                .snapshot(self.view)
                .and_then(|snapshot| Ok(snapshot.line_selection(target_line)?))
                .and_then(|cur_sel| {
                    let cur_line = cur_sel.range();
                    let (anchor, head) = if cur_line.start < anchor_line.start {
                        (anchor_line.end, cur_line.start)
                    } else {
                        (anchor_line.start, cur_line.end)
                    };
                    self.select(vec![Selection { anchor, head }])
                }),
            Drag::Rectangle { line, column } => {
                let target_column = target_col;
                let rectangle = Rectangle {
                    rows: line.min(row.line)..LineIndex(line.max(row.line).0 + 1),
                    columns: column.min(target_column)..column.max(target_column),
                };
                let result = self
                    .app
                    .snapshot(self.view)
                    .and_then(|snapshot| {
                        (rectangle.rows.start.0..rectangle.rows.end.0)
                            .map(|row| {
                                let span = rectangle.row_byte_range(
                                    &snapshot,
                                    LineIndex(row),
                                    self.style.tab_width,
                                )?;
                                Ok(Selection {
                                    anchor: span.start,
                                    head: span.end,
                                })
                            })
                            .collect::<Result<Vec<_>, AppError>>()
                    })
                    .and_then(|selections| self.select(selections));
                if result.is_ok() {
                    self.rectangle = Some(rectangle);
                }
                result
            }
        };
        self.report(result, false, cx);
    }

    pub(super) fn mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.drag = None;
        if self.scrollbar_drag.take().is_some() {
            cx.notify();
        }
    }

    fn scroll(&mut self, event: &ScrollWheelEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if let Err(error) = self.unmark_composition() {
            self.report(Err(error), false, cx);
            return;
        }
        let Some(frame) = &self.frame else {
            return;
        };
        let (row_height, cell) = (frame.height, frame.cell);
        let mut delta = event.delta.pixel_delta(row_height);
        // Trackpad scroll axis lock: prevent slight finger diagonal drift during vertical
        // two-finger scrolling from accumulating unintended horizontal scroll.
        if delta.y.abs() > delta.x.abs() * 1.5 {
            delta.x = px(0.);
            self.scroll_remainder.x = px(0.);
        } else if delta.x.abs() > delta.y.abs() * 1.5 {
            delta.y = px(0.);
            self.scroll_remainder.y = px(0.);
        }
        self.scroll_remainder += delta;
        let vertical = (self.scroll_remainder.y / row_height) as isize;
        let horizontal = (self.scroll_remainder.x / cell) as isize;
        self.scroll_remainder.y -= row_height * vertical as f32;
        self.scroll_remainder.x -= cell * horizontal as f32;
        if vertical == 0 && horizontal == 0 {
            return;
        }
        if !self.style.wrap && horizontal != 0 {
            // Phase 8-8-2: the same limit as the horizontal scrollbar (the line end of the
            // longest visible line just fits), never the document's total length.
            self.scroll_horizontally_by(horizontal.saturating_neg());
        }
        if vertical != 0 {
            self.scroll_vertically_by(vertical);
        }
        self.reveal = false;
        cx.stop_propagation();
        cx.notify();
    }

    /// First and last logical line the view may scroll to (the outline focus range, or
    /// the whole document).
    fn scroll_line_limits(&self, snapshot: &Snapshot) -> (usize, usize) {
        if let Some(focus) = self.effective_focus_range(snapshot) {
            let s = snapshot.byte_to_line(focus.start).unwrap_or(LineIndex(0)).0;
            let e = snapshot
                .byte_to_line(focus.end)
                .unwrap_or(LineIndex(snapshot.line_count().saturating_sub(1)))
                .0;
            (s, e)
        } else {
            (0, snapshot.line_count().saturating_sub(1))
        }
    }

    /// Moves the viewport by `vertical` rows (positive moves towards the document start),
    /// exactly as the wheel does. Only the scroll position changes: selection, caret,
    /// Undo history and dirty state are untouched.
    fn scroll_vertically_by(&mut self, vertical: isize) {
        let Ok(snapshot) = self.app.snapshot(self.view) else {
            return;
        };
        let Ok(state) = self.app.view_state(self.view) else {
            return;
        };
        let Some(frame) = &self.frame else {
            return;
        };
        let focus_opt = self.effective_focus_range(&snapshot);
        let (min_line, max_line) = self.scroll_line_limits(&snapshot);
        let current = snapshot
            .byte_to_line(state.viewport)
            .unwrap_or(LineIndex(min_line));
        let target = if self.style.wrap && vertical < 0 {
            let travelled = vertical.unsigned_abs();
            frame
                .rows
                .get(travelled)
                .map(|row| row.start)
                .or_else(|| frame.rows.last().and_then(|row| row.next))
        } else if self.style.wrap
            && let Ok(body) = snapshot.line_range(current, false)
            && state.viewport > body.start
        {
            let cells = (frame.bounds.size.width / frame.cell).max(1.) as usize;
            let at = scalar_distance(&snapshot, body.start, state.viewport);
            Some(scalar_window_start(
                &snapshot,
                body,
                at.saturating_sub(cells.saturating_mul(vertical.unsigned_abs())),
            ))
        } else {
            None
        };
        let row = LineIndex(
            current
                .0
                .saturating_add_signed(vertical.saturating_neg())
                .clamp(min_line, max_line),
        );
        let at = target.or_else(|| snapshot.line_range(row, false).ok().map(|span| span.start));
        if let Some(mut at) = at {
            if let Some(ref focus) = focus_opt {
                at = clamp_byte_to_range(&snapshot, at, focus);
            }
            self.viewports.entry(self.view).or_default().top = at;
            let _ = self.app.set_viewport(self.view, at);
        }
    }

    /// Moves the horizontal scroll position by `scalars` (positive moves right), within
    /// `0..=max(limit, current)`.
    fn scroll_horizontally_by(&mut self, scalars: isize) {
        let frame = self.frame.take();
        let limit = frame
            .as_ref()
            .map_or(0, |frame| self.horizontal_scroll_limit(frame));
        self.frame = frame;
        let viewport = self.viewports.entry(self.view).or_default();
        let current = viewport.horizontal;
        viewport.horizontal = current
            .saturating_add_signed(scalars)
            .min(limit.max(current));
    }

    /// Phase 8-8-2: horizontal scroll limit of the visible rows (see
    /// `Snapshot::horizontal_scroll_limit`), cached per revision, visible line range,
    /// width and tab width so that horizontal scrolling alone never re-measures.
    fn horizontal_scroll_limit(&mut self, frame: &Frame) -> usize {
        let Ok(snapshot) = self.app.visible_snapshot(self.view) else {
            return 0;
        };
        let (Some(first), Some(last)) = (frame.rows.first(), frame.rows.last()) else {
            return 0;
        };
        // Keep two cells free after the line end for the caret.
        let columns = frame.visible_columns().saturating_sub(2).max(1);
        let key = (
            snapshot.revision(),
            first.line.0,
            last.line.0,
            columns,
            self.style.tab_width,
            self.focus_ranges.get(&self.view).cloned(),
            self.composing(),
        );
        if let Some((cached, limit)) = &self.horizontal_limit_cache
            && *cached == key
        {
            return *limit;
        }
        let mut limit = 0;
        let mut previous = None;
        for row in &frame.rows {
            if previous == Some(row.line) {
                continue;
            }
            previous = Some(row.line);
            if let Ok(line_limit) =
                snapshot.horizontal_scroll_limit(row.line, columns, self.style.tab_width)
            {
                limit = limit.max(line_limit);
            }
        }
        self.horizontal_limit_cache = Some((key, limit));
        limit
    }

    /// Phase 8-8-2: vertical scroll metrics in logical lines, from the view's scroll state.
    fn vertical_metrics(&self, frame: &Frame) -> Metrics {
        let full_rows = frame.full_rows();
        let Ok(snapshot) = self.app.visible_snapshot(self.view) else {
            return Metrics::new(0.0, 0.0, full_rows as f64);
        };
        let Ok(state) = self.app.view_state(self.view) else {
            return Metrics::new(0.0, 0.0, full_rows as f64);
        };
        let (min_line, max_line) = self.scroll_line_limits(&snapshot);
        let top = snap_to_scalar_boundary(&snapshot, state.viewport);
        let top_line = snapshot
            .byte_to_line(top)
            .map_or(min_line, |line| line.0)
            .clamp(min_line, max_line);
        let within = if self.style.wrap
            && let Ok(body) = snapshot.line_range(LineIndex(top_line), false)
            && top > body.start
        {
            let length = scalar_distance(&snapshot, body.start, body.end).max(1);
            (scalar_distance(&snapshot, body.start, top) as f64 / length as f64).min(1.0)
        } else {
            0.0
        };
        let offset = (top_line - min_line) as f64 + within;
        // The same range as the wheel: the last line may be scrolled up to the top, and with
        // wrapping on, into its own wrapped rows. A single line cannot scroll.
        let span = (max_line - min_line) as f64;
        // A single line that wraps beyond the screen still scrolls with the wheel (through
        // its wrapped rows), so it is scrollable here too (review MEDIUM-2).
        let wraps_beyond = within > 0.0 || frame.rows.last().is_some_and(|row| row.next.is_some());
        let max_offset = if self.style.wrap && (span > 0.0 || wraps_beyond) {
            span + 0.999
        } else {
            span
        };
        Metrics::new(offset, max_offset, full_rows as f64)
    }

    /// Phase 8-8-2: moves the viewport to `offset` logical lines (with a fraction inside a
    /// wrapped line) from the first line it may show.
    fn scroll_to_vertical_offset(&mut self, offset: f64) {
        let Ok(snapshot) = self.app.snapshot(self.view) else {
            return;
        };
        let Some(frame) = &self.frame else {
            return;
        };
        let cells = (frame.bounds.size.width / frame.cell).max(1.) as usize;
        let (min_line, max_line) = self.scroll_line_limits(&snapshot);
        let offset = offset.max(0.0);
        let line = (min_line + offset.floor() as usize).min(max_line);
        let within = offset - offset.floor();
        let Ok(body) = snapshot.line_range(LineIndex(line), false) else {
            return;
        };
        let mut at = body.start;
        if self.style.wrap && within > 0.0 {
            let length = scalar_distance(&snapshot, body.start, body.end);
            let skip = ((within * length as f64) as usize / cells) * cells;
            if skip > 0 {
                at = scalar_window_start(&snapshot, body, skip);
            }
        }
        if let Some(focus) = self.effective_focus_range(&snapshot) {
            at = clamp_byte_to_range(&snapshot, at, &focus);
        }
        self.viewports.entry(self.view).or_default().top = at;
        let _ = self.app.set_viewport(self.view, at);
    }

    /// Phase 8-8-2: horizontal metrics (scalars from the line start) when wrapping is off.
    fn horizontal_metrics(&mut self, frame: &Frame) -> Option<Metrics> {
        if self.style.wrap {
            return None;
        }
        let columns = frame.visible_columns();
        let limit = self.horizontal_scroll_limit(frame);
        let current = self
            .viewports
            .get(&self.view)
            .map_or(0, |viewport| viewport.horizontal);
        Some(Metrics::new(
            current as f64,
            limit.max(current) as f64,
            columns as f64,
        ))
    }

    /// Phase 8-8-2: a press on a scrollbar. Never moves focus, the caret or the selection.
    fn scrollbar_press(&mut self, bar: Bar, hit: Option<Hit>, cx: &mut Context<Self>) {
        match hit {
            Some(Hit::Thumb { grab }) => {
                self.scrollbar_drag = Some(ScrollbarDrag {
                    view: self.view,
                    bar,
                    grab,
                });
            }
            Some(direction @ (Hit::Before | Hit::After)) => {
                let towards_end = direction == Hit::After;
                if bar.vertical {
                    let rows = self
                        .frame
                        .as_ref()
                        .map_or(1, |frame| frame.full_rows().saturating_sub(1).max(1));
                    let rows = isize::try_from(rows).unwrap_or(isize::MAX);
                    self.scroll_vertically_by(if towards_end { -rows } else { rows });
                } else {
                    let page = self
                        .frame
                        .as_ref()
                        .map_or(1, |frame| frame.visible_columns().saturating_sub(4).max(1));
                    let page = isize::try_from(page).unwrap_or(isize::MAX);
                    self.scroll_horizontally_by(if towards_end { page } else { -page });
                }
            }
            None => {}
        }
        self.reveal = false;
        cx.notify();
    }

    /// Phase 8-8-2: follows the pointer while a scrollbar thumb is dragged.
    fn scrollbar_drag_to(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(drag) = self.scrollbar_drag else {
            return;
        };
        if drag.view != self.view || self.comparison_viewport.is_some() {
            self.scrollbar_drag = None;
            return;
        }
        let bar = drag.bar;
        let offset = bar
            .metrics
            .offset_for_thumb_start(bar.length(), bar.along(position) - drag.grab);
        if bar.vertical {
            let current = self
                .scrollbars
                .filter(|bars| bars.view == self.view)
                .map_or(f64::NAN, |bars| bars.vertical.metrics.offset);
            if (offset - current).abs() < 1e-9 {
                return;
            }
            self.scroll_to_vertical_offset(offset);
        } else {
            let target = offset.round().max(0.0) as usize;
            let viewport = self.viewports.entry(self.view).or_default();
            if viewport.horizontal == target {
                return;
            }
            viewport.horizontal = target;
        }
        self.reveal = false;
        cx.notify();
    }

    fn selection_geometry(
        &self,
        snapshot: &Snapshot,
    ) -> (Vec<Range<BytePos>>, Vec<BytePos>, Option<Range<BytePos>>) {
        if self.composing()
            && let Ok(ime) = self.app.ime_state(self.view)
        {
            let selected = byte_span(snapshot, ime.selected);
            let mark = ime.marked.and_then(|range| byte_span(snapshot, range));
            let (ranges, carets) = selected.map_or_else(
                || (vec![], vec![]),
                |range| {
                    let head = if ime.selection_reversed {
                        range.start
                    } else {
                        range.end
                    };
                    (vec![range], vec![head])
                },
            );
            return (ranges, carets, mark);
        }
        let selections = self
            .app
            .view_state(self.view)
            .map_or_else(|_| vec![], |state| state.selections);
        let ranges = selections
            .iter()
            .map(|selection| selection.range())
            .collect();
        let carets = selections.iter().map(|selection| selection.head).collect();
        (ranges, carets, None)
    }

    fn comparison_frame_is_stale(&self) -> bool {
        self.frame.as_ref().is_some_and(|frame| {
            frame.is_comparison()
                && self
                    .app
                    .visible_snapshot(self.view)
                    .is_ok_and(|snapshot| snapshot.revision() != frame.revision)
        })
    }

    pub(super) fn take_comparison_frame(&mut self) {
        if let Some(frame) = self.comparison_frames.remove(&self.view) {
            self.frame = Some(frame);
        }
    }

    pub(super) fn take_caret_reveal(&mut self) -> Option<(ViewId, LineIndex)> {
        if !std::mem::take(&mut self.reveal) {
            return None;
        }
        let snapshot = self.app.visible_snapshot(self.view).ok()?;
        let (_, carets, _) = self.selection_geometry(&snapshot);
        Some((self.view, snapshot.byte_to_line(*carets.first()?).ok()?))
    }

    pub(super) fn clear_comparison_frames(&mut self) {
        self.comparison_frames.clear();
        self.comparison_viewport = None;
    }

    fn comparison_style(&self) -> EditorStyle {
        EditorStyle {
            wrap: false,
            show_ruler: false,
            show_line_numbers: true,
            highlight_current_line: false,
            ..self.style.clone()
        }
    }

    fn make_frame(&self, bounds: Bounds<Pixels>, window: &Window) -> Option<Frame> {
        let snapshot = self.app.visible_snapshot(self.view).ok()?;
        if let Some(viewport) = &self.comparison_viewport {
            return Some(Frame::build_comparison(
                &snapshot,
                bounds,
                &self.comparison_style(),
                viewport.horizontal,
                &viewport.rows,
                window,
            ));
        }
        let state = self.app.view_state(self.view).ok()?;
        let mut viewport = self.viewports.get(&self.view).copied().unwrap_or_default();
        viewport.top = state.viewport;
        viewport.top = (0..=4)
            .map(|delta| {
                BytePos(
                    viewport
                        .top
                        .0
                        .min(snapshot.byte_len())
                        .saturating_sub(delta),
                )
            })
            .find(|&position| snapshot.validate_position(position).is_ok())
            .unwrap_or(BytePos(0));
        let file_type = self
            .app
            .file_type(self.view)
            .unwrap_or(momiji_core::FileType::PlainText);
        let focus_range = self.effective_visible_focus_range(&snapshot);
        Some(Frame::build(
            &snapshot,
            viewport,
            bounds,
            &self.style,
            file_type,
            focus_range,
            window,
        ))
    }

    fn reveal_caret(&mut self, frame: &Frame) -> bool {
        let bounds = frame.bounds;
        let Ok(snapshot) = self.app.visible_snapshot(self.view) else {
            return false;
        };
        let (_, carets, _) = self.selection_geometry(&snapshot);
        // Phase 8-8-6 (B-5): scrolling follows the primary caret, except once for a caret or
        // occurrence just added by a multiple-cursor command.
        let Some(caret) = self
            .multi
            .reveal_at
            .take()
            .or_else(|| carets.first().copied())
        else {
            return false;
        };
        let visible = frame.row_index_for_byte(caret).is_some_and(|index| {
            frame.rows[index].x_for_byte(caret) < bounds.right() - px(5.)
                && frame.rows[index].origin.y + frame.height <= bounds.bottom()
        });
        if visible {
            return false;
        }
        let Ok(line) = snapshot.byte_to_line(caret) else {
            return false;
        };
        let Ok(body) = snapshot.line_range(line, false) else {
            return false;
        };
        let horizontal = scalar_distance(&snapshot, body.start, caret);
        let screen_cells = (bounds.size.width / frame.cell).max(24.) as usize;
        let viewport = self.viewports.entry(self.view).or_default();
        let initial_horizontal = viewport.horizontal;
        if !self.style.wrap {
            viewport.horizontal = horizontal.saturating_sub(screen_cells / 2);
        }
        let half_page = frame.rows.len() / 2;
        let origin_line = if self.style.wrap {
            line
        } else {
            LineIndex(line.0.saturating_sub(half_page))
        };
        if self.style.wrap && horizontal > screen_cells {
            viewport.top =
                scalar_window_start(&snapshot, body, horizontal.saturating_sub(screen_cells / 2));
        } else if let Ok(origin) = snapshot.line_range(origin_line, false) {
            viewport.top = origin.start;
        }
        let horizontal_changed = initial_horizontal != viewport.horizontal;
        if self.app.set_viewport(self.view, viewport.top).is_ok() {
            return true;
        }
        self.app
            .snapshot(self.view)
            .ok()
            .and_then(|committed| {
                committed
                    .line_range(LineIndex(line.0.min(committed.line_count() - 1)), false)
                    .ok()
            })
            .is_some_and(|row| self.app.set_viewport(self.view, row.start).is_ok())
            || horizontal_changed
    }
}

impl Editor {
    /// Phase 8-8-2: lays out the scrollbars of `frame` in the strips `text_bounds` left
    /// free inside `bounds`.
    fn layout_scrollbars(
        &mut self,
        frame: &Frame,
        bounds: Bounds<Pixels>,
        text: Bounds<Pixels>,
    ) -> Scrollbars {
        let thickness = px(scrollbar::THICKNESS);
        let vertical = Bar {
            vertical: true,
            track: Bounds::new(
                point(text.right(), bounds.top()),
                size(thickness, text.size.height),
            ),
            metrics: self.vertical_metrics(frame),
        };
        let horizontal = self.horizontal_metrics(frame).map(|metrics| Bar {
            vertical: false,
            track: Bounds::new(
                point(bounds.left(), text.bottom()),
                size(text.size.width, thickness),
            ),
            metrics,
        });
        let corner = horizontal.map(|_| {
            Bounds::new(
                point(text.right(), text.bottom()),
                size(thickness, thickness),
            )
        });
        if self.scrollbar_drag.is_some_and(|drag| {
            drag.view != self.view || (!drag.bar.vertical && horizontal.is_none())
        }) {
            self.scrollbar_drag = None;
        }
        Scrollbars {
            view: self.view,
            vertical,
            horizontal,
            corner,
        }
    }
}

/// Phase 8-8-2: paints the tracks with the theme's scrollbar colours. A track that
/// cannot scroll is painted without a thumb (and fainter), so it reads as disabled.
fn paint_scrollbars(
    bars: &Scrollbars,
    hitboxes: &[Hitbox],
    dragging: Option<bool>,
    window: &mut Window,
) {
    let theme = super::theme::active();
    for hitbox in hitboxes {
        window.set_cursor_style(CursorStyle::Arrow, hitbox);
    }
    for bar in std::iter::once(&bars.vertical).chain(bars.horizontal.as_ref()) {
        let track = if bar.metrics.scrollable() {
            theme.scrollbar
        } else {
            theme.scrollbar.opacity(0.45)
        };
        window.paint_quad(fill(bar.track, track));
        let Some((start, length)) = bar.metrics.thumb(bar.length()) else {
            continue;
        };
        let inset = px(2.);
        let thumb = if bar.vertical {
            Bounds::new(
                point(bar.track.left() + inset, bar.track.top() + px(start)),
                size(bar.track.size.width - inset * 2., px(length)),
            )
        } else {
            Bounds::new(
                point(bar.track.left() + px(start), bar.track.top() + inset),
                size(px(length), bar.track.size.height - inset * 2.),
            )
        };
        let hovered = hitboxes
            .iter()
            .any(|hitbox| hitbox.bounds == bar.track && hitbox.is_hovered(window));
        let active = dragging == Some(bar.vertical) || hovered;
        let color = if active {
            theme.scrollbar_thumb.opacity(1.0)
        } else {
            theme.scrollbar_thumb
        };
        window.paint_quad(fill(thumb, color).corner_radii(px(4.)));
    }
    if let Some(corner) = bars.corner {
        window.paint_quad(fill(corner, theme.scrollbar));
    }
}

fn utf16_range(span: Range<usize>) -> Range<Utf16Pos> {
    Utf16Pos(span.start)..Utf16Pos(span.end)
}

fn byte_span(snapshot: &Snapshot, span: Range<Utf16Pos>) -> Option<Range<BytePos>> {
    Some(snapshot.utf16_to_byte(span.start).ok()?..snapshot.utf16_to_byte(span.end).ok()?)
}

fn snap_to_scalar_boundary(snapshot: &Snapshot, pos: BytePos) -> BytePos {
    let clamped = pos.0.min(snapshot.byte_len());
    (0..=4)
        .map(|d| BytePos(clamped.saturating_sub(d)))
        .find(|&p| snapshot.validate_position(p).is_ok())
        .unwrap_or(BytePos(0))
}

fn clamp_range_to_snapshot(snapshot: &Snapshot, range: Range<BytePos>) -> Range<BytePos> {
    let start = snap_to_scalar_boundary(snapshot, range.start);
    let end = snap_to_scalar_boundary(snapshot, range.end).max(start);
    start..end
}

fn clamp_byte_to_range(snapshot: &Snapshot, pos: BytePos, range: &Range<BytePos>) -> BytePos {
    let clamped = pos.clamp(range.start, range.end);
    snap_to_scalar_boundary(snapshot, clamped).clamp(range.start, range.end)
}

impl EntityInputHandler for Editor {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let result = self.app.ime_text(self.view, utf16_range(range)).ok()?;
        *adjusted = Some(result.actual.start.0..result.actual.end.0);
        Some(result.text)
    }

    fn selected_text_range(
        &mut self,
        ignore_disabled: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let state = self.app.view_state(self.view).ok()?;
        if !ignore_disabled && state.read_only {
            return None;
        }
        if let Ok(ime) = self.app.ime_state(self.view) {
            return Some(UTF16Selection {
                range: ime.selected.start.0..ime.selected.end.0,
                reversed: ime.selection_reversed,
            });
        }
        let snapshot = self.app.snapshot(self.view).ok()?;
        let selected = *state.selections.first()?;
        let range = selected.range();
        Some(UTF16Selection {
            range: snapshot.byte_to_utf16(range.start).ok()?.0
                ..snapshot.byte_to_utf16(range.end).ok()?.0,
            reversed: selected.is_reversed(),
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        let range = self.app.ime_state(self.view).ok()?.marked?;
        Some(range.start.0..range.end.0)
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let result = self.unmark_composition();
        self.report(result, true, cx);
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Phase 8-8-7: Vi NORMAL / VISUAL never inserts text, whatever sends it.
        if self.vi_refuses_text() && !self.composing() {
            return;
        }
        #[cfg(windows)]
        if self.composing() {
            super::win_input::given_by_input_method(true);
        }
        // Phase 9-2: Windows reports the end of a composition as an empty text. After Momiji
        // ended it there is nothing to replace; the selection must not be deleted.
        if cfg!(windows) && text.is_empty() && range.is_none() && !self.composing() {
            return;
        }
        if let Some(held) = &mut self.held_input {
            held.push_str(text);
            let result = self.app.ime_cancel(self.view);
            self.report(result, false, cx);
            return;
        }
        // Phase 8-8-4 B-9: only text typed without an IME composition overwrites; an IME
        // commit (a composition was open) is inserted as usual.
        let typed_directly = !self.composing() && range.is_none();
        let old_len = self
            .app
            .snapshot(self.view)
            .map_or(0, |snap| snap.byte_len());
        let clamped_range = match (range, self.app.visible_snapshot(self.view).ok()) {
            (Some(r), Some(vis)) => {
                if let Some(focus) = self.effective_visible_focus_range(&vis)
                    && let (Ok(fs), Ok(fe)) =
                        (vis.byte_to_utf16(focus.start), vis.byte_to_utf16(focus.end))
                {
                    let s = r.start.clamp(fs.0, fe.0);
                    let e = r.end.clamp(s, fe.0);
                    Some(s..e)
                } else {
                    Some(r)
                }
            }
            (other, _) => other,
        };
        if clamped_range.is_none()
            && let Ok(snap) = self.app.snapshot(self.view)
            && let Some(focus) = self.effective_focus_range(&snap)
            && let Ok(state) = self.app.view_state(self.view)
            && state.selections.iter().any(|s| {
                let r = s.range();
                r.start < focus.start || r.end > focus.end
            })
        {
            let _ = self.select(state.selections);
        }
        let multiple = self
            .app
            .view_state(self.view)
            .is_ok_and(|state| state.selections.len() > 1);
        let empty_focus_guard = if !text.is_empty()
            && let Ok(snap) = self.app.snapshot(self.view)
            && let Some(focus) = self.effective_focus_range(&snap)
            && focus.start == focus.end
        {
            let (need_leading, need_trailing) = self.empty_focus_newline_guards(&snap, &focus);
            if need_leading || need_trailing {
                Some((focus.start, need_leading, need_trailing))
            } else {
                None
            }
        } else {
            None
        };
        let result = if let Some((pos, need_leading, need_trailing)) = empty_focus_guard {
            let nl = self.newline_str();
            let mut payload = String::with_capacity(
                text.len() + nl.len() * (usize::from(need_leading) + usize::from(need_trailing)),
            );
            let leading_len = if need_leading {
                payload.push_str(nl);
                nl.len()
            } else {
                0
            };
            payload.push_str(text);
            if need_trailing && !text.ends_with('\n') && !text.ends_with('\r') {
                payload.push_str(nl);
            }
            let res = self
                .app
                .ime_commit(self.view, clamped_range.map(utf16_range), &payload);
            if res.is_ok() {
                let caret_pos = BytePos(pos.0 + leading_len + text.len());
                let _ = self.app.dispatch(
                    self.view,
                    CommandId::SetSelection,
                    CommandArgs::Selections(vec![Selection::caret(caret_pos)]),
                );
                self.adjust_focus_after_empty_body_insert(pos, leading_len, text.len());
            }
            res
        } else if self.overwrite
            && typed_directly
            && !text.is_empty()
            && self.rectangle.is_none()
            && self
                .app
                .snapshot(self.view)
                .ok()
                .and_then(|snap| self.effective_focus_range(&snap))
                .is_none()
        {
            self.overwrite_input(text)
        } else if let Some(result) = self.commit_multi_composition(text) {
            result
        } else if !self.composing()
            && clamped_range.is_none()
            && (multiple || self.rectangle.is_some())
        {
            self.replace_inner(text)
        } else {
            let res = self
                .app
                .ime_commit(self.view, clamped_range.map(utf16_range), text);
            if res.is_ok() {
                self.adjust_focus_end_after_edit(old_len);
            }
            res
        };
        self.report(result, true, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        #[cfg(windows)]
        super::win_input::given_by_input_method(false);
        // Phase 8-8-7: no composition starts in Vi NORMAL / VISUAL (one already open, which
        // cannot be the case there, would still be updated).
        if self.vi_refuses_text() && !self.composing() {
            return;
        }
        let clamped_range = match (range, self.app.visible_snapshot(self.view).ok()) {
            (Some(r), Some(vis)) => {
                if let Some(focus) = self.effective_visible_focus_range(&vis)
                    && let (Ok(fs), Ok(fe)) =
                        (vis.byte_to_utf16(focus.start), vis.byte_to_utf16(focus.end))
                {
                    let s = r.start.clamp(fs.0, fe.0);
                    let e = r.end.clamp(s, fe.0);
                    Some(s..e)
                } else {
                    Some(r)
                }
            }
            (other, _) => other,
        };
        let result = (|| {
            let state = self.app.view_state(self.view)?;
            if state.selections.len() > 1 || self.rectangle.is_some() {
                if state.read_only {
                    return Err(momiji_core::EditError::ReadOnly.into());
                }
                // Phase 8-8-6 (Stage D, method A): the composition is shown at the primary
                // selection and committed to every selection (`Composition::targets`); a
                // rectangle is kept to be committed as a rectangle (virtual space included).
                // No caret is dropped.
                self.begin_multi_composition(&state);
            }
            if clamped_range.is_none()
                && let Ok(snap) = self.app.snapshot(self.view)
                && let Some(focus) = self.effective_focus_range(&snap)
                && state.selections.iter().any(|s| {
                    let r = s.range();
                    r.start < focus.start || r.end > focus.end
                })
            {
                self.select(state.selections)?;
            }
            self.app.ime_set_marked(
                self.view,
                clamped_range.map(utf16_range),
                text,
                selected.map(utf16_range),
            )
        })();
        self.report(result, true, cx);
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let snapshot = self.app.visible_snapshot(self.view).ok()?;
        let to_byte = |offset: usize| {
            let offset = offset.min(snapshot.utf16_len());
            snapshot.utf16_to_byte(Utf16Pos(offset)).or_else(|error| {
                if error == momiji_core::EditError::NotScalarBoundary {
                    snapshot.utf16_to_byte(Utf16Pos(offset + 1))
                } else {
                    Err(error)
                }
            })
        };
        let span = to_byte(range.start).ok()?..to_byte(range.end).ok()?;
        let mut frame = self.make_frame(bounds, window)?;
        if frame.rect_for_byte(span.start).is_none() && self.reveal && self.reveal_caret(&frame) {
            frame = self.make_frame(bounds, window)?;
        }
        let mut first = frame.rect_for_byte(span.start)?;
        if let Some(last) = frame.rect_for_byte(span.end)
            && first.top() == last.top()
        {
            let left = first.left().min(last.left());
            first.size.width = (first.left() - last.left()).abs().max(px(2.));
            first.origin.x = left;
        }
        Some(first)
    }

    fn character_index_for_point(
        &mut self,
        position: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let snapshot = self.app.visible_snapshot(self.view).ok()?;
        let frame = self.frame.as_ref()?;
        if !frame.bounds.contains(&position) {
            return None;
        }
        let row = frame.row_at(position.y)?;
        Some(snapshot.byte_to_utf16(row.byte_at(position.x)).ok()?.0)
    }
}

impl Focusable for Editor {
    fn focus_handle(&self, _: &GpuiApp) -> FocusHandle {
        self.focus.clone()
    }
}

impl Editor {
    fn ensure_focus_subscription(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.focus_subscription.is_none() {
            self.focus_subscription =
                Some(cx.on_focus_out(&self.focus, window, |editor, _, _, cx| {
                    // Phase 9-2: on Windows, text being composed is entered when another field
                    // or window takes the focus.
                    let result = if cfg!(windows) {
                        editor.unmark_composition()
                    } else {
                        editor.app.ime_cancel(editor.view)
                    };
                    editor.report(result, false, cx);
                }));
        }
    }
}

impl Render for Editor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_focus_subscription(window, cx);
        div()
            .id("momiji-editor")
            .relative()
            .size_full()
            .overflow_hidden()
            .track_focus(&self.focus)
            .key_context("MomijiEditor")
            .cursor(CursorStyle::IBeam)
            .bg(self.style.background)
            .on_key_down(cx.listener(Self::key_down))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_mouse_move(cx.listener(Self::mouse_drag))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::mouse_up))
            .on_scroll_wheel(cx.listener(Self::scroll))
            .child(EditorElement {
                editor: cx.entity(),
                comparison: None,
            })
    }
}

pub(super) fn comparison_element(
    editor: Entity<Editor>,
    view: ViewId,
    viewport: ComparisonViewport,
    active: bool,
) -> impl IntoElement {
    EditorElement {
        editor,
        comparison: Some((view, viewport, active)),
    }
}

struct EditorElement {
    editor: Entity<Editor>,
    comparison: Option<(ViewId, ComparisonViewport, bool)>,
}

impl IntoElement for EditorElement {
    type Element = Self;
    fn into_element(self) -> Self {
        self
    }
}

/// Phase 8-8-2: what `prepaint` hands to `paint`.
struct Prepainted {
    frame: Option<Frame>,
    scrollbars: Option<(Scrollbars, Vec<Hitbox>)>,
}

/// Phase 8-8-2: the text area of a normal editor: the element bounds without the
/// vertical scrollbar on the right and, when wrapping is off, the horizontal one below.
fn text_bounds(bounds: Bounds<Pixels>, wrap: bool) -> Bounds<Pixels> {
    let thickness = px(scrollbar::THICKNESS);
    let mut text = bounds;
    text.size.width = (bounds.size.width - thickness).max(px(1.));
    if !wrap {
        text.size.height = (bounds.size.height - thickness).max(px(1.));
    }
    text
}

impl Element for EditorElement {
    type RequestLayoutState = ();
    type PrepaintState = Prepainted;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut GpuiApp,
    ) -> (LayoutId, ()) {
        let style = Style {
            size: size(relative(1.).into(), relative(1.).into()),
            ..Style::default()
        };
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut GpuiApp,
    ) -> Self::PrepaintState {
        self.editor.update(cx, |editor, cx| {
            if let Some((view, viewport, _)) = &self.comparison {
                editor.ensure_focus_subscription(window, cx);
                let frame = editor.app.visible_snapshot(*view).ok().map(|snapshot| {
                    Frame::build_comparison(
                        &snapshot,
                        bounds,
                        &editor.comparison_style(),
                        viewport.horizontal,
                        &viewport.rows,
                        window,
                    )
                });
                return Prepainted {
                    frame,
                    scrollbars: None,
                };
            }
            let text = text_bounds(bounds, editor.style.wrap);
            let frame = editor.make_frame(text, window).and_then(|frame| {
                if std::mem::take(&mut editor.reveal) && editor.reveal_caret(&frame) {
                    editor.make_frame(text, window)
                } else {
                    Some(frame)
                }
            });
            let Some(frame) = frame else {
                return Prepainted {
                    frame: None,
                    scrollbars: None,
                };
            };
            let scrollbars = editor.layout_scrollbars(&frame, bounds, text);
            let hitboxes = std::iter::once(scrollbars.vertical.track)
                .chain(scrollbars.horizontal.map(|bar| bar.track))
                .chain(scrollbars.corner)
                .map(|track| window.insert_hitbox(track, HitboxBehavior::Normal))
                .collect();
            Prepainted {
                frame: Some(frame),
                scrollbars: Some((scrollbars, hitboxes)),
            }
        })
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        frame: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut GpuiApp,
    ) {
        let editor = self.editor.read(cx);
        let focus = editor.focus.clone();
        let (view, is_active) = self
            .comparison
            .as_ref()
            .map_or((editor.view, true), |(view, _, active)| (*view, *active));
        if is_active && view == editor.view {
            window.handle_input(
                &focus,
                ElementInputHandler::new(bounds, self.editor.clone()),
                cx,
            );
        }
        let scrollbars = frame.scrollbars.take();
        let drag_state = editor.scrollbar_drag;
        if let Some(frame) = frame.frame.take() {
            let geometry = editor.app.visible_snapshot(view).ok().map(|snapshot| {
                let (ranges, carets, mark) = if view == editor.view {
                    editor.selection_geometry(&snapshot)
                } else {
                    let selections = editor
                        .app
                        .view_state(view)
                        .map_or_else(|_| Vec::new(), |state| state.selections);
                    (
                        selections
                            .iter()
                            .map(|selection| selection.range())
                            .collect(),
                        selections.iter().map(|sel| sel.head).collect(),
                        None,
                    )
                };
                let current_line = carets.first().and_then(|&c| snapshot.byte_to_line(c).ok());
                let caret_column = carets
                    .first()
                    .and_then(|&c| snapshot.logical_column(c, editor.style.tab_width).ok())
                    .map(|c| c.0);
                let bracket_pair = carets.first().and_then(|&c| {
                    momiji_core::ops::matching_bracket(&snapshot, c)
                        .ok()
                        .flatten()
                });
                let block_end = (view == editor.view)
                    .then(|| editor.vi_block(&snapshot, &carets))
                    .flatten();
                (
                    ranges,
                    carets,
                    caret_column,
                    mark,
                    current_line,
                    (bracket_pair, block_end),
                )
            });
            let style = if self.comparison.is_some() {
                editor.comparison_style()
            } else {
                editor.style.clone()
            };
            let rectangle = is_active.then(|| editor.rectangle.clone()).flatten();
            let search_matches = if is_active {
                editor.search_matches.clone()
            } else {
                Vec::new()
            };
            let bookmarks = editor.app.bookmarks(view).unwrap_or_default();
            let active = is_active && focus.is_focused(window);
            if let Some((
                ranges,
                carets,
                caret_column,
                mark,
                current_line,
                (bracket_pair, block_end),
            )) = geometry
            {
                frame.paint(
                    Decorations {
                        selection: &ranges,
                        carets: if active || self.comparison.is_some() {
                            &carets
                        } else {
                            &[]
                        },
                        caret_column,
                        mark,
                        rectangle: rectangle.as_ref(),
                        current_line,
                        search_matches: &search_matches,
                        bracket_pair,
                        bookmarks: &bookmarks,
                        block_end,
                    },
                    &style,
                    window,
                    cx,
                );
            }
            if let Some((bars, hitboxes)) = &scrollbars {
                let dragging = drag_state.map(|drag| drag.bar.vertical);
                paint_scrollbars(bars, hitboxes, dragging, window);
            }
            let dragging = drag_state.is_some();
            self.editor.update(cx, |editor, _| match &self.comparison {
                Some((view, viewport, true)) if *view == editor.view => {
                    editor.comparison_viewport = Some(viewport.clone());
                    editor.frame = Some(frame);
                    editor.scrollbars = None;
                }
                Some((view, _, _)) => {
                    editor.comparison_frames.insert(*view, frame);
                }
                None => {
                    editor.clear_comparison_frames();
                    #[cfg(feature = "gui-test")]
                    {
                        let first = frame
                            .rows
                            .first()
                            .map(|row| (row.line, frame.horizontal_col(), row.start));
                        editor.paint_probe = (
                            editor.paint_probe.0 + 1,
                            Some(std::time::Instant::now()),
                            first,
                        );
                    }
                    editor.frame = Some(frame);
                    editor.scrollbars = scrollbars.as_ref().map(|(bars, _)| *bars);
                }
            });
            // Phase 8-8-2: while a thumb is dragged, follow the pointer anywhere in the
            // window (also outside the editor) until the button is released.
            if dragging && self.comparison.is_none() {
                let entity = self.editor.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }
                    entity.update(cx, |editor, cx| {
                        if event.dragging() {
                            editor.scrollbar_drag_to(event.position, cx);
                        } else if editor.scrollbar_drag.take().is_some() {
                            // The button was released where no release event reached us.
                            cx.notify();
                        }
                    });
                });
                let entity = self.editor.clone();
                window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                    if phase == DispatchPhase::Bubble && event.button == MouseButton::Left {
                        entity.update(cx, |editor, cx| {
                            if editor.scrollbar_drag.take().is_some() {
                                cx.notify();
                            }
                        });
                    }
                });
            }
        } else if self.comparison.is_none() {
            // No frame was built: drop the previous hit areas so that a press cannot be
            // taken for a scrollbar operation on stale geometry (review LOW-4).
            self.editor.update(cx, |editor, _| editor.scrollbars = None);
        }
    }
}

/// `Some(forward)` for the Windows keys that delete a word.
fn deletes_word(key: &str, m: &gpui::Modifiers) -> Option<bool> {
    if !cfg!(windows) || !m.control || m.alt || m.shift || m.platform {
        return None;
    }
    match key {
        "backspace" => Some(false),
        "delete" => Some(true),
        _ => None,
    }
}

/// What a caret key means with its modifiers: the key, to the line or document edge, by word.
/// macOS: ⌘ goes to the edge, ⌥ goes by word. Windows: Ctrl+←/→ goes by word, Ctrl+Home/End to
/// the document edge.
fn caret_motion<'a>(key: &'a str, modifiers: &gpui::Modifiers) -> (&'a str, bool, bool) {
    if !cfg!(windows) {
        return (key, modifiers.platform, modifiers.alt);
    }
    match key {
        "home" if modifiers.control => ("up", true, false),
        "end" if modifiers.control => ("down", true, false),
        _ => (key, false, modifiers.control),
    }
}
