// SPDX-License-Identifier: Apache-2.0

use std::path::{Path, PathBuf};

use gpui::{Context, PromptLevel, SharedString, Window};
use momiji_storage::{Encoding, LineEnding};

use super::{Shell, Tab, files};
use crate::{AppError, CommandArgs, CommandId, CommandResult, DocumentId, Mode, ViewId};

#[derive(Clone, Debug)]
pub(super) enum PendingSaveAsStage {
    Probing,
    AwaitingApproval {
        probed_mount: momiji_storage::MountIdentity,
    },
    ReverifyingApproval,
}

#[derive(Clone, Debug)]
pub(super) struct PendingSaveAs {
    pub(super) request_id: u64,
    pub(super) view: ViewId,
    pub(super) doc_id: DocumentId,
    pub(super) dest_path: PathBuf,
    pub(super) stage: PendingSaveAsStage,
    /// Phase 8-8-1: the encoding chosen for this Save As, if any.
    pub(super) encoding: Option<crate::SaveEncoding>,
}

impl Shell {
    pub(super) fn format_label(&self, cx: &gpui::App) -> SharedString {
        let editor = self.editor.read(cx);
        let label = editor.app.file_info(editor.view).map_or_else(
            |_| "UTF-8 · LF".to_owned(),
            |info| {
                format!(
                    "{} · {}",
                    files::encoding_with_bom_label(info.encoding, info.has_bom, self.language),
                    files::newline_label(
                        editor
                            .app
                            .line_endings(editor.view)
                            .unwrap_or(info.original_line_endings),
                        self.language
                    )
                )
            },
        );
        label.into()
    }

    pub(super) fn dialog_failed(&mut self, cx: &mut Context<Self>) {
        self.notice = Some(files::dialog_error(self.language).into());
        cx.notify();
    }

    /// Save errors are reported with the generic texts (the NAS-specific
    /// hints were removed with the Phase 8-6-NAS-FREEZE).
    fn report_save_error(&mut self, error: AppError, cx: &mut Context<Self>) {
        self.report(error, cx);
    }

    /// Phase 8-8-1: a refused save names the unconvertible character (with its
    /// line and column while the document still holds the saved revision).
    fn report_save_failure(
        &mut self,
        view: ViewId,
        saved_generation: u64,
        error: AppError,
        chosen_encoding: Option<crate::SaveEncoding>,
        cx: &mut Context<Self>,
    ) {
        // A refused conversion is never carried over to a later overwrite from
        // the external-change banner, which writes the document's current
        // encoding: say so, so the user converts again once the conflict is
        // resolved.
        if let Some(chosen) = chosen_encoding
            && matches!(
                error,
                AppError::Save(momiji_storage::SaveError::Conflict(_))
            )
        {
            let target = files::encoding_with_bom_label(chosen.encoding, chosen.bom, self.language);
            self.report_save_error(error, cx);
            let base = self
                .notice
                .as_ref()
                .map(|n| n.to_string())
                .unwrap_or_default();
            let extra = match self.language {
                crate::settings::Language::Japanese => format!(
                    "{target} への変換は行っていません。競合を解決してから、もう一度「文字コードを指定して保存…」を実行してください。"
                ),
                crate::settings::Language::English => format!(
                    "The document was not converted to {target}. Resolve the conflict, then use Save with Encoding… again."
                ),
            };
            self.notice = Some(
                if base.is_empty() {
                    extra
                } else {
                    format!("{base} {extra}")
                }
                .into(),
            );
            cx.notify();
            return;
        }
        if chosen_encoding.is_some()
            && matches!(
                error,
                AppError::Codec(momiji_storage::CodecError::EncodingNeedsSelection)
            )
        {
            self.notice = Some(
                self.t(
                    "この文書は読み取り専用（復号できないバイトがあるか、文字コードが確定していない）のため、別の文字コードに変換して保存できません。先に「文字コードを指定して開き直す…」で正しい文字コードを選んでください。ファイルは変更していません。",
                    "This document is read-only (it has bytes that could not be decoded, or its encoding is not settled), so it cannot be converted to another encoding. Use Reopen with Encoding… to choose the right encoding first. The file is unchanged.",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        let snapshot = self
            .editor
            .read(cx)
            .app
            .snapshot(view)
            .ok()
            .filter(|snapshot| snapshot.revision().generation() == saved_generation);
        match files::describe_unconvertible(&error, snapshot.as_ref(), self.language) {
            Some(message) => {
                self.notice = Some(message.into());
                cx.notify();
            }
            None => self.report_save_error(error, cx),
        }
    }

    pub(super) fn open_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.isolated || self.prompting {
            return;
        }
        self.prompting = true;
        let picker = files::pick_open_path(cx, self.language);
        cx.spawn_in(window, async move |weak, cx| {
            let path = picker.await;
            let _ = weak.update_in(cx, |s, w, cx| {
                s.prompting = false;
                match path {
                    // Phase 8-8-3: the duplicate check (after the network refusal) selects an
                    // already-open document's tab; otherwise the dialog's own open path runs.
                    Ok(Some(path)) => s.open_path_dedup_via(path, true, w, cx),
                    Ok(None) => {}
                    Err(_) => s.dialog_failed(cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The Open dialog's load path (large-file check off the GUI thread, Markdown initial view
    /// mode, outline sidecar), reached only after the network refusal and duplicate check.
    pub(super) fn open_dialog_chosen_path(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let background = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            // Phase 8-6-2B A-04: Run large-file lstat check OFF the GUI thread.
            let p_chk = path.clone();
            let is_large = background
                .spawn(async move { super::phase7_runtime::is_large_file_path(&p_chk) })
                .await;
            if is_large {
                let _ = weak.update_in(cx, |s, w, cx| {
                    s.opening_paths.remove(&path);
                    s.open_large_file_tab(path, None, w, cx);
                });
                return;
            }
            let result = files::load(&background, path.clone(), None).await;
            let _ = weak.update_in(cx, |s, w, cx| {
                s.opening_paths.remove(&path);
                match result.and_then(|file| {
                    s.editor.update(cx, |editor, _| {
                        let document = editor.app.attach_opened(file)?;
                        editor.app.add_view(document, Mode::Text)
                    })
                }) {
                    Ok(view) => {
                        s.tabs.push(Tab::new(view, path_label(&path)));
                        let new_idx = s.tabs.len() - 1;
                        s.activate_tab(new_idx, w, cx);
                        s.register_external_watcher(view, path.clone(), w, cx);
                        s.apply_initial_view_mode(view, &path, w, cx);
                        s.spawn_async_sidecar_load(view, path.clone(), w, cx);
                        s.look_for_leftover_saves(&path, w, cx);
                    }
                    Err(error) => s.report_open_failure(error, path, w, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Resolves the authoritative save target `ViewId` for the currently active tab (A-4 §6):
    /// - For a comparison tab, ALWAYS resolves the active pane's own `ViewId` (NEVER the tab's
    ///   anchor view unconditionally) and rejects read-only panes cleanly.
    /// - For a normal tab, resolves `editor.view` and rejects read-only views.
    pub(super) fn active_save_target_view(&self, cx: &gpui::App) -> Result<ViewId, &'static str> {
        let app = &self.editor.read(cx).app;
        if let Some(diff_id) = self.active_diff_tab_id() {
            if self.large_diff_tabs.contains_key(&diff_id) {
                return Err(self.t(
                    "大容量比較は読み取り専用です",
                    "Large file comparison is read-only",
                ));
            }
            let Some(dt) = self.diff_tabs.get(&diff_id) else {
                return Err(self.t("比較タブが見つかりません", "Comparison tab not found"));
            };
            if dt.side_read_only(dt.active_pane, app) {
                return Err(self.t(
                    "アクティブペインは読み取り専用のため保存できません",
                    "Active pane is read-only and cannot be saved",
                ));
            }
            let Some(view) = dt.side_view(dt.active_pane) else {
                return Err(self.t(
                    "読み取り専用テキストペインは保存できません",
                    "Read-only text pane cannot be saved",
                ));
            };
            return Ok(view);
        }
        let view = self.editor.read(cx).view;
        if app.view_state(view).is_ok_and(|st| st.read_only) {
            return Err(self.t(
                "読み取り専用文書は保存できません",
                "Read-only document cannot be saved",
            ));
        }
        Ok(view)
    }

    pub(super) fn save_active(
        &mut self,
        alternate: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.isolated || self.prompting {
            return;
        }
        // Phase 10-4: the held text would be missing from the saved file.
        if (self.editor.read(cx).held_input.as_ref()).is_some_and(|t| !t.is_empty()) {
            self.report(crate::AppError::FilesOpening, cx);
            return;
        }
        let view = match self.active_save_target_view(cx) {
            Ok(v) => v,
            Err(msg) => {
                self.notice = Some(SharedString::from(msg));
                cx.notify();
                return;
            }
        };
        let path = self
            .editor
            .read(cx)
            .app
            .file_info(view)
            .ok()
            .and_then(|info| info.path);
        if !alternate && path.is_some() {
            self.begin_save(view, None, window, cx);
            return;
        }
        self.prompting = true;
        let picker = files::pick_save_path(cx, path.as_deref(), self.language);
        cx.spawn_in(window, async move |weak, cx| {
            let chosen = picker.await;
            let _ = weak.update_in(cx, |s, w, cx| {
                s.prompting = false;
                match chosen {
                    Ok(Some(path)) => s.begin_save(view, Some(path), w, cx),
                    Ok(None) => {}
                    Err(_) => s.dialog_failed(cx),
                }
            });
        })
        .detach();
    }

    fn is_pending_save_as_still_valid(
        &self,
        request_id: u64,
        view: ViewId,
        doc_id: DocumentId,
        cx: &gpui::App,
    ) -> bool {
        if !self
            .pending_save_as
            .as_ref()
            .is_some_and(|p| p.request_id == request_id && p.view == view && p.doc_id == doc_id)
        {
            return false;
        }
        let view_live = self.tabs.iter().any(|t| t.view == view)
            || self.diff_tabs.values().any(|dt| {
                dt.side_view(super::diff_panel::DiffPaneSide::Left) == Some(view)
                    || dt.side_view(super::diff_panel::DiffPaneSide::Right) == Some(view)
            });
        if !view_live {
            return false;
        }
        self.editor
            .read(cx)
            .app
            .view(view)
            .is_ok_and(|entry| entry.document == doc_id)
    }

    pub(super) fn invalidate_pending_save_as_for_view(&mut self, view: ViewId) {
        if self
            .pending_save_as
            .as_ref()
            .is_some_and(|p| p.view == view)
        {
            self.pending_save_as = None;
            self.save_as_request_seq = self.save_as_request_seq.wrapping_add(1);
        }
    }

    /// Cancels or confirms a pending network Save As approval (B-P8-3-R2-01).
    /// When `approved` is true, asynchronously re-verifies that the destination mount has NOT
    /// changed since the initial probe before starting `begin_save_as_approved_mount`.
    pub(super) fn confirm_pending_save_as_approval(
        &mut self,
        request_id: u64,
        approved: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.pending_save_as.clone() else {
            return;
        };
        if pending.request_id != request_id {
            return;
        }
        if !self.is_pending_save_as_still_valid(request_id, pending.view, pending.doc_id, cx) {
            self.pending_save_as = None;
            return;
        }
        let PendingSaveAsStage::AwaitingApproval { probed_mount } = pending.stage else {
            return;
        };
        if !approved {
            self.pending_save_as = None;
            self.notice = Some(
                self.t(
                    "保存先ネットワーク共有の承認がキャンセルされたため別名保存を中止しました",
                    "Network Save As cancelled before destination approval",
                )
                .into(),
            );
            cx.notify();
            return;
        }

        // Transition to ReverifyingApproval and re-probe off the GUI thread to catch any mount
        // change between initial probe and user approval (B-P8-3-R2-01 case E).
        let view = pending.view;
        let doc_id = pending.doc_id;
        let dest_path = pending.dest_path.clone();
        let encoding = pending.encoding;
        self.pending_save_as = Some(PendingSaveAs {
            request_id,
            view,
            doc_id,
            dest_path: dest_path.clone(),
            stage: PendingSaveAsStage::ReverifyingApproval,
            encoding,
        });
        let bg = cx.background_executor().clone();
        let probe_path = dest_path.clone();
        cx.spawn_in(window, async move |weak, cx| {
            let reprobed = bg
                .spawn(async move {
                    let abs = std::path::absolute(&probe_path)?;
                    let parent = abs.parent().unwrap_or(&abs);
                    momiji_storage::verify_verified_mount_with(
                        &crate::mount_runtime::AppMountProbe,
                        parent,
                    )
                    .map_err(|reason| std::io::Error::other(reason.message(false)))
                })
                .await;
            let _ = weak.update_in(cx, |s, w, cx| {
                if !s.is_pending_save_as_still_valid(request_id, view, doc_id, cx) {
                    if s.pending_save_as
                        .as_ref()
                        .is_some_and(|p| p.request_id == request_id)
                    {
                        s.pending_save_as = None;
                    }
                    return;
                }
                s.pending_save_as = None;
                match reprobed {
                    Ok(current_mount) => {
                        let change = probed_mount.compare_with(&current_mount);
                        if change.is_changed() {
                            s.mount_runtime.mark_mount_changed(
                                &dest_path,
                                change,
                                std::time::Instant::now(),
                            );
                            s.notice = Some(
                                s.t(
                                    "承認待機中に保存先のマウント状態が変化したため別名保存を中止しました",
                                    "Destination mount changed while awaiting approval; Save As aborted",
                                )
                                .into(),
                            );
                            cx.notify();
                            return;
                        }
                        s.begin_save_internal(
                            view,
                            Some((dest_path, probed_mount)),
                            encoding,
                            w,
                            cx,
                        );
                    }
                    Err(_) => {
                        s.mount_runtime.mark_mount_changed(
                            &dest_path,
                            momiji_storage::MountChangeReason::UnknownUnverified,
                            std::time::Instant::now(),
                        );
                        s.notice = Some(
                            s.t(
                                "承認後の保存先マウントを再確認できないため別名保存を中止しました",
                                "Destination mount could not be re-verified after approval; Save As aborted",
                            )
                            .into(),
                        );
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn begin_save(
        &mut self,
        view: ViewId,
        path: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.begin_save_with_encoding(view, path, None, window, cx);
    }

    /// Phase 8-8-1: [`Self::begin_save`] with an optional user-chosen encoding.
    /// Every safety step of the ordinary save (and Save As) is unchanged; only
    /// the prepared job is converted with [`crate::SaveJob::with_encoding`].
    pub(super) fn begin_save_with_encoding(
        &mut self,
        view: ViewId,
        path: Option<PathBuf>,
        encoding: Option<crate::SaveEncoding>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(dest_path) = path {
            // B-P8-3-R1-01 / B-P8-3-R2-01: Production Save As MUST asynchronously verify the
            // destination mount off the GUI thread, enforce the Save As approval boundary against
            // all known network mounts (not only the source document), and propagate
            // `Some(verified_mount)` through `SaveAsWithMount` -> `SaveTarget::Create` ->
            // `Parent` fd `fstatfs` without ever falling back to `None`.
            if !self.check_safe_save_preconditions(cx) {
                return;
            }
            // Phase 8-6-NAS-FREEZE: a destination under a known network mount
            // is refused before it is probed (statfs) or touched.
            if super::network_guard::is_known_network_path(&dest_path) {
                self.refuse_network_location(cx);
                return;
            }
            let Ok(doc_id) = self.editor.read(cx).app.view(view).map(|e| e.document) else {
                return;
            };
            let prev_mount = self
                .editor
                .read(cx)
                .app
                .document_mount_identity(view)
                .ok()
                .flatten();

            // Resolve the most specific known network mount covering `dest_path` from BOTH
            // `MountRuntime` (all tracked documents) AND the source document's own mount.
            let runtime_known = self
                .mount_runtime
                .known_network_mount_for_path(&dest_path)
                .cloned();
            let prev_known = prev_mount
                .as_ref()
                .filter(|m| {
                    m.is_network()
                        && !m.mount_point.as_os_str().is_empty()
                        && dest_path.starts_with(&m.mount_point)
                })
                .cloned();
            let known_network_mount = match (runtime_known, prev_known) {
                (Some(a), Some(b)) => {
                    if a.mount_point.as_os_str().len() >= b.mount_point.as_os_str().len() {
                        Some(a)
                    } else {
                        Some(b)
                    }
                }
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };

            // Issue a fresh monotonic Save As request ID, invalidating any stale/duplicate Save As.
            self.save_as_request_seq = self.save_as_request_seq.wrapping_add(1);
            let request_id = self.save_as_request_seq;
            self.pending_save_as = Some(PendingSaveAs {
                request_id,
                view,
                doc_id,
                dest_path: dest_path.clone(),
                stage: PendingSaveAsStage::Probing,
                encoding,
            });

            let bg = cx.background_executor().clone();
            let probe_path = dest_path.clone();
            cx.spawn_in(window, async move |weak, cx| {
                let probed = bg
                    .spawn(async move {
                        let abs = std::path::absolute(&probe_path)?;
                        let parent = abs.parent().unwrap_or(&abs);
                        momiji_storage::verify_verified_mount_with(
                            &crate::mount_runtime::AppMountProbe,
                            parent,
                        )
                        .map_err(|reason| std::io::Error::other(reason.message(false)))
                    })
                    .await;
                let _ = weak.update_in(cx, |s, w, cx| {
                    if !s.is_pending_save_as_still_valid(request_id, view, doc_id, cx) {
                        if s.pending_save_as
                            .as_ref()
                            .is_some_and(|p| p.request_id == request_id)
                        {
                            s.pending_save_as = None;
                        }
                        return;
                    }
                    match probed {
                        // Phase 8-6-NAS-FREEZE: a destination the probe identifies as a
                        // network mount (e.g. reached through a symbolic link) is refused
                        // without the former network Save As confirmation.
                        Ok(verified_mount) if verified_mount.is_network() => {
                            s.pending_save_as = None;
                            s.refuse_network_location(cx);
                        }
                        Ok(verified_mount) if verified_mount.is_verified() => {
                            // Guard 1: If `dest_path` lies under ANY known network mount point
                            // (even when the source document is local or on a different NAS!),
                            // NEVER auto-approve a residual local directory or replaced share.
                            if let Some(ref known) = known_network_mount {
                                if verified_mount.is_local() {
                                    s.pending_save_as = None;
                                    s.mount_runtime.mark_mount_changed(
                                        &dest_path,
                                        momiji_storage::MountChangeReason::MountDisappeared,
                                        std::time::Instant::now(),
                                    );
                                    s.notice = Some(
                                        s.t(
                                            "保存先のネットワーク共有が消失しているため、残存ローカルディレクトリへの保存を中止しました",
                                            "Network share disappeared; refused Save As into residual local directory",
                                        )
                                        .into(),
                                    );
                                    cx.notify();
                                    return;
                                }
                                let change = known.compare_with(&verified_mount);
                                if change.is_changed() {
                                    s.pending_save_as = None;
                                    s.mount_runtime.mark_mount_changed(
                                        &dest_path,
                                        change,
                                        std::time::Instant::now(),
                                    );
                                    s.notice = Some(
                                        s.t(
                                            "保存先のネットワーク共有が切り替わっているため別名保存を中止しました",
                                            "Destination network share changed; Save As aborted",
                                        )
                                        .into(),
                                    );
                                    cx.notify();
                                    return;
                                }
                            }

                            // Guard 2: Ordinary local Save As (and intentional local rescue Save As
                            // to a non-NAS local directory) proceeds without extra confirmation.
                            if verified_mount.is_local() {
                                s.pending_save_as = None;
                                s.begin_save_internal(
                                    view,
                                    Some((dest_path, verified_mount)),
                                    encoding,
                                    w,
                                    cx,
                                );
                                return;
                            }

                            // Guard 3: Network Save As onto the EXACT same network share the
                            // document already lives on does not need an extra prompt.
                            let same_source_network = prev_mount.as_ref().is_some_and(|p| {
                                p.is_network() && !p.compare_with(&verified_mount).is_changed()
                            });
                            if same_source_network {
                                s.pending_save_as = None;
                                s.begin_save_internal(
                                    view,
                                    Some((dest_path, verified_mount)),
                                    encoding,
                                    w,
                                    cx,
                                );
                                return;
                            }

                            // Guard 4: Saving from local (or a different mount) onto a network
                            // share MUST NOT silently treat the post-dialog probe as approved.
                            // Present the resolved path and mount identity for explicit user
                            // approval, then re-verify mount identity upon confirmation.
                            s.pending_save_as = Some(PendingSaveAs {
                                request_id,
                                view,
                                doc_id,
                                dest_path: dest_path.clone(),
                                stage: PendingSaveAsStage::AwaitingApproval {
                                    probed_mount: verified_mount.clone(),
                                },
                                encoding,
                            });
                            #[cfg(feature = "gui-test")]
                            if s.save_as_defer_prompt {
                                cx.notify();
                                return;
                            }
                            let proto_label = match verified_mount.kind {
                                momiji_storage::MountKind::Network(proto) => {
                                    proto.label(s.language == crate::settings::Language::Japanese)
                                }
                                _ => "Network",
                            };
                            let detail = if s.language == crate::settings::Language::Japanese {
                                format!(
                                    "保存先: {}\nマウント種別: {} ({})\nマウントポイント: {}\n\nOS標準ダイアログ選択後の非同期検証でネットワーク共有を検出しました。この保存先へ保存してよろしいですか？",
                                    dest_path.display(),
                                    proto_label,
                                    verified_mount.mount_source,
                                    verified_mount.mount_point.display(),
                                )
                            } else {
                                format!(
                                    "Destination: {}\nMount type: {} ({})\nMount point: {}\n\nA network share was verified asynchronously after the OS file dialog. Approve saving to this destination?",
                                    dest_path.display(),
                                    proto_label,
                                    verified_mount.mount_source,
                                    verified_mount.mount_point.display(),
                                )
                            };
                            let title = s.t(
                                "ネットワーク共有への別名保存を確認",
                                "Confirm Save As to Network Share",
                            );
                            let approve_btn = s.t("この保存先へ保存", "Save to Destination");
                            let cancel_btn = s.t("キャンセル", "Cancel");
                            s.prompting = true;
                            let answer = w.prompt(
                                PromptLevel::Info,
                                title,
                                Some(&detail),
                                &[approve_btn, cancel_btn],
                                cx,
                            );
                            cx.spawn_in(w, async move |p_weak, p_cx| {
                                let chosen = answer.await.ok();
                                let _ = p_weak.update_in(p_cx, |shell, win, cx| {
                                    shell.prompting = false;
                                    shell.confirm_pending_save_as_approval(
                                        request_id,
                                        chosen == Some(0),
                                        win,
                                        cx,
                                    );
                                });
                            })
                            .detach();
                        }
                        _ => {
                            s.pending_save_as = None;
                            s.mount_runtime.mark_mount_changed(
                                &dest_path,
                                momiji_storage::MountChangeReason::UnknownUnverified,
                                std::time::Instant::now(),
                            );
                            s.notice = Some(
                                s.t(
                                    "保存先のマウント状態を確認できないため別名保存を中止しました",
                                    "Destination mount could not be verified; Save As aborted for safety",
                                )
                                .into(),
                            );
                            cx.notify();
                        }
                    }
                });
            })
            .detach();
            return;
        }
        self.begin_save_internal(view, None, encoding, window, cx);
    }

    /// Production core entry for Save As once destination mount identity has been verified and
    /// bound to the user's save intent (B-P8-3-R1-01). Phase 8-8-1: the product
    /// calls [`Self::begin_save_internal`] directly (carrying the chosen encoding);
    /// this entry remains for the gui-test harnesses.
    #[cfg(feature = "gui-test")]
    pub(super) fn begin_save_as_approved_mount(
        &mut self,
        view: ViewId,
        path: PathBuf,
        approved_mount: momiji_storage::MountIdentity,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.begin_save_internal(view, Some((path, approved_mount)), None, window, cx);
    }

    fn begin_save_internal(
        &mut self,
        view: ViewId,
        path_and_mount: Option<(PathBuf, momiji_storage::MountIdentity)>,
        encoding: Option<crate::SaveEncoding>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.check_safe_save_preconditions(cx) {
            return;
        }
        let is_save_as = path_and_mount.is_some();
        let path = path_and_mount.as_ref().map(|(p, _)| p.clone());
        let label = path.as_deref().map(path_label);
        let (expected_doc_id, prev_doc_path, pre_save_le) = self.capture_pre_save_meta(view, cx);
        let save_req_id = self.bump_sidecar_request_id(view);
        let result = self.editor.update(cx, |editor, _| match path_and_mount {
            Some((path, mount)) => editor.app.dispatch(
                view,
                CommandId::SaveAs,
                CommandArgs::SaveAsWithMount(path, mount),
            ),
            None => editor
                .app
                .dispatch(view, CommandId::Save, CommandArgs::None),
        });
        let job = match result {
            Ok(CommandResult::SaveRequested(job)) => match encoding {
                Some(chosen) => job.with_encoding(chosen),
                None => job,
            },
            Ok(CommandResult::Applied | CommandResult::Started | CommandResult::Count(_)) => return,
            Err(error) => {
                self.report(error, cx);
                return;
            }
        };
        self.execute_save_job(
            view,
            job,
            expected_doc_id,
            prev_doc_path,
            path,
            pre_save_le,
            is_save_as,
            label,
            save_req_id,
            window,
            cx,
        );
    }

    /// Bound SaveAs for conflict resolution (B-A4-01): NEVER depends on active tab/pane and
    /// re-verifies `(view, expected_doc, expected_rev)` right before issuing `SaveAs`.
    pub(super) fn begin_save_as_bound(
        &mut self,
        view: ViewId,
        expected_doc: crate::DocumentId,
        expected_rev: momiji_core::Revision,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.check_safe_save_preconditions(cx) {
            return;
        }
        let still_bound = {
            let app = &self.editor.read(cx).app;
            app.view(view).is_ok_and(|e| e.document == expected_doc)
                && app
                    .snapshot(view)
                    .is_ok_and(|sn| sn.revision() == expected_rev)
        };
        if !still_bound {
            self.notice = Some(
                self.t(
                    "保存先選択中に文書状態が変化したため別名保存を中止しました（再確認してください）",
                    "Document changed while choosing save path; Save As aborted for safety",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        self.begin_save(view, Some(path), window, cx);
    }

    /// Explicit conflict-resolution atomic overwrite (B-A4-01):
    /// Uses `App::prepare_approved_conflict_overwrite()` (`SaveTarget::ApprovedConflictReplace`),
    /// NEVER `SaveTarget::Create`, and runs through the exact same mandatory original backup +
    /// recovery journal + atomic replace + shared-Document sync pipeline.
    pub(super) fn begin_approved_conflict_overwrite(
        &mut self,
        view: ViewId,
        expected_doc: crate::DocumentId,
        expected_rev: momiji_core::Revision,
        approved_fp: momiji_storage::FileFingerprint,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.check_safe_save_preconditions(cx) {
            return;
        }
        let (expected_doc_id, prev_doc_path, pre_save_le) = self.capture_pre_save_meta(view, cx);
        let save_req_id = self.bump_sidecar_request_id(view);
        let job = match self.editor.update(cx, |editor, _| {
            editor.app.prepare_approved_conflict_overwrite(
                view,
                expected_doc,
                expected_rev,
                approved_fp,
            )
        }) {
            Ok(job) => job,
            Err(error) => {
                self.report(error, cx);
                return;
            }
        };
        let target_path = Some(job.target_path().to_path_buf());
        self.execute_save_job(
            view,
            job,
            expected_doc_id,
            prev_doc_path,
            target_path,
            pre_save_le,
            false,
            None,
            save_req_id,
            window,
            cx,
        );
    }

    fn check_safe_save_preconditions(&mut self, cx: &mut Context<Self>) -> bool {
        // Phase 7-R3 (B-P7-R2-03 §4.2): Fail closed if mandatory recovery store or instance lock is
        // unavailable outside intentional isolated test mode; never silently skip journal/backup.
        if !self.isolated && (!self.phase7.lock_acquired || self.phase7.recovery.is_none()) {
            let japanese = self.language == crate::settings::Language::Japanese;
            let reason = self
                .phase7
                .lock_error_notice
                .clone()
                .map(|(ja, en)| if japanese { ja } else { en })
                .unwrap_or_else(|| {
                    self.t(
                        "復旧領域またはインスタンスロックが利用できません",
                        "Recovery store or instance lock is unavailable",
                    )
                    .to_owned()
                });
            self.notice = Some(SharedString::from(format!(
                "{}: {reason}（{}）",
                self.t(
                    "安全保存の前提（原本バックアップ・復旧ジャーナル）を確保できないため保存を中止しました",
                    "Save aborted: mandatory pre-overwrite backup/recovery journal is unavailable",
                ),
                self.t(
                    "未保存編集は保持されています。別インスタンスを終了するか復旧領域を確認してください",
                    "Unsaved edits are preserved. Close other instances or check recovery storage",
                )
            )));
            cx.notify();
            return false;
        }
        true
    }

    fn capture_pre_save_meta(
        &self,
        view: ViewId,
        cx: &gpui::App,
    ) -> (Option<crate::DocumentId>, Option<PathBuf>, LineEnding) {
        let ed = self.editor.read(cx);
        let le = ed
            .app
            .line_endings(view)
            .map(|c| {
                if c.crlf > c.lf && c.crlf >= c.cr {
                    LineEnding::CrLf
                } else if c.cr > c.lf {
                    LineEnding::Cr
                } else {
                    LineEnding::Lf
                }
            })
            .unwrap_or(LineEnding::Lf);
        (
            ed.app.view_state(view).ok().map(|st| st.document),
            ed.app.document_path(view).ok().flatten(),
            le,
        )
    }

    fn bump_sidecar_request_id(&mut self, view: ViewId) -> Option<u64> {
        self.tabs
            .iter_mut()
            .find(|tab| tab.view == view)
            .map(|tab| {
                tab.outline.sidecar_request_id = tab.outline.sidecar_request_id.wrapping_add(1);
                tab.outline.sidecar_request_id
            })
    }

    /// Phase 8-6-NAS-FREEZE: a save whose target is on a network location
    /// (verified mount identity, or a path under a known network mount) is
    /// refused here, before the worker touches the path; the edits stay in
    /// the buffer and Save As to a local folder remains available. Every
    /// other save runs unchanged.
    #[allow(clippy::too_many_arguments)]
    fn execute_save_job(
        &mut self,
        view: ViewId,
        job: crate::SaveJob,
        expected_doc_id: Option<crate::DocumentId>,
        prev_doc_path: Option<PathBuf>,
        path: Option<PathBuf>,
        pre_save_le: LineEnding,
        is_save_as: bool,
        label: Option<SharedString>,
        save_req_id: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let network = job.target_mount_identity().is_some_and(|m| m.is_network())
            || self
                .mount_runtime
                .known_network_mount_for_path(job.target_path())
                .is_some()
            || super::network_guard::is_known_network_path(job.target_path());
        if network {
            let aborted = job.abort_with_error(AppError::Save(
                momiji_storage::SaveError::Conflict(momiji_storage::Conflict::NetworkLocation),
            ));
            let _ = self
                .editor
                .update(cx, |editor, _| editor.app.complete_save(aborted));
            self.sync_live_document_registry(cx);
            self.refuse_network_location(cx);
            return;
        }
        self.execute_save_job_inner(
            view,
            job,
            expected_doc_id,
            prev_doc_path,
            path,
            pre_save_le,
            is_save_as,
            label,
            save_req_id,
            window,
            cx,
        );
    }

    /// Phase 8-6-NAS-FREEZE: the notice for a refused network location.
    pub(super) fn refuse_network_location(&mut self, cx: &mut Context<Self>) {
        self.notice = Some(
            self.t(files::NETWORK_LOCATION_JA, files::NETWORK_LOCATION_EN)
                .into(),
        );
        self.startup_failure(None);
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_save_job_inner(
        &mut self,
        view: ViewId,
        job: crate::SaveJob,
        expected_doc_id: Option<crate::DocumentId>,
        prev_doc_path: Option<PathBuf>,
        path: Option<PathBuf>,
        pre_save_le: LineEnding,
        is_save_as: bool,
        label: Option<SharedString>,
        save_req_id: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // B-A5-R1-01: Save / Save As / conflict-overwrite arbitration and RAII
        // `SaveReservationGuard` acquisition already happened atomically inside
        // `App::prepare_save` / `App::prepare_conflict_overwrite_save` before `SaveJob` creation.
        self.sync_live_document_registry(cx);
        // Phase 8-8-1: a Save As in a chosen encoding that meets an existing
        // file is retried (after the overwrite approval) in the same encoding.
        let chosen_encoding = job.encoding_override();
        let saved_revision = job.revision().generation();
        let persistent_id = expected_doc_id.map(|d| self.phase7.persistent_doc_id(d));
        let recovery_store = if !self.isolated {
            self.phase7.recovery.clone()
        } else {
            None
        };
        let is_isolated = self.isolated;
        // Phase 10-1: numbered here, where the text of the save was taken, so that a draft of a
        // later edit always gets a higher one, however long the worker prepares the save.
        let journal_generation = match (&recovery_store, &persistent_id) {
            (Some(store), Some(id)) => store.reserve_generation(id),
            _ => Ok(0),
        };
        // Phase 8-6-2B B-01 / B-03: Separate bounded execution slots for network body saves from
        // local APFS saves so local edits/saves ALWAYS complete even when all network workers are
        // stalled in kernel SMB I/O.
        let target_is_network = {
            let target_p = job.target_path();
            let dest_known_net = self
                .mount_runtime
                .known_network_mount_for_path(target_p)
                .is_some();
            if is_save_as {
                // Local Save As rescue from a network document MUST NOT be gated by `network_body_io`
                // (Phase 8-6-2B B-01 / B-03): judge strictly by the Save As destination mount.
                dest_known_net
                    || job
                        .expected_mount()
                        .is_some_and(|m| m.is_network() || !m.is_verified())
            } else {
                dest_known_net
                    || self
                        .editor
                        .read(cx)
                        .app
                        .document_mount_identity(view)
                        .ok()
                        .flatten()
                        .is_some_and(|m| m.is_network() || !m.is_verified())
            }
        };
        let (net_lease, net_cancel_flag, net_lease_id) = if target_is_network {
            // R4 E-03 / R5 R4-01: reserve the active/finishing slot AND the fixed 256 KiB
            // initial reservation immediately (before the worker starts), but do not run the
            // document-sized exact length scan on the GUI thread. The worker computes the exact
            // bounded footprint -- which already includes the same fixed 256 KiB -- and grows
            // this lease by the difference only, before any destructive stage. The counting
            // scan itself allocates at most one 64 KiB SaveEmitter buffer, inside the fixed
            // 256 KiB component already reserved here.
            match self
                .network_body_io
                .try_acquire(crate::mount_runtime::NETWORK_SAVE_INITIAL_RESERVATION_BYTES)
            {
                Ok(lease) => {
                    let cf = lease.cancel_flag();
                    let lid = lease.id();
                    (Some(lease), Some(cf), Some(lid))
                }
                Err(_) => {
                    let aborted =
                        job.abort_with_error(AppError::Save(momiji_storage::SaveError::Failed {
                            stage: momiji_storage::SaveStage::OpenParent,
                            error: std::io::Error::other(
                                "network save worker or memory budget limit reached",
                            ),
                        }));
                    let _ = self
                        .editor
                        .update(cx, |editor, _| editor.app.complete_save(aborted));
                    self.sync_live_document_registry(cx);
                    self.notice = Some(
                        self.t(
                            "ネットワーク保存の同時実行上限に達しているため保留しました（ローカルへの別名保存は可能です）",
                            "Network save concurrency/budget limit reached (local Save As remains available)",
                        )
                        .into(),
                    );
                    cx.notify();
                    return;
                }
            }
        } else {
            (None, None, None)
        };
        let network_body_io = self.network_body_io.clone();
        let target_path_for_timeout = job.target_path().to_path_buf();
        let publish_for_timeout = job.publish_control();
        // R5 R4-02: register this save's publication boundary so a confirmed quit can
        // cancel-before-publish (CAS) instead of merely flagging cancellation.
        self.in_flight_publish_controls
            .push(publish_for_timeout.clone());
        self.notice = None;
        cx.notify();
        let background = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            // Phase 7-R3 (B-P7-R2-03 §4.1–4.3) + Phase 8-6-2B B-01:
            // 1. Stream the exact save bytes once via the bounded `SaveByteSource` (SHA-256, journal
            //    and disk write all use the same generation; NEVER fall back to UTF-8).
            // 2. Check `cancel_flag` before each destructive stage when running on network storage.
            // 3. Back up pre-overwrite ORIGINAL disk bytes & write PendingCommit journal with exact target SHA-256.
            // 4. Execute the real disk write with the exact same stream via `job.run_streaming()`.
            // 5. Keep `_net_lease` and `job`'s `SaveReservationGuard` alive until the real worker exits.
            let (tx, rx) = std::sync::mpsc::channel();
            let cancel_for_bg = net_cancel_flag.clone();
            let tx_on_spawn_failure = tx.clone();
            let overwrite_mount = job.target_mount_identity();
            let job_slot = std::sync::Arc::new(std::sync::Mutex::new(Some(job)));
            // The encoded length only sizes the network logical timeout. For a
            // non-UTF-8 target it is found by encoding the whole document, so it
            // is never computed on the GUI thread (Phase 8-8-1 §11, 8-8-2 G-2):
            // local saves do not need it, and for network or unverified mounts it
            // is computed on the background executor (pure CPU, no file I/O) and
            // awaited before the worker is started and before the timeout begins,
            // so the worker cannot take the job while it is being measured.
            let job_encoded_len = if target_is_network {
                let slot = std::sync::Arc::clone(&job_slot);
                background
                    .spawn(async move {
                        slot.lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .as_ref()
                            .map_or(0, |job| job.encoded_len_estimate())
                    })
                    .await
            } else {
                0
            };
            let slot_for_task = std::sync::Arc::clone(&job_slot);
            let blocking_task = move || {
                    let Some(job) = slot_for_task
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .take()
                    else {
                        return;
                    };
                    let _net_lease = net_lease;
                    #[cfg(feature = "gui-test")]
                    crate::storage::reset_save_timeline();
                    let is_cancelled = || {
                        cancel_for_bg
                            .as_ref()
                            .is_some_and(|f| f.load(std::sync::atomic::Ordering::SeqCst))
                    };
                    if is_cancelled() {
                        let _ = tx.send((
                            job.abort_with_error(AppError::Save(
                                momiji_storage::SaveError::Uncertain {
                                    stage: momiji_storage::SaveStage::OpenParent,
                                    recovery: None,
                                    error: std::io::Error::new(
                                        std::io::ErrorKind::TimedOut,
                                        "network save cancelled before encode",
                                    ),
                                },
                            )),
                            None,
                        ));
                        return;
                    }
                    // R4 E-02/E-03 / R5 R4-01: compute the exact bounded reservation inside
                    // the worker, after the admission slot (with the fixed 256 KiB initial
                    // reservation) and destination exclusion are already held. Grow by the
                    // difference only: the exact reservation already includes the fixed
                    // 256 KiB, so the fixed amount is never double-counted. Budget overflow
                    // is refused here, before any backup/journal/write/publish stage, while
                    // the real file, dirty state and recovery information stay untouched.
                    if let (Some(lease), Some(cancel_flag)) =
                        (_net_lease.as_ref(), cancel_for_bg.as_ref())
                    {
                        let exact = match job
                            .estimated_memory_bytes_cancellable(cancel_flag.as_ref())
                        {
                            Ok(bytes) => bytes,
                            Err(error) => {
                                let _ = tx.send((job.abort_with_error(error), None));
                                return;
                            }
                        };
                        if lease.try_grow_to(exact).is_err() {
                            let _ = tx.send((
                                job.abort_with_error(AppError::Save(
                                    momiji_storage::SaveError::Failed {
                                        stage: momiji_storage::SaveStage::OpenParent,
                                        error: std::io::Error::other(
                                            "network save memory budget limit reached",
                                        ),
                                    },
                                )),
                                None,
                            ));
                            return;
                        }
                    }
                    let new_sha = match job.stream_sha256() {
                        Ok(sha) => sha,
                        Err(err) => {
                            let _ = tx.send((job.abort_with_error(err), None));
                            return;
                        }
                    };
                    #[cfg(feature = "gui-test")]
                    crate::storage::record_save_timeline("SHA256_DONE");
                    let token = if !is_isolated {
                        let (Some(store), Some(pid)) =
                            (recovery_store.as_ref(), persistent_id.as_ref())
                        else {
                            let _ = tx.send((
                                job.abort_with_error(AppError::Save(
                                    momiji_storage::SaveError::Failed {
                                        stage: momiji_storage::SaveStage::OpenParent,
                                        error: std::io::Error::other(
                                            "recovery store or document id unavailable",
                                        ),
                                    },
                                )),
                                None,
                            ));
                            return;
                        };
                        if is_cancelled() {
                            let _ = tx.send((
                                job.abort_with_error(AppError::Save(
                                    momiji_storage::SaveError::Uncertain {
                                        stage: momiji_storage::SaveStage::OpenParent,
                                        recovery: None,
                                        error: std::io::Error::new(
                                            std::io::ErrorKind::TimedOut,
                                            "network save cancelled before backup",
                                        ),
                                    },
                                )),
                                None,
                            ));
                            return;
                        }
                        let target_p = job.target_path().to_path_buf();
                        let orig_sha = if target_p.exists() {
                            // B-02: stream the original through a 64 KiB buffer instead of
                            // `fs::read`-ing the whole file into memory.
                            #[cfg(feature = "gui-test")]
                            let mut progress = |_bytes: u64| {
                                crate::storage::wait_at_save_prep_gate(
                                    crate::storage::SavePrepGate::Backup,
                                    &target_p,
                                );
                            };
                            #[cfg(not(feature = "gui-test"))]
                            let mut progress = |_bytes: u64| {};
                            match store.backup_original_file_streaming(pid, &target_p, &mut progress)
                            {
                                Ok((_, sha)) => sha,
                                Err(e) => {
                                    let _ = tx.send((
                                        job.abort_with_error(AppError::Save(
                                            momiji_storage::SaveError::Failed {
                                                stage: momiji_storage::SaveStage::OpenParent,
                                                error: std::io::Error::other(format!(
                                                    "pre-overwrite original backup failed: {e}"
                                                )),
                                            },
                                        )),
                                        None,
                                    ));
                                    return;
                                }
                            }
                        } else {
                            String::new()
                        };
                        #[cfg(feature = "gui-test")]
                        crate::storage::record_save_timeline("BACKUP_DONE");
                        let (enc, has_bom) = job.encoding_and_bom();
                        let journal_gen = match journal_generation {
                            Ok(g) => g,
                            Err(e) => {
                                let _ = tx.send((
                                    job.abort_with_error(AppError::Save(
                                        momiji_storage::SaveError::Failed {
                                            stage: momiji_storage::SaveStage::OpenParent,
                                            error: std::io::Error::other(format!(
                                                "journal generation failed: {e}"
                                            )),
                                        },
                                    )),
                                    None,
                                ));
                                return;
                            }
                        };
                        // Bounded-memory journal: stream the UTF-8 payload from the shared
                        // snapshot instead of materializing a second full copy.
                        let journal_res = {
                            let mut write_utf8 =
                                |w: &mut dyn std::io::Write| job.write_utf8_payload(w);
                            store.begin_normal_save_commit_streaming(
                                pid,
                                journal_gen,
                                &target_p,
                                &orig_sha,
                                &new_sha,
                                enc,
                                has_bom,
                                pre_save_le,
                                saved_revision,
                                &mut write_utf8,
                            )
                        };
                        if let Err(e) = journal_res {
                            let _ = tx.send((
                                job.abort_with_error(AppError::Save(
                                    momiji_storage::SaveError::Failed {
                                        stage: momiji_storage::SaveStage::OpenParent,
                                        error: std::io::Error::other(format!(
                                            "save journal creation failed: {e}"
                                        )),
                                    },
                                )),
                                None,
                            ));
                            return;
                        }
                        store.note_save_begun(pid, journal_gen, saved_revision, &target_p);
                        #[cfg(feature = "gui-test")]
                        crate::storage::record_save_timeline("PENDING_COMMIT_DONE");
                        // B-01: deterministic stop AFTER the PendingCommit journal is durable and
                        // BEFORE any destructive publish starts.
                        #[cfg(feature = "gui-test")]
                        crate::storage::wait_at_save_prep_gate(
                            crate::storage::SavePrepGate::PendingCommit,
                            &target_p,
                        );
                        Some((pid.clone(), journal_gen))
                    } else {
                        None
                    };
                    if is_cancelled() {
                        let _ = tx.send((
                            job.abort_with_error(AppError::Save(
                                momiji_storage::SaveError::Uncertain {
                                    stage: momiji_storage::SaveStage::OpenParent,
                                    recovery: None,
                                    error: std::io::Error::new(
                                        std::io::ErrorKind::TimedOut,
                                        "network save cancelled before disk write",
                                    ),
                                },
                            )),
                            token,
                        ));
                        return;
                    }
                    #[cfg(feature = "gui-test")]
                    crate::storage::record_save_timeline("PUBLISH_BEGIN");
                    let completion = job.run_streaming();
                    #[cfg(feature = "gui-test")]
                    crate::storage::record_save_timeline("SAVE_DONE");
                    let _ = tx.send((completion, token));
            };
            let dispatched = if target_is_network {
                // B-03: blocking SMB I/O runs on a dedicated bounded OS thread so it can never
                // occupy the GPUI background executor needed by local saves and GUI work.
                crate::mount_runtime::spawn_dedicated_blocking_io(blocking_task).is_ok()
            } else {
                background.spawn(async move { blocking_task() }).detach();
                true
            };
            if !dispatched
                && let Some(job) = job_slot.lock().unwrap_or_else(|p| p.into_inner()).take()
            {
                let _ = tx_on_spawn_failure.send((
                    job.abort_with_error(AppError::Save(momiji_storage::SaveError::Failed {
                        stage: momiji_storage::SaveStage::OpenParent,
                        error: std::io::Error::other("failed to start save worker thread"),
                    })),
                    None,
                ));
            }

            let logical_deadline = if target_is_network {
                Some(std::time::Instant::now() + crate::mount_runtime::network_save_logical_timeout_for_size(job_encoded_len))
            } else {
                None
            };
            let mut publish_cancel = crate::storage::PublishCancel::AlreadyPublishing;
            let publish_for_timeout_retained = publish_for_timeout.clone();
            let publish_for_completion = publish_for_timeout.clone();
            let bg_outcome = loop {
                if let Ok(pair) = rx.try_recv() {
                    break Some(pair);
                }
                if let Some(dl) = logical_deadline
                    && std::time::Instant::now() >= dl
                {
                    if let Some(lid) = net_lease_id {
                        network_body_io.mark_logical_timeout(lid);
                    }
                    // Work A: race the real worker at the explicit publication boundary.
                    // Winning guarantees the atomic replace never starts; losing means the
                    // outcome is uncertain and the started syscall is never claimed undone.
                    publish_cancel = publish_for_timeout.cancel_before_publish();
                    break None;
                }
                background.timer(std::time::Duration::from_millis(15)).await;
            };

            let Some((completed, journal_token)) = bg_outcome else {
                let cancelled_before_publish = matches!(
                    publish_cancel,
                    crate::storage::PublishCancel::CancelledBeforePublish
                        | crate::storage::PublishCancel::AlreadyCancelled
                );
                // B-01: Logical timeout reached on network save.
                // Detach GUI pending state -> SaveStatus::Uncertain (enabling <= 5s quit and
                // local Save As rescue), while real worker retains SaveReservationGuard + budget!
                let _ = weak.update_in(cx, |s, _, cx| {
                    s.in_flight_publish_controls
                        .retain(|c| !c.is_same(&publish_for_timeout_retained));
                    let _ = s.editor.update(cx, |editor, _| {
                        editor
                            .app
                            .detach_pending_save_on_timeout(view, cancelled_before_publish)
                    });
                    // R7 (IA-08): "outcome uncertain" only when publication may
                    // have started; a pre-publication cancel is a plain failure.
                    if !cancelled_before_publish {
                        s.mount_runtime.mark_save_uncertain(
                            &target_path_for_timeout,
                            std::time::Instant::now(),
                        );
                    }
                    s.sync_live_document_registry(cx);
                    s.notice = Some(
                        if cancelled_before_publish {
                            s.t(
                                "ネットワーク保存が応答待ちでタイムアウトし、公開前に中止しました（原本は未変更・完了まで同一先への再保存を保留、ローカルへの別名保存は可能です）",
                                "Network save timed out and was cancelled BEFORE publication (original unchanged; destination locked until worker finishes; local Save As remains available)",
                            )
                        } else {
                            s.t(
                                "ネットワーク保存が公開開始後にタイムアウトしました（結果不確定・完了まで同一先への再保存を保留、ローカルへの別名保存は可能です）",
                                "Network save timed out AFTER publication started (outcome uncertain; destination locked until worker finishes; local Save As remains available)",
                            )
                        }
                        .into(),
                    );
                    cx.notify();
                });
                return;
            };

            let _ = weak.update_in(cx, |s, w, cx| {
                s.in_flight_publish_controls
                    .retain(|c| !c.is_same(&publish_for_completion));
                let prev_save_path_gen = s
                    .editor
                    .read(cx)
                    .app
                    .save_path_generation(view)
                    .ok();
                let doc_id_for_ai = s
                    .editor
                    .read(cx)
                    .app
                    .view_state(view)
                    .ok()
                    .map(|vs| vs.document.as_u64());
                let result = s
                    .editor
                    .update(cx, |editor, _| editor.app.complete_save(completed));
                s.sync_live_document_registry(cx);
                let mut defer_kept_report = false;
                match result {
                    Ok(()) => {
                        let new_save_path_gen = s
                            .editor
                            .read(cx)
                            .app
                            .save_path_generation(view)
                            .ok();
                        if let (Some(prev), Some(new), Some(doc_id)) =
                            (prev_save_path_gen, new_save_path_gen, doc_id_for_ai)
                            && new != prev
                        {
                            s.ai.controller.on_save_as_completed(
                                crate::ai_runtime::AiProcessRuntime::global(),
                                doc_id,
                            );
                        }
                        if let (Some(store), Some((pid, j_gen))) =
                            (s.phase7.recovery.clone(), journal_token.clone())
                        {
                            // Phase 10-1: decided here, before anything else can happen on this
                            // thread; the files go in the background, at the latest at the quit.
                            store.note_saved(&pid, j_gen, saved_revision);
                            let bg_done = cx.background_executor().clone();
                            cx.spawn_in(w, async move |weak2, cx2| {
                                let swept = bg_done
                                    .spawn(async move {
                                        store.sweep_obsolete().map_err(|e| e.to_string())
                                    })
                                    .await;
                                if let Err(err) = swept {
                                    let _ = weak2.update(cx2, |shell, cx| {
                                        shell.notice = Some(SharedString::from(format!(
                                            "{}: {err}",
                                            shell.t(
                                                "原本の保存は成功しましたが、復旧ジャーナルの後処理に失敗しました（保全データを維持し自動再試行します）",
                                                "File saved successfully, but post-save recovery journal cleanup failed (preserved & queued for retry)",
                                            )
                                        )));
                                        cx.notify();
                                    });
                                }
                            })
                            .detach();
                        }
                        s.record_external_watcher_self_save(view, true, w, cx);
                        if let Some(doc_id) = expected_doc_id {
                            // Clear any resolved external-conflict banner belonging to this document.
                            if s.phase7
                                .external_conflict
                                .as_ref()
                                .is_some_and(|c| c.doc_id == doc_id)
                            {
                                s.phase7.external_conflict = None;
                            }
                            let new_saved_path = s
                                .editor
                                .read(cx)
                                .app
                                .document_path(view)
                                .ok()
                                .flatten();
                            if is_save_as
                                && let Some(ref np) = new_saved_path
                            {
                                s.register_external_watcher_after_save(view, np.clone(), w, cx);
                            }
                            // Propagate self-save & updated label across ALL views sharing this Document
                            // (normal tabs AND both sides of every comparison tab — A-4 §6 / B-A4-01).
                            let shared_views: Vec<ViewId> = s
                                .all_live_views_with_labels()
                                .into_iter()
                                .filter_map(|(v, _)| {
                                    (v != view
                                        && s.editor
                                            .read(cx)
                                            .app
                                            .view(v)
                                            .is_ok_and(|e| e.document == doc_id))
                                    .then_some(v)
                                })
                                .collect();
                            for sv in shared_views {
                                if is_save_as
                                    && let Some(ref np) = new_saved_path
                                {
                                    s.register_external_watcher_after_save(sv, np.clone(), w, cx);
                                } else {
                                    s.record_external_watcher_self_save(sv, true, w, cx);
                                }
                            }
                            if let Some(ref lbl) = label {
                                let mut updated_diff_ids = Vec::new();
                                for (&did, dt) in &mut s.diff_tabs {
                                    let mut touched = false;
                                    if let Some(lv) = dt.side_view(super::diff_panel::DiffPaneSide::Left)
                                        && s.editor
                                            .read(cx)
                                            .app
                                            .view(lv)
                                            .is_ok_and(|e| e.document == doc_id)
                                    {
                                        dt.left_meta.label = lbl.clone();
                                        touched = true;
                                    }
                                    if let Some(rv) =
                                        dt.side_view(super::diff_panel::DiffPaneSide::Right)
                                        && s.editor
                                            .read(cx)
                                            .app
                                            .view(rv)
                                            .is_ok_and(|e| e.document == doc_id)
                                    {
                                        dt.right_meta.label = lbl.clone();
                                        touched = true;
                                    }
                                    if touched {
                                        updated_diff_ids.push(did);
                                    }
                                }
                                for did in updated_diff_ids {
                                    s.update_diff_tab_label(did);
                                }
                            }
                        }
                        if let Some(label) = label
                            && let Some(tab) = s.tabs.iter_mut().find(|tab| tab.view == view)
                        {
                            tab.label = label;
                        }
                        s.notify_diff_tabs_on_editor_change(w, cx);
                        let saved_path = s
                            .editor
                            .read(cx)
                            .app
                            .document_path(view)
                            .ok()
                            .flatten();
                        if let Some(ref sp) = saved_path {
                            if let Ok(Some(mount)) =
                                s.editor.read(cx).app.document_mount_identity(view)
                            {
                                s.mount_runtime.record_observed(
                                    sp,
                                    mount,
                                    std::time::Instant::now(),
                                );
                            }
                            s.notify_folder_compare_tabs_on_save(sp, w, cx);
                        }
                        let current_doc_id = s
                            .editor
                            .read(cx)
                            .app
                            .view_state(view)
                            .ok()
                            .map(|st| st.document);
                        let target_matches = expected_doc_id.is_some()
                            && current_doc_id == expected_doc_id
                            && s.tabs.iter().any(|tab| {
                                tab.view == view
                                    && Some(tab.outline.sidecar_request_id) == save_req_id
                            });
                        let later_edits = s
                            .editor
                            .read(cx)
                            .app
                            .view_state(view)
                            .is_ok_and(|state| state.dirty);
                        let sidecar_outcome = if target_matches {
                            match saved_path.as_deref() {
                                Some(doc_path) => {
                                    let path_changed = is_save_as
                                        || prev_doc_path.as_deref() != Some(doc_path);
                                    s.spawn_async_sidecar_save_after_body(
                                        view,
                                        doc_path,
                                        path_changed,
                                        later_edits,
                                        w,
                                        cx,
                                    )
                                }
                                None => super::outline_panel::SidecarDispatchOutcome::Skipped,
                            }
                        } else {
                            super::outline_panel::SidecarDispatchOutcome::Skipped
                        };
                        match sidecar_outcome {
                            super::outline_panel::SidecarDispatchOutcome::Dispatched => {
                                s.notice = Some(
                                    if later_edits {
                                        s.t(
                                            "本文を保存しました（.outline.toml をバックグラウンド保存中・保存後の変更は未保存）",
                                            "Body saved (saving .outline.toml in background; later edits are unsaved)",
                                        )
                                    } else {
                                        s.t(
                                            "本文を保存しました（.outline.toml をバックグラウンド保存中）",
                                            "Body saved (saving .outline.toml in background)",
                                        )
                                    }
                                    .into(),
                                );
                            }
                            super::outline_panel::SidecarDispatchOutcome::NoticeAlreadySet => {}
                            super::outline_panel::SidecarDispatchOutcome::Skipped => {
                                s.notice = Some(
                                    if later_edits {
                                        s.t("保存後の変更は未保存です", "Later edits are unsaved")
                                    } else {
                                        s.t("保存しました", "Saved")
                                    }
                                    .into(),
                                );
                            }
                        }
                    }
                    Err(error) => {
                        // Phase 10-1: the destination was certainly not changed, so the journal
                        // is only one more copy of the text; it goes with the drafts.
                        if let AppError::Save(save_error) = &error
                            && !matches!(save_error, momiji_storage::SaveError::Uncertain { .. })
                            && let (Some(store), Some((pid, j_gen))) =
                                (&s.phase7.recovery, &journal_token)
                        {
                            store.note_save_failed(pid, *j_gen);
                        }
                        if let Some(target_p) = path.clone().or_else(|| prev_doc_path.clone()) {
                            match &error {
                                AppError::Save(momiji_storage::SaveError::Conflict(
                                    momiji_storage::Conflict::MountChanged,
                                )) => {
                                    s.mount_runtime.mark_mount_changed(
                                        &target_p,
                                        momiji_storage::MountChangeReason::ShareReplaced,
                                        std::time::Instant::now(),
                                    );
                                }
                                AppError::Save(momiji_storage::SaveError::Uncertain { .. }) => {
                                    s.mount_runtime.mark_save_uncertain(
                                        &target_p,
                                        std::time::Instant::now(),
                                    );
                                }
                                _ => {}
                            }
                        }
                        if matches!(
                            error,
                            AppError::Save(momiji_storage::SaveError::Conflict(
                                momiji_storage::Conflict::FileChanged
                            ))
                        ) && let Some(conflict_path) =
                            prev_doc_path.clone().or_else(|| path.clone())
                        {
                            s.record_external_conflict_banner(
                                view,
                                conflict_path,
                                momiji_storage::ExternalChangeKind::ContentModified,
                                None,
                                Some(w),
                                cx,
                            );
                            if let Ok(state) = s.editor.read(cx).app.view_state(view) {
                                s.external_save_refused(state.document);
                            }
                        }
                        // Phase 8-6-2C-2-R1 (Work R1-G): Save As onto an existing
                        // destination was refused by the no-clobber create. Offer the
                        // explicit approved-overwrite flow: fingerprint the destination
                        // off the GUI thread, prompt, then re-issue as an approved save
                        // that re-verifies the fingerprint inside the worker.
                        let is_existing_target = matches!(
                            error,
                            AppError::Save(momiji_storage::SaveError::Conflict(
                                momiji_storage::Conflict::ExistingTarget
                            ))
                        );
                        if is_existing_target && is_save_as {
                            if let Some(dest_path) = path.clone() {
                                defer_kept_report = true;
                                // Phase 8-8-3: a save queue waits for this follow-up.
                                s.save_followup_views.insert(view);
                                let bg_fp = cx.background_executor().clone();
                                let dest_for_capture = dest_path.clone();
                                let mount_for_overwrite = overwrite_mount.clone();
                                cx.spawn_in(w, async move |weak_fp, cx_fp| {
                                    let captured = bg_fp
                                        .spawn(async move {
                                            momiji_storage::FileFingerprint::capture(
                                                &dest_for_capture,
                                                momiji_storage::DEFAULT_HASH_THRESHOLD_BYTES,
                                            )
                                        })
                                        .await;
                                    let _ = weak_fp.update_in(cx_fp, |shell, win, cx| {
                                        shell.save_followup_views.remove(&view);
                                        match captured {
                                            Ok(fp) => {
                                                shell.prompting = true;
                                                let answer = win.prompt(
                                                    PromptLevel::Warning,
                                                    shell.t(
                                                        "既存ファイルへの上書き保存",
                                                        "Overwrite existing file",
                                                    ),
                                                    Some(shell.t(
                                                        "保存先は既に存在します。承認済みの内容と同一であることを保存時に再確認したうえで上書きします。よろしいですか？",
                                                        "The destination already exists. It will be overwritten only after re-verifying that its content still matches the approved state. Continue?",
                                                    )),
                                                    &[
                                                        shell.t("上書きする", "Overwrite"),
                                                        shell.t("キャンセル", "Cancel"),
                                                    ],
                                                    cx,
                                                );
                                                cx.spawn_in(win, async move |weak2, cx2| {
                                                    let chosen = answer.await.ok();
                                                    let _ = weak2.update_in(cx2, |shell, win, cx| {
                                                        shell.prompting = false;
                                                        if chosen == Some(0) {
                                                            let prepared = shell.editor.update(
                                                                cx,
                                                                |editor, _| {
                                                                    editor
                                                                        .app
                                                                        .prepare_save_as_overwrite(
                                                                            view,
                                                                            dest_path,
                                                                            fp,
                                                                            mount_for_overwrite,
                                                                        )
                                                                },
                                                            );
                                                            match prepared {
                                                                Ok(job2) => {
                                                                    let job2 = match chosen_encoding {
                                                                        Some(chosen) => job2.with_encoding(chosen),
                                                                        None => job2,
                                                                    };
                                                                    shell.execute_save_job(
                                                                    view,
                                                                    job2,
                                                                    expected_doc_id,
                                                                    prev_doc_path,
                                                                    path.clone(),
                                                                    pre_save_le,
                                                                    true,
                                                                    label.clone(),
                                                                    save_req_id,
                                                                    win,
                                                                    cx,
                                                                    );
                                                                }
                                                                Err(e2) => shell.report(e2, cx),
                                                            }
                                                        } else {
                                                            shell.notice = Some(
                                                                shell.t(
                                                                    "既存ファイルへの上書きを中止しました。元の文書は変更されていません。",
                                                                    "Overwrite cancelled. The original document is unchanged.",
                                                                )
                                                                .into(),
                                                            );
                                                            cx.notify();
                                                        }
                                                    });
                                                })
                                                .detach();
                                            }
                                            Err(_) => {
                                                shell.notice = Some(
                                                    shell.t(
                                                        "保存先の内容を確認できないため上書きできませんでした。元の文書は変更されていません。",
                                                        "Could not verify the destination content; overwrite aborted. The original document is unchanged.",
                                                    )
                                                    .into(),
                                                );
                                                cx.notify();
                                            }
                                        }
                                    });
                                })
                                .detach();
                            } else {
                                s.report_save_failure(view, saved_revision, error, chosen_encoding, cx);
                            }
                        } else {
                            s.report_save_failure(view, saved_revision, error, chosen_encoding, cx);
                        }
                    }
                }
                // R8-FC FC-01 (review F-1): what could not be removed safely
                // was left in place; say where, whatever the outcome. Shown
                // in a dialog so a later status message cannot hide it. While
                // another dialog is open (or about to be) the report stays
                // queued for the next save completion.
                if !s.prompting
                    && !defer_kept_report
                    && let Some(text) = files::kept_temporaries_text(s.language)
                {
                    s.prompting = true;
                    let answer = w.prompt(
                        PromptLevel::Info,
                        s.t("削除せずに残したファイル", "Items left in place"),
                        Some(&text),
                        &[s.t("OK", "OK")],
                        cx,
                    );
                    cx.spawn_in(w, async move |weak_k, cx_k| {
                        let _ = answer.await;
                        let _ = weak_k.update(cx_k, |shell, cx| {
                            shell.prompting = false;
                            cx.notify();
                        });
                    })
                    .detach();
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn choose_encoding(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.isolated || self.prompting {
            return;
        }
        let editor = self.editor.read(cx);
        let view = editor.view;
        let Ok(doc) = editor.app.view(view).map(|v| v.document) else {
            return;
        };
        // R8-FC-R1 (R1-02): one reinterpretation per document at a time
        // (review L-6: per document, so two views of one document cannot
        // race). Asking again while one runs cancels it (its result is
        // discarded; the worker itself finishes in the background and is
        // never applied).
        if let Some(pending) = self.reinterpret_pending.get_mut(&doc) {
            self.notice = Some(
                if pending.wanted {
                    pending.wanted = false;
                    self.t(
                        "文字コードの読み直しを取り消しました（結果は適用しません）",
                        "Reopen with encoding cancelled (its result will not be applied)",
                    )
                } else {
                    self.t(
                        "取り消した文字コードの読み直しの終了を待っています",
                        "Waiting for the cancelled reopen with encoding to finish",
                    )
                }
                .into(),
            );
            cx.notify();
            return;
        }
        let Some(_path) = editor.app.file_info(view).ok().and_then(|info| info.path) else {
            self.notice = Some(
                self.t(
                    "新規文書には読み直すファイルがありません。文字コードを選んで保存するには「文字コードを指定して保存…」を使います",
                    "A new document has no file to reopen. To choose its encoding, use Save with Encoding…",
                )
                .into(),
            );
            cx.notify();
            return;
        };
        let Ok(state) = editor.app.view_state(view) else {
            return;
        };
        if state.dirty {
            self.notice = Some(
                self.t(
                    "文字コードを選び直す前に変更を保存してください",
                    "Save changes before reopening with another encoding",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        let expected = state.revision;
        let existing = editor.app.document_loaded_file(view).ok().flatten();
        // R6: gui-test answer hook — identical continuation, supplied selection index.
        #[cfg(feature = "gui-test")]
        if let Some(idx) = super::encoding_prompt_answer() {
            let encoding = files::ENCODINGS.get(idx).copied();
            if let Some(encoding) = encoding {
                self.start_reinterpret(view, doc, expected, existing, encoding, window, cx);
            }
            return;
        }
        let items = files::ENCODINGS
            .iter()
            .map(|&e| (files::encoding_label(e), files::encoding_group(e)))
            .collect();
        self.prompt_grouped_choice(
            self.t("文字コードを指定して開き直す", "Reopen with Encoding"),
            None,
            items,
            window,
            cx,
            move |s, index, w, cx| {
                if let Some(encoding) = files::ENCODINGS.get(index).copied() {
                    s.start_reinterpret(view, doc, expected, existing, encoding, w, cx);
                }
            },
        );
    }

    /// Phase 8-8-1: asks for one of `items` in two steps, first the group
    /// (`files::encoding_group_labels`), then the item within it, so no alert
    /// has more buttons than fit in one row on screen. A group with a single
    /// item is chosen at once. `on_choice` gets the index into `items`;
    /// cancelling either step chooses nothing.
    fn prompt_grouped_choice(
        &mut self,
        title: &'static str,
        detail: Option<String>,
        items: Vec<(&'static str, usize)>,
        window: &mut Window,
        cx: &mut Context<Self>,
        on_choice: impl FnOnce(&mut Self, usize, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let group_labels = files::encoding_group_labels(self.language);
        let cancel = self.t("キャンセル", "Cancel");
        let mut first: Vec<&str> = group_labels.to_vec();
        first.push(cancel);
        self.prompting = true;
        let response = window.prompt(PromptLevel::Info, title, detail.as_deref(), &first, cx);
        cx.spawn_in(window, async move |weak, cx| {
            let group = response.await.ok().filter(|&g| g < group_labels.len());
            let members: Vec<usize> = items
                .iter()
                .enumerate()
                .filter(|(_, (_, g))| Some(*g) == group)
                .map(|(i, _)| i)
                .collect();
            if members.len() <= 1 {
                let _ = weak.update_in(cx, |s, w, cx| {
                    s.prompting = false;
                    if let Some(&index) = members.first() {
                        on_choice(s, index, w, cx);
                    }
                    cx.notify();
                });
                return;
            }
            let Ok(second) = weak.update_in(cx, |_, w, cx| {
                let mut answers: Vec<&str> = members.iter().map(|&i| items[i].0).collect();
                answers.push(cancel);
                w.prompt(PromptLevel::Info, title, detail.as_deref(), &answers, cx)
            }) else {
                // The window is gone; still release the prompt guard if the
                // view itself survives, so no later chooser is blocked.
                let _ = weak.update(cx, |s, _| s.prompting = false);
                return;
            };
            let pick = second.await.ok().and_then(|p| members.get(p).copied());
            let _ = weak.update_in(cx, |s, w, cx| {
                s.prompting = false;
                if let Some(index) = pick {
                    on_choice(s, index, w, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Phase 8-8-1: the status bar "Format" button. Reopening with another
    /// encoding (same bytes, read differently) and saving in another encoding
    /// (same text, written differently) are offered as separate choices.
    pub(super) fn choose_format_action(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.isolated || self.prompting {
            return;
        }
        self.prompting = true;
        let answers = [
            self.t("文字コードを指定して開き直す…", "Reopen with Encoding…"),
            self.t("文字コードを指定して保存…", "Save with Encoding…"),
            self.t("改行コード…", "Line Ending…"),
            self.t("キャンセル", "Cancel"),
        ];
        let detail = self.t(
            "開き直す: ファイルの内容（バイト列）を別の文字コードとして読み直します。文書の文字は変わることがあります。\n保存: 今の文書の文字を別の文字コードに変換して保存します。",
            "Reopen: reads the file's bytes again as another encoding; the characters shown may change.\nSave: converts the document's current characters to another encoding and saves them.",
        );
        let response = window.prompt(
            PromptLevel::Info,
            self.t("文字コード・改行コード", "Encoding and Line Ending"),
            Some(detail),
            &answers,
            cx,
        );
        cx.spawn_in(window, async move |weak, cx| {
            let index = response.await.ok();
            let _ = weak.update_in(cx, |s, w, cx| {
                s.prompting = false;
                match index {
                    Some(0) => s.choose_encoding(w, cx),
                    Some(1) => s.choose_save_encoding(w, cx),
                    Some(2) => s.choose_newline(w, cx),
                    _ => {}
                }
            });
        })
        .detach();
    }

    /// Phase 8-8-1: "Save with Encoding". Converts the document's current text
    /// to the chosen encoding and saves it through the ordinary save pipeline:
    /// in place, or with Save As (a new document always goes to Save As).
    /// Nothing changes until that save succeeds; text the encoding cannot hold
    /// is refused with the character and its position.
    pub(super) fn choose_save_encoding(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.isolated || self.prompting {
            return;
        }
        let view = match self.active_save_target_view(cx) {
            Ok(view) => view,
            Err(message) => {
                self.notice = Some(SharedString::from(message));
                cx.notify();
                return;
            }
        };
        let Ok(info) = self.editor.read(cx).app.file_info(view) else {
            return;
        };
        let current = files::encoding_with_bom_label(info.encoding, info.has_bom, self.language);
        let path = info.path;
        let items = files::SAVE_ENCODINGS
            .iter()
            .map(|&(encoding, bom)| {
                (
                    files::encoding_with_bom_label(encoding, bom, self.language),
                    files::encoding_group(encoding),
                )
            })
            .collect();
        let detail = match self.language {
            crate::settings::Language::Japanese => format!(
                "現在の文字コード: {current}\n\n今の文書の文字を選んだ文字コードに変換して保存します。変換できない文字があるときは保存しません。\nファイルを別の文字コードとして読み直すときは「文字コードを指定して開き直す」を使います。"
            ),
            crate::settings::Language::English => format!(
                "Current encoding: {current}\n\nThe document's current characters are converted to the chosen encoding and saved. Nothing is saved if a character cannot be converted.\nTo read the file again as another encoding, use Reopen with Encoding."
            ),
        };
        self.prompt_grouped_choice(
            self.t("文字コードを指定して保存", "Save with Encoding"),
            Some(detail),
            items,
            window,
            cx,
            move |s, index, w, cx| {
                if let Some(&(encoding, bom)) = files::SAVE_ENCODINGS.get(index) {
                    let chosen = crate::SaveEncoding::new(encoding, bom);
                    s.choose_save_encoding_target(view, path, current, chosen, w, cx);
                }
            },
        );
    }

    fn choose_save_encoding_target(
        &mut self,
        view: ViewId,
        path: Option<PathBuf>,
        current: &'static str,
        chosen: crate::SaveEncoding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.isolated || self.prompting {
            return;
        }
        let new_label = files::encoding_with_bom_label(chosen.encoding, chosen.bom, self.language);
        let Some(existing) = path else {
            // A new document: choose where to save it.
            self.save_as_with_encoding(view, None, chosen, window, cx);
            return;
        };
        let name = existing
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let detail = match self.language {
            crate::settings::Language::Japanese => format!(
                "{current} → {new_label}\n\n上書き保存すると「{name}」を {new_label} で保存します。名前を付けて保存すると元のファイルは変更しません。"
            ),
            crate::settings::Language::English => format!(
                "{current} → {new_label}\n\nSave replaces \"{name}\" with the document in {new_label}. Save As leaves the original file unchanged."
            ),
        };
        let answers = [
            self.t("上書き保存", "Save"),
            self.t("名前を付けて保存…", "Save As…"),
            self.t("キャンセル", "Cancel"),
        ];
        self.prompting = true;
        let response = window.prompt(
            PromptLevel::Info,
            self.t("文字コードを指定して保存", "Save with Encoding"),
            Some(&detail),
            &answers,
            cx,
        );
        cx.spawn_in(window, async move |weak, cx| {
            let index = response.await.ok();
            let _ = weak.update_in(cx, |s, w, cx| {
                s.prompting = false;
                match index {
                    Some(0) => s.begin_save_with_encoding(view, None, Some(chosen), w, cx),
                    Some(1) => s.save_as_with_encoding(view, Some(existing), chosen, w, cx),
                    _ => {}
                }
            });
        })
        .detach();
    }

    fn save_as_with_encoding(
        &mut self,
        view: ViewId,
        previous: Option<PathBuf>,
        chosen: crate::SaveEncoding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.prompting = true;
        let picker = files::pick_save_path(cx, previous.as_deref(), self.language);
        cx.spawn_in(window, async move |weak, cx| {
            let picked = picker.await;
            let _ = weak.update_in(cx, |s, w, cx| {
                s.prompting = false;
                match picked {
                    Ok(Some(path)) => {
                        s.begin_save_with_encoding(view, Some(path), Some(chosen), w, cx);
                    }
                    Ok(None) => {}
                    Err(_) => s.dialog_failed(cx),
                }
            });
        })
        .detach();
    }

    /// R8-FC-R1 (R1-02): re-verifies and re-decodes the document's exact
    /// observed generation on the background executor (it may read a network
    /// share). The GUI thread only applies the result, and only when this is
    /// still the tab's wanted request, the tab still exists, and the document
    /// still holds the same generation, revision and path (otherwise the
    /// document is left exactly as it is).
    #[allow(clippy::too_many_arguments)]
    fn start_reinterpret(
        &mut self,
        view: crate::ViewId,
        doc: crate::DocumentId,
        expected: momiji_core::Revision,
        existing: Option<momiji_storage::LoadedFile>,
        encoding: Encoding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(base) = existing else {
            self.report(crate::AppError::MissingSourceProvenance, cx);
            return;
        };
        self.reinterpret_seq = self.reinterpret_seq.wrapping_add(1);
        let seq = self.reinterpret_seq;
        if self.reinterpret_pending.contains_key(&doc) {
            return;
        }
        self.reinterpret_pending
            .insert(doc, super::ReinterpretPending { seq, wanted: true });
        let progress: SharedString = self
            .t(
                "文字コードを指定して読み直しています…（もう一度選ぶと取り消します）",
                "Reopening with encoding… (choose it again to cancel)",
            )
            .into();
        self.notice = Some(progress.clone());
        cx.notify();
        let background = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            // R4 E-04: reuse the exact observed generation after a bounded
            // re-verification; an external change is reported as a conflict,
            // never replaced by a fresh load that bypasses approval.
            let (base, loaded) = background
                .spawn(async move {
                    let loaded = crate::OpenDocument::reinterpret_from(&base, Some(encoding))
                        .map(crate::OpenDocument::prepared);
                    (base, loaded)
                })
                .await;
            let _ = weak.update_in(cx, |s, w, cx| {
                let current = s
                    .reinterpret_pending
                    .get(&doc)
                    .is_some_and(|p| p.seq == seq && p.wanted);
                if s.reinterpret_pending
                    .get(&doc)
                    .is_some_and(|p| p.seq == seq)
                {
                    s.reinterpret_pending.remove(&doc);
                }
                let alive = s
                    .editor
                    .read(cx)
                    .app
                    .view(view)
                    .is_ok_and(|v| v.document == doc);
                if !current || !alive {
                    // Cancelled, superseded, or the tab was closed: nothing
                    // is applied; only our own progress notice is cleared
                    // (L-5), never another notice shown meanwhile.
                    if s.notice
                        .as_ref()
                        .is_some_and(|n| n.as_ref() == progress.as_ref())
                    {
                        s.notice = None;
                    }
                    cx.notify();
                    return;
                }
                match loaded.and_then(|loaded| {
                    s.editor.update(cx, |editor, cx| {
                        editor
                            .app
                            .reload_reinterpreted(view, expected, &base, loaded)?;
                        if editor.view == view {
                            editor.switch_view(view, w, cx)?;
                        }
                        Ok(())
                    })
                }) {
                    Ok(()) => {
                        // Phase 10-1: the drafts are of the text before; its revisions too.
                        s.drafts_replaced_by_the_file(doc, false, cx);
                        s.notice = None;
                    }
                    Err(error) => s.report(error, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn choose_newline(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.isolated || self.prompting {
            return;
        }
        let view = self.editor.read(cx).view;
        self.prompting = true;
        let response = window.prompt(
            PromptLevel::Info,
            self.t("文書の改行コードを変更", "Change Document Line Endings"),
            Some(self.t("変更は元に戻せます。", "This edit can be undone.")),
            &["LF", "CRLF", "CR", self.t("キャンセル", "Cancel")],
            cx,
        );
        cx.spawn_in(window, async move |weak, cx| {
            let index = response.await.ok();
            let _ = weak.update_in(cx, |s, _, cx| {
                s.prompting = false;
                if let Some(ending) = index.and_then(|i| {
                    [LineEnding::Lf, LineEnding::CrLf, LineEnding::Cr]
                        .get(i)
                        .copied()
                }) {
                    let result = s.editor.update(cx, |editor, cx| {
                        editor.app.convert_line_endings(view, ending)?;
                        editor.set_line_ending(ending);
                        cx.notify();
                        Ok(())
                    });
                    match result {
                        Ok(()) => {
                            s.notice = Some(
                                s.t("改行コードを変更しました", "Line endings changed")
                                    .into(),
                            )
                        }
                        Err(error) => s.report(error, cx),
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn check_external(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.isolated || self.prompting || self.quitting {
            return;
        }
        self.check_large_diff_external(window, cx);
        // Phase 8-10-1: all open documents, now (the periodic look may be up to a second away).
        self.external_look_now(window, cx);
        if self.external.auto_reload() {
            return;
        }
        let Some(check) = self.external.activation_check() else {
            return;
        };
        self.check_external_watcher_async(std::sync::Arc::clone(&check), window, cx);
        let editor = self.editor.read(cx);
        let view = editor.view;
        let Ok(Some(job)) = editor.app.external_check(view) else {
            return;
        };
        let origin = editor
            .app
            .view(view)
            .ok()
            .and_then(|view| editor.app.external_origin(view.document));
        let task = cx.background_executor().spawn(async move {
            #[cfg(feature = "gui-test")]
            super::external_sync::test_gate::pass();
            let result = job.run();
            drop(check);
            result
        });
        cx.spawn_in(window, async move |weak, cx| {
            let result = task.await;
            let _ = weak.update_in(cx, |s, _, cx| {
                // What was checked must still be the shown document's file.
                let app = &s.editor.read(cx).app;
                if s.editor.read(cx).view != view
                    || !origin.is_some_and(|origin| app.external_origin_holds(&origin))
                {
                    return;
                }
                if let Err(error) = result {
                    s.report(error, cx);
                }
            });
        })
        .detach();
    }
}

pub(super) fn path_label(path: &Path) -> SharedString {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
        .into()
}
