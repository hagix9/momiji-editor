// SPDX-License-Identifier: Apache-2.0
//! The menu of a right click in the text. It only shows existing commands: every item runs
//! through `Shell::route` (or the AI panel's own entry), so what the keyboard cannot do the
//! menu cannot do either.

use gpui::{
    AnyElement, Context, InteractiveElement as _, IntoElement, MouseButton, MouseDownEvent,
    ParentElement as _, Pixels, Point, SharedString, StatefulInteractiveElement as _, Styled as _,
    Window, anchored, div, prelude::FluentBuilder as _, px,
};

use super::editor::EditorAction;
use super::{Palette, Shell, function_keys};
use crate::ViewId;
use crate::ai_features::AiFeatureKind;

#[derive(Clone, Copy, Debug)]
pub(super) struct EditorMenu {
    position: Point<Pixels>,
    view: ViewId,
}

/// One line of the menu.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum EditorMenuItem {
    Edit(EditorAction),
    Ai(AiFeatureKind),
}

const EDIT_ITEMS: [(EditorAction, &str, &str, &str); 7] = [
    (EditorAction::Undo, "元に戻す", "Undo", "edit.undo"),
    (EditorAction::Redo, "やり直す", "Redo", "edit.redo"),
    (EditorAction::Cut, "切り取り", "Cut", "edit.cut"),
    (EditorAction::Copy, "コピー", "Copy", "edit.copy"),
    (EditorAction::Paste, "貼り付け", "Paste", "edit.paste"),
    (EditorAction::DeleteForward, "削除", "Delete", ""),
    (
        EditorAction::SelectAll,
        "すべて選択",
        "Select All",
        "edit.select_all",
    ),
];

impl Shell {
    /// A right click in the text. While text is being composed nothing happens: the click
    /// neither commits nor cancels it.
    pub(super) fn open_editor_menu(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.prompting || self.refuse_while_composing(cx) {
            return;
        }
        let opened = self.editor.update(cx, |editor, cx| {
            editor
                .context_press(event.position, window, cx)
                .then_some(editor.view)
        });
        if let Some(view) = opened {
            self.tab_context_menu = None;
            self.outline.context_menu = None;
            self.editor_menu = Some(EditorMenu {
                position: event.position,
                view,
            });
        }
        cx.notify();
    }

    /// The press itself would move the focus before the menu is asked for, and that ends a
    /// composition in another field.
    pub(super) fn keep_composition_on_right_press(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.button == MouseButton::Right && self.any_ime_composing(cx) {
            window.prevent_default();
        }
    }

    /// The preview hides the text and its selection.
    fn text_is_shown(&self) -> bool {
        self.active_view_mode() != super::outline_panel::TabViewMode::MarkdownPreview
    }

    /// The lines of the menu and whether each can run now.
    pub(super) fn editor_menu_items(&self, cx: &gpui::App) -> Vec<(EditorMenuItem, bool)> {
        let editor = self.editor.read(cx);
        let Ok(state) = editor.app.view_state(editor.view) else {
            return Vec::new();
        };
        let editable = self.document_edit_refusal(cx).is_none();
        // A rectangle beyond the ends of its lines holds no text, but it can be copied.
        let selected =
            editor.rectangle_has_width() || state.selections.iter().any(|s| !s.range().is_empty());
        let clipboard = !self.isolated;
        let mut items: Vec<_> = EDIT_ITEMS
            .iter()
            .map(|(action, ..)| {
                let enabled = match action {
                    EditorAction::Undo => editable && state.undo_depth > 0,
                    EditorAction::Redo => editable && state.redo_depth > 0,
                    EditorAction::Cut => editable && selected && clipboard,
                    EditorAction::Copy => selected && clipboard,
                    // The clipboard is not read before the user asks for it.
                    EditorAction::Paste => editable && clipboard,
                    EditorAction::DeleteForward => editable && selected,
                    _ => true,
                };
                (EditorMenuItem::Edit(*action), enabled)
            })
            .collect();
        if self.ai.settings.enabled {
            // The AI features take one continuous range: with a rectangle or several
            // selections they would send something else than what is shown as selected.
            let one_range = selected && state.selections.len() == 1 && !editor.has_rectangle();
            items.extend(AiFeatureKind::ALL.map(|f| (EditorMenuItem::Ai(f), one_range)));
        }
        items
    }

    pub(super) fn run_editor_menu_item(
        &mut self,
        item: EditorMenuItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(menu) = self.editor_menu.take() else {
            return;
        };
        cx.notify();
        // The text or the tab may have changed since the menu was drawn.
        let runs = self.editor.read(cx).view == menu.view
            && self.text_is_shown()
            && self.editor_menu_items(cx).contains(&(item, true));
        self.focus_editor(window, cx);
        if !runs {
            return;
        }
        match item {
            EditorMenuItem::Edit(action) => self.route(action, window, cx),
            EditorMenuItem::Ai(feature) => self.ai_open_feature(feature, window, cx),
        }
    }

    pub(super) fn render_editor_menu(
        &mut self,
        colors: Palette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let menu = self.editor_menu?;
        let editor = self.editor.read(cx);
        // A key that works while the menu is open may show or focus something else.
        if editor.view != menu.view
            || !editor.focus.is_focused(window)
            || !self.text_is_shown()
            || self.any_ime_composing(cx)
        {
            self.editor_menu = None;
            return None;
        }
        let ai_language = self.ai_lang();
        let mut list = div()
            .id("editor-menu")
            .w(px(250.))
            .max_h(window.viewport_size().height - px(8.))
            .overflow_y_scroll()
            .p_1()
            .rounded_md()
            .bg(colors.paper)
            .border_1()
            .border_color(colors.border)
            .shadow_md()
            .text_size(px(12.))
            .text_color(colors.text)
            .flex()
            .flex_col()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation());
        let mut ai_began = false;
        for (item, enabled) in self.editor_menu_items(cx) {
            let (label, keys, line_above) = match item {
                EditorMenuItem::Edit(action) => {
                    let (_, ja, en, id) = EDIT_ITEMS
                        .iter()
                        .find(|(a, ..)| *a == action)
                        .copied()
                        .unwrap_or((action, "", "", ""));
                    let key = if id.is_empty() {
                        Some("delete".to_owned())
                    } else {
                        function_keys::working_key(id, cx)
                    };
                    let above = matches!(action, EditorAction::Cut | EditorAction::SelectAll);
                    let keys = key.map(|k| crate::keymap::display(&k)).unwrap_or_default();
                    (self.t(ja, en), keys, above)
                }
                EditorMenuItem::Ai(feature) => {
                    let first = !std::mem::replace(&mut ai_began, true);
                    (feature.label(ai_language), String::new(), first)
                }
            };
            list = list
                .when(line_above, |d| {
                    d.child(div().flex_none().h(px(1.)).my(px(3.)).bg(colors.border))
                })
                .child(
                    div()
                        .id(SharedString::from(format!("editor-menu-{item:?}")))
                        .flex_none()
                        .flex()
                        .justify_between()
                        .gap_4()
                        .px_2()
                        .py(px(3.))
                        .rounded_sm()
                        .child(label)
                        .child(div().text_color(colors.secondary).child(keys))
                        .map(|d| {
                            if enabled {
                                d.cursor_pointer()
                                    .hover(|s| s.bg(colors.selected))
                                    .on_click(cx.listener(move |s, _, w, cx| {
                                        s.run_editor_menu_item(item, w, cx);
                                    }))
                            } else {
                                d.text_color(colors.secondary).opacity(0.5)
                            }
                        }),
                );
        }
        let close = |s: &mut Self, _: &MouseDownEvent, w: &mut Window, cx: &mut Context<Self>| {
            s.editor_menu = None;
            s.focus_editor(w, cx);
            cx.stop_propagation();
            cx.notify();
        };
        Some(
            div()
                .id("editor-menu-backdrop")
                .absolute()
                .inset_0()
                .occlude()
                .on_mouse_down(MouseButton::Left, cx.listener(close))
                .on_mouse_down(MouseButton::Right, cx.listener(close))
                .child(
                    anchored()
                        .position(menu.position)
                        .snap_to_window_with_margin(px(4.))
                        .child(list),
                )
                .into_any_element(),
        )
    }
}
