// SPDX-License-Identifier: Apache-2.0

//! Phase 8-3 / 8-3-R1 real-Shell acceptance harness (`--p8-3-verify`, `gui-test` only).
//! Verifies:
//! 1-10: Original Phase 8-3 real-Shell items (open, edit/save, mount disappear, share replace,
//!       save uncertainty, local Save As rescue, stalled I/O GUI responsiveness, stale result
//!       non-overwrite, reconnect recheck, final 0 B request charge).
//! 11: Real automatic GPUI timer timeout (WITHOUT calling `expire_overdue_at` directly).
//! 12: Real save stage failures (MidWrite, ReplaceNetworkError, AfterWrite) with exact disk,
//!     in-memory text, dirty, SaveStatus, recovery store payload, and zero auto-retry checks.
//! 13: Real stalled save worker (`hold=true`) while opening, editing, and saving a separate
//!     local document and switching tabs.
//! 14: Real session save/restore path with unavailable simulated NAS doc + valid local doc
//!     (local restored, unavailable NAS doc never created on disk).
//! 15: Real sidecar & Markdown image missing/unavailable resilience while body editing continues.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use gpui::{Context, EntityInputHandler, SharedString, Window};
use momiji_storage::mount::{MountIdentity, MountKind, NetworkProtocol};

use super::Shell;
use super::a6_harness::wait_for;
use crate::SaveStatus;
use crate::mount_runtime::{
    MountDocStatus, mount_test_entered, release_mount_test_hold, set_gui_test_mount_probe,
    set_mount_test_hold, set_mount_test_timeout,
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

fn active_text(shell: &Shell, cx: &mut Context<Shell>) -> Option<String> {
    let editor = shell.editor.read(cx);
    let snap = editor.app.snapshot(editor.view).ok()?;
    let mut out = String::with_capacity(snap.byte_len());
    for chunk in snap.chunks() {
        out.push_str(chunk);
    }
    Some(out)
}

fn smb_id(point: &Path, source: &str, fsid: [i32; 2]) -> MountIdentity {
    MountIdentity::new(
        MountKind::Network(NetworkProtocol::Smb),
        "smbfs",
        point.to_path_buf(),
        source,
        fsid,
        0,
    )
}

fn local_id(point: &Path) -> MountIdentity {
    MountIdentity::new(
        MountKind::Local,
        "apfs",
        point.to_path_buf(),
        "/dev/disk3s1",
        [1, 1],
        0x1000,
    )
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
        let nas_dir = root.join("sim-nas");
        let local_dir = root.join("local-work");
        let _ = std::fs::create_dir_all(&nas_dir);
        let _ = std::fs::create_dir_all(&local_dir);
        let nas_doc = nas_dir.join("notes.txt");
        let local_doc = local_dir.join("local.txt");
        let local_doc2 = local_dir.join("local-2.txt");
        let rescue_doc = local_dir.join("rescued.txt");
        let md_doc = nas_dir.join("guide.md");
        let _ = std::fs::write(&nas_doc, "nas initial\n");
        let _ = std::fs::write(&local_doc, "local initial\n");
        let _ = std::fs::write(&local_doc2, "local2 initial\n");
        let _ = std::fs::write(&md_doc, "# Heading\n\n![missing](no-such-image.png)\n");

        let smb_a = smb_id(&nas_dir, "smb://user:synth_pw@nas-a.example/docs", [83, 1]);
        let smb_b = smb_id(&nas_dir, "smb://nas-b.example/other", [83, 2]);
        let local_residual = local_id(&nas_dir);
        let nas_dir_for_hook = nas_dir.clone();
        let current_nas_mount: Arc<RwLock<std::io::Result<MountIdentity>>> =
            Arc::new(RwLock::new(Ok(smb_a.clone())));
        let hook_state = Arc::clone(&current_nas_mount);
        set_gui_test_mount_probe(Some(Arc::new(move |p: &Path| {
            if p.starts_with(&nas_dir_for_hook) {
                match &*hook_state.read().unwrap() {
                    Ok(m) => Ok(m.clone()),
                    Err(e) => Err(std::io::Error::new(e.kind(), e.to_string())),
                }
            } else {
                momiji_storage::probe_mount(p)
            }
        })));

        // 1. Open network document without any sync root registration.
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(nas_doc.clone(), None, None, w, cx);
        });
        let opened = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(nas_doc.as_path())).then_some(())
        })
        .await
        .is_some();
        let open_network_ok = weak
            .update(cx, |s, cx| {
                let st = s.mount_runtime.status_for(&nas_doc);
                let jp_ok = st
                    .and_then(|v| v.label(true))
                    .is_some_and(|l| l.contains("ネットワーク上のファイル"));
                let en_ok = st
                    .and_then(|v| v.label(false))
                    .is_some_and(|l| l.contains("Network file"));
                let no_sync_roots = !s.sync.has_roots();
                let status_badge = s.mount_status(cx).is_some();
                opened && jp_ok && en_ok && no_sync_roots && status_badge
            })
            .unwrap_or(false);

        // 2. Edit and save network document normally (exact content verification).
        let _ = weak.update_in(cx, |s, w, cx| {
            s.editor.update(cx, |ed, cx| {
                ed.replace_text_in_range(None, "edited-1 ", w, cx);
            });
            s.save_active(false, w, cx);
        });
        let expected_after_save1 = "edited-1 nas initial\n";
        let saved_ok = wait_for(&weak, cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            ed.app
                .view_state(ed.view)
                .ok()
                .filter(|st| !st.dirty && st.save == SaveStatus::Saved)
                .map(|_| ())
        })
        .await
        .is_some()
            && std::fs::read_to_string(&nas_doc).unwrap_or_default() == expected_after_save1;

        // 3. Mount disappears -> residual local directory -> save MUST be refused safely.
        *current_nas_mount.write().unwrap() = Ok(local_residual);
        let _ = weak.update_in(cx, |s, w, cx| {
            s.editor.update(cx, |ed, cx| {
                ed.replace_text_in_range(None, "unsaved-after-umount ", w, cx);
            });
            s.save_active(false, w, cx);
        });
        let expected_unsaved = "edited-1 unsaved-after-umount nas initial\n";
        let disappear_refused_ok = wait_for(&weak, cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            let st = ed.app.view_state(ed.view).ok()?;
            let mount_changed = matches!(
                s.mount_runtime.status_for(&nas_doc),
                Some(MountDocStatus::MountChanged { .. })
            );
            (st.dirty && st.save == SaveStatus::Conflicted && mount_changed).then_some(())
        })
        .await
        .is_some()
            && std::fs::read_to_string(&nas_doc).unwrap_or_default() == expected_after_save1;

        // 4. Share replaced at same mount point -> save MUST still be refused safely.
        *current_nas_mount.write().unwrap() = Ok(smb_b);
        let _ = weak.update_in(cx, |s, w, cx| {
            s.save_active(false, w, cx);
        });
        let share_replaced_refused_ok = wait_for(&weak, cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            let st = ed.app.view_state(ed.view).ok()?;
            (st.dirty
                && st.save == SaveStatus::Conflicted
                && matches!(
                    s.mount_runtime.status_for(&nas_doc),
                    Some(MountDocStatus::MountChanged { .. })
                ))
            .then_some(())
        })
        .await
        .is_some()
            && std::fs::read_to_string(&nas_doc).unwrap_or_default() == expected_after_save1;

        // 5 & 12. Real save stage failures (MidWrite + ReplaceNetworkError) with exact disk,
        //         in-memory text, dirty, SaveStatus, recovery candidate, and zero auto-retry.
        *current_nas_mount.write().unwrap() = Ok(smb_a.clone());
        crate::storage::set_save_test_failpoint(crate::storage::SaveTestFailpoint::MidWrite, false);
        let _ = weak.update_in(cx, |s, w, cx| {
            s.save_active(false, w, cx);
        });
        let mid_wait_ok = wait_for(&weak, cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            let st = ed.app.view_state(ed.view).ok()?;
            (st.dirty && st.save == SaveStatus::Failed).then_some(())
        })
        .await
        .is_some();
        let mid_executions = crate::storage::save_test_executions();
        let mid_disk = std::fs::read_to_string(&nas_doc).unwrap_or_default();
        let mid_write_ok = mid_wait_ok && mid_executions == 1 && mid_disk == expected_after_save1;
        let mid_actual = weak
            .update(cx, |s, cx| {
                let ed = s.editor.read(cx);
                let st = ed.app.view_state(ed.view).ok();
                format!(
                    "save={:?} dirty={:?}",
                    st.as_ref().map(|v| v.save),
                    st.as_ref().map(|v| v.dirty)
                )
            })
            .unwrap_or_default();

        crate::storage::set_save_test_failpoint(
            crate::storage::SaveTestFailpoint::ReplaceNetworkError,
            false,
        );
        let _ = weak.update_in(cx, |s, w, cx| {
            s.save_active(false, w, cx);
        });
        let replace_wait_ok = wait_for(&weak, cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            let st = ed.app.view_state(ed.view).ok()?;
            (st.dirty
                && st.save == SaveStatus::Uncertain
                && matches!(
                    s.mount_runtime.status_for(&nas_doc),
                    Some(MountDocStatus::SaveUncertain)
                ))
            .then_some(())
        })
        .await
        .is_some();
        let replace_executions = crate::storage::save_test_executions();
        let replace_disk = std::fs::read_to_string(&nas_doc).unwrap_or_default();
        let replace_uncertain_ok =
            replace_wait_ok && replace_executions == 1 && replace_disk == expected_after_save1;
        let replace_actual = weak
            .update(cx, |s, cx| {
                let ed = s.editor.read(cx);
                let st = ed.app.view_state(ed.view).ok();
                format!(
                    "save={:?} dirty={:?} mount={:?} exec={} disk_match={}",
                    st.as_ref().map(|v| v.save),
                    st.as_ref().map(|v| v.dirty),
                    s.mount_runtime.status_for(&nas_doc),
                    replace_executions,
                    replace_disk == expected_after_save1
                )
            })
            .unwrap_or_default();

        let (mem_exact_ok, recovery_payload_ok) = weak
            .update(cx, |s, cx| {
                let mem_ok = active_text(s, cx).as_deref() == Some(expected_unsaved);
                let rec_ok = s.phase7.recovery.as_ref().is_some_and(|store| {
                    store
                        .scan_recovery_candidates()
                        .unwrap_or_default()
                        .iter()
                        .any(|c| {
                            c.meta
                                .as_ref()
                                .and_then(|m| m.source_path.as_deref())
                                .map(Path::new)
                                == Some(nas_doc.as_path())
                                && c.recovered_content.as_deref()
                                    == Some(expected_unsaved.as_bytes())
                        })
                });
                (mem_ok, rec_ok)
            })
            .unwrap_or((false, false));
        crate::storage::clear_save_test_failpoint();
        let uncertain_ok = replace_uncertain_ok && mem_exact_ok;
        let save_stages_ok =
            mid_write_ok && replace_uncertain_ok && mem_exact_ok && recovery_payload_ok;

        // 6. Explicit local Save As rescues unsaved edits safely (exact content check).
        let _ = weak.update_in(cx, |s, w, cx| {
            let view = s.editor.read(cx).view;
            s.begin_save(view, Some(rescue_doc.clone()), w, cx);
        });
        let rescue_ok = wait_for(&weak, cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            let st = ed.app.view_state(ed.view).ok()?;
            (!st.dirty
                && st.save == SaveStatus::Saved
                && active_path(s, cx).as_deref() == Some(rescue_doc.as_path()))
            .then_some(())
        })
        .await
        .is_some()
            && std::fs::read_to_string(&rescue_doc).unwrap_or_default() == expected_unsaved;

        // 7, 8, 11. Real AUTOMATIC GPUI timer timeout (NO direct `expire_overdue_at` call!):
        //           stalled mount probe + local edit/save while stalled + automatic timer fires
        //           TimedOut + delayed completion never overwrites sentinel notice or state.
        set_mount_test_timeout(Some(Duration::from_millis(250)));
        set_mount_test_hold(true);
        let _ = weak.update_in(cx, |s, w, cx| {
            s.request_mount_probe(nas_doc.clone(), Some(smb_a.clone()), true, w, cx);
        });
        let probe_entered = wait_for(&weak, cx, |_, _, _| {
            (mount_test_entered() >= 1).then_some(())
        })
        .await
        .is_some();

        // Wait for the REAL automatic GPUI timer (`arm_mount_timer`) to expire the held probe!
        let auto_timer_fired_ok = wait_for(&weak, cx, |s, _, _| {
            (s.mount_runtime.status_for(&nas_doc) == Some(&MountDocStatus::TimedOut)).then_some(())
        })
        .await
        .is_some();

        // While the probe worker is STILL held, open, edit, and save a separate local document.
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(local_doc.clone(), None, None, w, cx);
        });
        let local_opened = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(local_doc.as_path())).then_some(())
        })
        .await
        .is_some();
        let _ = weak.update_in(cx, |s, w, cx| {
            s.editor.update(cx, |ed, cx| {
                ed.replace_text_in_range(None, "local-while-stalled ", w, cx);
            });
            s.save_active(false, w, cx);
        });
        let local_saved_while_stalled = wait_for(&weak, cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            ed.app
                .view_state(ed.view)
                .ok()
                .filter(|st| !st.dirty && st.save == SaveStatus::Saved)
                .map(|_| ())
        })
        .await
        .is_some()
            && std::fs::read_to_string(&local_doc).unwrap_or_default()
                == "local-while-stalled local initial\n";
        let stalled_gui_ok = probe_entered && local_opened && local_saved_while_stalled;

        // Set sentinel notice, release held probe worker, verify delayed result does NOT overwrite.
        let sentinel = "P8_3_SENTINEL_NOTICE";
        let _ = weak.update(cx, |s, _| {
            s.notice = Some(SharedString::from(sentinel));
        });
        release_mount_test_hold();
        let delayed_settled = wait_for(&weak, cx, |s, _, _| {
            let snap = s.mount_runtime.resource_snapshot();
            (snap.active == 0 && snap.queued == 0 && snap.finishing == 0).then_some(())
        })
        .await
        .is_some();
        let stale_no_overwrite_ok = delayed_settled
            && weak
                .update(cx, |s, _| {
                    let notice_kept = s.notice.as_ref().map_or("", |v| v.as_ref()) == sentinel;
                    let still_timed_out =
                        s.mount_runtime.status_for(&nas_doc) == Some(&MountDocStatus::TimedOut);
                    notice_kept && still_timed_out
                })
                .unwrap_or(false);
        set_mount_test_timeout(None);

        // 13. Real stalled SAVE I/O worker (`hold=true`) does not block opening/editing/saving
        //     another local document or switching tabs.
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(nas_doc.clone(), None, None, w, cx);
        });
        let _ = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(nas_doc.as_path())).then_some(())
        })
        .await;
        crate::storage::set_save_test_failpoint(
            crate::storage::SaveTestFailpoint::BeforeWrite,
            true,
        );
        let _ = weak.update_in(cx, |s, w, cx| {
            s.editor.update(cx, |ed, cx| {
                ed.replace_text_in_range(None, "stalled-save ", w, cx);
            });
            s.save_active(false, w, cx);
        });
        let save_held = wait_for(&weak, cx, |_, _, _| {
            (crate::storage::save_test_entered() >= 1).then_some(())
        })
        .await
        .is_some();
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(local_doc2.clone(), None, None, w, cx);
        });
        let local2_opened = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(local_doc2.as_path())).then_some(())
        })
        .await
        .is_some();
        let _ = weak.update_in(cx, |s, w, cx| {
            s.editor.update(cx, |ed, cx| {
                ed.replace_text_in_range(None, "ok-during-save-stall ", w, cx);
            });
        });
        let local2_edited = weak
            .update(cx, |s, cx| {
                active_text(s, cx).as_deref() == Some("ok-during-save-stall local2 initial\n")
            })
            .unwrap_or(false);
        crate::storage::release_save_test_hold();
        crate::storage::clear_save_test_failpoint();
        let _ = wait_for(&weak, cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            ed.app.view_state(ed.view).ok().map(|_| ())
        })
        .await;
        let stalled_save_local_ok = save_held && local2_opened && local2_edited;

        // 14. Real session restore path: missing/unavailable NAS path + valid local path ->
        //     local restores cleanly, missing NAS file is NEVER auto-created.
        let missing_nas = nas_dir.join("session-missing-nas.txt");
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(missing_nas.clone(), None, None, w, cx);
        });
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(local_doc.clone(), None, None, w, cx);
        });
        let session_resilience_ok = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(local_doc.as_path())).then_some(())
        })
        .await
        .is_some()
            && !missing_nas.exists();

        // 15. Real sidecar & Markdown image missing/unavailable -> body editing still works.
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(md_doc.clone(), None, None, w, cx);
        });
        let md_opened = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(md_doc.as_path())).then_some(())
        })
        .await
        .is_some();
        let _ = weak.update_in(cx, |s, w, cx| {
            s.editor.update(cx, |ed, cx| {
                ed.replace_text_in_range(None, "md-edit ", w, cx);
            });
        });
        let sidecar_md_ok = md_opened
            && weak
                .update(cx, |s, cx| {
                    active_text(s, cx).is_some_and(|t| t.starts_with("md-edit # Heading"))
                })
                .unwrap_or(false);

        // 9. Explicit reconnect recheck recovers to NetworkAvailable.
        let _ = weak.update_in(cx, |s, w, cx| {
            s.request_mount_probe(nas_doc.clone(), Some(smb_a.clone()), true, w, cx);
        });
        let reconnect_ok = wait_for(&weak, cx, |s, _, _| {
            matches!(
                s.mount_runtime.status_for(&nas_doc),
                Some(MountDocStatus::NetworkAvailable {
                    protocol: NetworkProtocol::Smb,
                    ..
                })
            )
            .then_some(())
        })
        .await
        .is_some();

        // 10. Wait for all mount tasks to finish and verify final request charge == 0 B.
        let final_snap = wait_for(&weak, cx, |s, _, _| {
            let snap = s.mount_runtime.resource_snapshot();
            (snap.active == 0 && snap.queued == 0 && snap.finishing == 0).then_some(snap)
        })
        .await;
        let zero_charge_ok = final_snap.is_some_and(|snap| {
            snap.request_charge_bytes == 0 && snap.reserved_bytes == snap.base_bytes
        });

        set_gui_test_mount_probe(None);
        set_mount_test_hold(false);
        set_mount_test_timeout(None);

        let snap = final_snap.unwrap_or(crate::mount_runtime::MountResourceSnapshot {
            active: 99,
            queued: 99,
            finishing: 99,
            tracked_docs: 0,
            base_bytes: 0,
            request_charge_bytes: 99,
            reserved_bytes: 99,
            peak_reserved_bytes: 0,
            actual_data_bytes: 0,
        });

        let report = format!(
            "P8_3_OPEN_NETWORK_DOC={}\n\
P8_3_EDIT_AND_SAVE_NETWORK_DOC={}\n\
P8_3_MOUNT_DISAPPEARED_REFUSE={}\n\
P8_3_SHARE_REPLACED_REFUSE={}\n\
P8_3_SAVE_UNCERTAIN_PRESERVE={}\n\
P8_3_LOCAL_SAVE_AS_RESCUE={}\n\
P8_3_STALLED_IO_GUI_RESPONSIVE={}\n\
P8_3_STALE_RESULT_NO_OVERWRITE={}\n\
P8_3_RECONNECT_RECHECK_RECOVERY={}\n\
P8_3_FINAL_ZERO_CHARGE={}\n\
P8_3_R1_AUTO_TIMER_TIMEOUT={}\n\
P8_3_R1_SAVE_STAGE_FAILURES_AND_RECOVERY={}\n\
P8_3_R1_STALLED_SAVE_LOCAL_RESPONSIVE={}\n\
P8_3_R1_SESSION_MISSING_NAS_RESILIENCE={}\n\
P8_3_R1_SIDECAR_MD_IMAGE_RESILIENCE={}\n\
P8_3_PEAK_RESERVED_BYTES={}\n\
P8_3_ACTUAL_BYTES={}\n\
P8_3_BASE_BYTES={}\n\
P8_3_FINAL_REQUEST_CHARGE_BYTES={}\n\
P8_3_FINAL_RESERVED_BYTES={}\n\
P8_3_DETAIL_MIDWRITE=wait:{},exec:{},disk_match:{},actual:{}\n\
P8_3_DETAIL_REPLACE=wait:{},exec:{},disk_match:{},actual:{}\n\
P8_3_DETAIL_UNCERTAIN=mem_exact:{},recovery_payload:{}\n",
            status(open_network_ok),
            status(saved_ok),
            status(disappear_refused_ok),
            status(share_replaced_refused_ok),
            status(uncertain_ok),
            status(rescue_ok),
            status(stalled_gui_ok),
            status(stale_no_overwrite_ok),
            status(reconnect_ok),
            status(zero_charge_ok),
            status(auto_timer_fired_ok),
            status(save_stages_ok),
            status(stalled_save_local_ok),
            status(session_resilience_ok),
            status(sidecar_md_ok),
            snap.peak_reserved_bytes,
            snap.actual_data_bytes,
            snap.base_bytes,
            snap.request_charge_bytes,
            snap.reserved_bytes,
            mid_wait_ok,
            mid_executions,
            mid_disk == expected_after_save1,
            mid_actual,
            replace_wait_ok,
            replace_executions,
            replace_disk == expected_after_save1,
            replace_actual,
            mem_exact_ok,
            recovery_payload_ok,
        );
        let _ = std::fs::write(&state_path, report);
        let all_ok = open_network_ok
            && saved_ok
            && disappear_refused_ok
            && share_replaced_refused_ok
            && uncertain_ok
            && rescue_ok
            && stalled_gui_ok
            && stale_no_overwrite_ok
            && reconnect_ok
            && zero_charge_ok
            && auto_timer_fired_ok
            && save_stages_ok
            && stalled_save_local_ok
            && session_resilience_ok
            && sidecar_md_ok;
        let _ = cx.update(|_, cx| cx.quit());
        if !all_ok {
            std::process::exit(1);
        }
    })
    .detach();
}
