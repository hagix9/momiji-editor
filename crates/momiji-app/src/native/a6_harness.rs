// SPDX-License-Identifier: Apache-2.0

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui::{
    AsyncWindowContext, Context, EntityInputHandler, MouseButton, MouseDownEvent, WeakEntity,
    Window,
};
use momiji_core::{BytePos, Selection, diff::DiffOptions};
use momiji_storage::large_compare::LargeComparison;

use super::{Shell, diff_panel::DiffPaneSide};
use crate::{CommandArgs, CommandId, ViewId};

pub(super) async fn wait_for<T>(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    mut sample: impl FnMut(&mut Shell, &mut Window, &mut Context<Shell>) -> Option<T>,
) -> Option<T> {
    // The soak is a resource-lifetime test, not a latency gate. The shared
    // development host can be heavily loaded, so allow a wider bounded wait
    // before declaring a synthetic step failed. Product latency is measured
    // separately (`--a6-edit-perf`, `--a3-verify`, engine benchmarks).
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        if let Some(value) = weak.update_in(cx, &mut sample).ok()? {
            return Some(value);
        }
        cx.background_executor()
            .timer(Duration::from_millis(16))
            .await;
    }
    None
}

fn click(
    shell: &mut Shell,
    id: u64,
    side: DiffPaneSide,
    view: ViewId,
    byte: BytePos,
    window: &mut Window,
    cx: &mut Context<Shell>,
) -> Option<()> {
    let position = shell.editor.read(cx).comparison_point(view, byte)?;
    let event = MouseDownEvent {
        button: MouseButton::Left,
        position,
        modifiers: Default::default(),
        click_count: 1,
        first_mouse: false,
    };
    shell.input_diff_pane_mouse_down(id, side, &event, window, cx);
    let ed = shell.editor.read(cx);
    let caret = ed.app.view_state(view).ok()?.selections.first()?.head;
    (ed.view == view && caret == byte).then_some(())
}

/// Soak-only selection helper. The resource-lifetime soak must not depend on a
/// rendered frame; if the frame is unavailable, the same Document focus and
/// caret are set through the product command path. The click-coordinate path is
/// still covered by `--a6-verify`.
pub(super) fn soak_click_or_select(
    shell: &mut Shell,
    id: u64,
    side: DiffPaneSide,
    view: ViewId,
    byte: BytePos,
    window: &mut Window,
    cx: &mut Context<Shell>,
) -> Option<()> {
    if click(shell, id, side, view, byte, window, cx).is_some() {
        return Some(());
    }
    if let Some(tab) = shell.diff_tabs.get_mut(&id) {
        tab.active_pane = side;
    }
    shell.editor.update(cx, |ed, _| {
        ed.view = view;
        ed.app.focus(view).ok()?;
        ed.app
            .dispatch(
                view,
                CommandId::SetSelection,
                CommandArgs::Selections(vec![Selection::caret(byte)]),
            )
            .ok()
            .map(|_| ())
    })
}

pub(super) fn run(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    cx.spawn_in(window, async move |weak, cx| {
        let root = state_path.parent().expect("validated fixture path");
        let left_file = root.join("a6-left.txt");
        let right_file = root.join("a6-right.txt");
        let make = std::fs::write(&left_file, "前😀後\r\n左\t👩‍💻\r\n")
            .and_then(|_| std::fs::write(&right_file, "前😀後\r\n挿入\r\n右\t👩‍💻\r\n"));
        let mut panes = false;
        let mut ime = false;
        let mut refresh = false;
        if make.is_ok() {
            let _ = weak.update_in(cx, |s, w, cx| {
                s.open_diff_files(left_file, right_file, DiffOptions::default(), w, cx);
            });
            if let Some((id, left, right)) = wait_for(&weak, cx, |s, _, cx| {
                let id = s.active_diff_tab_id()?;
                let tab = s.diff_tabs.get(&id)?;
                let left = tab.side_view(DiffPaneSide::Left)?;
                let right = tab.side_view(DiffPaneSide::Right)?;
                let editor = s.editor.read(cx);
                editor.comparison_point(left, BytePos(3))?;
                editor.comparison_point(right, BytePos(7))?;
                tab.session.latest_result()?;
                Some((id, left, right))
            }).await {
                panes = weak.update_in(cx, |s, w, cx| {
                    let l = click(s, id, DiffPaneSide::Left, left, BytePos(3), w, cx);
                    let r = click(s, id, DiffPaneSide::Right, right, BytePos(7), w, cx);
                    let ed = s.editor.read(cx);
                    l.is_some() && r.is_some()
                        && ed.app.view_state(left).is_ok_and(|state| state.selections == [Selection::caret(BytePos(3))])
                }).unwrap_or(false);
                ime = weak.update_in(cx, |s, w, cx| {
                    s.editor.update(cx, |ed, cx| {
                        if ed.app.dispatch(right, CommandId::SetSelection, CommandArgs::Selections(vec![Selection {
                            anchor: BytePos(3), head: BytePos(7),
                        }])).is_err() { return false; }
                        ed.replace_and_mark_text_in_range(None, "とうきょう", Some(0..5), w, cx);
                        if !ed.app.ime_state(right).is_ok_and(|state| state.marked.is_some()) { return false; }
                        ed.replace_text_in_range(None, "東京", w, cx);
                        ed.app.snapshot(right).is_ok_and(|snapshot| snapshot.chunks().collect::<String>().starts_with("前東京後"))
                            && ed.app.snapshot(left).is_ok_and(|snapshot| snapshot.chunks().collect::<String>().starts_with("前😀後"))
                    })
                }).unwrap_or(false);
                refresh = wait_for(&weak, cx, |s, _, cx| {
                    let tab = s.diff_tabs.get(&id)?;
                    (!tab.session.is_result_stale(&s.editor.read(cx).app)).then_some(())
                }).await.is_some();
                let _ = weak.update_in(cx, |s, w, cx| {
                    s.editor.update(cx, |ed, _| {
                        let _ = ed.app.dispatch(right, CommandId::Undo, CommandArgs::None);
                    });
                    s.close_tab(s.active, w, cx);
                });
            }
        }

        let start = Instant::now();
        let open_large = super::a6_r2_harness::open_large(
            &weak,
            cx,
            root.join("a6-left-large"),
            root.join("a6-right-large"),
        )
        .await;
        let (mut large_view, mut large_scan) = (None, false);
        if let Some(id) = open_large {
            large_view = wait_for(&weak, cx, |s, _, _| {
                s.large_diff_tabs.get(&id)?.viewports_ready().then(|| start.elapsed().as_secs_f64() * 1000.)
            }).await;
            large_scan = wait_for(&weak, cx, |s, _, _| {
                (s.large_diff_tabs.get(&id)?.scan_outcome()? == LargeComparison::Different { first_byte: (1 << 30) - 1 }).then_some(())
            }).await.is_some();
            let _ = weak.update_in(cx, |s, w, cx| s.close_tab(s.active, w, cx));
        }
        let cleanup = wait_for(&weak, cx, |_, _, _| {
            let (_, reserved, _, _) = crate::diff_session::global_shared_memory_budget_snapshot();
            let workers = crate::diff_session::global_worker_pool().in_use();
            (reserved == 0 && workers == 0).then_some(())
        }).await.is_some();

        let status = |yes| if yes { "PASS" } else { "FAIL" };
        let result = format!(
            "A6_DIRECT_PANES_STATUS={}\nA6_INLINE_IME_STATUS={}\nA6_RECOMPARE_STATUS={}\nA6_LARGE_VIEW_STATUS={}\nA6_LARGE_SCAN_STATUS={}\nA6_CLEANUP_STATUS={}\nfirst_view_ms={:.3}\n",
            status(panes), status(ime), status(refresh),
            status(large_view.is_some_and(|ms| ms <= 1000.)), status(large_scan),
            status(cleanup), large_view.unwrap_or(f64::INFINITY),
        );
        if std::fs::write(&state_path, result).is_ok() {
            let _ = weak.update_in(cx, |_, _, cx| cx.quit());
        }
    }).detach();
}

/// A bounded 30-minute test of the real Shell. Only this process's synthetic
/// fixture directory is touched. Each round leaves the comparison subsystem idle.
pub(super) fn run_soak(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    run_soak_impl(state_path, window, cx, false);
}

/// Short deterministic reproduction of `run_soak` for diagnosing residual
/// shared-budget leases. This mode is never used for acceptance.
pub(super) fn run_soak_probe(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    run_soak_impl(state_path, window, cx, true);
}

fn run_soak_impl(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>, probe: bool) {
    use momiji_core::diff::{MergeDirection, MergeSelection};
    use momiji_storage::folder_compare::{CopyDirection, FolderCompareConfig};

    cx.spawn_in(window, async move |weak, cx| {
        let root = state_path.parent().expect("validated fixture path");
        let folder_left = root.join("folder-left");
        let folder_right = root.join("folder-right");
        let mut ok = std::fs::create_dir(&folder_left).is_ok()
            && std::fs::create_dir(&folder_right).is_ok();
        let probe_rounds = std::env::var("MOMIJI_SOAK_PROBE_ROUNDS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(3);
        let began = Instant::now();
        let mut rounds = 0u64;
        let mut peak_bytes = 0;
        let mut peak_workers = 0;
        let mut peak_terminal_outstanding = 0;
        let mut peak_processing_outstanding = 0;
        let mut peak_pending = 0;
        let mut peak_active = 0;
        let mut peak_external = 0;
        let mut peak_worker_pool = 0;
        super::large_diff_panel::reset_large_io_peaks();
        let set_stage = |stage: &str| {
            let _ = std::fs::write(root.join("soak-stage"), stage);
        };
        let checked = |s: &Shell| {
            let (_, bytes, peak, _) = crate::diff_session::global_shared_memory_budget_snapshot();
            let pool = crate::diff_session::global_worker_pool();
            (
                bytes,
                peak,
                pool.in_use(),
                pool.peak_in_use(),
                s.diff_loader.outstanding_count(),
                super::large_diff_panel::large_io_stats(),
            )
        };
        while ok
            && if probe {
                rounds < probe_rounds
            } else {
                began.elapsed() < Duration::from_secs(30 * 60)
            }
        {
            let left = root.join("left.txt");
            let right = root.join("right.txt");
            for (p, data) in [(&left, "前😀後\n左\n"), (&right, "前😀後\n右\n")] {
                if std::fs::write(p, data).is_err() {
                    ok = false;
                }
            }
            if !ok { break; }
            set_stage("open_diff_files");
            let _ = weak.update_in(cx, |s, w, cx| {
                // Keep the fixture window active for the whole soak so editor
                // and comparison frames keep being produced on the shared host.
                w.activate_window();
                s.open_diff_files(left.clone(), right.clone(), DiffOptions::default(), w, cx);
                s.open_diff_files(left, right.clone(), DiffOptions::default(), w, cx);
            });
            set_stage("await_compare");
            let Some((id, view)) = wait_for(&weak, cx, |s, _, _| {
                let id = s.active_diff_tab_id()?;
                let tab = s.diff_tabs.get(&id)?;
                let view = tab.side_view(DiffPaneSide::Right)?;
                tab.session.latest_result()?;
                (s.diff_tabs.len() == 2 && s.diff_loader.outstanding_count() == 0).then_some((id, view))
            }).await else { ok = false; break; };
            ok = weak.update_in(cx, |s, w, cx| {
                if soak_click_or_select(s, id, DiffPaneSide::Right, view, BytePos(3), w, cx).is_none() {
                    return false;
                }
                let edited = s.editor.update(cx, |ed, cx| {
                    ed.replace_text_in_range(None, "日", w, cx);
                    ed.app.dispatch(view, CommandId::Undo, CommandArgs::None).is_ok()
                        && ed.app.dispatch(view, CommandId::Redo, CommandArgs::None).is_ok()
                        && ed.app.dispatch(view, CommandId::Undo, CommandArgs::None).is_ok()
                });
                s.trigger_diff_recompare(id, w, cx);
                s.cancel_active_diff(cx);
                s.swap_active_diff_sides(w, cx);
                edited
            }).unwrap_or(false);
            if !ok { break; }
            set_stage("await_recompare");
            if wait_for(&weak, cx, |s, _, cx| {
                let tab = s.diff_tabs.get(&id)?;
                (!tab.session.is_result_stale(&s.editor.read(cx).app)).then_some(())
            }).await.is_none() { ok = false; break; }

            let Some(target) = weak
                .update_in(cx, |s, _, _| {
                    s.diff_tabs.get(&id)?.side_view(DiffPaneSide::Left)
                })
                .ok()
                .flatten()
            else {
                ok = false;
                break;
            };
            // The product correctly refuses a merge while a comparison is still
            // running. Retry a bounded number of times after the session settles
            // instead of treating a transient rejection as a harness failure.
            let mut merged = false;
            let mut merge_fail: Option<String> = None;
            for _attempt in 0..3 {
                set_stage("await_merge_ready");
                let ready = wait_for(&weak, cx, |s, _, cx| {
                    let tab = s.diff_tabs.get(&id)?;
                    if tab.session.is_running() || tab.session.has_pending_merge_prepare() {
                        return None;
                    }
                    tab.can_gui_merge(
                        MergeDirection::RightToLeft,
                        &s.editor.read(cx).app,
                        s.language,
                    )
                    .is_ok()
                    .then_some(())
                })
                .await
                .is_some();
                if !ready {
                    merge_fail = Some("merge readiness timed out".to_owned());
                    break;
                }
                set_stage("request_merge");
                let _ = weak.update_in(cx, |s, w, cx| {
                    if let Some(tab) = s.diff_tabs.get_mut(&id) {
                        tab.last_error = None;
                    }
                    s.request_active_diff_merge(
                        MergeDirection::RightToLeft,
                        MergeSelection::AllHunks,
                        w,
                        cx,
                    );
                });
                set_stage("await_dirty");
                let dirty = wait_for(&weak, cx, |s, _, cx| {
                    let tab = s.diff_tabs.get(&id)?;
                    if let Some(err) = &tab.last_error {
                        return Some(Err(err.to_string()));
                    }
                    let state = s.editor.read(cx).app.view_state(target).ok()?;
                    state.dirty.then_some(Ok(()))
                })
                .await;
                match dirty {
                    Some(Ok(())) => {
                        merged = true;
                        break;
                    }
                    Some(Err(err)) => merge_fail = Some(err),
                    None => merge_fail = Some("dirty wait timed out".to_owned()),
                }
                let _ = wait_for(&weak, cx, |s, _, _| {
                    let tab = s.diff_tabs.get(&id)?;
                    (!tab.session.is_running()
                        && !tab.session.has_pending_merge_prepare())
                        .then_some(())
                })
                .await;
            }
            if !merged {
                let diag = soak_resource_diag(&weak, cx);
                let _ = std::fs::write(
                    root.join(if probe {
                        "soak-probe-merge-fail.diag"
                    } else {
                        "soak-merge-fail.diag"
                    }),
                    format!("merge_fail={merge_fail:?}\n{diag}"),
                );
                ok = false;
                break;
            }
            let _ = weak.update_in(cx, |s, w, cx| s.begin_save(target, None, w, cx));
            set_stage("await_save");
            if wait_for(&weak, cx, |s, _, cx| {
                let state = s.editor.read(cx).app.view_state(target).ok()?;
                (!state.dirty).then_some(())
            }).await.is_none() { ok = false; break; }

            let _ = weak.update_in(cx, |s, w, cx| {
                if rounds.is_multiple_of(10) {
                    s.persist_phase7_session(true, w, cx);
                }
                while let Some(index) = s.tabs.iter().position(|tab| tab.diff_tab.is_some()) {
                    let before = s.tabs.len();
                    s.close_tab(index, w, cx);
                    if s.tabs.len() == before { break; }
                }
            });
            set_stage("after_close");
            if probe {
                let diag = soak_resource_diag(&weak, cx);
                let _ = std::fs::write(
                    root.join(format!("soak-probe-round-{rounds}.diag")),
                    diag,
                );
            }

            if rounds.is_multiple_of(20) {
                let _ = weak.update_in(cx, |s, w, cx| s.restore_phase7_session_on_startup(w, cx));
                set_stage("await_restore");
                if wait_for(&weak, cx, |s, _, _| {
                    (s.diff_tabs.len() >= 2 && s.diff_loader.outstanding_count() == 0).then_some(())
                }).await.is_none() {
                    ok = false;
                    break;
                }
                let _ = weak.update_in(cx, |s, w, cx| {
                    while let Some(index) = s.tabs.iter().position(|tab| tab.diff_tab.is_some()) {
                        let before = s.tabs.len();
                        s.close_tab(index, w, cx);
                        if s.tabs.len() == before { break; }
                    }
                });
            }

            if rounds.is_multiple_of(10) {
                let source = folder_left.join("copy.txt");
                let target = folder_right.join("copy.txt");
                if target.exists() && std::fs::remove_file(&target).is_err() { ok = false; break; }
                if std::fs::write(source, b"synthetic copy").is_err() { ok = false; break; }
                let folder_id = weak.update_in(cx, |s, w, cx| s.open_folder_compare_tab(
                    folder_left.clone(), folder_right.clone(), FolderCompareConfig::default(), true, w, cx,
                )).ok();
                let Some(folder_id) = folder_id else { ok = false; break; };
                set_stage("await_folder_result");
                if wait_for(&weak, cx, |s, _, _| {
                    let tab = s.folder_compare_tabs.get(&folder_id)?;
                    tab.session.result().filter(|_| !tab.session.is_running()).map(|_| ())
                }).await.is_none() { ok = false; break; }
                let _ = weak.update_in(cx, |s, w, cx| {
                    if let Some(tab) = s.folder_compare_tabs.get_mut(&folder_id) {
                        tab.session.select_single(0, "copy.txt".to_owned());
                        s.request_folder_copy_plan(folder_id, CopyDirection::LeftToRight, w, cx);
                    }
                });
                set_stage("await_folder_plan");
                if wait_for(&weak, cx, |s, _, _| {
                    s.folder_compare_tabs.get(&folder_id)?.session.pending_copy_plan().map(|_| ())
                }).await.is_none() { ok = false; break; }
                let _ = weak.update_in(cx, |s, w, cx| s.execute_folder_copy_plan(folder_id, w, cx));
                set_stage("await_folder_report");
                if wait_for(&weak, cx, |s, _, _| {
                    let tab = s.folder_compare_tabs.get(&folder_id)?;
                    let report = tab.session.last_copy_report_arc()?;
                    (report.succeeded_count == 1 && !tab.session.is_running()).then_some(())
                }).await.is_none() { ok = false; break; }
                let _ = weak.update_in(cx, |s, _, _| {
                    if let Some(tab) = s.folder_compare_tabs.get_mut(&folder_id) {
                        tab.session.refresh_single_entry("copy.txt".to_owned());
                    }
                });
                let _ = wait_for(&weak, cx, |s, _, _| {
                    (!s.folder_compare_tabs.get(&folder_id)?.session.is_running()).then_some(())
                }).await;
                let _ = weak.update_in(cx, |s, w, cx| s.close_tab(s.active, w, cx));
            }
            if rounds.is_multiple_of(20) {
                let _ = weak.update_in(cx, |s, w, cx| s.open_diff_files(
                    root.join("a6-left-large"), root.join("a6-right-large"), DiffOptions::default(), w, cx,
                ));
                set_stage("await_large_viewports");
                if wait_for(&weak, cx, |s, _, _| {
                    s.large_diff_tabs.get(&s.active_diff_tab_id()?)?.viewports_ready().then_some(())
                }).await.is_none() {
                    if probe {
                        let diag = soak_resource_diag(&weak, cx);
                        let _ = std::fs::write(root.join("soak-probe-large-stuck.diag"), diag);
                    }
                    ok = false; break;
                }
                set_stage("await_large_scan");
                if wait_for(&weak, cx, |s, _, _| {
                    s.large_diff_tabs.get(&s.active_diff_tab_id()?)?.scan_outcome().map(|_| ())
                }).await.is_none() {
                    if probe {
                        let diag = soak_resource_diag(&weak, cx);
                        let _ = std::fs::write(root.join("soak-probe-large-scan.diag"), diag);
                    }
                    ok = false; break;
                }
                // Exercise external-change verification under shared limits.
                let _ = weak.update_in(cx, |s, w, cx| s.check_large_diff_external(w, cx));
                let _ = wait_for(&weak, cx, |_, _, _| {
                    let io = super::large_diff_panel::large_io_stats();
                    (io.external_active == 0).then_some(())
                }).await;
                // Exercise the shared-worker scroll path in the periodic cycle.
                let _ = weak.update_in(cx, |s, w, cx| {
                    if let Some(id) = s.active_diff_tab_id() {
                        s.move_large_diff_viewport(id, 0, 1u64 << 29, w, cx);
                        s.move_large_diff_viewport(id, 1, 1u64 << 29, w, cx);
                        s.move_large_diff_viewport(id, 0, 0, w, cx);
                    }
                });
                set_stage("await_large_scroll");
                let _ = wait_for(&weak, cx, |s, _, _| {
                    let tab = s.large_diff_tabs.get(&s.active_diff_tab_id()?)?;
                    (!tab.scroll_activity().0).then_some(())
                }).await;
                let _ = weak.update_in(cx, |s, w, cx| s.close_tab(s.active, w, cx));
            }
            set_stage("await_resources");
            let resources = wait_for(&weak, cx, |s, _, _| {
                let (bytes, peak, workers, worker_peak, outstanding, io) = checked(s);
                (bytes == 0 && workers == 0 && outstanding == 0).then_some((
                    peak,
                    worker_peak,
                    outstanding,
                    io,
                ))
            }).await;
            if resources.is_none() {
                let diag = soak_resource_diag(&weak, cx);
                let name = if probe {
                    format!("soak-probe-stuck-{rounds}.diag")
                } else {
                    "soak-resource-stuck.diag".to_owned()
                };
                let _ = std::fs::write(root.join(name), diag);
            }
            let Some((peak, workers, outstanding, io)) = resources else { ok = false; break; };
            peak_bytes = peak_bytes.max(peak);
            peak_workers = peak_workers.max(workers);
            peak_terminal_outstanding = peak_terminal_outstanding.max(outstanding);
            peak_processing_outstanding = peak_processing_outstanding.max(io.outstanding_peak);
            peak_pending = peak_pending.max(io.pending_peak);
            peak_active = peak_active.max(io.active_peak);
            peak_external = peak_external.max(io.external_active_peak);
            peak_worker_pool = peak_worker_pool.max(workers);
            rounds += 1;
            if std::fs::write(root.join("soak.progress"), format!(
                "rounds={rounds} seconds={} compare_peak_bytes={peak_bytes} worker_peak={peak_workers} terminal_outstanding={outstanding} outstanding_peak={} queue_peak={} active_peak={}\n",
                began.elapsed().as_secs(), io.outstanding_peak, io.pending_peak, io.active_peak,
            )).is_err() { ok = false; break; }
            cx.background_executor().timer(Duration::from_secs(4)).await;
        }
        let results = checked_snapshot(&weak, cx);
        let final_diag = soak_resource_diag(&weak, cx);
        let _ = std::fs::write(
            root.join(if probe {
                "soak-probe-final.diag"
            } else {
                "soak-final.diag"
            }),
            final_diag,
        );
        let duration_ok = if probe {
            rounds >= probe_rounds
        } else {
            began.elapsed() >= Duration::from_secs(30 * 60)
        };
        let pass = ok
            && duration_ok
            && rounds > 0
            && peak_bytes <= 64 * 1024 * 1024
            && peak_workers <= 2
            && peak_worker_pool <= 2
            && peak_pending <= 8
            && peak_processing_outstanding <= 12
            && peak_active <= 2
            && results == (0, 0, 0, 0, 0, 0, 0);
        let status = if pass { "PASS" } else { "FAIL" };
        let report = format!(
            "A6_SOAK_STATUS={status}\nseconds={}\nrounds={rounds}\ncompare_peak_bytes={peak_bytes}\nworker_peak={peak_workers}\nworker_pool_max_workers={}\nworker_pool_peak={peak_worker_pool}\nprocessing_peak_outstanding={peak_processing_outstanding}\nterminal_outstanding={peak_terminal_outstanding}\nqueue_peak={peak_pending}\nactive_peak={peak_active}\nexternal_check_peak={peak_external}\nfinal_bytes={}\nfinal_workers={}\nfinal_outstanding={}\nfinal_large_io_outstanding={}\nfinal_large_io_pending={}\nfinal_large_io_active={}\nfinal_large_io_external={}\n",
            began.elapsed().as_secs(),
            crate::diff_session::global_worker_pool().max_workers(),
            results.0,
            results.1,
            results.2,
            results.3,
            results.4,
            results.5,
            results.6,
        );
        if std::fs::write(state_path, report).is_ok() {
            let _ = weak.update_in(cx, |_, _, cx| cx.quit());
        }
    }).detach();
}

/// Test-only diagnostic of every shared-budget holder at one soak checkpoint.
fn soak_resource_diag(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) -> String {
    let global = crate::diff_session::global_shared_memory_budget_snapshot();
    weak.update_in(cx, |s, _, cx| {
        let mut out = format!(
            "GLOBAL reserved={} leases={} peak={} workers={} outstanding={} prompting={}\n",
            global.1,
            global.3,
            global.2,
            crate::diff_session::global_worker_pool().in_use(),
            s.diff_loader.outstanding_count(),
            s.prompting,
        );
        for (id, dt) in &s.diff_tabs {
            let u = dt.session.memory_usage();
            let views = dt.owned_views();
            out.push_str(&format!(
                "DIFF_TAB={id} reserved={} leases={} displayed={} uncollected={} pending={} worker={} view_count={} closed={} running={} error={:?} status={:?}\n",
                u.reserved_bytes, u.active_leases, u.displayed_result_bytes,
                u.uncollected_result_bytes, u.pending_job_bytes, u.active_worker_budget_bytes,
                views.len(), dt.session.is_closed(), dt.session.is_running(),
                dt.last_error.as_ref().map(|v| v.to_string()),
                dt.last_status.as_ref().map(|v| v.to_string()),
            ));
        }
        for (id, lt) in &s.large_diff_tabs {
            out.push_str(&format!(
                "LARGE_TAB={id} viewports={} outcome={} scanning={} loading={} detail={}\n",
                lt.diag_state().0, lt.diag_state().1, lt.diag_state().2, lt.diag_state().3,
                lt.diag_error(),
            ));
        }
        out.push_str(&format!(
            "TABS total={} diff={} folder={} large={} pending_loads={} pending_pairs={}\n",
            s.tabs.len(), s.diff_tabs.len(), s.folder_compare_tabs.len(),
            s.large_diff_tabs.len(), s.pending_diff_loads.len(), s.pending_diff_pairs.len(),
        ));
        for tab in &s.tabs {
            out.push_str(&format!(
                "TAB view={:?} diff={:?} folder={:?} label={}\n",
                tab.view, tab.diff_tab, tab.folder_compare_tab, tab.label.as_ref(),
            ));
        }
        let _ = cx;
        out
    })
    .unwrap_or_else(|_| "DIAG_UNAVAILABLE\n".to_owned())
}

fn checked_snapshot(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
) -> (usize, usize, usize, usize, usize, usize, usize) {
    weak.update_in(cx, |s, _, _| {
        let io = super::large_diff_panel::large_io_stats();
        (
            crate::diff_session::global_shared_memory_budget_snapshot().1,
            crate::diff_session::global_worker_pool().in_use(),
            s.diff_loader.outstanding_count(),
            io.outstanding,
            io.pending,
            io.active,
            io.external_active,
        )
    })
    .unwrap_or((
        usize::MAX,
        usize::MAX,
        usize::MAX,
        usize::MAX,
        usize::MAX,
        usize::MAX,
        usize::MAX,
    ))
}

fn create_large_file(path: &std::path::Path, size: u64, last: u8) -> std::io::Result<()> {
    use std::io::Write;
    let file = std::fs::File::create(path)?;
    let mut writer = std::io::BufWriter::with_capacity(256 * 1024, file);
    let chunk = vec![b'A'; 256 * 1024];
    let mut remaining = size.saturating_sub(1);
    while remaining > 0 {
        let amount = remaining.min(chunk.len() as u64) as usize;
        writer.write_all(&chunk[..amount])?;
        remaining -= amount as u64;
    }
    writer.write_all(&[last])?;
    writer.flush()?;
    Ok(())
}

/// A-6-R1 additional acceptance scenarios. These drive the real Shell and the
/// real large-comparison product paths (preview, scan, scroll, external
/// invalidation, multi-tab, close-while-scrolling) and record the shared-resource
/// high-water marks. No synthetic fixture outside the given directory is touched.
pub(super) fn run_r1(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    use super::large_diff_panel::{large_io_stats, reset_large_io_peaks};

    const SIZE: u64 = 65 * 1024 * 1024;
    cx.spawn_in(window, async move |weak, cx| {
        let root = state_path.parent().expect("validated fixture path").to_path_buf();
        let left = root.join("a6-r1-left-large");
        let right = root.join("a6-r1-right-large");
        let left_worker = left.clone();
        let right_worker = right.clone();
        let created = cx
            .background_executor()
            .spawn(async move {
                create_large_file(&left_worker, SIZE, b'B')?;
                create_large_file(&right_worker, SIZE, b'A')?;
                Ok::<_, std::io::Error>(())
            })
            .await
            .is_ok();
        reset_large_io_peaks();

        let mut scroll_ok = false;
        let mut multi_ok = false;
        let mut external_ok = false;
        let mut close_ok = false;
        let mut ids: Vec<u64> = Vec::new();
        let mut stats = large_io_stats();

        if created {
            let open_id = super::a6_r2_harness::open_large(&weak, cx, left.clone(), right.clone()).await;
            if let Some(id) = open_id {
                ids.push(id);
                let view_ready = wait_for(&weak, cx, |s, _, _| {
                    s.large_diff_tabs.get(&id)?.viewports_ready().then_some(())
                })
                .await
                .is_some();
                // Issue scroll requests while the compare scan may still be
                // running, and on both sides at once, to exercise contention.
                let _ = weak.update_in(cx, |s, w, cx| {
                    s.move_large_diff_viewport(id, 0, 0, w, cx);
                    s.move_large_diff_viewport(id, 1, SIZE / 8, w, cx);
                });
                let _ = wait_for(&weak, cx, |s, _, _| {
                    let tab = s.large_diff_tabs.get(&id)?;
                    (!tab.scroll_activity().0).then_some(())
                })
                .await;
                let scanned = view_ready
                    && wait_for(&weak, cx, |s, _, _| {
                        let tab = s.large_diff_tabs.get(&id)?;
                        (tab.scan_outcome()?
                            == LargeComparison::Different {
                                first_byte: SIZE - 1,
                            })
                        .then_some(())
                    })
                    .await
                    .is_some();

                if scanned {
                    let mut moves = true;
                    for target in [0u64, SIZE / 2, SIZE - 1, 12_345] {
                        let _ = weak.update_in(cx, |s, w, cx| {
                            s.move_large_diff_viewport(id, 1, target, w, cx);
                        });
                        let reached = wait_for(&weak, cx, |s, _, _| {
                            let tab = s.large_diff_tabs.get(&id)?;
                            let (active, _) = tab.scroll_activity();
                            if active {
                                return None;
                            }
                            let (start, _, lines) = tab.viewport_bytes(1)?;
                            (start == target && lines > 0).then_some(())
                        })
                        .await
                        .is_some();
                        moves &= reached;
                    }
                    // Rapid requests: only the newest offset may win.
                    let _ = weak.update_in(cx, |s, w, cx| {
                        for target in [0u64, SIZE / 2, SIZE - 1, 7_777] {
                            s.move_large_diff_viewport(id, 1, target, w, cx);
                        }
                    });
                    let coalesced = wait_for(&weak, cx, |s, _, _| {
                        let tab = s.large_diff_tabs.get(&id)?;
                        let (active, _) = tab.scroll_activity();
                        if active {
                            return None;
                        }
                        let (start, _, _) = tab.viewport_bytes(1)?;
                        (start == 7_777).then_some(())
                    })
                    .await
                    .is_some();
                    // Both sides of the same tab at the same time: the shared
                    // pool must serve at most two concurrent I/O requests.
                    let _ = weak.update_in(cx, |s, w, cx| {
                        s.move_large_diff_viewport(id, 0, SIZE / 6, w, cx);
                        s.move_large_diff_viewport(id, 1, SIZE / 7, w, cx);
                    });
                    let both_sides = wait_for(&weak, cx, |s, _, _| {
                        let tab = s.large_diff_tabs.get(&id)?;
                        let (active, _) = tab.scroll_activity();
                        if active {
                            return None;
                        }
                        let (left_start, _, _) = tab.viewport_bytes(0)?;
                        let (right_start, _, _) = tab.viewport_bytes(1)?;
                        (left_start == SIZE / 6 && right_start == SIZE / 7).then_some(())
                    })
                    .await
                    .is_some();
                    scroll_ok = moves && coalesced && both_sides;
                }

                // Multiple large tabs interleaved.
                let second = super::a6_r2_harness::open_large(&weak, cx, left.clone(), right.clone()).await;
                if let Some(second) = second {
                    ids.push(second);
                    let ready = wait_for(&weak, cx, |s, _, _| {
                        let a = s.large_diff_tabs.get(&id)?;
                        let b = s.large_diff_tabs.get(&second)?;
                        (a.viewports_ready() && b.viewports_ready()).then_some(())
                    })
                    .await
                    .is_some();
                    if ready {
                        let _ = weak.update_in(cx, |s, w, cx| {
                            s.move_large_diff_viewport(id, 0, SIZE / 3, w, cx);
                            s.move_large_diff_viewport(second, 1, SIZE / 4, w, cx);
                        });
                        multi_ok = wait_for(&weak, cx, |s, _, _| {
                            let a = s.large_diff_tabs.get(&id)?;
                            let b = s.large_diff_tabs.get(&second)?;
                            let (aa, _) = a.scroll_activity();
                            let (ba, _) = b.scroll_activity();
                            if aa || ba {
                                return None;
                            }
                            let (a_start, _, _) = a.viewport_bytes(0)?;
                            let (b_start, _, _) = b.viewport_bytes(1)?;
                            (a_start == SIZE / 3 && b_start == SIZE / 4).then_some(())
                        })
                        .await
                        .is_some();
                    }

                    // Close while a scroll request is in flight.
                    let _ = weak.update_in(cx, |s, w, cx| {
                        s.move_large_diff_viewport(second, 0, SIZE / 2, w, cx);
                        if let Some(index) = s
                            .tabs
                            .iter()
                            .position(|tab| tab.diff_tab == Some(second))
                        {
                            s.close_tab(index, w, cx);
                        }
                    });
                    close_ok = wait_for(&weak, cx, |s, _, _| {
                        (!s.large_diff_tabs.contains_key(&second)
                            && large_io_stats().outstanding == 0
                            && crate::diff_session::global_worker_pool().in_use() == 0)
                            .then_some(())
                    })
                    .await
                    .is_some();
                }

                // Post-completion external change invalidates the verdict; the
                // restored file is then re-compared under a new generation.
                let changed = cx
                    .background_executor()
                    .spawn({
                        let left = left.clone();
                        async move {
                            let file = std::fs::OpenOptions::new().write(true).open(&left)?;
                            super::test_os::write_at(&file, b"C", 0)?;
                            file.sync_all()?;
                            Ok::<_, std::io::Error>(())
                        }
                    })
                    .await
                    .is_ok();
                if changed {
                    let _ = weak.update_in(cx, |s, w, cx| {
                        s.check_large_diff_external(w, cx);
                    });
                    let invalidated = wait_for(&weak, cx, |s, _, _| {
                        s.large_diff_tabs.get(&id)?.is_stale().then_some(())
                    })
                    .await
                    .is_some();
                    let restored = cx
                        .background_executor()
                        .spawn({
                            let left = left.clone();
                            async move {
                                let file =
                                    std::fs::OpenOptions::new().write(true).open(&left)?;
                                super::test_os::write_at(&file, b"A", 0)?;
                                file.sync_all()?;
                                Ok::<_, std::io::Error>(())
                            }
                        })
                        .await
                        .is_ok();
                    if invalidated && restored {
                        let _ = weak.update_in(cx, |s, w, cx| {
                            s.retry_large_diff(id, w, cx);
                        });
                        let recomparison = wait_for(&weak, cx, |s, _, _| {
                            let tab = s.large_diff_tabs.get(&id)?;
                            if tab.is_stale() {
                                return None;
                            }
                            (tab.scan_outcome()?
                                == LargeComparison::Different {
                                    first_byte: SIZE - 1,
                                })
                            .then_some(())
                        })
                        .await
                        .is_some();
                        external_ok = recomparison;
                    }
                }

                stats = weak
                    .update_in(cx, |_, _, _| large_io_stats())
                    .unwrap_or(stats);
                // Close every remaining large tab.
                let _ = weak.update_in(cx, |s, w, cx| {
                    while let Some(index) = s.tabs.iter().position(|tab| tab.diff_tab.is_some())
                    {
                        let before = s.tabs.len();
                        s.close_tab(index, w, cx);
                        if s.tabs.len() == before {
                            break;
                        }
                    }
                });
            }
        }

        let cleanup_ok = wait_for(&weak, cx, |_, _, _| {
            let (_, reserved, _, _) = crate::diff_session::global_shared_memory_budget_snapshot();
            let workers = crate::diff_session::global_worker_pool().in_use();
            let io = large_io_stats();
            (reserved == 0
                && workers == 0
                && io.outstanding == 0
                && io.pending == 0
                && io.active == 0)
                .then_some(())
        })
        .await
        .is_some();

        let pool_peak = crate::diff_session::global_worker_pool().peak_in_use();
        let status = |yes| if yes { "PASS" } else { "FAIL" };
        let resource_ok = stats.active_peak <= 2
            && stats.outstanding_peak <= 12
            && stats.pending_peak <= 8
            && pool_peak <= 2;
        let report = format!(
            "A6_R1_LARGE_SCROLL_STATUS={}\nA6_R1_MULTI_TAB_STATUS={}\nA6_R1_EXTERNAL_INVALIDATE_STATUS={}\nA6_R1_TAB_CLOSE_STATUS={}\nA6_R1_RESOURCE_LIMITS_STATUS={}\nA6_R1_CLEANUP_STATUS={}\nlarge_io_active_peak={}\nlarge_io_outstanding_peak={}\nlarge_io_pending_peak={}\nworker_pool_peak={}\n",
            status(scroll_ok),
            status(multi_ok),
            status(external_ok),
            status(close_ok),
            status(resource_ok),
            status(cleanup_ok),
            stats.active_peak,
            stats.outstanding_peak,
            stats.pending_peak,
            pool_peak,
        );
        if std::fs::write(state_path, report).is_ok() {
            let _ = weak.update_in(cx, |_, _, cx| cx.quit());
        }
    })
    .detach();
}

pub(super) fn run_edit_perf(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    use super::diff_panel::DiffSideMeta;
    use crate::diff_session::DiffSideSource;

    cx.spawn_in(window, async move |weak, cx| {
        let input = cx.background_executor().spawn(async {
            const SIZE: usize = 64 * 1024 * 1024;
            let line = "日本語😀abc\t合成行\r\n";
            let mut text = line.repeat(SIZE / line.len());
            text.extend(std::iter::repeat_n('X', SIZE - text.len()));
            text
        }).await;
        let pair = weak.update_in(cx, |s, w, cx| {
            let (left, right) = s.editor.update(cx, |ed, _| {
                let left = ed.app.create_document(&input).ok()?;
                let left = ed.app.add_view(left, crate::Mode::Text).ok()?;
                let right = ed.app.create_document("参照\n").ok()?;
                let right = ed.app.add_view(right, crate::Mode::Text).ok()?;
                Some((left, right))
            })?;
            let meta = || DiffSideMeta { label: "合成パフォーマンス".into(), encoding: None, line_endings: None };
            let id = s.create_diff_tab(
                DiffSideSource::AppView { view: left, read_only: false }, meta(),
                DiffSideSource::AppView { view: right, read_only: false }, meta(),
                DiffOptions::default(), w, cx,
            );
            Some((id, left))
        }).ok().flatten();
        drop(input);
        let mut times = Vec::new();
        if let Some((id, view)) = pair
            && wait_for(&weak, cx, |s, _, cx| s.editor.read(cx).comparison_point(view, BytePos(0))).await.is_some()
        {
            for _ in 0..7 {
                let sample = weak.update_in(cx, |s, w, cx| {
                    click(s, id, DiffPaneSide::Left, view, BytePos(0), w, cx)?;
                    s.editor.update(cx, |ed, cx| {
                        let start = Instant::now();
                        ed.replace_text_in_range(None, "検", w, cx);
                        let ms = start.elapsed().as_secs_f64() * 1000.;
                        let edited = ed.app.snapshot(view).ok()?.text(BytePos(0)..BytePos(3)).ok()?;
                        ed.app.dispatch(view, CommandId::Undo, CommandArgs::None).ok()?;
                        (edited == "検").then_some(ms)
                    })
                }).ok().flatten();
                if let Some(ms) = sample { times.push(ms); } else { break; }
                cx.background_executor().timer(Duration::from_millis(35)).await;
            }
            let _ = weak.update_in(cx, |s, w, cx| s.close_tab(s.active, w, cx));
        }
        times.sort_by(f64::total_cmp);
        let p95 = times.last().copied().unwrap_or(f64::INFINITY);
        let median = times.get(times.len() / 2).copied().unwrap_or(f64::INFINITY);
        let status = if times.len() == 7 && p95 <= 50. { "PASS" } else { "FAIL" };
        let report = format!("A6_EDIT_PERF_STATUS={status}\nmedian_ms={median:.3}\np95_ms={p95:.3}\nmax_ms={p95:.3}\nsamples={times:?}\n");
        if std::fs::write(state_path, report).is_ok() {
            let _ = weak.update_in(cx, |_, _, cx| cx.quit());
        }
    }).detach();
}
