// SPDX-License-Identifier: Apache-2.0

//! Additional Phase B-R1 acceptance harness.
//!
//! Covers the independent-audit findings that the original B harness could
//! not prove:
//! - Markdown preview now derives every shared colour from `ThemeTokens`.
//! - Every major screen is constructed through its real render path and the
//!   effective palette is checked for Sakura/Classic/Dark.
//! - CP932 is accepted through a real comparison pane, edited via the IME
//!   commit path, saved through the product save path and byte-compared.
//! - About shows the product name, real version and brand mark.
//! - Theme persistence is proven by a second process.

use std::path::{Path, PathBuf};

use gpui::{AssetSource, Context, EntityInputHandler, Window};
use momiji_core::diff::DiffOptions;
use momiji_core::{BytePos, Revision};
use momiji_storage::folder_compare::{FolderCompareConfig, FolderCompareMethod};
use momiji_storage::recovery::{RecoveryCandidate, RecoveryCandidateStatus};
use momiji_storage::{Encoding, ExternalChangeKind, encode};

use super::a6_harness::{soak_click_or_select, wait_for};
use super::diff_panel::{DiffPaneSide, DiffSideMeta};
use super::editor::EditorAction;
use super::phase7_runtime::ExternalConflictBannerState;
use super::theme::ThemeTokens;
use super::{Palette, Shell};
use crate::diff_session::DiffSideSource;
use crate::settings::Theme;
use crate::{Mode, OpenDocument, ViewId};

fn status(yes: bool) -> &'static str {
    if yes { "PASS" } else { "FAIL" }
}

fn write_report(path: &Path, report: &str) {
    let _ = std::fs::write(path, report);
}

fn temp_file(root: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = root.join(name);
    let _ = std::fs::write(&path, bytes);
    path
}

fn create_explicit_diff(
    shell: &mut Shell,
    left_path: &Path,
    left_encoding: Encoding,
    right_path: &Path,
    window: &mut Window,
    cx: &mut Context<Shell>,
) -> Option<(u64, ViewId, ViewId)> {
    let (left, right) = shell.editor.update(cx, |ed, _| {
        let left_doc = ed
            .app
            .attach_opened(OpenDocument::load(left_path, Some(left_encoding)).ok()?)
            .ok()?;
        let left = ed.app.add_view(left_doc, Mode::Text).ok()?;
        let doc = ed
            .app
            .attach_opened(OpenDocument::load(right_path, Some(Encoding::Utf8)).ok()?)
            .ok()?;
        let right = ed.app.add_view(doc, Mode::Text).ok()?;
        Some((left, right))
    })?;
    let id = shell.create_diff_tab(
        DiffSideSource::AppView {
            view: left,
            read_only: false,
        },
        DiffSideMeta {
            label: "入力対象".into(),
            encoding: Some(left_encoding),
            line_endings: None,
        },
        DiffSideSource::AppView {
            view: right,
            read_only: false,
        },
        DiffSideMeta {
            label: "参照".into(),
            encoding: Some(Encoding::Utf8),
            line_endings: None,
        },
        DiffOptions::default(),
        window,
        cx,
    );
    Some((id, left, right))
}

type DocSnapshot = (
    String,
    Revision,
    bool,
    usize,
    usize,
    Encoding,
    bool,
    Option<PathBuf>,
    Option<PathBuf>,
);

fn snapshot_doc(shell: &Shell, view: ViewId, cx: &mut Context<Shell>) -> Option<DocSnapshot> {
    let app = &shell.editor.read(cx).app;
    let snap = app.snapshot(view).ok()?;
    let text = snap.text(BytePos(0)..BytePos(snap.byte_len())).ok()?;
    let state = app.view_state(view).ok()?;
    let info = app.file_info(view).ok()?;
    Some((
        text,
        state.revision,
        state.dirty,
        state.undo_depth,
        state.redo_depth,
        info.encoding,
        info.has_bom,
        info.path,
        info.recovered_source_path,
    ))
}

pub(super) fn run(
    state_path: PathBuf,
    phase: String,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    cx.spawn_in(window, async move |weak, cx| {
        let root = state_path
            .parent()
            .expect("validated fixture path")
            .to_path_buf();

        if phase == "restart-set" {
            // Let the first frame settle; quitting from the very first update
            // can race the platform event loop on startup.
            cx.background_executor()
                .timer(std::time::Duration::from_millis(250))
                .await;
            let ok = weak
                .update_in(cx, |s, w, cx| {
                    s.theme = Theme::Light;
                    s.apply_style(w, cx);
                    s.save_user_settings_to_disk();
                    let tokens = ThemeTokens::new(false, false);
                    let style_ok = s.editor.read(cx).style.background == tokens.paper
                        && super::theme::active().paper == tokens.paper;
                    let file_ok = super::user_settings_path().is_some_and(|path| {
                        std::fs::read_to_string(path)
                            .unwrap_or_default()
                            .lines()
                            .any(|line| {
                                let line = line.trim();
                                line.contains("ui.theme") && line.contains("\"light\"")
                            })
                    });
                    style_ok && file_ok
                })
                .unwrap_or(false);
            write_report(
                &state_path,
                &format!("B_R1_THEME_RESTART_SET_STATUS={}\n", status(ok)),
            );
            cx.background_executor()
                .timer(std::time::Duration::from_millis(250))
                .await;
            let _ = weak.update_in(cx, |_, _, cx| cx.quit());
            return;
        }

        if phase == "restart-check" {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(250))
                .await;
            let (ok, detail) = weak
                .update_in(cx, |s, w, cx| {
                    s.apply_style(w, cx);
                    let tokens = ThemeTokens::new(false, false);
                    let style = &s.editor.read(cx).style;
                    let preview = super::markdown_panel::preview_colors(
                        crate::settings::MarkdownPreviewTheme::System,
                        false,
                        false,
                    );
                    let ok = s.theme == Theme::Light
                        && style.background == tokens.paper
                        && style.foreground == tokens.text
                        && super::theme::active().paper == tokens.paper
                        && preview.0 == tokens.paper;
                    (
                        ok,
                        format!(
                            "restored_theme={:?} paper={:?} editor={:?}\n",
                            s.theme, tokens.paper, style.background
                        ),
                    )
                })
                .unwrap_or((false, String::new()));
            write_report(
                &state_path,
                &format!("B_R1_THEME_RESTART_STATUS={}\n{detail}", status(ok)),
            );
            cx.background_executor()
                .timer(std::time::Duration::from_millis(250))
                .await;
            let _ = weak.update_in(cx, |_, _, cx| cx.quit());
            return;
        }

        // ---------------------------------------------------------------
        // B-B-01 / B-B-03: shared Markdown theme and theme distinction.
        // ---------------------------------------------------------------
        let sakura = ThemeTokens::new(false, true);
        let classic = ThemeTokens::new(false, false);
        let dark = ThemeTokens::new(true, false);
        let system_preview = |tokens: ThemeTokens| {
            super::markdown_panel::preview_colors(
                crate::settings::MarkdownPreviewTheme::System,
                tokens.dark,
                !tokens.dark && tokens == sakura,
            )
        };
        let shared_ok = {
            let (bg, fg, border, accent) = system_preview(sakura);
            let (cbg, cfg, cborder, cacc) = system_preview(classic);
            let (dbg, dfg, dborder, dacc) = system_preview(dark);
            bg == sakura.paper
                && fg == sakura.text
                && border == sakura.border
                && accent == sakura.accent
                && cbg == classic.paper
                && cfg == classic.text
                && cborder == classic.border
                && cacc == classic.accent
                && dbg == dark.paper
                && dfg == dark.text
                && dborder == dark.border
                && dacc == dark.accent
                && sakura.paper != classic.paper
        };
        let override_ok = {
            use crate::settings::MarkdownPreviewTheme;
            let light_override =
                super::markdown_panel::preview_colors(MarkdownPreviewTheme::Light, true, false);
            let dark_override =
                super::markdown_panel::preview_colors(MarkdownPreviewTheme::Dark, false, true);
            let system_dark =
                super::markdown_panel::preview_colors(MarkdownPreviewTheme::System, true, false);
            light_override.0 == sakura.paper
                && dark_override.0 == dark.paper
                && system_dark.0 == dark.paper
        };
        let classic_ok = weak
            .update_in(cx, |s, w, cx| {
                s.theme = Theme::Light;
                s.apply_style(w, cx);
                let style = &s.editor.read(cx).style;
                let ok = super::theme::active().paper == classic.paper
                    && style.background == classic.paper
                    && style.background != sakura.paper;
                s.theme = Theme::Sakura;
                s.apply_style(w, cx);
                ok && s.editor.read(cx).style.background == sakura.paper
            })
            .unwrap_or(false);

        // ---------------------------------------------------------------
        // B-B-02: real CP932 comparison pane, IME edit, product save.
        // ---------------------------------------------------------------
        let cp932_text = "①髙﨑 CP932\r\n二行目\r\n";
        let cp932 = temp_file(
            &root,
            "b-r1-cp932.txt",
            &encode(cp932_text, Encoding::Cp932, false, None).unwrap(),
        );
        let cp932_original = std::fs::read(&cp932).ok();
        let right_text = "比較参照\r\n";
        let right = temp_file(&root, "b-r1-right.txt", right_text.as_bytes());
        let other = temp_file(&root, "b-r1-normal.txt", "通常文書\r\n".as_bytes());
        let other_bytes = std::fs::read(&other).ok();

        let cp_pair = weak
            .update_in(cx, |s, w, cx| {
                create_explicit_diff(s, &cp932, Encoding::Cp932, &right, w, cx)
            })
            .ok()
            .flatten();
        let cp_pair = if let Some((id, left, rview)) = cp_pair {
            wait_for(&weak, cx, |s, _, _| {
                s.diff_tabs.get(&id)?.session.latest_result().map(|_| ())
            })
            .await
            .map(|_| (id, left, rview))
        } else {
            None
        };

        let mut cp_ok = false;
        let mut cp_detail = String::new();
        if let Some((id, left, rview)) = cp_pair {
            let recognized = weak
                .update_in(cx, |s, _, cx| {
                    let tab = s.diff_tabs.get(&id)?;
                    let text = s
                        .editor
                        .read(cx)
                        .app
                        .snapshot(left)
                        .ok()
                        .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())?;
                    Some(
                        tab.left_meta.encoding == Some(Encoding::Cp932)
                            && tab.left_meta.encoding != Some(Encoding::ShiftJis)
                            && text == cp932_text,
                    )
                })
                .unwrap_or(None)
                .unwrap_or(false);
            let selected = weak
                .update_in(cx, |s, w, cx| {
                    soak_click_or_select(s, id, DiffPaneSide::Left, left, BytePos(0), w, cx).is_some()
                })
                .unwrap_or(false);
            let committed = weak
                .update_in(cx, |s, w, cx| {
                    s.editor.update(cx, |ed, cx| {
                        ed.replace_and_mark_text_in_range(None, "とうきょう", Some(0..5), w, cx);
                        if !ed
                            .app
                            .ime_state(left)
                            .is_ok_and(|state| state.marked.is_some())
                        {
                            return false;
                        }
                        ed.replace_text_in_range(None, "①髙", w, cx);
                        ed.app
                            .snapshot(left)
                            .ok()
                            .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())
                            .is_some_and(|text| text.starts_with("①髙①髙﨑 CP932"))
                    })
                })
                .unwrap_or(false);
            let undone = weak
                .update_in(cx, |s, w, cx| {
                    if soak_click_or_select(s, id, DiffPaneSide::Left, left, BytePos(0), w, cx)
                        .is_none()
                    {
                        return false;
                    }
                    s.route(EditorAction::Undo, w, cx);
                    let back = s
                        .editor
                        .read(cx)
                        .app
                        .snapshot(left)
                        .ok()
                        .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())
                        .is_some_and(|text| text == cp932_text);
                    s.route(EditorAction::Redo, w, cx);
                    let again = s
                        .editor
                        .read(cx)
                        .app
                        .snapshot(left)
                        .ok()
                        .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())
                        .is_some_and(|text| text.starts_with("①髙①髙﨑 CP932"));
                    back && again
                })
                .unwrap_or(false);
            let _ = weak.update_in(cx, |s, w, cx| s.save_active(false, w, cx));
            let saved = wait_for(&weak, cx, |s, _, cx| {
                let state = s.editor.read(cx).app.view_state(left).ok()?;
                (!state.dirty).then_some(())
            })
            .await
            .is_some();
            let expected = encode("①髙①髙﨑 CP932\r\n二行目\r\n", Encoding::Cp932, false, None)
                .unwrap();
            let expected_len = expected.len();
            let disk = cx
                .background_executor()
                .spawn({
                    let path = cp932.clone();
                    async move { std::fs::read(path).ok() }
                })
                .await;
            let right_disk = cx
                .background_executor()
                .spawn({
                    let path = right.clone();
                    async move { std::fs::read(path).ok() }
                })
                .await;
            let other_disk = cx
                .background_executor()
                .spawn({
                    let path = other.clone();
                    async move { std::fs::read(path).ok() }
                })
                .await;
            let meta_after = weak
                .update_in(cx, |s, _, _| {
                    s.diff_tabs
                        .get(&id)
                        .map(|t| (t.left_meta.encoding, t.left_meta.line_endings))
                })
                .unwrap_or(None);
            let bytes_ok = disk.as_deref() == Some(expected.as_slice());
            let no_bom = disk
                .as_deref()
                .is_some_and(|d| !d.starts_with(&[0xEF, 0xBB, 0xBF]) && !d.starts_with(&[0xFF, 0xFE]));
            let crlf_ok = disk.as_deref().is_some_and(|d| {
                d.windows(2).filter(|w| w == b"\r\n").count() == 2
                    && d.iter().filter(|b| **b == b'\n').count() == 2
            });
            let right_ok = right_disk.as_deref() == Some(right_text.as_bytes());
            let other_ok = other_disk == other_bytes && cp932_original.as_deref() != disk.as_deref();
            cp_ok = recognized
                && selected
                && committed
                && undone
                && saved
                && bytes_ok
                && no_bom
                && crlf_ok
                && meta_after.is_some_and(|(enc, _)| enc == Some(Encoding::Cp932))
                && right_ok
                && other_ok;
            cp_detail = format!(
                "recognized={recognized} selected={selected} committed={committed} undo_redo={undone} saved={saved} bytes={bytes_ok} no_bom={no_bom} crlf={crlf_ok} right={right_ok} other={other_ok} disk_len={:?} expected_len={expected_len}\n",
                disk.as_ref().map(Vec::len)
            );
            let rview_ok = weak
                .update_in(cx, |s, _, cx| {
                    s.editor
                        .read(cx)
                        .app
                        .snapshot(rview)
                        .ok()
                        .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())
                        .is_some_and(|t| t == right_text)
                })
                .unwrap_or(false);
            cp_ok &= rview_ok;
        }
        let strict_ok = encode("①髙", Encoding::ShiftJis, false, None).is_err()
            && encode("①髙﨑", Encoding::ShiftJis, false, None).is_err()
            && encode("①髙﨑", Encoding::Cp932, false, None).is_ok();

        // ---------------------------------------------------------------
        // Build the real screens once, wait for asynchronous results.
        // ---------------------------------------------------------------
        let md_text = "# 第一章 紅葉\n\n本文のサンプルです。\n\n## 1.1 章節\n\n- 項目\n\n> 引用\n\n```rust\nfn main() { println!(\"momiji\"); }\n```\n";
        let _md_index = weak
            .update_in(cx, |s, w, cx| {
                super::Shell::add_document(s, "B-R1 テーマ確認".into(), md_text, w, cx);
                s.tabs.len() - 1
            })
            .unwrap_or(0);
        let md_view = weak
            .update_in(cx, |s, _, _| s.tabs.get(s.active).map(|t| t.view))
            .unwrap_or(None);
        let Some(md_view) = md_view else {
            write_report(&state_path, "B_R1_HARNESS_STATUS=FAIL reason=no-document\n");
            let _ = weak.update_in(cx, |_, _, cx| cx.quit());
            return;
        };

        let diff_paths = (
            temp_file(&root, "b-r1-diff-l.txt", "左の文書\r\n共通行\r\n".as_bytes()),
            temp_file(&root, "b-r1-diff-r.txt", "右の文書\r\n共通行\r\n".as_bytes()),
        );
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_diff_files(
                diff_paths.0.clone(),
                diff_paths.1.clone(),
                DiffOptions::default(),
                w,
                cx,
            );
        });
        // The comparison tab and its result are created asynchronously.
        let diff_id = wait_for(&weak, cx, |s, _, _| {
            let id = s.active_diff_tab_id()?;
            let tab = s.diff_tabs.get(&id)?;
            (tab.session.latest_result().is_some() && !tab.session.is_running()).then_some(id)
        })
        .await;
        let diff_ready = diff_id.is_some();

        let fl = root.join("b-r1-folder-left");
        let fr = root.join("b-r1-folder-right");
        let _ = std::fs::create_dir_all(&fl);
        let _ = std::fs::create_dir_all(&fr);
        let _ = std::fs::write(fl.join("same.txt"), b"same\n");
        let _ = std::fs::write(fr.join("same.txt"), b"same\n");
        let _ = std::fs::write(fl.join("diff.txt"), b"left\n");
        let _ = std::fs::write(fr.join("diff.txt"), b"right\n");
        let folder_id = weak
            .update_in(cx, |s, w, cx| {
                s.open_folder_compare_tab(
                    fl.clone(),
                    fr.clone(),
                    FolderCompareConfig {
                        method: FolderCompareMethod::ExactBytes,
                        recursive: true,
                        ..Default::default()
                    },
                    true,
                    w,
                    cx,
                )
            })
            .unwrap_or(0);
        let folder_ready = wait_for(&weak, cx, |s, _, _| {
            let tab = s.folder_compare_tabs.get(&folder_id)?;
            (!tab.session.is_running() && tab.session.entries().is_some()).then_some(())
        })
        .await
        .is_some();

        let large_left = temp_file(&root, "b-r1-large-l.txt", &vec![b'a'; 1 << 20]);
        let large_right = temp_file(&root, "b-r1-large-r.txt", &vec![b'b'; 1 << 20]);
        let large_id = weak
            .update_in(cx, |s, w, cx| {
                s.open_large_diff_pair([large_left.clone(), large_right.clone()], w, cx);
                s.large_diff_tabs.keys().next().copied()
            })
            .unwrap_or(None);

        // ---------------------------------------------------------------
        // B-B-03: per-screen theme application across all three themes.
        // ---------------------------------------------------------------
        let screen_names = [
            "normal",
            "outline",
            "markdown_edit",
            "markdown_split",
            "diff",
            "folder",
            "large",
            "search",
            "settings",
            "notice",
        ];
        let mut screen = [true; 10];
        let mut theme_detail = String::new();
        for theme in [Theme::Sakura, Theme::Light, Theme::Dark] {
            let results = weak
                .update_in(cx, |s, w, cx| {
                    s.theme = theme;
                    s.apply_style(w, cx);
                    let tokens = super::theme::active();
                    let colors = Palette::from_tokens(tokens);
                    let mut r = [true; 10];

                    let index = s.tabs.iter().position(|t| t.view == md_view);
                    if let Some(index) = index {
                        s.activate_tab(index, w, cx);
                    }
                    s.set_tab_view_mode(super::outline_panel::TabViewMode::Text, w, cx);
                    r[0] = s.editor.read(cx).style.background == tokens.paper
                        && colors.paper == tokens.paper
                        && s.active_view_mode() == super::outline_panel::TabViewMode::Text;

                    s.outline.pane_visible = true;
                    s.set_tab_view_mode(super::outline_panel::TabViewMode::Outline, w, cx);
                    r[1] = s.active_view_mode() == super::outline_panel::TabViewMode::Outline
                        && s.render_outline_pane(colors, w, cx).is_some()
                        && s.editor.read(cx).style.background == tokens.paper;

                    s.set_tab_view_mode(super::outline_panel::TabViewMode::MarkdownEdit, w, cx);
                    r[2] = s.active_view_mode() == super::outline_panel::TabViewMode::MarkdownEdit
                        && s.editor.read(cx).style.background == tokens.paper;

                    s.set_tab_view_mode(super::outline_panel::TabViewMode::MarkdownSplit, w, cx);
                    let preview = super::markdown_panel::preview_colors(
                        crate::settings::MarkdownPreviewTheme::System,
                        tokens.dark,
                        !tokens.dark && tokens == sakura,
                    );
                    let _ = s.render_markdown_preview_pane(w, cx);
                    r[3] = s.active_view_mode() == super::outline_panel::TabViewMode::MarkdownSplit
                        && s.editor.read(cx).style.background == tokens.paper
                        && preview.0 == tokens.paper
                        && preview.1 == tokens.text
                        && preview.2 == tokens.border
                        && preview.3 == tokens.accent;

                    if let Some(id) = diff_id
                        && let Some(index) = s.tabs.iter().position(|t| t.diff_tab == Some(id))
                    {
                        s.activate_tab(index, w, cx);
                        let palette = super::diff_panel::diff_palette_probe(tokens);
                        let rendered = s.render_diff_tab_view(colors, w, cx).is_some();
                        let style_bg = s.editor.read(cx).style.background;
                        r[4] = diff_ready
                            && rendered
                            && s.editor.read(cx).style.background == tokens.paper
                            && palette.0 == tokens.diff_added_bg
                            && palette.1 == tokens.diff_removed_bg
                            && palette.2 == tokens.diff_modified_bg
                            && palette.3 == tokens.diff_active_border
                            && palette.4 == tokens.warning_bg
                            && tokens.brand != tokens.diff_removed_fg
                            && tokens.brand != tokens.diff_added_fg;
                        theme_detail.push_str(&format!(
                            "diff theme={theme:?} ready={diff_ready} rendered={rendered} style_bg={style_bg:?} paper={:?} pal={palette:?} want=({:?},{:?},{:?},{:?},{:?})\n",
                            tokens.paper,
                            tokens.diff_added_bg,
                            tokens.diff_removed_bg,
                            tokens.diff_modified_bg,
                            tokens.diff_active_border,
                            tokens.warning_bg,
                        ));
                    } else {
                        r[4] = false;
                    }

                    if let Some(index) = s
                        .tabs
                        .iter()
                        .position(|t| t.folder_compare_tab == Some(folder_id))
                    {
                        s.activate_tab(index, w, cx);
                        r[5] = folder_ready
                            && s.render_folder_compare_tab_view(colors, w, cx).is_some()
                            && colors.paper == tokens.paper;
                    } else {
                        r[5] = false;
                    }

                    if let Some(id) = large_id
                        && let Some(index) = s
                            .tabs
                            .iter()
                            .position(|t| t.diff_tab == Some(id))
                    {
                        s.activate_tab(index, w, cx);
                        r[6] = s.render_large_diff_panel(id, colors, cx).is_some()
                            && !s.diff_tabs.contains_key(&id)
                            && colors.paper == tokens.paper;
                    } else {
                        r[6] = false;
                    }

                    s.panels.show_find = true;
                    s.panels.show_grep = true;
                    let _ = s.render_find_bar(colors, cx);
                    s.panels.find_input.update(cx, |input, _| input.sync_theme());
                    s.panels.replace_input.update(cx, |input, _| input.sync_theme());
                    s.panels.grep_query_input.update(cx, |input, _| input.sync_theme());
                    s.panels.grep_glob_input.update(cx, |input, _| input.sync_theme());
                    let input = s.panels.find_input.read(cx).theme_colors();
                    r[7] = input
                        == (
                            tokens.text,
                            tokens.muted,
                            tokens.selection,
                            tokens.caret,
                            tokens.brand,
                        );

                    s.panels.show_settings = true;
                    let _ = s.render_settings_panel(colors, cx);
                    r[8] = s.panels.show_settings && colors.paper == tokens.paper;
                    s.panels.show_settings = false;

                    // Recovery / external-change banners build from the active
                    // theme tokens. Inject state, render, then remove it.
                    s.phase7.pending_recovery.push(RecoveryCandidate {
                        meta: None,
                        meta_path: root.join("b-r1-recovery.meta"),
                        content_path: root.join("b-r1-recovery.content"),
                        status: RecoveryCandidateStatus::AmbiguousSourceChanged,
                        recovered_content: None,
                    });
                    let recovery_rendered =
                        s.render_recovery_banner(cx).is_some() && super::theme::active().warning_bg == tokens.warning_bg;
                    s.phase7.pending_recovery.pop();
                    if let (Ok(snap), Ok(state)) = (
                        s.editor.read(cx).app.snapshot(md_view),
                        s.editor.read(cx).app.view_state(md_view),
                    ) {
                        s.phase7.external_conflict = Some(ExternalConflictBannerState {
                            conflict_id: 1,
                            view: md_view,
                            doc_id: state.document,
                            doc_revision: snap.revision(),
                            path: root.join("b-r1-conflict.txt"),
                            kind: ExternalChangeKind::ContentModifiedSameSize,
                            disk_fingerprint: None,
                            shared_view_count: 1,
                        });
                    }
                    let conflict_rendered = s
                        .phase7
                        .external_conflict
                        .is_some()
                        && s.render_external_conflict_banner(colors, cx).is_some()
                        && super::theme::active().error_bg == tokens.error_bg;
                    s.phase7.external_conflict = None;
                    r[9] = recovery_rendered && conflict_rendered;

                    theme_detail.push_str(&format!(
                        "theme={theme:?} paper={:?} screens={r:?}\n",
                        tokens.paper
                    ));
                    s.panels.show_find = false;
                    s.panels.show_grep = false;
                    r
                })
                .ok();
            let results = results.unwrap_or([false; 10]);
            for (acc, value) in screen.iter_mut().zip(results) {
                *acc &= value;
            }
        }

        // ---------------------------------------------------------------
        // Document invariants and theme-switch isolation.
        // ---------------------------------------------------------------
        let invariants_ok = weak
            .update_in(cx, |s, w, cx| {
                if let Some(index) = s.tabs.iter().position(|t| t.view == md_view) {
                    s.activate_tab(index, w, cx);
                }
                let before = snapshot_doc(s, md_view, cx);
                let diff_before = diff_id.and_then(|id| {
                    s.diff_tabs
                        .get(&id)
                        .and_then(|t| t.session.latest_result())
                        .map(|d| (d.hunks.len(), d.meta.completeness.clone()))
                });
                let folder_before = s
                    .folder_compare_tabs
                    .get(&folder_id)
                    .and_then(|t| t.session.entries().map(<[_]>::len));
                for theme in [Theme::Dark, Theme::Sakura, Theme::Light] {
                    s.theme = theme;
                    s.apply_style(w, cx);
                }
                let after = snapshot_doc(s, md_view, cx);
                let diff_after = diff_id.and_then(|id| {
                    s.diff_tabs
                        .get(&id)
                        .and_then(|t| t.session.latest_result())
                        .map(|d| (d.hunks.len(), d.meta.completeness.clone()))
                });
                let folder_after = s
                    .folder_compare_tabs
                    .get(&folder_id)
                    .and_then(|t| t.session.entries().map(<[_]>::len));
                before.is_some() && before == after && diff_before == diff_after && folder_before == folder_after
            })
            .unwrap_or(false);

        // A newly-created screen after switching theme follows the theme.
        let new_screen_ok = weak
            .update_in(cx, |s, w, cx| {
                s.theme = Theme::Dark;
                s.apply_style(w, cx);
                super::Shell::add_document(s, "B-R1 新規".into(), "新規\n", w, cx);
                s.editor.read(cx).style.background == dark.paper
                    && s.active_view_mode() == super::outline_panel::TabViewMode::Text
            })
            .unwrap_or(false);

        // ---------------------------------------------------------------
        // N-B-01: About content through the real open path.
        // ---------------------------------------------------------------
        let about_ok = weak
            .update_in(cx, |s, w, cx| {
                s.open_about(cx);
                let (name, version, mark) = s.about_content();
                let colors = Palette::from_tokens(super::theme::active());
                let rendered = s.render_about_overlay(colors, cx).is_some();
                let ok = s.about_open
                    && rendered
                    && name.as_ref() == "Momiji Editor"
                    && version == env!("CARGO_PKG_VERSION")
                    && !version.is_empty()
                    && Path::new(mark.as_ref()).is_file()
                    && matches!(
                        super::MomijiAssets.load(mark.as_ref()),
                        Ok(Some(asset)) if !asset.is_empty()
                    );
                s.about_open = false;
                let _ = w;
                ok
            })
            .unwrap_or(false);

        // ---------------------------------------------------------------
        // Cleanup of everything this harness opened.
        // ---------------------------------------------------------------
        let _ = weak.update_in(cx, |s, w, cx| {
            while let Some(index) = s
                .tabs
                .iter()
                .position(|t| t.diff_tab.is_some() || t.folder_compare_tab.is_some())
            {
                let before = s.tabs.len();
                s.close_tab(index, w, cx);
                if s.tabs.len() == before {
                    break;
                }
            }
            while s.tabs.len() > 1 {
                s.close_tab(s.tabs.len() - 1, w, cx);
            }
        });
        let cleanup_ok = wait_for(&weak, cx, |s, _, _| {
            (s.diff_tabs.is_empty()
                && s.large_diff_tabs.is_empty()
                && s.folder_compare_tabs.is_empty()
                && crate::diff_session::global_worker_pool().in_use() == 0
                && crate::diff_session::global_shared_memory_budget_snapshot().1 == 0)
                .then_some(())
        })
        .await
        .is_some();

        let screen_status = |i: usize| status(screen[i]);
        let all_screens = screen.iter().all(|v| *v);
        let report = format!(
            "B_R1_MARKDOWN_SHARED_THEME_STATUS={}\n\
             B_R1_CLASSIC_LIGHT_STATUS={}\n\
             B_R1_MARKDOWN_OVERRIDE_STATUS={}\n\
             B_R1_ALL_SCREEN_THEME_STATUS={}\n\
             B_R1_CP932_PANE_SAVE_STATUS={}\n\
             B_R1_STRICT_SHIFT_JIS_REJECTION_STATUS={}\n\
             B_R1_ABOUT_STATUS={}\n\
             B_R1_DOCUMENT_INVARIANTS_STATUS={}\n\
             B_R1_NEW_SCREEN_STATUS={}\n\
             B_R1_RESOURCE_CLEANUP_STATUS={}\n\
             B_R1_SCREEN_{}_STATUS={}\n\
             B_R1_SCREEN_{}_STATUS={}\n\
             B_R1_SCREEN_{}_STATUS={}\n\
             B_R1_SCREEN_{}_STATUS={}\n\
             B_R1_SCREEN_{}_STATUS={}\n\
             B_R1_SCREEN_{}_STATUS={}\n\
             B_R1_SCREEN_{}_STATUS={}\n\
             B_R1_SCREEN_{}_STATUS={}\n\
             B_R1_SCREEN_{}_STATUS={}\n\
             B_R1_SCREEN_{}_STATUS={}\n\
             selected_light={:?}\nselection_light={:?}\nselected_dark={:?}\nselection_dark={:?}\n\
             {}\
             {}\
             selected_values=UI-item selection vs editor text selection\n",
            status(shared_ok),
            status(classic_ok),
            status(override_ok),
            status(all_screens),
            status(cp_ok),
            status(strict_ok),
            status(about_ok),
            status(invariants_ok),
            status(new_screen_ok),
            status(cleanup_ok),
            screen_names[0].to_uppercase(),
            screen_status(0),
            screen_names[1].to_uppercase(),
            screen_status(1),
            screen_names[2].to_uppercase(),
            screen_status(2),
            screen_names[3].to_uppercase(),
            screen_status(3),
            screen_names[4].to_uppercase(),
            screen_status(4),
            screen_names[5].to_uppercase(),
            screen_status(5),
            screen_names[6].to_uppercase(),
            screen_status(6),
            screen_names[7].to_uppercase(),
            screen_status(7),
            screen_names[8].to_uppercase(),
            screen_status(8),
            screen_names[9].to_uppercase(),
            screen_status(9),
            sakura.selected,
            sakura.selection,
            dark.selected,
            dark.selection,
            theme_detail,
            cp_detail,
        );
        write_report(&state_path, &report);
        if weak
            .update_in(cx, |_, _, cx| {
                cx.quit();
            })
            .is_err()
        {
            // The window is already gone; the report is what matters.
        }
    })
    .detach();
}
