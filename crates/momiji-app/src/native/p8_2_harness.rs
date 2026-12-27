// SPDX-License-Identifier: Apache-2.0

//! Phase 8-2 sync-folder acceptance harness.
//!
//! Uses real Shell/Editor/Document/save/compare paths with isolated temporary
//! directories. It does not connect to any cloud service.

use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui::{Context, EntityInputHandler, Window};
use momiji_core::BytePos;
use momiji_storage::sync::{
    SyncDisplayState, SyncService, conflict_candidates, validate_sync_root,
};

use super::a6_harness::wait_for;
use super::{Shell, sync_protected_paths};
use crate::sync_runtime::{SYNC_MAX_ACTIVE_TASKS, SyncRuntime};

fn status(yes: bool) -> &'static str {
    if yes { "PASS" } else { "FAIL" }
}

fn write_report(path: &Path, report: &str) {
    let _ = std::fs::write(path, report);
}

fn active_path(shell: &Shell, cx: &mut Context<Shell>) -> Option<PathBuf> {
    let editor = shell.editor.read(cx);
    editor
        .app
        .file_info(editor.view)
        .ok()
        .and_then(|info| info.path)
}

fn sync_label(shell: &Shell, cx: &mut Context<Shell>) -> String {
    shell
        .sync_status(cx)
        .map(|(label, _)| label.to_string())
        .unwrap_or_default()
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
            let sync_dir = root.join("restart-sync");
            let _ = std::fs::create_dir_all(&sync_dir);
            let _ = std::fs::write(sync_dir.join("a.txt"), "restart\r\n");
            let _ = weak.update_in(cx, |s, w, cx| {
                s.add_sync_root_path(sync_dir.clone(), w, cx);
            });
            let ok = wait_for(&weak, cx, |s, _, _| {
                s.sync
                    .roots()
                    .iter()
                    .any(|entry| entry.status.is_valid())
                    .then_some(())
            })
            .await
            .is_some();
            let saved = weak
                .update_in(cx, |s, _, _| {
                    s.save_user_settings_to_disk();
                    s.sync.roots().len() == 1
                })
                .unwrap_or(false);
            write_report(
                &state_path,
                &format!(
                    "P8_2_RESTART_SET_STATUS={}\nroot={}\n",
                    status(ok && saved),
                    sync_dir.display()
                ),
            );
            cx.background_executor()
                .timer(Duration::from_millis(250))
                .await;
            let _ = weak.update_in(cx, |_, _, cx| cx.quit());
            return;
        }

        if phase == "restart-check" {
            // The restart gate must prove the persisted root was reloaded AND
            // revalidated from disk, and that a real document inside it is
            // reported as managed (not merely that an in-memory entry exists).
            let valid = wait_for(&weak, cx, |s, _, _| {
                (!s.sync.roots().is_empty()
                    && s.sync.roots().iter().all(|entry| entry.status.is_valid()))
                .then_some(())
            })
            .await
            .is_some();
            let restart_doc = weak
                .update_in(cx, |s, _, _| {
                    s.sync
                        .roots()
                        .first()
                        .map(|entry| entry.root.path.join("a.txt"))
                })
                .ok()
                .flatten();
            let canonical_ok = weak
                .update_in(cx, |s, _, _| {
                    let entry = s.sync.roots().first();
                    entry.is_some_and(|entry| {
                        entry.root.path.ends_with("restart-sync")
                            && entry.root.canonical.ends_with("restart-sync")
                            && entry.root.canonical.is_absolute()
                            && entry.root.service == SyncService::Other
                            && entry.root.enabled
                            && entry.root.identity.is_known()
                    })
                })
                .unwrap_or(false);
            let mut opened = false;
            let mut located = false;
            if let Some(restart_doc) = restart_doc.clone() {
                let _ = weak.update_in(cx, |s, w, cx| {
                    s.open_path_in_new_tab(restart_doc.clone(), None, None, w, cx);
                });
                opened = wait_for(&weak, cx, |s, _, cx| {
                    (active_path(s, cx).as_deref() == Some(restart_doc.as_path())).then_some(())
                })
                .await
                .is_some();
                let _ = weak.update_in(cx, |s, w, cx| s.ensure_active_sync_document(w, cx));
                located = wait_for(&weak, cx, |s, _, _| {
                    s.sync
                        .document_location(&restart_doc)
                        .and_then(|location| location.root_id)
                        .map(|_| ())
                })
                .await
                .is_some();
            }
            let label = weak
                .update_in(cx, |s, _, cx| sync_label(s, cx))
                .unwrap_or_default();
            let document_ok = label.contains("ローカル保存済み");
            let detail = weak
                .update_in(cx, |s, _, _| {
                    let entry = s.sync.roots().first();
                    format!(
                        "roots={} canonical={:?} statuses={:?}\n",
                        s.sync.roots().len(),
                        entry.map(|entry| entry.root.canonical.clone()),
                        s.sync
                            .roots()
                            .iter()
                            .map(|entry| entry.status.label(true))
                            .collect::<Vec<_>>()
                    )
                })
                .unwrap_or_default();
            let restart_ok = valid && canonical_ok && opened && located && document_ok;
            let _ = weak.update_in(cx, |s, _, _| s.sync.cancel_all());
            write_report(
                &state_path,
                &format!(
                    "P8_2_RESTART_STATUS={}\ncanonical_ok={canonical_ok} opened={opened} located={located} document_ok={document_ok} label={label}\n{detail}",
                    status(restart_ok)
                ),
            );
            cx.background_executor()
                .timer(Duration::from_millis(250))
                .await;
            let _ = weak.update_in(cx, |_, _, cx| cx.quit());
            return;
        }

        let sync_dir = root.join("sync-root");
        let sync_dir2 = root.join("sync-root-2");
        let _ = std::fs::create_dir_all(&sync_dir);
        let _ = std::fs::create_dir_all(&sync_dir2);
        let note = sync_dir.join("note.txt");
        let note2 = sync_dir.join("note2.txt");
        let conflicted = sync_dir.join("note2 (conflicted copy 2026-01-01).txt");
        let _ = std::fs::write(&note, "最初の行\r\n二行目\r\n");
        let _ = std::fs::write(&note2, "競合候補の本文\r\n");
        let _ = std::fs::write(&conflicted, "候補\r\n");
        let stage = |name: &str| {
            use std::io::Write;
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(root.join("p82-stage"))
            {
                let _ = writeln!(file, "{name}");
            }
        };
        stage("setup");

        // B-P8-02: a private-data-containing root must be refused. `/` (on Windows the root of
        // the drive) is guaranteed to contain the isolated private paths.
        let private_ok = {
            let protected = sync_protected_paths();
            matches!(
                validate_sync_root(root.ancestors().last().unwrap_or(&root), &protected, &[]),
                Err(momiji_storage::sync::SyncRootError::UnsafePrivateOverlap { .. })
            )
        };

        stage("roots");
        // Root management through the real add path.
        let _ = weak.update_in(cx, |s, w, cx| {
            s.add_sync_root_path(sync_dir.clone(), w, cx);
        });
        let root_ready = wait_for(&weak, cx, |s, _, _| {
            s.sync
                .roots()
                .iter()
                .find(|entry| entry.root.path == sync_dir)
                .filter(|entry| entry.status.is_valid())
                .map(|_| ())
        })
        .await
        .is_some();
        let root_snapshot = weak
            .update_in(cx, |s, _, _| {
                let entry = s
                    .sync
                    .roots()
                    .iter()
                    .find(|entry| entry.root.path == sync_dir)?;
                Some((
                    entry.root.display_name.clone(),
                    entry.root.service,
                    entry.status.is_valid(),
                    entry.root.canonical.clone(),
                ))
            })
            .unwrap_or(None);
        let root_ok = root_ready
            && root_snapshot
                .as_ref()
                .is_some_and(|(name, service, valid, canonical)| {
                    !name.is_empty()
                        && *service == SyncService::Other
                        && *valid
                        && Some(canonical) == std::fs::canonicalize(&sync_dir).ok().as_ref()
                });

        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(note.clone(), None, None, w, cx);
        });
        let opened = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(note.as_path())).then_some(())
        })
        .await
        .is_some();
        let _ = weak.update_in(cx, |s, w, cx| s.ensure_active_sync_document(w, cx));
        let doc_ready = wait_for(&weak, cx, |s, _, _| {
            s.sync.document_location(&note).map(|_| ())
        })
        .await
        .is_some();
        let opened = opened && doc_ready;
        let clean_label = weak
            .update_in(cx, |s, _, cx| sync_label(s, cx))
            .unwrap_or_default();
        let clean_ok = opened
            && clean_label.contains("ローカル保存済み")
            && clean_label.contains("クラウド不明");

        stage("edit");
        // Real edit, dirty status, save, clean status.
        let edited = weak
            .update_in(cx, |s, w, cx| {
                s.editor.update(cx, |ed, cx| {
                    let view = ed.view;
                    let _ = ed.app.dispatch(
                        view,
                        crate::CommandId::SetSelection,
                        crate::CommandArgs::Selections(vec![momiji_core::Selection::caret(
                            BytePos(0),
                        )]),
                    );
                    ed.replace_text_in_range(None, "追記", w, cx);
                    ed.app
                        .snapshot(view)
                        .ok()
                        .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())
                        .is_some_and(|text| text.starts_with("追記最初の行"))
                })
            })
            .unwrap_or(false);
        let dirty = wait_for(&weak, cx, |s, _, cx| {
            s.editor
                .read(cx)
                .app
                .view_state(s.editor.read(cx).view)
                .ok()
                .filter(|state| state.dirty)
                .map(|_| ())
        })
        .await
        .is_some();
        let dirty_label = weak
            .update_in(cx, |s, _, cx| sync_label(s, cx))
            .unwrap_or_default();
        let dirty_ok = edited && dirty && dirty_label.contains("未保存");

        let _ = weak.update_in(cx, |s, w, cx| s.save_active(false, w, cx));
        let saved = wait_for(&weak, cx, |s, _, cx| {
            s.editor
                .read(cx)
                .app
                .view_state(s.editor.read(cx).view)
                .ok()
                .filter(|state| !state.dirty)
                .map(|_| ())
        })
        .await
        .is_some();
        let saved_label = weak
            .update_in(cx, |s, _, cx| sync_label(s, cx))
            .unwrap_or_default();
        let saved_ok = saved && saved_label.contains("ローカル保存済み");

        stage("external");
        // External change: real disk write, existing watcher, no data loss,
        // existing compare action.
        let _ = cx
            .background_executor()
            .spawn({
                let path = note.clone();
                async move { std::fs::write(path, "外部の変更\r\n").ok() }
            })
            .await;
        // Phase 8-10-1: the banner of an unmodified document (following switched off).
        let _ = weak.update_in(cx, |s, w, cx| {
            s.external.set_auto_reload(false);
            s.check_external(w, cx);
        });
        let conflict = wait_for(&weak, cx, |s, _, _| {
            s.phase7.external_conflict.as_ref().map(|c| c.conflict_id)
        })
        .await;
        let conflict_ok = if let Some(conflict_id) = conflict {
            weak.update_in(cx, |s, w, cx| {
                let text = s
                    .editor
                    .read(cx)
                    .app
                    .snapshot(s.editor.read(cx).view)
                    .ok()
                    .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())
                    .unwrap_or_default();
                let preserved = text.starts_with("追記最初の行");
                let label = sync_label(s, cx);
                s.conflict_action_compare_disk(conflict_id, w, cx);
                preserved && label.contains("外部変更")
            })
            .unwrap_or(false)
        } else {
            false
        };
        let compare_tab = wait_for(&weak, cx, |s, _, _| s.active_diff_tab_id().map(|_| ()))
            .await
            .is_some();
        let _ = weak.update_in(cx, |s, w, cx| {
            if let Some(id) = s.active_diff_tab_id()
                && let Some(index) = s.tabs.iter().position(|tab| tab.diff_tab == Some(id))
            {
                s.close_tab(index, w, cx);
            }
            s.phase7.external_conflict = None;
        });

        stage("move");
        // Save As moves the document out of its original path but stays in the
        // same sync root; the state must follow the new path.
        let moved = sync_dir.join("moved.txt");
        let moved_ok = weak
            .update_in(cx, |s, w, cx| {
                let view = s.editor.read(cx).view;
                s.begin_save(view, Some(moved.clone()), w, cx);
            })
            .is_ok()
            && wait_for(&weak, cx, |s, _, cx| {
                (active_path(s, cx).as_deref() == Some(moved.as_path())).then_some(())
            })
            .await
            .is_some();
        let _ = weak.update_in(cx, |s, w, cx| s.ensure_active_sync_document(w, cx));
        let moved_doc_ready = wait_for(&weak, cx, |s, _, _| {
            s.sync.document_location(&moved).map(|_| ())
        })
        .await
        .is_some();
        let moved_label = weak
            .update_in(cx, |s, _, cx| sync_label(s, cx))
            .unwrap_or_default();
        let moved_ok = moved_ok && moved_doc_ready && moved_label.contains("ローカル保存済み");

        stage("candidate");
        // Conflict-copy candidate: auxiliary only, never deleted.
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(note2.clone(), None, None, w, cx);
        });
        let note2_opened = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(note2.as_path())).then_some(())
        })
        .await
        .is_some();
        let _ = weak.update_in(cx, |s, w, cx| s.ensure_active_sync_document(w, cx));
        let note2_doc_ready = wait_for(&weak, cx, |s, _, _| {
            s.sync.document_location(&note2).map(|_| ())
        })
        .await
        .is_some();
        let note2_opened = note2_opened && note2_doc_ready;
        let _ = weak.update_in(cx, |s, w, cx| s.check_conflict_candidates(w, cx));
        let hint = wait_for(&weak, cx, |s, _, _| {
            s.sync.conflict_hint(&note2).map(|hints| hints.len())
        })
        .await;
        let candidate_ok = note2_opened
            && hint.is_some_and(|count| count >= 1)
            && conflicted.is_file()
            && !conflict_candidates(&sync_dir, "note2.txt", 32)
                .unwrap_or_default()
                .is_empty();
        let candidate_label = weak
            .update_in(cx, |s, _, cx| sync_label(s, cx))
            .unwrap_or_default();

        stage("rootlist");
        // Root list operation: add/toggle/remove a second root.
        let _ = weak.update_in(cx, |s, w, cx| {
            s.add_sync_root_path(sync_dir2.clone(), w, cx);
        });
        let second_ready = wait_for(&weak, cx, |s, _, _| {
            (s.sync.roots().len() == 2
                && s.sync
                    .roots()
                    .iter()
                    .find(|entry| entry.root.path == sync_dir2)
                    .is_some_and(|entry| entry.status.is_valid()))
            .then_some(())
        })
        .await
        .is_some();
        let settings_ui_ok = weak
            .update_in(cx, |s, _, cx| {
                s.panels.show_settings = true;
                let colors =
                    super::Palette::from_tokens(super::theme::ThemeTokens::new(false, true));
                let _ = s.render_settings_panel(colors, cx);
                let ok = s.panels.show_settings;
                s.panels.show_settings = false;
                ok
            })
            .unwrap_or(false);
        let management_ok = second_ready
            && settings_ui_ok
            && weak
                .update_in(cx, |s, w, cx| {
                    let second = s
                        .sync
                        .roots()
                        .iter()
                        .find(|entry| entry.root.path == sync_dir2)
                        .map(|entry| entry.id);
                    let first = s
                        .sync
                        .roots()
                        .iter()
                        .find(|entry| entry.root.path == sync_dir)
                        .map(|entry| entry.id);
                    let mut ok = second.is_some() && first.is_some();
                    if let Some(id) = second {
                        s.set_sync_root_enabled(id, false, w, cx);
                        ok &= s.sync.root(id).is_some_and(|entry| !entry.root.enabled);
                        s.remove_sync_root(id, cx);
                        ok &= s.sync.roots().len() == 1;
                    }
                    ok
                })
                .unwrap_or(false);

        stage("bounds");
        // Pure bounded-I/O state machine: two active, four queued, then full.
        let bounds_ok = {
            let mut runtime = SyncRuntime::default();
            let _ = runtime.set_protected_paths(Vec::new());
            for index in 0..7 {
                let _ = runtime.push_test_root(&format!("/tmp/p8-bounds-{index}"));
            }
            let doc0 = PathBuf::from("/tmp/p8-bounds-doc-0");
            let doc1 = PathBuf::from("/tmp/p8-bounds-doc-1");
            let first = runtime.submit_document_check(&doc0);
            let second = runtime.submit_document_check(&doc1);
            let mut queued = true;
            for index in 2..6 {
                let doc = PathBuf::from(format!("/tmp/p8-bounds-doc-{index}"));
                queued &= matches!(
                    runtime.submit_document_check(&doc),
                    crate::sync_runtime::SubmitOutcome::Queued
                );
            }
            let doc6 = PathBuf::from("/tmp/p8-bounds-doc-6");
            let full = matches!(
                runtime.submit_document_check(&doc6),
                crate::sync_runtime::SubmitOutcome::Full
            );
            let snapshot = runtime.resources();
            runtime.cancel_all();
            let after_cancel = runtime.resources();
            matches!(first, crate::sync_runtime::SubmitOutcome::Started(_))
                && matches!(second, crate::sync_runtime::SubmitOutcome::Started(_))
                && queued
                && full
                && snapshot.active == SYNC_MAX_ACTIVE_TASKS
                && snapshot.queued == 4
                && after_cancel.active == SYNC_MAX_ACTIVE_TASKS
                && after_cancel.queued == 0
                && snapshot.reserved_bytes <= crate::sync_runtime::SYNC_MAX_MANAGEMENT_BYTES
        };

        stage("uncertain");
        // Save-uncertainty display is explicit and never claims success.
        let uncertain_ok = {
            let mut runtime = SyncRuntime::default();
            let _ = runtime.set_protected_paths(Vec::new());
            let id = runtime.push_test_root(&sync_dir.to_string_lossy());
            let generation = runtime.root_generation();
            let identity = runtime.root(id).unwrap().root.identity;
            runtime.apply_document_result(
                note.clone(),
                generation,
                Ok(momiji_storage::sync::DocumentResolution {
                    canonical: note.clone(),
                    root: Some((id, identity)),
                }),
            );
            runtime.display_state(
                Some(note.as_path()),
                crate::sync_runtime::SyncDocConditions {
                    dirty: true,
                    save_uncertain: true,
                    ..Default::default()
                },
            ) == SyncDisplayState::ManagedSaveUncertain
                && runtime.display_state(
                    Some(note.as_path()),
                    crate::sync_runtime::SyncDocConditions {
                        dirty: true,
                        ..Default::default()
                    },
                ) == SyncDisplayState::ManagedDirty
        };

        stage("cleanup");
        // Clean up tabs and roots; wait for all sync slots to finish.
        let _ = weak.update_in(cx, |s, w, cx| {
            while let Some(index) = s
                .tabs
                .iter()
                .position(|tab| tab.diff_tab.is_some() || tab.folder_compare_tab.is_some())
            {
                let before = s.tabs.len();
                s.close_tab(index, w, cx);
                if s.tabs.len() == before {
                    break;
                }
            }
            let mut attempts = 0;
            while s.tabs.len() > 1 && attempts < 8 {
                let before = s.tabs.len();
                s.close_tab(s.tabs.len() - 1, w, cx);
                if s.tabs.len() == before {
                    break;
                }
                attempts += 1;
            }
            let ids: Vec<u64> = s.sync.roots().iter().map(|entry| entry.id).collect();
            for id in ids {
                s.remove_sync_root(id, cx);
            }
            s.save_user_settings_to_disk();
        });
        let files_preserved = moved.is_file() && note2.is_file() && conflicted.is_file();
        let cleanup_ok = wait_for(&weak, cx, |s, _, _| {
            let resources = s.sync.resources();
            (resources.active == 0
                && resources.queued == 0
                && resources.reserved_bytes == s.sync.base_bytes()
                && s.sync.roots().is_empty())
            .then_some(())
        })
        .await
        .is_some();

        let final_resources = weak
            .update_in(cx, |s, _, _| (s.sync.resources(), s.sync.roots().len()))
            .unwrap_or((
                crate::sync_runtime::SyncResourceSnapshot {
                    active: 99,
                    queued: 99,
                    reserved_bytes: 99,
                },
                99,
            ));
        let report = format!(
            "P8_2_ROOT_MANAGEMENT_STATUS={}\n\
             P8_2_PRIVATE_SEPARATION_STATUS={}\n\
             P8_2_STATE_TRANSITIONS_STATUS={}\n\
             P8_2_EXTERNAL_CONFLICT_STATUS={}\n\
             P8_2_CONFLICT_CANDIDATE_STATUS={}\n\
             P8_2_IO_BOUNDS_STATUS={}\n\
             P8_2_SAVE_UNCERTAIN_STATUS={}\n\
             P8_2_CLEANUP_STATUS={}\n\
             clean_label={clean_label}\n\
             dirty_label={dirty_label}\n\
             saved_label={saved_label}\nmoved_label={moved_label}\n\
             candidate_label={candidate_label}\n\
             root_status={root_snapshot:?}\n             final_resources={final_resources:?}\n",
            status(root_ok && management_ok),
            status(private_ok),
            status(clean_ok && dirty_ok && saved_ok && moved_ok),
            status(conflict_ok && compare_tab),
            status(candidate_ok),
            status(bounds_ok),
            status(uncertain_ok),
            status(cleanup_ok && files_preserved),
        );
        write_report(&state_path, &report);
        cx.background_executor()
            .timer(Duration::from_millis(250))
            .await;
        let _ = weak.update_in(cx, |_, _, cx| cx.quit());
    })
    .detach();
}
