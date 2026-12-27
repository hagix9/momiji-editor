// SPDX-License-Identifier: Apache-2.0

//! Phase 9: the menu bar inside the window, for systems without a menu bar of their own.
//!
//! GPUI keeps the menus it was given (`set_menus`) but draws none on Windows. This draws exactly
//! those menus, so the menu table exists once for every system. A submenu opens in place, inside
//! the scrolling menu, so every entry can be reached in a small window.

use gpui::{Context, MouseButton, OwnedMenu, OwnedMenuItem, Window, deferred, div, prelude::*, px};

use super::{Palette, Shell};

pub(super) const MENU_BAR_HEIGHT: f32 = 26.;

/// Which menu is open, and which of its submenus.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct MenuBarState {
    pub(super) open: Option<usize>,
    submenu: Option<usize>,
}

/// The first key of the command that runs `action`.
fn key_of(action: &dyn gpui::Action, cx: &gpui::App) -> Option<String> {
    let command = crate::keymap::COMMANDS.iter().find(|command| {
        super::function_keys::action_for(command.id).is_some_and(|own| own.partial_eq(action))
    })?;
    super::function_keys::working_key(command.id, cx).map(|key| crate::keymap::display(&key))
}

impl Shell {
    pub(super) fn close_menu_bar(&mut self) -> bool {
        std::mem::take(&mut self.menu_bar).open.is_some()
    }

    fn menu_row(
        &self,
        id: usize,
        item: OwnedMenuItem,
        indent: f32,
        colors: Palette,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        match item {
            OwnedMenuItem::Separator => div()
                .my(px(4.))
                .h(px(1.))
                .bg(colors.border)
                .into_any_element(),
            OwnedMenuItem::Action { name, action, .. } => {
                let key = key_of(action.as_ref(), cx);
                div()
                    .id(("menu-item", id))
                    .flex()
                    .justify_between()
                    .gap(px(24.))
                    .pl(px(12. + indent))
                    .pr(px(12.))
                    .py(px(3.))
                    .hover(|s| s.bg(colors.selected))
                    .on_click(cx.listener(move |s, _, window, cx| {
                        s.close_menu_bar();
                        s.dispatch_toolbar_action(action.boxed_clone(), window, cx);
                        cx.notify();
                    }))
                    .child(name)
                    .children(key.map(|key| div().text_color(colors.secondary).child(key)))
                    .into_any_element()
            }
            OwnedMenuItem::Submenu(_) | OwnedMenuItem::SystemMenu(_) => div().into_any_element(),
        }
    }

    fn open_menu(
        &self,
        menu: OwnedMenu,
        colors: Palette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let mut list = div()
            .id("menu-bar-menu")
            .absolute()
            .left_0()
            .top(px(MENU_BAR_HEIGHT - 1.))
            .min_w(px(260.))
            .max_h(px((f32::from(window.viewport_size().height)
                - MENU_BAR_HEIGHT
                - 8.)
                .max(80.)))
            .overflow_y_scroll()
            .occlude()
            .flex()
            .flex_col()
            .py(px(4.))
            .rounded(px(6.))
            .bg(colors.paper)
            .border_1()
            .border_color(colors.border)
            .shadow_md()
            .whitespace_nowrap()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down_out(cx.listener(|s, event: &gpui::MouseDownEvent, _, cx| {
                // The bar itself switches and closes its menus.
                if f32::from(event.position.y) >= MENU_BAR_HEIGHT && s.close_menu_bar() {
                    cx.notify();
                }
            }));
        for (index, item) in menu.items.into_iter().enumerate() {
            let id = index * 1000;
            let OwnedMenuItem::Submenu(submenu) = item else {
                list = list.child(self.menu_row(id, item, 0., colors, cx));
                continue;
            };
            let open = self.menu_bar.submenu == Some(index);
            list = list.child(
                div()
                    .id(("menu-item", id))
                    .flex()
                    .justify_between()
                    .gap(px(24.))
                    .px(px(12.))
                    .py(px(3.))
                    .hover(|s| s.bg(colors.selected))
                    .on_click(cx.listener(move |s, _, _, cx| {
                        s.menu_bar.submenu = (!open).then_some(index);
                        cx.notify();
                    }))
                    .child(submenu.name)
                    .child(if open { "▾" } else { "▸" }),
            );
            if open {
                for (inner, item) in submenu.items.into_iter().enumerate() {
                    list = list.child(self.menu_row(id + inner + 1, item, 16., colors, cx));
                }
            }
        }
        list
    }

    pub(super) fn render_menu_bar(
        &self,
        colors: Palette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let mut bar = div()
            .id("menu-bar")
            .flex()
            .flex_shrink_0()
            .items_center()
            .h(px(MENU_BAR_HEIGHT))
            .px(px(4.))
            .bg(colors.chrome)
            .text_size(px(13.));
        for (index, menu) in cx.get_menus().unwrap_or_default().into_iter().enumerate() {
            let open = self.menu_bar.open == Some(index);
            let mut entry = div().relative().child(
                div()
                    .id(("menu", index))
                    .px(px(8.))
                    .py(px(2.))
                    .rounded(px(4.))
                    .when(open, |s| s.bg(colors.selected))
                    .hover(|s| s.bg(colors.selected))
                    .child(menu.name.clone())
                    // The focus stays in the document: the chosen command acts on it.
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |s, _, window, cx| {
                            window.prevent_default();
                            cx.stop_propagation();
                            s.toolbar_overflow_open = false;
                            s.menu_bar = MenuBarState {
                                open: (!open).then_some(index),
                                submenu: None,
                            };
                            cx.notify();
                        }),
                    )
                    .on_hover(cx.listener(move |s, inside: &bool, _, cx| {
                        if *inside && s.menu_bar.open.is_some_and(|other| other != index) {
                            s.menu_bar = MenuBarState {
                                open: Some(index),
                                submenu: None,
                            };
                            cx.notify();
                        }
                    })),
            );
            if open {
                entry = entry
                    .child(deferred(self.open_menu(menu, colors, window, cx)).with_priority(2));
            }
            bar = bar.child(entry);
        }
        bar
    }
}
