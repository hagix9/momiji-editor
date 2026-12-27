// SPDX-License-Identifier: Apache-2.0

//! Phase 8-2-R4 real-Shell acceptance harness (`--p8-2-r4-verify`, `gui-test` only):
//! Verifies all 10 R4 acceptance criteria through the real `Shell`, `SyncRuntime`,
//! and background worker execution paths.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui::{Context, EntityInputHandler, Window};
use momiji_core::BytePos;

use super::a6_harness::wait_for;
use super::{Shell, sync_protected_paths};
use crate::sync_runtime::{
    SYNC_MAX_MANAGEMENT_BYTES, SYNC_TASK_TIMEOUT, SubmitOutcome, SyncRootStatus,
};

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
        let sync_root = root.join("r4-sync-root");
        let reg_root = root.join("r4-reg-root");
        let _ = std::fs::create_dir_all(&sync_root);
        let _ = std::fs::create_dir_all(&reg_root);
        let doc = sync_root.join("doc.txt");
        let doc2 = sync_root.join("doc2.txt");
        let doc_q1 = sync_root.join("q1.txt");
        let doc_q2 = sync_root.join("q2.txt");
        let _ = std::fs::write(&doc, "r4 initial\r\n");
        let _ = std::fs::write(&doc2, "r4 second\r\n");
        let _ = std::fs::write(&doc_q1, "r4 q1\r\n");
        let _ = std::fs::write(&doc_q2, "r4 q2\r\n");

        // Setup: add sync_root & open doc in real Shell.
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
        let _ = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(doc.as_path())).then_some(())
        })
        .await;
        // Phase 8-7-2 (§5): rendering the newly active document starts its own
        // sync document check (`ensure_active_sync_document`). Wait until that
        // check has finished, so the "exactly 2 active / 2 queued" precondition
        // below counts only the tasks this check submits (the earlier race made
        // the check pass or fail depending on timing).
        let _ = wait_for(&weak, cx, |s, _, _| {
            (s.sync.resources().active == 0 && s.sync.resources().queued == 0).then_some(())
        })
        .await;

        // 1–4. Active + Queued present -> change protected paths (17 items -> fail-closed).
        // Verify sync unavailable display, queued cancellation/non-start, and delayed result discard!
        let mut prot_change_ok = false;
        let mut sync_unavail_display_ok = false;
        let mut queued_not_started_ok = false;
        let mut delayed_discard_ok = false;
        let mut gui_edit_during_unavail_ok = false;

        if root_id.is_some() {
            crate::sync_runtime::set_sync_test_hold(true);
            let _ = weak.update_in(cx, |s, w, cx| {
                // Start 2 active (1 registration + 1 doc check) + queue 2 more
                if let SubmitOutcome::Started(start) = s.sync.submit_root_registration(
                    &reg_root,
                    Some("RegShouldDiscard"),
                    momiji_storage::sync::SyncService::Other,
                ) {
                    s.spawn_sync_task(start, w, cx);
                }
                if let SubmitOutcome::Started(start) = s.sync.submit_document_check(&doc2) {
                    s.spawn_sync_task(start, w, cx);
                }
                let _ = s.sync.submit_document_check(&doc_q1);
                let _ = s.sync.submit_document_check(&doc_q2);

                let had_active_and_queued =
                    s.sync.resources().active == 2 && s.sync.resources().queued == 2;

                // Fail-closed protection change (17 paths)
                let too_many: Vec<PathBuf> =
                    (0..17).map(|i| root.join(format!("priv-{i}"))).collect();
                let set_ok = s.sync.set_protected_paths(too_many);
                prot_change_ok = had_active_and_queued
                    && !set_ok
                    && !s.sync.sync_available()
                    && s.sync.resources().queued == 0;
                sync_unavail_display_ok =
                    !s.sync.sync_available() && s.sync.protected_error().is_some();

                // 8. Local GUI editing still works while sync is unavailable!
                s.editor.update(cx, |editor, cx| {
                    editor.replace_text_in_range(None, "EDIT_", window_stub_unused(w), cx);
                });
                let edited = s
                    .editor
                    .read(cx)
                    .app
                    .snapshot(s.editor.read(cx).view)
                    .ok()
                    .and_then(|snap| snap.text(BytePos(0)..BytePos(snap.byte_len())).ok())
                    .is_some_and(|t| t.contains("EDIT_"));
                let _ = s.editor.update(cx, |editor, cx| {
                    editor.dispatch_command(crate::CommandId::Undo, crate::CommandArgs::None, cx)
                });
                gui_edit_during_unavail_ok = edited;
            });

            // Release background workers: delayed registration & doc check complete now.
            // Neither queued task may start, and delayed registration MUST NOT be added!
            let entered_before = crate::sync_runtime::sync_test_entered();
            crate::sync_runtime::release_sync_test_hold();
            let drained = wait_for(&weak, cx, |s, _, _| {
                (s.sync.resources().active == 0 && s.sync.resources().queued == 0).then_some(())
            })
            .await
            .is_some();
            let entered_after = crate::sync_runtime::sync_test_entered();
            let _ = weak.update_in(cx, |s, _, _| {
                queued_not_started_ok = drained && entered_after <= entered_before.max(2);
                let reg_not_added = !s.sync.roots().iter().any(|r| r.root.path == reg_root);
                let doc2_not_cached = s.sync.document_location(&doc2).is_none();
                delayed_discard_ok = drained && reg_not_added && doc2_not_cached;
            });
        }

        // 5. Restore valid protected paths -> fresh check succeeds (old cache not reused).
        let _ = weak.update_in(cx, |s, w, cx| {
            let restored = s.sync.set_protected_paths(sync_protected_paths());
            if restored {
                s.schedule_all_sync_checks(w, cx);
                s.ensure_active_sync_document(w, cx);
            }
        });
        let prot_restore_ok = wait_for(&weak, cx, |s, _, _| {
            let r_ok = s
                .sync
                .roots()
                .iter()
                .any(|e| e.root.path == sync_root && e.status == SyncRootStatus::Valid);
            let d_ok = s
                .sync
                .document_location(&doc)
                .is_some_and(|loc| loc.root_id.is_some() && !loc.unavailable);
            (r_ok && d_ok).then_some(())
        })
        .await
        .is_some();

        // 6. Expired queued request MUST NOT be started when an active task finishes before timer!
        let mut expired_queued_not_started_ok = false;
        let _ = weak.update_in(cx, |s, _, _| {
            let p_a = sync_root.join("exp_a.txt");
            let p_b = sync_root.join("exp_b.txt");
            let p_q = sync_root.join("exp_q.txt");
            let s_a = match s.sync.submit_document_check(&p_a) {
                SubmitOutcome::Started(st) => Some(st.request_id),
                _ => None,
            };
            let s_b = match s.sync.submit_document_check(&p_b) {
                SubmitOutcome::Started(st) => Some(st.request_id),
                _ => None,
            };
            let q_ok = matches!(s.sync.submit_document_check(&p_q), SubmitOutcome::Queued);
            if let (Some(id_a), Some(id_b), true) = (s_a, s_b, q_ok) {
                let past = Instant::now() + SYNC_TASK_TIMEOUT + Duration::from_secs(2);
                let out_a = s.sync.finish_at(id_a, past);
                let next_none = out_a.as_ref().is_some_and(|o| o.next.is_none());
                let _ = s.sync.release_finished(id_a);
                let _ = s.sync.finish_at(id_b, past);
                let _ = s.sync.release_finished(id_b);
                expired_queued_not_started_ok =
                    next_none && s.sync.resources().active == 0 && s.sync.resources().queued == 0;
            }
        });

        // 7. Stale conflict scan completion MUST NOT overwrite newer conflict hint!
        let mut stale_conflict_no_overwrite_ok = false;
        let _ = weak.update_in(cx, |s, _, _| {
            let old_s = match s.sync.submit_conflict_scan(&doc) {
                SubmitOutcome::Started(st) => Some(st),
                _ => None,
            };
            let new_s = match s.sync.submit_conflict_scan(&doc) {
                SubmitOutcome::Started(st) => Some(st),
                _ => None,
            };
            if let (Some(os), Some(ns)) = (old_s, new_s) {
                let fresh_cand = sync_root.join("doc (fresh conflict).txt");
                let f_new = s.sync.finish(ns.request_id).expect("finish new");
                let stored_new = s.sync.apply_conflict_result_with_request(
                    doc.clone(),
                    vec![fresh_cand.clone()],
                    false,
                    f_new.request_id,
                    f_new.generation,
                    f_new.protected_generation,
                );
                let _ = s.sync.release_finished(ns.request_id);

                let f_old = s
                    .sync
                    .finish_at(
                        os.request_id,
                        Instant::now() + SYNC_TASK_TIMEOUT + Duration::from_secs(1),
                    )
                    .expect("finish old");
                let applied_old = s.sync.apply_conflict_result_with_request(
                    doc.clone(),
                    Vec::new(),
                    true,
                    f_old.request_id,
                    f_old.generation,
                    f_old.protected_generation,
                );
                let _ = s.sync.release_finished(os.request_id);
                stale_conflict_no_overwrite_ok = stored_new
                    && !f_old.timeout_applied
                    && !applied_old
                    && s.sync.conflict_hint(&doc) == Some(&[fresh_cand][..]);
            }
        });

        // 9 & 10. Budget accounting & final release to 0 request charge.
        let (budget_ok, final_zero_ok, peak_reserved, actual_bytes, final_reserved, base_bytes) =
            weak.update_in(cx, |s, _, _| {
                let res = s.sync.resources();
                let peak = s.sync.peak_reserved();
                let actual = s.sync.actual_bytes();
                let base = s.sync.base_bytes();
                let b_ok = actual <= res.reserved_bytes
                    && res.reserved_bytes <= SYNC_MAX_MANAGEMENT_BYTES
                    && peak <= SYNC_MAX_MANAGEMENT_BYTES;
                let z_ok = res.active == 0 && res.queued == 0 && res.reserved_bytes == base;
                (b_ok, z_ok, peak, actual, res.reserved_bytes, base)
            })
            .unwrap_or((false, false, 0, 0, 0, 0));

        let lines = [
            format!(
                "P8_2_R4_PROT_CHANGE_WITH_ACTIVE_QUEUED={}",
                status(prot_change_ok)
            ),
            format!(
                "P8_2_R4_SYNC_UNAVAILABLE_DISPLAY={}",
                status(sync_unavail_display_ok)
            ),
            format!(
                "P8_2_R4_QUEUED_NOT_STARTED_ON_PROT_CHANGE={}",
                status(queued_not_started_ok)
            ),
            format!(
                "P8_2_R4_DELAYED_RESULT_DISCARDED={}",
                status(delayed_discard_ok)
            ),
            format!("P8_2_R4_PROT_RESTORE_NEW_CHECK={}", status(prot_restore_ok)),
            format!(
                "P8_2_R4_EXPIRED_QUEUED_NOT_STARTED={}",
                status(expired_queued_not_started_ok)
            ),
            format!(
                "P8_2_R4_STALE_CONFLICT_NO_OVERWRITE={}",
                status(stale_conflict_no_overwrite_ok)
            ),
            format!(
                "P8_2_R4_GUI_EDIT_DURING_TIMEOUT={}",
                status(gui_edit_during_unavail_ok)
            ),
            format!("P8_2_R4_BUDGET_ACCOUNTING_HELD={}", status(budget_ok)),
            format!("P8_2_R4_FINAL_RELEASE_ZERO={}", status(final_zero_ok)),
            format!("P8_2_R4_PEAK_RESERVED_BYTES={peak_reserved}"),
            format!("P8_2_R4_ACTUAL_BYTES={actual_bytes}"),
            format!("P8_2_R4_FINAL_RESERVED_BYTES={final_reserved}"),
            format!("P8_2_R4_BASE_BYTES={base_bytes}"),
        ];
        let _ = std::fs::write(&state_path, lines.join("\n") + "\n");
        let _ = cx.update(|_, cx| cx.quit());
    })
    .detach();
}

fn window_stub_unused(window: &mut Window) -> &mut Window {
    window
}
