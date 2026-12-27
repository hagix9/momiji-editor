// SPDX-License-Identifier: Apache-2.0

//! Additional Phase B GUI verification: theme tokens, light/dark switching,
//! settings persistence, shared editor styling, brand mark and icon resources.

use std::path::PathBuf;

use gpui::{Context, Window};

use super::Shell;
use super::a6_harness::wait_for;
use crate::settings::Theme;

fn temp_file(root: &std::path::Path, name: &str, text: &str) -> PathBuf {
    let path = root.join(name);
    let _ = std::fs::write(&path, text);
    path
}

pub(super) fn run(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    cx.spawn_in(window, async move |weak, cx| {
        let root = state_path.parent().expect("validated fixture path").to_path_buf();

        let tokens_light = super::theme::ThemeTokens::new(false, true);
        let tokens_dark = super::theme::ThemeTokens::new(true, false);
        let style_probe = |s: &mut Shell, cx: &mut Context<Shell>| {
            let style = s.editor.read(cx).style.clone();
            (
                style.background,
                style.foreground,
                style.gutter_background,
                style.ruler_background,
                style.selection,
                style.caret,
            )
        };

        let light_ok = weak
            .update_in(cx, |s, w, cx| {
                s.theme = Theme::Sakura;
                s.apply_style(w, cx);
                let (bg, fg, gutter, ruler, selection, caret) = style_probe(s, cx);
                bg == tokens_light.paper
                    && fg == tokens_light.text
                    && gutter == tokens_light.gutter
                    && ruler == tokens_light.ruler_bg
                    && selection == tokens_light.selection
                    && caret == tokens_light.caret
                    && super::theme::active().paper == tokens_light.paper
            })
            .unwrap_or(false);

        let dark_ok = weak
            .update_in(cx, |s, w, cx| {
                s.theme = Theme::Dark;
                s.apply_style(w, cx);
                let (bg, fg, gutter, ruler, selection, caret) = style_probe(s, cx);
                bg == tokens_dark.paper
                    && fg == tokens_dark.text
                    && gutter == tokens_dark.gutter
                    && ruler == tokens_dark.ruler_bg
                    && selection == tokens_dark.selection
                    && caret == tokens_dark.caret
                    && super::theme::active().paper == tokens_dark.paper
            })
            .unwrap_or(false);

        let settings_ok = weak
            .update_in(cx, |s, w, cx| {
                s.theme = Theme::Dark;
                s.apply_style(w, cx);
                s.save_user_settings_to_disk();
                let Some(path) = super::user_settings_path() else {
                    return false;
                };
                let text = std::fs::read_to_string(path).unwrap_or_default();
                text.lines().any(|line| {
                    let line = line.trim();
                    line.contains("ui.theme") && line.contains("\"dark\"")
                })
            })
            .unwrap_or(false);

        let brand_ok = {
            let mark = super::brand_mark_path();
            !mark.is_empty() && std::path::Path::new(mark.as_ref()).is_file()
        };
        let icon_ok = {
            let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../assets/branding");
            base.join("momiji-icon.icns").is_file()
                && base.join("momiji-icon.svg").is_file()
                && base.join("momiji-mark.svg").is_file()
                && base.join("momiji-icon-512.png").is_file()
        };

        // The same Editor instance holds the theme; switching modes must not
        // create a per-mode palette or change the shared editor style.
        let unified_ok = weak
            .update_in(cx, |s, w, cx| {
                s.theme = Theme::Sakura;
                s.apply_style(w, cx);
                let before = s.editor.read(cx).style.background;
                let view = s.editor.read(cx).view;
                let _ = s.editor.update(cx, |ed, _| {
                    ed.app.dispatch(
                        view,
                        crate::CommandId::ModeMarkdownEdit,
                        crate::CommandArgs::None,
                    )
                });
                let markdown = s.editor.read(cx).style.background;
                s.set_tab_view_mode(super::outline_panel::TabViewMode::Outline, w, cx);
                let outline = s.editor.read(cx).style.background;
                s.set_tab_view_mode(super::outline_panel::TabViewMode::Text, w, cx);
                let left = temp_file(&root, "b-left.txt", "比較左\n");
                let right = temp_file(&root, "b-right.txt", "比較右\n");
                s.open_diff_files(
                    left,
                    right,
                    momiji_core::diff::DiffOptions::default(),
                    w,
                    cx,
                );
                let diff = s.editor.read(cx).style.background;
                before == tokens_light.paper
                    && markdown == before
                    && outline == before
                    && diff == before
            })
            .unwrap_or(false);

        let about_ok = weak
            .update_in(cx, |s, w, cx| {
                s.open_help_tab(w, cx);
                s.tabs.iter().any(|tab| {
                    let label = tab.label.to_string();
                    label.contains("ヘルプ") || label.contains("Help")
                })
            })
            .unwrap_or(false);

        // Wait for the asynchronous comparison load to materialize, then close it.
        let _ = wait_for(&weak, cx, |s, _, _| {
            (!s.diff_tabs.is_empty() || s.tabs.iter().all(|tab| tab.diff_tab.is_none()))
                .then_some(())
        })
        .await;
        let _ = weak.update_in(cx, |s, w, cx| {
            while let Some(index) = s.tabs.iter().position(|tab| tab.diff_tab.is_some()) {
                let before = s.tabs.len();
                s.close_tab(index, w, cx);
                if s.tabs.len() == before {
                    break;
                }
            }
        });
        let cleanup_ok = wait_for(&weak, cx, |s, _, _| {
            (crate::diff_session::global_worker_pool().in_use() == 0
                && crate::diff_session::global_shared_memory_budget_snapshot().1 == 0
                && s.diff_tabs.is_empty())
                .then_some(())
        })
        .await
        .is_some();

        let status = |yes| if yes { "PASS" } else { "FAIL" };
        let report = format!(
            "B_THEME_LIGHT_STATUS={}\nB_THEME_DARK_STATUS={}\nB_THEME_SETTINGS_STATUS={}\nB_BRAND_RESOURCE_STATUS={}\nB_ICON_RESOURCE_STATUS={}\nB_EDITOR_UNIFICATION_STATUS={}\nB_ABOUT_STATUS={}\nB_CLEANUP_STATUS={}\nlight_paper={:?}\ndark_paper={:?}\nbrand_path={}\n",
            status(light_ok),
            status(dark_ok),
            status(settings_ok),
            status(brand_ok),
            status(icon_ok),
            status(unified_ok),
            status(about_ok),
            status(cleanup_ok),
            tokens_light.paper,
            tokens_dark.paper,
            super::brand_mark_path(),
        );
        if std::fs::write(state_path, report).is_ok() {
            let _ = weak.update_in(cx, |_, _, cx| cx.quit());
        }
    })
    .detach();
}
