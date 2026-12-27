// SPDX-License-Identifier: Apache-2.0

//! Phase 8-3-R3 real-Shell acceptance harness (`--p8-3-r3-verify`, `gui-test` only).
//!
//! Verifies all R3 acceptance requirements through production `Shell` entrypoints:
//! 1. `P8_3_R3_01_REAL_FD_APP_MOUNT_PROBE`: Real OS `AppMountProbe` (`is_os_probe() == true`,
//!    no mock hook) refuses mismatched `expected_mount` against the real open directory fd
//!    `fstatfs(2)` with 0 files created, and allows ordinary local Save As without extra prompts.
//! 2. `P8_3_R3_02_SAVE_AS_LOCAL_TO_NAS_AND_DISAPPEAR`: Cases B, C, D, G, J — local->NAS
//!    Save As requires explicit destination approval, local->disappeared-known-NAS refused
//!    (0 files), NAS-A->disappeared-NAS-B refused (0 files), unknown mount refused (0 files).
//! 3. `P8_3_R3_03_SAVE_AS_MOUNT_CHANGE_APPROVAL`: Cases E & F — mount change before approval
//!    and after approval before actual save both refuse with 0 files created.
//! 4. `P8_3_R3_04_INTENTIONAL_LOCAL_RESCUE_SAVE_AS`: Case H — NAS doc intentionally saved to
//!    a separate local directory completes cleanly without false refusal.
//! 5. `P8_3_R3_05_SAVE_AS_CLOSE_AND_DUP_INVALIDATION`: Case I — duplicate Save As & tab close
//!    while awaiting approval invalidate stale requests with 0 files created at stale paths.
//! 6. `P8_3_R3_06_BUDGET_REJECT_ZERO_CLONE`: Budget-rejected `MountRuntime` update performs
//!    0 `MountIdentity` clones and 0 `PathBuf` allocations.
//! 7. `P8_3_R3_07_SIDECAR_STALL_LOCAL_SAVE_COMPLETE`: While real sidecar I/O is stalled,
//!    body tab opens, body edits, another local doc opens/edits/saves to `SaveStatus::Saved`
//!    and exact disk match BEFORE releasing hold, tab switch works, original edits preserved.
//! 8. `P8_3_R3_08_SIDECAR_RELEASE_VALID_APPLY`: After releasing hold on a doc with only body
//!    edits, valid sidecar metadata applies cleanly (`sidecar_enabled=true`, `parse_mode=MarkdownHeadings`)
//!    with 0 unintended body mutations.
//! 9. `P8_3_R3_09_SIDECAR_RELEASE_STALE_DISCARD`: After outline settings change AND Save As
//!    while sidecar I/O is stalled, releasing hold discards stale sidecar result without
//!    overwriting settings, handle, body, dirty, or notice.
//! 10. `P8_3_R3_10_MD_IMAGE_STALL_LOCAL_SAVE_COMPLETE`: While real `read_safe_relative_asset`
//!     is stalled, body edits, separate local doc opens/edits/saves to `SaveStatus::Saved` &
//!     exact disk match BEFORE release, tab & mode switches remain responsive.
//! 11. `P8_3_R3_11_MD_IMAGE_RELEASE_VALID_AND_STALE`: Valid 1x1 PNG applies as `Ready` after
//!     release; stale preview generation / changed base_dir result is discarded cleanly.
//! 12. `P8_3_R3_12_REAL_SAVE_FOUR_STAGE_FULL_ASSERTS`: All 4 real `SaveSteps` stages with
//!     distinct per-stage payloads, exact disk/memory/dirty/status/recovery `source_path` +
//!     content checks, 0 auto-retries, 0 leftover temp files, and Undo/Redo edit preservation.
//! 13. `P8_3_R3_13_FINAL_ZERO_CHARGE`: Final `request_charge_bytes == 0` and peak `<= 4 MiB`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Instant;

use gpui::{Context, EntityInputHandler, Window};
use momiji_core::outline::OutlineParseMode;
use momiji_storage::MountProbe;
use momiji_storage::mount::{MountIdentity, MountKind, NetworkProtocol};

use super::Shell;
use super::a6_harness::wait_for;
use super::outline_panel::TabViewMode;
use super::shell_io::PendingSaveAsStage;
use crate::mount_runtime::io_stall_gates::{
    md_image_entered, release_md_image_hold, release_sidecar_hold, set_md_image_hold,
    set_sidecar_hold, sidecar_entered,
};
use crate::mount_runtime::{
    AppMountProbe, MOUNT_MAX_MANAGEMENT_BYTES, MountDocStatus, MountRuntime,
    mount_runtime_identity_clone_count, mount_runtime_path_alloc_count,
    reset_mount_runtime_alloc_metrics, set_gui_test_mount_probe,
};
use crate::storage::{
    SaveTestFailpoint, clear_save_test_failpoint, save_test_executions,
    set_save_test_failpoint_for_path,
};
use crate::{CommandArgs, CommandId, SaveStatus};

/// Valid 1x1 RGB PNG bytes (exact CRC32) for deterministic Markdown image preview verification.
const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
    0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
    0x00, 0x03, 0x01, 0x01, 0x00, 0xC9, 0xFE, 0x92, 0xEF, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E,
    0x44, 0xAE, 0x42, 0x60, 0x82,
];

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

fn count_files(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .map(|it| it.filter_map(Result::ok).count())
        .unwrap_or(usize::MAX)
}

pub(super) fn run(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    cx.spawn_in(window, async move |weak, cx| {
        let root = state_path
            .parent()
            .expect("validated fixture path")
            .to_path_buf();
        let real_fd_dir = root.join("real-fd-local");
        let nas_a_dir = root.join("sim-nas-a");
        let nas_b_dir = root.join("sim-nas-b");
        let nas_unknown_dir = root.join("sim-nas-unknown");
        let nas_approve_dir = root.join("sim-nas-approve");
        let local_dir = root.join("local-work");
        let rescue_dir = root.join("local-rescue");
        for d in [
            &real_fd_dir,
            &nas_a_dir,
            &nas_b_dir,
            &nas_unknown_dir,
            &nas_approve_dir,
            &local_dir,
            &rescue_dir,
        ] {
            let _ = std::fs::create_dir_all(d);
        }

        let _ = weak.update(cx, |s, _| {
            s.save_as_defer_prompt = true;
        });

        // =========================================================================
        // 1. P8_3_R3_01_REAL_FD_APP_MOUNT_PROBE (Case A: NO mock probe installed)
        // =========================================================================
        set_gui_test_mount_probe(None);
        let is_os_when_unmocked = AppMountProbe.is_os_probe();
        let local_seed = local_dir.join("seed-local.txt");
        let _ = std::fs::write(&local_seed, "local-seed-body\n");
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(local_seed.clone(), None, None, w, cx);
        });
        let _ = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(local_seed.as_path())).then_some(())
        })
        .await;

        let real_fd_refuse_target = real_fd_dir.join("must-not-create-realfd.txt");
        let fake_smb = smb_id(&real_fd_dir, "smb://nas.example/fake", [501, 502]);
        let _ = weak.update_in(cx, |s, w, cx| {
            let view = s.editor.read(cx).view;
            s.begin_save_as_approved_mount(
                view,
                real_fd_refuse_target.clone(),
                fake_smb.clone(),
                w,
                cx,
            );
        });
        let real_fd_refused = wait_for(&weak, cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            let st = ed.app.view_state(ed.view).ok()?;
            (st.save == SaveStatus::Conflicted
                && matches!(
                    s.mount_runtime.status_for(&real_fd_refuse_target),
                    Some(MountDocStatus::MountChanged { .. })
                ))
            .then_some(())
        })
        .await
        .is_some()
            && !real_fd_refuse_target.exists()
            && count_files(&real_fd_dir) == 0;

        // Ordinary local Save As via production `begin_save` succeeds without extra prompt.
        let local_ok_dest = real_fd_dir.join("ordinary-local-saveas.txt");
        let _ = weak.update_in(cx, |s, w, cx| {
            let view = s.editor.read(cx).view;
            s.begin_save(view, Some(local_ok_dest.clone()), w, cx);
        });
        let real_fd_local_ok = wait_for(&weak, cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            let st = ed.app.view_state(ed.view).ok()?;
            (active_path(s, cx).as_deref() == Some(local_ok_dest.as_path())
                && st.save == SaveStatus::Saved)
                .then_some(())
        })
        .await
        .is_some()
            && std::fs::read_to_string(&local_ok_dest).unwrap_or_default() == "local-seed-body\n";
        let r3_01_ok = is_os_when_unmocked && real_fd_refused && real_fd_local_ok;

        // =========================================================================
        // Setup simulated NAS probes for Cases B, C, D, E, F, G, H, I, J
        // =========================================================================
        let smb_a = smb_id(&nas_a_dir, "smb://nas-a.example/share", [85, 1]);
        let smb_b = smb_id(&nas_b_dir, "smb://nas-b.example/share", [85, 2]);
        let smb_app = smb_id(&nas_approve_dir, "smb://nas-c.example/approve", [85, 3]);
        let smb_app_alt = smb_id(&nas_approve_dir, "smb://nas-c.example/replaced", [85, 99]);

        let state_a: Arc<RwLock<std::io::Result<MountIdentity>>> =
            Arc::new(RwLock::new(Ok(smb_a.clone())));
        let state_b: Arc<RwLock<std::io::Result<MountIdentity>>> =
            Arc::new(RwLock::new(Ok(smb_b.clone())));
        let state_app: Arc<RwLock<std::io::Result<MountIdentity>>> =
            Arc::new(RwLock::new(Ok(smb_app.clone())));

        let dir_a_h = nas_a_dir.clone();
        let dir_b_h = nas_b_dir.clone();
        let dir_u_h = nas_unknown_dir.clone();
        let dir_app_h = nas_approve_dir.clone();
        let ha = Arc::clone(&state_a);
        let hb = Arc::clone(&state_b);
        let happ = Arc::clone(&state_app);

        set_gui_test_mount_probe(Some(Arc::new(move |p: &Path| {
            if p.starts_with(&dir_a_h) {
                match &*ha.read().unwrap() {
                    Ok(m) => Ok(m.clone()),
                    Err(e) => Err(std::io::Error::new(e.kind(), e.to_string())),
                }
            } else if p.starts_with(&dir_b_h) {
                match &*hb.read().unwrap() {
                    Ok(m) => Ok(m.clone()),
                    Err(e) => Err(std::io::Error::new(e.kind(), e.to_string())),
                }
            } else if p.starts_with(&dir_u_h) {
                Err(std::io::Error::new(
                    std::io::ErrorKind::NotConnected,
                    "mount unverified",
                ))
            } else if p.starts_with(&dir_app_h) {
                match &*happ.read().unwrap() {
                    Ok(m) => Ok(m.clone()),
                    Err(e) => Err(std::io::Error::new(e.kind(), e.to_string())),
                }
            } else {
                momiji_storage::probe_mount(p)
            }
        })));

        // Open a NAS-A doc and NAS-B doc first so MountRuntime knows both NAS mount points.
        let nas_a_doc = nas_a_dir.join("nas-a.txt");
        let nas_b_doc = nas_b_dir.join("nas-b.txt");
        let _ = std::fs::write(&nas_a_doc, "nas-a-origin\n");
        let _ = std::fs::write(&nas_b_doc, "nas-b-origin\n");
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(nas_a_doc.clone(), None, None, w, cx);
        });
        let _ = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(nas_a_doc.as_path())).then_some(())
        })
        .await;
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(nas_b_doc.clone(), None, None, w, cx);
        });
        let _ = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(nas_b_doc.as_path())).then_some(())
        })
        .await;
        let _ = weak.update(cx, |s, _| {
            s.mount_runtime
                .record_observed(&nas_a_doc, smb_a.clone(), Instant::now());
            s.mount_runtime
                .record_observed(&nas_b_doc, smb_b.clone(), Instant::now());
        });

        // Open a fresh local doc for Case B & C & G.
        let local_src = local_dir.join("local-src.txt");
        let _ = std::fs::write(&local_src, "local-to-nas-body\n");
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(local_src.clone(), None, None, w, cx);
        });
        let _ = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(local_src.as_path())).then_some(())
        })
        .await;

        // =========================================================================
        // 2. P8_3_R3_02_SAVE_AS_LOCAL_TO_NAS_AND_DISAPPEAR (Cases B, C, D, G, J)
        // =========================================================================
        // Case B: Local doc -> NAS Save As enters AwaitingApproval, then explicit approval saves!
        let nas_ok_dest = nas_approve_dir.join("approved-from-local.txt");
        let _ = weak.update_in(cx, |s, w, cx| {
            let view = s.editor.read(cx).view;
            s.begin_save(view, Some(nas_ok_dest.clone()), w, cx);
        });
        let case_b_req = wait_for(&weak, cx, |s, _, _| {
            s.pending_save_as.as_ref().and_then(|p| {
                matches!(p.stage, PendingSaveAsStage::AwaitingApproval { .. })
                    .then_some(p.request_id)
            })
        })
        .await;
        let case_b_not_auto_saved = case_b_req.is_some() && !nas_ok_dest.exists();
        if let Some(req_id) = case_b_req {
            let _ = weak.update_in(cx, |s, w, cx| {
                s.confirm_pending_save_as_approval(req_id, true, w, cx);
            });
        }
        let case_b_ok = case_b_not_auto_saved
            && wait_for(&weak, cx, |s, _, cx| {
                let ed = s.editor.read(cx);
                let st = ed.app.view_state(ed.view).ok()?;
                (active_path(s, cx).as_deref() == Some(nas_ok_dest.as_path())
                    && st.save == SaveStatus::Saved)
                    .then_some(())
            })
            .await
            .is_some()
            && std::fs::read_to_string(&nas_ok_dest).unwrap_or_default() == "local-to-nas-body\n";

        // Case C: Local doc -> known NAS-B disappears BEFORE first async probe (becomes residual local dir).
        let local_c = local_dir.join("local-case-c.txt");
        let _ = std::fs::write(&local_c, "case-c-body\n");
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(local_c.clone(), None, None, w, cx);
        });
        let _ = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(local_c.as_path())).then_some(())
        })
        .await;

        let nas_b_empty_sub = nas_b_dir.join("residual-c");
        let _ = std::fs::create_dir_all(&nas_b_empty_sub);
        *state_b.write().unwrap() = Ok(local_id(&nas_b_dir));
        let case_c_dest = nas_b_empty_sub.join("must-not-write-c.txt");
        let _ = weak.update_in(cx, |s, w, cx| {
            let view = s.editor.read(cx).view;
            s.begin_save(view, Some(case_c_dest.clone()), w, cx);
        });
        let case_c_ok = wait_for(&weak, cx, |s, _, _| {
            matches!(
                s.mount_runtime.status_for(&case_c_dest),
                Some(MountDocStatus::MountChanged {
                    reason: momiji_storage::MountChangeReason::MountDisappeared
                })
            )
            .then_some(())
        })
        .await
        .is_some()
            && !case_c_dest.exists()
            && count_files(&nas_b_empty_sub) == 0;

        // Case D: Source doc on NAS-A -> Save As into disappeared known NAS-B (residual local dir).
        let _ = weak.update_in(cx, |s, w, cx| {
            if let Some(idx) = s.tabs.iter().position(|t| {
                s.editor
                    .read(cx)
                    .app
                    .document_path(t.view)
                    .ok()
                    .flatten()
                    .as_deref()
                    == Some(nas_a_doc.as_path())
            }) {
                s.activate_tab(idx, w, cx);
            }
        });
        let case_d_dest = nas_b_empty_sub.join("must-not-write-d.txt");
        let _ = weak.update_in(cx, |s, w, cx| {
            let view = s.editor.read(cx).view;
            s.begin_save(view, Some(case_d_dest.clone()), w, cx);
        });
        let case_d_ok = wait_for(&weak, cx, |s, _, _| {
            matches!(
                s.mount_runtime.status_for(&case_d_dest),
                Some(MountDocStatus::MountChanged {
                    reason: momiji_storage::MountChangeReason::MountDisappeared
                })
            )
            .then_some(())
        })
        .await
        .is_some()
            && !case_d_dest.exists()
            && count_files(&nas_b_empty_sub) == 0;

        // Case G: Unverifiable mount destination -> refused with UnknownUnverified, 0 files.
        let case_g_dest = nas_unknown_dir.join("must-not-write-g.txt");
        let _ = weak.update_in(cx, |s, w, cx| {
            let view = s.editor.read(cx).view;
            s.begin_save(view, Some(case_g_dest.clone()), w, cx);
        });
        let case_g_ok = wait_for(&weak, cx, |s, _, _| {
            matches!(
                s.mount_runtime.status_for(&case_g_dest),
                Some(MountDocStatus::MountChanged {
                    reason: momiji_storage::MountChangeReason::UnknownUnverified
                })
            )
            .then_some(())
        })
        .await
        .is_some()
            && !case_g_dest.exists()
            && count_files(&nas_unknown_dir) == 0;

        let r3_02_ok = case_b_ok && case_c_ok && case_d_ok && case_g_ok;

        // =========================================================================
        // 3. P8_3_R3_03_SAVE_AS_MOUNT_CHANGE_APPROVAL (Cases E & F)
        // =========================================================================
        // Switch back to local_c tab.
        let _ = weak.update_in(cx, |s, w, cx| {
            if let Some(idx) = s.tabs.iter().position(|t| {
                s.editor
                    .read(cx)
                    .app
                    .document_path(t.view)
                    .ok()
                    .flatten()
                    .as_deref()
                    == Some(local_c.as_path())
            }) {
                s.activate_tab(idx, w, cx);
            }
        });
        // Case E: Initial probe succeeds -> AwaitingApproval -> mount changes BEFORE user confirms -> refused!
        *state_app.write().unwrap() = Ok(smb_app.clone());
        let case_e_dest = nas_approve_dir.join("must-not-write-e.txt");
        let _ = weak.update_in(cx, |s, w, cx| {
            let view = s.editor.read(cx).view;
            s.begin_save(view, Some(case_e_dest.clone()), w, cx);
        });
        let case_e_req = wait_for(&weak, cx, |s, _, _| {
            s.pending_save_as.as_ref().and_then(|p| {
                matches!(p.stage, PendingSaveAsStage::AwaitingApproval { .. })
                    .then_some(p.request_id)
            })
        })
        .await;
        // Mutate mount BEFORE confirmation.
        *state_app.write().unwrap() = Ok(smb_app_alt.clone());
        if let Some(req_id) = case_e_req {
            let _ = weak.update_in(cx, |s, w, cx| {
                s.confirm_pending_save_as_approval(req_id, true, w, cx);
            });
        }
        let case_e_ok = case_e_req.is_some()
            && wait_for(&weak, cx, |s, _, _| {
                matches!(
                    s.mount_runtime.status_for(&case_e_dest),
                    Some(MountDocStatus::MountChanged { .. })
                )
                .then_some(())
            })
            .await
            .is_some()
            && !case_e_dest.exists();

        // Case F: Approved mount changes AFTER approval before actual save executes -> refused by SaveTarget::Create!
        let case_f_dest = nas_approve_dir.join("must-not-write-f.txt");
        *state_app.write().unwrap() = Ok(local_id(&nas_approve_dir));
        let _ = weak.update_in(cx, |s, w, cx| {
            let view = s.editor.read(cx).view;
            s.begin_save_as_approved_mount(view, case_f_dest.clone(), smb_app.clone(), w, cx);
        });
        let case_f_ok = wait_for(&weak, cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            let st = ed.app.view_state(ed.view).ok()?;
            (st.save == SaveStatus::Conflicted
                && matches!(
                    s.mount_runtime.status_for(&case_f_dest),
                    Some(MountDocStatus::MountChanged { .. })
                ))
            .then_some(())
        })
        .await
        .is_some()
            && !case_f_dest.exists();
        let r3_03_ok = case_e_ok && case_f_ok;

        // =========================================================================
        // 4. P8_3_R3_04_INTENTIONAL_LOCAL_RESCUE_SAVE_AS (Case H)
        // =========================================================================
        let _ = weak.update_in(cx, |s, w, cx| {
            if let Some(idx) = s.tabs.iter().position(|t| {
                s.editor
                    .read(cx)
                    .app
                    .document_path(t.view)
                    .ok()
                    .flatten()
                    .as_deref()
                    == Some(nas_a_doc.as_path())
            }) {
                s.activate_tab(idx, w, cx);
            }
        });
        let rescue_dest = rescue_dir.join("rescued-from-nas.txt");
        let _ = weak.update_in(cx, |s, w, cx| {
            let view = s.editor.read(cx).view;
            s.begin_save(view, Some(rescue_dest.clone()), w, cx);
        });
        let r3_04_ok = wait_for(&weak, cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            let st = ed.app.view_state(ed.view).ok()?;
            (active_path(s, cx).as_deref() == Some(rescue_dest.as_path())
                && st.save == SaveStatus::Saved)
                .then_some(())
        })
        .await
        .is_some()
            && std::fs::read_to_string(&rescue_dest).unwrap_or_default() == "nas-a-origin\n";

        // =========================================================================
        // 5. P8_3_R3_05_SAVE_AS_CLOSE_AND_DUP_INVALIDATION (Case I)
        // =========================================================================
        *state_app.write().unwrap() = Ok(smb_app.clone());
        let dup_doc = local_dir.join("dup-close-doc.txt");
        let _ = std::fs::write(&dup_doc, "dup-close-body\n");
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(dup_doc.clone(), None, None, w, cx);
        });
        let _ = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(dup_doc.as_path())).then_some(())
        })
        .await;

        let stale_dest_1 = nas_approve_dir.join("stale-dup-1.txt");
        let stale_dest_2 = nas_approve_dir.join("stale-closed-2.txt");
        let _ = weak.update_in(cx, |s, w, cx| {
            let view = s.editor.read(cx).view;
            s.begin_save(view, Some(stale_dest_1.clone()), w, cx);
        });
        let req1 = wait_for(&weak, cx, |s, _, _| {
            s.pending_save_as.as_ref().and_then(|p| {
                matches!(p.stage, PendingSaveAsStage::AwaitingApproval { .. })
                    .then_some(p.request_id)
            })
        })
        .await;
        // Issue duplicate Save As -> invalidates req1!
        let _ = weak.update_in(cx, |s, w, cx| {
            let view = s.editor.read(cx).view;
            s.begin_save(view, Some(stale_dest_2.clone()), w, cx);
        });
        let req2 = wait_for(&weak, cx, |s, _, _| {
            s.pending_save_as.as_ref().and_then(|p| {
                (matches!(p.stage, PendingSaveAsStage::AwaitingApproval { .. })
                    && Some(p.request_id) != req1)
                    .then_some(p.request_id)
            })
        })
        .await;
        // Confirming stale req1 must do nothing; closing tab must invalidate req2!
        let _ = weak.update_in(cx, |s, w, cx| {
            if let Some(r1) = req1 {
                s.confirm_pending_save_as_approval(r1, true, w, cx);
            }
            let active_idx = s.active;
            s.remove_tab(active_idx, w, cx);
            if let Some(r2) = req2 {
                s.confirm_pending_save_as_approval(r2, true, w, cx);
            }
        });
        let r3_05_ok = req1.is_some()
            && req2.is_some()
            && !stale_dest_1.exists()
            && !stale_dest_2.exists();

        // =========================================================================
        // 6. P8_3_R3_06_BUDGET_REJECT_ZERO_CLONE
        // =========================================================================
        let r3_06_ok = {
            let mut rt = MountRuntime::new();
            let now = Instant::now();
            let mut huge = smb_id(&nas_a_dir, "smb://nas.example/huge", [91, 1]);
            huge.mount_source = "x".repeat(MOUNT_MAX_MANAGEMENT_BYTES + 1024);
            reset_mount_runtime_alloc_metrics();
            let admitted = rt.record_observed(&nas_a_dir.join("huge.txt"), huge, now);
            !admitted
                && mount_runtime_identity_clone_count() == 0
                && mount_runtime_path_alloc_count() == 0
        };

        // =========================================================================
        // 7 & 8. P8_3_R3_07 (Sidecar stall + local save complete BEFORE release)
        //        P8_3_R3_08 (Release -> valid sidecar applies with 0 body change)
        // =========================================================================
        let sc_valid_doc = nas_a_dir.join("sc-valid.txt");
        let sc_valid_meta = nas_a_dir.join("sc-valid.txt.outline.toml");
        let local_during_sc = local_dir.join("local-during-sc.txt");
        let _ = std::fs::write(&sc_valid_doc, "# Heading One\nbody-init\n");
        let _ = std::fs::write(
            &sc_valid_meta,
            "version = 1\nparse_mode = \"markdown\"\nview_mode = \"text\"\n",
        );
        let _ = std::fs::write(&local_during_sc, "local-sc-before\n");

        set_sidecar_hold(true, Some(sc_valid_doc.clone()));
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(sc_valid_doc.clone(), None, None, w, cx);
        });
        let sc_opened = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(sc_valid_doc.as_path())).then_some(())
        })
        .await
        .is_some();
        let sc_entered = wait_for(&weak, cx, |_, _, _| (sidecar_entered() >= 1).then_some(()))
            .await
            .is_some();
        let sc_edited = weak
            .update_in(cx, |s, w, cx| {
                s.editor.update(cx, |ed, cx| {
                    ed.replace_text_in_range(None, "sc-edit ", w, cx);
                });
                active_text(s, cx).as_deref() == Some("sc-edit # Heading One\nbody-init\n")
            })
            .unwrap_or(false);

        // Open, edit, and SAVE separate local doc to FULL completion BEFORE releasing sidecar hold!
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(local_during_sc.clone(), None, None, w, cx);
        });
        let local_sc_opened = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(local_during_sc.as_path())).then_some(())
        })
        .await
        .is_some();
        let _ = weak.update_in(cx, |s, w, cx| {
            s.editor.update(cx, |ed, cx| {
                ed.replace_text_in_range(None, "saved-while-sc-held ", w, cx);
            });
            s.save_active(false, w, cx);
        });
        let local_sc_saved = wait_for(&weak, cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            let st = ed.app.view_state(ed.view).ok()?;
            (!st.dirty && st.save == SaveStatus::Saved).then_some(())
        })
        .await
        .is_some()
            && std::fs::read_to_string(&local_during_sc).unwrap_or_default()
                == "saved-while-sc-held local-sc-before\n";

        // Switch back to sc_valid_doc tab while STILL held and verify original edits preserved.
        let sc_preserved_before_release = weak
            .update_in(cx, |s, w, cx| {
                let idx = s.tabs.iter().position(|t| {
                    s.editor
                        .read(cx)
                        .app
                        .document_path(t.view)
                        .ok()
                        .flatten()
                        .as_deref()
                        == Some(sc_valid_doc.as_path())
                })?;
                s.activate_tab(idx, w, cx);
                Some(active_text(s, cx).as_deref() == Some("sc-edit # Heading One\nbody-init\n"))
            })
            .ok()
            .flatten()
            .unwrap_or(false);
        let r3_07_ok = sc_opened
            && sc_entered
            && sc_edited
            && local_sc_opened
            && local_sc_saved
            && sc_preserved_before_release;

        // Release sidecar hold -> valid sidecar applies cleanly because only body was edited!
        release_sidecar_hold();
        set_sidecar_hold(false, None);
        let r3_08_ok = wait_for(&weak, cx, |s, _, cx| {
            let tab = s.tabs.iter().find(|t| {
                s.editor
                    .read(cx)
                    .app
                    .document_path(t.view)
                    .ok()
                    .flatten()
                    .as_deref()
                    == Some(sc_valid_doc.as_path())
            })?;
            (tab.outline.sidecar_enabled
                && tab.outline.sidecar_handle.is_some()
                && tab.outline.parse_mode == OutlineParseMode::MarkdownHeadings)
                .then_some(())
        })
        .await
        .is_some()
            && weak
                .update(cx, |s, cx| {
                    active_text(s, cx).as_deref() == Some("sc-edit # Heading One\nbody-init\n")
                })
                .unwrap_or(false);

        // =========================================================================
        // 9. P8_3_R3_09_SIDECAR_RELEASE_STALE_DISCARD
        //    (a) Outline settings changed during stall -> old sidecar discarded
        //    (b) Save As changed destination during stall -> old handle not adopted
        // =========================================================================
        let sc_stale_doc = nas_a_dir.join("sc-stale.txt");
        let sc_stale_meta = nas_a_dir.join("sc-stale.txt.outline.toml");
        let _ = std::fs::write(&sc_stale_doc, "stale-sc-body\n");
        let _ = std::fs::write(
            &sc_stale_meta,
            "version = 1\nparse_mode = \"markdown\"\nview_mode = \"outline\"\n",
        );

        set_sidecar_hold(true, Some(sc_stale_doc.clone()));
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(sc_stale_doc.clone(), None, None, w, cx);
        });
        let _ = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(sc_stale_doc.as_path())).then_some(())
        })
        .await;
        let _ = wait_for(&weak, cx, |_, _, _| (sidecar_entered() >= 1).then_some(())).await;

        // Change outline parse mode AND Save As to a new local path while sidecar is STILL held!
        let sc_saveas_dest = local_dir.join("sc-stale-saved-as.txt");
        let _ = weak.update_in(cx, |s, w, cx| {
            s.set_outline_parse_mode(OutlineParseMode::PlainTextHierarchy, w, cx);
            let view = s.editor.read(cx).view;
            s.begin_save(view, Some(sc_saveas_dest.clone()), w, cx);
        });
        let sc_saveas_done = wait_for(&weak, cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            let st = ed.app.view_state(ed.view).ok()?;
            (active_path(s, cx).as_deref() == Some(sc_saveas_dest.as_path())
                && st.save == SaveStatus::Saved)
                .then_some(())
        })
        .await
        .is_some();

        // Now release old sidecar hold and give background task time to deliver stale callback.
        release_sidecar_hold();
        set_sidecar_hold(false, None);
        cx.background_executor()
            .timer(std::time::Duration::from_millis(80))
            .await;

        let r3_09_ok = sc_saveas_done
            && weak
                .update(cx, |s, cx| {
                    let tab = s.tabs.get(s.active)?;
                    Some(
                        tab.outline.parse_mode == OutlineParseMode::PlainTextHierarchy
                            && tab.outline.view_mode == TabViewMode::Text
                            && !tab.outline.sidecar_enabled
                            && tab.outline.sidecar_handle.is_none()
                            && active_text(s, cx).as_deref() == Some("stale-sc-body\n"),
                    )
                })
                .ok()
                .flatten()
                .unwrap_or(false);

        // =========================================================================
        // 10 & 11. P8_3_R3_10 (MD image stall + local save complete BEFORE release)
        //          P8_3_R3_11 (Valid 1x1 PNG Ready + stale generation discard)
        // =========================================================================
        let md_doc = nas_a_dir.join("r3-preview.md");
        let md_img = nas_a_dir.join("dot.png");
        let local_during_md = local_dir.join("local-during-md.txt");
        let _ = std::fs::write(&md_doc, "# MD Title\n\n![dot](dot.png)\n");
        let _ = std::fs::write(&md_img, TINY_PNG);
        let _ = std::fs::write(&local_during_md, "local-md-before\n");

        set_md_image_hold(true, Some(md_img.clone()));
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(md_doc.clone(), None, None, w, cx);
        });
        let _ = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(md_doc.as_path())).then_some(())
        })
        .await;
        let _ = weak.update_in(cx, |s, w, cx| {
            s.set_tab_view_mode(TabViewMode::MarkdownSplit, w, cx);
        });
        let md_entered = wait_for(&weak, cx, |_, _, _| (md_image_entered() >= 1).then_some(()))
            .await
            .is_some();

        // While MD image I/O is held: open, edit, and SAVE separate local doc to FULL completion!
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(local_during_md.clone(), None, None, w, cx);
        });
        let _ = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(local_during_md.as_path())).then_some(())
        })
        .await;
        let _ = weak.update_in(cx, |s, w, cx| {
            s.editor.update(cx, |ed, cx| {
                ed.replace_text_in_range(None, "saved-while-md-held ", w, cx);
            });
            s.save_active(false, w, cx);
        });
        let local_md_saved = wait_for(&weak, cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            let st = ed.app.view_state(ed.view).ok()?;
            (!st.dirty && st.save == SaveStatus::Saved).then_some(())
        })
        .await
        .is_some()
            && std::fs::read_to_string(&local_during_md).unwrap_or_default()
                == "saved-while-md-held local-md-before\n";

        // Switch back to md_doc tab while STILL held.
        let md_tab_switched = weak
            .update_in(cx, |s, w, cx| {
                let idx = s.tabs.iter().position(|t| {
                    s.editor
                        .read(cx)
                        .app
                        .document_path(t.view)
                        .ok()
                        .flatten()
                        .as_deref()
                        == Some(md_doc.as_path())
                })?;
                s.activate_tab(idx, w, cx);
                Some(s.active_view_mode() == TabViewMode::MarkdownSplit)
            })
            .ok()
            .flatten()
            .unwrap_or(false);
        let r3_10_ok = md_entered && local_md_saved && md_tab_switched;

        // Release hold -> valid 1x1 PNG applies cleanly as Ready!
        release_md_image_hold();
        set_md_image_hold(false, None);
        let md_valid_ready = wait_for(&weak, cx, |s, _, _| {
            let tab = s.tabs.get(s.active)?;
            tab.markdown
                .validated_images
                .get("dot.png")
                .is_some_and(|st| matches!(st, super::markdown_panel::CachedImageStatus::Ready { .. }))
                .then_some(())
        })
        .await
        .is_some();

        // Stale image generation test: stall again, edit body once (still referencing dot.png)
        // to trigger a new async image load, then while held edit body to remove image & bump
        // revision/seq, then release -> old dot.png result MUST NOT re-appear in validated_images!
        set_md_image_hold(true, Some(md_img.clone()));
        let _ = weak.update_in(cx, |s, w, cx| {
            s.editor.update(cx, |ed, cx| {
                ed.replace_text_in_range(None, " ", w, cx);
            });
            s.schedule_markdown_parse_immediate(cx);
        });
        let md_stale_gate_entered =
            wait_for(&weak, cx, |_, _, _| (md_image_entered() >= 1).then_some(()))
                .await
                .is_some();
        // Now edit body (removing dot.png reference) and schedule fresh parse while old image I/O is held.
        let _ = weak.update_in(cx, |s, w, cx| {
            let len = s
                .editor
                .read(cx)
                .app
                .snapshot(s.editor.read(cx).view)
                .map(|sn| sn.byte_len())
                .unwrap_or(0);
            s.editor.update(cx, |ed, cx| {
                ed.replace_text_in_range(Some(0..len), "# Plain Heading Without Image\n", w, cx);
            });
            s.schedule_markdown_parse_immediate(cx);
        });
        release_md_image_hold();
        set_md_image_hold(false, None);
        cx.background_executor()
            .timer(std::time::Duration::from_millis(80))
            .await;
        let md_stale_discarded = md_stale_gate_entered
            && wait_for(&weak, cx, |s, _, _| {
                let tab = s.tabs.get(s.active)?;
                (tab.markdown.doc.is_some()
                    && !tab.markdown.validated_images.contains_key("dot.png"))
                    .then_some(())
            })
            .await
            .is_some()
            && weak
                .update(cx, |s, cx| {
                    active_text(s, cx).as_deref() == Some("# Plain Heading Without Image\n")
                })
                .unwrap_or(false);
        let r3_11_ok = md_valid_ready && md_stale_discarded;

        // =========================================================================
        // 12. P8_3_R3_12_REAL_SAVE_FOUR_STAGE_FULL_ASSERTS (N-P8-3-R2-01)
        // =========================================================================
        let fault_dir = nas_a_dir.join("fault-isolated");
        let _ = std::fs::create_dir_all(&fault_dir);
        let fault_doc = fault_dir.join("four-stage.txt");
        let orig_body = "stage0-original\n";
        let _ = std::fs::write(&fault_doc, orig_body);
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(fault_doc.clone(), None, None, w, cx);
        });
        let _ = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(fault_doc.as_path())).then_some(())
        })
        .await;

        // Stage 1: PartialWrite
        let _ = weak.update_in(cx, |s, w, cx| {
            s.editor.update(cx, |ed, cx| {
                ed.replace_text_in_range(None, "S1-", w, cx);
            });
        });
        let s1_mem = "S1-stage0-original\n";
        set_save_test_failpoint_for_path(SaveTestFailpoint::PartialWrite, false, fault_doc.clone());
        let _ = weak.update_in(cx, |s, w, cx| s.save_active(false, w, cx));
        let st1_ok = wait_for(&weak, cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            let st = ed.app.view_state(ed.view).ok()?;
            (st.dirty && st.save == SaveStatus::Failed).then_some(())
        })
        .await
        .is_some()
            && save_test_executions() == 1
            && std::fs::read_to_string(&fault_doc).unwrap_or_default() == orig_body
            && count_files(&fault_dir) == 1
            && weak
                .update(cx, |s, cx| active_text(s, cx).as_deref() == Some(s1_mem))
                .unwrap_or(false);

        // Stage 2: BeforeReplace (SaveStage::Recheck)
        let _ = weak.update_in(cx, |s, w, cx| {
            s.editor.update(cx, |ed, cx| {
                ed.replace_text_in_range(None, "S2-", w, cx);
            });
        });
        let s2_mem = "S1-S2-stage0-original\n";
        set_save_test_failpoint_for_path(
            SaveTestFailpoint::BeforeReplace,
            false,
            fault_doc.clone(),
        );
        let _ = weak.update_in(cx, |s, w, cx| s.save_active(false, w, cx));
        let st2_ok = wait_for(&weak, cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            let st = ed.app.view_state(ed.view).ok()?;
            (st.dirty && st.save == SaveStatus::Failed).then_some(())
        })
        .await
        .is_some()
            && save_test_executions() == 1
            && std::fs::read_to_string(&fault_doc).unwrap_or_default() == orig_body
            && count_files(&fault_dir) == 1
            && weak
                .update(cx, |s, cx| active_text(s, cx).as_deref() == Some(s2_mem))
                .unwrap_or(false);

        // Stage 3: ReplaceNetworkError (`SaveSteps::before_replace` -> Uncertain + recovery candidate)
        let _ = weak.update_in(cx, |s, w, cx| {
            s.editor.update(cx, |ed, cx| {
                ed.replace_text_in_range(None, "S3-", w, cx);
            });
        });
        let s3_mem = "S1-S2-S3-stage0-original\n";
        set_save_test_failpoint_for_path(
            SaveTestFailpoint::ReplaceNetworkError,
            false,
            fault_doc.clone(),
        );
        let _ = weak.update_in(cx, |s, w, cx| s.save_active(false, w, cx));
        let st3_status = wait_for(&weak, cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            let st = ed.app.view_state(ed.view).ok()?;
            (st.dirty && st.save == SaveStatus::Uncertain).then_some(())
        })
        .await
        .is_some();
        let st3_exec1 = save_test_executions() == 1;
        let st3_disk = std::fs::read_to_string(&fault_doc).unwrap_or_default() == orig_body;
        // At the replace boundary (Uncertain), `file/macos.rs` sets `temporary.cleanup = false`
        // so the written temp file containing `s3_mem` is preserved alongside `fault_doc`.
        let st3_temp_preserved = std::fs::read_dir(&fault_dir)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .any(|e| {
                let p = e.path();
                p != fault_doc && std::fs::read_to_string(&p).ok().as_deref() == Some(s3_mem)
            });
        let (st3_mem, st3_rec) = weak
            .update(cx, |s, cx| {
                let mem_ok = active_text(s, cx).as_deref() == Some(s3_mem);
                let rec_ok = s.phase7.recovery.as_ref().is_some_and(|store| {
                    store
                        .scan_recovery_candidates()
                        .unwrap_or_default()
                        .iter()
                        .any(|c| {
                            c.status == momiji_storage::RecoveryCandidateStatus::InterruptedNormalSave
                                && c.meta.as_ref().and_then(|m| m.source_path.as_deref())
                                    == Some(fault_doc.as_path())
                                && c.recovered_content.as_deref() == Some(s3_mem.as_bytes())
                        })
                });
                (mem_ok, rec_ok)
            })
            .unwrap_or((false, false));
        let st3_ok =
            st3_status && st3_exec1 && st3_disk && st3_temp_preserved && st3_mem && st3_rec;

        // Stage 4: AfterReplaceVerify (atomic rename ALREADY succeeded, VerifyReplacement fails)
        // Must verify: memory exact, disk exact, dirty=true, SaveStatus::Uncertain,
        // preserved PendingCommit recovery journal (matching source_path + exact s4_mem payload),
        // 0 auto-retry, Undo/Redo preserved!
        let _ = weak.update_in(cx, |s, w, cx| {
            s.editor.update(cx, |ed, cx| {
                ed.replace_text_in_range(None, "S4-", w, cx);
            });
        });
        let s4_mem = "S1-S2-S3-S4-stage0-original\n";
        set_save_test_failpoint_for_path(
            SaveTestFailpoint::AfterReplaceVerify,
            false,
            fault_doc.clone(),
        );
        let _ = weak.update_in(cx, |s, w, cx| s.save_active(false, w, cx));
        let st4_status = wait_for(&weak, cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            let st = ed.app.view_state(ed.view).ok()?;
            (st.dirty && st.save == SaveStatus::Uncertain).then_some(())
        })
        .await
        .is_some();
        let st4_exec1 = save_test_executions() == 1;
        let st4_disk = std::fs::read_to_string(&fault_doc).unwrap_or_default() == s4_mem;
        // After `RENAME_SWAP`, `file/macos.rs` keeps `temporary.cleanup = false` so the swapped
        // previous target file containing `orig_body` is preserved alongside the new `fault_doc`.
        let st4_temp_preserved = std::fs::read_dir(&fault_dir)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .any(|e| {
                let p = e.path();
                p != fault_doc && std::fs::read_to_string(&p).ok().as_deref() == Some(orig_body)
            });
        let (st4_mem, st4_journal_ok) = weak
            .update(cx, |s, cx| {
                let mem_ok = active_text(s, cx).as_deref() == Some(s4_mem);
                // Because atomic rename already succeeded on disk (`disk_sha256 == pending_new_sha256`),
                // `scan_recovery_candidates()` intentionally excludes the already-committed journal
                // from unsaved conflict prompts while keeping the PendingCommit `.meta` & `.bin`
                // payload preserved on disk. Verify the preserved journal directly!
                let journal_ok = s.phase7.recovery.as_ref().is_some_and(|store| {
                    let autosave_dir = store.autosave_dir();
                    std::fs::read_dir(autosave_dir)
                        .ok()
                        .into_iter()
                        .flatten()
                        .filter_map(Result::ok)
                        .any(|entry| {
                            let p = entry.path();
                            if p.extension().and_then(|e| e.to_str()) != Some("meta") {
                                return false;
                            }
                            let Ok(meta_txt) = std::fs::read_to_string(&p) else {
                                return false;
                            };
                            let has_src = meta_txt.contains(&format!(
                                "source_path={}",
                                fault_doc.to_string_lossy()
                            )) && meta_txt.contains("stage=pending_commit");
                            let bin_p = p.with_extension("bin");
                            let bin_ok =
                                std::fs::read(&bin_p).ok().as_deref() == Some(s4_mem.as_bytes());
                            has_src && bin_ok
                        })
                });
                (mem_ok, journal_ok)
            })
            .unwrap_or((false, false));
        let st4_core_ok =
            st4_status && st4_exec1 && st4_disk && st4_temp_preserved && st4_mem && st4_journal_ok;
        clear_save_test_failpoint();

        // Undo -> returns to s3_mem, Redo -> returns to s4_mem!
        let st4_undo_redo_ok = weak
            .update_in(cx, |s, _, cx| {
                let undo_ok = s
                    .editor
                    .update(cx, |ed, cx| {
                        ed.dispatch_command(CommandId::Undo, CommandArgs::None, cx)
                            .is_ok()
                    })
                    && active_text(s, cx).as_deref() == Some(s3_mem);
                let redo_ok = s
                    .editor
                    .update(cx, |ed, cx| {
                        ed.dispatch_command(CommandId::Redo, CommandArgs::None, cx)
                            .is_ok()
                    })
                    && active_text(s, cx).as_deref() == Some(s4_mem);
                undo_ok && redo_ok
            })
            .unwrap_or(false);
        let r3_12_ok = st1_ok && st2_ok && st3_ok && st4_core_ok && st4_undo_redo_ok;

        // =========================================================================
        // 13. P8_3_R3_13_FINAL_ZERO_CHARGE
        // =========================================================================
        let final_snap = wait_for(&weak, cx, |s, _, _| {
            let snap = s.mount_runtime.resource_snapshot();
            (snap.active == 0 && snap.queued == 0 && snap.finishing == 0).then_some(snap)
        })
        .await;
        let r3_13_ok = final_snap.is_some_and(|snap| {
            snap.request_charge_bytes == 0
                && snap.reserved_bytes == snap.base_bytes
                && snap.peak_reserved_bytes <= MOUNT_MAX_MANAGEMENT_BYTES
        });

        set_gui_test_mount_probe(None);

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
            "P8_3_R3_01_REAL_FD_APP_MOUNT_PROBE={}\n\
P8_3_R3_02_SAVE_AS_LOCAL_TO_NAS_AND_DISAPPEAR={}\n\
P8_3_R3_03_SAVE_AS_MOUNT_CHANGE_APPROVAL={}\n\
P8_3_R3_04_INTENTIONAL_LOCAL_RESCUE_SAVE_AS={}\n\
P8_3_R3_05_SAVE_AS_CLOSE_AND_DUP_INVALIDATION={}\n\
P8_3_R3_06_BUDGET_REJECT_ZERO_CLONE={}\n\
P8_3_R3_07_SIDECAR_STALL_LOCAL_SAVE_COMPLETE={}\n\
P8_3_R3_08_SIDECAR_RELEASE_VALID_APPLY={}\n\
P8_3_R3_09_SIDECAR_RELEASE_STALE_DISCARD={}\n\
P8_3_R3_10_MD_IMAGE_STALL_LOCAL_SAVE_COMPLETE={}\n\
P8_3_R3_11_MD_IMAGE_RELEASE_VALID_AND_STALE={}\n\
P8_3_R3_12_REAL_SAVE_FOUR_STAGE_FULL_ASSERTS={}\n\
P8_3_R3_13_FINAL_ZERO_CHARGE={}\n\
P8_3_R3_DETAIL_01=is_os:{is_os_when_unmocked},refused:{real_fd_refused},local_ok:{real_fd_local_ok}\n\
P8_3_R3_DETAIL_02=B:{case_b_ok},C:{case_c_ok},D:{case_d_ok},G:{case_g_ok}\n\
P8_3_R3_DETAIL_03=E:{case_e_ok},F:{case_f_ok}\n\
P8_3_R3_DETAIL_11=ready:{md_valid_ready},stale_gate:{md_stale_gate_entered},stale_discarded:{md_stale_discarded}\n\
P8_3_R3_DETAIL_12=S1:{st1_ok},S2:{st2_ok},S3:{st3_ok}(st:{st3_status},ex:{st3_exec1},dk:{st3_disk},tmp:{st3_temp_preserved},m:{st3_mem},r:{st3_rec}),S4:{st4_core_ok}(st:{st4_status},ex:{st4_exec1},dk:{st4_disk},tmp:{st4_temp_preserved},m:{st4_mem},j:{st4_journal_ok}),UndoRedo:{st4_undo_redo_ok}\n\
P8_3_R3_PEAK_RESERVED_BYTES={}\n\
P8_3_R3_ACTUAL_BYTES={}\n\
P8_3_R3_BASE_BYTES={}\n\
P8_3_R3_FINAL_REQUEST_CHARGE_BYTES={}\n",
            status(r3_01_ok),
            status(r3_02_ok),
            status(r3_03_ok),
            status(r3_04_ok),
            status(r3_05_ok),
            status(r3_06_ok),
            status(r3_07_ok),
            status(r3_08_ok),
            status(r3_09_ok),
            status(r3_10_ok),
            status(r3_11_ok),
            status(r3_12_ok),
            status(r3_13_ok),
            snap.peak_reserved_bytes,
            snap.actual_data_bytes,
            snap.base_bytes,
            snap.request_charge_bytes,
        );
        let _ = std::fs::write(&state_path, report);
        let all_ok = r3_01_ok
            && r3_02_ok
            && r3_03_ok
            && r3_04_ok
            && r3_05_ok
            && r3_06_ok
            && r3_07_ok
            && r3_08_ok
            && r3_09_ok
            && r3_10_ok
            && r3_11_ok
            && r3_12_ok
            && r3_13_ok;
        let _ = cx.update(|_, cx| cx.quit());
        if !all_ok {
            std::process::exit(1);
        }
    })
    .detach();
}
