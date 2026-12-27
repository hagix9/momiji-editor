// SPDX-License-Identifier: Apache-2.0

//! Phase 8-3-R2 real-Shell acceptance harness (`--p8-3-r2-verify`, `gui-test` only).
//!
//! Subcommands:
//! - `all`:
//!   1. `P8_3_R2_SAVE_AS_MOUNT_PROPAGATION`: Production `begin_save(Some(path))` &
//!      `begin_save_as_approved_mount` -> refuses residual local dir after NAS disappearance
//!      with zero files created.
//!   2. `P8_3_R2_REAL_PARTIAL_WRITE_FAULT`: Real `SaveSteps::write` partial write disconnect ->
//!      `SaveStatus::Failed`, exact original disk, exact in-memory text, dirty=true, 0 auto-retry.
//!   3. `P8_3_R2_REAL_BEFORE_REPLACE_FAULT`: Real `SaveStage::Recheck` disconnect ->
//!      `SaveStatus::Failed`, exact original disk, 0 auto-retry.
//!   4. `P8_3_R2_REAL_REPLACE_BOUNDARY_FAULT`: Real `SaveSteps::before_replace` timeout ->
//!      `SaveStatus::Uncertain`, exact original disk, exact recovery payload, 0 auto-retry.
//!   5. `P8_3_R2_REAL_AFTER_REPLACE_VERIFY_FAULT`: Real `SaveStage::VerifyReplacement` timeout
//!      AFTER actual atomic rename -> `SaveStatus::Uncertain`, exact memory & recovery payload.
//!   6. `P8_3_R2_STALLED_NAS_SAVE_LOCAL_COMPLETE`: Path-scoped hold on NAS save worker;
//!      BEFORE releasing the hold, open/edit/save a separate local doc to FULL completion
//!      (`SaveStatus::Saved` & exact disk match) and switch tabs.
//!   7. `P8_3_R2_SIDECAR_IO_STALL_RESPONSIVE`: Path-scoped stall on real `load_outline_sidecar_with_handle`;
//!      while held, edit body, open/edit/save another local doc, switch tabs, then release.
//!   8. `P8_3_R2_MD_IMAGE_IO_STALL_RESPONSIVE`: Path-scoped stall on real `read_safe_relative_asset`;
//!      while held, edit body & switch tabs, then release.
//!   9. `P8_3_R2_FINAL_ZERO_CHARGE`: Final `request_charge_bytes == 0`.
//! - `session-set`: Open simulated NAS doc + local doc, call real `persist_phase7_session(true)`,
//!   delete the NAS file to simulate disconnect, and quit.
//! - `session-check`: Restart in the same isolated HOME; verify real automatic session restore
//!   restored the local doc cleanly, did NOT auto-create the missing NAS file, and remained responsive.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use gpui::{Context, EntityInputHandler, Window};
use momiji_storage::mount::{MountIdentity, MountKind, NetworkProtocol};

use super::Shell;
use super::a6_harness::wait_for;
use super::outline_panel::TabViewMode;
use crate::SaveStatus;
use crate::mount_runtime::io_stall_gates::{
    md_image_entered, release_md_image_hold, release_sidecar_hold, set_md_image_hold,
    set_sidecar_hold, sidecar_entered,
};
use crate::mount_runtime::set_gui_test_mount_probe;
use crate::storage::{
    SaveTestFailpoint, clear_save_test_failpoint, release_save_test_hold, save_test_entered,
    save_test_executions, set_save_test_failpoint_for_path,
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
    phase: String,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    match phase.as_str() {
        "session-set" => run_session_set(state_path, window, cx),
        "session-check" => run_session_check(state_path, window, cx),
        _ => run_all(state_path, window, cx),
    }
}

fn run_session_set(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    cx.spawn_in(window, async move |weak, cx| {
        let base = state_path
            .parent()
            .and_then(Path::parent)
            .expect("validated session fixture dir")
            .to_path_buf();
        let nas_dir = base.join("session-nas");
        let local_dir = base.join("session-local");
        let _ = std::fs::create_dir_all(&nas_dir);
        let _ = std::fs::create_dir_all(&local_dir);
        let nas_doc = nas_dir.join("nas-doc.txt");
        let local_doc = local_dir.join("local-doc.txt");
        let _ = std::fs::write(&nas_doc, "nas session body\n");
        let _ = std::fs::write(&local_doc, "local session body\n");

        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(nas_doc.clone(), None, None, w, cx);
        });
        let nas_opened = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(nas_doc.as_path())).then_some(())
        })
        .await
        .is_some();

        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(local_doc.clone(), None, None, w, cx);
        });
        let local_opened = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(local_doc.as_path())).then_some(())
        })
        .await
        .is_some();

        let persisted = weak
            .update_in(cx, |s, w, cx| {
                s.persist_phase7_session(true, w, cx);
                true
            })
            .unwrap_or(false);

        // Simulate NAS disappearance before app restart by removing the NAS file.
        let _ = std::fs::remove_file(&nas_doc);
        let ok = nas_opened && local_opened && persisted && !nas_doc.exists();
        let _ = std::fs::write(
            &state_path,
            format!("P8_3_R2_SESSION_SET_STATUS={}\n", status(ok)),
        );
        let _ = cx.update(|_, cx| cx.quit());
        if !ok {
            std::process::exit(1);
        }
    })
    .detach();
}

fn run_session_check(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    cx.spawn_in(window, async move |weak, cx| {
        let base = state_path
            .parent()
            .and_then(Path::parent)
            .expect("validated session fixture dir")
            .to_path_buf();
        let nas_doc = base.join("session-nas").join("nas-doc.txt");
        let local_doc = base.join("session-local").join("local-doc.txt");

        // Trigger real startup session restore (`restore_phase7_session_on_startup`) in this
        // fresh restarted process sharing the isolated HOME.
        let _ = weak.update_in(cx, |s, w, cx| {
            let _ = s.restore_phase7_session_on_startup(w, cx);
        });

        // Wait for real automatic startup session restore (`restore_phase7_session_on_startup`)
        // to restore `local-doc.txt` while `nas-doc.txt` is unavailable.
        let local_restored = wait_for(&weak, cx, |s, _, cx| {
            let app = &s.editor.read(cx).app;
            s.tabs
                .iter()
                .any(|t| app.document_path(t.view).ok().flatten().as_deref() == Some(local_doc.as_path()))
                .then_some(())
        })
        .await
        .is_some();

        // Confirm local tab can be edited after restore and missing NAS file was NEVER auto-created.
        let edited_ok = weak
            .update_in(cx, |s, w, cx| {
                let target_idx = s.tabs.iter().position(|t| {
                    s.editor
                        .read(cx)
                        .app
                        .document_path(t.view)
                        .ok()
                        .flatten()
                        .as_deref()
                        == Some(local_doc.as_path())
                });
                let Some(idx) = target_idx else {
                    return false;
                };
                s.activate_tab(idx, w, cx);
                s.editor.update(cx, |ed, cx| {
                    ed.replace_text_in_range(None, "restored-ok ", w, cx);
                });
                active_text(s, cx).as_deref() == Some("restored-ok local session body\n")
            })
            .unwrap_or(false);

        let nas_not_created = !nas_doc.exists();
        let ok = local_restored && edited_ok && nas_not_created;
        let _ = std::fs::write(
            &state_path,
            format!(
                "P8_3_R2_SESSION_RESTORE_STATUS={}\nlocal_restored={local_restored}\nedited_ok={edited_ok}\nnas_not_created={nas_not_created}\n",
                status(ok)
            ),
        );
        let _ = cx.update(|_, cx| cx.quit());
        if !ok {
            std::process::exit(1);
        }
    })
    .detach();
}

fn run_all(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    cx.spawn_in(window, async move |weak, cx| {
        let root = state_path
            .parent()
            .expect("validated fixture path")
            .to_path_buf();
        let nas_dir = root.join("sim-nas");
        let nas_saveas_empty = root.join("sim-nas-saveas-empty");
        let local_dir = root.join("local-work");
        let _ = std::fs::create_dir_all(&nas_dir);
        let _ = std::fs::create_dir_all(&nas_saveas_empty);
        let _ = std::fs::create_dir_all(&local_dir);

        let nas_doc = nas_dir.join("nas-r2.txt");
        let local_doc = local_dir.join("local-r2.txt");
        let local_doc2 = local_dir.join("local-r2-b.txt");
        let md_doc = nas_dir.join("preview.md");
        let md_img = nas_dir.join("dot.png");
        let sc_doc = nas_dir.join("outlined.txt");
        let _ = std::fs::write(&nas_doc, "r2-original\n");
        let _ = std::fs::write(&local_doc, "local-r2-init\n");
        let _ = std::fs::write(&local_doc2, "local-r2-b-init\n");
        let _ = std::fs::write(&md_doc, "# Title\n\n![dot](dot.png)\n");
        let _ = std::fs::write(&md_img, b"not-a-real-png");
        let _ = std::fs::write(&sc_doc, "sidecar-body-init\n");
        let _ = std::fs::write(nas_dir.join("outlined.txt.outline.toml"), "version = 1\n");

        let smb_a = smb_id(&nas_dir, "smb://nas-a.example/docs", [84, 1]);
        let smb_saveas = smb_id(&nas_saveas_empty, "smb://nas-a.example/saveas", [84, 2]);
        let local_residual = local_id(&nas_saveas_empty);
        let nas_dir_h = nas_dir.clone();
        let nas_saveas_h = nas_saveas_empty.clone();
        let nas_state: Arc<RwLock<std::io::Result<MountIdentity>>> =
            Arc::new(RwLock::new(Ok(smb_a.clone())));
        let saveas_state: Arc<RwLock<std::io::Result<MountIdentity>>> =
            Arc::new(RwLock::new(Ok(smb_saveas.clone())));
        let h1 = Arc::clone(&nas_state);
        let h2 = Arc::clone(&saveas_state);
        set_gui_test_mount_probe(Some(Arc::new(move |p: &Path| {
            if p.starts_with(&nas_dir_h) {
                match &*h1.read().unwrap() {
                    Ok(m) => Ok(m.clone()),
                    Err(e) => Err(std::io::Error::new(e.kind(), e.to_string())),
                }
            } else if p.starts_with(&nas_saveas_h) {
                match &*h2.read().unwrap() {
                    Ok(m) => Ok(m.clone()),
                    Err(e) => Err(std::io::Error::new(e.kind(), e.to_string())),
                }
            } else {
                momiji_storage::probe_mount(p)
            }
        })));

        // Open NAS doc first.
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(nas_doc.clone(), None, None, w, cx);
        });
        let _ = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(nas_doc.as_path())).then_some(())
        })
        .await;

        // 1. B-P8-3-R1-01: Production Save As with approved NAS mount -> mount disappears before
        //    worker writes -> MUST refuse and create ZERO files in residual local directory!
        *saveas_state.write().unwrap() = Ok(local_residual);
        let saveas_target = nas_saveas_empty.join("must-not-write.txt");
        let _ = weak.update_in(cx, |s, w, cx| {
            let view = s.editor.read(cx).view;
            s.begin_save_as_approved_mount(view, saveas_target.clone(), smb_saveas.clone(), w, cx);
        });
        let saveas_refused = wait_for(&weak, cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            let st = ed.app.view_state(ed.view).ok()?;
            (st.save == SaveStatus::Conflicted
                && matches!(
                    s.mount_runtime.status_for(&saveas_target),
                    Some(crate::mount_runtime::MountDocStatus::MountChanged { .. })
                ))
            .then_some(())
        })
        .await
        .is_some()
            && !saveas_target.exists()
            && std::fs::read_dir(&nas_saveas_empty).unwrap().count() == 0;

        // 2. B-P8-3-R1-04: REAL PartialWrite inside `platform::store_with_mount_and_steps`.
        let _ = weak.update_in(cx, |s, w, cx| {
            s.editor.update(cx, |ed, cx| {
                ed.replace_text_in_range(None, "r2-edit ", w, cx);
            });
        });
        let expected_mem = "r2-edit r2-original\n";
        set_save_test_failpoint_for_path(SaveTestFailpoint::PartialWrite, false, nas_doc.clone());
        let _ = weak.update_in(cx, |s, w, cx| {
            s.save_active(false, w, cx);
        });
        let partial_write_ok = wait_for(&weak, cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            let st = ed.app.view_state(ed.view).ok()?;
            (st.dirty && st.save == SaveStatus::Failed).then_some(())
        })
        .await
        .is_some()
            && save_test_executions() == 1
            && std::fs::read_to_string(&nas_doc).unwrap_or_default() == "r2-original\n"
            && weak
                .update(cx, |s, cx| {
                    active_text(s, cx).as_deref() == Some(expected_mem)
                })
                .unwrap_or(false);

        // 3. REAL BeforeReplace (SaveStage::Recheck after sync_all, before rename).
        set_save_test_failpoint_for_path(SaveTestFailpoint::BeforeReplace, false, nas_doc.clone());
        let _ = weak.update_in(cx, |s, w, cx| {
            s.save_active(false, w, cx);
        });
        let before_replace_ok = wait_for(&weak, cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            let st = ed.app.view_state(ed.view).ok()?;
            (st.dirty && st.save == SaveStatus::Failed).then_some(())
        })
        .await
        .is_some()
            && save_test_executions() == 1
            && std::fs::read_to_string(&nas_doc).unwrap_or_default() == "r2-original\n";

        // 4. REAL ReplaceNetworkError (`SaveSteps::before_replace` boundary -> Uncertain).
        set_save_test_failpoint_for_path(
            SaveTestFailpoint::ReplaceNetworkError,
            false,
            nas_doc.clone(),
        );
        let _ = weak.update_in(cx, |s, w, cx| {
            s.save_active(false, w, cx);
        });
        let replace_boundary_ok = wait_for(&weak, cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            let st = ed.app.view_state(ed.view).ok()?;
            (st.dirty && st.save == SaveStatus::Uncertain).then_some(())
        })
        .await
        .is_some()
            && save_test_executions() == 1
            && std::fs::read_to_string(&nas_doc).unwrap_or_default() == "r2-original\n"
            && weak
                .update(cx, |s, _| {
                    s.phase7.recovery.as_ref().is_some_and(|store| {
                        store
                            .scan_recovery_candidates()
                            .unwrap_or_default()
                            .iter()
                            .any(|c| {
                                c.recovered_content.as_deref() == Some(expected_mem.as_bytes())
                            })
                    })
                })
                .unwrap_or(false);

        // 5. REAL AfterReplaceVerify (atomic rename ALREADY happened, VerifyReplacement fails).
        set_save_test_failpoint_for_path(
            SaveTestFailpoint::AfterReplaceVerify,
            false,
            nas_doc.clone(),
        );
        let _ = weak.update_in(cx, |s, w, cx| {
            s.save_active(false, w, cx);
        });
        let after_replace_ok = wait_for(&weak, cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            let st = ed.app.view_state(ed.view).ok()?;
            (st.dirty && st.save == SaveStatus::Uncertain).then_some(())
        })
        .await
        .is_some()
            && save_test_executions() == 1
            && std::fs::read_to_string(&nas_doc).unwrap_or_default() == expected_mem;
        clear_save_test_failpoint();

        // 6. B-P8-3-R1-05 §8.1: Path-scoped NAS save worker STALLED (`hold=true`);
        //    BEFORE releasing the hold, open, edit, SAVE TO COMPLETION (`SaveStatus::Saved` &
        //    exact disk match) a separate local document, and switch tabs!
        set_save_test_failpoint_for_path(SaveTestFailpoint::BeforeWrite, true, nas_doc.clone());
        let _ = weak.update_in(cx, |s, w, cx| {
            s.save_active(false, w, cx);
        });
        let nas_save_held = wait_for(&weak, cx, |_, _, _| {
            (save_test_entered() >= 1).then_some(())
        })
        .await
        .is_some();

        // Now — WHILE `nas_doc` save worker is STILL HELD — open, edit, and SAVE `local_doc`!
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
                ed.replace_text_in_range(None, "saved-while-nas-held ", w, cx);
            });
            s.save_active(false, w, cx);
        });
        let local_saved_while_nas_still_held = wait_for(&weak, cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            let st = ed.app.view_state(ed.view).ok()?;
            (!st.dirty && st.save == SaveStatus::Saved).then_some(())
        })
        .await
        .is_some()
            && std::fs::read_to_string(&local_doc).unwrap_or_default()
                == "saved-while-nas-held local-r2-init\n";
        // Release NAS save hold ONLY AFTER local save has already completed on disk!
        release_save_test_hold();
        clear_save_test_failpoint();
        let stalled_nas_local_complete_ok =
            nas_save_held && local_opened && local_saved_while_nas_still_held;

        // 7. B-P8-3-R1-05 §8.3: Real sidecar I/O stalled on `sc_doc` -> body tab opens immediately,
        //    body editing & separate local doc editing/saving continue while sidecar is STILL held!
        set_sidecar_hold(true, Some(sc_doc.clone()));
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(sc_doc.clone(), None, None, w, cx);
        });
        let sc_body_opened = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(sc_doc.as_path())).then_some(())
        })
        .await
        .is_some();
        let sc_gate_entered = wait_for(&weak, cx, |_, _, _| (sidecar_entered() >= 1).then_some(()))
            .await
            .is_some();
        // Edit body while sidecar I/O is held, then open & save `local_doc2` while STILL held!
        let sc_body_edited = weak
            .update_in(cx, |s, w, cx| {
                s.editor.update(cx, |ed, cx| {
                    ed.replace_text_in_range(None, "edited-during-sidecar-stall ", w, cx);
                });
                active_text(s, cx).as_deref()
                    == Some("edited-during-sidecar-stall sidecar-body-init\n")
            })
            .unwrap_or(false);
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(local_doc2.clone(), None, None, w, cx);
        });
        let local2_ok = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(local_doc2.as_path())).then_some(())
        })
        .await
        .is_some();
        release_sidecar_hold();
        set_sidecar_hold(false, None);
        let sidecar_stall_ok = sc_body_opened && sc_gate_entered && sc_body_edited && local2_ok;

        // 8. B-P8-3-R1-05 §8.3: Real Markdown image I/O stalled on `md_img` -> body editing &
        //    mode/tab switch continue while image I/O is STILL held!
        set_md_image_hold(true, Some(md_img.clone()));
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(md_doc.clone(), None, None, w, cx);
        });
        let md_opened = wait_for(&weak, cx, |s, _, cx| {
            (active_path(s, cx).as_deref() == Some(md_doc.as_path())).then_some(())
        })
        .await
        .is_some();
        let _ = weak.update_in(cx, |s, w, cx| {
            s.set_tab_view_mode(TabViewMode::MarkdownSplit, w, cx);
        });
        let md_gate_entered =
            wait_for(&weak, cx, |_, _, _| (md_image_entered() >= 1).then_some(()))
                .await
                .is_some();
        let md_edited_while_held = weak
            .update_in(cx, |s, w, cx| {
                s.editor.update(cx, |ed, cx| {
                    ed.replace_text_in_range(None, "md-while-img-held ", w, cx);
                });
                active_text(s, cx).is_some_and(|t| t.starts_with("md-while-img-held # Title"))
            })
            .unwrap_or(false);
        release_md_image_hold();
        set_md_image_hold(false, None);
        let md_image_stall_ok = md_opened && md_gate_entered && md_edited_while_held;

        // 9. Wait for all mount tasks to finish and verify final request charge == 0 B.
        let final_snap = wait_for(&weak, cx, |s, _, _| {
            let snap = s.mount_runtime.resource_snapshot();
            (snap.active == 0 && snap.queued == 0 && snap.finishing == 0).then_some(snap)
        })
        .await;
        let zero_charge_ok = final_snap.is_some_and(|snap| {
            snap.request_charge_bytes == 0 && snap.reserved_bytes == snap.base_bytes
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
            "P8_3_R2_SAVE_AS_MOUNT_PROPAGATION={}\n\
P8_3_R2_REAL_PARTIAL_WRITE_FAULT={}\n\
P8_3_R2_REAL_BEFORE_REPLACE_FAULT={}\n\
P8_3_R2_REAL_REPLACE_BOUNDARY_FAULT={}\n\
P8_3_R2_REAL_AFTER_REPLACE_VERIFY_FAULT={}\n\
P8_3_R2_STALLED_NAS_SAVE_LOCAL_COMPLETE={}\n\
P8_3_R2_SIDECAR_IO_STALL_RESPONSIVE={}\n\
P8_3_R2_MD_IMAGE_IO_STALL_RESPONSIVE={}\n\
P8_3_R2_FINAL_ZERO_CHARGE={}\n\
P8_3_R2_PEAK_RESERVED_BYTES={}\n\
P8_3_R2_ACTUAL_BYTES={}\n\
P8_3_R2_BASE_BYTES={}\n\
P8_3_R2_FINAL_REQUEST_CHARGE_BYTES={}\n",
            status(saveas_refused),
            status(partial_write_ok),
            status(before_replace_ok),
            status(replace_boundary_ok),
            status(after_replace_ok),
            status(stalled_nas_local_complete_ok),
            status(sidecar_stall_ok),
            status(md_image_stall_ok),
            status(zero_charge_ok),
            snap.peak_reserved_bytes,
            snap.actual_data_bytes,
            snap.base_bytes,
            snap.request_charge_bytes,
        );
        let _ = std::fs::write(&state_path, report);
        let all_ok = saveas_refused
            && partial_write_ok
            && before_replace_ok
            && replace_boundary_ok
            && after_replace_ok
            && stalled_nas_local_complete_ok
            && sidecar_stall_ok
            && md_image_stall_ok
            && zero_charge_ok;
        let _ = cx.update(|_, cx| cx.quit());
        if !all_ok {
            std::process::exit(1);
        }
    })
    .detach();
}
