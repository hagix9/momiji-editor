// SPDX-License-Identifier: Apache-2.0

//! Phase 8-2-R3 acceptance harness: automatic deadline timer, protected-path
//! fail-closed behavior and conflict-scan membership acceptance.

use std::path::PathBuf;
use std::time::Duration;

use gpui::{Context, EntityInputHandler, Window};
use momiji_core::BytePos;

use super::a6_harness::wait_for;
use super::{Shell, sync_protected_paths};
use crate::sync_runtime::{SYNC_TASK_TIMEOUT, SyncResourceSnapshot, SyncRootStatus};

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
        let doc = sync_root.join("synced.txt");
        let _ = std::fs::write(&doc, "synced body\r\n");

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
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(doc.clone(), None, None, w, cx);
        });
        let doc_open = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(doc.as_path())).then_some(())
        })
        .await
        .is_some();
        let _ = weak.update_in(cx, |s, w, cx| s.ensure_active_sync_document(w, cx));
        let doc_ready = wait_for(&weak, cx, |s, _, _| {
            s.sync
                .document_location(&doc)
                .filter(|location| location.root_id.is_some() && !location.unavailable)
                .map(|_| ())
        })
        .await
        .is_some();

        // Automatic production timer: no direct expire_overdue() call and no
        // render request from the test.
        let timeout_doc = sync_root.join("timeout.txt");
        let queued_doc = sync_root.join("timeout-queued.txt");
        let _ = std::fs::write(&timeout_doc, "timeout\r\n");
        let _ = std::fs::write(&queued_doc, "queued\r\n");
        let mut queued_timeout_ok = false;
        let mut auto_timeout_ok = false;
        let mut timeout_gui_ok = false;
        let mut delayed_discarded = false;
        if let (Some(root_id), true, true) = (root_id, doc_open, doc_ready) {
            crate::sync_runtime::set_sync_test_hold(true);
            let _ = weak.update_in(cx, |s, w, cx| s.schedule_sync_check(root_id, w, cx));
            let _ = weak.update_in(cx, |s, w, cx| {
                if let crate::sync_runtime::SubmitOutcome::Started(start) =
                    s.sync.submit_document_check(&timeout_doc)
                {
                    s.spawn_sync_task(start, w, cx);
                }
                assert!(matches!(
                    s.sync.submit_document_check(&queued_doc),
                    crate::sync_runtime::SubmitOutcome::Queued
                ));
            });
            cx.background_executor()
                .timer(SYNC_TASK_TIMEOUT + Duration::from_millis(1300))
                .await;
            auto_timeout_ok = weak
                .update_in(cx, |s, _, cx| {
                    let timed_root = s
                        .sync
                        .root(root_id)
                        .is_some_and(|entry| matches!(entry.status, SyncRootStatus::Invalid(_)));
                    let timed_doc = s
                        .sync
                        .document_location(&timeout_doc)
                        .is_some_and(|location| location.unavailable);
                    timed_root && timed_doc && sync_label(s, cx).contains("ルート利用不能")
                })
                .unwrap_or(false);
            queued_timeout_ok = weak
                .update_in(cx, |s, _, _| {
                    s.sync.resources().queued == 0
                        && s.sync
                            .document_location(&queued_doc)
                            .is_some_and(|location| location.unavailable)
                })
                .unwrap_or(false);
            timeout_gui_ok = weak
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
                        ed.replace_text_in_range(None, "timeout-edit", w, cx);
                        ed.app
                            .snapshot(view)
                            .ok()
                            .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())
                            .is_some_and(|text| text.starts_with("timeout-edit"))
                    })
                })
                .unwrap_or(false);
            crate::sync_runtime::release_sync_test_hold();
            let _ = wait_for(&weak, cx, |s, _, _| {
                let resources = s.sync.resources();
                (resources.active == 0 && resources.queued == 0).then_some(())
            })
            .await;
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
        }

        // Protected-path overflow must fail closed, never drop the last path.
        let original_protected = sync_protected_paths();
        let overflow: Vec<PathBuf> = (0..17)
            .map(|index| PathBuf::from(format!("/tmp/momiji-r3-protected-{index}")))
            .collect();
        let protected_overflow_ok = weak
            .update_in(cx, |s, _, _| {
                !s.sync.set_protected_paths(overflow.clone())
                    && !s.sync.sync_available()
                    && s.sync.protected_error().is_some_and(|error| {
                        matches!(error, crate::sync_runtime::ProtectedPathsError::TooMany)
                    })
            })
            .unwrap_or(false);
        let unavailable_label = weak
            .update_in(cx, |s, _, cx| sync_label(s, cx))
            .unwrap_or_default();
        let protected_overflow_ok = protected_overflow_ok && unavailable_label.contains("利用不可");
        let protected_add_rejected = weak
            .update_in(cx, |s, _, _| {
                matches!(
                    s.sync.submit_document_check(&doc),
                    crate::sync_runtime::SubmitOutcome::Full
                ) && matches!(
                    s.sync.submit_root_registration(
                        &sync_root.join("must-not-add"),
                        None,
                        momiji_storage::sync::SyncService::Other,
                    ),
                    crate::sync_runtime::SubmitOutcome::Full
                ) && matches!(
                    s.sync.submit_conflict_scan(&doc),
                    crate::sync_runtime::SubmitOutcome::Full
                )
            })
            .unwrap_or(false);
        let local_editor_ok = weak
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
                    ed.replace_text_in_range(None, "local-ok", w, cx);
                    ed.app
                        .snapshot(view)
                        .ok()
                        .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())
                        .is_some_and(|text| text.starts_with("local-ok"))
                })
            })
            .unwrap_or(false);
        let protected_restored = weak
            .update_in(cx, |s, _, _| {
                s.sync.set_protected_paths(original_protected.clone()) && s.sync.sync_available()
            })
            .unwrap_or(false);

        // Conflict scan must refuse outside/unverified membership.
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(outside.clone(), None, None, w, cx);
        });
        let _ = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(outside.as_path())).then_some(())
        })
        .await;
        let _ = weak.update_in(cx, |s, w, cx| s.ensure_active_sync_document(w, cx));
        let _ = wait_for(&weak, cx, |s, _, _| {
            s.sync.document_location(&outside).map(|_| ())
        })
        .await;
        let scan_outside_ok = weak
            .update_in(cx, |s, w, cx| {
                s.check_conflict_candidates(w, cx);
                let notice = s
                    .notice
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_default();
                s.sync.conflict_hint(&outside).is_none()
                    && (notice.contains("管理外") || notice.contains("outside"))
            })
            .unwrap_or(false);

        let partial = sync_root.join("partial.txt");
        let _ = std::fs::write(&partial, "partial\r\n");
        for index in 0..300 {
            let _ = std::fs::write(
                sync_root.join(format!("partial (conflicted copy {index}).txt")),
                "candidate\r\n",
            );
        }
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(partial.clone(), None, None, w, cx);
        });
        let _ = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(partial.as_path())).then_some(())
        })
        .await;
        let _ = weak.update_in(cx, |s, w, cx| s.ensure_active_sync_document(w, cx));
        let _ = wait_for(&weak, cx, |s, _, _| {
            s.sync
                .document_location(&partial)
                .filter(|location| location.root_id.is_some())
                .map(|_| ())
        })
        .await;
        let scan_unverified_ok = if let Some(root_id) = root_id {
            weak.update_in(cx, |s, w, cx| {
                s.sync.invalidate(root_id);
                s.check_conflict_candidates(w, cx);
                let notice = s
                    .notice
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_default();
                let pending = s.sync.document_pending(&partial);
                notice.contains("確認") && pending
            })
            .unwrap_or(false)
        } else {
            false
        };
        let _ = weak.update_in(cx, |s, w, cx| s.ensure_active_sync_document(w, cx));
        let _ = wait_for(&weak, cx, |s, _, _| {
            s.sync
                .document_location(&partial)
                .filter(|location| location.root_id.is_some())
                .map(|_| ())
        })
        .await;
        let scan_after_recheck_ok = weak
            .update_in(cx, |s, w, cx| {
                s.check_conflict_candidates(w, cx);
                true
            })
            .unwrap_or(false)
            && wait_for(&weak, cx, |s, _, _| {
                s.sync.conflict_hint_truncated(&partial).then_some(())
            })
            .await
            .is_some();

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
            "P8_2_R3_AUTO_TIMEOUT_STATUS={}\n\
             P8_2_R3_TIMEOUT_GUI_STATUS={}\n\
             P8_2_R3_DELAYED_DISCARD_STATUS={}\n\
             P8_2_R3_QUEUED_TIMEOUT_STATUS={}\n\
             P8_2_R3_PROTECTED_OVERFLOW_STATUS={}\n\
             P8_2_R3_PROTECTED_ADD_REJECT_STATUS={}\n\
             P8_2_R3_PROTECTED_LOCAL_EDITOR_STATUS={}\n\
             P8_2_R3_PROTECTED_RESTORE_STATUS={}\n\
             P8_2_R3_SCAN_OUTSIDE_STATUS={}\n\
             P8_2_R3_SCAN_UNVERIFIED_STATUS={}\n\
             P8_2_R3_SCAN_AFTER_RECHECK_STATUS={}\n\
             P8_2_R3_CLEANUP_STATUS={}\n\
             peak_reserved={}\n\
             final_resources={:?}\n",
            status(auto_timeout_ok),
            status(timeout_gui_ok),
            status(delayed_discarded),
            status(queued_timeout_ok),
            status(protected_overflow_ok),
            status(protected_add_rejected),
            status(local_editor_ok),
            status(protected_restored),
            status(scan_outside_ok),
            status(scan_unverified_ok),
            status(scan_after_recheck_ok),
            status(cleanup_ok),
            weak.update_in(cx, |s, _, _| s.sync.peak_reserved())
                .unwrap_or(0),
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
