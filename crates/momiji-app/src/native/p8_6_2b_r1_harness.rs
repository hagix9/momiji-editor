// SPDX-License-Identifier: Apache-2.0

//! Phase 8-6-2B-R1 real-GPUI remediation harness (`--p8-6-2b-r1-verify`, `gui-test` only).
//!
//! Covers the five independent-audit findings with REAL product paths:
//! - R1-B01: deterministic stop gates at five boundaries inside the real save pipeline
//!   (streamed backup, durable PendingCommit, mid temp-file write, after fsync/recheck before
//!   publish, after publish started), verifying timeout, reservation retention, same-destination
//!   refusal, local rescue, real file contents, and recovery journal state.
//! - R1-B03: real network save workers occupy the active + finishing limits while the GUI
//!   completes local tab switch/edit/save/Save As with disk verification.
//! - R1-B04: sidecar save coalescing, stale completion isolation and combined 4 MiB ceiling.
//! - R1-B05: dirty/uncertain quit protection and recovery information preservation.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{Context, Window};
use momiji_storage::mount::{MountIdentity, MountKind, NetworkProtocol};

use super::Shell;
use crate::mount_runtime;
use crate::mount_runtime::io_stall_gates;
use crate::storage::{
    SavePrepGate, SaveStageGate, clear_save_stage_gate, release_save_stage_gate,
    save_stage_gate_entered, set_save_prep_gate, set_save_stage_gate,
};
use crate::{CommandArgs, CommandId, SaveStatus};

fn status(yes: bool) -> &'static str {
    if yes { "PASS" } else { "FAIL" }
}

async fn wait_until(
    cx: &mut gpui::AsyncWindowContext,
    timeout: Duration,
    mut pred: impl FnMut(&mut gpui::AsyncWindowContext) -> bool,
) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if pred(cx) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        cx.background_executor()
            .timer(Duration::from_millis(15))
            .await;
    }
}

fn network_identity(mount_point: &Path) -> MountIdentity {
    MountIdentity::new(
        MountKind::Network(NetworkProtocol::Smb),
        "smbfs",
        mount_point.to_path_buf(),
        "smb://test-nas/share",
        [90, 7],
        0,
    )
}

fn local_identity() -> MountIdentity {
    MountIdentity::new(
        MountKind::Local,
        "apfs",
        PathBuf::from("/"),
        "/dev/disk-test",
        [1, 1],
        0,
    )
}

/// Installs a deterministic mount probe: `net_dir` reports a verified SMB mount,
/// every other path reports local APFS. The actual I/O is local so tests are isolated.
fn install_network_mount_probe(net_dir: PathBuf) {
    let hook: mount_runtime::TestMountProbeFn = Arc::new(move |path: &Path| {
        if path.starts_with(&net_dir) {
            Ok(network_identity(&net_dir))
        } else {
            Ok(local_identity())
        }
    });
    mount_runtime::set_gui_test_mount_probe(Some(hook));
}

fn active_view(shell: &Shell, _cx: &mut Context<Shell>) -> Option<crate::ViewId> {
    shell.tabs.get(shell.active).map(|t| t.view)
}

fn view_save_status(
    shell: &Shell,
    view: crate::ViewId,
    cx: &mut Context<Shell>,
) -> Option<SaveStatus> {
    shell
        .editor
        .read(cx)
        .app
        .view_state(view)
        .ok()
        .map(|s| s.save)
}

fn view_is_dirty(shell: &Shell, view: crate::ViewId, cx: &mut Context<Shell>) -> bool {
    shell
        .editor
        .read(cx)
        .app
        .view_state(view)
        .is_ok_and(|s| s.dirty)
}

fn edit_active(shell: &mut Shell, text: &str, cx: &mut Context<Shell>) -> bool {
    let view = match active_view(shell, cx) {
        Some(v) => v,
        None => return false,
    };
    shell.editor.update(cx, |ed, _| {
        ed.app
            .dispatch(
                view,
                CommandId::ReplaceSelection,
                CommandArgs::Text(text.to_owned()),
            )
            .is_ok()
    })
}

#[derive(Clone, Copy, Debug)]
enum GateSpec {
    Prep(SavePrepGate),
    Stage(SaveStageGate),
}

impl GateSpec {
    fn install(self, target: &Path) {
        match self {
            GateSpec::Prep(g) => set_save_prep_gate(g, true, Some(target.to_path_buf())),
            GateSpec::Stage(g) => set_save_stage_gate(g, true, Some(target.to_path_buf())),
        }
    }
}

#[derive(Default)]
struct B01CaseResult {
    gate_hit: bool,
    timed_out: bool,
    reservation_held: bool,
    same_dest_refused: bool,
    rescue_ok: bool,
    rescue_disk_ok: bool,
    late_completion_isolated: bool,
    no_auto_resave: bool,
    target_content: String,
    pending_commit_present: bool,
    detail: String,
}

/// Runs one real-pipeline stop-boundary case for R1-B01.
async fn b01_case(
    weak: &gpui::WeakEntity<Shell>,
    cx: &mut gpui::AsyncWindowContext,
    net_dir: &Path,
    rescue_dir: &Path,
    tag: &str,
    gate: GateSpec,
) -> B01CaseResult {
    let mut out = B01CaseResult::default();
    let target = net_dir.join(format!("b01_{tag}.txt"));
    let rescue = rescue_dir.join(format!("b01_{tag}_rescue.txt"));
    let _ = std::fs::write(&target, format!("ORIGINAL_{tag}\n"));

    // 1. Open the target; the mocked mount probe classifies it as verified SMB.
    let opened = weak
        .update_in(cx, |shell, w, cx| {
            shell.open_path_in_new_tab(target.clone(), None, None, w, cx);
        })
        .is_ok();
    let ready = opened
        && wait_until(cx, Duration::from_secs(5), |cx| {
            weak.update(cx, |shell, cx| {
                let ed = shell.editor.read(cx);
                ed.app
                    .file_info(ed.view)
                    .ok()
                    .and_then(|i| i.path)
                    .as_deref()
                    == Some(target.as_path())
            })
            .unwrap_or(false)
        })
        .await;
    if !ready {
        out.detail = "open_failed".to_owned();
        return out;
    }

    // 2. Edit and install the stop gate BEFORE starting the real save.
    let edited = weak
        .update_in(cx, |shell, _, cx| {
            edit_active(shell, &format!("[EDIT_{tag}] "), cx)
        })
        .unwrap_or(false);
    let view = weak
        .update_in(cx, |shell, _, cx| active_view(shell, cx))
        .unwrap_or(None);
    let Some(view) = view else {
        out.detail = "no_view".to_owned();
        return out;
    };
    gate.install(&target);
    let started = edited
        && weak
            .update_in(cx, |shell, w, cx| shell.save_active(false, w, cx))
            .is_ok();

    // 3. The real worker must reach the requested stop position.
    out.gate_hit = started
        && wait_until(cx, Duration::from_secs(8), |_| {
            save_stage_gate_entered() >= 1
        })
        .await;

    // 4. Logical timeout: GUI detaches to Uncertain while the worker keeps everything.
    out.timed_out = out.gate_hit
        && wait_until(cx, Duration::from_secs(4), |cx| {
            weak.update(cx, |shell, cx| {
                view_save_status(shell, view, cx) == Some(SaveStatus::Uncertain)
            })
            .unwrap_or(false)
        })
        .await;

    // 5. Reservation (destination + memory) is still held by the stopped worker.
    out.reservation_held = weak
        .update_in(cx, |shell, _, _| {
            shell
                .live_doc_registry
                .try_begin_save_with_identities(None, None, &target, None)
                .is_err()
                && shell.network_body_io.snapshot().reserved_bytes > 0
        })
        .unwrap_or(false);

    // 6. Save B to the SAME destination (and via a lexically equivalent spelling) is refused.
    out.same_dest_refused = weak
        .update_in(cx, |shell, _, cx| {
            let err = shell.editor.update(cx, |ed, _| {
                ed.app
                    .dispatch(view, CommandId::Save, CommandArgs::None)
                    .err()
            });
            let alt = target.parent().unwrap().join(".").join(
                target
                    .file_name()
                    .map(|n| n.to_os_string())
                    .unwrap_or_default(),
            );
            let alt_err = shell
                .live_doc_registry
                .try_begin_save_with_identities(None, None, &alt, None)
                .is_err();
            matches!(err, Some(crate::AppError::CopyCommitInProgress)) && alt_err
        })
        .unwrap_or(false);

    // 7. Local Save As rescue to a different, non-network destination succeeds.
    let rescue_started = weak
        .update_in(cx, |shell, w, cx| {
            shell.begin_save(view, Some(rescue.clone()), w, cx);
        })
        .is_ok();
    out.rescue_ok = rescue_started
        && wait_until(cx, Duration::from_secs(6), |cx| {
            weak.update(cx, |shell, cx| {
                let ed = shell.editor.read(cx);
                ed.app.document_path(view).ok().flatten().as_deref() == Some(rescue.as_path())
                    && view_save_status(shell, view, cx) == Some(SaveStatus::Saved)
                    && !view_is_dirty(shell, view, cx)
            })
            .unwrap_or(false)
        })
        .await;
    // Exact full-content equality, never a substring check.
    let expected_edited = format!("[EDIT_{tag}] ORIGINAL_{tag}\n");
    out.rescue_disk_ok = std::fs::read_to_string(&rescue)
        .map(|s| s == expected_edited)
        .unwrap_or(false);

    // 8. Release the gate; the real worker runs to its natural end.
    release_save_stage_gate();
    let worker_exited = wait_until(cx, Duration::from_secs(10), |cx| {
        weak.update(cx, |shell, cx| {
            shell.network_body_io.snapshot().finishing == 0
                && shell.network_body_io.snapshot().active == 0
                && shell.network_body_io.snapshot().reserved_bytes == 0
                && shell
                    .live_doc_registry
                    .try_begin_save_with_identities(None, None, &target, None)
                    .is_ok()
                && {
                    let ed = shell.editor.read(cx);
                    ed.app.document_path(view).ok().flatten().as_deref() == Some(rescue.as_path())
                        && view_save_status(shell, view, cx) == Some(SaveStatus::Saved)
                }
        })
        .unwrap_or(false)
    })
    .await;
    out.late_completion_isolated = worker_exited;
    out.no_auto_resave = save_stage_gate_entered() == 1;
    out.target_content = std::fs::read_to_string(&target).unwrap_or_default();

    // 9. PendingCommit journal must exist for a save that timed out after creating it
    //    (recovery information is never deleted by a stale completion).
    out.pending_commit_present = weak
        .update_in(cx, |shell, _, cx| {
            let doc_id = shell
                .editor
                .read(cx)
                .app
                .view(view)
                .ok()
                .map(|e| e.document);
            let Some(doc_id) = doc_id else {
                return false;
            };
            let pid = shell.phase7.persistent_doc_id(doc_id);
            let Some(store) = shell.phase7.recovery.as_ref() else {
                return false;
            };
            std::fs::read_dir(store.autosave_dir())
                .map(|entries| {
                    entries.flatten().any(|e| {
                        let name = e.file_name();
                        let name = name.to_string_lossy();
                        name.starts_with(&format!("{pid}.gen")) && name.ends_with(".meta")
                    })
                })
                .unwrap_or(false)
        })
        .unwrap_or(false);

    clear_save_stage_gate();
    out.detail = format!(
        "gate_hit:{},timed_out:{},held:{},save_b_refused:{},rescue:{},rescue_disk:{},late_isolated:{},no_resave:{}",
        out.gate_hit,
        out.timed_out,
        out.reservation_held,
        out.same_dest_refused,
        out.rescue_ok,
        out.rescue_disk_ok,
        out.late_completion_isolated,
        out.no_auto_resave
    );
    out
}

#[derive(Default)]
struct B03Result {
    active_limit_full: bool,
    finishing_limit_full: bool,
    ninth_rejected: bool,
    local_switch: bool,
    local_edit: bool,
    local_save: bool,
    local_disk_ok: bool,
    local_save_as: bool,
    local_save_as_disk_ok: bool,
    second_local_doc: bool,
    recovery_saved: bool,
    workers_released: bool,
    detail: String,
}

async fn open_and_wait(
    weak: &gpui::WeakEntity<Shell>,
    cx: &mut gpui::AsyncWindowContext,
    path: &Path,
) -> Option<crate::ViewId> {
    open_and_wait_timeout(weak, cx, path, Duration::from_secs(5)).await
}

async fn open_and_wait_timeout(
    weak: &gpui::WeakEntity<Shell>,
    cx: &mut gpui::AsyncWindowContext,
    path: &Path,
    timeout: Duration,
) -> Option<crate::ViewId> {
    weak.update_in(cx, |shell, w, cx| {
        shell.open_path_in_new_tab(path.to_path_buf(), None, None, w, cx);
    })
    .ok()?;
    let path = path.to_path_buf();
    let ok = wait_until(cx, timeout, |cx| {
        weak.update(cx, |shell, cx| {
            let ed = shell.editor.read(cx);
            ed.app
                .file_info(ed.view)
                .ok()
                .and_then(|i| i.path)
                .as_deref()
                == Some(path.as_path())
        })
        .unwrap_or(false)
    })
    .await;
    if !ok {
        return None;
    }
    weak.update(cx, |shell, _| shell.tabs.get(shell.active).map(|t| t.view))
        .unwrap_or(None)
}

async fn wait_status(
    weak: &gpui::WeakEntity<Shell>,
    cx: &mut gpui::AsyncWindowContext,
    view: crate::ViewId,
    want: SaveStatus,
    timeout: Duration,
) -> bool {
    wait_until(cx, timeout, |cx| {
        weak.update(cx, |shell, cx| {
            view_save_status(shell, view, cx) == Some(want)
        })
        .unwrap_or(false)
    })
    .await
}

/// R1-B03: real network save workers are stopped until the active limit AND the total
/// (finishing) limit are full; the GUI then completes local tab switch/edit/save/Save As.
async fn b03_scenario(
    weak: &gpui::WeakEntity<Shell>,
    cx: &mut gpui::AsyncWindowContext,
    net_dir: &Path,
    local_dir: &Path,
) -> B03Result {
    let mut out = B03Result::default();
    set_save_stage_gate(SaveStageGate::MidWrite, true, Some(net_dir.to_path_buf()));

    // Open three documents first so the active-limit check is deterministic (no open latency
    // between starting the first two workers and attempting the third).
    let mut views = Vec::new();
    for i in 0..3 {
        let p = net_dir.join(format!("b03_net_{i}.txt"));
        let _ = std::fs::write(&p, format!("ORIGINAL_NET_{i}\n"));
        let Some(view) = open_and_wait(weak, cx, &p).await else {
            out.detail = format!("open_net_{i}_failed");
            clear_save_stage_gate();
            return out;
        };
        views.push(view);
    }
    for &view in views.iter().take(2) {
        let before = save_stage_gate_entered();
        let _ = weak.update_in(cx, |shell, _, cx| {
            shell.editor.update(cx, |ed, _| {
                ed.app
                    .dispatch(
                        view,
                        CommandId::ReplaceSelection,
                        CommandArgs::Text("[NET] ".into()),
                    )
                    .is_ok()
            })
        });
        let _ = weak.update_in(cx, |shell, w, cx| shell.begin_save(view, None, w, cx));
        let hit = wait_until(cx, Duration::from_secs(6), |_| {
            save_stage_gate_entered() > before
        })
        .await;
        out.active_limit_full = hit;
    }
    // A third save while two are active must be rejected by the active limit.
    let third_view = views[2];
    let third_hit_before = save_stage_gate_entered();
    let _ = weak.update_in(cx, |shell, w, cx| shell.begin_save(third_view, None, w, cx));
    out.active_limit_full = out.active_limit_full
        && wait_until(cx, Duration::from_secs(2), |cx| {
            weak.update(cx, |shell, cx| {
                view_save_status(shell, third_view, cx) == Some(SaveStatus::Failed)
                    && shell.network_body_io.snapshot().active == 2
                    && save_stage_gate_entered() == third_hit_before
            })
            .unwrap_or(false)
        })
        .await;
    for view in views.iter().take(2) {
        let _ = wait_status(
            weak,
            cx,
            *view,
            SaveStatus::Uncertain,
            Duration::from_secs(4),
        )
        .await;
    }

    // Fill the total (finishing) capacity with six more real stopped workers.
    for i in 3..9 {
        let p = net_dir.join(format!("b03_net_{i}.txt"));
        let _ = std::fs::write(&p, format!("ORIGINAL_NET_{i}\n"));
        let Some(view) = open_and_wait(weak, cx, &p).await else {
            out.detail = format!("open_net_{i}_failed");
            clear_save_stage_gate();
            return out;
        };
        let before = save_stage_gate_entered();
        let _ = weak.update_in(cx, |shell, _, cx| edit_active(shell, "[NET]", cx));
        let _ = weak.update_in(cx, |shell, w, cx| shell.begin_save(view, None, w, cx));
        let _ = wait_until(cx, Duration::from_secs(6), |_| {
            save_stage_gate_entered() > before
        })
        .await;
        let _ = wait_status(
            weak,
            cx,
            view,
            SaveStatus::Uncertain,
            Duration::from_secs(4),
        )
        .await;
    }
    out.finishing_limit_full = wait_until(cx, Duration::from_secs(2), |cx| {
        weak.update(cx, |shell, _| {
            shell.network_body_io.snapshot().finishing >= 8
        })
        .unwrap_or(false)
    })
    .await;
    // Ninth concurrent worker must be rejected, never queued or spawned.
    let p9 = net_dir.join("b03_net_9.txt");
    let _ = std::fs::write(&p9, "ORIGINAL_NET_9\n");
    let ninth_view = open_and_wait(weak, cx, &p9).await;
    let ninth_before = save_stage_gate_entered();
    let _ = weak.update_in(cx, |shell, _, cx| edit_active(shell, "[NET]", cx));
    let _ = weak.update_in(cx, |shell, w, cx| shell.save_active(false, w, cx));
    out.ninth_rejected = ninth_view.is_some()
        && wait_until(cx, Duration::from_secs(4), |cx| {
            weak.update(cx, |shell, cx| {
                ninth_view.and_then(|v| view_save_status(shell, v, cx)) == Some(SaveStatus::Failed)
                    && save_stage_gate_entered() == ninth_before
            })
            .unwrap_or(false)
        })
        .await;

    // ---- GUI local operations while all network workers stay stopped. ----
    let local_a = local_dir.join("b03_local_a.txt");
    let local_b = local_dir.join("b03_local_b.txt");
    let local_c = local_dir.join("b03_local_c.txt");
    let _ = std::fs::write(&local_a, "LOCAL_A\n");
    let _ = std::fs::write(&local_c, "LOCAL_C\n");
    out.local_switch = open_and_wait(weak, cx, &local_a).await.is_some();
    out.local_edit = weak
        .update_in(cx, |shell, _, cx| edit_active(shell, "[LOCAL_EDIT] ", cx))
        .unwrap_or(false);
    let local_view = weak
        .update_in(cx, |shell, _, _| {
            shell.tabs.get(shell.active).map(|t| t.view)
        })
        .unwrap_or(None);
    if let Some(view) = local_view {
        let _ = weak.update_in(cx, |shell, w, cx| shell.save_active(false, w, cx));
        out.local_save =
            wait_status(weak, cx, view, SaveStatus::Saved, Duration::from_secs(6)).await;
        out.local_disk_ok = std::fs::read_to_string(&local_a)
            .map(|s| s == "[LOCAL_EDIT] LOCAL_A\n")
            .unwrap_or(false);
        let _ = weak.update_in(cx, |shell, w, cx| {
            shell.begin_save(view, Some(local_b.clone()), w, cx);
        });
        out.local_save_as = wait_status(weak, cx, view, SaveStatus::Saved, Duration::from_secs(6))
            .await
            && wait_until(cx, Duration::from_secs(3), |cx| {
                weak.update(cx, |shell, cx| {
                    shell
                        .editor
                        .read(cx)
                        .app
                        .document_path(view)
                        .ok()
                        .flatten()
                        .as_deref()
                        == Some(local_b.as_path())
                })
                .unwrap_or(false)
            })
            .await;
        out.local_save_as_disk_ok = std::fs::read_to_string(&local_b)
            .map(|s| s == "[LOCAL_EDIT] LOCAL_A\n")
            .unwrap_or(false);
    }
    // Another local document: edit and keep dirty, then persist recovery information.
    out.second_local_doc = open_and_wait(weak, cx, &local_c).await.is_some()
        && weak
            .update_in(cx, |shell, _, cx| edit_active(shell, "[SECOND_LOCAL] ", cx))
            .unwrap_or(false);
    let _ = weak.update_in(cx, |shell, w, cx| shell.trigger_private_autosave(w, cx));
    out.recovery_saved = wait_until(cx, Duration::from_secs(5), |cx| {
        weak.update(cx, |shell, _| {
            shell
                .phase7
                .recovery
                .as_ref()
                .map(|store| {
                    std::fs::read_dir(store.autosave_dir())
                        .map(|mut entries| {
                            entries.any(|e| {
                                e.map(|e| e.file_name().to_string_lossy().ends_with(".bin"))
                                    .unwrap_or(false)
                            })
                        })
                        .unwrap_or(false)
                })
                .unwrap_or(false)
        })
        .unwrap_or(false)
    })
    .await;

    // ---- Release every stopped worker and verify all reservations return to zero. ----
    release_save_stage_gate();
    out.workers_released = wait_until(cx, Duration::from_secs(20), |cx| {
        weak.update(cx, |shell, _| {
            let snap = shell.network_body_io.snapshot();
            snap.active == 0 && snap.finishing == 0 && snap.reserved_bytes == 0
        })
        .unwrap_or(false)
    })
    .await;
    out.detail = format!(
        "active_full_and_third_blocked:{},finishing_full:{},ninth_rejected:{},local_switch:{},local_edit:{},local_save:{},local_disk:{},save_as:{},save_as_disk:{},second_doc:{},recovery_saved:{},released:{}",
        out.active_limit_full,
        out.finishing_limit_full,
        out.ninth_rejected,
        out.local_switch,
        out.local_edit,
        out.local_save,
        out.local_disk_ok,
        out.local_save_as,
        out.local_save_as_disk_ok,
        out.second_local_doc,
        out.recovery_saved,
        out.workers_released
    );
    clear_save_stage_gate();
    out
}

#[derive(Default)]
struct B04Result {
    other_local_save_while_stopped: bool,
    coalesce_single_slot: bool,
    latest_not_lost: bool,
    timeout_keeps_reservation: bool,
    combined_ceiling_ok: bool,
    old_completion_isolated: bool,
    closed_tab_isolated: bool,
    stale_never_clobbers: bool,
    debug: String,
    detail: String,
}

fn activate_view(
    weak: &gpui::WeakEntity<Shell>,
    cx: &mut gpui::AsyncWindowContext,
    view: crate::ViewId,
) {
    let _ = weak.update_in(cx, |shell, w, cx| {
        if let Some(idx) = shell.tabs.iter().position(|t| t.view == view) {
            shell.activate_tab(idx, w, cx);
        }
    });
}

fn edit_view(
    weak: &gpui::WeakEntity<Shell>,
    cx: &mut gpui::AsyncWindowContext,
    view: crate::ViewId,
    text: &str,
) {
    let text = text.to_owned();
    let _ = weak.update_in(cx, |shell, _, cx| {
        shell.editor.update(cx, |ed, _| {
            ed.app
                .dispatch(view, CommandId::ReplaceSelection, CommandArgs::Text(text))
                .is_ok()
        })
    });
}

async fn sidecar_idle_await(
    weak: &gpui::WeakEntity<Shell>,
    cx: &mut gpui::AsyncWindowContext,
) -> bool {
    wait_until(cx, Duration::from_secs(20), |cx| {
        weak.update(cx, |shell, _| {
            shell.sidecar_io.snapshot().reserved_bytes == 0
        })
        .unwrap_or(false)
    })
    .await
}

async fn b04_scenario(
    weak: &gpui::WeakEntity<Shell>,
    cx: &mut gpui::AsyncWindowContext,
    local_dir: &Path,
) -> B04Result {
    let mut out = B04Result::default();
    crate::folder_compare_session::save_events::reset();
    super::outline_panel::sidecar_debug::reset();
    let doc = local_dir.join("b04_outline.txt");
    let _ = std::fs::write(&doc, "# B04 First\nbody one\n");
    let Some(view) = open_and_wait(weak, cx, &doc).await else {
        out.detail = "open_failed".to_owned();
        return out;
    };
    let sc_path = match momiji_storage::outline_meta::resolve_sidecar_handle_for_path(None, &doc) {
        Ok(h) => h.path().to_path_buf(),
        Err(_) => {
            out.detail = "sidecar_path_failed".to_owned();
            return out;
        }
    };

    // Establish a valid sidecar + handle through the real save path.
    let _ = weak.update_in(cx, |shell, w, cx| shell.outline_save_sidecar_now(w, cx));
    let baseline = wait_until(cx, Duration::from_secs(5), |_| sc_path.exists()).await
        && wait_until(cx, Duration::from_secs(5), |cx| {
            weak.update(cx, |shell, _| {
                shell
                    .tabs
                    .iter()
                    .find(|t| t.view == view)
                    .is_some_and(|t| !t.outline.sidecar_save_in_flight)
            })
            .unwrap_or(false)
        })
        .await;

    // ---- Items 2/3/8/9/10: coalescing, timeout retention, release chain ----
    io_stall_gates::set_sidecar_hold(true, Some(sc_path.clone()));
    edit_view(weak, cx, view, "[S1] ");
    activate_view(weak, cx, view);
    let _ = weak.update_in(cx, |shell, w, cx| shell.save_active(false, w, cx));
    let stopped = wait_until(cx, Duration::from_secs(5), |_| {
        io_stall_gates::sidecar_entered() >= 1
    })
    .await;
    let first_inflight = weak
        .update(cx, |shell, _| {
            shell
                .tabs
                .iter()
                .find(|t| t.view == view)
                .is_some_and(|t| t.outline.sidecar_save_in_flight)
        })
        .unwrap_or(false);
    // Drive the REAL after-body sidecar entry directly so coalescing is deterministic
    // (no body-save completion timing races).
    let mut coalesce_hints = Vec::new();
    for k in 0..3 {
        edit_view(weak, cx, view, &format!("[C{k}] "));
        let _ = weak.update_in(cx, |shell, w, cx| {
            shell.spawn_async_sidecar_save_after_body(view, &doc, false, false, w, cx)
        });
        let cur_rev = weak
            .update_in(cx, |shell, _, cx| {
                shell
                    .editor
                    .read(cx)
                    .app
                    .snapshot(view)
                    .ok()
                    .map(|s| s.revision().generation())
            })
            .unwrap_or(None);
        let pending_hint = weak
            .update_in(cx, |shell, _, _| {
                shell
                    .tabs
                    .iter()
                    .find(|t| t.view == view)
                    .and_then(|t| t.outline.pending_sidecar_coalesce.as_ref())
                    .map(|(_, m, _)| m.source_revision_hint)
            })
            .unwrap_or(None);
        coalesce_hints.push(pending_hint == cur_rev && pending_hint.is_some());
    }
    let coalesce_after_each = format!("{:?}", coalesce_hints);
    let (coalesce_ok, in_flight) = weak
        .update_in(cx, |shell, _, _| {
            shell
                .tabs
                .iter()
                .find(|t| t.view == view)
                .map(|t| {
                    (
                        t.outline.pending_sidecar_coalesce.is_some(),
                        t.outline.sidecar_save_in_flight,
                    )
                })
                .unwrap_or((false, false))
        })
        .unwrap_or((false, false));
    out.coalesce_single_slot =
        stopped && coalesce_ok && in_flight && coalesce_hints.iter().all(|ok| *ok);
    out.timeout_keeps_reservation = wait_until(cx, Duration::from_secs(4), |cx| {
        weak.update(cx, |shell, _| {
            let snap = shell.sidecar_io.snapshot();
            snap.finishing >= 1 && snap.reserved_bytes > 0
        })
        .unwrap_or(false)
    })
    .await;
    let (mount_reserved, sidecar_reserved) = weak
        .update_in(cx, |shell, _, _| {
            (
                shell.mount_runtime.reserved_bytes(),
                shell.sidecar_io.snapshot().reserved_bytes,
            )
        })
        .unwrap_or((0, 0));
    out.combined_ceiling_ok = mount_reserved <= mount_runtime::MOUNT_MAX_MANAGEMENT_BYTES
        && sidecar_reserved <= mount_runtime::MOUNT_SIDECAR_SUB_BUDGET_BYTES;
    io_stall_gates::release_sidecar_hold();
    let chain_done = sidecar_idle_await(weak, cx).await;
    // After the worker exits, one more real after-body save must process the latest state.
    let current_rev = weak
        .update_in(cx, |shell, _, cx| {
            shell
                .editor
                .read(cx)
                .app
                .snapshot(view)
                .ok()
                .map(|s| s.revision().generation())
        })
        .unwrap_or(None);
    let _ = weak.update_in(cx, |shell, w, cx| {
        shell.spawn_async_sidecar_save_after_body(view, &doc, false, false, w, cx)
    });
    let saved_hint = wait_until(cx, Duration::from_secs(8), |_| {
        std::fs::read_to_string(&sc_path)
            .ok()
            .and_then(|s| {
                s.lines()
                    .find_map(|l| l.strip_prefix("source_revision_hint = "))
                    .and_then(|v| v.trim().parse::<u64>().ok())
            })
            .is_some_and(|h| Some(h) == current_rev)
    })
    .await;
    let notice_after_chain = weak
        .update(cx, |shell, _| shell.notice.as_ref().map(|n| n.to_string()))
        .unwrap_or(None);
    out.latest_not_lost = baseline && chain_done && current_rev.is_some() && saved_hint;

    // ---- Item 1: another local document saves while a sidecar worker is stopped ----
    io_stall_gates::set_sidecar_hold(true, Some(sc_path.clone()));
    edit_view(weak, cx, view, "[S2] ");
    activate_view(weak, cx, view);
    let _ = weak.update_in(cx, |shell, w, cx| shell.save_active(false, w, cx));
    let stopped2 = wait_until(cx, Duration::from_secs(5), |_| {
        io_stall_gates::sidecar_entered() >= 1
    })
    .await;
    let other = local_dir.join("b04_other.txt");
    let _ = std::fs::write(&other, "OTHER\n");
    let other_ok = if let Some(ov) = open_and_wait(weak, cx, &other).await {
        let _ = weak.update_in(cx, |shell, _, cx| edit_active(shell, "[OTHER] ", cx));
        let _ = weak.update_in(cx, |shell, w, cx| shell.save_active(false, w, cx));
        wait_status(weak, cx, ov, SaveStatus::Saved, Duration::from_secs(6)).await
            && std::fs::read_to_string(&other)
                .map(|s| s.contains("[OTHER]"))
                .unwrap_or(false)
    } else {
        false
    };
    out.other_local_save_while_stopped = stopped2 && other_ok;
    io_stall_gates::release_sidecar_hold();
    let _ = sidecar_idle_await(weak, cx).await;

    // ---- Item 4: Save As while a sidecar worker is stopped (dedicated document) ----
    let doc4 = local_dir.join("b04_as_source.txt");
    let _ = std::fs::write(&doc4, "# AS Source\nbody\n");
    let mut old_completion_isolated = false;
    let mut as4_debug = String::new();
    if let Some(view4) = open_and_wait(weak, cx, &doc4).await {
        let sc4 = momiji_storage::outline_meta::resolve_sidecar_handle_for_path(None, &doc4)
            .map(|h| h.path().to_path_buf())
            .unwrap_or_default();
        let _ = weak.update_in(cx, |shell, w, cx| shell.outline_save_sidecar_now(w, cx));
        let ready4 = wait_until(cx, Duration::from_secs(5), |_| sc4.exists()).await
            && wait_until(cx, Duration::from_secs(5), |cx| {
                weak.update(cx, |shell, _| {
                    shell
                        .tabs
                        .iter()
                        .find(|t| t.view == view4)
                        .is_some_and(|t| !t.outline.sidecar_save_in_flight)
                })
                .unwrap_or(false)
            })
            .await;
        let doc4_as = local_dir.join("b04_as_dest.txt");
        io_stall_gates::set_sidecar_hold(true, Some(sc4.clone()));
        edit_view(weak, cx, view4, "[AS4] ");
        activate_view(weak, cx, view4);
        let _ = weak.update_in(cx, |shell, w, cx| shell.save_active(false, w, cx));
        let stopped4 = wait_until(cx, Duration::from_secs(5), |_| {
            io_stall_gates::sidecar_entered() >= 1
        })
        .await;
        let _ = weak.update_in(cx, |shell, w, cx| {
            shell.begin_save(view4, Some(doc4_as.clone()), w, cx);
        });
        let save_as_ok4 = wait_until(cx, Duration::from_secs(6), |cx| {
            weak.update(cx, |shell, cx| {
                shell
                    .editor
                    .read(cx)
                    .app
                    .document_path(view4)
                    .ok()
                    .flatten()
                    .as_deref()
                    == Some(doc4_as.as_path())
                    && view_save_status(shell, view4, cx) == Some(SaveStatus::Saved)
            })
            .unwrap_or(false)
        })
        .await;
        io_stall_gates::release_sidecar_hold();
        let _ = sidecar_idle_await(weak, cx).await;
        let _old_after4 = std::fs::read_to_string(&sc4).unwrap_or_default();
        // The OLD file may legitimately change: the already-started save for the old path
        // finishes. Isolation is judged on the NEW document state invariants instead.
        let _ = weak.update_in(cx, |shell, w, cx| shell.outline_save_sidecar_now(w, cx));
        let sc4_as = momiji_storage::outline_meta::resolve_sidecar_handle_for_path(None, &doc4_as)
            .map(|h| h.path().to_path_buf())
            .unwrap_or_default();
        let new_dest_ok = wait_until(cx, Duration::from_secs(5), |_| sc4_as.exists()).await;
        let new_hint_ok = std::fs::read_to_string(&sc4_as)
            .ok()
            .and_then(|s| {
                s.lines()
                    .find_map(|l| l.strip_prefix("source_revision_hint = "))
                    .and_then(|v| v.trim().parse::<u64>().ok())
            })
            .is_some();
        // Let the GUI process the sidecar completion callback before evaluating invariants.
        cx.background_executor()
            .timer(Duration::from_millis(150))
            .await;
        let state_parts = weak
            .update_in(cx, |shell, _, cx| {
                let ed = shell.editor.read(cx);
                let tab = shell.tabs.iter().find(|t| t.view == view4);
                let path = ed.app.document_path(view4).ok().flatten();
                let inflight = tab.map(|t| t.outline.sidecar_save_in_flight);
                let pending = tab.map(|t| t.outline.pending_sidecar_coalesce.is_some());
                let handle = tab.and_then(|t| {
                    t.outline
                        .sidecar_handle
                        .as_ref()
                        .map(|h| h.path().to_path_buf())
                });
                // `Path::starts_with` is component-wise and a sidecar name
                // ("doc.txt.outline.toml") is not a component prefix of "doc.txt", so compare
                // the containing directory instead.
                let ok = path.as_deref() == Some(doc4_as.as_path())
                    && inflight == Some(false)
                    && handle
                        .as_ref()
                        .is_some_and(|h| h.parent() == doc4_as.parent())
                    && handle.as_ref().is_some_and(|h| {
                        h.file_name()
                            .map(|n| n.to_string_lossy().starts_with("b04_as_dest.txt"))
                            .unwrap_or(false)
                    });
                (
                    ok,
                    format!(
                        "path={:?},inflight={inflight:?},pending={pending:?},handle={handle:?}",
                        path
                    ),
                )
            })
            .unwrap_or((false, String::new()));
        as4_debug = format!(
            "as4:ready={ready4},stopped={stopped4},saved={save_as_ok4},dest={new_dest_ok},state={},hint={new_hint_ok} {}",
            state_parts.0, state_parts.1
        );
        old_completion_isolated =
            ready4 && stopped4 && save_as_ok4 && new_dest_ok && state_parts.0 && new_hint_ok;
    }
    out.old_completion_isolated = old_completion_isolated;

    // ---- Item 5: closing the tab while a sidecar worker is stopped ----
    let close_doc = local_dir.join("b04_close.txt");
    let _ = std::fs::write(&close_doc, "# Close Me\n");
    if let Some(close_view) = open_and_wait(weak, cx, &close_doc).await {
        let _ = weak.update_in(cx, |shell, w, cx| shell.outline_save_sidecar_now(w, cx));
        let close_sc =
            momiji_storage::outline_meta::resolve_sidecar_handle_for_path(None, &close_doc)
                .map(|h| h.path().to_path_buf())
                .unwrap_or_default();
        let _ = wait_until(cx, Duration::from_secs(5), |_| close_sc.exists()).await;
        let _ = wait_until(cx, Duration::from_secs(5), |cx| {
            weak.update(cx, |shell, _| {
                shell
                    .tabs
                    .iter()
                    .find(|t| t.view == close_view)
                    .is_some_and(|t| !t.outline.sidecar_save_in_flight)
            })
            .unwrap_or(false)
        })
        .await;
        io_stall_gates::set_sidecar_hold(true, Some(close_sc));
        edit_view(weak, cx, close_view, "[CLOSE] ");
        activate_view(weak, cx, close_view);
        let _ = weak.update_in(cx, |shell, w, cx| shell.save_active(false, w, cx));
        let stopped4 = wait_until(cx, Duration::from_secs(5), |_| {
            io_stall_gates::sidecar_entered() >= 1
        })
        .await;
        let other_before = std::fs::read_to_string(&other).unwrap_or_default();
        let close_idx = weak
            .update_in(cx, |shell, _, _| {
                shell.tabs.iter().position(|t| t.view == close_view)
            })
            .unwrap_or(None);
        if let Some(ci) = close_idx {
            let _ = weak.update_in(cx, |shell, w, cx| shell.remove_tab(ci, w, cx));
        }
        io_stall_gates::release_sidecar_hold();
        let settled = sidecar_idle_await(weak, cx).await;
        let other_after = std::fs::read_to_string(&other).unwrap_or_default();
        out.closed_tab_isolated = stopped4 && settled && other_before == other_after;
    }

    // ---- Item 7 (underlying strict-save contract without the interactive prompt) ----
    let sc = local_dir.join("b04_strict.txt");
    let _ = std::fs::write(&sc, "MOMIJI_OUTLINE_META_V1\n");
    let mut h = momiji_storage::outline_meta::resolve_sidecar_handle_for_path(None, &sc)
        .expect("strict handle");
    let _ = std::fs::write(h.path(), "EXTERNAL_1\n");
    let first = momiji_storage::outline_meta::save_outline_sidecar_checked(
        &mut h,
        &momiji_storage::outline_meta::OutlineSidecarMeta::default(),
    );
    let conflict1 = matches!(
        first,
        Err(momiji_storage::outline_meta::OutlineMetaError::Save(
            momiji_storage::SaveError::Conflict(_)
        ))
    );
    let mut refreshed = momiji_storage::outline_meta::refresh_outline_sidecar_handle(&sc)
        .expect("refreshed handle");
    let _ = std::fs::write(refreshed.path(), "EXTERNAL_2\n");
    let second = momiji_storage::outline_meta::save_outline_sidecar_checked(
        &mut refreshed,
        &momiji_storage::outline_meta::OutlineSidecarMeta::default(),
    );
    let conflict2 = matches!(
        second,
        Err(momiji_storage::outline_meta::OutlineMetaError::Save(
            momiji_storage::SaveError::Conflict(_)
        ))
    );
    out.stale_never_clobbers = conflict1 && conflict2;

    out.debug = format!(
        "mount_reserved:{mount_reserved},sidecar_reserved:{sidecar_reserved},saved_hint:{saved_hint:?},current_rev:{current_rev:?},chain_done:{chain_done},notice_after_chain:{notice_after_chain:?},first_stopped:{stopped},first_inflight:{first_inflight},entered:{},coalesce_after_each:{coalesce_after_each},sidecar_events:{},events:{:?},{as4_debug}",
        io_stall_gates::sidecar_entered(),
        super::outline_panel::sidecar_debug::snapshot().join(";"),
        crate::folder_compare_session::save_events::snapshot()
            .into_iter()
            .map(|e| {
                let mut parts = e.splitn(3, ' ');
                let verb = parts.next().unwrap_or("");
                let id = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("");
                format!("{verb} {id} {}", path.rsplit('/').next().unwrap_or(""))
            })
            .collect::<Vec<_>>()
    );
    out.detail = format!(
        "{}\nother_local_save_while_stopped:{},coalesce_single_slot:{},latest_not_lost:{},timeout_keeps_reservation:{},combined_ceiling_ok:{},old_completion_isolated:{},closed_tab_isolated:{},stale_never_clobbers:{}",
        out.debug,
        out.other_local_save_while_stopped,
        out.coalesce_single_slot,
        out.latest_not_lost,
        out.timeout_keeps_reservation,
        out.combined_ceiling_ok,
        out.old_completion_isolated,
        out.closed_tab_isolated,
        out.stale_never_clobbers
    );
    io_stall_gates::release_sidecar_hold();
    out
}

pub(super) fn run(
    phase: String,
    state_path: PathBuf,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    match phase.as_str() {
        "quit" => {
            run_quit_phase(state_path, window, cx);
            return;
        }
        "restore" => {
            run_restore_phase(state_path, window, cx);
            return;
        }
        "memory" => {
            run_memory_phase(state_path, window, cx);
            return;
        }
        "quit-clean" => {
            run_quit_clean_phase(state_path, window, cx);
            return;
        }
        "quit-cancel" => {
            run_quit_cancel_phase(state_path, window, cx);
            return;
        }
        "quit-discard" => {
            run_quit_discard_phase(state_path, window, cx);
            return;
        }
        "p811-drafts" => {
            run_p811_drafts_phase(state_path, window, cx);
            return;
        }
        "p101r1-reload" => {
            super::p10_1_r1_harness::run(state_path, window, cx);
            return;
        }
        "p103-recovery" => {
            super::p10_3_harness::run(state_path, window, cx);
            return;
        }
        "p104-startup" => {
            super::p10_4_harness::run(state_path, window, cx);
            return;
        }
        "p104-menu" => {
            super::editor_menu_harness::run(state_path, window, cx);
            return;
        }
        "p101-gates" => {
            super::p10_1_harness::run_gates(state_path, window, cx);
            return;
        }
        step if step.starts_with("p101-step:") => {
            let spec = step["p101-step:".len()..].to_owned();
            super::p10_1_harness::run_step(spec, state_path, window, cx);
            return;
        }
        "p811-toolbar" => {
            run_p811_toolbar_phase(state_path, window, cx);
            return;
        }
        "quit-blocked" => {
            run_quit_blocked_phase(state_path, window, cx);
            return;
        }
        "quit-stopped" => {
            run_quit_stopped_phase(state_path, window, cx);
            return;
        }
        "quit-r5-stopped" => {
            run_quit_r5_stopped_phase(state_path, window, cx);
            return;
        }
        "quit-r5-pending" => {
            run_quit_r5_pending_phase(state_path, window, cx);
            return;
        }
        "quit-r5-afterreplace" => {
            run_quit_r5_afterreplace_phase(state_path, window, cx);
            return;
        }
        "quit-r5-recovery-fail" => {
            run_quit_r5_recovery_fail_phase(state_path, window, cx);
            return;
        }
        "quit-r5-sidecar" => {
            run_quit_r5_sidecar_phase(state_path, window, cx);
            return;
        }
        "quit-r5-mount" => {
            run_quit_r5_mount_phase(state_path, window, cx);
            return;
        }
        "quit-r5-multi" => {
            run_quit_r5_multi_phase(state_path, window, cx);
            return;
        }
        "restore-r5-pending" => {
            run_restore_r5_pending_phase(state_path, window, cx);
            return;
        }
        "restore-r5-afterreplace" => {
            run_restore_r5_afterreplace_phase(state_path, window, cx);
            return;
        }
        "quit-r6-no-store" => {
            run_quit_r6_no_store_phase(state_path, window, cx);
            return;
        }
        "quit-r6-large" => {
            run_quit_r6_large_phase(state_path, window, cx);
            return;
        }
        "restore-r6-large" => {
            run_restore_r6_large_phase(state_path, window, cx);
            return;
        }
        "quit-r6-smb-stop" => {
            run_quit_r6_smb_stop_phase(state_path, window, cx);
            return;
        }
        "quit-r6-smb-src" => {
            run_quit_r6_smb_src_phase(state_path, window, cx);
            return;
        }
        "restore-r6-smb-src" => {
            run_restore_r6_smb_src_phase(state_path, window, cx);
            return;
        }
        "encoding-select-timing" => {
            run_encoding_select_timing_phase(state_path, window, cx);
            return;
        }
        "quit-r6-smb-delay" => {
            run_quit_r6_smb_delay_phase(state_path, window, cx);
            return;
        }
        "quit-r6-smb-reinterpret" => {
            run_quit_r6_smb_reinterpret_phase(state_path, window, cx);
            return;
        }
        "quit-r6-smb-sidecar" => {
            run_quit_r6_smb_sidecar_phase(state_path, window, cx);
            return;
        }
        "quit-r6-same-rev-no-store" => {
            run_quit_r6_same_rev_no_store_phase(state_path, window, cx);
            return;
        }
        "quit-r6-uncertain-same-rev" => {
            run_quit_r6_uncertain_same_rev_phase(state_path, window, cx);
            return;
        }
        "restore-r4" => {
            run_restore_r4_phase(state_path, window, cx);
            return;
        }
        "rss-idle" => {
            // Keeps the real product shell idle so `vmmap` can attribute the base RSS.
            cx.spawn_in(window, async move |weak, cx| {
                cx.background_executor()
                    .timer(Duration::from_secs(15))
                    .await;
                let _ = weak.update_in(cx, |shell, _, cx| {
                    let _ = std::fs::write(
                        &state_path,
                        format!("P8_6_2B_R3B_BASE_RSS_KIB={}\n", current_rss_kib()),
                    );
                    let _ = shell;
                    cx.quit();
                });
            })
            .detach();
            return;
        }
        _ => {}
    }
    run_main(state_path, window, cx)
}

/// R4 E-05: real product quit path (window close / session persistence) with a gui-test-only
/// deterministic answer for the modal confirmation. Any failure exits non-zero.
fn now_unix_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0)
}

fn write_quit_state(path: &Path, body: &str) {
    let _ = std::fs::write(path, body);
}

fn run_quit_clean_phase(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        let doc = work_dir.join("r4_clean.txt");
        let _ = std::fs::write(&doc, "clean\n");
        let Some(_view) = open_and_wait(&weak, cx, &doc).await else {
            write_quit_state(&state_path, "P8_6_2B_R4_QUIT_CLEAN=FAIL open\n");
            let _ = cx.update(|_, cx| cx.quit());
            return;
        };
        let _ = weak.update_in(cx, |shell, _, _| {
            shell.isolated = false;
        });
        write_quit_state(
            &state_path,
            &format!(
                "P8_6_2B_R4_QUIT_CLEAN=REQUESTED\nrequest_unix_ms={}\n",
                now_unix_ms()
            ),
        );
        let _ = weak.update_in(cx, |shell, window, cx| shell.request_quit(window, cx));
        // If the real quit does not close the window, fail deterministically.
        cx.background_executor().timer(Duration::from_secs(4)).await;
        write_quit_state(
            &state_path,
            &format!(
                "P8_6_2B_R4_QUIT_CLEAN=FAIL (window not closed)\nrequest_unix_ms={}\n",
                now_unix_ms()
            ),
        );
        let _ = cx.update(|_, cx| cx.quit());
        std::process::exit(1);
    })
    .detach();
}

fn run_quit_cancel_phase(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        let doc = work_dir.join("r4_cancel.txt");
        let _ = std::fs::write(&doc, "BASE\n");
        let Some(_view) = open_and_wait(&weak, cx, &doc).await else {
            write_quit_state(&state_path, "P8_6_2B_R4_QUIT_CANCEL=FAIL open\n");
            let _ = cx.update(|_, cx| cx.quit());
            return;
        };
        let _ = weak.update_in(cx, |shell, _, cx| {
            shell.isolated = false;
            edit_active(shell, "[CANCEL] ", cx)
        });
        super::set_quit_prompt_answer(Some(0));
        let requested = weak
            .update_in(cx, |shell, window, cx| shell.request_quit(window, cx))
            .is_ok();
        cx.background_executor()
            .timer(Duration::from_millis(500))
            .await;
        let (alive, text, dirty) = weak
            .update_in(cx, |shell, _, cx| {
                let editor = shell.editor.read(cx);
                let view = editor.view;
                let text = editor
                    .app
                    .snapshot(view)
                    .map(|snapshot| snapshot.chunks().collect::<String>())
                    .unwrap_or_default();
                let dirty = editor
                    .app
                    .view_state(view)
                    .map(|state| state.dirty)
                    .unwrap_or(false);
                (true, text, dirty)
            })
            .unwrap_or((false, String::new(), false));
        // Continue editing after cancelling, then finish the test process normally.
        let continued = weak
            .update_in(cx, |shell, _, cx| edit_active(shell, "[AFTER] ", cx))
            .unwrap_or(false);
        super::set_quit_prompt_answer(None);
        let pass = requested && alive && text == "[CANCEL] BASE\n" && dirty && continued;
        write_quit_state(
            &state_path,
            &format!(
                "P8_6_2B_R4_QUIT_CANCEL={} (requested:{requested},alive:{alive},dirty:{dirty},continued:{continued},text_len:{})\n",
                status(pass),
                text.len()
            ),
        );
        let _ = cx.update(|_, cx| cx.quit());
        if !pass {
            std::process::exit(1);
        }
    })
    .detach();
}

fn run_quit_discard_phase(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        let doc = work_dir.join("r4_discard.txt");
        let _ = std::fs::write(&doc, "BASE\n");
        let Some(_view) = open_and_wait(&weak, cx, &doc).await else {
            write_quit_state(&state_path, "P8_6_2B_R4_QUIT_DISCARD=FAIL open\n");
            let _ = cx.update(|_, cx| cx.quit());
            return;
        };
        let _ = weak.update_in(cx, |shell, _, cx| {
            shell.isolated = false;
            edit_active(shell, "[DISCARD] ", cx)
        });
        let _ = weak.update_in(cx, |shell, w, cx| shell.trigger_private_autosave(w, cx));
        let autosaved = wait_until(cx, Duration::from_secs(8), |cx| {
            weak.update(cx, |shell, _| {
                shell
                    .phase7
                    .recovery
                    .as_ref()
                    .map(|store| {
                        std::fs::read_dir(store.autosave_dir())
                            .map(|mut entries| {
                                entries.any(|entry| {
                                    entry
                                        .map(|entry| {
                                            entry.file_name().to_string_lossy().ends_with(".bin")
                                        })
                                        .unwrap_or(false)
                                })
                            })
                            .unwrap_or(false)
                    })
                    .unwrap_or(false)
            })
            .unwrap_or(false)
        })
        .await;
        if !autosaved {
            write_quit_state(
                &state_path,
                "P8_6_2B_R4_QUIT_DISCARD=FAIL (autosave not persisted)\n",
            );
            let _ = cx.update(|_, cx| cx.quit());
            return;
        }
        super::set_quit_prompt_answer(Some(1));
        write_quit_state(
            &state_path,
            &format!(
                "P8_6_2B_R4_QUIT_DISCARD=REQUESTED\nrequest_unix_ms={}\n",
                now_unix_ms()
            ),
        );
        let _ = weak.update_in(cx, |shell, window, cx| shell.request_quit(window, cx));
        cx.background_executor().timer(Duration::from_secs(5)).await;
        write_quit_state(
            &state_path,
            &format!(
                "P8_6_2B_R4_QUIT_DISCARD=FAIL (window not closed)\nrequest_unix_ms={}\n",
                now_unix_ms()
            ),
        );
        let _ = cx.update(|_, cx| cx.quit());
        std::process::exit(1);
    })
    .detach();
}

fn run_quit_blocked_phase(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        let doc = work_dir.join("r4_blocked.txt");
        let _ = std::fs::write(&doc, "BASE\n");
        let Some(view) = open_and_wait(&weak, cx, &doc).await else {
            write_quit_state(&state_path, "P8_6_2B_R4_QUIT_BLOCKED=FAIL open\n");
            let _ = cx.update(|_, cx| cx.quit());
            return;
        };
        let _ = weak.update_in(cx, |shell, _, cx| {
            shell.isolated = false;
            edit_active(shell, "[BLOCKED] ", cx)
        });
        let job = weak
            .update_in(cx, |shell, _, cx| {
                shell.editor.update(cx, |editor, _| {
                    match editor.app.dispatch(
                        view,
                        crate::CommandId::Save,
                        crate::CommandArgs::None,
                    ) {
                        Ok(crate::CommandResult::SaveRequested(job)) => Some(job),
                        _ => None,
                    }
                })
            })
            .ok()
            .flatten();
        let Some(_job) = job else {
            write_quit_state(&state_path, "P8_6_2B_R4_QUIT_BLOCKED=FAIL prepare\n");
            let _ = cx.update(|_, cx| cx.quit());
            return;
        };
        // R5 R4-02: a save-in-progress quit request now offers confirmation instead of a
        // hard block. Answering Cancel must preserve the window and InProgress state.
        super::set_quit_prompt_answer(Some(0));
        let requested = weak
            .update_in(cx, |shell, window, cx| shell.request_quit(window, cx))
            .is_ok();
        cx.background_executor()
            .timer(Duration::from_millis(400))
            .await;
        let (still_open, notice, save_status_text) = weak
            .update_in(cx, |shell, _, cx| {
                let editor = shell.editor.read(cx);
                (
                    !shell.tabs.is_empty(),
                    shell.notice.as_ref().map(|n| n.to_string()).unwrap_or_default(),
                    editor
                        .app
                        .view_state(editor.view)
                        .map(|state| format!("{:?}", state.save))
                        .unwrap_or_default(),
                )
            })
            .unwrap_or((false, String::new(), String::new()));
        super::set_quit_prompt_answer(None);
        let pass = requested
            && still_open
            && (notice.contains("保存") || save_status_text.contains("InProgress"));
        write_quit_state(
            &state_path,
            &format!(
                "P8_6_2B_R4_QUIT_BLOCKED={} (requested:{requested},still_open:{still_open},notice:{notice})\n",
                status(pass)
            ),
        );
        drop(_job);
        let _ = cx.update(|_, cx| cx.quit());
        if !pass {
            std::process::exit(1);
        }
    })
    .detach();
}

fn run_quit_stopped_phase(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    let net_dir = work_dir.join("r4_stopped_network");
    let _ = std::fs::create_dir_all(&net_dir);
    install_network_mount_probe(net_dir.clone());
    mount_runtime::set_network_save_test_timeout(Some(Duration::from_millis(400)));
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        let doc = net_dir.join("r4_stopped.txt");
        let _ = std::fs::write(&doc, "BASE\n");
        let Some(view) = open_and_wait(&weak, cx, &doc).await else {
            write_quit_state(&state_path, "P8_6_2B_R4_QUIT_STOPPED=FAIL open\n");
            let _ = cx.update(|_, cx| cx.quit());
            return;
        };
        let _ = weak.update_in(cx, |shell, _, cx| {
            shell.isolated = false;
            edit_active(shell, "[STOP] ", cx)
        });
        let before = save_stage_gate_entered();
        set_save_stage_gate(SaveStageGate::MidWrite, true, Some(net_dir.clone()));
        let started = weak
            .update_in(cx, |shell, w, cx| shell.begin_save(view, None, w, cx))
            .is_ok();
        let gated = wait_until(cx, Duration::from_secs(8), |_| {
            save_stage_gate_entered() > before
        })
        .await;
        // R5 semantics: the quit request offers confirmation; Cancel preserves state and
        // clears the prompting flag so a later confirmed quit can proceed.
        super::set_quit_prompt_answer(Some(0));
        let blocked = weak
            .update_in(cx, |shell, window, cx| shell.request_quit(window, cx))
            .is_ok();
        cx.background_executor()
            .timer(Duration::from_millis(300))
            .await;
        let still_open = weak
            .update_in(cx, |shell, _, _| !shell.tabs.is_empty())
            .unwrap_or(false);
        release_save_stage_gate();
        cx.background_executor()
            .timer(Duration::from_millis(600))
            .await;
        super::set_quit_prompt_answer(Some(1));
        write_quit_state(
            &state_path,
            &format!(
                "P8_6_2B_R4_QUIT_STOPPED={} (started:{started},gated:{gated},blocked:{blocked},still_open:{still_open})\nrequest_unix_ms={}\n",
                status(started && gated && blocked && still_open),
                now_unix_ms()
            ),
        );
        let _ = weak.update_in(cx, |shell, window, cx| shell.request_quit(window, cx));
        cx.background_executor()
            .timer(Duration::from_secs(5))
            .await;
        write_quit_state(
            &state_path,
            "P8_6_2B_R4_QUIT_STOPPED=FAIL (window not closed)\n",
        );
        let _ = cx.update(|_, cx| cx.quit());
        std::process::exit(1);
    })
    .detach();
}

fn write_r5_quit_requested(path: &Path, tag: &str, extra: &str) {
    let now = now_unix_ms();
    write_quit_state(
        path,
        &format!(
            "P8_6_2B_R5_{tag}=REQUESTED\nrequest_unix_ms={now}\nanswer_unix_ms={now}\n{extra}\n"
        ),
    );
}

async fn fail_if_window_stays(cx: &mut gpui::AsyncWindowContext, state_path: &Path, tag: &str) {
    cx.background_executor().timer(Duration::from_secs(6)).await;
    write_quit_state(
        state_path,
        &format!("P8_6_2B_R5_{tag}=FAIL (window not closed)\n"),
    );
    let _ = cx.update(|_, cx| cx.quit());
    std::process::exit(1);
}

/// R5 Q05/Q06/Q03/Q07: real save worker stopped at MidWrite. A quit request during the save
/// and after logical timeout must offer cancel (state preserved, editing continues) and,
/// on confirmation, exit WITHOUT releasing the stop gate.
fn run_quit_r5_stopped_phase(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    let net_dir = work_dir.join("r5_network");
    let _ = std::fs::create_dir_all(&net_dir);
    install_network_mount_probe(net_dir.clone());
    // Longer logical timeout so the Q05 capture below still observes InProgress.
    mount_runtime::set_network_save_test_timeout(Some(Duration::from_millis(1500)));
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        let doc = net_dir.join("r5_stopped.txt");
        let _ = std::fs::write(&doc, "BASE\n");
        let Some(view) = open_and_wait(&weak, cx, &doc).await else {
            write_quit_state(&state_path, "P8_6_2B_R5_QUIT_STOPPED=FAIL open\n");
            let _ = cx.update(|_, cx| cx.quit());
            return;
        };
        let _ = weak.update_in(cx, |shell, _, cx| {
            shell.isolated = false;
            edit_active(shell, "[R5STOP] ", cx)
        });
        let before = save_stage_gate_entered();
        set_save_stage_gate(SaveStageGate::MidWrite, true, Some(net_dir.clone()));
        let started = weak
            .update_in(cx, |shell, w, cx| shell.begin_save(view, None, w, cx))
            .is_ok();
        let gated = wait_until(cx, Duration::from_secs(8), |_| {
            save_stage_gate_entered() > before
        })
        .await;
        // Q05: quit request while the save is InProgress -> confirmation, cancel preserves.
        super::set_quit_prompt_answer(Some(0));
        let _ = weak.update_in(cx, |shell, window, cx| shell.request_quit(window, cx));
        cx.background_executor()
            .timer(Duration::from_millis(300))
            .await;
        let (open_after_q05, status_q05) = weak
            .update_in(cx, |shell, _, cx| {
                (
                    !shell.tabs.is_empty(),
                    view_save_status(shell, view, cx),
                )
            })
            .unwrap_or((false, None));
        // Logical timeout detaches the GUI save -> Uncertain, worker still gated.
        let uncertain = wait_status(&weak, cx, view, SaveStatus::Uncertain, Duration::from_secs(8))
            .await;
        // Q06: quit request with the stopped worker -> cancel preserves everything.
        super::set_quit_prompt_answer(Some(0));
        let _ = weak.update_in(cx, |shell, window, cx| shell.request_quit(window, cx));
        cx.background_executor()
            .timer(Duration::from_millis(300))
            .await;
        let (open_after_q06, dirty_q06) = weak
            .update_in(cx, |shell, _, cx| {
                (!shell.tabs.is_empty(), view_is_dirty(shell, view, cx))
            })
            .unwrap_or((false, false));
        // Q03: editing continues after cancelling the quit.
        let continued = weak
            .update_in(cx, |shell, _, cx| edit_active(shell, "[MORE] ", cx))
            .unwrap_or(false);
        let pre_pass = started
            && gated
            && status_q05 == Some(SaveStatus::InProgress)
            && open_after_q05
            && open_after_q06
            && dirty_q06
            && continued
            && uncertain;
        if !pre_pass {
            write_quit_state(
                &state_path,
                &format!(
                    "P8_6_2B_R5_QUIT_STOPPED=FAIL (started:{started},gated:{gated},q05_open:{open_after_q05},q05_status:{status_q05:?},uncertain:{uncertain},q06_open:{open_after_q06},q06_dirty:{dirty_q06},continued:{continued})\n"
                ),
            );
            let _ = cx.update(|_, cx| cx.quit());
            std::process::exit(1);
        }
        // Q07: confirmed safe quit while the worker is STILL gated (never released here).
        super::set_quit_prompt_answer(Some(1));
        write_r5_quit_requested(
            &state_path,
            "QUIT_STOPPED",
            &format!("pre_pass=true\nq05_status={status_q05:?}\ngate_released=false"),
        );
        let _ = weak.update_in(cx, |shell, window, cx| shell.request_quit(window, cx));
        fail_if_window_stays(cx, &state_path, "QUIT_STOPPED").await;
    })
    .detach();
}

/// R5 Q08: quit confirmed while stopped AFTER the PendingCommit journal is durable but
/// BEFORE publication. The gate is never released in this phase.
fn run_quit_r5_pending_phase(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    let net_dir = work_dir.join("r5_network");
    let _ = std::fs::create_dir_all(&net_dir);
    install_network_mount_probe(net_dir.clone());
    mount_runtime::set_network_save_test_timeout(Some(Duration::from_millis(400)));
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        let doc = net_dir.join("r5_pending.txt");
        let _ = std::fs::write(&doc, "BASE\n");
        let Some(view) = open_and_wait(&weak, cx, &doc).await else {
            write_quit_state(&state_path, "P8_6_2B_R5_QUIT_PENDING=FAIL open\n");
            let _ = cx.update(|_, cx| cx.quit());
            return;
        };
        let _ = weak.update_in(cx, |shell, _, cx| {
            shell.isolated = false;
            edit_active(shell, "[R5PEND] ", cx)
        });
        let before = save_stage_gate_entered();
        set_save_prep_gate(SavePrepGate::PendingCommit, true, Some(net_dir.clone()));
        let started = weak
            .update_in(cx, |shell, w, cx| shell.begin_save(view, None, w, cx))
            .is_ok();
        let gated = wait_until(cx, Duration::from_secs(8), |_| {
            save_stage_gate_entered() > before
        })
        .await;
        let uncertain = wait_status(&weak, cx, view, SaveStatus::Uncertain, Duration::from_secs(8))
            .await;
        if !(started && gated && uncertain) {
            write_quit_state(
                &state_path,
                &format!(
                    "P8_6_2B_R5_QUIT_PENDING=FAIL (started:{started},gated:{gated},uncertain:{uncertain})\n"
                ),
            );
            let _ = cx.update(|_, cx| cx.quit());
            std::process::exit(1);
        }
        super::set_quit_prompt_answer(Some(1));
        write_r5_quit_requested(&state_path, "QUIT_PENDING", "gate_released=false");
        let _ = weak.update_in(cx, |shell, window, cx| shell.request_quit(window, cx));
        fail_if_window_stays(cx, &state_path, "QUIT_PENDING").await;
    })
    .detach();
}

/// R5 Q09/Q13: quit confirmed after publication started (worker stopped at AfterReplace,
/// outcome uncertain to the GUI). The gate is never released in this phase.
fn run_quit_r5_afterreplace_phase(
    state_path: PathBuf,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    let net_dir = work_dir.join("r5_network");
    let _ = std::fs::create_dir_all(&net_dir);
    install_network_mount_probe(net_dir.clone());
    mount_runtime::set_network_save_test_timeout(Some(Duration::from_millis(400)));
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        let doc = net_dir.join("r5_afterreplace.txt");
        let _ = std::fs::write(&doc, "BASE\n");
        let Some(view) = open_and_wait(&weak, cx, &doc).await else {
            write_quit_state(&state_path, "P8_6_2B_R5_QUIT_AFTERREPLACE=FAIL open\n");
            let _ = cx.update(|_, cx| cx.quit());
            return;
        };
        let _ = weak.update_in(cx, |shell, _, cx| {
            shell.isolated = false;
            edit_active(shell, "[R5PUB] ", cx)
        });
        let before = save_stage_gate_entered();
        set_save_stage_gate(SaveStageGate::AfterReplace, true, Some(net_dir.clone()));
        let started = weak
            .update_in(cx, |shell, w, cx| shell.begin_save(view, None, w, cx))
            .is_ok();
        let gated = wait_until(cx, Duration::from_secs(8), |_| {
            save_stage_gate_entered() > before
        })
        .await;
        let uncertain = wait_status(&weak, cx, view, SaveStatus::Uncertain, Duration::from_secs(8))
            .await;
        if !(started && gated && uncertain) {
            write_quit_state(
                &state_path,
                &format!(
                    "P8_6_2B_R5_QUIT_AFTERREPLACE=FAIL (started:{started},gated:{gated},uncertain:{uncertain})\n"
                ),
            );
            let _ = cx.update(|_, cx| cx.quit());
            std::process::exit(1);
        }
        super::set_quit_prompt_answer(Some(1));
        write_r5_quit_requested(&state_path, "QUIT_AFTERREPLACE", "gate_released=false");
        let _ = weak.update_in(cx, |shell, window, cx| shell.request_quit(window, cx));
        fail_if_window_stays(cx, &state_path, "QUIT_AFTERREPLACE").await;
    })
    .detach();
}

/// R5 Q17: recovery persistence failure on a confirmed quit must refuse to exit.
fn run_quit_r5_recovery_fail_phase(
    state_path: PathBuf,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        let doc = work_dir.join("r5_recovery_fail.txt");
        let _ = std::fs::write(&doc, "BASE\n");
        let Some(view) = open_and_wait(&weak, cx, &doc).await else {
            write_quit_state(&state_path, "P8_6_2B_R5_QUIT_RECOVERY_FAIL=FAIL open\n");
            let _ = cx.update(|_, cx| cx.quit());
            return;
        };
        let _ = weak.update_in(cx, |shell, _, cx| {
            shell.isolated = false;
            edit_active(shell, "[R5FAIL] ", cx)
        });
        super::set_quit_recovery_fail_for_test(true);
        super::set_quit_prompt_answer(Some(1));
        let _ = weak.update_in(cx, |shell, window, cx| shell.request_quit(window, cx));
        cx.background_executor()
            .timer(Duration::from_millis(700))
            .await;
        let (still_open, dirty, notice) = weak
            .update_in(cx, |shell, _, cx| {
                (
                    !shell.tabs.is_empty(),
                    view_is_dirty(shell, view, cx),
                    shell.notice.as_ref().map(|n| n.to_string()).unwrap_or_default(),
                )
            })
            .unwrap_or((false, false, String::new()));
        super::set_quit_recovery_fail_for_test(false);
        super::set_quit_prompt_answer(None);
        let continued = weak
            .update_in(cx, |shell, _, cx| edit_active(shell, "[AFTER] ", cx))
            .unwrap_or(false);
        let pass = still_open && dirty && continued && notice.contains("復旧情報");
        write_quit_state(
            &state_path,
            &format!(
                "P8_6_2B_R5_QUIT_RECOVERY_FAIL={} (still_open:{still_open},dirty:{dirty},continued:{continued},notice:{notice})\n",
                status(pass)
            ),
        );
        let _ = cx.update(|_, cx| cx.quit());
        if !pass {
            std::process::exit(1);
        }
    })
    .detach();
}

/// R5 Q10: confirmed quit while a real outline-sidecar save worker is stopped.
fn run_quit_r5_sidecar_phase(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        let doc = work_dir.join("r5_sidecar.txt");
        let _ = std::fs::write(&doc, "# R5 Title\nbody\n");
        let Some(view) = open_and_wait(&weak, cx, &doc).await else {
            write_quit_state(&state_path, "P8_6_2B_R5_QUIT_SIDECAR=FAIL open\n");
            let _ = cx.update(|_, cx| cx.quit());
            return;
        };
        let sc_path =
            match momiji_storage::outline_meta::resolve_sidecar_handle_for_path(None, &doc) {
                Ok(h) => h.path().to_path_buf(),
                Err(_) => {
                    write_quit_state(&state_path, "P8_6_2B_R5_QUIT_SIDECAR=FAIL sidecar_path\n");
                    let _ = cx.update(|_, cx| cx.quit());
                    return;
                }
            };
        let _ = weak.update_in(cx, |shell, _, _cx| {
            shell.isolated = false;
        });
        let _ = weak.update_in(cx, |shell, w, cx| shell.outline_save_sidecar_now(w, cx));
        let _baseline = wait_until(cx, Duration::from_secs(5), |_| sc_path.exists()).await;
        let _ = wait_until(cx, Duration::from_secs(5), |cx| {
            weak.update(cx, |shell, _| {
                shell
                    .tabs
                    .iter()
                    .find(|t| t.view == view)
                    .is_some_and(|t| !t.outline.sidecar_save_in_flight)
            })
            .unwrap_or(false)
        })
        .await;
        io_stall_gates::set_sidecar_hold(true, Some(sc_path.clone()));
        let _ = weak.update_in(cx, |shell, _, cx| edit_active(shell, "[R5SC] ", cx));
        let _ = weak.update_in(cx, |shell, w, cx| shell.save_active(false, w, cx));
        let saved = wait_status(&weak, cx, view, SaveStatus::Saved, Duration::from_secs(8)).await;
        let stopped = wait_until(cx, Duration::from_secs(8), |_| {
            io_stall_gates::sidecar_entered() >= 1
        })
        .await;
        if !(saved && stopped) {
            write_quit_state(
                &state_path,
                &format!("P8_6_2B_R5_QUIT_SIDECAR=FAIL (saved:{saved},stopped:{stopped})\n"),
            );
            io_stall_gates::release_sidecar_hold();
            let _ = cx.update(|_, cx| cx.quit());
            std::process::exit(1);
        }
        write_r5_quit_requested(&state_path, "QUIT_SIDECAR", "gate_released=false");
        let _ = weak.update_in(cx, |shell, window, cx| shell.request_quit(window, cx));
        fail_if_window_stays(cx, &state_path, "QUIT_SIDECAR").await;
    })
    .detach();
}

/// R5 Q11: confirmed quit while a real mount-probe worker is stopped.
fn run_quit_r5_mount_phase(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    let net_dir = work_dir.join("r5_network");
    let _ = std::fs::create_dir_all(&net_dir);
    install_network_mount_probe(net_dir.clone());
    mount_runtime::set_mount_test_hold(true);
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        let doc = net_dir.join("r5_mount.txt");
        let _ = std::fs::write(&doc, "BASE\n");
        let Some(view) = open_and_wait(&weak, cx, &doc).await else {
            write_quit_state(&state_path, "P8_6_2B_R5_QUIT_MOUNT=FAIL open\n");
            let _ = cx.update(|_, cx| cx.quit());
            return;
        };
        let _ = weak.update_in(cx, |shell, _, _| {
            shell.isolated = false;
        });
        // Drive the real forced-recheck entry point (the same one focus/render polling uses).
        let _ = weak.update_in(cx, |shell, w, cx| {
            let baseline = shell
                .editor
                .read(cx)
                .app
                .document_mount_identity(view)
                .ok()
                .flatten();
            shell.request_mount_probe(doc.clone(), baseline, true, w, cx);
        });
        let stopped = wait_until(cx, Duration::from_secs(8), |_| {
            mount_runtime::mount_test_entered() >= 1
        })
        .await;
        if !stopped {
            write_quit_state(
                &state_path,
                "P8_6_2B_R5_QUIT_MOUNT=FAIL (probe not entered)\n",
            );
            let _ = cx.update(|_, cx| cx.quit());
            std::process::exit(1);
        }
        write_r5_quit_requested(&state_path, "QUIT_MOUNT", "gate_released=false");
        let _ = weak.update_in(cx, |shell, window, cx| shell.request_quit(window, cx));
        fail_if_window_stays(cx, &state_path, "QUIT_MOUNT").await;
    })
    .detach();
}

/// R5 Q12: confirmed quit with mount-probe AND sidecar workers both stopped.
fn run_quit_r5_multi_phase(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    let net_dir = work_dir.join("r5_network");
    let _ = std::fs::create_dir_all(&net_dir);
    install_network_mount_probe(net_dir.clone());
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        let doc = net_dir.join("r5_multi.txt");
        let _ = std::fs::write(&doc, "# Multi\nbody\n");
        let Some(view) = open_and_wait(&weak, cx, &doc).await else {
            write_quit_state(&state_path, "P8_6_2B_R5_QUIT_MULTI=FAIL open\n");
            let _ = cx.update(|_, cx| cx.quit());
            return;
        };
        let _ = weak.update_in(cx, |shell, _, _| {
            shell.isolated = false;
        });
        let sc_path =
            match momiji_storage::outline_meta::resolve_sidecar_handle_for_path(None, &doc) {
                Ok(h) => h.path().to_path_buf(),
                Err(_) => {
                    write_quit_state(&state_path, "P8_6_2B_R5_QUIT_MULTI=FAIL sidecar_path\n");
                    let _ = cx.update(|_, cx| cx.quit());
                    return;
                }
            };
        let _ = weak.update_in(cx, |shell, w, cx| shell.outline_save_sidecar_now(w, cx));
        let _ = wait_until(cx, Duration::from_secs(5), |cx| {
            weak.update(cx, |shell, _| {
                shell
                    .tabs
                    .iter()
                    .find(|t| t.view == view)
                    .is_some_and(|t| !t.outline.sidecar_save_in_flight)
            })
            .unwrap_or(false)
        })
        .await;
        // Stop a mount probe worker (explicit forced recheck through the real path).
        mount_runtime::set_mount_test_hold(true);
        let _ = weak.update_in(cx, |shell, w, cx| {
            let baseline = shell
                .editor
                .read(cx)
                .app
                .document_mount_identity(view)
                .ok()
                .flatten();
            shell.request_mount_probe(doc.clone(), baseline, true, w, cx);
        });
        let mount_stopped = wait_until(cx, Duration::from_secs(8), |_| {
            mount_runtime::mount_test_entered() >= 1
        })
        .await;
        // Stop a sidecar worker behind a real body save.
        io_stall_gates::set_sidecar_hold(true, Some(sc_path.clone()));
        let _ = weak.update_in(cx, |shell, _, cx| edit_active(shell, "[R5MULTI] ", cx));
        let _ = weak.update_in(cx, |shell, w, cx| shell.save_active(false, w, cx));
        let saved = wait_status(&weak, cx, view, SaveStatus::Saved, Duration::from_secs(8)).await;
        let sidecar_stopped = wait_until(cx, Duration::from_secs(8), |_| {
            io_stall_gates::sidecar_entered() >= 1
        })
        .await;
        if !(mount_stopped && saved && sidecar_stopped) {
            write_quit_state(
                &state_path,
                &format!(
                    "P8_6_2B_R5_QUIT_MULTI=FAIL (mount_stopped:{mount_stopped},saved:{saved},sidecar_stopped:{sidecar_stopped})\n"
                ),
            );
            let _ = cx.update(|_, cx| cx.quit());
            std::process::exit(1);
        }
        write_r5_quit_requested(&state_path, "QUIT_MULTI", "gate_released=false");
        let _ = weak.update_in(cx, |shell, window, cx| shell.request_quit(window, cx));
        fail_if_window_stays(cx, &state_path, "QUIT_MULTI").await;
    })
    .detach();
}

/// R5 Q14/Q15/Q16 (Q08 follow-up, fresh process): the preserved PendingCommit must be
/// re-judged as InterruptedNormalSave with the edited text intact, and restarting must not
/// overwrite the (unchanged) destination or retry anything without user action.
fn run_restore_r5_pending_phase(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(300))
            .await;
        let doc = work_dir.join("r5_network").join("r5_pending.txt");
        let disk = std::fs::read(&doc).unwrap_or_default();
        let result = weak
            .update_in(cx, |shell, _, _| {
                shell
                    .phase7
                    .recovery
                    .as_ref()
                    .and_then(|store| store.scan_recovery_candidates().ok())
                    .map(|candidates| {
                        let pending_exact = candidates.iter().any(|c| {
                            c.status
                                == momiji_storage::RecoveryCandidateStatus::InterruptedNormalSave
                                && c.recovered_content.as_deref()
                                    == Some(b"[R5PEND] BASE\n".as_slice())
                        });
                        (pending_exact, candidates.len())
                    })
            })
            .unwrap_or(None);
        let (pending_exact, candidate_count) = result.unwrap_or((false, 0));
        let disk_unchanged = disk == b"BASE\n";
        let pass = pending_exact && disk_unchanged;
        write_quit_state(
            &state_path,
            &format!(
                "P8_6_2B_R5_RESTORE_PENDING={} (pending_exact:{pending_exact},disk_unchanged:{disk_unchanged},candidates:{candidate_count})\n",
                status(pass)
            ),
        );
        let _ = cx.update(|_, cx| cx.quit());
        if !pass {
            std::process::exit(1);
        }
    })
    .detach();
}

/// R5 Q14/Q15/Q16 (Q09 follow-up, fresh process): publication had already completed, so there
/// must be no unresolved InterruptedNormalSave for the document, the destination must match
/// the published bytes exactly, and any quit-time draft must agree with the disk bytes.
fn run_restore_r5_afterreplace_phase(
    state_path: PathBuf,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(300))
            .await;
        let doc = work_dir.join("r5_network").join("r5_afterreplace.txt");
        let disk = std::fs::read(&doc).unwrap_or_default();
        let disk_exact = disk == b"[R5PUB] BASE\n";
        let result = weak
            .update_in(cx, |shell, _, _| {
                shell
                    .phase7
                    .recovery
                    .as_ref()
                    .and_then(|store| store.scan_recovery_candidates().ok())
                    .map(|candidates| {
                        let interrupted = candidates
                            .iter()
                            .filter(|c| {
                                c.status
                                    == momiji_storage::RecoveryCandidateStatus::InterruptedNormalSave
                            })
                            .count();
                        let draft_agrees = candidates.iter().any(|c| {
                            c.recovered_content.as_deref() == Some(disk.as_slice())
                        });
                        (interrupted, draft_agrees, candidates.len())
                    })
            })
            .unwrap_or(None);
        let (interrupted, draft_agrees, candidate_count) = result.unwrap_or((usize::MAX, false, 0));
        let pass = disk_exact && interrupted == 0 && draft_agrees;
        write_quit_state(
            &state_path,
            &format!(
                "P8_6_2B_R5_RESTORE_AFTERREPLACE={} (disk_exact:{disk_exact},interrupted:{interrupted},draft_agrees:{draft_agrees},candidates:{candidate_count})\n",
                status(pass)
            ),
        );
        let _ = cx.update(|_, cx| cx.quit());
        if !pass {
            std::process::exit(1);
        }
    })
    .detach();
}

/// R6 R5-01: confirmed quit with dirty documents must fail closed when the recovery
/// store is unavailable / instance lock not held (production contract; isolated fixture
/// mode remains exempt by design). After refusal, editing and local Save As must work.
fn run_quit_r6_no_store_phase(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        let doc = work_dir.join("r6_no_store.txt");
        let _ = std::fs::write(&doc, "BASE\n");
        let Some(view) = open_and_wait(&weak, cx, &doc).await else {
            write_quit_state(&state_path, "P8_6_2B_R6_QUIT_NO_STORE=FAIL open\n");
            let _ = cx.update(|_, cx| cx.quit());
            return;
        };
        let _ = weak.update_in(cx, |shell, _, cx| {
            shell.isolated = false;
            edit_active(shell, "[R6NS] ", cx)
        });
        // Simulate store-init failure / lock loss: no store, lock not acquired.
        let saved_store = weak
            .update_in(cx, |shell, _, _| {
                let store = shell.phase7.recovery.take();
                let lock = shell.phase7.lock_acquired;
                shell.phase7.lock_acquired = false;
                (store, lock)
            })
            .unwrap_or((None, true));
        super::set_quit_prompt_answer(Some(1));
        let _ = weak.update_in(cx, |shell, window, cx| shell.request_quit(window, cx));
        cx.background_executor()
            .timer(Duration::from_millis(700))
            .await;
        let (still_open, dirty, notice) = weak
            .update_in(cx, |shell, _, cx| {
                (
                    !shell.tabs.is_empty(),
                    view_is_dirty(shell, view, cx),
                    shell.notice.as_ref().map(|n| n.to_string()).unwrap_or_default(),
                )
            })
            .unwrap_or((false, false, String::new()));
        // Editing continues after refusal.
        let continued = weak
            .update_in(cx, |shell, _, cx| edit_active(shell, "[AFTER] ", cx))
            .unwrap_or(false);
        // While the store is unavailable, a journaled save cannot complete (existing
        // fail-closed design: original/dirty preserved). After the store is restored
        // (equivalent to relaunching with successful initialization), local rescue works.
        let rescue = work_dir.join("r6_no_store_rescue.txt");
        let _ = weak.update_in(cx, |shell, w, cx| {
            shell.begin_save(view, Some(rescue.clone()), w, cx);
        });
        cx.background_executor()
            .timer(Duration::from_millis(1500))
            .await;
        let blocked_without_store = !rescue.exists();
        let _ = weak.update_in(cx, |shell, _, _| {
            shell.phase7.recovery = saved_store.0;
            shell.phase7.lock_acquired = saved_store.1;
        });
        let _ = weak.update_in(cx, |shell, w, cx| {
            shell.begin_save(view, Some(rescue.clone()), w, cx);
        });
        let rescued = wait_status(&weak, cx, view, SaveStatus::Saved, Duration::from_secs(8)).await
            && std::fs::read_to_string(&rescue).map(|s| s == "[R6NS] [AFTER] BASE\n").unwrap_or(false);
        super::set_quit_prompt_answer(None);
        let refused = still_open && notice.contains("復旧");
        let pass = refused && dirty && continued && blocked_without_store && rescued;
        write_quit_state(
            &state_path,
            &format!(
                "P8_6_2B_R6_QUIT_NO_STORE={} (refused:{refused},dirty:{dirty},continued:{continued},blocked_without_store:{blocked_without_store},rescued:{rescued},notice:{notice})\n",
                status(pass)
            ),
        );
        let _ = cx.update(|_, cx| cx.quit());
        if !pass {
            std::process::exit(1);
        }
    })
    .detach();
}

/// R6 R5-02: large-document (64 MiB physical Shift_JIS) stopped-worker quit. Records RSS
/// before the confirmed quit; the new streaming quit-time autosave must not materialize a
/// document-sized Vec. The external runner also captures child ru_maxrss.
fn run_quit_r6_large_phase(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    let net_dir = work_dir.join("r5_network");
    let _ = std::fs::create_dir_all(&net_dir);
    install_network_mount_probe(net_dir.clone());
    // 6s logical timeout: the 64 MiB journal stage alone takes ~1s, so a 400ms timeout
    // would cancel before the write gate is even reached.
    mount_runtime::set_network_save_test_timeout(Some(Duration::from_millis(6000)));
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        let doc = net_dir.join("r6_large.txt");
        // Copy the shared 64 MiB fixture (any encoding, via env) into the network-mock dir.
        let src = std::env::var("MOMIJI_R6_LARGE_FIXTURE")
            .or_else(|_| std::env::var("MOMIJI_R6_SJIS_FIXTURE"))
            .unwrap_or_default();
        let large_encoding_tag = std::env::var("MOMIJI_R6_LARGE_ENCODING").unwrap_or_default();
        if std::fs::copy(&src, &doc).is_err() {
            write_quit_state(&state_path, "P8_6_2B_R6_QUIT_LARGE=FAIL fixture_copy\n");
            let _ = cx.update(|_, cx| cx.quit());
            return;
        }
        let Some(view) = open_and_wait_timeout(&weak, cx, &doc, Duration::from_secs(60)).await else {
            write_quit_state(&state_path, "P8_6_2B_R6_QUIT_LARGE=FAIL open\n");
            let _ = cx.update(|_, cx| cx.quit());
            return;
        };
        // Auto-detection may leave the document read-only pending selection; reinterpret
        // explicitly with the env-selected encoding through the production path.
        {
            let captured = weak
                .update_in(cx, |shell, _, cx| {
                    let ed = shell.editor.read(cx);
                    (
                        ed.app.document_loaded_file(view).ok().flatten(),
                        ed.app.view_state(view).ok().map(|s| s.revision),
                    )
                })
                .unwrap_or((None, None));
            let reinterpret_encoding = match large_encoding_tag.as_str() {
                "Utf16Le" | "utf16le" => momiji_storage::Encoding::Utf16Le,
                "Utf16Be" | "utf16be" => momiji_storage::Encoding::Utf16Be,
                "ShiftJis" | "sjis" | "shift_jis" => momiji_storage::Encoding::ShiftJis,
                "Cp932" | "cp932" => momiji_storage::Encoding::Cp932,
                "EucJp" | "eucjp" | "euc_jp" => momiji_storage::Encoding::EucJp,
                "Iso2022Jp" | "iso2022jp" | "iso_2022_jp" | "iso2022_jp" => {
                    momiji_storage::Encoding::Iso2022Jp
                }
                "Ascii" | "ascii" => momiji_storage::Encoding::Ascii,
                "Utf8Bom" | "utf8bom" => momiji_storage::Encoding::Utf8Bom,
                _ => momiji_storage::Encoding::Utf8,
            };
            if let (Some(file), Some(expected)) = captured {
                let background = cx.background_executor().clone();
                let loaded = background
                    .spawn(async move {
                        crate::OpenDocument::reinterpret_from(&file, Some(reinterpret_encoding))
                    })
                    .await;
                if let Ok(loaded_doc) = loaded {
                    let _ = weak.update_in(cx, |shell, _, cx| {
                        let _ = shell.editor.update(cx, |ed, _| {
                            ed.app.reload_opened(view, expected, loaded_doc)
                        });
                    });
                }
            }
        }
        let _ = weak.update_in(cx, |shell, _, cx| {
            shell.isolated = false;
            edit_active(shell, "[R6LARGE] ", cx)
        });
        let before = save_stage_gate_entered();
        set_save_stage_gate(SaveStageGate::MidWrite, true, Some(net_dir.clone()));
        let started = weak
            .update_in(cx, |shell, w, cx| shell.begin_save(view, None, w, cx))
            .is_ok();
        let gated = wait_until(cx, Duration::from_secs(20), |_| {
            save_stage_gate_entered() > before
        })
        .await;
        let uncertain = wait_status(&weak, cx, view, SaveStatus::Uncertain, Duration::from_secs(20))
            .await;
        if !(started && gated && uncertain) {
            write_quit_state(
                &state_path,
                &format!(
                    "P8_6_2B_R6_QUIT_LARGE=FAIL (started:{started},gated:{gated},uncertain:{uncertain})\n"
                ),
            );
            let _ = cx.update(|_, cx| cx.quit());
            std::process::exit(1);
        }
        let rss_before = current_rss_kib();
        let peak_before = peak_rss_kib();
        super::set_quit_prompt_answer(Some(1));
        write_r5_quit_requested(
            &state_path,
            "QUIT_LARGE",
            &format!("gate_released=false\nrss_before_quit_kib={rss_before}\npeak_before_quit_kib={peak_before}"),
        );
        let _ = weak.update_in(cx, |shell, window, cx| shell.request_quit(window, cx));
        fail_if_window_stays(cx, &state_path, "QUIT_LARGE").await;
    })
    .detach();
}

/// R6 R5-02 follow-up (fresh process): the quit-time recovery draft for the large SJIS
/// document must be present and byte-exact (UTF-8 snapshot text hash supplied via env).
fn run_restore_r6_large_phase(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(300))
            .await;
        let doc = work_dir.join("r5_network").join("r6_large.txt");
        let disk = std::fs::read(&doc).unwrap_or_default();
        let expected_sha = std::env::var("MOMIJI_R6_EXPECTED_SHA256").unwrap_or_default();
        let found = weak
            .update_in(cx, |shell, _, _| {
                shell
                    .phase7
                    .recovery
                    .as_ref()
                    .and_then(|store| store.scan_recovery_candidates().ok())
                    .map(|candidates| {
                        candidates.iter().any(|c| {
                            c.recovered_content.as_ref().is_some_and(|content| {
                                momiji_storage::sha256::encode_hex(
                                    &momiji_storage::sha256::sha256_bytes(content),
                                ) == expected_sha
                            })
                        })
                    })
            })
            .unwrap_or(None)
            .unwrap_or(false);
        // Destination was never published (worker stopped mid-write): disk bytes unchanged.
        let expected_disk_sha = std::env::var("MOMIJI_R6_FIXTURE_SHA256").unwrap_or_default();
        let disk_sha = momiji_storage::sha256_file_streaming(&doc)
            .map(|d| momiji_storage::encode_hex(&d))
            .unwrap_or_default();
        let _ = disk;
        let disk_unchanged = !expected_disk_sha.is_empty() && disk_sha == expected_disk_sha;
        let pass = found && disk_unchanged;
        write_quit_state(
            &state_path,
            &format!(
                "P8_6_2B_R6_RESTORE_LARGE={} (found_exact:{found},disk_unchanged:{disk_unchanged})\n",
                status(pass)
            ),
        );
        let _ = cx.update(|_, cx| cx.quit());
        if !pass {
            std::process::exit(1);
        }
    })
    .detach();
}

/// R6 SMB regression: open a real SMB document, signal the runner, wait until the runner
/// has stopped the SMB server VM, then edit locally, rescue-save locally, and quit.
/// Proves local independence and safe exit while the network mount is dead.
fn run_quit_r6_smb_stop_phase(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        let doc = PathBuf::from(std::env::var("MOMIJI_R6_SMB_DOC").unwrap_or_default());
        let signal = std::env::var("MOMIJI_R6_SMB_SIGNAL").unwrap_or_default();
        let go = std::env::var("MOMIJI_R6_SMB_GO").unwrap_or_default();
        let rescue = work_dir.join("r6_smb_rescue.txt");
        let Some(view) = open_and_wait_timeout(&weak, cx, &doc, Duration::from_secs(60)).await
        else {
            write_quit_state(&state_path, "P8_6_2B_R6_SMB_STOP=FAIL open\n");
            let _ = cx.update(|_, cx| cx.quit());
            return;
        };
        let _ = weak.update_in(cx, |shell, _, _| {
            shell.isolated = false;
        });
        // Wait until loading fully materialized (snapshot readable and non-empty) so the
        // runner only stops the server after the document is resident in memory.
        let _loaded = wait_until(cx, Duration::from_secs(120), |cx| {
            weak.update(cx, |shell, cx| {
                shell
                    .editor
                    .read(cx)
                    .app
                    .snapshot(view)
                    .map(|s| s.byte_len() > 0)
                    .unwrap_or(false)
            })
            .unwrap_or(false)
        })
        .await;
        // Ambiguous detections open read-only pending selection; reinterpret through the
        // production dialog path (gui-test answer hook) when needed.
        let read_only_now = weak
            .update(cx, |shell, cx| view_is_read_only(shell, view, cx))
            .unwrap_or(false);
        if read_only_now {
            let idx: usize = std::env::var("MOMIJI_R6_SMB_ENC_INDEX")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            super::set_encoding_prompt_answer(Some(idx));
            let _ = weak.update_in(cx, |shell, w, cx| shell.choose_encoding(w, cx));
            let _ = wait_until(cx, Duration::from_secs(30), |cx| {
                weak.update(cx, |shell, cx| !view_is_read_only(shell, view, cx))
                    .unwrap_or(false)
            })
            .await;
            super::set_encoding_prompt_answer(None);
        }
        cx.background_executor()
            .timer(Duration::from_millis(500))
            .await;
        // Signal runner: document is open; runner stops the SMB VM, then touches GO.
        let _ = std::fs::write(&signal, "open\n");
        let went = wait_until(cx, Duration::from_secs(240), |_| Path::new(&go).exists()).await;
        if !went {
            write_quit_state(&state_path, "P8_6_2B_R6_SMB_STOP=FAIL go_timeout\n");
            let _ = cx.update(|_, cx| cx.quit());
            std::process::exit(1);
        }
        // SMB server is now stopped: local edit + local rescue must work from memory only.
        let (edited, edit_detail) = weak
            .update_in(cx, |shell, _, cx| {
                shell.editor.update(cx, |ed, _| {
                    match ed.app.dispatch(
                        view,
                        CommandId::ReplaceSelection,
                        CommandArgs::Text("[R6SMB] ".to_owned()),
                    ) {
                        Ok(_) => (true, "ok".to_owned()),
                        Err(e) => (false, format!("{e:?}")),
                    }
                })
            })
            .unwrap_or((false, "no_shell".to_owned()));
        // R3: independent local document operations while SMB is down (edit, normal
        // save completed before any reconnect, tab switch back).
        let local_doc = work_dir.join("r6_smb_local.txt");
        let _ = std::fs::write(&local_doc, "LOCALBASE\n");
        let local_view =
            open_and_wait_timeout(&weak, cx, &local_doc, Duration::from_secs(30)).await;
        let local_saved = match local_view {
            Some(lv) => {
                let _ = weak.update_in(cx, |shell, _, cx| edit_active(shell, "[LOCAL] ", cx));
                let _ = weak.update_in(cx, |shell, w, cx| shell.save_active(false, w, cx));
                wait_status(&weak, cx, lv, SaveStatus::Saved, Duration::from_secs(30)).await
                    && std::fs::read_to_string(&local_doc)
                        .map(|s| s == "[LOCAL] LOCALBASE\n")
                        .unwrap_or(false)
            }
            None => false,
        };
        let _ = weak.update_in(cx, |shell, w, cx| {
            if let Some(idx) = shell.tabs.iter().position(|t| t.view == view) {
                shell.activate_tab(idx, w, cx);
            }
        });
        let _ = weak.update_in(cx, |shell, w, cx| {
            shell.begin_save(view, Some(rescue.clone()), w, cx);
        });
        let expected_sha = std::env::var("MOMIJI_R6_SMB_RESCUE_SHA256").unwrap_or_default();
        let saved_ok = wait_status(&weak, cx, view, SaveStatus::Saved, Duration::from_secs(30)).await;
        let rescue_ok = if expected_sha.is_empty() {
            std::fs::read_to_string(&rescue)
                .map(|s| s == "[R6SMB] SMBBASE\n")
                .unwrap_or(false)
        } else {
            momiji_storage::sha256_file_streaming(&rescue)
                .map(|d| momiji_storage::encode_hex(&d) == expected_sha)
                .unwrap_or(false)
        };
        let rescued = saved_ok && rescue_ok;
        // Dirty again, then confirmed quit while SMB is dead.
        let _ = weak.update_in(cx, |shell, _, cx| edit_active(shell, "[DISCARD] ", cx));
        super::set_quit_prompt_answer(Some(1));
        write_r5_quit_requested(
            &state_path,
            "SMB_STOP",
            &format!("smb_server_stopped=true\nlocal_saved={local_saved}"),
        );
        let _ = weak.update_in(cx, |shell, window, cx| shell.request_quit(window, cx));
        let pass = edited && local_saved && rescued;
        if !pass {
            write_quit_state(
                &state_path,
                &format!(
                    "P8_6_2B_R6_SMB_STOP=FAIL (edited:{edited},edit_detail:{edit_detail},local_saved:{local_saved},rescued:{rescued})\n"
                ),
            );
            let _ = cx.update(|_, cx| cx.quit());
            std::process::exit(1);
        }
        fail_if_window_stays(cx, &state_path, "SMB_STOP").await;
    })
    .detach();
}

/// R1 FC-02: open a real SMB document, signal the runner, wait until the runner
/// stops the SMB server, edit (dirty, source path still the SMB original — no
/// local Save As), then confirmed-quit while SMB is dead. The quit-time draft
/// must retain the SMB source path so restart recovery can be proven against
/// the original location (no local rescue involved).
fn run_quit_r6_smb_src_phase(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        let doc = PathBuf::from(std::env::var("MOMIJI_R6_SMB_DOC").unwrap_or_default());
        let signal = std::env::var("MOMIJI_R6_SMB_SIGNAL").unwrap_or_default();
        let go = std::env::var("MOMIJI_R6_SMB_GO").unwrap_or_default();
        let Some(view) = open_and_wait_timeout(&weak, cx, &doc, Duration::from_secs(60)).await
        else {
            write_quit_state(&state_path, "P8_6_2B_R6_SMB_SRC=FAIL open\n");
            let _ = cx.update(|_, cx| cx.quit());
            return;
        };
        let _ = weak.update_in(cx, |shell, _, _| {
            shell.isolated = false;
        });
        let _loaded = wait_until(cx, Duration::from_secs(120), |cx| {
            weak.update(cx, |shell, cx| {
                shell
                    .editor
                    .read(cx)
                    .app
                    .snapshot(view)
                    .map(|s| s.byte_len() > 0)
                    .unwrap_or(false)
            })
            .unwrap_or(false)
        })
        .await;
        let read_only_now = weak
            .update(cx, |shell, cx| view_is_read_only(shell, view, cx))
            .unwrap_or(false);
        if read_only_now {
            let idx: usize = std::env::var("MOMIJI_R6_SMB_ENC_INDEX")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            super::set_encoding_prompt_answer(Some(idx));
            let _ = weak.update_in(cx, |shell, w, cx| shell.choose_encoding(w, cx));
            let _ = wait_until(cx, Duration::from_secs(30), |cx| {
                weak.update(cx, |shell, cx| !view_is_read_only(shell, view, cx))
                    .unwrap_or(false)
            })
            .await;
            super::set_encoding_prompt_answer(None);
        }
        cx.background_executor()
            .timer(Duration::from_millis(500))
            .await;
        let _ = std::fs::write(&signal, "open\n");
        let went = wait_until(cx, Duration::from_secs(240), |_| Path::new(&go).exists()).await;
        if !went {
            write_quit_state(&state_path, "P8_6_2B_R6_SMB_SRC=FAIL go_timeout\n");
            let _ = cx.update(|_, cx| cx.quit());
            std::process::exit(1);
        }
        // SMB server stopped: edit the SMB document in memory only (no save
        // attempt, no Save As) so its source path remains the SMB original.
        let (edited, edit_detail) = weak
            .update_in(cx, |shell, _, cx| {
                shell.editor.update(cx, |ed, _| {
                    match ed.app.dispatch(
                        view,
                        CommandId::ReplaceSelection,
                        CommandArgs::Text("[R6SRC] ".to_owned()),
                    ) {
                        Ok(_) => (true, "ok".to_owned()),
                        Err(e) => (false, format!("{e:?}")),
                    }
                })
            })
            .unwrap_or((false, "no_shell".to_owned()));
        let _ = work_dir;
        super::set_quit_prompt_answer(Some(1));
        write_r5_quit_requested(
            &state_path,
            "SMB_SRC",
            &format!(
                "smb_server_stopped=true\nsource_path_is_smb={}",
                doc.to_string_lossy()
            ),
        );
        let _ = weak.update_in(cx, |shell, window, cx| shell.request_quit(window, cx));
        if !edited {
            write_quit_state(
                &state_path,
                &format!("P8_6_2B_R6_SMB_SRC=FAIL (edited:{edited},edit_detail:{edit_detail})\n"),
            );
            let _ = cx.update(|_, cx| cx.quit());
            std::process::exit(1);
        }
        fail_if_window_stays(cx, &state_path, "SMB_SRC").await;
    })
    .detach();
}

/// R1 FC-02-FINAL: fresh process, SAME recovery store, SMB server still down.
/// Restores the phase7 session (never lstats/opens restored SMB paths
/// synchronously), proves the SMB-source document reappears as an editable
/// tab whose recovered content exactly matches the independent expectation,
/// records its encoding/revision/dirty state, then edits it in place
/// (edit continuation) without any save attempt. No save is issued here.
fn run_restore_r6_smb_src_phase(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(300))
            .await;
        let doc = PathBuf::from(std::env::var("MOMIJI_R6_SMB_DOC").unwrap_or_default());
        let expected_sha = std::env::var("MOMIJI_R6_EXPECTED_SHA256").unwrap_or_default();
        let _ = weak.update_in(cx, |shell, _, _| {
            shell.isolated = false;
        });
        let _ = weak.update_in(cx, |shell, w, cx| {
            let _ = shell.restore_phase7_session_on_startup(w, cx);
        });
        // Apply the pending recovery candidate for the SMB source path via the
        // production restore path (same entry the recovery banner action uses):
        // this attaches the recovered document as a live, editable tab.
        let _ = weak.update_in(cx, |shell, w, cx| {
            let idx = shell.phase7.pending_recovery.iter().position(|c| {
                c.meta
                    .as_ref()
                    .and_then(|m| m.source_path.as_deref())
                    == Some(doc.as_path())
            });
            if let Some(idx) = idx {
                shell.restore_recovery_candidate(idx, w, cx);
            }
        });
        // Wait for a restored tab bound to the SMB source path (as its live
        // path or as recovered_source_path), materializing pending slots.
        let found_view = wait_until(cx, Duration::from_secs(60), |cx| {
            weak.update(cx, |shell, cx| {
                let ed = shell.editor.read(cx);
                shell.tabs.iter().map(|t| t.view).find(|v| {
                    ed.app.file_info(*v).ok().is_some_and(|i| {
                        i.path.as_deref() == Some(doc.as_path())
                            || i.recovered_source_path.as_deref() == Some(doc.as_path())
                    })
                })
            })
            .unwrap_or(None)
            .is_some()
        })
        .await;
        let (view, info_line, dirty_before, rev_before, save_before, len_before) = weak
            .update(cx, |shell, cx| {
                let ed = shell.editor.read(cx);
                let v = shell.tabs.iter().map(|t| t.view).find(|v| {
                    ed.app.file_info(*v).ok().is_some_and(|i| {
                        i.path.as_deref() == Some(doc.as_path())
                            || i.recovered_source_path.as_deref() == Some(doc.as_path())
                    })
                });
                match v {
                    Some(v) => {
                        let info = ed.app.file_info(v).ok();
                        let st = ed.app.view_state(v).ok();
                        let snap = ed.app.snapshot(v).ok();
                        (
                            Some(v),
                            format!(
                                "encoding={:?},recovered_source={:?},path={:?}",
                                info.as_ref().map(|i| i.encoding),
                                info.as_ref().and_then(|i| i.recovered_source_path.as_deref()),
                                info.as_ref().and_then(|i| i.path.as_deref()),
                            ),
                            st.as_ref().map(|s| s.dirty),
                            snap.as_ref().map(|s| s.revision().generation()),
                            st.as_ref().map(|s| format!("{:?}", s.save)),
                            snap.as_ref().map(|s| s.byte_len()),
                        )
                    }
                    None => (None, "none".to_owned(), None, None, None, None),
                }
            })
            .unwrap_or((None, "no_shell".to_owned(), None, None, None, None));
        // Independent content proof via the store scan (exit code path of
        // restore-r6-large): exact recovered bytes for the expected SHA.
        let content_exact = weak
            .update_in(cx, |shell, _, _| {
                shell
                    .phase7
                    .recovery
                    .as_ref()
                    .and_then(|store| store.scan_recovery_candidates().ok())
                    .map(|candidates| {
                        candidates.iter().any(|c| {
                            c.recovered_content.as_ref().is_some_and(|content| {
                                momiji_storage::sha256::encode_hex(
                                    &momiji_storage::sha256::sha256_bytes(content),
                                ) == expected_sha
                            })
                        })
                    })
            })
            .unwrap_or(None)
            .unwrap_or(false);
        // Edit continuation on the restored tab (in memory only; no save).
        let (edited, len_after, rev_after, dirty_after, save_after) = match view {
            Some(v) => {
                let ok = weak
                    .update_in(cx, |shell, _, cx| {
                        shell.editor.update(cx, |ed, _| {
                            ed.app
                                .dispatch(
                                    v,
                                    CommandId::ReplaceSelection,
                                    CommandArgs::Text("[EDIT2] ".to_owned()),
                                )
                                .is_ok()
                        })
                    })
                    .unwrap_or(false);
                let after = weak
                    .update(cx, |shell, cx| {
                        let ed = shell.editor.read(cx);
                        (
                            ed.app.snapshot(v).ok().map(|s| s.byte_len()),
                            ed.app
                                .snapshot(v)
                                .ok()
                                .map(|s| s.revision().generation()),
                            ed.app.view_state(v).ok().map(|s| s.dirty),
                            ed.app.view_state(v).ok().map(|s| format!("{:?}", s.save)),
                        )
                    })
                    .unwrap_or((None, None, None, None));
                (ok, after.0, after.1, after.2, after.3)
            }
            None => (false, None, None, None, None),
        };
        let edit_grew = matches!(
            (len_before, len_after),
            (Some(a), Some(b)) if b == a + 8
        );
        let pass = found_view
            && view.is_some()
            && content_exact
            && edited
            && edit_grew
            && dirty_before == Some(true)
            && dirty_after == Some(true);
        write_quit_state(
            &state_path,
            &format!(
                "P8_6_2B_R6_SMB_SRC_RESTORE={} (tab_restored:{},content_exact:{},edited:{},edit_grew:{},dirty_before:{:?},dirty_after:{:?},rev_before:{:?},rev_after:{:?},len_before:{:?},len_after:{:?},save_before:{:?},save_after:{:?},{})\n",
                status(pass),
                found_view,
                content_exact,
                edited,
                edit_grew,
                dirty_before,
                dirty_after,
                rev_before,
                rev_after,
                len_before,
                len_after,
                save_before,
                save_after,
                info_line,
            ),
        );
        let _ = cx.update(|_, cx| cx.quit());
        if !pass {
            std::process::exit(1);
        }
    })
    .detach();
}

/// R6 §26: encoding-selection dialog GUI-return timing through the production
/// `choose_encoding` path (gui-test answer hook supplies the selection index).
fn run_encoding_select_timing_phase(
    state_path: PathBuf,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        let src = std::env::var("MOMIJI_R6_SJIS_FIXTURE").unwrap_or_default();
        let doc = work_dir.join("r6_enc_select_sjis.txt");
        // Data-only copy (no xattr carry-over).
        let copied = std::fs::read(&src).map(|bytes| std::fs::write(&doc, bytes).is_ok()).unwrap_or(false);
        if !copied {
            write_quit_state(&state_path, "P8_6_2B_R6_ENC_SELECT=FAIL fixture_copy\n");
            let _ = cx.update(|_, cx| cx.quit());
            return;
        }
        let Some(view) = open_and_wait_timeout(&weak, cx, &doc, Duration::from_secs(60)).await else {
            write_quit_state(&state_path, "P8_6_2B_R6_ENC_SELECT=FAIL open\n");
            let _ = cx.update(|_, cx| cx.quit());
            return;
        };
        let _ = weak.update_in(cx, |shell, _, _| {
            shell.isolated = false;
        });
        let read_only_before = weak
            .update(cx, |shell, cx| view_is_read_only(shell, view, cx))
            .unwrap_or(false);
        // ENCODINGS order: [Utf8, Utf8Bom, Utf16Le, Utf16Be, ShiftJis, ...] -> index 4.
        super::set_encoding_prompt_answer(Some(4));
        let started = Instant::now();
        let called = weak
            .update_in(cx, |shell, w, cx| shell.choose_encoding(w, cx))
            .is_ok();
        let gui_return_us = started.elapsed().as_micros();
        let editable = wait_until(cx, Duration::from_secs(15), |cx| {
            weak.update(cx, |shell, cx| !view_is_read_only(shell, view, cx))
                .unwrap_or(false)
        })
        .await;
        super::set_encoding_prompt_answer(None);
        let edited = weak
            .update_in(cx, |shell, _, cx| edit_active(shell, "[E] ", cx))
            .unwrap_or(false);
        let pass = called && read_only_before && editable && edited && gui_return_us <= 100_000;
        write_quit_state(
            &state_path,
            &format!(
                "P8_6_2B_R6_ENC_SELECT={} (called:{called},read_only_before:{read_only_before},editable:{editable},edited:{edited},gui_return_us:{gui_return_us})\n",
                status(pass)
            ),
        );
        let _ = cx.update(|_, cx| cx.quit());
        if !pass {
            std::process::exit(1);
        }
    })
    .detach();
}

fn view_is_read_only(shell: &Shell, view: crate::ViewId, cx: &mut Context<Shell>) -> bool {
    shell
        .editor
        .read(cx)
        .app
        .view_state(view)
        .map(|s| s.read_only)
        .unwrap_or(false)
}

/// R6-R1 R6-02: a dirty document whose revision was already autosaved must NOT be
/// skipped when the recovery store is unavailable — revision equality alone is not
/// preservation proof. Quit must be refused; after restoring the store it succeeds.
fn run_quit_r6_same_rev_no_store_phase(
    state_path: PathBuf,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        let doc = work_dir.join("r6_same_rev.txt");
        let _ = std::fs::write(&doc, "BASE\n");
        let Some(view) = open_and_wait(&weak, cx, &doc).await else {
            write_quit_state(&state_path, "P8_6_2B_R6_SAME_REV_NO_STORE=FAIL open\n");
            let _ = cx.update(|_, cx| cx.quit());
            return;
        };
        let _ = weak.update_in(cx, |shell, _, cx| {
            shell.isolated = false;
            edit_active(shell, "[R6SR] ", cx)
        });
        // Periodic autosave persists this exact revision.
        let _ = weak.update_in(cx, |shell, w, cx| shell.trigger_private_autosave(w, cx));
        let autosaved = wait_until(cx, Duration::from_secs(10), |cx| {
            weak.update(cx, |shell, cx| {
                let ed = shell.editor.read(cx);
                let Ok(st) = ed.app.view_state(view) else {
                    return false;
                };
                shell
                    .phase7
                    .last_autosaved_revisions
                    .get(&st.document)
                    .copied()
                    == Some(st.revision)
            })
            .unwrap_or(false)
        })
        .await;
        if !autosaved {
            write_quit_state(&state_path, "P8_6_2B_R6_SAME_REV_NO_STORE=FAIL autosave\n");
            let _ = cx.update(|_, cx| cx.quit());
            std::process::exit(1);
        }
        // Store becomes unavailable; same-revision dirty doc must still refuse quit.
        let saved_store = weak
            .update_in(cx, |shell, _, _| {
                let store = shell.phase7.recovery.take();
                let lock = shell.phase7.lock_acquired;
                shell.phase7.lock_acquired = false;
                (store, lock)
            })
            .unwrap_or((None, true));
        super::set_quit_prompt_answer(Some(1));
        let _ = weak.update_in(cx, |shell, window, cx| shell.request_quit(window, cx));
        cx.background_executor()
            .timer(Duration::from_millis(700))
            .await;
        let (still_open, notice) = weak
            .update_in(cx, |shell, _, _| {
                (
                    !shell.tabs.is_empty(),
                    shell.notice.as_ref().map(|n| n.to_string()).unwrap_or_default(),
                )
            })
            .unwrap_or((false, String::new()));
        let refused = still_open && notice.contains("復旧");
        if !refused {
            write_quit_state(
                &state_path,
                &format!(
                    "P8_6_2B_R6_SAME_REV_NO_STORE=FAIL (refused:{refused},still_open:{still_open},notice:{notice})\n"
                ),
            );
            let _ = cx.update(|_, cx| cx.quit());
            std::process::exit(1);
        }
        // Restore store: quit now succeeds (verified draft may be reused or rewritten).
        let _ = weak.update_in(cx, |shell, _, _| {
            shell.phase7.recovery = saved_store.0;
            shell.phase7.lock_acquired = saved_store.1;
        });
        super::set_quit_prompt_answer(Some(1));
        write_r5_quit_requested(&state_path, "SAME_REV_NO_STORE", "refused_first=true");
        let _ = weak.update_in(cx, |shell, window, cx| shell.request_quit(window, cx));
        fail_if_window_stays(cx, &state_path, "SAME_REV_NO_STORE").await;
    })
    .detach();
}

/// R6-R1 R6-02: an Uncertain save at the already-autosaved revision must still have its
/// recovery preserved at quit (never skipped by revision equality). The quit-time draft
/// or PendingCommit journal content hash is recorded for external verification.
fn run_quit_r6_uncertain_same_rev_phase(
    state_path: PathBuf,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    let net_dir = work_dir.join("r5_network");
    let _ = std::fs::create_dir_all(&net_dir);
    install_network_mount_probe(net_dir.clone());
    mount_runtime::set_network_save_test_timeout(Some(Duration::from_millis(400)));
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        let doc = net_dir.join("r6_uncertain.txt");
        let _ = std::fs::write(&doc, "BASE\n");
        let Some(view) = open_and_wait(&weak, cx, &doc).await else {
            write_quit_state(&state_path, "P8_6_2B_R6_UNCERTAIN_SAME_REV=FAIL open\n");
            let _ = cx.update(|_, cx| cx.quit());
            return;
        };
        let _ = weak.update_in(cx, |shell, _, cx| {
            shell.isolated = false;
            edit_active(shell, "[R6U] ", cx)
        });
        let _ = weak.update_in(cx, |shell, w, cx| shell.trigger_private_autosave(w, cx));
        let autosaved = wait_until(cx, Duration::from_secs(10), |cx| {
            weak.update(cx, |shell, cx| {
                let ed = shell.editor.read(cx);
                let Ok(st) = ed.app.view_state(view) else {
                    return false;
                };
                shell
                    .phase7
                    .last_autosaved_revisions
                    .get(&st.document)
                    .copied()
                    == Some(st.revision)
            })
            .unwrap_or(false)
        })
        .await;
        let before = save_stage_gate_entered();
        set_save_stage_gate(SaveStageGate::MidWrite, true, Some(net_dir.clone()));
        let started = weak
            .update_in(cx, |shell, w, cx| shell.begin_save(view, None, w, cx))
            .is_ok();
        let gated = wait_until(cx, Duration::from_secs(8), |_| {
            save_stage_gate_entered() > before
        })
        .await;
        let uncertain =
            wait_status(&weak, cx, view, SaveStatus::Uncertain, Duration::from_secs(8)).await;
        if !(autosaved && started && gated && uncertain) {
            write_quit_state(
                &state_path,
                &format!(
                    "P8_6_2B_R6_UNCERTAIN_SAME_REV=FAIL (autosaved:{autosaved},started:{started},gated:{gated},uncertain:{uncertain})\n"
                ),
            );
            let _ = cx.update(|_, cx| cx.quit());
            std::process::exit(1);
        }
        let expected_sha = momiji_storage::sha256::encode_hex(
            &momiji_storage::sha256::sha256_bytes(b"[R6U] BASE\n"),
        );
        super::set_quit_prompt_answer(Some(1));
        write_r5_quit_requested(
            &state_path,
            "UNCERTAIN_SAME_REV",
            &format!("gate_released=false\nexpected_recovery_sha256={expected_sha}"),
        );
        let _ = weak.update_in(cx, |shell, window, cx| shell.request_quit(window, cx));
        fail_if_window_stays(cx, &state_path, "UNCERTAIN_SAME_REV").await;
    })
    .detach();
}

/// R6-R1 SMB-R4: with guest-side netem delay applied by the runner, an SMB save is in
/// flight (slow kernel I/O) while local edit/save/Save As complete first. The runner
/// removes the delay after the signal file appears; the SMB save then terminates and
/// its actual outcome is recorded without faking success.
fn run_quit_r6_smb_delay_phase(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        let doc = PathBuf::from(std::env::var("MOMIJI_R6_SMB_DOC").unwrap_or_default());
        let signal = std::env::var("MOMIJI_R6_SMB_SIGNAL").unwrap_or_default();
        let Some(view) = open_and_wait_timeout(&weak, cx, &doc, Duration::from_secs(60)).await else {
            write_quit_state(&state_path, "P8_6_2B_R6_SMB_DELAY=FAIL open\n");
            let _ = cx.update(|_, cx| cx.quit());
            return;
        };
        let _ = weak.update_in(cx, |shell, _, cx| {
            shell.isolated = false;
            edit_active(shell, "[R6DELAY] ", cx)
        });
        // Start the real SMB save; netem delay (applied by runner) keeps it in flight.
        let _ = weak.update_in(cx, |shell, w, cx| shell.begin_save(view, None, w, cx));
        cx.background_executor()
            .timer(Duration::from_millis(500))
            .await;
        let smb_pending = weak
            .update(cx, |shell, cx| view_save_status(shell, view, cx))
            .unwrap_or(None)
            == Some(SaveStatus::InProgress);
        // Local independence while SMB I/O is delayed/in flight.
        let local_doc = work_dir.join("r6_smb_delay_local.txt");
        let _ = std::fs::write(&local_doc, "LOCALBASE\n");
        let local_view =
            open_and_wait_timeout(&weak, cx, &local_doc, Duration::from_secs(30)).await;
        let local_saved = match local_view {
            Some(lv) => {
                let _ = weak.update_in(cx, |shell, _, cx| edit_active(shell, "[LOCAL] ", cx));
                let _ = weak.update_in(cx, |shell, w, cx| shell.save_active(false, w, cx));
                let ok = wait_status(&weak, cx, lv, SaveStatus::Saved, Duration::from_secs(30))
                    .await
                    && std::fs::read_to_string(&local_doc)
                        .map(|s| s == "[LOCAL] LOCALBASE\n")
                        .unwrap_or(false);
                // Local Save As of the LOCAL document (the SMB document still has its
                // save in flight; a second save of the same document must be refused by
                // design, so independence is proven via the local document here).
                let rescue = work_dir.join("r6_smb_delay_rescue.txt");
                let _ = weak.update_in(cx, |shell, w, cx| {
                    shell.begin_save(lv, Some(rescue.clone()), w, cx);
                });
                let rescue_in_progress = wait_status(
                    &weak,
                    cx,
                    lv,
                    SaveStatus::InProgress,
                    Duration::from_secs(10),
                )
                .await;
                let rescue_saved = rescue_in_progress
                    && wait_status(&weak, cx, lv, SaveStatus::Saved, Duration::from_secs(30))
                        .await
                    && rescue.exists();
                ok && rescue_saved
            }
            None => false,
        };
        // Signal runner to remove netem delay, then observe SMB save termination.
        let _ = std::fs::write(&signal, "local_done\n");
        let smb_terminal = wait_until(cx, Duration::from_secs(180), |cx| {
            weak.update(cx, |shell, cx| {
                matches!(
                    view_save_status(shell, view, cx),
                    Some(SaveStatus::Saved)
                        | Some(SaveStatus::Failed)
                        | Some(SaveStatus::Conflicted)
                        | Some(SaveStatus::Uncertain)
                )
            })
            .unwrap_or(false)
        })
        .await;
        let smb_status = weak
            .update(cx, |shell, cx| view_save_status(shell, view, cx))
            .unwrap_or(None);
        let pass = smb_pending && local_saved && smb_terminal;
        write_quit_state(
            &state_path,
            &format!(
                "P8_6_2B_R6_SMB_DELAY={} (smb_pending:{smb_pending},local_saved:{local_saved},smb_terminal:{smb_terminal},smb_status:{smb_status:?})\n",
                status(pass)
            ),
        );
        let _ = cx.update(|_, cx| cx.quit());
        if !pass {
            std::process::exit(1);
        }
    })
    .detach();
}

/// R6-R1 SMB-R7: reinterpretation must fail closed while the mount identity cannot be
/// verified (server stopped), preserve the document, and succeed after reconnect.
fn run_quit_r6_smb_reinterpret_phase(
    state_path: PathBuf,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    let _work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        let doc = PathBuf::from(std::env::var("MOMIJI_R6_SMB_DOC").unwrap_or_default());
        let signal = std::env::var("MOMIJI_R6_SMB_SIGNAL").unwrap_or_default();
        let go = std::env::var("MOMIJI_R6_SMB_GO").unwrap_or_default();
        let signal2 = std::env::var("MOMIJI_R6_SMB_SIGNAL2").unwrap_or_default();
        let go2 = std::env::var("MOMIJI_R6_SMB_GO2").unwrap_or_default();
        let Some(view) = open_and_wait_timeout(&weak, cx, &doc, Duration::from_secs(60)).await else {
            write_quit_state(&state_path, "P8_6_2B_R6_SMB_REINTERPRET=FAIL open\n");
            let _ = cx.update(|_, cx| cx.quit());
            return;
        };
        let _ = weak.update_in(cx, |shell, _, _| {
            shell.isolated = false;
        });
        // Healthy reinterpret first (UTF-8 -> Shift_JIS; ASCII text is identical either way).
        super::set_encoding_prompt_answer(Some(4));
        let _ = weak.update_in(cx, |shell, w, cx| shell.choose_encoding(w, cx));
        let healthy = wait_until(cx, Duration::from_secs(20), |cx| {
            weak.update(cx, |shell, cx| {
                let ed = shell.editor.read(cx);
                ed.app.file_info(view).is_ok_and(|i| i.encoding == momiji_storage::Encoding::ShiftJis)
            })
            .unwrap_or(false)
        })
        .await;
        super::set_encoding_prompt_answer(None);
        if !healthy {
            write_quit_state(&state_path, "P8_6_2B_R6_SMB_REINTERPRET=FAIL healthy_reinterpret\n");
            let _ = cx.update(|_, cx| cx.quit());
            std::process::exit(1);
        }
        let _ = std::fs::write(&signal, "healthy\n");
        let went = wait_until(cx, Duration::from_secs(240), |_| Path::new(&go).exists()).await;
        if !went {
            write_quit_state(&state_path, "P8_6_2B_R6_SMB_REINTERPRET=FAIL go_timeout\n");
            let _ = cx.update(|_, cx| cx.quit());
            std::process::exit(1);
        }
        // Server stopped: reinterpret attempt must fail closed (document unchanged).
        let rev_before = weak
            .update(cx, |shell, cx| {
                shell
                    .editor
                    .read(cx)
                    .app
                    .view_state(view)
                    .ok()
                    .map(|s| s.revision)
            })
            .unwrap_or(None);
        let text_before = weak
            .update(cx, |shell, cx| {
                shell
                    .editor
                    .read(cx)
                    .app
                    .snapshot(view)
                    .ok()
                    .map(|s| s.chunks().collect::<String>())
            })
            .unwrap_or(None);
        super::set_encoding_prompt_answer(Some(0)); // UTF-8
        let _ = weak.update_in(cx, |shell, w, cx| shell.choose_encoding(w, cx));
        cx.background_executor()
            .timer(Duration::from_secs(45))
            .await;
        let (enc_after, rev_after, text_after, prompting_after) = weak
            .update_in(cx, |shell, _, cx| {
                let ed = shell.editor.read(cx);
                (
                    ed.app.file_info(view).map(|i| i.encoding).ok(),
                    ed.app.view_state(view).ok().map(|s| s.revision),
                    ed.app
                        .snapshot(view)
                        .ok()
                        .map(|s| s.chunks().collect::<String>()),
                    shell.prompting,
                )
            })
            .unwrap_or((None, None, None, true));
        super::set_encoding_prompt_answer(None);
        let fail_closed = enc_after == Some(momiji_storage::Encoding::ShiftJis)
            && rev_after == rev_before
            && text_after == text_before;
        // Signal runner: attempt window over (pending or failed). Runner restarts VM.
        let _ = std::fs::write(&signal2, "attempt_done\n");
        write_quit_state(
            &state_path,
            &format!(
                "P8_6_2B_R6_SMB_REINTERPRET_ATTEMPT={} (fail_closed:{fail_closed},enc_after:{enc_after:?},prompting:{prompting_after})\n",
                status(fail_closed && !prompting_after)
            ),
        );
        let went2 = wait_until(cx, Duration::from_secs(240), |_| Path::new(&go2).exists()).await;
        if !went2 {
            // Record pending outcome and tear down the harness process only.
            let _ = std::fs::write(
                &state_path,
                format!(
                    "P8_6_2B_R6_SMB_REINTERPRET=FAIL (fail_closed:{fail_closed},reconnect_timeout)\n"
                ),
            );
            let _ = cx.update(|_, cx| cx.quit());
            std::process::exit(1);
        }
        // Reconnect: reinterpret succeeds again and content is preserved.
        super::set_encoding_prompt_answer(Some(4));
        let _ = weak.update_in(cx, |shell, w, cx| shell.choose_encoding(w, cx));
        let reconnected = wait_until(cx, Duration::from_secs(30), |cx| {
            weak.update(cx, |shell, cx| {
                let ed = shell.editor.read(cx);
                !ed.app.view_state(view).map(|s| s.read_only).unwrap_or(true)
                    && ed.app.snapshot(view).ok().map(|s| s.chunks().collect::<String>())
                        == text_before
            })
            .unwrap_or(false)
        })
        .await;
        super::set_encoding_prompt_answer(None);
        let pass = fail_closed && reconnected;
        write_quit_state(
            &state_path,
            &format!(
                "P8_6_2B_R6_SMB_REINTERPRET={} (fail_closed:{fail_closed},reconnected:{reconnected},prompting_after_attempt:{prompting_after})\n",
                status(pass)
            ),
        );
        let _ = cx.update(|_, cx| cx.quit());
        if !pass {
            std::process::exit(1);
        }
    })
    .detach();
}

/// R6-R1 SMB-R8: real sidecar save worker reaches SMB I/O (gate proves arrival);
/// local edit/save/Save As complete while it is held; released completion does not
/// affect other documents.
fn run_quit_r6_smb_sidecar_phase(
    state_path: PathBuf,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        let doc = PathBuf::from(std::env::var("MOMIJI_R6_SMB_DOC").unwrap_or_default());
        let Some(view) = open_and_wait_timeout(&weak, cx, &doc, Duration::from_secs(60)).await else {
            write_quit_state(&state_path, "P8_6_2B_R6_SMB_SIDECAR=FAIL open\n");
            let _ = cx.update(|_, cx| cx.quit());
            return;
        };
        let _ = weak.update_in(cx, |shell, _, _| {
            shell.isolated = false;
        });
        let sc_path = match momiji_storage::outline_meta::resolve_sidecar_handle_for_path(None, &doc) {
            Ok(h) => h.path().to_path_buf(),
            Err(_) => {
                write_quit_state(&state_path, "P8_6_2B_R6_SMB_SIDECAR=FAIL sidecar_path\n");
                let _ = cx.update(|_, cx| cx.quit());
                return;
            }
        };
        // Baseline sidecar attempt through the real path (outcome recorded, not required).
        let _ = weak.update_in(cx, |shell, w, cx| shell.outline_save_sidecar_now(w, cx));
        let _ = wait_until(cx, Duration::from_secs(15), |cx| {
            weak.update(cx, |shell, _| {
                shell
                    .tabs
                    .iter()
                    .find(|t| t.view == view)
                    .is_some_and(|t| !t.outline.sidecar_save_in_flight)
            })
            .unwrap_or(false)
        })
        .await;
        let baseline_exists = sc_path.exists();
        // Hold the next sidecar worker at its real SMB write entry.
        io_stall_gates::set_sidecar_hold(true, Some(sc_path.clone()));
        let _ = weak.update_in(cx, |shell, _, cx| edit_active(shell, "[R6SC] ", cx));
        let _ = weak.update_in(cx, |shell, w, cx| shell.outline_save_sidecar_now(w, cx));
        let reached = wait_until(cx, Duration::from_secs(20), |_| {
            io_stall_gates::sidecar_entered() >= 1
        })
        .await;
        // Local independence while held.
        let local_doc = work_dir.join("r6_smb_sidecar_local.txt");
        let _ = std::fs::write(&local_doc, "LOCALBASE\n");
        let local_view =
            open_and_wait_timeout(&weak, cx, &local_doc, Duration::from_secs(30)).await;
        let (local_opened, local_saved1, local_saved2) = match local_view {
            Some(lv) => {
                let _ = weak.update_in(cx, |shell, _, cx| edit_active(shell, "[LOCAL] ", cx));
                let _ = weak.update_in(cx, |shell, w, cx| shell.save_active(false, w, cx));
                let saved = wait_status(&weak, cx, lv, SaveStatus::Saved, Duration::from_secs(30))
                    .await
                    && std::fs::read_to_string(&local_doc)
                        .map(|s| s == "[LOCAL] LOCALBASE\n")
                        .unwrap_or(false);
                let rescue2 = work_dir.join("r6_smb_sidecar_local2.txt");
                let _ = weak.update_in(cx, |shell, w, cx| {
                    shell.begin_save(lv, Some(rescue2.clone()), w, cx);
                });
                let in_progress2 = wait_status(
                    &weak,
                    cx,
                    lv,
                    SaveStatus::InProgress,
                    Duration::from_secs(10),
                )
                .await;
                let saved2 = in_progress2
                    && wait_status(&weak, cx, lv, SaveStatus::Saved, Duration::from_secs(30))
                        .await
                    && rescue2.exists();
                (true, saved, saved2)
            }
            None => (false, false, false),
        };
        let local_saved = local_saved1 && local_saved2;
        io_stall_gates::release_sidecar_hold();
        let settled = wait_until(cx, Duration::from_secs(30), |cx| {
            weak.update(cx, |shell, _| {
                shell
                    .tabs
                    .iter()
                    .find(|t| t.view == view)
                    .is_some_and(|t| !t.outline.sidecar_save_in_flight)
            })
            .unwrap_or(false)
        })
        .await;
        let sidecar_after = sc_path.exists();
        let pass = reached && local_saved && settled;
        write_quit_state(
            &state_path,
            &format!(
                "P8_6_2B_R6_SMB_SIDECAR={} (baseline_exists:{baseline_exists},reached:{reached},local_opened:{local_opened},local_saved1:{local_saved1},local_saved2:{local_saved2},settled:{settled},sidecar_after:{sidecar_after})\n",
                status(pass)
            ),
        );
        let _ = cx.update(|_, cx| cx.quit());
        if !pass {
            std::process::exit(1);
        }
    })
    .detach();
}

fn run_restore_r4_phase(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        let doc = work_dir.join("r4_discard.txt");
        let _ = weak.update_in(cx, |shell, w, cx| {
            let _ = shell.restore_phase7_session_on_startup(w, cx);
        });
        let restored_via_recovery = weak
            .update_in(cx, |shell, _, _| {
                !shell.phase7.pending_recovery_normal_slots.is_empty()
            })
            .unwrap_or(false);
        let restored = restored_via_recovery
            || wait_until(cx, Duration::from_secs(10), |cx| {
                weak.update(cx, |shell, cx| {
                    let ed = shell.editor.read(cx);
                    shell.tabs.iter().any(|t| {
                        ed.app.file_info(t.view).ok().is_some_and(|i| {
                            i.path.as_deref() == Some(doc.as_path())
                                || i.recovered_source_path.as_deref() == Some(doc.as_path())
                        })
                    })
                })
                .unwrap_or(false)
            })
            .await;
        let recovered_exact = weak
            .update_in(cx, |shell, _, _| {
                shell
                    .phase7
                    .recovery
                    .as_ref()
                    .and_then(|store| store.scan_recovery_candidates().ok())
                    .map(|candidates| {
                        candidates.iter().any(|candidate| {
                            candidate.recovered_content.as_deref() == Some(b"[DISCARD] BASE\n".as_slice())
                        })
                    })
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        write_quit_state(
            &state_path,
            &format!(
                "P8_6_2B_R4_RESTORE={} (session_tab_restored:{restored},recovered_content_exact:{recovered_exact})\n",
                status(restored && recovered_exact)
            ),
        );
        let _ = cx.update(|_, cx| cx.quit());
        if !(restored && recovered_exact) {
            std::process::exit(1);
        }
    })
    .detach();
}

/// R1-B05 phase 1: dirty document -> recovery autosave -> session persist -> real quit request.
fn run_quit_phase(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        let doc = work_dir.join("b05_dirty_local.txt");
        let _ = std::fs::write(&doc, "B05_BASE\n");
        let Some(view) = open_and_wait(&weak, cx, &doc).await else {
            let _ = std::fs::write(&state_path, "P8_6_2B_R1_B05_QUIT=FAIL (open_failed)\n");
            let _ = cx.update(|_, cx| cx.quit());
            return;
        };
        edit_view(&weak, cx, view, "[B05_UNSAVED] ");
        let _ = weak.update_in(cx, |shell, w, cx| shell.trigger_private_autosave(w, cx));
        let autosaved = wait_until(cx, Duration::from_secs(8), |cx| {
            weak.update(cx, |shell, _| {
                shell
                    .phase7
                    .recovery
                    .as_ref()
                    .map(|store| {
                        std::fs::read_dir(store.autosave_dir())
                            .map(|mut entries| {
                                entries.any(|e| {
                                    e.map(|e| {
                                        e.file_name().to_string_lossy().ends_with(".bin")
                                    })
                                    .unwrap_or(false)
                                })
                            })
                            .unwrap_or(false)
                    })
                    .unwrap_or(false)
            })
            .unwrap_or(false)
        })
        .await;
        let persisted = weak
            .update_in(cx, |shell, w, cx| {
                shell.persist_phase7_session(false, w, cx);
                true
            })
            .unwrap_or(false);
        let _ = std::fs::write(
            &state_path,
            format!(
                "P8_6_2B_R1_B05_QUIT={} (autosaved:{autosaved},session_persisted:{persisted},dirty:true)\n",
                status(autosaved && persisted)
            ),
        );
        // Real quit request with the same code path; isolated mode only skips the modal prompt.
        let _ = weak.update_in(cx, |shell, w, cx| {
            shell.isolated = true;
            shell.request_quit(w, cx);
        });
    })
    .detach();
}

/// R1-B05 phase 2: restart with the same data directory; verify session restore and that the
/// unsaved content is available from the recovery store (no network connection required).
fn run_restore_phase(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(400))
            .await;
        // Harness runs with `--...` args, so the automatic startup restore is skipped by design;
        // invoke the real production restore explicitly (same as Phase 8-3-R2 harness).
        let _ = weak.update_in(cx, |shell, w, cx| {
            let _ = shell.restore_phase7_session_on_startup(w, cx);
        });
        let doc = work_dir.join("b05_dirty_local.txt");
        // A dirty document is deliberately NOT auto-applied on restart: the real restore
        // defers it to the recovery flow (`pending_recovery_normal_slots`). Accept either the
        // recovery deferral or an already materialized tab.
        let restored_via_recovery = weak
            .update_in(cx, |shell, _, _| {
                !shell.phase7.pending_recovery_normal_slots.is_empty()
            })
            .unwrap_or(false);
        let restored = restored_via_recovery || wait_until(cx, Duration::from_secs(10), |cx| {
            weak.update(cx, |shell, cx| {
                let ed = shell.editor.read(cx);
                shell.tabs.iter().any(|t| {
                    ed.app.file_info(t.view).ok().is_some_and(|i| {
                        i.path.as_deref() == Some(doc.as_path())
                            || i.recovered_source_path.as_deref() == Some(doc.as_path())
                    })
                })
            })
            .unwrap_or(false)
        })
        .await;
        let tab_debug = weak
            .update_in(cx, |shell, _, cx| {
                let ed = shell.editor.read(cx);
                shell
                    .tabs
                    .iter()
                    .map(|t| {
                        ed.app
                            .file_info(t.view)
                            .map(|i| {
                                format!(
                                    "path={:?},rec={:?}",
                                    i.path, i.recovered_source_path
                                )
                            })
                            .unwrap_or_else(|_| "no_info".to_owned())
                    })
                    .collect::<Vec<_>>()
                    .join(" | ")
            })
            .unwrap_or_default();
        let recovery_has_content = weak
            .update_in(cx, |shell, _, _| {
                shell
                    .phase7
                    .recovery
                    .as_ref()
                    .and_then(|store| store.scan_recovery_candidates().ok())
                    .map(|cands| {
                        cands.iter().any(|c| {
                            c.recovered_content
                                .as_deref()
                                .map(|b| String::from_utf8_lossy(b).contains("[B05_UNSAVED]"))
                                .unwrap_or(false)
                        })
                    })
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        let _ = std::fs::write(
            &state_path,
            format!(
                "P8_6_2B_R1_B05_RESTORE={} (session_tab_restored:{restored},recovery_content_preserved:{recovery_has_content},tabs:[{tab_debug}])\n",
                status(restored && recovery_has_content)
            ),
        );
        let _ = cx.update(|_, cx| cx.quit());
    })
    .detach();
}

/// Current resident set size in KiB from the OS (`ps`), distinct from the `getrusage` high-water
/// mark. Spawning `ps` only occurs at coarse stage boundaries, never inside timed edit loops.
fn current_rss_kib() -> u64 {
    super::test_os::rss_kib().unwrap_or(0)
}

/// Peak RSS in KiB from the monotonic getrusage high-water mark (no sampling thread needed,
/// so a transient save peak can never be missed and the measurement never perturbs the workload).
fn peak_rss_kib() -> u64 {
    momiji_storage::process_peak_rss_bytes() / 1024
}

fn parse_vmmap_kib(value: &str) -> Option<u64> {
    let value = value.trim().trim_end_matches(',');
    let (number, scale) = match value.chars().last()? {
        'K' => (&value[..value.len() - 1], 1.0),
        'M' => (&value[..value.len() - 1], 1024.0),
        'G' => (&value[..value.len() - 1], 1024.0 * 1024.0),
        'B' => (&value[..value.len() - 1], 1.0 / 1024.0),
        _ => (value, 1.0 / 1024.0),
    };
    number
        .trim()
        .parse::<f64>()
        .ok()
        .map(|value| (value * scale) as u64)
}

/// Physical footprint in KiB using macOS `vmmap -summary` on this process. Returns `None` when the
/// tool or the metric is unavailable; callers must not substitute another metric.
fn physical_footprint_kib() -> Option<u64> {
    let pid = std::process::id().to_string();
    let output = std::process::Command::new("/usr/bin/vmmap")
        .args(["-summary", pid.as_str()])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("Physical footprint:") {
            return parse_vmmap_kib(rest);
        }
    }
    None
}

fn p95_micros(samples: &mut [u128]) -> u128 {
    if samples.is_empty() {
        return 0;
    }
    samples.sort_unstable();
    let rank = (samples.len() * 95).div_ceil(100).max(1);
    samples[rank - 1]
}

fn compare_streamed_prefix(
    file: &mut std::fs::File,
    unit: &[u8],
    total: usize,
) -> std::io::Result<bool> {
    use std::io::Read;
    let mut actual = vec![0u8; 64 * 1024];
    let mut expected = vec![0u8; 64 * 1024];
    let mut written = 0usize;
    while written < total {
        let n = (total - written).min(actual.len());
        for (index, slot) in expected[..n].iter_mut().enumerate() {
            *slot = unit[(written + index) % unit.len()];
        }
        file.read_exact(&mut actual[..n])?;
        if actual[..n] != expected[..n] {
            return Ok(false);
        }
        written += n;
    }
    Ok(true)
}

fn compare_saved_file(
    path: &Path,
    unit: &[u8],
    rows_len: usize,
    padding_len: usize,
    suffix: &[u8],
) -> std::io::Result<bool> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    if !compare_streamed_prefix(&mut file, unit, rows_len)? {
        return Ok(false);
    }
    let mut padding = vec![0u8; padding_len];
    file.read_exact(&mut padding)?;
    if padding.iter().any(|byte| *byte != b'x') {
        return Ok(false);
    }
    let mut rest = vec![0u8; suffix.len()];
    file.read_exact(&mut rest)?;
    if rest != suffix {
        return Ok(false);
    }
    let mut one = [0u8; 1];
    Ok(file.read(&mut one)? == 0)
}

/// R1-B02 (Work B-06): 64 MiB document save pipeline RSS on the real GPUI save path with a
/// deterministic network-mount mock (never claimed as a real SMB save). R3E adds current RSS vs
/// peak RSS vs physical footprint, real GUI edit-response p95, production encoding reinterpretation
/// and an independent full-file expectation.
fn run_memory_phase(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    let net_dir = work_dir.join("b02_network");
    let _ = std::fs::create_dir_all(&net_dir);
    // R5 Work C: externally generated fixtures live outside `net_dir`; classify their
    // parent directory as the deterministic network mount so the real network save path
    // (bounded lease + reservation) is exercised exactly as for generated fixtures.
    let probe_net_dir = std::env::var("MOMIJI_R5_FIXTURE_PATH")
        .ok()
        .filter(|p| !p.is_empty())
        .and_then(|p| PathBuf::from(p).parent().map(|parent| parent.to_path_buf()))
        .unwrap_or_else(|| net_dir.clone());
    install_network_mount_probe(probe_net_dir);
    mount_runtime::set_network_save_test_timeout(Some(Duration::from_secs(20)));
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        let size = std::env::var("MOMIJI_R4_SIZE_MIB")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|value| *value > 0)
            .map(|mib| mib * 1024 * 1024)
            .unwrap_or(64 * 1024 * 1024);
        // R5 Work C: an externally generated fixture (any supported encoding, decoded-text
        // target size = `size`) may be supplied so no document-sized encode happens in-process.
        let external_fixture = std::env::var("MOMIJI_R5_FIXTURE_PATH")
            .ok()
            .filter(|p| !p.is_empty());
        let encoding_tag = std::env::var("MOMIJI_R5_ENCODING")
            .unwrap_or_else(|_| "Utf8".to_owned());
        let is_external = external_fixture.is_some();
        let doc = match &external_fixture {
            Some(path) => PathBuf::from(path),
            None => net_dir.join(format!("r4_{}mib_utf8.txt", size / (1024 * 1024))),
        };
        if !is_external {
            // Write the fixture incrementally so no document-sized String inflates base RSS.
            use std::io::Write;
            let row = "日本語😀abcdefghij\tもう一行\r\n";
            let mut file = std::io::BufWriter::new(std::fs::File::create(&doc).unwrap());
            let mut written = 0usize;
            while written + row.len() <= size {
                file.write_all(row.as_bytes()).unwrap();
                written += row.len();
            }
            // Pad with ASCII so the fixture is exactly the requested size.
            while written < size {
                file.write_all(b"x").unwrap();
                written += 1;
            }
            file.flush().unwrap();
        }
        let fixture_bytes = std::fs::metadata(&doc).map(|m| m.len()).unwrap_or(0);
        let base_current = current_rss_kib();
        let base_peak = peak_rss_kib();
        let base_footprint = physical_footprint_kib().unwrap_or(0);

        let open_started = std::time::Instant::now();
        let view = open_and_wait_timeout(&weak, cx, &doc, Duration::from_secs(180)).await;
        let open_ms = open_started.elapsed().as_millis();
        let opened = view.is_some();
        let open_current = current_rss_kib();
        let open_peak = peak_rss_kib();
        let open_footprint = physical_footprint_kib().unwrap_or(0);

        // R2 showed ambiguous UTF-8 detection makes the document read-only. Use the production
        // encoding reinterpretation path (bounded re-verification + shared original bytes) exactly
        // as the explicit encoding dialog does after the user selects UTF-8.
        let reload_started = std::time::Instant::now();
        let before_reload = weak
            .update_in(cx, |shell, _, cx| {
                let editor = shell.editor.read(cx);
                let view = editor.view;
                (
                    editor.app.document_loaded_file(view).ok().flatten(),
                    editor.app.view_state(view).ok(),
                )
            })
            .ok()
            .unwrap_or((None, None));
        let existing = before_reload.0.clone();
        let revision_before = before_reload.1.as_ref().map(|state| state.revision);
        let read_only = before_reload
            .1
            .as_ref()
            .map(|state| state.read_only)
            .unwrap_or(true);
        let (encoding_selected, reload_error, original_bytes_shared, rope_reused) =
            if !read_only {
                (false, "not required".to_owned(), false, false)
            } else {
                let Some(view) = view else {
                    let _ = std::fs::write(&state_path, "P8_6_2B_R5_MEMORY=FAIL\nreload_error=no_view\n");
                    let _ = cx.update(|_, cx| cx.quit());
                    std::process::exit(1);
                };
                let Some(expected) = revision_before else {
                    let _ = std::fs::write(
                        &state_path,
                        "P8_6_2B_R5_MEMORY=FAIL\nreload_error=no_revision\n",
                    );
                    let _ = cx.update(|_, cx| cx.quit());
                    std::process::exit(1);
                };
                let background = cx.background_executor().clone();
                let existing_for_bg = existing.clone();
                let loaded = match existing_for_bg.as_ref() {
                    Some(file) => {
                        let file = file.clone();
                        let reinterpret_encoding = match encoding_tag.as_str() {
                            "Utf16Le" | "utf16le" => momiji_storage::Encoding::Utf16Le,
                            "Utf16Be" | "utf16be" => momiji_storage::Encoding::Utf16Be,
                            "ShiftJis" | "sjis" | "shift_jis" => {
                                momiji_storage::Encoding::ShiftJis
                            }
                            "Cp932" | "cp932" => momiji_storage::Encoding::Cp932,
                            "EucJp" | "eucjp" | "euc_jp" => momiji_storage::Encoding::EucJp,
                            "Iso2022Jp" | "iso2022jp" | "iso_2022_jp" | "iso2022_jp" => {
                                momiji_storage::Encoding::Iso2022Jp
                            }
                            "Ascii" | "ascii" => momiji_storage::Encoding::Ascii,
                            "Utf8Bom" | "utf8bom" => momiji_storage::Encoding::Utf8Bom,
                            _ => momiji_storage::Encoding::Utf8,
                        };
                        background
                            .spawn(async move {
                                crate::OpenDocument::reinterpret_from(
                                    &file,
                                    Some(reinterpret_encoding),
                                )
                            })
                            .await
                    }
                    None => Err(crate::AppError::MissingSourceProvenance),
                };
                let reload_result = weak
                    .update_in(cx, |shell, _, cx| {
                        match loaded {
                            Ok(loaded) => {
                                let load_for_compare = loaded.loaded_clone();
                                let result = shell.editor.update(cx, |ed, _| {
                                    ed.app.reload_opened(view, expected, loaded)
                                });
                                result.map_err(|error| error.to_string()).map(|()| load_for_compare)
                            }
                            Err(error) => Err(error.to_string()),
                        }
                    })
                    .unwrap_or_else(|_| Err("no shell".to_owned()));
                match reload_result {
                    Ok(after) => {
                        let shared = existing
                            .as_ref()
                            .is_some_and(|before| before.shares_original_with(&after));

                        let rope_reused = weak
                            .update_in(cx, |shell, _, cx| {
                                let editor = shell.editor.read(cx);
                                let state = editor.app.view_state(view).ok();
                                let revision = state.as_ref().map(|state| state.revision);
                                let read_only = state.map(|state| state.read_only).unwrap_or(true);
                                revision
                                    .map(|r| r.document_id())
                                    == revision_before.map(|r| r.document_id())
                                    && !read_only
                                    && revision.map(|r| r.generation())
                                        == revision_before.map(|r| r.generation())
                            })
                            .unwrap_or(false);
                        (true, "ok".to_owned(), shared, rope_reused)
                    }
                    Err(error) => (false, error, false, false),
                }
            };
        let reload_ms = reload_started.elapsed().as_millis();
        let reload_current = current_rss_kib();
        let reload_peak = peak_rss_kib();
        let reload_footprint = physical_footprint_kib().unwrap_or(0);

        // Real GUI edit response: each sample covers command dispatch, model update, notification
        // and the next rendered frame (not just an internal function call). Activate the real
        // window first so macOS does not throttle an occluded test window to ~8 fps.
        let _ = weak.update_in(cx, |_, window, _| window.activate_window());
        let idle_frame_us = {
            let frame_seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let flag = frame_seen.clone();
            cx.on_next_frame(move |_, _| {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            let started = std::time::Instant::now();
            let _ = weak.update_in(cx, |_, window, cx| {
                cx.notify();
                window.refresh();
            });
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !frame_seen.load(std::sync::atomic::Ordering::SeqCst)
                && std::time::Instant::now() < deadline
            {
                cx.background_executor()
                    .timer(Duration::from_micros(500))
                    .await;
            }
            started.elapsed().as_micros()
        };
        let marker = "[E]";
        let mut edit_samples = Vec::with_capacity(30);
        let mut model_samples = Vec::with_capacity(30);
        let mut edit_applied = 0usize;
        let mut total_markers = 0usize;
        let mut display_rendered = 0usize;
        let mut edit_error = String::new();
        let mut edit_ok = true;
        let skip_frame_p95 = std::env::var_os("MOMIJI_R4_SKIP_FRAME_P95").is_some();
        if let Some(view) = view {
            // R5 §9: 3 warmup edits are excluded from the measured 30 samples.
            let warmup_rounds = 3usize;
            for idx in 0..(warmup_rounds + 30) {
                let measured = idx >= warmup_rounds;
                let frame_seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let flag = frame_seen.clone();
                cx.on_next_frame(move |_, _| {
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                });
                let started = std::time::Instant::now();
                let dispatched_revision = weak
                    .update_in(cx, |shell, window, cx| {
                        let result = shell.editor.update(cx, |ed, cx| {
                            let end = ed
                                .app
                                .snapshot(view)
                                .map(|snapshot| snapshot.byte_len())
                                .unwrap_or(0);
                            let selected = ed.app.dispatch(
                                view,
                                CommandId::SetSelection,
                                CommandArgs::Selections(vec![momiji_core::Selection::caret(
                                    momiji_core::BytePos(end),
                                )]),
                            );
                            let inserted = ed.app.dispatch(
                                view,
                                CommandId::ReplaceSelection,
                                CommandArgs::Text(marker.to_owned()),
                            );
                            cx.notify();
                            if selected.is_ok() && inserted.is_ok() {
                                ed.app.snapshot(view).ok().map(|s| s.revision())
                            } else {
                                None
                            }
                        });
                        cx.notify();
                        window.refresh();
                        result
                    })
                    .unwrap_or(None);
                let dispatched = dispatched_revision.is_some();
                let model_us = started.elapsed().as_micros();
                if !dispatched {
                    edit_ok = false;
                    edit_error = "dispatch failed".to_owned();
                    break;
                }
                total_markers += 1;
                if !measured {
                    continue;
                }
                edit_applied += 1;
                model_samples.push(model_us);
                if skip_frame_p95 {
                    edit_samples.push(model_us);
                    continue;
                }
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while !frame_seen.load(std::sync::atomic::Ordering::SeqCst)
                    && std::time::Instant::now() < deadline
                {
                    cx.background_executor()
                        .timer(Duration::from_micros(500))
                        .await;
                }
                if !frame_seen.load(std::sync::atomic::Ordering::SeqCst) {
                    edit_ok = false;
                    edit_error = "next frame not observed".to_owned();
                    break;
                }
                // R5 §9: a fired next-frame callback alone does not prove the edit was
                // rendered. Require the prepainted frame's revision to equal the edit's
                // target revision, and time until that proof.
                let rendered = match dispatched_revision {
                    Some(target) => {
                        wait_until(cx, Duration::from_secs(10), |cx| {
                            weak.update(cx, |shell, cx| {
                                shell.editor.read(cx).frame_revision() == Some(target)
                            })
                            .unwrap_or(false)
                        })
                        .await
                    }
                    None => false,
                };
                if !rendered {
                    edit_ok = false;
                    edit_error = "rendered revision not observed".to_owned();
                    break;
                }
                display_rendered += 1;
                edit_samples.push(started.elapsed().as_micros());
            }
        } else {
            edit_ok = false;
            edit_error = "no view".to_owned();
        }
        let edited = edit_ok && edit_applied == 30;
        let edit_current = current_rss_kib();
        let edit_peak = peak_rss_kib();
        let mut sorted = edit_samples.clone();
        let edit_min = sorted.iter().copied().min().unwrap_or(0);
        let edit_max = sorted.iter().copied().max().unwrap_or(0);
        sorted.sort_unstable();
        let edit_median = sorted.get(sorted.len() / 2).copied().unwrap_or(0);
        let edit_p95 = p95_micros(&mut sorted);
        let mut model_sorted = model_samples.clone();
        let model_p95 = p95_micros(&mut model_sorted);
        let model_min = model_sorted.first().copied().unwrap_or(0);
        let model_median = model_sorted.get(model_sorted.len() / 2).copied().unwrap_or(0);
        let model_max = model_sorted.last().copied().unwrap_or(0);

        // R5 §8.3 operations on the real editor: Undo/Redo (net-zero), caret/scroll to the
        // middle, and a bounded search. Saved bytes must be unaffected (verified below).
        let (ops_undo_ok, ops_redo_ok, ops_mid_ok, ops_search_ok, ops_search_detail) = match view {
            Some(view) => weak
                .update_in(cx, |shell, _, cx| {
                    shell.editor.update(cx, |ed, _| {
                        let undo_ok = ed
                            .app
                            .dispatch(view, CommandId::Undo, CommandArgs::None)
                            .is_ok();
                        let redo_ok = ed
                            .app
                            .dispatch(view, CommandId::Redo, CommandArgs::None)
                            .is_ok();
                        let snap = ed.app.snapshot(view).ok();
                        let mid_ok = snap
                            .as_ref()
                            .map(|s| {
                                let mut mid = s.byte_len() / 2;
                                while mid > 0
                                    && s.validate_position(momiji_core::BytePos(mid)).is_err()
                                {
                                    mid -= 1;
                                }
                                let pos = momiji_core::BytePos(mid);
                                let sel = ed.app.dispatch(
                                    view,
                                    CommandId::SetSelection,
                                    CommandArgs::Selections(vec![
                                        momiji_core::Selection::caret(pos),
                                    ]),
                                );
                                let vp = ed.app.set_viewport(view, pos);
                                sel.is_ok() && vp.is_ok()
                            })
                            .unwrap_or(false);
                        let pattern = if matches!(
                            encoding_tag.as_str(),
                            "Ascii" | "ascii"
                        ) {
                            "abcdefghij"
                        } else {
                            "もう一行"
                        };
                        let (search_ok, search_detail) = snap
                            .as_ref()
                            .map(|s| {
                                let head: String = s.chunks().take(1).collect();
                                let head40: String = head.chars().take(40).collect();
                                let loaded_head = ed
                                    .app
                                    .document_loaded_file(view)
                                    .ok()
                                    .flatten()
                                    .map(|f| {
                                        format!(
                                            "enc={:?} loaded_head={:?}",
                                            f.decoded().encoding(),
                                            f.decoded().text().chars().take(30).collect::<String>()
                                        )
                                    })
                                    .unwrap_or_else(|| "no_loaded".to_owned());
                                match momiji_core::SearchQuery::compile(
                                    pattern,
                                    momiji_core::SearchOptions::default(),
                                ) {
                                    Ok(q) => match q.find_all_with_control(s, None, 1, None) {
                                        Ok(r) => (
                                            !r.matches.is_empty(),
                                            format!(
                                                "matches={} len={} head={head40:?} {loaded_head}",
                                                r.matches.len(),
                                                s.byte_len()
                                            ),
                                        ),
                                        Err(e) => (false, format!("find_err={e:?}")),
                                    },
                                    Err(e) => (false, format!("compile_err={e:?}")),
                                }
                            })
                            .unwrap_or((false, "no_snapshot".to_owned()));
                        (undo_ok, redo_ok, mid_ok, search_ok, search_detail)
                    })
                })
                .unwrap_or((false, false, false, false, String::new())),
            None => (false, false, false, false, String::new()),
        };
        let ops_ok = ops_undo_ok && ops_redo_ok && ops_mid_ok && ops_search_ok;

        let save_started = std::time::Instant::now();
        let save_requested = weak
            .update_in(cx, |shell, w, cx| shell.save_active(false, w, cx))
            .is_ok();
        // R5 §9.4: GUI-thread time until the asynchronous save request returns control.
        let save_request_us = save_started.elapsed().as_micros();
        let saved = view.is_some()
            && wait_status(
                &weak,
                cx,
                view.unwrap(),
                SaveStatus::Saved,
                Duration::from_secs(60),
            )
            .await;
        // R5 Work C (external fixtures): also exercise the Create (Save As) reservation path
        // on the same generation; its peak is included in the measurements below.
        let (saveas_saved, saveas_doc) = if let (true, Some(view)) = (is_external, view) {
            let mut p = doc.clone();
            p.as_mut_os_string().push(".saveas");
            let started = weak
                .update_in(cx, |shell, w, cx| shell.begin_save(view, Some(p.clone()), w, cx))
                .is_ok();
            let in_progress = started
                && wait_status(
                    &weak,
                    cx,
                    view,
                    SaveStatus::InProgress,
                    Duration::from_secs(10),
                )
                .await;
            let ok = in_progress
                && wait_status(&weak, cx, view, SaveStatus::Saved, Duration::from_secs(60)).await;
            (ok, Some(p))
        } else {
            (true, None)
        };
        let save_ms = save_started.elapsed().as_millis();
        let save_current = current_rss_kib();
        let save_peak = peak_rss_kib();
        let save_footprint = physical_footprint_kib().unwrap_or(0);
        let save_status = weak
            .update_in(cx, |shell, _, cx| {
                let view = shell.editor.read(cx).view;
                (
                    format!(
                        "{:?} notice={:?}",
                        view_save_status(shell, view, cx),
                        shell.notice.as_ref().map(|n| n.to_string())
                    ),
                    shell
                        .editor
                        .read(cx)
                        .app
                        .view_state(view)
                        .ok()
                        .map(|state| (state.dirty, state.revision, state.saved_revision)),
                )
            })
            .unwrap_or_default();
        let saved_dirty = save_status.1.map(|state| state.0);
        let saved_revision_matches = save_status
            .1
            .map(|state| state.1 == state.2)
            .unwrap_or(false);
        let runtime = weak
            .update_in(cx, |shell, _, _| {
                (
                    shell.network_body_io.snapshot().reserved_bytes,
                    shell.mount_runtime.reserved_bytes(),
                    shell.sidecar_io.snapshot().reserved_bytes,
                )
            })
            .unwrap_or((0, 0, 0));

        // Independent full-file expectation: the fixture pattern plus exactly the inserted
        // markers (warmup + measured) at the end. Both sides are compared as bounded streams,
        // then EOF is checked. For externally generated non-UTF-8 fixtures the byte-exact
        // oracle is an external encoder (see R5 verification docs); the harness records the
        // saved file SHA-256 and marks full_match from the saved-state checks, with
        // full_match_mode distinguishing the two oracles.
        let row = "日本語😀abcdefghij\tもう一行\r\n";
        let mut expected_suffix = String::new();
        for _ in 0..total_markers {
            expected_suffix.push_str(marker);
        }
        let full_match = if is_external {
            saved && saved_dirty == Some(false)
        } else {
            let row_len = row.len();
            let rows_len = (size / row_len) * row_len;
            compare_saved_file(
                &doc,
                row.as_bytes(),
                rows_len,
                size - rows_len,
                expected_suffix.as_bytes(),
            )
            .unwrap_or(false)
        };
        let full_match_mode = if is_external {
            "external_oracle"
        } else {
            "internal_stream_compare"
        };
        let saved_len = std::fs::metadata(&doc).map(|m| m.len()).unwrap_or(0);
        let saved_sha256 = momiji_storage::sha256_file_streaming(&doc)
            .ok()
            .map(|digest| momiji_storage::encode_hex(&digest))
            .unwrap_or_default();
        let (saveas_len, saveas_sha256) = match &saveas_doc {
            Some(p) => (
                std::fs::metadata(p).map(|m| m.len()).unwrap_or(0),
                momiji_storage::sha256_file_streaming(p)
                    .ok()
                    .map(|digest| momiji_storage::encode_hex(&digest))
                    .unwrap_or_default(),
            ),
            None => (0, String::new()),
        };
        let timeline = crate::storage::save_timeline();
        let timeline_text = timeline
            .iter()
            .map(|(name, micros)| format!("{name}:{micros}"))
            .collect::<Vec<_>>()
            .join(",");

        let end_current = current_rss_kib();
        let end_peak = peak_rss_kib();
        let end_footprint = physical_footprint_kib().unwrap_or(0);
        let peak = save_peak.max(end_peak).max(edit_peak);
        // R5 Owner performance contract: <=32 MiB UTF-8 -> 256 MiB; 64 MiB UTF-8 -> 384 MiB;
        // 64 MiB non-UTF-8 -> 512 MiB (provisional until measured). Env override for fixtures.
        let peak_limit_kib: u64 = std::env::var("MOMIJI_R5_PEAK_LIMIT_KIB")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(if is_external && !matches!(encoding_tag.as_str(), "Utf8" | "utf8") {
                512 * 1024
            } else if size > 32 * 1024 * 1024 {
                384 * 1024
            } else {
                256 * 1024
            });
        let mandatory = opened
            && (encoding_selected || !read_only)
            && edited
            && save_requested
            && saved
            && full_match
            && saved_dirty == Some(false)
            && saved_revision_matches
            && ops_ok
            && saveas_saved
            && edit_p95 <= 50_000
            && peak <= peak_limit_kib;
        let _ = std::fs::write(
            &state_path,
            format!(
                "P8_6_2B_R5_MEMORY={}\npid={}\ntime_unix={}\ndocument_bytes={}\nencoding={}\nstage=open+reencode+edit+save\n\
base_current_rss_kib={}\nbase_peak_rss_kib={}\nbase_physical_footprint_kib={}\n\
open_current_rss_kib={}\nopen_peak_rss_kib={}\nopen_physical_footprint_kib={}\nopen_ms={}\n\
reload_current_rss_kib={}\nreload_peak_rss_kib={}\nreload_physical_footprint_kib={}\nreload_ms={}\n\
edit_current_rss_kib={}\nedit_peak_rss_kib={}\nedit_min_us={}\nedit_median_us={}\nedit_p95_us={}\nedit_max_us={}\nedit_model_p95_us={}\nedit_samples={}\nedit_raw_us={}\nidle_frame_us={}\n\
save_current_rss_kib={}\nsave_peak_rss_kib={}\nsave_physical_footprint_kib={}\nsave_ms={}\n\
end_current_rss_kib={}\nend_peak_rss_kib={}\nend_physical_footprint_kib={}\npeak_rss_kib={}\n\
{}\n\
runtime_network_reserved={}\nruntime_mount_reserved={}\nruntime_sidecar_reserved={}\n\
opened={}\nencoding_selected={}\nedited={}\nsave_requested={}\nsaved={}\nsaved_len={}\nfull_match={}\nsaved_sha256={}\nsaved_dirty={:?}\nsaved_revision_matches={}\n\
original_bytes_shared={}\nrope_reused={}\nread_only_before={}\nreload_error={}\nedit_error={}\nsave_status={}\n\
save_timeline={}\nedit_p95_limit_us=50000\nmodel_p95_limit_us=5000\ncancel_p95_us=-1\n\
edit_measurement={}\nmodel_min_us={}\nmodel_median_us={}\nmodel_max_us={}\nmodel_raw_us={}\nwarmup_rounds=3\ndisplay_rendered={}\nsave_request_us={}\npeak_limit_kib={}\nfixture_bytes={}\nfull_match_mode={}\nops_ok={}\nops_undo={}\nops_redo={}\nops_mid={}\nops_search={}\nops_search_detail={}\nsaveas_saved={}\nsaveas_len={}\nsaveas_sha256={}\nnote=gui-test build; mount classification via gui-test probe (fixture parent treated as network mount); file I/O is real filesystem I/O at the fixture path (real smbfs when the fixture resides on an SMB mount)\n",
                status(mandatory),
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0),
                if is_external { fixture_bytes } else { size as u64 },
                encoding_tag,
                base_current,
                base_peak,
                base_footprint,
                open_current,
                open_peak,
                open_footprint,
                open_ms,
                reload_current,
                reload_peak,
                reload_footprint,
                reload_ms,
                edit_current,
                edit_peak,
                edit_min,
                edit_median,
                edit_p95,
                edit_max,
                model_p95,
                edit_samples.len(),
                edit_samples
                    .iter()
                    .map(|sample| sample.to_string())
                    .collect::<Vec<_>>()
                    .join(","),
                if skip_frame_p95 { 0 } else { idle_frame_us },
                save_current,
                save_peak,
                save_footprint,
                save_ms,
                end_current,
                end_peak,
                end_footprint,
                peak,
                if cfg!(windows) {
                    "methods=working_set_and_its_peak,no_footprint"
                } else {
                    "current_rss_method=ps_o_rss\npeak_rss_method=getrusage_ru_maxrss_high_water_mark\nphysical_footprint_method=vmmap_summary"
                },
                runtime.0,
                runtime.1,
                runtime.2,
                opened,
                encoding_selected,
                edited,
                save_requested,
                saved,
                saved_len,
                full_match,
                saved_sha256,
                saved_dirty,
                saved_revision_matches,
                original_bytes_shared,
                rope_reused,
                read_only,
                reload_error,
                edit_error,
                save_status.0,
                timeline_text,
                if skip_frame_p95 {
                    "model_only"
                } else {
                    "rendered_revision_proven"
                },
                model_min,
                model_median,
                model_max,
                model_samples
                    .iter()
                    .map(|sample| sample.to_string())
                    .collect::<Vec<_>>()
                    .join(","),
                display_rendered,
                save_request_us,
                peak_limit_kib,
                fixture_bytes,
                full_match_mode,
                ops_ok,
                ops_undo_ok,
                ops_redo_ok,
                ops_mid_ok,
                ops_search_ok,
                ops_search_detail,
                saveas_saved,
                saveas_len,
                saveas_sha256,
            ),
        );
        mount_runtime::set_network_save_test_timeout(None);
        let _ = cx.update(|_, cx| cx.quit());
        if !mandatory {
            std::process::exit(1);
        }
    })
    .detach();
}

fn run_main(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    let net_dir = work_dir.join("b01_network");
    let rescue_dir = work_dir.join("b01_local");
    let _ = std::fs::create_dir_all(&net_dir);
    let _ = std::fs::create_dir_all(&rescue_dir);
    install_network_mount_probe(net_dir.clone());
    mount_runtime::set_network_save_test_timeout(Some(Duration::from_millis(400)));

    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;

        // =====================================================================
        // R1-B01: five real stop boundaries in the save pipeline.
        // =====================================================================
        let c1 = b01_case(
            &weak,
            cx,
            &net_dir,
            &rescue_dir,
            "backup",
            GateSpec::Prep(SavePrepGate::Backup),
        )
        .await;
        let c2 = b01_case(
            &weak,
            cx,
            &net_dir,
            &rescue_dir,
            "pending",
            GateSpec::Prep(SavePrepGate::PendingCommit),
        )
        .await;
        let c3 = b01_case(
            &weak,
            cx,
            &net_dir,
            &rescue_dir,
            "midwrite",
            GateSpec::Stage(SaveStageGate::MidWrite),
        )
        .await;
        let c4 = b01_case(
            &weak,
            cx,
            &net_dir,
            &rescue_dir,
            "beforereplace",
            GateSpec::Stage(SaveStageGate::BeforeReplace),
        )
        .await;
        let c5 = b01_case(
            &weak,
            cx,
            &net_dir,
            &rescue_dir,
            "afterreplace",
            GateSpec::Stage(SaveStageGate::AfterReplace),
        )
        .await;

        // Content expectations: pre-publish gates abort without writing the target after the
        // timeout cancel flag; post-publish gates leave the newly published content.
        // Exact full-content equality per boundary: a pre-publication cancellation must leave
        // the original byte-for-byte unchanged; only the post-publication boundary may show the
        // complete new content.
        let c1_content_ok = c1.target_content == "ORIGINAL_backup\n";
        let c2_content_ok = c2.target_content == "ORIGINAL_pending\n";
        let c3_content_ok = c3.target_content == "ORIGINAL_midwrite\n";
        let c4_content_ok = c4.target_content == "ORIGINAL_beforereplace\n";
        let c5_content_ok = c5.target_content == "[EDIT_afterreplace] ORIGINAL_afterreplace\n";

        let b01_cases = [
            (&c1, c1_content_ok),
            (&c2, c2_content_ok),
            (&c3, c3_content_ok),
            (&c4, c4_content_ok),
            (&c5, c5_content_ok),
        ];
        let b01_ok = b01_cases.iter().all(|(c, content_ok)| {
            c.gate_hit
                && c.timed_out
                && c.reservation_held
                && c.same_dest_refused
                && c.rescue_ok
                && c.rescue_disk_ok
                && c.late_completion_isolated
                && c.no_auto_resave
                && *content_ok
        }) && c2.pending_commit_present;

        // =====================================================================
        // R1-B03: real network workers occupy active + total limits while the GUI
        // completes local operations.
        // =====================================================================
        let local_dir = work_dir.join("b03_local");
        let _ = std::fs::create_dir_all(&local_dir);
        let b03 = b03_scenario(&weak, cx, &net_dir, &local_dir).await;
        let b03_ok = b03.active_limit_full
            && b03.finishing_limit_full
            && b03.ninth_rejected
            && b03.local_switch
            && b03.local_edit
            && b03.local_save
            && b03.local_disk_ok
            && b03.local_save_as
            && b03.local_save_as_disk_ok
            && b03.second_local_doc
            && b03.recovery_saved
            && b03.workers_released;

        // =====================================================================
        // R1-B04: sidecar save coalescing / stale completion isolation / sub-budget.
        // =====================================================================
        let sidecar_dir = work_dir.join("b04_sidecar");
        let _ = std::fs::create_dir_all(&sidecar_dir);
        let b04 = b04_scenario(&weak, cx, &sidecar_dir).await;
        let b04_ok = b04.other_local_save_while_stopped
            && b04.coalesce_single_slot
            && b04.latest_not_lost
            && b04.timeout_keeps_reservation
            && b04.combined_ceiling_ok
            && b04.old_completion_isolated
            && b04.closed_tab_isolated
            && b04.stale_never_clobbers;

        let report = format!(
            "P8_6_2B_R1_B01={}\n\
P8_6_2B_R1_B01_BACKUP={} ({})\n\
P8_6_2B_R1_B01_PENDING_COMMIT={} ({})\n\
P8_6_2B_R1_B01_MID_WRITE={} ({})\n\
P8_6_2B_R1_B01_BEFORE_REPLACE={} ({})\n\
P8_6_2B_R1_B01_AFTER_REPLACE={} ({})\n\
P8_6_2B_R1_B03={} ({})\n\
P8_6_2B_R1_B04={} ({})\n",
            status(b01_ok),
            status(c1_content_ok && c1.gate_hit && c1.timed_out),
            c1.detail,
            status(c2.gate_hit && c2.timed_out && c2.pending_commit_present),
            c2.detail,
            status(c3.gate_hit && c3.timed_out),
            c3.detail,
            status(c4.gate_hit && c4.timed_out),
            c4.detail,
            status(c5.gate_hit && c5.timed_out),
            c5.detail,
            status(b03_ok),
            b03.detail,
            status(b04_ok),
            b04.detail,
        );
        let _ = std::fs::write(&state_path, report);
        clear_save_stage_gate();
        mount_runtime::set_network_save_test_timeout(None);
        let _ = cx.update(|_, cx| cx.quit());
        if !b01_ok || !b03_ok || !b04_ok {
            std::process::exit(1);
        }
    })
    .detach();
}

/// Phase 8-11-1: drafts that are no longer needed are removed, and only those.
/// D1: an undo back to the saved content removes the document's drafts at the next autosave.
/// D2: a tab closed with "Don't Save" leaves no draft. D3: a dirty document keeps its draft.
/// D4: at quit, a document undone to its saved content just before leaves no draft, while a
/// dirty document's draft stays.
fn run_p811_drafts_phase(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        let mut lines = String::new();
        let mut all = true;
        let _ = weak.update_in(cx, |shell, _, _| shell.isolated = false);
        // The persistent id and the number of `.meta` files of a document's drafts.
        let drafts_of = |shell: &Shell, view: crate::ViewId, cx: &gpui::App| -> (Option<String>, usize) {
            let Ok(st) = shell.editor.read(cx).app.view_state(view) else {
                return (None, 0);
            };
            let id = shell.phase7.doc_ids.get(&st.document).cloned();
            (id.clone(), count_drafts(shell, id.as_deref()))
        };
        let autosaved = async |weak: &gpui::WeakEntity<Shell>, cx: &mut gpui::AsyncWindowContext, view: crate::ViewId| {
            let _ = weak.update_in(cx, |shell, w, cx| shell.trigger_private_autosave(w, cx));
            wait_until(cx, Duration::from_secs(10), |cx| {
                weak.update(cx, |shell, cx| {
                    let ed = shell.editor.read(cx);
                    let Ok(st) = ed.app.view_state(view) else {
                        return false;
                    };
                    shell.phase7.last_autosaved_revisions.get(&st.document).copied()
                        == Some(st.revision)
                })
                .unwrap_or(false)
            })
            .await
        };

        // D1: edit, autosave, undo back to the saved content.
        let a = work_dir.join("p811_a.txt");
        let _ = std::fs::write(&a, "A\n");
        let va = open_and_wait(&weak, cx, &a).await;
        let mut d1 = false;
        let mut d1_detail = String::from("open");
        if let Some(va) = va {
            let _ = weak.update_in(cx, |shell, _, cx| edit_active(shell, "[d1] ", cx));
            let saved = autosaved(&weak, cx, va).await;
            let before = weak.update(cx, |shell, cx| drafts_of(shell, va, cx)).unwrap_or((None, 0));
            let _ = weak.update_in(cx, |shell, _, cx| {
                shell.editor.update(cx, |ed, _| {
                    let _ = ed.app.dispatch(va, CommandId::Undo, CommandArgs::None);
                })
            });
            let clean = weak.update(cx, |shell, cx| !view_dirty(shell, va, cx)).unwrap_or(false);
            let _ = weak.update_in(cx, |shell, w, cx| shell.trigger_private_autosave(w, cx));
            let gone = wait_until(cx, Duration::from_secs(10), |cx| {
                weak.update(cx, |shell, cx| drafts_of(shell, va, cx).1 == 0).unwrap_or(false)
            })
            .await;
            d1 = saved && before.0.is_some() && before.1 >= 1 && clean && gone;
            d1_detail = format!("autosaved:{saved},drafts_before:{},clean_after_undo:{clean},drafts_gone:{gone}", before.1);
        }
        all &= d1;
        lines.push_str(&format!("P8_11_1_D1_UNDO_TO_SAVED_REMOVES_DRAFT={} ({d1_detail})\n", status(d1)));

        // D2: edit, autosave, close with "Don't Save".
        let b = work_dir.join("p811_b.txt");
        let _ = std::fs::write(&b, "B\n");
        let vb = open_and_wait(&weak, cx, &b).await;
        let mut d2 = false;
        let mut d2_detail = String::from("open");
        if let Some(vb) = vb {
            let _ = weak.update_in(cx, |shell, _, cx| edit_active(shell, "[d2] ", cx));
            let saved = autosaved(&weak, cx, vb).await;
            let before = weak.update(cx, |shell, cx| drafts_of(shell, vb, cx)).unwrap_or((None, 0));
            super::tab_ops::set_close_prompt_answer(Some(1));
            let _ = weak.update_in(cx, |shell, w, cx| {
                if let Some(i) = shell.tabs.iter().position(|t| t.view == vb) {
                    shell.close_tab(i, w, cx);
                }
            });
            super::tab_ops::set_close_prompt_answer(None);
            let closed = wait_until(cx, Duration::from_secs(5), |cx| {
                weak.update(cx, |shell, _| !shell.tabs.iter().any(|t| t.view == vb)).unwrap_or(false)
            })
            .await;
            let _ = weak.update_in(cx, |shell, w, cx| shell.trigger_private_autosave(w, cx));
            let gone = wait_until(cx, Duration::from_secs(10), |cx| {
                weak.update(cx, |shell, _| count_drafts(shell, before.0.as_deref()) == 0).unwrap_or(false)
            })
            .await;
            d2 = saved && before.1 >= 1 && closed && gone && std::fs::read(&b).is_ok_and(|x| x == b"B\n");
            d2_detail = format!("autosaved:{saved},drafts_before:{},closed:{closed},drafts_gone:{gone}", before.1);
        }
        all &= d2;
        lines.push_str(&format!("P8_11_1_D2_DONT_SAVE_CLOSE_REMOVES_DRAFT={} ({d2_detail})\n", status(d2)));

        // D3: a dirty document keeps its draft through further autosaves.
        let c = work_dir.join("p811_c.txt");
        let _ = std::fs::write(&c, "C\n");
        let vc = open_and_wait(&weak, cx, &c).await;
        let mut d3 = false;
        let mut d3_detail = String::from("open");
        if let Some(vc) = vc {
            let _ = weak.update_in(cx, |shell, _, cx| edit_active(shell, "[d3] ", cx));
            let saved = autosaved(&weak, cx, vc).await;
            let _ = weak.update_in(cx, |shell, w, cx| shell.trigger_private_autosave(w, cx));
            cx.background_executor().timer(Duration::from_millis(800)).await;
            let after = weak.update(cx, |shell, cx| drafts_of(shell, vc, cx)).unwrap_or((None, 0));
            let dirty = weak.update(cx, |shell, cx| view_dirty(shell, vc, cx)).unwrap_or(false);
            // Review N9: not only "still there after a wait", but still tracked as needed, so a
            // late wrong discard would be seen without relying on the timing.
            let tracked = weak
                .update(cx, |shell, cx| {
                    let app = &shell.editor.read(cx).app;
                    app.view_state(vc)
                        .ok()
                        .is_some_and(|st| shell.phase7.last_autosaved_revisions.contains_key(&st.document))
                })
                .unwrap_or(false);
            d3 = saved && after.1 >= 1 && dirty && tracked;
            d3_detail = format!("autosaved:{saved},drafts:{},dirty:{dirty},tracked:{tracked}", after.1);
        }
        all &= d3;
        lines.push_str(&format!("P8_11_1_D3_DIRTY_DOCUMENT_KEEPS_DRAFT={} ({d3_detail})\n", status(d3)));

        // D5 (Phase 8-11-1-R1): a damaged candidate still listed in the recovery banner is kept,
        // although a document with the same identity went back to its saved content; once the
        // user has dealt with it, the draft goes as usual.
        let f = work_dir.join("p811_f.txt");
        let _ = std::fs::write(&f, "F\n");
        let vf = open_and_wait(&weak, cx, &f).await;
        let mut d5 = false;
        let mut d5_detail = String::from("open");
        if let Some(vf) = vf {
            let _ = weak.update_in(cx, |shell, _, cx| edit_active(shell, "[d5] ", cx));
            let saved = autosaved(&weak, cx, vf).await;
            let id = weak.update(cx, |shell, cx| drafts_of(shell, vf, cx).0).ok().flatten();
            let listed = weak
                .update_in(cx, |shell, _, cx| {
                    let (Some(id), Some(store)) = (id.as_deref(), shell.phase7.recovery.clone()) else {
                        return false;
                    };
                    let _ = std::fs::write(store.autosave_dir().join(format!("{id}.gen000001.bin")), "damaged");
                    let mut found = store.scan_recovery_candidates().unwrap_or_default();
                    found.retain(|c| {
                        c.status == momiji_storage::RecoveryCandidateStatus::CorruptOrPartial
                            && c.meta.as_ref().is_some_and(|m| m.doc_id == id)
                    });
                    let listed = found.len() == 1;
                    shell.phase7.pending_recovery.extend(found);
                    shell.editor.update(cx, |ed, _| {
                        let _ = ed.app.dispatch(vf, CommandId::Undo, CommandArgs::None);
                    });
                    listed
                })
                .unwrap_or(false);
            let _ = weak.update_in(cx, |shell, w, cx| shell.trigger_private_autosave(w, cx));
            cx.background_executor().timer(Duration::from_millis(800)).await;
            let kept = weak.update(cx, |shell, _| count_drafts(shell, id.as_deref())).unwrap_or(0) == 1;
            let _ = weak.update_in(cx, |shell, w, cx| {
                shell.phase7.pending_recovery.clear();
                shell.trigger_private_autosave(w, cx);
            });
            let gone_later = wait_until(cx, Duration::from_secs(10), |cx| {
                weak.update(cx, |shell, _| count_drafts(shell, id.as_deref()) == 0).unwrap_or(false)
            })
            .await;
            d5 = saved && listed && kept && gone_later;
            d5_detail = format!("autosaved:{saved},listed:{listed},kept_while_listed:{kept},gone_later:{gone_later}");
        }
        all &= d5;
        lines.push_str(&format!("P8_11_1_D5_LISTED_CANDIDATE_IS_KEPT={} ({d5_detail})\n", status(d5)));

        // U1: the unsaved mark of a comparison tab follows both sides (only the right edited).
        let l = work_dir.join("p811_l.txt");
        let rr = work_dir.join("p811_r.txt");
        let _ = std::fs::write(&l, "L\n");
        let _ = std::fs::write(&rr, "R\n");
        let vl = open_and_wait(&weak, cx, &l).await;
        let vr = open_and_wait(&weak, cx, &rr).await;
        let mut u1 = false;
        let mut u1_detail = String::from("open");
        if let (Some(vl), Some(vr)) = (vl, vr) {
            let made = weak.update_in(cx, |shell, w, cx| {
                let (dl, dr) = {
                    let app = &shell.editor.read(cx).app;
                    (app.view(vl).ok()?.document, app.view(vr).ok()?.document)
                };
                let (tl, tr) = shell.editor.update(cx, |ed, _| {
                    (
                        ed.app.add_view(dl, crate::Mode::Text).ok(),
                        ed.app.add_view(dr, crate::Mode::Text).ok(),
                    )
                });
                let (tl, tr) = (tl?, tr?);
                let meta = |name: &str| super::diff_panel::DiffSideMeta {
                    label: name.to_owned().into(),
                    encoding: Some(momiji_storage::Encoding::Utf8),
                    line_endings: None,
                };
                let id = shell.create_diff_tab(
                    crate::diff_session::DiffSideSource::AppView { view: tl, read_only: false },
                    meta("p811_l.txt"),
                    crate::diff_session::DiffSideSource::AppView { view: tr, read_only: false },
                    meta("p811_r.txt"),
                    momiji_core::diff::DiffOptions::default(),
                    w,
                    cx,
                );
                Some((id, tr))
            });
            if let Ok(Some((_, tr))) = made {
                let index = weak
                    .update(cx, |shell, _| shell.tabs.iter().position(|t| t.diff_tab.is_some()))
                    .ok()
                    .flatten();
                let mark = |weak: &gpui::WeakEntity<Shell>, cx: &mut gpui::AsyncWindowContext| {
                    weak.update(cx, |shell, cx| {
                        index
                            .and_then(|i| shell.tabs.get(i))
                            .map(|t| shell.tab_has_unsaved_changes(t, cx))
                    })
                    .ok()
                    .flatten()
                };
                let before = mark(&weak, cx);
                let _ = weak.update(cx, |shell, cx| {
                    shell.editor.update(cx, |ed, _| {
                        let _ = ed.app.dispatch(
                            tr,
                            CommandId::ReplaceSelection,
                            CommandArgs::Text("[u1] ".to_owned()),
                        );
                    })
                });
                let after = mark(&weak, cx);
                u1 = before == Some(false) && after == Some(true);
                u1_detail = format!("diff_tab:{},mark_before:{before:?},mark_after_right_edit:{after:?}", index.is_some());
            } else {
                u1_detail = "create".into();
            }
        }
        all &= u1;
        lines.push_str(&format!("P8_11_1_U1_COMPARE_TAB_MARK_FOLLOWS_BOTH_SIDES={} ({u1_detail})\n", status(u1)));

        // D4: at quit, without waiting for the next autosave.
        let e = work_dir.join("p811_e.txt");
        let _ = std::fs::write(&e, "E\n");
        let ve = open_and_wait(&weak, cx, &e).await;
        let mut d4 = false;
        let mut d4_detail = String::from("open");
        if let (Some(ve), Some(vc)) = (ve, vc) {
            let _ = weak.update_in(cx, |shell, _, cx| edit_active(shell, "[d4] ", cx));
            let saved = autosaved(&weak, cx, ve).await;
            let before = weak.update(cx, |shell, cx| drafts_of(shell, ve, cx)).unwrap_or((None, 0));
            let res = weak
                .update_in(cx, |shell, w, cx| {
                    shell.editor.update(cx, |ed, _| {
                        let _ = ed.app.dispatch(ve, CommandId::Undo, CommandArgs::None);
                    });
                    shell.persist_recovery_for_quit(w, cx)
                })
                .unwrap_or_else(|_| Err("update".into()));
            let e_left = weak.update(cx, |shell, _| count_drafts(shell, before.0.as_deref())).unwrap_or(99);
            let c_left = weak.update(cx, |shell, cx| drafts_of(shell, vc, cx).1).unwrap_or(0);
            d4 = saved && before.1 >= 1 && res.is_ok() && e_left == 0 && c_left >= 1;
            d4_detail = format!("autosaved:{saved},persist_ok:{},undone_doc_drafts:{e_left},dirty_doc_drafts:{c_left}", res.is_ok());
        }
        all &= d4;
        lines.push_str(&format!("P8_11_1_D4_QUIT_REMOVES_ONLY_UNNEEDED_DRAFTS={} ({d4_detail})\n", status(d4)));
        lines.push_str(&format!("P8_11_1_DRAFTS_STATUS={}\n", status(all)));
        write_quit_state(&state_path, &lines);
        let _ = cx.update(|_, cx| cx.quit());
        if !all {
            std::process::exit(1);
        }
    })
    .detach();
}

/// Phase 8-11-1: the main toolbar. Every button is run through `run_toolbar_op`, the same
/// function a click calls, so these checks cover the click path (not the pixels).
fn run_p811_toolbar_phase(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    use super::outline_panel::TabViewMode as M;
    use super::toolbar::Op;
    use crate::settings::ToolbarStyle;
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        let mut lines = String::new();
        let mut all = true;
        let check = |lines: &mut String, all: &mut bool, name: &str, ok: bool, detail: String| {
            *all &= ok;
            lines.push_str(&format!("P8_11_1_{name}={} ({detail})\n", status(ok)));
        };
        let run = |weak: &gpui::WeakEntity<Shell>, cx: &mut gpui::AsyncWindowContext, op: Op| {
            let _ = weak.update_in(cx, |s, w, cx| s.run_toolbar_op(op, w, cx));
        };
        let enabled = |weak: &gpui::WeakEntity<Shell>, cx: &mut gpui::AsyncWindowContext, op: Op| {
            weak.update_in(cx, |s, w, cx| s.toolbar_state(w, cx).enabled(op)).unwrap_or(true)
        };
        let save = Op::Command("file.save");
        let undo = Op::Command("edit.undo");
        let redo = Op::Command("edit.redo");

        let t = work_dir.join("p811_toolbar.txt");
        let _ = std::fs::write(&t, "T\n");
        let Some(vt) = open_and_wait(&weak, cx, &t).await else {
            check(&mut lines, &mut all, "TB0_OPEN", false, "open".into());
            lines.push_str("P8_11_1_TOOLBAR_STATUS=FAIL\n");
            write_quit_state(&state_path, &lines);
            let _ = cx.update(|_, cx| cx.quit());
            std::process::exit(1);
        };
        let dirty = |weak: &gpui::WeakEntity<Shell>, cx: &mut gpui::AsyncWindowContext| {
            weak.update(cx, |s, cx| view_dirty(s, vt, cx)).unwrap_or(false)
        };

        // TB1: Save from the toolbar saves the file and clears the unsaved mark.
        let _ = weak.update_in(cx, |s, _, cx| edit_active(s, "[tb1] ", cx));
        let before = (dirty(&weak, cx), enabled(&weak, cx, save));
        run(&weak, cx, save);
        let saved = wait_until(cx, Duration::from_secs(10), |cx| {
            weak.update(cx, |s, cx| !view_dirty(s, vt, cx)).unwrap_or(false)
        })
        .await;
        let disk = std::fs::read_to_string(&t).unwrap_or_default();
        let after_enabled = enabled(&weak, cx, save);
        let tb1 = before == (true, true) && saved && disk.starts_with("[tb1] ") && !after_enabled;
        check(&mut lines, &mut all, "TB1_SAVE", tb1, format!("dirty_and_enabled_before:{before:?},saved:{saved},disk_has_edit:{},save_disabled_after:{}", disk.starts_with("[tb1] "), !after_enabled));

        // TB2: Undo and Redo from the toolbar follow the history (same path as the menu).
        let _ = weak.update_in(cx, |s, _, cx| edit_active(s, "[tb2] ", cx));
        let d0 = dirty(&weak, cx);
        run(&weak, cx, undo);
        let d1 = dirty(&weak, cx);
        let redo_on = enabled(&weak, cx, redo);
        run(&weak, cx, redo);
        let d2 = dirty(&weak, cx);
        let tb2 = d0 && !d1 && redo_on && d2;
        check(&mut lines, &mut all, "TB2_UNDO_REDO", tb2, format!("dirty_after_edit:{d0},clean_after_undo:{},redo_enabled:{redo_on},dirty_after_redo:{d2}", !d1));

        // TB3: refused states. Read-only: Save, Undo and Paste are off and a click does nothing.
        let disk_before = std::fs::read_to_string(&t).unwrap_or_default();
        let _ = weak.update(cx, |s, cx| {
            s.editor.update(cx, |ed, _| {
                let _ = ed.app.set_view_read_only(vt, true);
            })
        });
        let ro_off = !enabled(&weak, cx, save)
            && !enabled(&weak, cx, undo)
            && !enabled(&weak, cx, Op::Command("edit.paste"));
        run(&weak, cx, save);
        cx.background_executor().timer(Duration::from_millis(400)).await;
        let ro_kept = dirty(&weak, cx) && std::fs::read_to_string(&t).unwrap_or_default() == disk_before;
        // Replace opens the find bar by itself (no handler refuses it): only the toolbar's
        // own check keeps it closed for a read-only document.
        let _ = weak.update_in(cx, |s, w, cx| {
            if s.panels.show_find {
                s.toggle_find(w, cx);
            }
        });
        run(&weak, cx, Op::Replace);
        let replace_refused = weak.update(cx, |s, _| !s.panels.show_find).unwrap_or(false);
        let _ = weak.update(cx, |s, cx| {
            s.editor.update(cx, |ed, _| {
                let _ = ed.app.set_view_read_only(vt, false);
            })
        });
        // IME composition: nothing that saves or edits runs.
        let _ = weak.update(cx, |s, cx| {
            s.editor.update(cx, |ed, _| {
                let _ = ed.app.ime_set_marked(vt, None, "か", None);
            })
        });
        let ime_off = !enabled(&weak, cx, save)
            && !enabled(&weak, cx, undo)
            && !enabled(&weak, cx, Op::Mode(M::Outline));
        run(&weak, cx, undo);
        let ime_kept = weak
            .update(cx, |s, cx| s.editor.read(cx).app.ime_state(vt).is_ok_and(|i| i.marked.is_some()))
            .unwrap_or(false)
            && dirty(&weak, cx);
        let _ = weak.update(cx, |s, cx| {
            s.editor.update(cx, |ed, _| {
                let _ = ed.app.ime_cancel(vt);
            })
        });
        let tb3 = ro_off && ro_kept && replace_refused && ime_off && ime_kept;
        check(&mut lines, &mut all, "TB3_REFUSED_STATES", tb3, format!("read_only_disabled:{ro_off},read_only_click_kept_file:{ro_kept},read_only_replace_refused:{replace_refused},ime_disabled:{ime_off},ime_click_kept_composition:{ime_kept}"));

        // TB4: the tooltip shows the current key; a changed key shows at once.
        let tip_of = |weak: &gpui::WeakEntity<Shell>, cx: &mut gpui::AsyncWindowContext| {
            weak.update(cx, |s, cx| {
                let item = super::toolbar::BASIC[0][2];
                s.toolbar_tooltip(&item, cx).to_string()
            })
            .unwrap_or_default()
        };
        let tip_before = tip_of(&weak, cx);
        let original = weak.update(cx, |_, cx| cx.try_global::<super::function_keys::ActiveKeymap>().map(|k| k.0.clone())).ok().flatten();
        let mut changed = false;
        if let Some(km) = original.clone() {
            let mut km2 = km;
            if km2.assign("file.save", &super::test_os::key_text("cmd-shift-9"), true).is_ok() {
                let _ = weak.update(cx, |_, cx| super::function_keys::apply_keymap(cx, km2));
                changed = true;
            }
        }
        let tip_after = tip_of(&weak, cx);
        let want = crate::keymap::display(&super::test_os::key_text("cmd-shift-9"));
        if let Some(km) = original {
            let _ = weak.update(cx, |_, cx| super::function_keys::apply_keymap(cx, km));
        }
        let tb4 = changed
            && (tip_before.contains("保存") || tip_before.contains("Save"))
            && tip_after.contains(&want) && !tip_before.contains(&want);
        check(&mut lines, &mut all, "TB4_TOOLTIP_FOLLOWS_KEYMAP", tb4, format!("assigned:{changed},new_key_in_tooltip:{},absent_before:{}", tip_after.contains(&want), !tip_before.contains(&want)));

        // TB5: display styles apply at once and are written to the user settings.
        let mut styles = Vec::new();
        for style in [ToolbarStyle::IconsText, ToolbarStyle::Hidden, ToolbarStyle::Icons] {
            let shown = weak
                .update_in(cx, |s, w, cx| {
                    s.toolbar_style = style;
                    s.save_user_settings_to_disk();
                    let colors = super::Palette::from_tokens(super::theme::ThemeTokens::new(false, false));
                    s.render_main_toolbar(colors, w, cx).is_some()
                })
                .unwrap_or(false);
            let file = super::user_settings_path()
                .and_then(|p| std::fs::read_to_string(p).ok())
                .unwrap_or_default();
            let saved_line = file.lines().any(|l| {
                let l = l.replace(' ', "");
                l.strip_prefix("\"view.toolbar\"=")
                    .is_some_and(|v| v.trim_matches('"') == style.as_str())
            });
            styles.push((style.as_str(), shown == (style != ToolbarStyle::Hidden), saved_line));
        }
        let tb5 = styles.iter().all(|(_, a, b)| *a && *b);
        check(&mut lines, &mut all, "TB5_STYLE_APPLIED_AND_SAVED", tb5, format!("{styles:?}"));

        // TB6: a narrow window moves the rest to the overflow menu; nothing is lost.
        let size = weak.update_in(cx, |_, w, _| w.viewport_size()).ok();
        let _ = cx.update(|w, _| w.resize(gpui::size(gpui::px(460.), gpui::px(520.))));
        cx.background_executor().timer(Duration::from_millis(300)).await;
        let narrow = weak
            .update_in(cx, |s, w, cx| {
                let st = s.toolbar_state(w, cx);
                let groups = super::toolbar::groups_for(&st);
                let total: usize = groups.iter().map(|g| g.len()).sum();
                let width = f32::from(w.viewport_size().width);
                let (shown, overflow) =
                    super::toolbar::layout(&groups, |it| super::toolbar::measured_width(it, s.toolbar_style, true, w), width);
                (width, shown.iter().map(Vec::len).sum::<usize>(), overflow.len(), total)
            })
            .unwrap_or_default();
        if let Some(sz) = size {
            let _ = cx.update(|w, _| w.resize(sz));
        }
        let tb6 = narrow.0 < 600. && narrow.2 > 0 && narrow.1 + narrow.2 == narrow.3;
        check(&mut lines, &mut all, "TB6_NARROW_OVERFLOW", tb6, format!("width:{},shown:{},overflow:{},total:{}", narrow.0, narrow.1, narrow.2, narrow.3));

        // TB8: the laid-out row (real text widths) never reaches under the overflow button and
        // never leaves the window, in both languages.
        let mut edges = Vec::new();
        let (style0, lang0) = weak
            .update(cx, |s, _| (s.toolbar_style, s.language))
            .unwrap_or((ToolbarStyle::Icons, super::Language::Japanese));
        for style in [ToolbarStyle::Icons, ToolbarStyle::IconsText] {
            for lang in [super::Language::Japanese, super::Language::English] {
                for width in [480., 700., 1000., 1400.] {
                    let _ = weak.update_in(cx, |s, w, cx| {
                        s.toolbar_style = style;
                        s.language = lang;
                        w.resize(gpui::size(gpui::px(width), gpui::px(520.)));
                        cx.notify();
                    });
                    cx.background_executor().timer(Duration::from_millis(150)).await;
                    let _ = weak.update(cx, |_, cx| cx.notify());
                    cx.background_executor().timer(Duration::from_millis(100)).await;
                    let e = weak
                        .update_in(cx, |s, w, cx| {
                            let st = s.toolbar_state(w, cx);
                            let ja = lang == super::Language::Japanese;
                            let width = f32::from(w.viewport_size().width);
                            let (_, over) = super::toolbar::layout(
                                &super::toolbar::groups_for(&st),
                                |it| super::toolbar::measured_width(it, style, ja, w),
                                width,
                            );
                            let limit = width - 10. - if over.is_empty() { 0. } else { 28. };
                            let right = super::toolbar::LAST_RIGHT_EDGE.with(|c| c.get());
                            (width, right, limit)
                        })
                        .unwrap_or((0., 1., 0.));
                    edges.push(e);
                }
            }
        }
        let _ = weak.update_in(cx, |s, w, cx| {
            s.toolbar_style = style0;
            s.language = lang0;
            if let Some(sz) = size {
                w.resize(sz);
            }
            cx.notify();
        });
        cx.background_executor().timer(Duration::from_millis(200)).await;
        let tb8 = edges.len() == 16 && edges.iter().all(|(_, r, l)| *r > 100. && r <= l);
        check(&mut lines, &mut all, "TB8_LAID_OUT_ROW_FITS", tb8, format!("width_right_limit:{edges:?}"));

        // TB7: view modes and the mode's own group.
        run(&weak, cx, Op::Mode(M::Outline));
        cx.background_executor().timer(Duration::from_millis(200)).await;
        let (mode_ol, ol_on) = weak
            .update_in(cx, |s, w, cx| {
                let st = s.toolbar_state(w, cx);
                (s.active_view_mode(), st.enabled(Op::Outline(super::toolbar::OutlineOp::AddSibling)))
            })
            .unwrap_or((M::Text, false));
        run(&weak, cx, Op::Mode(M::Text));
        cx.background_executor().timer(Duration::from_millis(200)).await;
        let (mode_text, ol_off) = weak
            .update_in(cx, |s, w, cx| {
                let st = s.toolbar_state(w, cx);
                (s.active_view_mode(), !st.enabled(Op::Outline(super::toolbar::OutlineOp::AddSibling)))
            })
            .unwrap_or((M::Outline, false));
        let tb7 = mode_ol == M::Outline && ol_on && mode_text == M::Text && ol_off;
        check(&mut lines, &mut all, "TB7_MODES", tb7, format!("outline:{},outline_ops_on:{ol_on},text:{},outline_ops_off_in_text:{ol_off}", mode_ol == M::Outline, mode_text == M::Text));

        // TB9: a Markdown Preview tab shown again by a tab switch: Save reaches its handler from
        // the menu/key path and from the toolbar (the editor element is not drawn there).
        let md = work_dir.join("p811_toolbar.md");
        let _ = std::fs::write(&md, "# M\n");
        let vm = open_and_wait(&weak, cx, &md).await;
        let _ = weak.update_in(cx, |s, _, cx| edit_active(s, "[tb9] ", cx));
        run(&weak, cx, Op::Mode(M::Text));
        let _ = weak.update_in(cx, |s, w, cx| s.set_tab_view_mode(M::MarkdownPreview, w, cx));
        let goto = |weak: &gpui::WeakEntity<Shell>, cx: &mut gpui::AsyncWindowContext, view: crate::ViewId| {
            let _ = weak.update_in(cx, |s, w, cx| {
                if let Some(i) = s.tabs.iter().position(|t| t.view == view && t.folder_compare_tab.is_none()) {
                    s.activate_tab(i, w, cx);
                }
            });
        };
        goto(&weak, cx, vt);
        cx.background_executor().timer(Duration::from_millis(200)).await;
        let mut tb9 = false;
        let mut tb9_detail = String::from("open");
        if let Some(vm) = vm {
            goto(&weak, cx, vm);
            cx.background_executor().timer(Duration::from_millis(300)).await;
            let preview = weak.update(cx, |s, _| s.active_view_mode() == M::MarkdownPreview).unwrap_or(false);
            let menu = cx.update(|w, app| w.is_action_available(&super::SaveFile, app)).unwrap_or(false);
            run(&weak, cx, save);
            let saved = wait_until(cx, Duration::from_secs(5), |cx| {
                weak.update(cx, |s, cx| !view_dirty(s, vm, cx)).unwrap_or(false)
            })
            .await;
            tb9 = preview && menu && saved;
            tb9_detail = format!("preview:{preview},menu_save_available:{menu},toolbar_saved:{saved}");
        }
        check(&mut lines, &mut all, "TB9_PREVIEW_AFTER_TAB_SWITCH", tb9, tb9_detail);

        // TB10: a large-file view draws no editor either.
        let big = work_dir.join("p811_large.txt");
        let _ = std::fs::write(&big, "large\n".repeat(1000));
        let _ = weak.update_in(cx, |s, w, cx| s.open_large_file_tab(big.clone(), None, w, cx));
        let large = wait_until(cx, Duration::from_secs(5), |cx| {
            weak.update(cx, |s, _| s.tabs.get(s.active).is_some_and(|t| t.large_file.is_some())).unwrap_or(false)
        })
        .await;
        cx.background_executor().timer(Duration::from_millis(300)).await;
        let menu = cx.update(|w, app| w.is_action_available(&super::NewTab, app)).unwrap_or(false);
        let n0 = weak.update(cx, |s, _| s.tabs.len()).unwrap_or(0);
        // The focus on an element that is not drawn: the toolbar still reaches the shell.
        let _ = weak.update_in(cx, |s, w, cx| s.editor.read(cx).focus.clone().focus(w));
        run(&weak, cx, Op::Command("file.new_tab"));
        cx.background_executor().timer(Duration::from_millis(300)).await;
        let n1 = weak.update(cx, |s, _| s.tabs.len()).unwrap_or(0);
        let tb10 = large && menu && n1 == n0 + 1;
        check(&mut lines, &mut all, "TB10_LARGE_FILE_TAB", tb10, format!("large:{large},menu_new_available:{menu},tabs:{n0}->{n1}"));

        // TB11: another tab whose borrowed view was closed does not switch this document off.
        let anchor = work_dir.join("p811_anchor.txt");
        let _ = std::fs::write(&anchor, "anchor\n");
        let va = open_and_wait(&weak, cx, &anchor).await;
        let (da, db) = (work_dir.join("p811_da"), work_dir.join("p811_db"));
        let _ = std::fs::create_dir_all(&da);
        let _ = std::fs::create_dir_all(&db);
        let _ = weak.update_in(cx, |s, w, cx| s.open_folder_compare_tab(da.clone(), db.clone(), Default::default(), false, w, cx));
        cx.background_executor().timer(Duration::from_millis(300)).await;
        let _ = weak.update_in(cx, |s, w, cx| {
            if let Some(i) = s.tabs.iter().position(|t| Some(t.view) == va && t.folder_compare_tab.is_none()) {
                s.close_tab(i, w, cx);
            }
        });
        cx.background_executor().timer(Duration::from_millis(300)).await;
        // Phase 8-11-1-R1: the comparison outlives the document it was opened from: it can
        // still be shown, and quitting is not refused because of it.
        let (shown, quit_ok) = weak
            .update_in(cx, |s, w, cx| {
                let folder = s.tabs.iter().position(|t| t.folder_compare_tab.is_some());
                if let Some(i) = folder {
                    s.activate_tab(i, w, cx);
                }
                let shown = folder.is_some()
                    && folder == Some(s.active)
                    && s.tabs.get(s.active).is_some_and(|t| t.view == s.editor.read(cx).view);
                let quit_ok = !matches!(
                    s.check_views_quit_protection(cx),
                    super::diff_panel::CloseProtectionCheck::BlockedInvalidState(_)
                );
                (shown, quit_ok)
            })
            .unwrap_or((false, false));
        // A view that cannot be read must still not switch another document off: made here.
        let _ = weak.update(cx, |s, cx| {
            let gone = s.tabs.iter().find(|t| t.folder_compare_tab.is_some()).map(|t| t.view);
            if let Some(v) = gone {
                s.editor.update(cx, |ed, _| ed.close_view(v));
            }
        });
        let borrowed_closed = weak
            .update(cx, |s, cx| {
                let ed = s.editor.read(cx);
                s.tabs.iter().any(|t| t.folder_compare_tab.is_some() && ed.app.view_state(t.view).is_err())
            })
            .unwrap_or(false);
        goto(&weak, cx, vt);
        cx.background_executor().timer(Duration::from_millis(200)).await;
        let find_on = enabled(&weak, cx, Op::Command("search.find"));
        let save_as_on = enabled(&weak, cx, Op::Command("file.save_as"));
        let tb11 = shown && quit_ok && borrowed_closed && find_on && save_as_on;
        check(&mut lines, &mut all, "TB11_UNREADABLE_OTHER_TAB", tb11, format!("shown_after_its_document_closed:{shown},quit_not_refused:{quit_ok},view_unreadable:{borrowed_closed},find_on:{find_on},save_as_on:{save_as_on}"));

        // TB13: closing a folder comparison that was shown again gives the next document the
        // focus (typing reaches it), and an editable comparison takes typing after a tab switch.
        let editor_ready = |weak: &gpui::WeakEntity<Shell>, cx: &mut gpui::AsyncWindowContext| {
            weak.update_in(cx, |s, w, cx| s.editor.read(cx).focus.is_focused(w)).unwrap_or(false)
        };
        // A new folder comparison: the one of TB11 lost its borrowed view (closed first, so that
        // a document is shown when the new one closes).
        let _ = weak.update_in(cx, |s, w, cx| {
            if let Some((i, id)) = s
                .tabs
                .iter()
                .enumerate()
                .find_map(|(i, t)| t.folder_compare_tab.map(|id| (i, id)))
            {
                s.close_folder_compare_tab(i, id, w, cx);
            }
            s.open_folder_compare_tab(da.clone(), db.clone(), Default::default(), false, w, cx)
        });
        let folder = weak.update(cx, |s, _| Some(s.active)).ok().flatten();
        goto(&weak, cx, vt);
        cx.background_executor().timer(Duration::from_millis(200)).await;
        let mut after_folder = false;
        let mut folder_menu = false;
        if let Some(i) = folder {
            let _ = weak.update_in(cx, |s, w, cx| s.activate_tab(i, w, cx));
            cx.background_executor().timer(Duration::from_millis(300)).await;
            folder_menu = cx.update(|w, app| w.is_action_available(&super::NewTab, app)).unwrap_or(false);
            let _ = weak.update_in(cx, |s, w, cx| {
                let id = s.tabs[i].folder_compare_tab.unwrap_or_default();
                s.close_folder_compare_tab(i, id, w, cx);
            });
            after_folder = editor_ready(&weak, cx);
        }
        goto(&weak, cx, vt);
        let compared = weak
            .update_in(cx, |s, w, cx| {
                let doc = s.editor.read(cx).app.view_state(vt).ok()?.document;
                let v2 = s.editor.update(cx, |ed, _| ed.app.add_view(doc, crate::Mode::Text)).ok()?;
                let v3 = s.editor.update(cx, |ed, _| ed.app.add_view(doc, crate::Mode::Text)).ok()?;
                let meta = |name: &str| super::diff_panel::DiffSideMeta {
                    label: name.to_owned().into(),
                    encoding: Some(momiji_storage::Encoding::Utf8),
                    line_endings: None,
                };
                Some(s.create_diff_tab(
                    crate::diff_session::DiffSideSource::AppView { view: v2, read_only: false },
                    meta("p811_l"),
                    crate::diff_session::DiffSideSource::AppView { view: v3, read_only: false },
                    meta("p811_r"),
                    momiji_core::diff::DiffOptions::default(),
                    w,
                    cx,
                ))
            })
            .ok()
            .flatten();
        cx.background_executor().timer(Duration::from_millis(200)).await;
        goto(&weak, cx, vt);
        cx.background_executor().timer(Duration::from_millis(200)).await;
        let mut diff_editable = false;
        if compared.is_some() {
            let _ = weak.update_in(cx, |s, w, cx| {
                if let Some(i) = s.tabs.iter().position(|t| t.diff_tab.is_some()) {
                    s.activate_tab(i, w, cx);
                }
            });
            diff_editable = editor_ready(&weak, cx);
        }
        goto(&weak, cx, vt);
        cx.background_executor().timer(Duration::from_millis(200)).await;
        let tb13 = folder_menu && after_folder && diff_editable;
        check(&mut lines, &mut all, "TB13_TYPING_AFTER_COMPARISONS", tb13, format!("folder_menu_available:{folder_menu},editor_focused_after_folder_close:{after_folder},comparison_opened:{},editor_focused_in_editable_comparison:{diff_editable}", compared.is_some()));

        // TB14 (Phase 8-11-1-R1): after a folder comparison closes, text typed through the input
        // path of the system goes to the document shown; closing one that is not shown leaves
        // the shown document alone.
        let paths = ["p811_ta.txt", "p811_tb.txt", "p811_tc.txt"].map(|n| work_dir.join(n));
        for p in &paths {
            let _ = std::fs::write(p, "typing\n");
        }
        let ta = open_and_wait(&weak, cx, &paths[0]).await;
        let tb = open_and_wait(&weak, cx, &paths[1]).await;
        let mut typed = false;
        let mut shown_kept = false;
        let type_text = |weak: &gpui::WeakEntity<Shell>, cx: &mut gpui::AsyncWindowContext| {
            weak.update_in(cx, |s, w, cx| {
                let shown = s.tabs.get(s.active).map(|t| t.view);
                s.editor.update(cx, |ed, cx| {
                    gpui::EntityInputHandler::replace_text_in_range(ed, None, "字", w, cx)
                });
                let ed = s.editor.read(cx);
                shown == Some(ed.view)
                    && ed.focus.is_focused(w)
                    && ed.app.snapshot(ed.view).is_ok_and(|t| t.chunks().any(|c| c.contains('字')))
            })
            .unwrap_or(false)
        };
        if let (Some(ta), Some(_)) = (ta, tb) {
            goto(&weak, cx, ta);
            let _ = weak.update_in(cx, |s, w, cx| {
                s.open_folder_compare_tab(da.clone(), db.clone(), Default::default(), false, w, cx);
                let i = s.active;
                s.close_tab(i, w, cx);
            });
            cx.background_executor().timer(Duration::from_millis(200)).await;
            typed = type_text(&weak, cx);
            let _ = weak.update_in(cx, |s, w, cx| {
                s.open_folder_compare_tab(da.clone(), db.clone(), Default::default(), false, w, cx)
            });
            if let Some(tc) = open_and_wait(&weak, cx, &paths[2]).await {
                let _ = weak.update_in(cx, |s, w, cx| {
                    if let Some(i) = s.tabs.iter().position(|t| t.folder_compare_tab.is_some()) {
                        s.close_tab(i, w, cx);
                    }
                });
                cx.background_executor().timer(Duration::from_millis(200)).await;
                let same = weak
                    .update(cx, |s, _| s.tabs.get(s.active).is_some_and(|t| t.view == tc))
                    .unwrap_or(false);
                shown_kept = same && type_text(&weak, cx);
            }
        }
        goto(&weak, cx, vt);
        cx.background_executor().timer(Duration::from_millis(200)).await;
        let tb14 = typed && shown_kept;
        check(&mut lines, &mut all, "TB14_TYPED_TEXT_AFTER_FOLDER_COMPARISON", tb14, format!("typed_into_shown_document:{typed},shown_document_kept:{shown_kept}"));

        // TB15 (Phase 8-11-1-R1): opening a folder comparison keeps a notice already up, and one
        // is not closed while text is being composed in the document shown.
        let (notice_kept, composing, kept) = weak
            .update_in(cx, |s, w, cx| {
                s.notice = Some("p811 notice".into());
                s.open_folder_compare_tab(da.clone(), db.clone(), Default::default(), false, w, cx);
                let notice_kept = s.notice.as_ref().is_some_and(|n| n.as_ref() == "p811 notice");
                let folder = s.active;
                if let Some(i) = s.tabs.iter().position(|t| t.view == vt) {
                    s.activate_tab(i, w, cx);
                }
                s.editor.update(cx, |ed, cx| {
                    gpui::EntityInputHandler::replace_and_mark_text_in_range(ed, None, "へんかん", None, w, cx)
                });
                let marked = |s: &Shell, cx: &gpui::App| {
                    s.editor.read(cx).app.ime_state(vt).is_ok_and(|i| i.marked.is_some())
                };
                let composing = marked(s, cx);
                let n = s.tabs.len();
                s.close_tab(folder, w, cx);
                let kept = s.tabs.len() == n && marked(s, cx);
                s.editor.update(cx, |ed, _| {
                    let _ = ed.app.ime_cancel(vt);
                });
                s.close_tab(folder, w, cx);
                (notice_kept, composing, kept && s.tabs.len() + 1 == n)
            })
            .unwrap_or((false, false, false));
        goto(&weak, cx, vt);
        cx.background_executor().timer(Duration::from_millis(200)).await;
        let tb15 = notice_kept && composing && kept;
        check(&mut lines, &mut all, "TB15_FOLDER_COMPARISON_NOTICE_AND_COMPOSITION", tb15, format!("notice_kept:{notice_kept},composing:{composing},not_closed_while_composing_then_closed:{kept}"));

        // TB12: an item being renamed keeps its field: the outline buttons are off meanwhile.
        run(&weak, cx, Op::Mode(M::Outline));
        cx.background_executor().timer(Duration::from_millis(300)).await;
        let promote = Op::Outline(super::toolbar::OutlineOp::Promote);
        let on_before = enabled(&weak, cx, promote);
        let renaming = weak
            .update_in(cx, |s, w, cx| {
                if let Some(id) = s.outline.tree.nodes.first().map(|n| n.id) {
                    s.start_outline_rename(id, w, cx);
                }
                s.outline.is_renaming()
            })
            .unwrap_or(false);
        let off = !enabled(&weak, cx, promote)
            && !enabled(&weak, cx, Op::Outline(super::toolbar::OutlineOp::AddSibling));
        run(&weak, cx, promote);
        let kept = weak.update(cx, |s, _| s.outline.is_renaming()).unwrap_or(false);
        run(&weak, cx, Op::Mode(M::Text));
        let tb12 = on_before && renaming && off && kept;
        check(&mut lines, &mut all, "TB12_RENAME_IN_PROGRESS", tb12, format!("on_before:{on_before},renaming:{renaming},outline_buttons_off:{off},rename_kept:{kept}"));

        lines.push_str(&format!("P8_11_1_TOOLBAR_STATUS={}\n", status(all)));
        write_quit_state(&state_path, &lines);
        let _ = weak.update_in(cx, |s, _, cx| {
            s.editor.update(cx, |ed, _| {
                let _ = ed.app.dispatch(vt, CommandId::Undo, CommandArgs::None);
            })
        });
        let _ = cx.update(|_, cx| cx.quit());
        if !all {
            std::process::exit(1);
        }
    })
    .detach();
}

fn view_dirty(shell: &Shell, view: crate::ViewId, cx: &gpui::App) -> bool {
    shell
        .editor
        .read(cx)
        .app
        .view_state(view)
        .is_ok_and(|s| s.dirty)
}

/// The number of draft records (`<id>.gen*.meta`) of one persistent document id.
fn count_drafts(shell: &Shell, id: Option<&str>) -> usize {
    let (Some(id), Some(store)) = (id, shell.phase7.recovery.as_ref()) else {
        return 0;
    };
    let prefix = format!("{id}.gen");
    std::fs::read_dir(store.autosave_dir())
        .map(|d| {
            d.flatten()
                .filter(|e| {
                    e.file_name()
                        .to_str()
                        .is_some_and(|n| n.starts_with(&prefix) && n.ends_with(".meta"))
                })
                .count()
        })
        .unwrap_or(0)
}
