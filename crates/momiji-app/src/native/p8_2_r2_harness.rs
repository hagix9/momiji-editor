// SPDX-License-Identifier: Apache-2.0

//! Phase 8-2-R2 acceptance harness: production timeout path, synced-document
//! save uncertainty, real status display and conflict partial results.

use std::path::PathBuf;
use std::time::Duration;

use gpui::{Context, EntityInputHandler, Window};
use momiji_core::BytePos;

use super::Shell;
use super::a6_harness::wait_for;
use crate::storage::{
    SaveTestFailpoint, clear_save_test_failpoint, release_save_test_hold, save_test_entered,
    save_test_executions, set_save_test_failpoint,
};
use crate::sync_runtime::{SYNC_TASK_TIMEOUT, SubmitOutcome, SyncResourceSnapshot, SyncRootStatus};

fn status(yes: bool) -> &'static str {
    if yes { "PASS" } else { "FAIL" }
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
    _phase: String,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    cx.spawn_in(window, async move |weak, cx| {
        let root = state_path
            .parent()
            .expect("validated fixture path")
            .to_path_buf();
        let sync_root = root.join("sync-root");
        let outside = root.join("outside.txt");
        let _ = std::fs::create_dir_all(&sync_root);
        let _ = std::fs::write(&outside, "outside\r\n");

        let _ = weak.update_in(cx, |s, w, cx| {
            s.add_sync_root_path(sync_root.clone(), w, cx);
        });
        let root_id = wait_for(&weak, cx, |s, _, _| {
            s.sync
                .roots()
                .iter()
                .find(|entry| entry.root.path == sync_root)
                .filter(|entry| entry.status.is_valid())
                .map(|entry| entry.id)
        })
        .await;

        let synced_doc = sync_root.join("synced.txt");
        let _ = std::fs::write(&synced_doc, "synced body\r\n");
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(synced_doc.clone(), None, None, w, cx);
        });
        let synced_open = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(synced_doc.as_path())).then_some(())
        })
        .await
        .is_some();
        let _ = weak.update_in(cx, |s, w, cx| s.ensure_active_sync_document(w, cx));
        let synced_ready = wait_for(&weak, cx, |s, _, _| {
            s.sync
                .document_location(&synced_doc)
                .filter(|location| location.root_id.is_some() && !location.unavailable)
                .map(|_| ())
        })
        .await
        .is_some();
        let synced_label = weak
            .update_in(cx, |s, _, cx| sync_label(s, cx))
            .unwrap_or_default();
        let synced_before_ok = synced_open
            && synced_ready
            && synced_label.contains("ローカル保存済み");

        // Production timeout path: hold real background work beyond the
        // configured deadline, observe the state transition while the OS work
        // is still blocked, then release it and verify the delayed result is
        // discarded and the slots/charges are released.
        let timeout_doc = sync_root.join("timeout-extra.txt");
        let _ = std::fs::write(&timeout_doc, "timeout\r\n");
        let mut timeout_root_ok = false;
        let mut timeout_doc_ok = false;
        let mut timeout_gui_ok = false;
        let mut delayed_discarded = false;
        let mut timeout_settled = false;
        let mut gui_probe: Option<(bool, String, Option<bool>)> = None;
        if let Some(root_id) = root_id {
            crate::sync_runtime::set_sync_test_hold(true);
                let _ = weak.update_in(cx, |s, w, cx| s.schedule_sync_check(root_id, w, cx));
            let dispatched = weak
                .update_in(cx, |s, w, cx| match s.sync.submit_document_check(&timeout_doc) {
                    SubmitOutcome::Started(start) => {
                        s.spawn_sync_task(start, w, cx);
                        true
                    }
                    SubmitOutcome::Queued => true,
                    SubmitOutcome::Full => false,
                })
                .unwrap_or(false);
                cx.background_executor()
                .timer(SYNC_TASK_TIMEOUT + Duration::from_millis(700))
                .await;
                timeout_root_ok = weak
                .update_in(cx, |s, _, _| {
                    s.sync
                        .root(root_id)
                        .is_some_and(|entry| matches!(entry.status, SyncRootStatus::Invalid(_)))
                })
                .unwrap_or(false);
            timeout_doc_ok = dispatched
                && weak
                    .update_in(cx, |s, _, _| {
                        s.sync
                            .document_location(&timeout_doc)
                            .is_some_and(|location| location.unavailable)
                    })
                    .unwrap_or(false);
                let timeout_label = weak
                .update_in(cx, |s, _, cx| sync_label(s, cx))
                .unwrap_or_default();
            timeout_root_ok &= timeout_label.contains("ルート利用不能");
            gui_probe = weak
                .update_in(cx, |s, w, cx| {
                    let view = s.editor.read(cx).view;
                    s.editor.update(cx, |ed, cx| {
                        let _ = ed.app.dispatch(
                            view,
                            crate::CommandId::SetSelection,
                            crate::CommandArgs::Selections(vec![momiji_core::Selection::caret(
                                BytePos(0),
                            )]),
                        );
                        ed.replace_text_in_range(None, "待機中編集", w, cx);
                        let text = ed
                            .app
                            .snapshot(view)
                            .ok()
                            .and_then(|sn| {
                                sn.text(BytePos(0)..BytePos(sn.byte_len())).ok()
                            })
                            .unwrap_or_default();
                        Some((
                            text.starts_with("待機中編集"),
                            text.chars().take(12).collect::<String>(),
                            ed.app.view_state(view).ok().map(|state| state.read_only),
                        ))
                    })
                })
                .ok()
                .flatten();
            timeout_gui_ok = gui_probe
                .as_ref()
                .is_some_and(|(ok, _, _)| *ok);
                crate::sync_runtime::release_sync_test_hold();
            timeout_settled = wait_for(&weak, cx, |s, _, _| {
                let resources = s.sync.resources();
                (resources.active == 0 && resources.queued == 0).then_some(())
            })
            .await
            .is_some();
            delayed_discarded = weak
                .update_in(cx, |s, _, _| {
                    s.sync
                        .root(root_id)
                        .is_some_and(|entry| matches!(entry.status, SyncRootStatus::Invalid(_)))
                        && s.sync
                            .document_location(&timeout_doc)
                            .is_some_and(|location| location.unavailable)
                })
                .unwrap_or(false);
            // Restore the root through the explicit recheck path.
            let _ = weak.update_in(cx, |s, w, cx| {
                s.sync.invalidate(root_id);
                s.schedule_sync_check(root_id, w, cx);
            });
            let _ = wait_for(&weak, cx, |s, _, _| {
                s.sync
                    .root(root_id)
                    .filter(|entry| entry.status.is_valid())
                    .map(|_| ())
            })
            .await;
            let _ = weak.update_in(cx, |s, w, cx| s.ensure_active_sync_document(w, cx));
        }

        // A document outside every sync root must have no sync state, and the
        // real sync_status path (not root_containing) is used.
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(outside.clone(), None, None, w, cx);
        });
        let outside_open = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(outside.as_path())).then_some(())
        })
        .await
        .is_some();
        let _ = weak.update_in(cx, |s, w, cx| s.ensure_active_sync_document(w, cx));
        let outside_located = wait_for(&weak, cx, |s, _, _| {
            s.sync.document_location(&outside).map(|_| ())
        })
        .await
        .is_some();
        let outside_settled = wait_for(&weak, cx, |s, _, cx| {
            let label = sync_label(s, cx);
            label.is_empty().then_some(())
        })
        .await
        .is_some();
        let outside_label = weak
            .update_in(cx, |s, _, cx| sync_label(s, cx))
            .unwrap_or_default();
        let outside_probe = weak
            .update_in(cx, |s, _, cx| {
                let view = s.editor.read(cx).view;
                let path = s.editor.read(cx).app.file_info(view).ok().and_then(|i| i.path);
                Some((
                    path.clone(),
                    path.as_deref().and_then(|p| s.sync.document_location(p)).map(|l| (l.root_id, l.unavailable)),
                    s.sync.document_pending(&outside),
                    s.sync.root_generation(),
                    s.sync.enabled_count(),
                    s.sync.invalid_count(),
                ))
            })
            .ok()
            .flatten();
        let outside_ok = outside_open && outside_located && outside_settled && outside_label.is_empty();

        // Conflict scan with no candidate but a reached scan limit must not
        // claim "no candidates".
        let partial_doc = sync_root.join("partial.txt");
        let _ = std::fs::write(&partial_doc, "partial\r\n");
        for index in 0..300 {
            let _ = std::fs::write(
                sync_root.join(format!("partial (conflicted copy {index}).txt")),
                "candidate\r\n",
            );
        }
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(partial_doc.clone(), None, None, w, cx);
        });
        let _ = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(partial_doc.as_path())).then_some(())
        })
        .await;
        let _ = weak.update_in(cx, |s, w, cx| s.ensure_active_sync_document(w, cx));
        let _ = wait_for(&weak, cx, |s, _, _| {
            s.sync
                .document_location(&partial_doc)
                .filter(|location| location.root_id.is_some() && !location.unavailable)
                .map(|_| ())
        })
        .await;
        let _ = wait_for(&weak, cx, |s, _, _| {
            let resources = s.sync.resources();
            (resources.active == 0 && resources.queued == 0).then_some(())
        })
        .await;
        let _ = weak.update_in(cx, |s, w, cx| s.check_conflict_candidates(w, cx));
        let partial_ok = wait_for(&weak, cx, |s, _, _| {
            let truncated = s.sync.conflict_hint_truncated(&partial_doc);
            let notice = s.notice.as_ref().map(ToString::to_string).unwrap_or_default();
            (truncated
                && (notice.contains("探索上限") || notice.contains("部分結果")))
            .then_some(())
        })
        .await
        .is_some();
        let partial_probe = weak
            .update_in(cx, |s, _, _| {
                Some((
                    s.sync.conflict_hint(&partial_doc).map(|hint| hint.len()),
                    s.sync.conflict_hint_truncated(&partial_doc),
                    s.sync.conflict_hint_keys(),
                    s.notice.as_ref().map(ToString::to_string),
                    s.sync.resources(),
                ))
            })
            .ok()
            .flatten();
        let none_doc = sync_root.join("nopart.txt");
        let _ = std::fs::write(&none_doc, "none\r\n");
        for index in 0..300 {
            let _ = std::fs::write(sync_root.join(format!("zzz-{index}.txt")), "x\r\n");
        }
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(none_doc.clone(), None, None, w, cx);
        });
        let _ = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(none_doc.as_path())).then_some(())
        })
        .await;
        let _ = weak.update_in(cx, |s, w, cx| s.ensure_active_sync_document(w, cx));
        let _ = wait_for(&weak, cx, |s, _, _| {
            s.sync
                .document_location(&none_doc)
                .filter(|location| location.root_id.is_some() && !location.unavailable)
                .map(|_| ())
        })
        .await;
        let _ = wait_for(&weak, cx, |s, _, _| {
            let resources = s.sync.resources();
            (resources.active == 0 && resources.queued == 0).then_some(())
        })
        .await;
        let _ = weak.update_in(cx, |s, w, cx| s.check_conflict_candidates(w, cx));
        let none_truncated_ok = wait_for(&weak, cx, |s, _, _| {
            let hint = s.sync.conflict_hint(&none_doc);
            let truncated = s.sync.conflict_hint_truncated(&none_doc);
            let notice = s.notice.as_ref().map(ToString::to_string).unwrap_or_default();
            (hint.is_some_and(|paths| paths.is_empty())
                && truncated
                && (notice.contains("未確定") || notice.contains("探索上限")))
            .then_some(())
        })
        .await
        .is_some();

        // Save uncertainty on a document that is really inside the sync root.
        let before_doc = sync_root.join("synced-before.txt");
        let _ = std::fs::write(&before_doc, "before-old\r\n");
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(before_doc.clone(), None, None, w, cx);
        });
        let before_open = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(before_doc.as_path())).then_some(())
        })
        .await
        .is_some();
        let _ = weak.update_in(cx, |s, w, cx| s.ensure_active_sync_document(w, cx));
        let _ = wait_for(&weak, cx, |s, _, _| {
            s.sync
                .document_location(&before_doc)
                .filter(|location| location.root_id.is_some())
                .map(|_| ())
        })
        .await;
        set_save_test_failpoint(SaveTestFailpoint::BeforeWrite, true);
        let _ = weak.update_in(cx, |s, w, cx| {
            s.editor.update(cx, |ed, cx| {
                let view = ed.view;
                let _ = ed.app.dispatch(
                    view,
                    crate::CommandId::SetSelection,
                    crate::CommandArgs::Selections(vec![momiji_core::Selection::caret(
                        BytePos(0),
                    )]),
                );
                ed.replace_text_in_range(None, "before-new", w, cx);
            });
            s.save_active(false, w, cx);
        });
        for _ in 0..100 {
            if save_test_entered() > 0 {
                break;
            }
            cx.background_executor()
                .timer(Duration::from_millis(10))
                .await;
        }
        let before_entered = save_test_entered() > 0;
        let _ = weak.update_in(cx, |s, w, cx| {
            s.editor.update(cx, |ed, cx| {
                let view = ed.view;
                let _ = ed.app.dispatch(
                    view,
                    crate::CommandId::SetSelection,
                    crate::CommandArgs::Selections(vec![momiji_core::Selection::caret(
                        BytePos(0),
                    )]),
                );
                ed.replace_text_in_range(None, "++", w, cx);
            });
        });
        let before_during = weak
            .update_in(cx, |s, _, cx| {
                let view = s.editor.read(cx).view;
                let state = s.editor.read(cx).app.view_state(view).ok()?;
                let text = s
                    .editor
                    .read(cx)
                    .app
                    .snapshot(view)
                    .ok()
                    .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())?;
                Some((text, state.undo_depth, state.redo_depth, state.dirty))
            })
            .unwrap_or(None);
        let before_label = weak
            .update_in(cx, |s, _, cx| sync_label(s, cx))
            .unwrap_or_default();
        let before_disk = std::fs::read(&before_doc).ok() == Some(b"before-old\r\n".to_vec());
        let before_executions = save_test_executions();
        let undo_ok = weak
            .update_in(cx, |s, _, cx| {
                let view = s.editor.read(cx).view;
                s.editor.update(cx, |ed, _| {
                    let _ = ed.app.dispatch(view, crate::CommandId::Undo, crate::CommandArgs::None);
                });
                let state = s.editor.read(cx).app.view_state(view).ok()?;
                let text = s
                    .editor
                    .read(cx)
                    .app
                    .snapshot(view)
                    .ok()?
                    .text(BytePos(0)..BytePos(4))
                    .ok()?;
                Some(state.redo_depth > 0 && text == "befo")
            })
            .ok()
            .flatten()
            .unwrap_or(false);
        let redo_ok = weak
            .update_in(cx, |s, _, cx| {
                let view = s.editor.read(cx).view;
                s.editor.update(cx, |ed, _| {
                    let _ = ed.app.dispatch(view, crate::CommandId::Redo, crate::CommandArgs::None);
                });
                let text = s
                    .editor
                    .read(cx)
                    .app
                    .snapshot(view)
                    .ok()?
                    .text(BytePos(0)..BytePos(24))
                    .ok()?;
                Some(text == "++before-newbefore-old\r\n")
            })
            .ok()
            .flatten()
            .unwrap_or(false);
        release_save_test_hold();
        let before_uncertain = wait_for(&weak, cx, |s, _, cx| {
            let view = s.editor.read(cx).view;
            s.editor
                .read(cx)
                .app
                .view_state(view)
                .ok()
                .filter(|state| matches!(state.save, crate::SaveStatus::Uncertain) && state.dirty)
                .map(|_| ())
        })
        .await
        .is_some();
        cx.background_executor()
            .timer(Duration::from_millis(350))
            .await;
        let before_no_retry = save_test_executions() == before_executions;
        let before_recovery_info = weak
            .update_in(cx, |s, _, _| {
                let store = s.phase7.recovery.as_ref()?;
                let candidates = store.scan_recovery_candidates().ok()?;
                Some(candidates.iter().any(|candidate| {
                    candidate.meta.as_ref().is_some_and(|meta| {
                        meta.source_path.as_deref() == Some(before_doc.as_path())
                            && matches!(meta.stage, momiji_storage::RecoveryStage::PendingCommit)
                    }) && candidate
                        .recovered_content
                        .as_deref()
                        .is_some_and(|bytes| bytes.starts_with(b"before-new"))
                }))
            })
            .ok()
            .flatten()
            .unwrap_or(false);
        let before_label_uncertain = weak
            .update_in(cx, |s, _, cx| sync_label(s, cx))
            .unwrap_or_default()
            .contains("保存結果不確定");
        clear_save_test_failpoint();
        let _ = weak.update_in(cx, |s, w, cx| s.save_active(false, w, cx));
        let before_recovered = wait_for(&weak, cx, |s, _, cx| {
            let view = s.editor.read(cx).view;
            s.editor
                .read(cx)
                .app
                .view_state(view)
                .ok()
                .filter(|state| !state.dirty)
                .map(|_| ())
        })
        .await
        .is_some();
        let before_disk_new = std::fs::read(&before_doc).ok()
            == Some(b"++before-newbefore-old\r\n".to_vec());
        let before_label_recovered = weak
            .update_in(cx, |s, _, cx| sync_label(s, cx))
            .unwrap_or_default()
            .contains("ローカル保存済み");
        let before_ok = before_open
            && before_entered
            && before_during
                .as_ref()
                .is_some_and(|(text, undo, _, dirty)| {
                    text.starts_with("++before-new") && *undo > 0 && *dirty
                })
            && undo_ok
            && redo_ok
            && before_disk
            && before_executions == 1
            && before_uncertain
            && before_no_retry
            && before_recovery_info
            && before_label_uncertain
            && before_recovered
            && before_disk_new
            && before_label_recovered;

        // AfterWrite uncertainty: bytes may already be on disk. No success,
        // no automatic retry, and no automatic overwrite on reopen.
        let after_doc = sync_root.join("synced-after.txt");
        let _ = std::fs::write(&after_doc, "after-old\r\n");
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(after_doc.clone(), None, None, w, cx);
        });
        let after_open = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(after_doc.as_path())).then_some(())
        })
        .await
        .is_some();
        let _ = weak.update_in(cx, |s, w, cx| s.ensure_active_sync_document(w, cx));
        let _ = wait_for(&weak, cx, |s, _, _| {
            s.sync
                .document_location(&after_doc)
                .filter(|location| location.root_id.is_some())
                .map(|_| ())
        })
        .await;
        set_save_test_failpoint(SaveTestFailpoint::AfterWrite, true);
        let _ = weak.update_in(cx, |s, w, cx| {
            s.editor.update(cx, |ed, cx| {
                let view = ed.view;
                let _ = ed.app.dispatch(
                    view,
                    crate::CommandId::SetSelection,
                    crate::CommandArgs::Selections(vec![momiji_core::Selection::caret(
                        BytePos(0),
                    )]),
                );
                ed.replace_text_in_range(None, "after-new", w, cx);
            });
            s.save_active(false, w, cx);
        });
        for _ in 0..100 {
            if save_test_entered() > 0 {
                break;
            }
            cx.background_executor()
                .timer(Duration::from_millis(10))
                .await;
        }
        let after_entered = save_test_entered() > 0;
        release_save_test_hold();
        let after_uncertain = wait_for(&weak, cx, |s, _, cx| {
            let view = s.editor.read(cx).view;
            s.editor
                .read(cx)
                .app
                .view_state(view)
                .ok()
                .filter(|state| matches!(state.save, crate::SaveStatus::Uncertain) && state.dirty)
                .map(|_| ())
        })
        .await
        .is_some();
        let after_disk = std::fs::read(&after_doc).ok()
            == Some(b"after-newafter-old\r\n".to_vec());
        let after_memory_before = weak
            .update_in(cx, |s, _, cx| {
                let view = s.editor.read(cx).view;
                s.editor
                    .read(cx)
                    .app
                    .snapshot(view)
                    .ok()
                    .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())
            })
            .unwrap_or(None);
        let _ = weak.update_in(cx, |s, w, cx| {
            s.editor.update(cx, |ed, cx| {
                let view = ed.view;
                let _ = ed.app.dispatch(
                    view,
                    crate::CommandId::SetSelection,
                    crate::CommandArgs::Selections(vec![momiji_core::Selection::caret(
                        BytePos(0),
                    )]),
                );
                ed.replace_text_in_range(None, "++", w, cx);
            });
        });
        let after_memory = weak
            .update_in(cx, |s, _, cx| {
                let view = s.editor.read(cx).view;
                s.editor
                    .read(cx)
                    .app
                    .snapshot(view)
                    .ok()
                    .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())
            })
            .unwrap_or(None);
        let after_executions = save_test_executions();
        let after_label = weak
            .update_in(cx, |s, _, cx| sync_label(s, cx))
            .unwrap_or_default();
        cx.background_executor()
            .timer(Duration::from_millis(400))
            .await;
        let after_still = weak
            .update_in(cx, |s, _, cx| {
                let view = s.editor.read(cx).view;
                let state = s.editor.read(cx).app.view_state(view).ok()?;
                let label = sync_label(s, cx);
                Some(matches!(state.save, crate::SaveStatus::Uncertain)
                    && state.dirty
                    && label.contains("保存結果不確定"))
            })
            .ok()
            .flatten()
            .unwrap_or(false);
        let after_no_retry = save_test_executions() == after_executions;
        clear_save_test_failpoint();
        // An explicit save must not silently overwrite the after-write disk
        // content while the app still has the old baseline.
        let _ = weak.update_in(cx, |s, w, cx| s.save_active(false, w, cx));
        cx.background_executor()
            .timer(Duration::from_millis(800))
            .await;
        let after_explicit_safe = weak
            .update_in(cx, |s, _, cx| {
                let view = s.editor.read(cx).view;
                let state = s.editor.read(cx).app.view_state(view).ok()?;
                let disk = std::fs::read(&after_doc).ok()?;
                Some(
                    !matches!(state.save, crate::SaveStatus::Saved)
                        && state.dirty
                        && disk.starts_with(b"after-new"),
                )
            })
            .ok()
            .flatten()
            .unwrap_or(false);
        // Explicitly discard the dirty uncertain buffer and reload the
        // verified disk content. This is an explicit reconfirmation, not an
        // automatic overwrite.
        let reopened_ok = weak
            .update_in(cx, |s, _, cx| {
                let view = s.editor.read(cx).view;
                let (doc_id, revision) = {
                    let app = &s.editor.read(cx).app;
                    let entry = app.view(view).ok()?;
                    let snapshot = app.snapshot(view).ok()?;
                    (entry.document, snapshot.revision())
                };
                let opened = crate::OpenDocument::load(&after_doc, None).ok()?;
                s.editor
                    .update(cx, |ed, _| {
                        ed.app
                            .discard_and_reload_opened(view, doc_id, revision, opened)
                    })
                    .ok()?;
                Some(())
            })
            .ok()
            .flatten()
            .is_some();
        let reloaded_text = weak
            .update_in(cx, |s, _, cx| {
                let view = s.editor.read(cx).view;
                s.editor
                    .read(cx)
                    .app
                    .snapshot(view)
                    .ok()
                    .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())
            })
            .unwrap_or(None);
        let reloaded_clean = wait_for(&weak, cx, |s, _, cx| {
            let view = s.editor.read(cx).view;
            s.editor
                .read(cx)
                .app
                .view_state(view)
                .ok()
                .filter(|state| !state.dirty)
                .map(|_| ())
        })
        .await
        .is_some();
        let reopened_ok = reopened_ok
            && reloaded_clean
            && reloaded_text.as_deref() == Some("after-newafter-old\r\n")
            && after_memory.as_deref() == Some("++after-newafter-old\r\n")
            && after_memory_before.as_deref() == Some("after-newafter-old\r\n")
            && before_label != after_label;
        let after_ok = after_open
            && after_entered
            && after_uncertain
            && after_disk
            && after_executions == 1
            && after_label.contains("保存結果不確定")
            && after_still
            && after_no_retry
            && after_explicit_safe
            && reopened_ok;

        // Cleanup.
        let _ = weak.update_in(cx, |s, w, cx| {
            let mut attempts = 0;
            while s.tabs.len() > 1 && attempts < 12 {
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
        let cleanup_ok = wait_for(&weak, cx, |s, _, _| {
            let resources = s.sync.resources();
            (resources.active == 0
                && resources.queued == 0
                && s.sync.roots().is_empty()
                && resources.reserved_bytes == s.sync.base_bytes())
                .then_some(())
        })
        .await
        .is_some();

        let report = format!(
            "P8_2_R2_TIMEOUT_ROOT_STATUS={}\n\
             P8_2_R2_TIMEOUT_DOCUMENT_STATUS={}\n\
             P8_2_R2_TIMEOUT_GUI_STATUS={}\n\
             P8_2_R2_DELAYED_DISCARD_STATUS={}\n\
             P8_2_R2_TIMEOUT_SETTLE_STATUS={}\n\
             P8_2_R2_SYNCED_BEFORE_STATUS={}\n\
             P8_2_R2_SYNCED_BEFORE_UNCERTAIN_STATUS={}\n\
             P8_2_R2_SYNCED_AFTER_STATUS={}\n\
             P8_2_R2_SYNCED_AFTER_UNCERTAIN_STATUS={}\n\
             P8_2_R2_SYNCED_SAVE_COUNT_STATUS={}\n\
             P8_2_R2_SYNCED_RECOVERY_STATUS={}\n\
             P8_2_R2_OUTSIDE_DOCUMENT_STATUS={}\n\
             P8_2_R2_CONFLICT_PARTIAL_STATUS={}\n\
             P8_2_R2_CONFLICT_NONE_TRUNCATED_STATUS={}\n\
             P8_2_R2_CLEANUP_STATUS={}\n\
             timeout_root={timeout_root_ok} timeout_doc={timeout_doc_ok} timeout_gui={timeout_gui_ok} delayed={delayed_discarded} settled={timeout_settled}\n\
             before={before_ok} before_uncertain={before_uncertain} before_count_ok={before_no_retry} before_recovery={before_recovery_info}\n\
             after={after_ok} after_uncertain={after_uncertain} after_count_ok={after_no_retry} reopened={reopened_ok}\n\
             outside={outside_ok} partial={partial_ok} none_truncated={none_truncated_ok} after_explicit_safe={after_explicit_safe}\n\
             timeout_gui_probe={gui_probe:?} outside_label={outside_label:?} outside_probe={outside_probe:?} before_label={before_label:?} after_label={after_label:?} partial_probe={partial_probe:?}\n\
             final_resources={:?}\n",
            status(synced_before_ok && timeout_root_ok),
            status(synced_before_ok && timeout_doc_ok),
            status(timeout_gui_ok),
            status(delayed_discarded),
            status(timeout_settled),
            status(synced_before_ok && before_ok),
            status(before_uncertain),
            status(after_ok),
            status(after_uncertain),
            status(before_no_retry && after_no_retry),
            status(before_recovery_info && before_recovered && reopened_ok),
            status(outside_ok),
            status(partial_ok),
            status(none_truncated_ok),
            status(cleanup_ok),
            weak.update_in(cx, |s, _, _| s.sync.resources())
                .unwrap_or(SyncResourceSnapshot {
                    active: 0,
                    queued: 0,
                    reserved_bytes: 0,
                }),
        );
        let _ = std::fs::write(&state_path, report);
        cx.background_executor()
            .timer(Duration::from_millis(250))
            .await;
        let _ = weak.update_in(cx, |_, _, cx| cx.quit());
        std::process::exit(0);
    })
    .detach();
}
