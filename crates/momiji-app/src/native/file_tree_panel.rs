// SPDX-License-Identifier: Apache-2.0

//! S41: Independent File Tree left-pane UI for Momiji Editor.
//!
//! - Completely independent of Outline state (separate model, selection, focus, and async scan).
//! - In Outline mode, Outline remains the primary default left-pane view; when both are enabled,
//!   a minimal switcher lets the user flip between Outline and File Tree cleanly.
//! - Uses `momiji_app::file_tree::scan_directory_safe` (`SafeDir`-backed) on GPUI's background
//!   executor with cooperative `AtomicBool` cancellation and request-ID staleness protection.
//! - Opens clicked/Enter-selected files through the existing safe file-open path (or activates
//!   an already-open tab for the same path).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui::prelude::*;
use gpui::{Context, FocusHandle, KeyDownEvent, SharedString, Window, div, px};

use crate::file_tree::{
    DirWatchStamp, FileTreeEntryKind, FileTreeError, FileTreeModel, FileTreeOptions,
    WatchPollOutcome, format_exclude_list, parse_exclude_list, poll_watched_dirs_safe,
    scan_directory_safe,
};
use crate::settings::{
    FILE_TREE_EXCLUDE_KEY, FILE_TREE_ROOT_KEY, FILE_TREE_SHOW_HIDDEN_KEY, Language,
};

use super::outline_panel::TabViewMode;
use super::{Palette, Shell, files};

pub(super) struct FileTreePaneState {
    pub(super) visible: bool,
    /// When both Outline and File Tree are visible in Outline mode, true displays File Tree.
    pub(super) prefer_over_outline: bool,
    pub(super) model: FileTreeModel,
    pub(super) focus: FocusHandle,
    pub(super) scanning: bool,
    pub(super) scan_request_id: u64,
    pub(super) scan_cancel: Option<Arc<AtomicBool>>,
    pub(super) watch_generation: u64,
    pub(super) watch_cancel: Option<Arc<AtomicBool>>,
    pub(super) watch_stamps: BTreeMap<PathBuf, DirWatchStamp>,
    pub(super) watch_unavailable_notified: bool,
    pub(super) width: f32,
}

impl FileTreePaneState {
    pub(super) fn new(
        initial_root: Option<PathBuf>,
        show_hidden: bool,
        exclude_raw: &str,
        cx: &mut Context<Shell>,
    ) -> Self {
        let mut model = FileTreeModel {
            options: FileTreeOptions {
                show_hidden,
                exclude_names: parse_exclude_list(exclude_raw),
                ..FileTreeOptions::default()
            },
            ..FileTreeModel::default()
        };
        if let Some(root) = initial_root
            && !super::network_guard::is_known_network_path(&root)
            && root.is_dir()
        {
            model.set_root(Some(root));
        }
        Self {
            visible: false,
            prefer_over_outline: false,
            model,
            focus: cx.focus_handle(),
            scanning: false,
            scan_request_id: 0,
            scan_cancel: None,
            watch_generation: 0,
            watch_cancel: None,
            watch_stamps: BTreeMap::new(),
            watch_unavailable_notified: false,
            width: 240.0,
        }
    }
}

impl Drop for FileTreePaneState {
    fn drop(&mut self) {
        if let Some(cancel) = self.scan_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        if let Some(cancel) = self.watch_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
    }
}

impl Shell {
    pub(super) fn toggle_file_tree_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let is_outline =
            self.active_view_mode() == TabViewMode::Outline && self.outline.pane_visible;
        if is_outline {
            if self.file_tree.visible && self.file_tree.prefer_over_outline {
                self.file_tree.visible = false;
                self.file_tree.prefer_over_outline = false;
            } else {
                self.file_tree.visible = true;
                self.file_tree.prefer_over_outline = true;
            }
        } else {
            self.file_tree.visible = !self.file_tree.visible;
        }
        if self.file_tree.visible {
            if self.file_tree.model.root.is_some() {
                if !self.file_tree.model.children.contains_key(Path::new("")) {
                    self.file_tree_refresh_all(window, cx);
                }
                if self.file_tree.watch_cancel.is_none() {
                    self.start_file_tree_watcher(window, cx);
                }
            }
            self.file_tree.focus.focus(window);
        } else {
            self.stop_file_tree_watcher();
            self.focus_editor(window, cx);
        }
        cx.notify();
    }

    pub(super) fn file_tree_open_folder_dialog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.prompting {
            return;
        }
        self.prompting = true;
        let pick = files::pick_directory(cx, self.language);
        cx.spawn_in(window, async move |weak, cx| {
            let picked = pick.await;
            let _ = weak.update_in(cx, |s, w, cx| {
                s.prompting = false;
                match picked {
                    Ok(Some(path)) => s.file_tree_set_root(path, w, cx),
                    Ok(None) => {}
                    Err(_) => {
                        s.notice = Some(
                            s.t(
                                "フォルダ選択ダイアログを開けませんでした",
                                "Failed to open folder chooser",
                            )
                            .into(),
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn stop_file_tree_watcher(&mut self) {
        self.file_tree.watch_generation = self.file_tree.watch_generation.wrapping_add(1);
        if let Some(cancel) = self.file_tree.watch_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.file_tree.watch_stamps.clear();
        self.file_tree.watch_unavailable_notified = false;
    }

    /// Starts the bounded, debounced background watcher for the currently selected file-tree root
    /// and its expanded subdirectories only (B-R1-02).
    pub(super) fn start_file_tree_watcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stop_file_tree_watcher();
        if self.file_tree.model.root.is_none() || !self.file_tree.visible {
            return;
        }
        let generation = self.file_tree.watch_generation;
        let cancel = Arc::new(AtomicBool::new(false));
        self.file_tree.watch_cancel = Some(cancel.clone());
        let bg = cx.background_executor().clone();

        cx.spawn_in(window, async move |weak, cx| {
            loop {
                bg.timer(Duration::from_millis(250)).await;
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                let snapshot = weak
                    .update(cx, |s, _| {
                        if s.file_tree.watch_generation != generation || !s.file_tree.visible {
                            return None;
                        }
                        let root = s.file_tree.model.root.clone()?;
                        Some((
                            root,
                            s.file_tree.model.watched_dirs(),
                            s.file_tree.watch_stamps.clone(),
                            s.file_tree.model.options.clone(),
                        ))
                    })
                    .ok()
                    .flatten();
                let Some((root, watched_dirs, prev_stamps, options)) = snapshot else {
                    if weak.upgrade().is_none() || cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    continue;
                };

                let poll_cancel = cancel.clone();
                let root_for_poll = root.clone();
                let outcome = bg
                    .spawn(async move {
                        poll_watched_dirs_safe(
                            &root_for_poll,
                            &watched_dirs,
                            &prev_stamps,
                            Some(&poll_cancel),
                        )
                    })
                    .await;

                if cancel.load(Ordering::Relaxed) {
                    break;
                }

                match outcome {
                    WatchPollOutcome::Cancelled => break,
                    WatchPollOutcome::Unavailable(err) => {
                        let ok = weak
                            .update(cx, |s, cx| {
                                if s.file_tree.watch_generation != generation {
                                    return;
                                }
                                if !s.file_tree.watch_unavailable_notified {
                                    s.file_tree.watch_unavailable_notified = true;
                                    s.notice = Some(SharedString::from(format!(
                                        "{}: {err}",
                                        s.t(
                                            "ファイルツリーの自動監視を利用できません（手動更新は引き続き利用可能）",
                                            "File tree auto-watch unavailable (manual refresh remains available)"
                                        )
                                    )));
                                    cx.notify();
                                }
                            })
                            .is_ok();
                        if !ok {
                            break;
                        }
                    }
                    WatchPollOutcome::Polled {
                        changed_dirs,
                        missing_dirs,
                        next_stamps,
                    } => {
                        if changed_dirs.is_empty() && missing_dirs.is_empty() {
                            let ok = weak
                                .update(cx, |s, _| {
                                    if s.file_tree.watch_generation == generation {
                                        s.file_tree.watch_stamps = next_stamps;
                                    }
                                })
                                .is_ok();
                            if !ok {
                                break;
                            }
                            continue;
                        }

                        // Debounce burst external changes into a single background partial rescan.
                        bg.timer(Duration::from_millis(120)).await;
                        if cancel.load(Ordering::Relaxed) {
                            break;
                        }

                        let scan_cancel = cancel.clone();
                        let rescan_root = root.clone();
                        let rescan_dirs = changed_dirs;
                        let results = bg
                            .spawn(async move {
                                let mut out = Vec::with_capacity(rescan_dirs.len());
                                for rel in rescan_dirs {
                                    if scan_cancel.load(Ordering::Relaxed) {
                                        break;
                                    }
                                    if let Ok(res) = scan_directory_safe(
                                        &rescan_root,
                                        &rel,
                                        &options,
                                        Some(&scan_cancel),
                                    ) {
                                        out.push(res);
                                    }
                                }
                                out
                            })
                            .await;

                        if cancel.load(Ordering::Relaxed) {
                            break;
                        }

                        let ok = weak
                            .update(cx, |s, cx| {
                                if s.file_tree.watch_generation != generation {
                                    return;
                                }
                                s.file_tree.watch_stamps = next_stamps;
                                s.file_tree.watch_unavailable_notified = false;
                                if s.file_tree.model.apply_watched_updates(
                                    generation,
                                    s.file_tree.watch_generation,
                                    results,
                                    &missing_dirs,
                                ) {
                                    cx.notify();
                                }
                            })
                            .is_ok();
                        if !ok {
                            break;
                        }
                    }
                }
            }
        })
        .detach();
    }

    pub(super) fn file_tree_set_root(
        &mut self,
        root: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Phase 8-6-NAS-FREEZE: no I/O on a path under a known network mount.
        if super::network_guard::is_known_network_path(&root) {
            self.refuse_network_location(cx);
            return;
        }
        self.stop_file_tree_watcher();
        self.file_tree.model.set_root(Some(root));
        self.file_tree.visible = true;
        if self.active_view_mode() == TabViewMode::Outline {
            self.file_tree.prefer_over_outline = true;
        }
        self.save_file_tree_settings_to_layer();
        self.save_user_settings_to_disk();
        self.file_tree_refresh_all(window, cx);
        self.start_file_tree_watcher(window, cx);
        self.file_tree.focus.focus(window);
        cx.notify();
    }

    pub(super) fn save_file_tree_settings_to_layer(&mut self) {
        let entries = self.user_settings_layer.entries_mut();
        if let Some(root) = &self.file_tree.model.root {
            entries.insert(
                FILE_TREE_ROOT_KEY.into(),
                root.to_string_lossy().into_owned(),
            );
        } else {
            entries.insert(FILE_TREE_ROOT_KEY.into(), String::new());
        }
        entries.insert(
            FILE_TREE_SHOW_HIDDEN_KEY.into(),
            self.file_tree.model.options.show_hidden.to_string(),
        );
        entries.insert(
            FILE_TREE_EXCLUDE_KEY.into(),
            format_exclude_list(&self.file_tree.model.options.exclude_names),
        );
    }

    pub(super) fn file_tree_toggle_hidden(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.file_tree.model.options.show_hidden = !self.file_tree.model.options.show_hidden;
        self.save_file_tree_settings_to_layer();
        self.save_user_settings_to_disk();
        self.file_tree_refresh_all(window, cx);
    }

    pub(super) fn file_tree_refresh_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.file_tree.model.root.clone() else {
            return;
        };
        if let Some(cancel) = self.file_tree.scan_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.file_tree.scan_request_id = self.file_tree.scan_request_id.wrapping_add(1);
        let req_id = self.file_tree.scan_request_id;
        let cancel = Arc::new(AtomicBool::new(false));
        self.file_tree.scan_cancel = Some(cancel.clone());
        self.file_tree.scanning = true;
        self.file_tree.model.last_error = None;

        let options = self.file_tree.model.options.clone();
        let expanded: Vec<PathBuf> = self.file_tree.model.expanded.iter().cloned().collect();
        let bg = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            let outcome = bg
                .spawn(async move {
                    let root_res =
                        scan_directory_safe(&root, Path::new(""), &options, Some(&cancel))?;
                    let mut all = vec![root_res];
                    for rel in expanded {
                        if cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        if let Ok(res) = scan_directory_safe(&root, &rel, &options, Some(&cancel)) {
                            all.push(res);
                        }
                    }
                    Ok::<_, FileTreeError>(all)
                })
                .await;
            let _ = weak.update_in(cx, |s, _, cx| {
                if s.file_tree.scan_request_id != req_id {
                    return;
                }
                s.file_tree.scanning = false;
                s.file_tree.scan_cancel = None;
                match outcome {
                    Ok(results) => {
                        s.file_tree.model.children.clear();
                        s.file_tree.model.permission_denied_dirs.clear();
                        s.file_tree.model.truncated_dirs.clear();
                        for res in results {
                            s.file_tree.model.apply_scan_result(res);
                        }
                        s.file_tree.model.last_error = None;
                    }
                    Err(err) => {
                        s.file_tree.model.last_error = Some(match err {
                            FileTreeError::SymlinkRoot => s
                                .t(
                                    "シンボリックリンクのルートフォルダは安全のため拒否しました",
                                    "Refused symlink root directory for safety",
                                )
                                .to_owned(),
                            FileTreeError::PermissionDenied => s
                                .t("フォルダへのアクセス権限がありません", "Permission denied")
                                .to_owned(),
                            FileTreeError::NotFound => s
                                .t("フォルダが見つかりません", "Folder not found")
                                .to_owned(),
                            other => other.to_string(),
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn file_tree_scan_dir_async(
        &mut self,
        rel_dir: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = self.file_tree.model.root.clone() else {
            return;
        };
        let req_id = self.file_tree.scan_request_id;
        let options = self.file_tree.model.options.clone();
        let cancel = self
            .file_tree
            .scan_cancel
            .clone()
            .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let bg = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            let outcome = bg
                .spawn(async move { scan_directory_safe(&root, &rel_dir, &options, Some(&cancel)) })
                .await;
            let _ = weak.update_in(cx, |s, _, cx| {
                if s.file_tree.scan_request_id != req_id {
                    return;
                }
                match outcome {
                    Ok(res) => {
                        s.file_tree.model.apply_scan_result(res);
                    }
                    Err(err) => {
                        s.notice = Some(SharedString::from(format!(
                            "{}: {err}",
                            s.t("フォルダ読み込み失敗", "Failed to read folder")
                        )));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn file_tree_toggle_dir(
        &mut self,
        rel_path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.file_tree.model.selected = Some(rel_path.clone());
        if self.file_tree.model.is_expanded(&rel_path) {
            self.file_tree.model.collapse(&rel_path);
        } else {
            self.file_tree.model.expand(rel_path.clone());
            if !self.file_tree.model.children.contains_key(&rel_path) {
                self.file_tree_scan_dir_async(rel_path, window, cx);
            }
        }
        cx.notify();
    }

    pub(super) fn file_tree_activate_row(
        &mut self,
        rel_path: PathBuf,
        kind: FileTreeEntryKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.file_tree.model.selected = Some(rel_path.clone());
        match kind {
            FileTreeEntryKind::Directory => {
                self.file_tree_toggle_dir(rel_path, window, cx);
            }
            FileTreeEntryKind::SymlinkSkipped => {
                self.notice = Some(
                    self.t(
                        "シンボリックリンクは安全契約によりファイルツリーから開きません",
                        "Symlinks are not opened from the file tree for safety",
                    )
                    .into(),
                );
                cx.notify();
            }
            FileTreeEntryKind::File => {
                if self.refuse_while_composing(cx) {
                    return;
                }
                let Some(full_path) = self.file_tree.model.resolve_open_path(&rel_path) else {
                    return;
                };
                // Activate existing tab if this exact file is already open.
                let existing_idx = {
                    let ed = self.editor.read(cx);
                    self.tabs.iter().position(|tab| {
                        ed.app
                            .file_info(tab.view)
                            .ok()
                            .and_then(|info| info.path)
                            .is_some_and(|p| p == full_path)
                    })
                };
                if let Some(idx) = existing_idx {
                    self.activate_tab(idx, window, cx);
                } else {
                    // Phase 8-8-3: the shared duplicate check also catches the same file
                    // reached through another path spelling.
                    self.open_path_dedup(full_path, window, cx);
                }
            }
        }
    }

    fn handle_file_tree_key(
        &mut self,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match ev.keystroke.key.as_str() {
            "down" => {
                self.file_tree.model.select_relative(1);
                cx.stop_propagation();
                cx.notify();
            }
            "up" => {
                self.file_tree.model.select_relative(-1);
                cx.stop_propagation();
                cx.notify();
            }
            "right" => {
                if let Some(sel) = self.file_tree.model.selected.clone() {
                    let rows = self.file_tree.model.visible_rows();
                    if let Some(row) = rows.into_iter().find(|r| r.rel_path == sel)
                        && row.kind == FileTreeEntryKind::Directory
                        && !row.expanded
                    {
                        self.file_tree_toggle_dir(sel, window, cx);
                    }
                }
                cx.stop_propagation();
            }
            "left" => {
                if let Some(sel) = self.file_tree.model.selected.clone() {
                    if self.file_tree.model.is_expanded(&sel) {
                        self.file_tree.model.collapse(&sel);
                    } else if let Some(parent) = sel.parent()
                        && !parent.as_os_str().is_empty()
                    {
                        self.file_tree.model.selected = Some(parent.to_path_buf());
                    }
                }
                cx.stop_propagation();
                cx.notify();
            }
            "enter" => {
                if let Some(sel) = self.file_tree.model.selected.clone() {
                    let rows = self.file_tree.model.visible_rows();
                    if let Some(row) = rows.into_iter().find(|r| r.rel_path == sel) {
                        self.file_tree_activate_row(row.rel_path, row.kind, window, cx);
                    }
                }
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    pub(super) fn should_show_file_tree_pane(&self) -> bool {
        if !self.file_tree.visible {
            return false;
        }
        let is_outline =
            self.active_view_mode() == TabViewMode::Outline && self.outline.pane_visible;
        if is_outline {
            self.file_tree.prefer_over_outline
        } else {
            true
        }
    }

    pub(super) fn render_file_tree_pane(
        &self,
        colors: Palette,
        _window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        if !self.should_show_file_tree_pane() {
            return None;
        }
        let is_outline =
            self.active_view_mode() == TabViewMode::Outline && self.outline.pane_visible;
        let root_label: SharedString = self
            .file_tree
            .model
            .root
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.t("フォルダ未選択", "No folder open").to_owned())
            .into();
        let rows = self.file_tree.model.visible_rows();
        let selected = self.file_tree.model.selected.clone();

        let mut list = div()
            .id("file-tree-list")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .py(px(4.));

        if let Some(err) = &self.file_tree.model.last_error {
            list = list.child(
                div()
                    .px(px(10.))
                    .py(px(6.))
                    .text_size(px(11.5))
                    .text_color(colors.accent)
                    .child(err.clone()),
            );
        } else if self.file_tree.model.root.is_none() {
            list = list.child(
                div()
                    .px(px(10.))
                    .py(px(12.))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .text_size(px(12.))
                    .text_color(colors.secondary)
                    .child(self.t(
                        "フォルダを選択するとファイル階層を表示します",
                        "Choose a folder to browse files",
                    ))
                    .child(
                        div()
                            .id("file-tree-empty-open")
                            .px(px(10.))
                            .py(px(4.))
                            .rounded(px(4.))
                            .border_1()
                            .border_color(colors.border)
                            .bg(colors.paper)
                            .text_color(colors.text)
                            .cursor_pointer()
                            .on_click(cx.listener(|s, _, w, cx| {
                                s.file_tree_open_folder_dialog(w, cx);
                            }))
                            .child(self.t("フォルダを開く…", "Open Folder…")),
                    ),
            );
        } else if rows.is_empty() {
            list = list.child(
                div()
                    .px(px(10.))
                    .py(px(8.))
                    .text_size(px(11.5))
                    .text_color(colors.secondary)
                    .child(if self.file_tree.scanning {
                        self.t("読み込み中…", "Loading…")
                    } else {
                        self.t("表示できるファイルがありません", "No files to display")
                    }),
            );
        } else {
            for (idx, row) in rows.into_iter().enumerate() {
                let is_sel = selected.as_ref() == Some(&row.rel_path);
                let icon = match row.kind {
                    FileTreeEntryKind::Directory => {
                        if row.expanded {
                            "▾"
                        } else {
                            "▸"
                        }
                    }
                    FileTreeEntryKind::File => "·",
                    FileTreeEntryKind::SymlinkSkipped => "↪",
                };
                let mut label = row.name.clone();
                if row.permission_denied {
                    label.push_str(if self.language == Language::Japanese {
                        " (権限なし)"
                    } else {
                        " (no access)"
                    });
                } else if row.truncated {
                    label.push_str(" …");
                }
                let rel_click = row.rel_path.clone();
                let kind_click = row.kind;
                list = list.child(
                    div()
                        .id(("file-tree-row", idx))
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .pl(px(8. + (row.depth as f32) * 14.))
                        .pr(px(8.))
                        .py(px(3.))
                        .cursor_pointer()
                        .text_size(px(12.))
                        .bg(if is_sel {
                            colors.selected
                        } else {
                            colors.gutter
                        })
                        .text_color(if row.kind == FileTreeEntryKind::SymlinkSkipped {
                            colors.secondary
                        } else {
                            colors.text
                        })
                        .hover(|s| s.bg(colors.chrome))
                        .on_click(cx.listener(move |s, _, w, cx| {
                            s.file_tree.focus.focus(w);
                            s.file_tree_activate_row(rel_click.clone(), kind_click, w, cx);
                        }))
                        .child(div().w(px(12.)).text_color(colors.secondary).child(icon))
                        .child(div().flex_1().truncate().child(label)),
                );
            }
        }

        let switcher = if is_outline {
            Some(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .px(px(6.))
                    .py(px(4.))
                    .border_b_1()
                    .border_color(colors.border)
                    .bg(colors.chrome)
                    .text_size(px(11.))
                    .child(
                        div()
                            .id("left-pane-to-outline")
                            .px(px(6.))
                            .py(px(2.))
                            .rounded(px(3.))
                            .cursor_pointer()
                            .text_color(colors.secondary)
                            .hover(|s| s.bg(colors.paper))
                            .on_click(cx.listener(|s, _, _, cx| {
                                s.file_tree.prefer_over_outline = false;
                                cx.notify();
                            }))
                            .child(self.t("アウトライン", "Outline")),
                    )
                    .child(
                        div()
                            .px(px(6.))
                            .py(px(2.))
                            .rounded(px(3.))
                            .bg(colors.paper)
                            .text_color(colors.text)
                            .child(self.t("ファイル", "Files")),
                    ),
            )
        } else {
            None
        };

        Some(
            div()
                .w(px(self.file_tree.width))
                .flex_shrink_0()
                .flex()
                .flex_col()
                .min_h_0()
                .bg(colors.gutter)
                .border_r_1()
                .border_color(colors.border)
                .track_focus(&self.file_tree.focus)
                .on_key_down(cx.listener(|s, ev: &KeyDownEvent, w, cx| {
                    s.handle_file_tree_key(ev, w, cx);
                }))
                .children(switcher)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(4.))
                        .px(px(8.))
                        .py(px(5.))
                        .border_b_1()
                        .border_color(colors.border)
                        .bg(colors.chrome)
                        .text_size(px(11.5))
                        .child(div().flex_1().truncate().child(root_label))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(3.))
                                .child(
                                    div()
                                        .id("ft-open-btn")
                                        .px(px(5.))
                                        .py(px(1.))
                                        .rounded(px(3.))
                                        .border_1()
                                        .border_color(colors.border)
                                        .bg(colors.paper)
                                        .cursor_pointer()
                                        .on_click(cx.listener(|s, _, w, cx| {
                                            s.file_tree_open_folder_dialog(w, cx);
                                        }))
                                        .child(self.t("変更", "Open")),
                                )
                                .child(
                                    div()
                                        .id("ft-refresh-btn")
                                        .px(px(5.))
                                        .py(px(1.))
                                        .rounded(px(3.))
                                        .border_1()
                                        .border_color(colors.border)
                                        .bg(colors.paper)
                                        .cursor_pointer()
                                        .on_click(cx.listener(|s, _, w, cx| {
                                            s.file_tree_refresh_all(w, cx);
                                        }))
                                        .child(self.t("更新", "↻")),
                                )
                                .child(
                                    div()
                                        .id("ft-hidden-btn")
                                        .px(px(5.))
                                        .py(px(1.))
                                        .rounded(px(3.))
                                        .border_1()
                                        .border_color(colors.border)
                                        .bg(if self.file_tree.model.options.show_hidden {
                                            colors.selected
                                        } else {
                                            colors.paper
                                        })
                                        .cursor_pointer()
                                        .on_click(cx.listener(|s, _, w, cx| {
                                            s.file_tree_toggle_hidden(w, cx);
                                        }))
                                        .child(".*"),
                                ),
                        ),
                )
                .child(list),
        )
    }
}
