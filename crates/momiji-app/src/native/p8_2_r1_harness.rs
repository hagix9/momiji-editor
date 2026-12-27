// SPDX-License-Identifier: Apache-2.0

//! Phase 8-2-R1 acceptance harness: common bounded execution, real save
//! uncertainty injection and cancellation/stale-result behavior.

use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui::{Context, EntityInputHandler, Window};
use momiji_core::BytePos;
use momiji_storage::sync::{MAX_SYNC_ROOTS, SyncDirIdentity, ValidatedSyncRoot};

use super::Shell;
use super::a6_harness::wait_for;
use crate::storage::{
    SaveTestFailpoint, clear_save_test_failpoint, release_save_test_hold, save_test_entered,
    set_save_test_failpoint,
};
use crate::sync_runtime::{SubmitOutcome, SyncResourceSnapshot, SyncRuntime};

fn status(yes: bool) -> &'static str {
    if yes { "PASS" } else { "FAIL" }
}

fn write_report(path: &Path, report: &str) {
    let _ = std::fs::write(path, report);
}

fn sync_label(shell: &Shell, cx: &mut Context<Shell>) -> String {
    shell
        .sync_status(cx)
        .map(|(label, _)| label.to_string())
        .unwrap_or_default()
}

fn active_path(shell: &Shell, cx: &mut Context<Shell>) -> Option<PathBuf> {
    let editor = shell.editor.read(cx);
    editor
        .app
        .file_info(editor.view)
        .ok()
        .and_then(|info| info.path)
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
        let doc = sync_root.join("held.txt");
        let outside = root.join("outside.txt");
        let _ = std::fs::create_dir_all(&sync_root);
        let _ = std::fs::write(&doc, "開始\r\n二行目\r\n");
        let _ = std::fs::write(&outside, "同期外\r\n");

        // Establish one real sync root and document membership before holding
        // background work.
        let _ = weak.update_in(cx, |s, w, cx| {
            s.add_sync_root_path(sync_root.clone(), w, cx);
        });
        let root_ready = wait_for(&weak, cx, |s, _, _| {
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
        let doc_ready = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(doc.as_path())).then_some(())
        })
        .await
        .is_some();
        let _ = weak.update_in(cx, |s, w, cx| s.ensure_active_sync_document(w, cx));
        let location_ready = wait_for(&weak, cx, |s, _, _| {
            s.sync.document_location(&doc).map(|_| ())
        })
        .await
        .is_some();

        let root_id = root_ready;
        let mut mixed_ok = false;
        let mut full_rejected = false;
        let mut gui_ok = false;
        let mut cancel_ok = false;
        let mut cleanup_ok = false;
        if let (Some(root_id), true, true) = (root_id, doc_ready, location_ready) {
            crate::sync_runtime::set_sync_test_hold(true);
            // Two active tasks of different kinds.
            let _ = weak.update_in(cx, |s, w, cx| s.schedule_sync_check(root_id, w, cx));
            let _ = weak.update_in(cx, |s, w, cx| s.check_conflict_candidates(w, cx));

            // Queue a third kind (document path) through the same manager.
            let queued_doc = weak
                .update_in(cx, |s, w, cx| {
                    match s.sync.submit_document_check(&doc) {
                        SubmitOutcome::Started(start) => {
                            s.spawn_sync_task(start, w, cx);
                            true
                        }
                        SubmitOutcome::Queued => true,
                        SubmitOutcome::Full => false,
                    }
                })
                .unwrap_or(false);

            // Four queued registration requests; the next one must be refused.
            let roots: Vec<PathBuf> = (1..=5)
                .map(|index| root.join(format!("sync-root-{index}")))
                .collect();
            for path in &roots[..4] {
                let _ = std::fs::create_dir_all(path);
                let _ = weak.update_in(cx, |s, w, cx| s.add_sync_root_path(path.clone(), w, cx));
            }
            let _ = std::fs::create_dir_all(&roots[4]);
            let _ = weak.update_in(cx, |s, w, cx| s.add_sync_root_path(roots[4].clone(), w, cx));
            let notice = weak
                .update_in(cx, |s, _, _| s.notice.as_ref().map(ToString::to_string))
                .unwrap_or_default();
            let resources =
                weak.update_in(cx, |s, _, _| s.sync.resources())
                    .unwrap_or(SyncResourceSnapshot {
                        active: 0,
                        queued: 0,
                        reserved_bytes: 0,
                    });
            mixed_ok = queued_doc
                && resources.active == 2
                && resources.queued == 4
                && resources.reserved_bytes <= crate::sync_runtime::SYNC_MAX_MANAGEMENT_BYTES;
            full_rejected = notice
                .as_deref()
                .is_some_and(|notice| notice.contains("上限") || notice.contains("limit"));

            // The GUI remains usable while sync tasks are held.
            gui_ok = weak
                .update_in(cx, |s, w, cx| {
                    let view = s.editor.read(cx).view;
                    let edit_ok = s.editor.update(cx, |ed, cx| {
                        let _ = ed.app.dispatch(
                            view,
                            crate::CommandId::SetSelection,
                            crate::CommandArgs::Selections(vec![momiji_core::Selection::caret(
                                BytePos(0),
                            )]),
                        );
                        ed.replace_and_mark_text_in_range(None, "にほんご", Some(0..5), w, cx);
                        if !ed
                            .app
                            .ime_state(view)
                            .is_ok_and(|state| state.marked.is_some())
                        {
                            return false;
                        }
                        ed.replace_text_in_range(None, "日本語", w, cx);
                        ed.app
                            .snapshot(view)
                            .ok()
                            .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())
                            .is_some_and(|text| text.starts_with("日本語開始"))
                    });
                    s.add_document("R1 別タブ".into(), "別タブ\r\n", w, cx);
                    s.activate_tab(0, w, cx);
                    let tab_ok = s.tabs.len() >= 2;
                    // Opening a document outside the sync root must still work
                    // while sync I/O is blocked.
                    s.open_path_in_new_tab(outside.clone(), None, None, w, cx);
                    edit_ok && tab_ok
                })
                .unwrap_or(false);
            let outside_opened = wait_for(&weak, cx, |s, _, cx| {
                (active_path(s, cx).as_deref() == Some(outside.as_path())).then_some(())
            })
            .await
            .is_some();
            gui_ok = gui_ok && outside_opened;
            let _ = weak.update_in(cx, |s, w, cx| s.activate_tab(0, w, cx));

            // Logical cancellation while real tasks are still blocked. Active
            // slots must remain; queued requests are discarded.
            let _ = weak.update_in(cx, |s, _, _| s.sync.cancel_all());
            let after_cancel =
                weak.update_in(cx, |s, _, _| s.sync.resources())
                    .unwrap_or(SyncResourceSnapshot {
                        active: 0,
                        queued: 0,
                        reserved_bytes: 0,
                    });
            cancel_ok = after_cancel.active == 2 && after_cancel.queued == 0;
            crate::sync_runtime::release_sync_test_hold();
            cleanup_ok = wait_for(&weak, cx, |s, _, _| {
                let resources = s.sync.resources();
                (resources.active == 0 && resources.queued == 0 && s.sync.roots().len() == 1)
                    .then_some(())
            })
            .await
            .is_some();
        }

        // Concurrent parent/child registration: one must win, never both.
        let parent = root.join("parallel-parent");
        let child = parent.join("parallel-child");
        let _ = std::fs::create_dir_all(&child);
        let _ = weak.update_in(cx, |s, w, cx| s.add_sync_root_path(parent.clone(), w, cx));
        let _ = weak.update_in(cx, |s, w, cx| s.add_sync_root_path(child.clone(), w, cx));
        let parallel = wait_for(&weak, cx, |s, _, _| {
            let count = s
                .sync
                .roots()
                .iter()
                .filter(|entry| entry.root.path == parent || entry.root.path == child)
                .count();
            (count == 1).then_some(count)
        })
        .await;
        let both_added = weak
            .update_in(cx, |s, _, _| {
                let parent_added = s.sync.roots().iter().any(|entry| entry.root.path == parent);
                let child_added = s.sync.roots().iter().any(|entry| entry.root.path == child);
                parent_added && child_added
            })
            .unwrap_or(true);
        let parallel_ok = parallel == Some(1) && !both_added;
        let _ = weak.update_in(cx, |s, _, cx| {
            let ids: Vec<u64> = s
                .sync
                .roots()
                .iter()
                .filter(|entry| entry.root.path == parent || entry.root.path == child)
                .map(|entry| entry.id)
                .collect();
            for id in ids {
                s.remove_sync_root(id, cx);
            }
        });

        // Budget boundary: 8 roots maximum, long names/hints rejected before
        // storage, and a hard 16 MiB ceiling.
        let budget_ok = {
            let mut runtime = SyncRuntime::default();
            let _ = runtime.set_protected_paths(Vec::new());
            for index in 0..MAX_SYNC_ROOTS {
                let _root = runtime
                    .add_validated(
                        ValidatedSyncRoot {
                            path: PathBuf::from(format!("/tmp/r1-budget-{index}")),
                            canonical: PathBuf::from(format!("/tmp/r1-budget-{index}")),
                            identity: SyncDirIdentity {
                                device: 1,
                                inode: index as u64 + 1,
                            },
                        },
                        &format!("root-{index}"),
                        momiji_storage::sync::SyncService::Other,
                    )
                    .unwrap();
            }
            let ninth = runtime.add_validated(
                ValidatedSyncRoot {
                    path: PathBuf::from("/tmp/r1-budget-9"),
                    canonical: PathBuf::from("/tmp/r1-budget-9"),
                    identity: SyncDirIdentity {
                        device: 1,
                        inode: 99,
                    },
                },
                "root-9",
                momiji_storage::sync::SyncService::Other,
            );
            let long_name = runtime.set_display_name(
                1,
                &"a".repeat(crate::sync_runtime::SYNC_MAX_DISPLAY_NAME_BYTES + 1),
            );
            let hints: Vec<PathBuf> = (0..=momiji_storage::sync::MAX_CONFLICT_CANDIDATES)
                .map(|index| PathBuf::from(format!("/tmp/r1-hint-{index}")))
                .collect();
            let hint_ok =
                runtime.set_conflict_hints(PathBuf::from("/tmp/r1-budget-0/a.txt"), hints, true);
            ninth.is_none()
                && !long_name
                && !hint_ok
                && runtime.resources().reserved_bytes
                    <= crate::sync_runtime::SYNC_MAX_MANAGEMENT_BYTES
        };

        // Real save path uncertainty: hold before write, edit while saving,
        // release, verify no false success and no automatic overwrite.
        let save_doc = root.join("save-uncertain.txt");
        let _ = std::fs::write(&save_doc, "旧内容\r\n");
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(save_doc.clone(), None, None, w, cx);
        });
        let save_ready = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(save_doc.as_path())).then_some(())
        })
        .await
        .is_some();
        set_save_test_failpoint(SaveTestFailpoint::BeforeWrite, true);
        let _ = weak.update_in(cx, |s, w, cx| {
            s.editor.update(cx, |ed, cx| {
                let view = ed.view;
                let _ = ed.app.dispatch(
                    view,
                    crate::CommandId::SetSelection,
                    crate::CommandArgs::Selections(vec![momiji_core::Selection::caret(BytePos(0))]),
                );
                ed.replace_text_in_range(None, "保存する", w, cx);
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
        let entered = save_test_entered() > 0;
        let _ = weak.update_in(cx, |s, w, cx| {
            s.editor.update(cx, |ed, cx| {
                let view = ed.view;
                let _ = ed.app.dispatch(
                    view,
                    crate::CommandId::SetSelection,
                    crate::CommandArgs::Selections(vec![momiji_core::Selection::caret(BytePos(0))]),
                );
                ed.replace_text_in_range(None, "追加", w, cx);
            });
        });
        let during = weak
            .update_in(cx, |s, _, cx| {
                let view = s.editor.read(cx).view;
                let text = s
                    .editor
                    .read(cx)
                    .app
                    .snapshot(view)
                    .ok()
                    .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())?;
                let state = s.editor.read(cx).app.view_state(view).ok()?;
                Some((text, state.revision, state.dirty))
            })
            .unwrap_or(None);
        release_save_test_hold();
        let uncertain = wait_for(&weak, cx, |s, _, cx| {
            let view = s.editor.read(cx).view;
            s.editor
                .read(cx)
                .app
                .view_state(view)
                .ok()
                .filter(|state| matches!(state.save, crate::SaveStatus::Uncertain))
                .map(|_| ())
        })
        .await
        .is_some();
        let after = weak
            .update_in(cx, |s, _, cx| {
                let view = s.editor.read(cx).view;
                let text = s
                    .editor
                    .read(cx)
                    .app
                    .snapshot(view)
                    .ok()
                    .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())?;
                let state = s.editor.read(cx).app.view_state(view).ok()?;
                Some((text, state.revision, state.dirty))
            })
            .unwrap_or(None);
        let disk_old = std::fs::read(&save_doc).ok() == Some("旧内容\r\n".as_bytes().to_vec());
        clear_save_test_failpoint();
        let during_ok = during.is_some();
        let after_ok = after
            .as_ref()
            .is_some_and(|(text, _, dirty)| text.starts_with("追加保存する") && *dirty);
        let save_uncertain_ok =
            save_ready && entered && uncertain && during_ok && after_ok && disk_old;
        let save_detail = format!(
            "ready={save_ready} entered={entered} uncertain={uncertain} during={during_ok} after={after_ok} disk_old={disk_old}"
        );
        // Explicit user save after clearing the failpoint is allowed and
        // completes normally; no automatic retry is performed by the app.
        let _ = weak.update_in(cx, |s, w, cx| s.save_active(false, w, cx));
        let recovered = wait_for(&weak, cx, |s, _, cx| {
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
        let disk_new = std::fs::read(&save_doc)
            .ok()
            .is_some_and(|bytes| bytes.starts_with("追加保存する".as_bytes()));
        let save_uncertain_ok = save_uncertain_ok && recovered && disk_new;
        let save_detail = format!("{save_detail} recovered={recovered} disk_new={disk_new}");

        // After-write uncertainty: the new bytes may already be on disk. The
        // app must not claim success, must keep the dirty state, and must not
        // retry automatically.
        let save_after = root.join("save-after.txt");
        let _ = std::fs::write(&save_after, "old-after\r\n");
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(save_after.clone(), None, None, w, cx);
        });
        let after_ready = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(save_after.as_path())).then_some(())
        })
        .await
        .is_some();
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
                ed.replace_text_in_range(None, "after-save", w, cx);
            });
            s.save_active(false, w, cx);
        });
        let mut after_entered = false;
        for _ in 0..100 {
            if save_test_entered() > 0 {
                after_entered = true;
                break;
            }
            cx.background_executor()
                .timer(Duration::from_millis(10))
                .await;
        }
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
        let disk_after = std::fs::read(&save_after)
            .ok()
            .is_some_and(|bytes| bytes.starts_with("after-save".as_bytes()));
        cx.background_executor()
            .timer(Duration::from_millis(400))
            .await;
        let still_uncertain = weak
            .update_in(cx, |s, _, cx| {
                let view = s.editor.read(cx).view;
                s.editor
                    .read(cx)
                    .app
                    .view_state(view)
                    .ok()
                    .is_some_and(|state| {
                        matches!(state.save, crate::SaveStatus::Uncertain) && state.dirty
                    })
            })
            .unwrap_or(false);
        clear_save_test_failpoint();
        let save_after_ok =
            after_ready && after_entered && after_uncertain && disk_after && still_uncertain;
        let save_detail = format!(
            "{save_detail} after_ready={after_ready} after_entered={after_entered} after_uncertain={after_uncertain} disk_after={disk_after} still_uncertain={still_uncertain}"
        );

        // Cleanup.
        let _ = weak.update_in(cx, |s, w, cx| {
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
        let final_cleanup = wait_for(&weak, cx, |s, _, _| {
            let resources = s.sync.resources();
            (resources.active == 0
                && resources.queued == 0
                && resources.reserved_bytes == s.sync.base_bytes()
                && s.sync.roots().is_empty())
            .then_some(())
        })
        .await
        .is_some();

        let report = format!(
            "P8_2_R1_MIXED_LIMIT_STATUS={}\n\
             P8_2_R1_SEVENTH_REJECT_STATUS={}\n\
             P8_2_R1_CANCEL_STALE_STATUS={}\n\
             P8_2_R1_GUI_RESPONSIVE_STATUS={}\n\
             P8_2_R1_CONCURRENT_REGISTRATION_STATUS={}\n\
             P8_2_R1_BUDGET_STATUS={}\n\
             P8_2_R1_SAVE_UNCERTAIN_STATUS={}\n\
             P8_2_R1_SAVE_AFTER_WRITE_STATUS={}\n\
             P8_2_R1_CLEANUP_STATUS={}\n\
             save_detail={}\n\
             final_resources={:?}\n\
             state_label={}\n",
            status(mixed_ok),
            status(full_rejected),
            status(cancel_ok && cleanup_ok),
            status(gui_ok),
            status(parallel_ok),
            status(budget_ok),
            status(save_uncertain_ok),
            status(save_after_ok),
            status(final_cleanup),
            save_detail,
            weak.update_in(cx, |s, _, _| s.sync.resources())
                .unwrap_or(SyncResourceSnapshot {
                    active: 0,
                    queued: 0,
                    reserved_bytes: 0,
                }),
            weak.update_in(cx, |s, _, cx| sync_label(s, cx))
                .unwrap_or_default(),
        );
        write_report(&state_path, &report);
        cx.background_executor()
            .timer(Duration::from_millis(250))
            .await;
        let _ = weak.update_in(cx, |_, _, cx| cx.quit());
        // A dirty document keeps the interactive close guard from completing
        // application shutdown; the acceptance report is already durable.
        std::process::exit(0);
    })
    .detach();
}
