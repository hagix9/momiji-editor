// SPDX-License-Identifier: Apache-2.0

//! Single-line GPUI text input with full native IME (`EntityInputHandler`) support (NV-01).
//!
//! Reuses `momiji_app::App` and its verified `ime_*` state machine so search, replace,
//! go-to-line, and Grep input fields share the exact same UTF-16 boundary handling,
//! marked-text overlay, commit, and cancel semantics as the main document editor.

use std::ops::Range;

use gpui::{
    Bounds, ClipboardItem, Context, ElementInputHandler, EntityInputHandler, EventEmitter,
    FocusHandle, Focusable, Hsla, InteractiveElement, IntoElement, KeyDownEvent, MouseButton,
    MouseDownEvent, ParentElement, Pixels, Point, Render, ShapedLine, SharedString, Styled,
    TextRun, UTF16Selection, Window, canvas, div, fill, font, px,
};
use momiji_core::{BytePos, Selection, Utf16Pos, ops};

use crate::{App, CommandArgs, CommandId, Mode, ViewId};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PanelInputEvent {
    Changed,
    Submit,
    Cancel,
    Tab { reverse: bool },
}

pub struct PanelTextInput {
    app: App,
    view: ViewId,
    focus: FocusHandle,
    placeholder: SharedString,
    font_family: SharedString,
    font_size: Pixels,
    text_color: Hsla,
    muted_color: Hsla,
    selection_color: Hsla,
    caret_color: Hsla,
    mark_color: Hsla,
    last_bounds: Option<Bounds<Pixels>>,
    last_shaped: Option<ShapedLine>,
    masked: bool,
}

impl EventEmitter<PanelInputEvent> for PanelTextInput {}

impl Focusable for PanelTextInput {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl PanelTextInput {
    pub fn new(placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        let mut app = App::new();
        let doc = app
            .create_document("")
            .expect("empty single-line document creation cannot fail");
        let view = app
            .add_view(doc, Mode::Text)
            .expect("single-line view creation cannot fail");
        let _ = app.focus(view);
        let tokens = super::theme::active();
        Self {
            app,
            view,
            focus: cx.focus_handle(),
            placeholder: placeholder.into(),
            font_family: SharedString::from(crate::os_words::CODE_FONTS[0]),
            font_size: px(12.5),
            text_color: tokens.text,
            muted_color: tokens.muted,
            selection_color: tokens.selection,
            caret_color: tokens.caret,
            mark_color: tokens.brand,
            last_bounds: None,
            last_shaped: None,
            masked: false,
        }
    }

    /// Masks rendered text with `*` and suppresses clipboard copy/cut (for API key input).
    pub fn set_masked(&mut self, masked: bool) {
        self.masked = masked;
    }

    pub fn text(&self) -> String {
        self.app
            .snapshot(self.view)
            .and_then(|s| Ok(s.text(BytePos(0)..BytePos(s.byte_len()))?))
            .unwrap_or_default()
    }

    pub fn visible_text(&self) -> String {
        self.app
            .visible_snapshot(self.view)
            .and_then(|s| Ok(s.text(BytePos(0)..BytePos(s.byte_len()))?))
            .unwrap_or_default()
    }

    pub fn set_text(&mut self, text: &str, cx: &mut Context<Self>) {
        let clean = strip_newlines(text);
        let _ = self.app.ime_cancel(self.view);
        if let Ok(snap) = self.app.snapshot(self.view) {
            let _ = self.app.dispatch(
                self.view,
                CommandId::SetSelection,
                CommandArgs::Selections(vec![Selection {
                    anchor: BytePos(0),
                    head: BytePos(snap.byte_len()),
                }]),
            );
            let _ = self.app.dispatch(
                self.view,
                CommandId::ReplaceSelection,
                CommandArgs::Text(clean),
            );
        }
        cx.notify();
    }

    pub fn composing(&self) -> bool {
        self.app
            .ime_state(self.view)
            .is_ok_and(|ime| ime.marked.is_some())
    }

    #[cfg(feature = "gui-test")]
    pub fn has_painted_bounds(&self) -> bool {
        self.last_bounds.is_some()
    }

    pub fn select_all_action(&mut self, cx: &mut Context<Self>) {
        if self.composing() {
            return;
        }
        self.select_all(cx);
    }

    pub fn copy_action(&mut self, cx: &mut Context<Self>) {
        if self.masked {
            return;
        }
        if let Ok(snap) = self.app.snapshot(self.view)
            && let Ok(state) = self.app.view_state(self.view)
            && let Some(sel) = state.selections.first()
            && !sel.range().is_empty()
            && let Ok(selected) = snap.text(sel.range())
        {
            crate::native::clipboard::write(cx, ClipboardItem::new_string(selected));
        }
    }

    pub fn cut_action(&mut self, cx: &mut Context<Self>) {
        if self.composing() || self.masked {
            return;
        }
        if let Ok(snap) = self.app.snapshot(self.view)
            && let Ok(state) = self.app.view_state(self.view)
            && let Some(sel) = state.selections.first()
            && !sel.range().is_empty()
            && let Ok(selected) = snap.text(sel.range())
        {
            crate::native::clipboard::write(cx, ClipboardItem::new_string(selected));
            let _ = self.app.dispatch(
                self.view,
                CommandId::ReplaceSelection,
                CommandArgs::Text(String::new()),
            );
            cx.emit(PanelInputEvent::Changed);
            cx.notify();
        }
    }

    pub fn paste_action(&mut self, cx: &mut Context<Self>) {
        if self.composing() {
            return;
        }
        if let Some(clip) = crate::native::clipboard::read(cx).and_then(|c| c.text()) {
            let clean = strip_newlines(&clip);
            let _ = self.app.dispatch(
                self.view,
                CommandId::ReplaceSelection,
                CommandArgs::Text(clean),
            );
            cx.emit(PanelInputEvent::Changed);
            cx.notify();
        }
    }

    pub fn undo_action(&mut self, cx: &mut Context<Self>) {
        if self.composing() {
            return;
        }
        if self
            .app
            .dispatch(self.view, CommandId::Undo, CommandArgs::None)
            .is_ok()
        {
            cx.emit(PanelInputEvent::Changed);
            cx.notify();
        }
    }

    pub fn redo_action(&mut self, cx: &mut Context<Self>) {
        if self.composing() {
            return;
        }
        if self
            .app
            .dispatch(self.view, CommandId::Redo, CommandArgs::None)
            .is_ok()
        {
            cx.emit(PanelInputEvent::Changed);
            cx.notify();
        }
    }

    fn select_all(&mut self, cx: &mut Context<Self>) {
        if let Ok(snap) = self.app.snapshot(self.view) {
            let _ = self.app.dispatch(
                self.view,
                CommandId::SetSelection,
                CommandArgs::Selections(vec![Selection {
                    anchor: BytePos(0),
                    head: BytePos(snap.byte_len()),
                }]),
            );
            cx.notify();
        }
    }

    fn move_caret(&mut self, dir: &str, shift: bool, cx: &mut Context<Self>) {
        let Ok(snap) = self.app.snapshot(self.view) else {
            return;
        };
        let Ok(state) = self.app.view_state(self.view) else {
            return;
        };
        let sel = state
            .selections
            .first()
            .copied()
            .unwrap_or(Selection::caret(BytePos(0)));
        let text = snap
            .text(BytePos(0)..BytePos(snap.byte_len()))
            .unwrap_or_default();
        let next_head = match dir {
            "left" => {
                if !shift && !sel.range().is_empty() {
                    sel.range().start
                } else {
                    prev_char_boundary(&text, sel.head)
                }
            }
            "right" => {
                if !shift && !sel.range().is_empty() {
                    sel.range().end
                } else {
                    next_char_boundary(&text, sel.head)
                }
            }
            "word-left" => ops::previous_word_boundary(&snap, sel.head).unwrap_or(sel.head),
            "word-right" => ops::next_word_boundary(&snap, sel.head).unwrap_or(sel.head),
            "home" => BytePos(0),
            "end" => BytePos(text.len()),
            _ => sel.head,
        };
        let next = if shift {
            Selection {
                anchor: sel.anchor,
                head: next_head,
            }
        } else {
            Selection::caret(next_head)
        };
        let _ = self.app.dispatch(
            self.view,
            CommandId::SetSelection,
            CommandArgs::Selections(vec![next]),
        );
        cx.notify();
    }

    fn delete_char(&mut self, forward: bool, word: bool, cx: &mut Context<Self>) {
        let Ok(snap) = self.app.snapshot(self.view) else {
            return;
        };
        let Ok(state) = self.app.view_state(self.view) else {
            return;
        };
        let sel = state
            .selections
            .first()
            .copied()
            .unwrap_or(Selection::caret(BytePos(0)));
        if sel.range().is_empty() {
            let text = snap
                .text(BytePos(0)..BytePos(snap.byte_len()))
                .unwrap_or_default();
            let target = if forward {
                let end = if word {
                    ops::next_word_boundary(&snap, sel.head).unwrap_or(sel.head)
                } else {
                    next_char_boundary(&text, sel.head)
                };
                if end == sel.head {
                    return;
                }
                Selection {
                    anchor: sel.head,
                    head: end,
                }
            } else {
                let start = if word {
                    ops::previous_word_boundary(&snap, sel.head).unwrap_or(sel.head)
                } else {
                    prev_char_boundary(&text, sel.head)
                };
                if start == sel.head {
                    return;
                }
                Selection {
                    anchor: start,
                    head: sel.head,
                }
            };
            let _ = self.app.dispatch(
                self.view,
                CommandId::SetSelection,
                CommandArgs::Selections(vec![target]),
            );
        }
        let _ = self.app.dispatch(
            self.view,
            CommandId::ReplaceSelection,
            CommandArgs::Text(String::new()),
        );
        cx.emit(PanelInputEvent::Changed);
        cx.notify();
    }

    fn key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;

        // While IME composition is active, let AppKit handle keys except Escape cancel.
        if self.composing() {
            if key == "escape" {
                let _ = self.app.ime_cancel(self.view);
                cx.stop_propagation();
                cx.notify();
            }
            return;
        }

        // Windows: Ctrl+Alt is AltGr, which types characters.
        if mods.platform || (cfg!(windows) && mods.control && !mods.alt) {
            match key {
                "backspace" | "delete" if cfg!(windows) && !mods.shift => {
                    self.delete_char(key == "delete", true, cx);
                    cx.stop_propagation();
                }
                "left" | "right" | "home" | "end" if cfg!(windows) => {
                    let to = match key {
                        "left" => "word-left",
                        "right" => "word-right",
                        edge => edge,
                    };
                    self.move_caret(to, mods.shift, cx);
                    cx.stop_propagation();
                }
                "y" if cfg!(windows) => {
                    self.redo_action(cx);
                    cx.stop_propagation();
                }
                "a" => {
                    self.select_all_action(cx);
                    cx.stop_propagation();
                }
                "c" => {
                    self.copy_action(cx);
                    cx.stop_propagation();
                }
                "x" => {
                    self.cut_action(cx);
                    cx.stop_propagation();
                }
                "v" => {
                    self.paste_action(cx);
                    cx.stop_propagation();
                }
                "z" if mods.shift => {
                    self.redo_action(cx);
                    cx.stop_propagation();
                }
                "z" => {
                    self.undo_action(cx);
                    cx.stop_propagation();
                }
                _ => {}
            }
            return;
        }

        match key {
            "enter" | "return" => {
                cx.emit(PanelInputEvent::Submit);
                cx.stop_propagation();
            }
            "escape" => {
                cx.emit(PanelInputEvent::Cancel);
                cx.stop_propagation();
            }
            "tab" => {
                cx.emit(PanelInputEvent::Tab {
                    reverse: mods.shift,
                });
                cx.stop_propagation();
            }
            "backspace" => {
                self.delete_char(false, false, cx);
                cx.stop_propagation();
            }
            "delete" => {
                self.delete_char(true, false, cx);
                cx.stop_propagation();
            }
            "left" | "right" | "home" | "end" => {
                self.move_caret(key, mods.shift, cx);
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    /// Ends a composition with the text it shows.
    pub fn finish_composition(&mut self, cx: &mut Context<Self>) {
        if self.composing() {
            let _ = self.app.ime_unmark(self.view);
            cx.emit(PanelInputEvent::Changed);
            cx.notify();
        }
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.focus.focus(window);
        let _ = self.app.ime_unmark(self.view);
        if let (Some(bounds), Some(shaped)) = (self.last_bounds, &self.last_shaped) {
            let local_x = (event.position.x - bounds.origin.x - px(4.)).max(px(0.));
            let idx = shaped.closest_index_for_x(local_x);
            let _ = self.app.dispatch(
                self.view,
                CommandId::SetSelection,
                CommandArgs::Selections(vec![Selection::caret(BytePos(idx))]),
            );
        }
        cx.stop_propagation();
        cx.notify();
    }
}

fn strip_newlines(s: &str) -> String {
    s.chars().filter(|c| *c != '\n' && *c != '\r').collect()
}

fn prev_char_boundary(text: &str, pos: BytePos) -> BytePos {
    let mut i = pos.0.min(text.len());
    if i == 0 {
        return BytePos(0);
    }
    i -= 1;
    while i > 0 && !text.is_char_boundary(i) {
        i -= 1;
    }
    BytePos(i)
}

fn next_char_boundary(text: &str, pos: BytePos) -> BytePos {
    let mut i = pos.0.min(text.len());
    if i >= text.len() {
        return BytePos(text.len());
    }
    i += 1;
    while i < text.len() && !text.is_char_boundary(i) {
        i += 1;
    }
    BytePos(i)
}

fn utf16_range(span: Range<usize>) -> Range<Utf16Pos> {
    Utf16Pos(span.start)..Utf16Pos(span.end)
}

impl EntityInputHandler for PanelTextInput {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let res = self.app.ime_text(self.view, utf16_range(range)).ok()?;
        *adjusted = Some(res.actual.start.0..res.actual.end.0);
        Some(res.text)
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        if let Ok(ime) = self.app.ime_state(self.view) {
            return Some(UTF16Selection {
                range: ime.selected.start.0..ime.selected.end.0,
                reversed: ime.selection_reversed,
            });
        }
        let state = self.app.view_state(self.view).ok()?;
        let snap = self.app.snapshot(self.view).ok()?;
        let sel = *state.selections.first()?;
        let r = sel.range();
        Some(UTF16Selection {
            range: snap.byte_to_utf16(r.start).ok()?.0..snap.byte_to_utf16(r.end).ok()?.0,
            reversed: sel.is_reversed(),
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        let range = self.app.ime_state(self.view).ok()?.marked?;
        Some(range.start.0..range.end.0)
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let _ = self.app.ime_unmark(self.view);
        cx.emit(PanelInputEvent::Changed);
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        #[cfg(windows)]
        if self.composing() {
            super::win_input::given_by_input_method(true);
        }
        // Phase 9-2: as in the editor, the end of a composition that Momiji ended already.
        if cfg!(windows) && text.is_empty() && range.is_none() && !self.composing() {
            return;
        }
        let clean = strip_newlines(text);
        let _ = self
            .app
            .ime_commit(self.view, range.map(utf16_range), &clean);
        cx.emit(PanelInputEvent::Changed);
        cx.notify();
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
        let clean = strip_newlines(text);
        let _ = self.app.ime_set_marked(
            self.view,
            range.map(utf16_range),
            &clean,
            selected.map(utf16_range),
        );
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let snap = self.app.visible_snapshot(self.view).ok()?;
        let start_b = snap
            .utf16_to_byte(Utf16Pos(range.start.min(snap.utf16_len())))
            .ok()?
            .0;
        let end_b = snap
            .utf16_to_byte(Utf16Pos(range.end.min(snap.utf16_len())))
            .ok()?
            .0;
        let (x0, x1) = if let Some(shaped) = &self.last_shaped {
            (
                shaped.x_for_index(start_b),
                shaped
                    .x_for_index(end_b)
                    .max(shaped.x_for_index(start_b) + px(2.)),
            )
        } else {
            (px(0.), px(2.))
        };
        Some(Bounds {
            origin: Point::new(bounds.origin.x + px(4.) + x0, bounds.origin.y + px(2.)),
            size: gpui::size(
                (x1 - x0).max(px(2.)),
                (bounds.size.height - px(4.)).max(px(14.)),
            ),
        })
    }

    fn character_index_for_point(
        &mut self,
        position: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let bounds = self.last_bounds?;
        let shaped = self.last_shaped.as_ref()?;
        let local_x = (position.x - bounds.origin.x - px(4.)).max(px(0.));
        let byte = shaped.closest_index_for_x(local_x);
        let snap = self.app.visible_snapshot(self.view).ok()?;
        Some(snap.byte_to_utf16(BytePos(byte)).ok()?.0)
    }
}

impl PanelTextInput {
    /// Re-reads the active theme tokens. Called by `render` and by the
    /// acceptance harness so existing inputs follow a live theme switch.
    pub(super) fn sync_theme(&mut self) {
        let tokens = super::theme::active();
        self.text_color = tokens.text;
        self.muted_color = tokens.muted;
        self.selection_color = tokens.selection;
        self.caret_color = tokens.caret;
        self.mark_color = tokens.brand;
    }

    /// Test hook: colours the renderer is currently using for this input.
    #[cfg(feature = "gui-test")]
    pub(super) fn theme_colors(&self) -> (Hsla, Hsla, Hsla, Hsla, Hsla) {
        (
            self.text_color,
            self.muted_color,
            self.selection_color,
            self.caret_color,
            self.mark_color,
        )
    }
}

impl Render for PanelTextInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity().clone();
        let focus = self.focus.clone();
        let focused = focus.is_focused(window);
        // Phase 9-2: on Windows, text being composed is entered when another field takes the focus
        // (the input method would go on composing it there).
        if cfg!(windows) && !focused && window.is_window_active() {
            self.finish_composition(cx);
        }
        self.sync_theme();
        let tokens = super::theme::active();
        let visible = self.visible_text();
        let is_empty = visible.is_empty();
        let display_text: SharedString = if is_empty {
            self.placeholder.clone()
        } else if self.masked {
            "*".repeat(visible.len()).into()
        } else {
            visible.clone().into()
        };
        let text_font = font(self.font_family.clone());
        let font_size = self.font_size;
        let text_color = if is_empty {
            self.muted_color
        } else {
            self.text_color
        };
        let selection_color = self.selection_color;
        let caret_color = self.caret_color;
        let mark_color = self.mark_color;

        let (sel_range, mark_range, caret_byte) =
            if let Ok(snap) = self.app.visible_snapshot(self.view) {
                if let Ok(ime) = self.app.ime_state(self.view) {
                    let s0 = snap
                        .utf16_to_byte(ime.selected.start)
                        .map(|b| b.0)
                        .unwrap_or(0);
                    let s1 = snap
                        .utf16_to_byte(ime.selected.end)
                        .map(|b| b.0)
                        .unwrap_or(s0);
                    let mark = ime.marked.and_then(|m| {
                        let m0 = snap.utf16_to_byte(m.start).ok()?.0;
                        let m1 = snap.utf16_to_byte(m.end).ok()?.0;
                        Some(m0..m1)
                    });
                    let head = if ime.selection_reversed { s0 } else { s1 };
                    (Some(s0..s1), mark, head)
                } else if let Ok(state) = self.app.view_state(self.view) {
                    let sel = state
                        .selections
                        .first()
                        .copied()
                        .unwrap_or(Selection::caret(BytePos(0)));
                    let r = sel.range();
                    (Some(r.start.0..r.end.0), None, sel.head.0)
                } else {
                    (None, None, 0)
                }
            } else {
                (None, None, 0)
            };

        let border_color = if focused { tokens.focus } else { tokens.border };

        let entity_paint = entity.clone();
        div()
            .track_focus(&self.focus)
            .key_context(super::TEXT_INPUT_CONTEXT)
            .on_key_down(cx.listener(Self::key_down))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .w_full()
            .h(px(24.))
            .bg(tokens.input_bg)
            .border_1()
            .border_color(border_color)
            .rounded(px(4.))
            .overflow_hidden()
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let run = TextRun {
                            len: display_text.len(),
                            font: text_font.clone(),
                            color: text_color,
                            background_color: None,
                            underline: None,
                            strikethrough: None,
                        };
                        let shaped = window.text_system().shape_line(
                            display_text.clone(),
                            font_size,
                            &[run],
                            None,
                        );
                        entity.update(cx, |this, _| {
                            this.last_bounds = Some(bounds);
                            this.last_shaped = if is_empty { None } else { Some(shaped.clone()) };
                        });
                        shaped
                    },
                    move |bounds, shaped, window, cx| {
                        // GPUI requires registering input handlers during the paint phase (not prepaint).
                        window.handle_input(
                            &focus,
                            ElementInputHandler::new(bounds, entity_paint.clone()),
                            cx,
                        );
                        let pad_x = px(4.);
                        let text_y = bounds.origin.y + px(4.);
                        if !is_empty
                            && let Some(ref sr) = sel_range
                            && sr.start < sr.end
                        {
                            let x0 = shaped.x_for_index(sr.start);
                            let x1 = shaped.x_for_index(sr.end);
                            window.paint_quad(fill(
                                Bounds {
                                    origin: Point::new(
                                        bounds.origin.x + pad_x + x0,
                                        bounds.origin.y + px(3.),
                                    ),
                                    size: gpui::size(
                                        (x1 - x0).max(px(2.)),
                                        bounds.size.height - px(6.),
                                    ),
                                },
                                selection_color,
                            ));
                        }
                        let _ = shaped.paint(
                            Point::new(bounds.origin.x + pad_x, text_y),
                            px(16.),
                            window,
                            cx,
                        );
                        if !is_empty
                            && let Some(ref mr) = mark_range
                            && mr.start < mr.end
                        {
                            let x0 = shaped.x_for_index(mr.start);
                            let x1 = shaped.x_for_index(mr.end);
                            window.paint_quad(fill(
                                Bounds {
                                    origin: Point::new(
                                        bounds.origin.x + pad_x + x0,
                                        bounds.origin.y + bounds.size.height - px(4.),
                                    ),
                                    size: gpui::size((x1 - x0).max(px(2.)), px(1.5)),
                                },
                                mark_color,
                            ));
                        }
                        if focused {
                            let cx_pos = if is_empty {
                                px(0.)
                            } else {
                                shaped.x_for_index(caret_byte)
                            };
                            window.paint_quad(fill(
                                Bounds {
                                    origin: Point::new(
                                        bounds.origin.x + pad_x + cx_pos,
                                        bounds.origin.y + px(4.),
                                    ),
                                    size: gpui::size(px(1.5), bounds.size.height - px(8.)),
                                },
                                caret_color,
                            ));
                        }
                    },
                )
                .size_full(),
            )
    }
}
