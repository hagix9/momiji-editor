// SPDX-License-Identifier: Apache-2.0

//! Phase 8-2-R5 real-Shell acceptance harness (`--p8-2-r5-verify`, `gui-test` only):
//! Tests both real background worker paths and deterministic `Shell::complete_sync_task`
//! notification & superseding invariants (B-P8-2-R4-01, B-P8-2-R4-02, N-P8-2-R4-01, N-P8-2-R4-02).

use std::path::PathBuf;

use gpui::{Context, EntityInputHandler, Window};
use momiji_core::BytePos;
use momiji_storage::sync::{ConflictScanOutcome, DocumentResolution, SyncDirIdentity};

use super::a6_harness::wait_for;
use super::{Shell, SyncTaskResult, sync_protected_paths};
use crate::sync_runtime::{
    SYNC_MAX_CONFLICT_HINTS, SYNC_MAX_DOCUMENT_CACHE_ENTRIES, SYNC_MAX_MANAGEMENT_BYTES,
    SubmitOutcome, SyncRootStatus,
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
        let sync_root = root.join("r5-sync-root");
        let _ = std::fs::create_dir_all(&sync_root);
        let doc = sync_root.join("doc.txt");
        let _ = std::fs::write(&doc, "r5 initial\r\n");

        // Real background worker setup: add sync_root -> becomes Valid; open doc -> cached.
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
        let _ = weak.update_in(cx, |s, w, cx| s.ensure_active_sync_document(w, cx));
        let _ = wait_for(&weak, cx, |s, _, _| {
            s.sync
                .document_location(&doc)
                .filter(|loc| loc.root_id.is_some() && !loc.unavailable)
                .map(|_| ())
        })
        .await;

        // 1 & 2 & 9. Protection change invalidates Valid root -> Pending & last_checked == None;
        // protection failure shows unavailable; local GUI editing still works.
        let (valid_invalidated_ok, prot_fail_unavail_ok, local_gui_edit_ok) = weak
            .update_in(cx, |s, w, cx| {
                let was_valid = root_id
                    .and_then(|id| s.sync.root(id))
                    .is_some_and(|e| e.status == SyncRootStatus::Valid && e.last_checked.is_some());

                // Substantive protection change -> Valid MUST reset to Pending & last_checked None!
                let mut changed = sync_protected_paths();
                changed.push(root.join("r5-extra-private"));
                let changed_ok = s.sync.set_protected_paths(changed);
                let now_pending = root_id.and_then(|id| s.sync.root(id)).is_some_and(|e| {
                    e.status == SyncRootStatus::Pending && e.last_checked.is_none()
                });
                let valid_inv = was_valid && changed_ok && now_pending;

                // Protection failure (17 items -> fail-closed)
                let too_many: Vec<PathBuf> =
                    (0..17).map(|i| root.join(format!("r5-priv-{i}"))).collect();
                let fail_set = !s.sync.set_protected_paths(too_many);
                let unavail =
                    fail_set && !s.sync.sync_available() && s.sync.protected_error().is_some();

                // Local GUI editing works during sync unavailability
                s.editor.update(cx, |ed, cx| {
                    ed.replace_text_in_range(None, "R5_LOCAL_", w, cx);
                });
                let edited = s
                    .editor
                    .read(cx)
                    .app
                    .snapshot(s.editor.read(cx).view)
                    .ok()
                    .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())
                    .is_some_and(|t| t.contains("R5_LOCAL_"));
                let _ = s.editor.update(cx, |ed, cx| {
                    ed.dispatch_command(crate::CommandId::Undo, crate::CommandArgs::None, cx)
                });
                (valid_inv, unavail, edited)
            })
            .unwrap_or((false, false, false));

        // 3. Restore valid protection -> real background worker re-validates root & document!
        let _ = weak.update_in(cx, |s, w, cx| {
            let _ = s.sync.set_protected_paths(sync_protected_paths());
            s.schedule_all_sync_checks(w, cx);
            s.ensure_active_sync_document(w, cx);
        });
        let prot_restore_ok = wait_for(&weak, cx, |s, _, _| {
            let r_ok = root_id
                .and_then(|id| s.sync.root(id))
                .is_some_and(|e| e.status == SyncRootStatus::Valid && e.last_checked.is_some());
            let d_ok = s
                .sync
                .document_location(&doc)
                .is_some_and(|loc| loc.root_id.is_some() && !loc.unavailable);
            (r_ok && d_ok).then_some(())
        })
        .await
        .is_some();

        // 4 & 7. Real `Shell::complete_sync_task` deterministic ordering test:
        // Newer 0-candidate completion sets "no conflict candidates" notice -> older candidate
        // completion arrives via `complete_sync_task` -> MUST NOT revive hint AND MUST NOT
        // overwrite notice with a management-limit error!
        let (zero_cand_supersedes_ok, no_notice_overwrite_ok, real_limit_notice_ok) = weak
            .update_in(cx, |s, w, cx| {
                let old_s = match s.sync.submit_conflict_scan(&doc) {
                    SubmitOutcome::Started(st) => Some(st),
                    _ => None,
                };
                let new_s = match s.sync.submit_conflict_scan(&doc) {
                    SubmitOutcome::Started(st) => Some(st),
                    _ => None,
                };
                let mut zero_ok = false;
                let mut notice_ok = false;
                if let (Some(os), Some(ns)) = (old_s, new_s) {
                    s.complete_sync_task(
                        ns.request_id,
                        ns.generation,
                        ns.protected_generation,
                        SyncTaskResult::Conflict(Ok(Some(ConflictScanOutcome {
                            candidates: Vec::new(),
                            truncated: false,
                        }))),
                        w,
                        cx,
                    );
                    let notice_after_new = s.notice.clone();

                    // Older result arrives with a stale candidate via real `complete_sync_task`
                    s.complete_sync_task(
                        os.request_id,
                        os.generation,
                        os.protected_generation,
                        SyncTaskResult::Conflict(Ok(Some(ConflictScanOutcome {
                            candidates: vec![sync_root.join("doc (stale).txt")],
                            truncated: false,
                        }))),
                        w,
                        cx,
                    );
                    let notice_after_old = s.notice.clone();
                    zero_ok = s.sync.conflict_hint(&doc).is_none();
                    let old_txt = notice_after_old.as_ref().map_or("", |v| v.as_ref());
                    notice_ok = notice_after_new.is_some()
                        && notice_after_old == notice_after_new
                        && !old_txt.contains("管理上限")
                        && !old_txt.contains("(limit)");
                }

                // 8. Real LimitExceeded via `complete_sync_task`: fill 128 hints, then complete
                // a valid non-superseded ConflictScan for `doc` -> MUST show management-limit notice!
                s.sync.clear_conflict_hints();
                for i in 0..SYNC_MAX_CONFLICT_HINTS {
                    let p = sync_root.join(format!("cap-{i}.txt"));
                    let _ = s.sync.set_conflict_hints(
                        p,
                        vec![sync_root.join(format!("cap-{i}-c.txt"))],
                        false,
                    );
                }
                let mut limit_ok = false;
                if let SubmitOutcome::Started(lim_s) = s.sync.submit_conflict_scan(&doc) {
                    s.notice = None;
                    s.complete_sync_task(
                        lim_s.request_id,
                        lim_s.generation,
                        lim_s.protected_generation,
                        SyncTaskResult::Conflict(Ok(Some(ConflictScanOutcome {
                            candidates: vec![sync_root.join("doc (real-limit).txt")],
                            truncated: false,
                        }))),
                        w,
                        cx,
                    );
                    let n = s.notice.as_ref().map_or("", |v| v.as_ref());
                    limit_ok = n.contains("管理上限") || n.contains("(limit)");
                }
                s.sync.clear_conflict_hints();
                (zero_ok, notice_ok, limit_ok)
            })
            .unwrap_or((false, false, false));

        // 5 & 6. Evicted hint supersedes old; evicted doc cache supersedes old (via `complete_sync_task`).
        let (evicted_hint_ok, evicted_doc_ok) = weak
            .update_in(cx, |s, w, cx| {
                // Evicted hint
                let mut eh_ok = false;
                let old_h = match s.sync.submit_conflict_scan(&doc) {
                    SubmitOutcome::Started(st) => Some(st),
                    _ => None,
                };
                let new_h = match s.sync.submit_conflict_scan(&doc) {
                    SubmitOutcome::Started(st) => Some(st),
                    _ => None,
                };
                if let (Some(oh), Some(nh)) = (old_h, new_h) {
                    s.complete_sync_task(
                        nh.request_id,
                        nh.generation,
                        nh.protected_generation,
                        SyncTaskResult::Conflict(Ok(Some(ConflictScanOutcome {
                            candidates: vec![sync_root.join("doc (fresh).txt")],
                            truncated: false,
                        }))),
                        w,
                        cx,
                    );
                    s.sync.clear_conflict_hints();
                    s.complete_sync_task(
                        oh.request_id,
                        oh.generation,
                        oh.protected_generation,
                        SyncTaskResult::Conflict(Ok(Some(ConflictScanOutcome {
                            candidates: vec![sync_root.join("doc (revived).txt")],
                            truncated: false,
                        }))),
                        w,
                        cx,
                    );
                    eh_ok = s.sync.conflict_hint(&doc).is_none();
                }

                // Evicted document cache
                let mut ed_ok = false;
                let doc_evict = sync_root.join("doc-evict.txt");
                let old_d = match s.sync.submit_document_check(&doc_evict) {
                    SubmitOutcome::Started(st) => Some(st),
                    _ => None,
                };
                let new_d = match s.sync.submit_document_check(&doc_evict) {
                    SubmitOutcome::Started(st) => Some(st),
                    _ => None,
                };
                if let (Some(od), Some(nd)) = (old_d, new_d) {
                    let rid = root_id.unwrap_or(0);
                    let rident =
                        s.sync
                            .root(rid)
                            .map(|r| r.root.identity)
                            .unwrap_or(SyncDirIdentity {
                                device: 1,
                                inode: 1,
                            });
                    s.complete_sync_task(
                        nd.request_id,
                        nd.generation,
                        nd.protected_generation,
                        SyncTaskResult::Document(Ok(DocumentResolution {
                            canonical: doc_evict.clone(),
                            root: Some((rid, rident)),
                        })),
                        w,
                        cx,
                    );
                    for i in 0..=SYNC_MAX_DOCUMENT_CACHE_ENTRIES {
                        let p = sync_root.join(format!("fill-doc-{i}.txt"));
                        s.sync.apply_document_result(
                            p.clone(),
                            s.sync.root_generation(),
                            Ok(DocumentResolution {
                                canonical: p,
                                root: None,
                            }),
                        );
                    }
                    s.complete_sync_task(
                        od.request_id,
                        od.generation,
                        od.protected_generation,
                        SyncTaskResult::Document(Ok(DocumentResolution {
                            canonical: doc_evict.clone(),
                            root: Some((rid, rident)),
                        })),
                        w,
                        cx,
                    );
                    ed_ok = s.sync.document_location(&doc_evict).is_none();
                }
                (eh_ok, ed_ok)
            })
            .unwrap_or((false, false));

        // 10b. N-P8-2-R5-01 & N-P8-2-R5-02: Verify in real Shell that:
        // (a) superseded active timeout produces 0 timeout_events and never overwrites `Shell::notice`,
        // (b) generation-mismatch early discard in `complete_sync_task` drops payloads & releases
        //     finishing reservation cleanly without mutating notice.
        let (superseded_timeout_no_notice_ok, early_discard_release_ok) = weak
            .update_in(cx, |s, w, cx| {
                let sentinel = gpui::SharedString::from("R5_CLOSE_SENTINEL_NOTICE");
                s.notice = Some(sentinel.clone());

                // (a) Superseded active timeout produces 0 timeout_events
                let old_t = match s.sync.submit_document_check(&doc) {
                    SubmitOutcome::Started(st) => Some(st),
                    _ => None,
                };
                let new_t = match s.sync.submit_document_check(&doc) {
                    SubmitOutcome::Started(st) => Some(st),
                    _ => None,
                };
                let mut to_ok = false;
                if let (Some(ot), Some(nt)) = (old_t, new_t) {
                    s.complete_sync_task(
                        nt.request_id,
                        nt.generation,
                        nt.protected_generation,
                        SyncTaskResult::Document(Ok(DocumentResolution {
                            canonical: doc.clone(),
                            root: None,
                        })),
                        w,
                        cx,
                    );
                    let past = std::time::Instant::now() + std::time::Duration::from_secs(10);
                    s.sync.expire_overdue_at(past);
                    let ev = s.sync.take_timeout_events();
                    s.complete_sync_task(
                        ot.request_id,
                        ot.generation,
                        ot.protected_generation,
                        SyncTaskResult::Document(Ok(DocumentResolution {
                            canonical: doc.clone(),
                            root: None,
                        })),
                        w,
                        cx,
                    );
                    to_ok = ev == 0 && s.notice.as_ref() == Some(&sentinel);
                }

                // (b) Generation-mismatch early discard releases finishing reservation & keeps notice
                let mut ed_ok = false;
                if let SubmitOutcome::Started(mis) = s.sync.submit_document_check(&doc) {
                    s.complete_sync_task(
                        mis.request_id,
                        mis.generation.wrapping_add(99),
                        mis.protected_generation,
                        SyncTaskResult::Document(Ok(DocumentResolution {
                            canonical: doc.clone(),
                            root: None,
                        })),
                        w,
                        cx,
                    );
                    let res = s.sync.resources();
                    ed_ok = res.active == 0
                        && res.reserved_bytes == s.sync.base_bytes()
                        && s.notice.as_ref() == Some(&sentinel);
                }
                (to_ok, ed_ok)
            })
            .unwrap_or((false, false));

        // 10. Final release check: active=0, queued=0, reserved_bytes == base_bytes, peak <= 16 MiB.
        let (final_zero_ok, peak_reserved, actual_bytes, final_reserved, base_bytes) = weak
            .update_in(cx, |s, _, _| {
                let res = s.sync.resources();
                let peak = s.sync.peak_reserved();
                let actual = s.sync.actual_bytes();
                let base = s.sync.base_bytes();
                let z = res.active == 0
                    && res.queued == 0
                    && res.reserved_bytes == base
                    && actual <= res.reserved_bytes
                    && peak <= SYNC_MAX_MANAGEMENT_BYTES;
                (z, peak, actual, res.reserved_bytes, base)
            })
            .unwrap_or((false, 0, 0, 0, 0));

        let lines = [
            format!(
                "P8_2_R5_VALID_ROOT_INVALIDATED_ON_PROT_CHANGE={}",
                status(valid_invalidated_ok)
            ),
            format!(
                "P8_2_R5_PROT_FAIL_UNAVAILABLE_DISPLAY={}",
                status(prot_fail_unavail_ok)
            ),
            format!(
                "P8_2_R5_PROT_RESTORE_RECHECK_OK={}",
                status(prot_restore_ok)
            ),
            format!(
                "P8_2_R5_ZERO_CANDIDATES_SUPERSEDES_OLD={}",
                status(zero_cand_supersedes_ok)
            ),
            format!(
                "P8_2_R5_EVICTED_HINT_SUPERSEDES_OLD={}",
                status(evicted_hint_ok)
            ),
            format!(
                "P8_2_R5_EVICTED_DOC_CACHE_SUPERSEDES_OLD={}",
                status(evicted_doc_ok)
            ),
            format!(
                "P8_2_R5_OLD_RESULT_NO_NOTICE_OVERWRITE={}",
                status(no_notice_overwrite_ok)
            ),
            format!(
                "P8_2_R5_REAL_LIMIT_SHOWS_NOTICE={}",
                status(real_limit_notice_ok)
            ),
            format!(
                "P8_2_R5_LOCAL_GUI_EDIT_DURING_UNAVAIL={}",
                status(local_gui_edit_ok)
            ),
            format!(
                "P8_2_R5_CLOSE_SUPERSEDED_TIMEOUT_NO_NOTICE={}",
                status(superseded_timeout_no_notice_ok)
            ),
            format!(
                "P8_2_R5_CLOSE_EARLY_DISCARD_RELEASE={}",
                status(early_discard_release_ok)
            ),
            format!("P8_2_R5_FINAL_ZERO_CHARGE={}", status(final_zero_ok)),
            format!("P8_2_R5_PEAK_RESERVED_BYTES={peak_reserved}"),
            format!("P8_2_R5_ACTUAL_BYTES={actual_bytes}"),
            format!("P8_2_R5_FINAL_RESERVED_BYTES={final_reserved}"),
            format!("P8_2_R5_BASE_BYTES={base_bytes}"),
        ];
        let _ = std::fs::write(&state_path, lines.join("\n") + "\n");
        let _ = cx.update(|_, cx| cx.quit());
    })
    .detach();
}
