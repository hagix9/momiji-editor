//! Phase 8-8-5 (Stage E): the key binding screen of the settings panel.
//!
//! A user who knows nothing about command ids or the settings file can list and search the
//! commands (Japanese / English), see the current and default keys and where each applies, set a
//! key by pressing it, remove it, and restore one command or all of them. A conflict is shown
//! (the key, the command that has it, its scope and what changes) and is resolved only by the
//! user's explicit choice. Every change takes effect at once (`function_keys::apply_keymap`,
//! menus reinstalled) and is saved in the user settings (`keys.<id>`).

use gpui::{Entity, FocusHandle, KeystrokeEvent, SharedString, Subscription, div, px};

use crate::keymap::{AssignError, KeyCommand, KeyConflict, Keymap};

use super::panels::panel_btn;
use super::text_input::{PanelInputEvent, PanelTextInput};
use super::*;

/// A change waiting for the user's choice because of a conflict.
#[derive(Clone)]
pub(super) enum PendingKeyChange {
    Assign {
        id: &'static str,
        key: String,
        conflicts: Vec<KeyConflict>,
    },
    Reset {
        id: &'static str,
        conflicts: Vec<KeyConflict>,
    },
}

#[derive(Default)]
pub(super) struct KeymapPanel {
    pub(super) open: bool,
    pub(super) search: Option<Entity<PanelTextInput>>,
    /// The command waiting for its new key.
    pub(super) capturing: Option<&'static str>,
    pub(super) capture_focus: Option<FocusHandle>,
    pub(super) capture_sub: Option<Subscription>,
    pub(super) pending: Option<PendingKeyChange>,
    pub(super) confirm_reset_all: bool,
    pub(super) message: Option<SharedString>,
}

impl Shell {
    fn ja(&self) -> bool {
        self.language == Language::Japanese
    }

    pub(super) fn toggle_keymap_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let panel = &mut self.keymap_panel;
        panel.open = !panel.open;
        panel.pending = None;
        panel.confirm_reset_all = false;
        panel.message = None;
        self.cancel_key_capture_in(window, cx);
        if self.keymap_panel.open && self.keymap_panel.search.is_none() {
            let input = cx.new(|cx| {
                PanelTextInput::new("コマンド名・キーで検索 / Search commands or keys", cx)
            });
            self.keymap_search_sub =
                Some(cx.subscribe(&input, |_, _, _: &PanelInputEvent, cx| cx.notify()));
            self.keymap_panel.search = Some(input);
        }
        if self.keymap_panel.open
            && let Some(input) = &self.keymap_panel.search
        {
            input.read(cx).focus_handle(cx).focus(window);
        }
        cx.notify();
    }

    pub(super) fn cancel_key_capture(&mut self) {
        self.keymap_panel.capturing = None;
        self.keymap_panel.capture_sub = None;
    }

    /// Ends a capture from a button or by closing the panel: when the capture or the search box
    /// still holds the focus (it is about to disappear), the focus moves to the search box if
    /// the panel stays open, otherwise to the document (review cycle 2, LOW-2). A focus left on
    /// a removed element would leave no menu item or key binding reachable until a click
    /// (real GUI acceptance, P8-8-5-candidate).
    pub(super) fn cancel_key_capture_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let held = self
            .keymap_panel
            .capture_focus
            .as_ref()
            .is_some_and(|f| f.is_focused(window))
            || self
                .keymap_panel
                .search
                .as_ref()
                .is_some_and(|input| input.read(cx).focus_handle(cx).is_focused(window));
        self.cancel_key_capture();
        if held {
            match &self.keymap_panel.search {
                Some(input) if self.keymap_panel.open && self.panels.show_settings => {
                    input.read(cx).focus_handle(cx).focus(window)
                }
                _ => {
                    let focus = self.editor.read(cx).focus.clone();
                    window.focus(&focus);
                }
            }
        }
    }

    /// Waits for the next keystroke for `id`. The keystroke is taken before any key binding or
    /// text field (it never runs a command or types text); Esc alone cancels.
    fn start_key_capture(&mut self, id: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        self.keymap_panel.pending = None;
        self.keymap_panel.confirm_reset_all = false;
        self.keymap_panel.message = None;
        self.keymap_panel.capturing = Some(id);
        // A focus without a text input handler, so an input method does not take the keystroke.
        let focus = self
            .keymap_panel
            .capture_focus
            .get_or_insert_with(|| cx.focus_handle())
            .clone();
        focus.focus(window);
        let weak = cx.entity().downgrade();
        self.keymap_panel.capture_sub = Some(cx.intercept_keystrokes(
            move |event: &KeystrokeEvent, window: &mut Window, cx: &mut gpui::App| {
                let key = event.keystroke.key.as_str();
                if matches!(
                    key,
                    "shift" | "control" | "alt" | "platform" | "function" | "capslock" | ""
                ) {
                    return;
                }
                let keystroke = event.keystroke.unparse();
                let taken = weak
                    .update(cx, |shell, cx| {
                        shell.captured_keystroke(&keystroke, window, cx)
                    })
                    .unwrap_or(false);
                if taken {
                    cx.stop_propagation();
                }
            },
        ));
        cx.notify();
    }

    /// Handles a keystroke while capturing; false when no capture is active (the keystroke
    /// then goes on as usual and the stale interceptor is removed).
    fn captured_keystroke(
        &mut self,
        keystroke: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(id) = self.keymap_panel.capturing else {
            return false;
        };
        // The interceptor sees every keystroke of the application: a capture whose panel was
        // closed, or whose focus moved away (a click into the document, another window), ends
        // without taking the keystroke, which then works as usual.
        let focused = self
            .keymap_panel
            .capture_focus
            .as_ref()
            .is_some_and(|f| f.is_focused(window));
        if !self.panels.show_settings || !self.keymap_panel.open || !focused {
            self.keymap_panel.capturing = None;
            cx.defer_in(window, |s, _, _| s.keymap_panel.capture_sub = None);
            cx.notify();
            return false;
        }
        self.keymap_panel.capturing = None;
        cx.defer_in(window, |s, _, _| s.keymap_panel.capture_sub = None);
        // The focus goes to the key binding search box, which is shown (the panel is open);
        // never to a field that may have been closed meanwhile (review cycle 2, LOW-1).
        if let Some(input) = &self.keymap_panel.search {
            input.read(cx).focus_handle(cx).focus(window);
        }
        if keystroke == "escape" {
            cx.notify();
            return true;
        }
        match crate::keymap::canonical(keystroke) {
            Some(key) => self.change_key(
                PendingKeyChange::Assign {
                    id,
                    key,
                    conflicts: Vec::new(),
                },
                false,
                cx,
            ),
            None => {
                self.keymap_panel.message = Some(
                    self.t(
                        "このキーは割り当てに使えません",
                        "This key cannot be assigned",
                    )
                    .into(),
                );
                cx.notify();
            }
        }
        true
    }

    /// Applies a change to a copy of the keymap; a conflict without `replace` is kept for the
    /// user to decide and nothing changes.
    fn change_key(&mut self, change: PendingKeyChange, replace: bool, cx: &mut Context<Self>) {
        let ja = self.ja();
        let mut keymap = super::function_keys::active_keymap(cx).clone();
        let result = match &change {
            PendingKeyChange::Assign { id, key, .. } => keymap.assign(id, key, replace),
            PendingKeyChange::Reset { id, .. } => keymap.reset(id, replace),
        };
        self.keymap_panel.pending = None;
        match result {
            Ok(()) => self.commit_keymap(keymap, cx),
            Err(AssignError::Conflict(conflicts)) => {
                self.keymap_panel.pending = Some(match change {
                    PendingKeyChange::Assign { id, key, .. } => {
                        PendingKeyChange::Assign { id, key, conflicts }
                    }
                    PendingKeyChange::Reset { id, .. } => PendingKeyChange::Reset { id, conflicts },
                });
            }
            Err(AssignError::Reserved(reason)) => {
                self.keymap_panel.message = Some(reason.message(ja).into());
            }
            Err(AssignError::Fixed) => {
                self.keymap_panel.message = Some(
                    self.t(
                        "このコマンドのキーは変更できません",
                        "This command's key cannot be changed",
                    )
                    .into(),
                );
            }
            Err(AssignError::InvalidKey | AssignError::UnknownCommand) => {
                self.keymap_panel.message = Some(
                    self.t(
                        "このキーは割り当てに使えません",
                        "This key cannot be assigned",
                    )
                    .into(),
                );
            }
        }
        cx.notify();
    }

    /// Makes `keymap` effective now (bindings, menus, function key bar) and saves it.
    pub(super) fn commit_keymap(&mut self, keymap: Keymap, cx: &mut Context<Self>) {
        keymap.write_settings(self.user_settings_layer.entries_mut());
        super::function_keys::apply_keymap(cx, keymap);
        install_menus_with_ai(cx, self.language, self.ai.settings.enabled);
        self.keymap_panel.message = Some(
            self.t(
                "キー割り当てを変更しました（すぐに有効です）",
                "Key binding changed (in effect now)",
            )
            .into(),
        );
        // Off the GUI thread: a synced settings write can take 20–130 ms (formal performance
        // run of Phase 8-8-5).
        self.save_user_settings_in_background(cx);
        cx.notify();
    }

    fn keys_text(&self, keys: &mut dyn Iterator<Item = String>) -> String {
        let text = keys.collect::<Vec<_>>().join("  ");
        if text.is_empty() {
            self.t("（なし）", "(none)").to_owned()
        } else {
            text
        }
    }

    fn conflict_text(&self, key: &str, conflicts: &[KeyConflict]) -> String {
        let ja = self.ja();
        let names = conflicts
            .iter()
            .map(|c| {
                format!(
                    "{}（{}）",
                    if ja { c.other.ja } else { c.other.en },
                    c.other.scope.label(ja)
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        let key = crate::keymap::display(key);
        if ja {
            format!(
                "{key} は {names} に割り当て済みです。置き換えると、そのコマンドから {key} が外れます。"
            )
        } else {
            format!("{key} is already used by {names}. Replacing removes {key} from that command.")
        }
    }

    fn render_keymap_row(
        &self,
        command: &'static KeyCommand,
        keymap: &Keymap,
        colors: Palette,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let ja = self.ja();
        let current = self.keys_text(
            &mut keymap
                .keys(command.id)
                .iter()
                .map(|k| super::function_keys::display_working(k, ja)),
        );
        let default =
            self.keys_text(&mut command.defaults().iter().map(|k| crate::keymap::display(k)));
        let changed = !keymap.is_default(command.id);
        let capturing = self.keymap_panel.capturing == Some(command.id);
        let id = command.id;
        let mut row = div()
            .flex()
            .items_center()
            .gap(px(6.))
            .py(px(1.))
            .child(
                div()
                    .w(px(190.))
                    .flex_shrink_0()
                    .overflow_hidden()
                    .child(if ja { command.ja } else { command.en }),
            )
            .child(
                div()
                    .w(px(64.))
                    .flex_shrink_0()
                    .text_color(colors.secondary)
                    .child(command.category.label(ja)),
            )
            .child(
                div()
                    .w(px(150.))
                    .flex_shrink_0()
                    .text_color(colors.secondary)
                    .overflow_hidden()
                    .child(command.scope.label(ja)),
            )
            .child(
                div()
                    .w(px(130.))
                    .flex_shrink_0()
                    .overflow_hidden()
                    .when_some(
                        capturing
                            .then(|| self.keymap_panel.capture_focus.clone())
                            .flatten(),
                        |el, focus| el.track_focus(&focus),
                    )
                    .child(if capturing {
                        SharedString::from(self.t(
                            "キーを押してください（Esc で取り消し）",
                            "Press a key (Esc cancels)",
                        ))
                    } else if changed {
                        SharedString::from(format!("{current} *"))
                    } else {
                        SharedString::from(current)
                    }),
            )
            .child(
                div()
                    .w(px(110.))
                    .flex_shrink_0()
                    .text_color(colors.secondary)
                    .overflow_hidden()
                    .child(SharedString::from(format!(
                        "{}{default}",
                        self.t("既定: ", "Default: ")
                    ))),
            );
        if command.fixed {
            row = row.child(
                div()
                    .text_color(colors.secondary)
                    .child(self.t("固定", "Fixed")),
            );
            return row;
        }
        row.child(panel_btn(
            SharedString::from(format!("km-set-{id}")),
            self.t("変更", "Change"),
            colors,
            cx.listener(move |s, _, w, cx| s.start_key_capture(id, w, cx)),
        ))
        .child(panel_btn(
            SharedString::from(format!("km-unbind-{id}")),
            self.t("解除", "Remove"),
            colors,
            cx.listener(move |s, _, w, cx| {
                s.cancel_key_capture_in(w, cx);
                let mut keymap = super::function_keys::active_keymap(cx).clone();
                if keymap.unbind(id).is_ok() {
                    s.commit_keymap(keymap, cx);
                }
            }),
        ))
        .child(panel_btn(
            SharedString::from(format!("km-reset-{id}")),
            self.t("既定値", "Default"),
            colors,
            cx.listener(move |s, _, w, cx| {
                s.cancel_key_capture_in(w, cx);
                s.change_key(
                    PendingKeyChange::Reset {
                        id,
                        conflicts: Vec::new(),
                    },
                    false,
                    cx,
                );
            }),
        ))
    }

    /// The key binding screen (shown inside the settings panel).
    pub(super) fn render_keymap_panel(
        &self,
        colors: Palette,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        if !self.keymap_panel.open {
            return None;
        }
        let keymap = super::function_keys::active_keymap(cx).clone();
        let query = self
            .keymap_panel
            .search
            .as_ref()
            .map(|i| i.read(cx).text())
            .unwrap_or_default();
        let commands = keymap.search(&query);
        let mut panel = div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .pt(px(6.))
            .border_t_1()
            .border_color(colors.border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap(px(8.))
                    .child(self.t("キー割り当て", "Key Bindings"))
                    .children(self.keymap_panel.search.clone().map(|input| {
                        div()
                            .w(px(260.))
                            .px(px(4.))
                            .border_1()
                            .border_color(colors.border)
                            .bg(colors.paper)
                            .child(input)
                    }))
                    .child(div().text_color(colors.secondary).child(SharedString::from(
                        if self.ja() {
                            format!("{} 件", commands.len())
                        } else {
                            format!("{} commands", commands.len())
                        },
                    )))
                    .child(panel_btn(
                        "km-reset-all",
                        self.t("すべて既定値に戻す…", "Restore All Defaults…"),
                        colors,
                        cx.listener(|s, _, w, cx| {
                            s.cancel_key_capture_in(w, cx);
                            s.keymap_panel.pending = None;
                            s.keymap_panel.confirm_reset_all = true;
                            cx.notify();
                        }),
                    ))
                    .child(panel_btn(
                        "km-close",
                        self.t("閉じる", "Close"),
                        colors,
                        cx.listener(|s, _, w, cx| s.toggle_keymap_panel(w, cx)),
                    )),
            );
        if let Some(message) = &self.keymap_panel.message {
            panel = panel.child(div().text_color(colors.secondary).child(message.clone()));
        }
        if self.keymap_panel.confirm_reset_all {
            panel = panel.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(self.t(
                        "すべてのキー割り当てを既定値に戻しますか？（変更したキーはすべて失われます）",
                        "Restore every key binding to its default? (all your changes are lost)",
                    ))
                    .child(panel_btn(
                        "km-reset-all-yes",
                        self.t("戻す", "Restore"),
                        colors,
                        cx.listener(|s, _, _, cx| {
                            s.keymap_panel.confirm_reset_all = false;
                            s.commit_keymap(Keymap::default(), cx);
                        }),
                    ))
                    .child(panel_btn(
                        "km-reset-all-no",
                        self.t("取り消す", "Cancel"),
                        colors,
                        cx.listener(|s, _, _, cx| {
                            s.keymap_panel.confirm_reset_all = false;
                            cx.notify();
                        }),
                    )),
            );
        }
        if let Some(pending) = self.keymap_panel.pending.clone() {
            let (key, conflicts) = match &pending {
                PendingKeyChange::Assign { key, conflicts, .. } => (key.clone(), conflicts.clone()),
                PendingKeyChange::Reset { conflicts, .. } => (
                    conflicts.first().map(|c| c.key.clone()).unwrap_or_default(),
                    conflicts.clone(),
                ),
            };
            panel = panel.child(
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap(px(8.))
                    .child(SharedString::from(self.conflict_text(&key, &conflicts)))
                    .child(panel_btn(
                        "km-conflict-replace",
                        self.t("置き換える", "Replace"),
                        colors,
                        cx.listener(move |s, _, _, cx| s.change_key(pending.clone(), true, cx)),
                    ))
                    .child(panel_btn(
                        "km-conflict-cancel",
                        self.t("取り消す", "Cancel"),
                        colors,
                        cx.listener(|s, _, _, cx| {
                            s.keymap_panel.pending = None;
                            cx.notify();
                        }),
                    )),
            );
        }
        let mut list = div()
            .id("km-list")
            .flex()
            .flex_col()
            .max_h(px(280.))
            .overflow_y_scroll();
        for command in commands {
            list = list.child(self.render_keymap_row(command, &keymap, colors, cx));
        }
        Some(panel.child(list).child(div().text_color(colors.secondary).text_size(px(11.)).child(
            if cfg!(windows) {
                self.t(
                    "Ctrl か Alt を含むキー、またはファンクションキーを割り当てられます。Windows が先に使うキー（Alt+Tab など）、文字の入力・カーソル移動のキーは使えません。入力欄の中の Ctrl+C・Ctrl+V などは常に入力欄の操作です。",
                    "Keys with Ctrl or Alt, or function keys, can be assigned. Keys Windows takes first (Alt+Tab …) and keys for typing and caret movement cannot. Inside a text field Ctrl+C, Ctrl+V … always act on the field.",
                )
            } else {
                self.t(
                    "⌘ か ⌃ を含むキー、またはファンクションキーを割り当てられます。macOS や日本語入力が先に使うキー（⌘Space、⌃Space など）、文字の入力・カーソル移動のキーは使えません。入力欄の中の ⌘C・⌘V などは常に入力欄の操作です。",
                    "Keys with ⌘ or ⌃, or function keys, can be assigned. Keys macOS or the input method takes first (⌘Space, ⌃Space …) and keys for typing and caret movement cannot. Inside a text field ⌘C, ⌘V … always act on the field.",
                )
            },
        )))
    }

    #[cfg(feature = "gui-test")]
    pub(super) fn start_key_capture_for_test(
        &mut self,
        id: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_key_capture(id, window, cx);
    }

    /// The "Replace" button of the conflict prompt.
    #[cfg(feature = "gui-test")]
    pub(super) fn replace_pending_key_change_for_test(&mut self, cx: &mut Context<Self>) {
        if let Some(pending) = self.keymap_panel.pending.clone() {
            self.change_key(pending, true, cx);
        }
    }
}
