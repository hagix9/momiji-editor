// SPDX-License-Identifier: Apache-2.0

//! Compile-time isolated GPUI harness for Additional Phase A-3 comparison GUI
//! functional & latency verification (`#[cfg(feature = "gui-test")]` ONLY;
//! never compiled into shipping release binaries).

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui::{Context, Window};
use momiji_core::BytePos;
use momiji_core::diff::{DiffOptions, MergeDirection};
use momiji_storage::Encoding;

use super::Shell;
use super::diff_panel::{DiffNavAction, DiffOptionToggle, DiffPaneSide, DiffSideMeta};
use crate::diff_session::DiffSideSource;
use crate::{CommandArgs, CommandId, Mode};

fn percentile_ms(samples: &[f64], pct: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let idx = (((sorted.len() as f64) * pct).ceil() as usize)
        .saturating_sub(1)
        .min(sorted.len() - 1);
    sorted[idx]
}

fn format_metrics(name: &str, samples: &[f64]) -> String {
    let med = percentile_ms(samples, 0.50);
    let p95 = percentile_ms(samples, 0.95);
    let max = samples.iter().copied().fold(0.0_f64, f64::max);
    let raw: Vec<String> = samples.iter().map(|v| format!("{v:.3}")).collect();
    format!(
        "{name}: samples=[{}] median={med:.3}ms p95={p95:.3}ms max={max:.3}ms",
        raw.join(", ")
    )
}

pub(super) fn run_a3_scenario(
    state_path: PathBuf,
    shell: &mut Shell,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    // Build synthetic 10,000-line Japanese/UTF-8 documents (~450 KiB each, ~1% diff).
    let mut left_buf = String::with_capacity(512 * 1024);
    let mut right_buf = String::with_capacity(512 * 1024);
    for i in 0..10_000usize {
        if i % 100 == 10 {
            left_buf.push_str(&format!("行{i:05}: 設定値=旧パラメータ_日本語テスト\n"));
            right_buf.push_str(&format!("行{i:05}: 設定値=新パラメータ_日本語テスト\n"));
        } else {
            let line = format!("行{i:05}: 共通テキストデータ alpha beta gamma 0123456789\n");
            left_buf.push_str(&line);
            right_buf.push_str(&line);
        }
    }

    let (d_left, d_right, v_left, v_right) = shell.editor.update(cx, |ed, _| {
        let dl = ed.app.create_document(&left_buf).expect("left doc");
        let dr = ed.app.create_document(&right_buf).expect("right doc");
        let vl = ed.app.add_view(dl, Mode::Text).expect("left view");
        let vr = ed.app.add_view(dr, Mode::Text).expect("right view");
        (dl, dr, vl, vr)
    });

    cx.spawn_in(window, async move |weak, cx| {
        let mut start_accept_ms = Vec::new();
        let mut cancel_accept_ms = Vec::new();
        let mut reflect_ms = Vec::new();
        let mut nav_ms = Vec::new();
        let mut sync_scroll_ms = Vec::new();
        let mut option_change_ms = Vec::new();
        let mut merge_accept_ms = Vec::new();
        let mut merge_complete_ms = Vec::new();
        let mut tab_close_ms = Vec::new();
        let mut multi_tab_mem_bytes = 0usize;
        let mut functional_checks_ok = true;

        for trial in 0..5usize {
            let (trial_left_rev, trial_right_rev) = weak
                .update(cx, |s, cx| {
                    let app = &s.editor.read(cx).app;
                    (
                        app.snapshot(v_left).unwrap().revision(),
                        app.snapshot(v_right).unwrap().revision(),
                    )
                })
                .expect("read trial revisions");

            // 1. Open comparison tab with independent views sharing (d_left, d_right).
            let (tv_left, tv_right) = weak
                .update(cx, |s, cx| {
                    s.editor.update(cx, |ed, _| {
                        (
                            ed.app.add_view(d_left, Mode::Text).expect("trial left view"),
                            ed.app.add_view(d_right, Mode::Text).expect("trial right view"),
                        )
                    })
                })
                .expect("create trial views");
            let t0 = Instant::now();
            let diff_id = weak
                .update_in(cx, |s, w, cx| {
                    s.create_diff_tab(
                        DiffSideSource::AppView {
                            view: tv_left,
                            read_only: false,
                        },
                        DiffSideMeta {
                            label: format!("left_{trial}.txt").into(),
                            encoding: Some(Encoding::Utf8),
                            line_endings: None,
                        },
                        DiffSideSource::AppView {
                            view: tv_right,
                            read_only: false,
                        },
                        DiffSideMeta {
                            label: format!("right_{trial}.txt").into(),
                            encoding: Some(Encoding::Utf8),
                            line_endings: None,
                        },
                        DiffOptions::default(),
                        w,
                        cx,
                    )
                })
                .expect("create_diff_tab");
            start_accept_ms.push(t0.elapsed().as_secs_f64() * 1000.0);

            // 2. Measure GUI responsiveness / cancel accept latency during active compare.
            let tc0 = Instant::now();
            let _ = weak.update(cx, |s, cx| {
                s.cancel_active_diff(cx);
            });
            cancel_accept_ms.push(tc0.elapsed().as_secs_f64() * 1000.0);

            // Re-compare and wait for result arrival + reflection.
            let _ = weak.update_in(cx, |s, w, cx| {
                s.trigger_diff_recompare(diff_id, w, cx);
            });
            let wait_deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let t_ref = Instant::now();
                let done = weak
                    .update_in(cx, |s, w, cx| {
                        let _ = s.poll_all_diff_tabs(w, cx);
                        s.diff_tabs
                            .get(&diff_id)
                            .is_some_and(|d| !d.visual_index.is_empty() && !d.session.is_running())
                    })
                    .unwrap_or(false);
                if done {
                    reflect_ms.push(t_ref.elapsed().as_secs_f64() * 1000.0);
                    break;
                }
                if Instant::now() >= wait_deadline {
                    functional_checks_ok = false;
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(5))
                    .await;
            }

            // Verify originals were NOT mutated by opening/comparing.
            let untouched = weak
                .update(cx, |s, cx| {
                    let app = &s.editor.read(cx).app;
                    app.snapshot(v_left).unwrap().revision() == trial_left_rev
                        && app.snapshot(v_right).unwrap().revision() == trial_right_rev
                })
                .unwrap_or(false);
            if !untouched {
                functional_checks_ok = false;
            }

            // 3. Measure diff navigation (First -> Next -> Prev -> Last).
            let tn0 = Instant::now();
            let _ = weak.update(cx, |s, cx| {
                s.navigate_active_diff(DiffNavAction::First, cx);
                s.navigate_active_diff(DiffNavAction::Next, cx);
                s.navigate_active_diff(DiffNavAction::Prev, cx);
                s.navigate_active_diff(DiffNavAction::Last, cx);
            });
            nav_ms.push(tn0.elapsed().as_secs_f64() * 1000.0);

            // 4. Measure synchronized scroll.
            let ts0 = Instant::now();
            let _ = weak.update(cx, |s, cx| {
                if let Some(d) = s.diff_tabs.get_mut(&diff_id) {
                    let total = d.visual_index.total_rows();
                    d.scroll.scroll_vertical(DiffPaneSide::Left, 25, total);
                    d.scroll.scroll_horizontal(DiffPaneSide::Right, 8);
                }
                cx.notify();
            });
            sync_scroll_ms.push(ts0.elapsed().as_secs_f64() * 1000.0);

            // 5. Measure option change response.
            let to0 = Instant::now();
            let _ = weak.update_in(cx, |s, w, cx| {
                s.toggle_active_diff_option(DiffOptionToggle::IgnoreCase, w, cx);
            });
            option_change_ms.push(to0.elapsed().as_secs_f64() * 1000.0);

            // Wait for option-changed recompare to finish before merge.
            let opt_deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let ready = weak
                    .update_in(cx, |s, w, cx| {
                        let _ = s.poll_all_diff_tabs(w, cx);
                        s.diff_tabs
                            .get(&diff_id)
                            .is_some_and(|d| d.session.latest_result().is_some() && !d.session.is_running())
                    })
                    .unwrap_or(false);
                if ready || Instant::now() >= opt_deadline {
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(5))
                    .await;
            }

            // 6. Measure merge accept & completion + 1-step Undo.
            let tm0 = Instant::now();
            let _ = weak.update_in(cx, |s, w, cx| {
                s.navigate_active_diff(DiffNavAction::First, cx);
                s.request_current_hunk_merge(MergeDirection::LeftToRight, w, cx);
            });
            merge_accept_ms.push(tm0.elapsed().as_secs_f64() * 1000.0);

            let m_deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let applied = weak
                    .update_in(cx, |s, w, cx| {
                        let _ = s.poll_all_diff_tabs(w, cx);
                        let rev_now = s.editor.read(cx).app.snapshot(v_right).unwrap().revision();
                        rev_now != trial_right_rev
                    })
                    .unwrap_or(false);
                if applied {
                    merge_complete_ms.push(tm0.elapsed().as_secs_f64() * 1000.0);
                    // Undo so next trial starts cleanly.
                    let _ = weak.update(cx, |s, cx| {
                        s.editor.update(cx, |ed, _| {
                            let _ = ed.app.dispatch(v_right, CommandId::Undo, CommandArgs::None);
                        });
                    });
                    break;
                }
                if Instant::now() >= m_deadline {
                    functional_checks_ok = false;
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(5))
                    .await;
            }

            // 7. Measure tab close response.
            let tcl0 = Instant::now();
            let _ = weak.update_in(cx, |s, w, cx| {
                let idx = s.active;
                s.close_tab(idx, w, cx);
            });
            tab_close_ms.push(tcl0.elapsed().as_secs_f64() * 1000.0);
        }

        // 8. Measure estimated session memory with 3 simultaneous comparison tabs.
        let multi_ids: Vec<u64> = weak
            .update_in(cx, |s, w, cx| {
                (0..3)
                    .map(|k| {
                        let (ml, mr) = s.editor.update(cx, |ed, _| {
                            (
                                ed.app.add_view(d_left, Mode::Text).unwrap(),
                                ed.app.add_view(d_right, Mode::Text).unwrap(),
                            )
                        });
                        s.create_diff_tab(
                            DiffSideSource::AppView {
                                view: ml,
                                read_only: false,
                            },
                            DiffSideMeta {
                                label: format!("multi_l_{k}.txt").into(),
                                encoding: Some(Encoding::Utf8),
                                line_endings: None,
                            },
                            DiffSideSource::AppView {
                                view: mr,
                                read_only: false,
                            },
                            DiffSideMeta {
                                label: format!("multi_r_{k}.txt").into(),
                                encoding: Some(Encoding::Utf8),
                                line_endings: None,
                            },
                            DiffOptions::default(),
                            w,
                            cx,
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();

        let m_deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let all_ready = weak
                .update_in(cx, |s, w, cx| {
                    let _ = s.poll_all_diff_tabs(w, cx);
                    multi_ids.iter().all(|id| {
                        s.diff_tabs
                            .get(id)
                            .is_some_and(|d| d.session.latest_result().is_some() && !d.session.is_running())
                    })
                })
                .unwrap_or(false);
            if all_ready || Instant::now() >= m_deadline {
                break;
            }
            cx.background_executor()
                .timer(Duration::from_millis(10))
                .await;
        }
        let _ = weak.update_in(cx, |s, w, cx| {
            multi_tab_mem_bytes = multi_ids
                .iter()
                .filter_map(|id| s.diff_tabs.get(id))
                .map(|d| d.session.memory_usage().reserved_bytes)
                .sum();
            // Close all 3 comparison tabs cleanly and verify return to normal tab.
            for id in &multi_ids {
                if let Some(pos) = s.tabs.iter().position(|t| t.diff_tab == Some(*id)) {
                    s.close_tab(pos, w, cx);
                }
            }
            let _ = s.editor.read(cx).app.snapshot(v_left).unwrap().byte_to_line(BytePos(0));
        });

        // 9. A-3-R1 Real-Shell Safety Matrix (B-A3-01 unsaved protection + §6.1-6.3 GUI integration).
        let mut r1_safety_ok = true;
        let mut display_index_bytes = 0usize;
        let mut display_index_segments = 0usize;
        let mut pool_peak_workers = 0usize;
        let _ = weak.update_in(cx, |s, w, cx| {
            use super::diff_panel::CloseProtectionCheck;
            use super::editor::EditorAction;
            use momiji_core::Utf16Pos;

            // (a) Create two independent editable documents ONLY referenced by a comparison tab.
            let (vl_only, vr_only, doc_l_only, doc_r_only) = s.editor.update(cx, |ed, _| {
                let dl = ed.app.create_document("left_only\n").unwrap();
                let dr = ed.app.create_document("right_only\n").unwrap();
                let vl = ed.app.add_view(dl, Mode::Text).unwrap();
                let vr = ed.app.add_view(dr, Mode::Text).unwrap();
                (vl, vr, dl, dr)
            });
            let d_prot = s.create_diff_tab(
                DiffSideSource::AppView { view: vl_only, read_only: false },
                DiffSideMeta { label: "left_only.txt".into(), encoding: Some(Encoding::Utf8), line_endings: None },
                DiffSideSource::AppView { view: vr_only, read_only: false },
                DiffSideMeta { label: "right_only.txt".into(), encoding: Some(Encoding::Utf8), line_endings: None },
                DiffOptions::default(),
                w,
                cx,
            );

            // Clean state -> SafeToProceed.
            let closing_both = vec![(vl_only, "left_only.txt".into()), (vr_only, "right_only.txt".into())];
            if !matches!(s.check_views_close_protection(&closing_both, cx), CloseProtectionCheck::SafeToProceed) {
                r1_safety_ok = false;
            }

            // Right-only dirty -> detected by BOTH tab close AND app quit (all_live_views_with_labels)!
            s.editor.update(cx, |ed, _| {
                ed.app.dispatch(vr_only, CommandId::ReplaceSelection, CommandArgs::Text("R_EDIT".into())).unwrap();
            });
            match s.check_views_close_protection(&closing_both, cx) {
                CloseProtectionCheck::NeedsConfirmation(list) if list.len() == 1 && list[0].doc_id == doc_r_only => {}
                _ => r1_safety_ok = false,
            }
            let all_live = s.all_live_views_with_labels();
            match s.check_views_close_protection(&all_live, cx) {
                CloseProtectionCheck::NeedsConfirmation(list) if list.iter().any(|d| d.doc_id == doc_r_only) => {}
                _ => r1_safety_ok = false,
            }

            // Left + Right BOTH dirty -> BOTH detected!
            s.editor.update(cx, |ed, _| {
                ed.app.dispatch(vl_only, CommandId::ReplaceSelection, CommandArgs::Text("L_EDIT".into())).unwrap();
            });
            let endangered_both = match s.check_views_close_protection(&closing_both, cx) {
                CloseProtectionCheck::NeedsConfirmation(list) if list.len() == 2 => list,
                _ => {
                    r1_safety_ok = false;
                    Vec::new()
                }
            };

            // Revision change after confirmation prompt -> reverify_endangered_docs_unchanged fails closed!
            s.editor.update(cx, |ed, _| {
                ed.app.dispatch(vl_only, CommandId::ReplaceSelection, CommandArgs::Text("_2".into())).unwrap();
            });
            if s.reverify_endangered_docs_unchanged(&endangered_both, cx).is_ok() {
                r1_safety_ok = false;
            }

            // IME active on left -> BlockedImeComposing!
            s.editor.update(cx, |ed, _| {
                ed.app.focus(vl_only).unwrap();
                ed.app.ime_set_marked(vl_only, None, "へんかん", Some(Utf16Pos(0)..Utf16Pos(4))).unwrap();
            });
            if !matches!(s.check_views_close_protection(&closing_both, cx), CloseProtectionCheck::BlockedImeComposing) {
                r1_safety_ok = false;
            }
            // §6.2: IME active during editor change sets pending_recompare_after_ime.
            s.notify_diff_tabs_on_editor_change(w, cx);
            s.editor.update(cx, |ed, _| {
                ed.app.ime_cancel(vl_only).unwrap();
            });

            // Hand off both endangered docs to normal tabs -> now closing diff tab is SafeToProceed
            // and both Documents survive intact in normal tabs!
            if s.handoff_endangered_docs_to_normal_tabs(&endangered_both, cx).is_err() {
                r1_safety_ok = false;
            }
            if !matches!(s.check_views_close_protection(&closing_both, cx), CloseProtectionCheck::SafeToProceed) {
                r1_safety_ok = false;
            }
            if let Some(pos) = s.tabs.iter().position(|t| t.diff_tab == Some(d_prot)) {
                s.remove_tab(pos, w, cx);
            }
            // Verify both handed-off docs are still live & dirty in normal tabs.
            let handed_ok = s.tabs.iter().any(|t| {
                t.diff_tab.is_none()
                    && s.editor.read(cx).app.view(t.view).is_ok_and(|v| v.document == doc_l_only)
            }) && s.tabs.iter().any(|t| {
                t.diff_tab.is_none()
                    && s.editor.read(cx).app.view(t.view).is_ok_and(|v| v.document == doc_r_only)
            });
            if !handed_ok {
                r1_safety_ok = false;
            }

            // (b) §6.1: Read-only pane selection closes direct-edit and blocks misrouted edits.
            let (vl_ro, vr_ed) = s.editor.update(cx, |ed, _| {
                let d1 = ed.app.create_document("readonly_side\n").unwrap();
                let d2 = ed.app.create_document("editable_side\n").unwrap();
                (ed.app.add_view(d1, Mode::Text).unwrap(), ed.app.add_view(d2, Mode::Text).unwrap())
            });
            let d_ro = s.create_diff_tab(
                DiffSideSource::AppView { view: vl_ro, read_only: true },
                DiffSideMeta { label: "ro.txt".into(), encoding: Some(Encoding::Utf8), line_endings: None },
                DiffSideSource::AppView { view: vr_ed, read_only: false },
                DiffSideMeta { label: "ed.txt".into(), encoding: Some(Encoding::Utf8), line_endings: None },
                DiffOptions::default(),
                w,
                cx,
            );
            let rev_ed_before = s.editor.read(cx).app.snapshot(vr_ed).unwrap().revision();
            s.select_diff_pane_and_line(d_ro, DiffPaneSide::Right, None, true, w, cx);
            s.select_diff_pane_and_line(d_ro, DiffPaneSide::Left, None, true, w, cx);
            if s.diff_tabs.get(&d_ro).is_some_and(|dt| dt.direct_edit_open) {
                r1_safety_ok = false;
            }
            s.route(EditorAction::Backspace, w, cx);
            if s.editor.read(cx).app.snapshot(vr_ed).unwrap().revision() != rev_ed_before {
                r1_safety_ok = false;
            }
            // Capture compressed index metrics on d_ro before closing.
            if let Some(dt) = s.diff_tabs.get_mut(&d_ro) {
                let _ = dt.session.run_compare_sync(&s.editor.read(cx).app);
                dt.rebuild_visual_rows_from_latest();
                display_index_bytes = dt.visual_index.reserved_bytes();
                display_index_segments = dt.visual_index.segment_count();
            }
            if let Some(pos) = s.tabs.iter().position(|t| t.diff_tab == Some(d_ro)) {
                s.remove_tab(pos, w, cx);
            }
            pool_peak_workers = crate::diff_session::global_worker_pool().peak_in_use();
        });

        // 10. A-3-R2 Real-Shell Safety Matrix (B-A3-R1-01 async replace commit re-verification,
        // transactional handoff rollback, fail-closed missing view, and B-A3-R1-04 load accept/cancel).
        let mut r2_safety_ok = true;
        let mut load_accept_ms = Vec::new();
        let mut load_cancel_accept_ms = Vec::new();
        let r2_tmp_dir = std::env::var_os("MOMIJI_EXTERNAL_TMP")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(format!("momiji_a3r2_harness_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&r2_tmp_dir);
        let replace_file = r2_tmp_dir.join("replace_target.txt");
        let _ = std::fs::write(&replace_file, "REPLACED_NEW_FILE_CONTENT\nline2\n");

        // Setup a dedicated diff tab for async side-replace verification.
        let mut r2_diff_id = 0u64;
        let mut r2_vl = crate::ViewId(0);
        let mut r2_doc_l = crate::DocumentId(0);
        let _ = weak.update_in(cx, |s, w, cx| {
            use super::diff_panel::{CloseProtectionCheck, EndangeredDoc};

            let (vl, vr, dl) = s.editor.update(cx, |ed, _| {
                let dl = ed.app.create_document("initial_clean_left\n").unwrap();
                let dr = ed.app.create_document("initial_clean_right\n").unwrap();
                let vl = ed.app.add_view(dl, Mode::Text).unwrap();
                let vr = ed.app.add_view(dr, Mode::Text).unwrap();
                (vl, vr, dl)
            });
            r2_vl = vl;
            r2_doc_l = dl;
            r2_diff_id = s.create_diff_tab(
                DiffSideSource::AppView { view: vl, read_only: false },
                DiffSideMeta { label: "r2_left.txt".into(), encoding: Some(Encoding::Utf8), line_endings: None },
                DiffSideSource::AppView { view: vr, read_only: false },
                DiffSideMeta { label: "r2_right.txt".into(), encoding: Some(Encoding::Utf8), line_endings: None },
                DiffOptions::default(),
                w,
                cx,
            );

            // (G) Missing ViewId MUST fail CLOSED (BlockedInvalidState), NEVER SafeToProceed!
            let bogus = vec![(crate::ViewId(999_999), "bogus.txt".into())];
            if !matches!(
                s.check_views_close_protection(&bogus, cx),
                CloseProtectionCheck::BlockedInvalidState(_)
            ) {
                r2_safety_ok = false;
            }

            // (F) Transactional handoff rollback: 1st valid doc + 2nd invalid view -> Err & 0 tabs added!
            let tabs_before = s.tabs.len();
            let valid_rev = s.editor.read(cx).app.snapshot(vl).unwrap().revision();
            let partial_batch = vec![
                EndangeredDoc {
                    doc_id: dl,
                    view: vl,
                    revision: valid_rev,
                    label: "r2_left.txt".into(),
                },
                EndangeredDoc {
                    doc_id: crate::DocumentId(999_999),
                    view: crate::ViewId(999_999),
                    revision: valid_rev,
                    label: "missing.txt".into(),
                },
            ];
            if s.handoff_endangered_docs_to_normal_tabs(&partial_batch, cx).is_ok() {
                r2_safety_ok = false;
            }
            if s.tabs.len() != tabs_before {
                r2_safety_ok = false;
            }

            // (A) Clean -> start async replace -> edit left during load -> commit MUST abort & preserve edit!
            let t0 = Instant::now();
            let req = s.schedule_diff_side_file_load(
                r2_diff_id,
                DiffPaneSide::Left,
                replace_file.clone(),
                None,
                false,
                w,
                cx,
            );
            load_accept_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
            if req.is_err() {
                r2_safety_ok = false;
            }
            s.editor.update(cx, |ed, _| {
                ed.app
                    .dispatch(vl, CommandId::ReplaceSelection, CommandArgs::Text("EDITED_DURING_LOAD_".into()))
                    .unwrap();
            });
        });

        // Wait for async load A to complete and be rejected by pre-commit re-verification.
        let dl_a = Instant::now() + Duration::from_secs(3);
        while Instant::now() < dl_a {
            let mut done = false;
            let _ = weak.update_in(cx, |s, w, cx| {
                let _ = s.poll_all_diff_tabs(w, cx);
                done = !s.diff_loader.is_busy()
                    && s.diff_tabs
                        .get(&r2_diff_id)
                        .is_some_and(|dt| dt.active_load_request.is_none());
            });
            if done {
                break;
            }
            cx.background_executor().timer(Duration::from_millis(5)).await;
        }
        let _ = weak.update_in(cx, |s, w, cx| {
            // Original view & edited content MUST still be intact!
            let still_left = s
                .diff_tabs
                .get(&r2_diff_id)
                .and_then(|dt| dt.side_view(DiffPaneSide::Left))
                == Some(r2_vl);
            let txt = s
                .editor
                .read(cx)
                .app
                .snapshot(r2_vl)
                .ok()
                .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())
                .unwrap_or_default();
            if !still_left || !txt.contains("EDITED_DURING_LOAD_") || s.diff_loader.load_budget_usage().0 != 0 {
                r2_safety_ok = false;
            }

            // (B) Explicit discard approved for current (doc, rev) -> edit AGAIN during load -> MUST abort!
            let cur_rev = s.editor.read(cx).app.snapshot(r2_vl).unwrap().revision();
            let req_b = s.schedule_diff_side_file_load(
                r2_diff_id,
                DiffPaneSide::Left,
                replace_file.clone(),
                Some((r2_doc_l, cur_rev)),
                false,
                w,
                cx,
            );
            if req_b.is_err() {
                r2_safety_ok = false;
            }
            s.editor.update(cx, |ed, _| {
                ed.app
                    .dispatch(r2_vl, CommandId::ReplaceSelection, CommandArgs::Text("SECOND_EDIT_".into()))
                    .unwrap();
            });
        });

        let dl_b = Instant::now() + Duration::from_secs(3);
        while Instant::now() < dl_b {
            let mut done = false;
            let _ = weak.update_in(cx, |s, w, cx| {
                let _ = s.poll_all_diff_tabs(w, cx);
                done = !s.diff_loader.is_busy()
                    && s.diff_tabs
                        .get(&r2_diff_id)
                        .is_some_and(|dt| dt.active_load_request.is_none());
            });
            if done {
                break;
            }
            cx.background_executor().timer(Duration::from_millis(5)).await;
        }
        let _ = weak.update_in(cx, |s, w, cx| {
            let txt = s
                .editor
                .read(cx)
                .app
                .snapshot(r2_vl)
                .ok()
                .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())
                .unwrap_or_default();
            if !txt.contains("SECOND_EDIT_") || s.diff_loader.load_budget_usage().0 != 0 {
                r2_safety_ok = false;
            }

            // (C) Load accept + immediate cancel latency measurement.
            let t_c0 = Instant::now();
            let _ = s.schedule_diff_side_file_load(
                r2_diff_id,
                DiffPaneSide::Right,
                replace_file.clone(),
                None,
                false,
                w,
                cx,
            );
            load_accept_ms.push(t_c0.elapsed().as_secs_f64() * 1000.0);
            let t_cancel0 = Instant::now();
            s.cancel_active_diff(cx);
            load_cancel_accept_ms.push(t_cancel0.elapsed().as_secs_f64() * 1000.0);

            // (E) Valid clean replacement on Right side succeeds cleanly!
            let req_e = s.schedule_diff_side_file_load(
                r2_diff_id,
                DiffPaneSide::Right,
                replace_file.clone(),
                None,
                false,
                w,
                cx,
            );
            if req_e.is_err() {
                r2_safety_ok = false;
            }
        });

        let dl_e = Instant::now() + Duration::from_secs(3);
        while Instant::now() < dl_e {
            let mut done = false;
            let _ = weak.update_in(cx, |s, w, cx| {
                let _ = s.poll_all_diff_tabs(w, cx);
                done = !s.diff_loader.is_busy()
                    && s.diff_tabs
                        .get(&r2_diff_id)
                        .is_some_and(|dt| dt.active_load_request.is_none());
            });
            if done {
                break;
            }
            cx.background_executor().timer(Duration::from_millis(5)).await;
        }
        let _ = weak.update_in(cx, |s, w, cx| {
            let right_replaced_ok = s
                .diff_tabs
                .get(&r2_diff_id)
                .and_then(|dt| dt.side_view(DiffPaneSide::Right))
                .and_then(|rv| s.editor.read(cx).app.snapshot(rv).ok())
                .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())
                .is_some_and(|t| t.contains("REPLACED_NEW_FILE_CONTENT"));
            if !right_replaced_ok
                || s.diff_loader.load_budget_usage().0 != 0
                || !s.pending_diff_loads.is_empty()
                || !s.pending_diff_pairs.is_empty()
            {
                r2_safety_ok = false;
            }
            if let Some(pos) = s.tabs.iter().position(|t| t.diff_tab == Some(r2_diff_id)) {
                s.remove_tab(pos, w, cx);
            }
            pool_peak_workers = crate::diff_session::global_worker_pool().peak_in_use();
        });

        // 11. A-3-R3 Real-Shell Bounded Outstanding & Rejection/Drain Latency Metrics.
        let mut r3_safety_ok = true;
        let mut load_reject_full_ms = Vec::new();
        let mut load_poll_terminal_ms = Vec::new();
        let mut load_peak_outstanding = 0usize;
        let mut load_peak_terminal_events = 0usize;
        let mut load_peak_budget_bytes = 0usize;
        let mut load_final_outstanding = 0usize;
        let mut load_final_reserved_bytes = 0usize;
        let _ = weak.update_in(cx, |s, _w, _cx| {
            use crate::diff_session::{
                ComparisonLoadManager, ComparisonLoadMode, DEFAULT_COMPARE_LOAD_BUDGET_BYTES,
                DEFAULT_MAX_COMPARE_LOAD_BYTES, LoadScheduleError, WorkerKind, WorkerPool,
            };
            use std::sync::{Arc, Barrier};

            // Measure deterministic full-cap rejection & terminal event drain latencies (5 trials).
            let p_cap = WorkerPool::new(2);
            let eb = Arc::new(Barrier::new(3));
            let rb = Arc::new(Barrier::new(3));
            let mut hs = Vec::new();
            for _ in 0..2 {
                let p = Arc::clone(&p_cap);
                let e = Arc::clone(&eb);
                let r = Arc::clone(&rb);
                hs.push(std::thread::spawn(move || {
                    let _permit = p.try_acquire_typed(WorkerKind::Compare).unwrap();
                    e.wait();
                    r.wait();
                }));
            }
            eb.wait();

            let mut mgr = ComparisonLoadManager::new_with_limits(
                Arc::clone(&p_cap),
                DEFAULT_COMPARE_LOAD_BUDGET_BYTES,
                8,
                12,
            );
            for _ in 0..5 {
                for _ in 0..12 {
                    match mgr.schedule_load(
                        replace_file.clone(),
                        Some(Encoding::Utf8),
                        ComparisonLoadMode::ReadOnlyDiskSnapshot,
                        DEFAULT_MAX_COMPARE_LOAD_BYTES,
                    ) {
                        Ok(id) => mgr.cancel_request(id),
                        Err(_) => r3_safety_ok = false,
                    }
                }
                let t_rej = Instant::now();
                let rej = mgr.schedule_load(
                    replace_file.clone(),
                    Some(Encoding::Utf8),
                    ComparisonLoadMode::ReadOnlyDiskSnapshot,
                    DEFAULT_MAX_COMPARE_LOAD_BYTES,
                );
                load_reject_full_ms.push(t_rej.elapsed().as_secs_f64() * 1000.0);
                if rej != Err(LoadScheduleError::QueueFull) {
                    r3_safety_ok = false;
                }
                let t_poll = Instant::now();
                let evs = mgr.poll_completed();
                load_poll_terminal_ms.push(t_poll.elapsed().as_secs_f64() * 1000.0);
                if evs.len() != 12 || mgr.outstanding_count() != 0 || mgr.load_budget_usage().0 != 0
                {
                    r3_safety_ok = false;
                }
            }
            rb.wait();
            for h in hs {
                let _ = h.join();
            }

            // Capture Shell's live `diff_loader` peaks and idle-zero invariants.
            load_peak_outstanding = s.diff_loader.peak_outstanding().max(mgr.peak_outstanding());
            load_peak_terminal_events = s
                .diff_loader
                .peak_terminal_events()
                .max(mgr.peak_terminal_events());
            load_peak_budget_bytes = s.diff_loader.load_budget_snapshot().2;
            load_final_outstanding = s.diff_loader.outstanding_count();
            load_final_reserved_bytes = s.diff_loader.load_budget_usage().0;
            if load_final_outstanding != 0 || load_final_reserved_bytes != 0 {
                r3_safety_ok = false;
            }
            pool_peak_workers = crate::diff_session::global_worker_pool().peak_in_use();
        });
        let _ = std::fs::remove_dir_all(&r2_tmp_dir);

        // =========================================================================
        // A-4 Real-Shell Integration Verification (§14):
        //   1. Cross-encoding diff (UTF-8 vs Shift_JIS), GUI merge (Left->Right),
        //      Undo/Redo, active-pane-only save via `active_save_target_view()`,
        //      and exact Shift_JIS bytes on disk (left file untouched).
        //   2. External change conflict -> `record_external_conflict_banner()` +
        //      `compare_view_with_disk_snapshot()` (read-only snapshot rejected by
        //      `active_save_target_view()`, local unsaved edit preserved, disk not overwritten).
        //   3. Comparison-only dirty Document autosave + lightweight `SessionStore`
        //      diff_tabs persistence/restoration + N-A1-04 independent recovery.
        // =========================================================================
        let mut a4_fail_mask: u32 = 0;
        let a4_tmp_dir = state_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join(format!("a4_shell_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&a4_tmp_dir);
        let a4_left = a4_tmp_dir.join("a4_left_utf8.txt");
        let a4_right = a4_tmp_dir.join("a4_right_sjis.txt");
        let a4_missing = a4_tmp_dir.join("a4_missing_never_create.txt");
        let a4_left_text = "日本語見出し：Shift_JIS自動判定テスト文書\n共通行1：ｱｲｳｴｵｶｷｸｹｺ\n共通行2：あいうえおかきくけこさしすせそ\n左側マージ本文：新しい日本語テキスト\n";
        let a4_right_text = "日本語見出し：Shift_JIS自動判定テスト文書\n共通行1：ｱｲｳｴｵｶｷｸｹｺ\n共通行2：あいうえおかきくけこさしすせそ\n右側旧本文：古い日本語テキスト\n";
        let _ = std::fs::write(&a4_left, a4_left_text);
        if let Ok(sjis_bytes) =
            momiji_storage::encode(a4_right_text, Encoding::ShiftJis, false, None)
        {
            let _ = std::fs::write(&a4_right, &sjis_bytes);
        } else {
            a4_fail_mask |= 1 << 0;
        }

        // Attach UTF-8 & explicit Shift_JIS documents in real Shell and open a comparison tab.
        let mut a4_first_diff_id: Option<u64> = None;
        let _ = weak.update_in(cx, |s, window, cx| {
            let pair_views = s.editor.update(cx, |ed, _| {
                let dl = ed
                    .app
                    .attach_opened(crate::OpenDocument::load(&a4_left, Some(Encoding::Utf8))?)?;
                let vl = ed.app.add_view(dl, Mode::Text)?;
                let dr = ed
                    .app
                    .attach_opened(crate::OpenDocument::load(&a4_right, Some(Encoding::ShiftJis))?)?;
                let vr = ed.app.add_view(dr, Mode::Text)?;
                Ok::<_, crate::AppError>((vl, vr))
            });
            if let Ok((vl, vr)) = pair_views {
                let a4_left_tab_idx = s.tabs.len();
                s.tabs.push(super::Tab::new(vl, "a4_left_utf8.txt".into()));
                let a4_right_tab_idx = s.tabs.len();
                s.tabs.push(super::Tab::new(vr, "a4_right_sjis.txt".into()));
                s.open_diff_from_choices(
                    super::diff_panel::CompareSourceChoice::OpenTab(a4_left_tab_idx),
                    super::diff_panel::CompareSourceChoice::OpenTab(a4_right_tab_idx),
                    DiffOptions::default(),
                    window,
                    cx,
                );
                a4_first_diff_id = s.active_diff_tab_id();
            } else {
                a4_fail_mask |= 1 << 0;
            }
        });
        for _ in 0..400 {
            let mut ready = false;
            let _ = weak.update_in(cx, |s, window, cx| {
                let _ = s.poll_all_diff_tabs(window, cx);
                if let Some(id) = s.active_diff_tab_id()
                    && let Some(tab) = s.diff_tabs.get(&id)
                {
                    ready = !s.diff_loader.is_busy()
                        && s.pending_diff_pairs.is_empty()
                        && tab.active_load_request.is_none()
                        && tab.session.latest_result().is_some()
                        // (The result comes a moment before its worker ends; until then a
                        // merge is refused as "in progress".)
                        && !tab.session.is_running()
                        && tab.side_view(DiffPaneSide::Right).is_some()
                        && tab.side_view(DiffPaneSide::Left).is_some();
                }
            });
            if ready {
                break;
            }
            cx.background_executor()
                .timer(Duration::from_millis(10))
                .await;
        }

        let mut a4_right_view_opt: Option<crate::ViewId> = None;
        let _ = weak.update_in(cx, |s, window, cx| {
            if let Some(id) = s.active_diff_tab_id() {
                if let Some(tab) = s.diff_tabs.get_mut(&id) {
                    tab.active_pane = DiffPaneSide::Right;
                    a4_right_view_opt = tab.side_view(DiffPaneSide::Right);
                }
                let save_target = s.active_save_target_view(cx).ok();
                if save_target != a4_right_view_opt || a4_right_view_opt.is_none() {
                    a4_fail_mask |= 1 << 1;
                }
                // Apply GUI merge Left -> Right (UTF-8 -> Shift_JIS) via real Shell (async)!
                s.request_active_diff_merge(
                    MergeDirection::LeftToRight,
                    momiji_core::diff::MergeSelection::AllHunks,
                    window,
                    cx,
                );
            } else {
                a4_fail_mask |= 1 << 2;
            }
        });

        // Wait for async merge prepare & apply to finish via real Shell polling.
        for _ in 0..400 {
            let mut merged = false;
            let _ = weak.update_in(cx, |s, window, cx| {
                let _ = s.poll_all_diff_tabs(window, cx);
                if let Some(rv) = a4_right_view_opt {
                    let app = &s.editor.read(cx).app;
                    if let Ok(sn) = app.snapshot(rv)
                        && let Ok(txt) = sn.text(BytePos(0)..BytePos(sn.byte_len()))
                        && txt.contains("左側マージ本文")
                    {
                        merged = true;
                    }
                }
            });
            if merged {
                break;
            }
            cx.background_executor()
                .timer(Duration::from_millis(10))
                .await;
        }

        let _ = weak.update_in(cx, |s, window, cx| {
            if let Some(rv) = a4_right_view_opt {
                let app = &s.editor.read(cx).app;
                let text_after = app
                    .snapshot(rv)
                    .ok()
                    .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())
                    .unwrap_or_default();
                let enc_after = app.file_info(rv).map(|fi| fi.encoding).ok();
                let dirty_after = app.view_state(rv).map(|st| st.dirty).unwrap_or(false);
                if !text_after.contains("左側マージ本文")
                    || enc_after != Some(Encoding::ShiftJis)
                    || !dirty_after
                {
                    a4_fail_mask |= 1 << 3;
                }
                // Verify Undo -> Redo round-trip on the merged Shift_JIS document.
                s.editor.update(cx, |ed, _| {
                    if ed.app.dispatch(rv, CommandId::Undo, CommandArgs::None).is_err() {
                        a4_fail_mask |= 1 << 4;
                    }
                });
                let undone = s
                    .editor
                    .read(cx)
                    .app
                    .snapshot(rv)
                    .ok()
                    .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())
                    .unwrap_or_default();
                if !undone.contains("右側旧本文") {
                    a4_fail_mask |= 1 << 5;
                }
                s.editor.update(cx, |ed, _| {
                    if ed.app.dispatch(rv, CommandId::Redo, CommandArgs::None).is_err() {
                        a4_fail_mask |= 1 << 6;
                    }
                });
                // Save active right pane via real App save path and verify Shift_JIS bytes on disk.
                let save_res = s.editor.update(cx, |ed, _| {
                    let job = match ed.app.dispatch(rv, CommandId::Save, CommandArgs::None)? {
                        crate::CommandResult::SaveRequested(j) => j,
                        _ => return Err(crate::AppError::SavePathRequired),
                    };
                    let done = job.run();
                    ed.app.complete_save(done)
                });
                if save_res.is_err() {
                    a4_fail_mask |= 1 << 7;
                }
                if let Ok(raw_disk) = std::fs::read(&a4_right) {
                    let expected_sjis = momiji_storage::encode(
                        a4_left_text,
                        Encoding::ShiftJis,
                        false,
                        None,
                    )
                    .unwrap_or_default();
                    if raw_disk != expected_sjis {
                        a4_fail_mask |= 1 << 8;
                    }
                } else {
                    a4_fail_mask |= 1 << 9;
                }
                // Make local unsaved edit, mutate disk externally, record conflict banner,
                // and open read-only disk snapshot comparison without approving overwrite.
                s.editor.update(cx, |ed, _| {
                    let _ = ed.app.dispatch(
                        rv,
                        CommandId::ReplaceSelection,
                        CommandArgs::Text("未保存ローカル変更_".into()),
                    );
                });
                if let Ok(ext_sjis) = momiji_storage::encode(
                    "外部変更テキスト\n",
                    Encoding::ShiftJis,
                    false,
                    None,
                ) {
                    let _ = std::fs::write(&a4_right, &ext_sjis);
                }
                let ext_fp_a4 = momiji_storage::FileFingerprint::capture(&a4_right, u64::MAX).ok();
                s.record_external_conflict_banner(
                    rv,
                    a4_right.clone(),
                    momiji_storage::ExternalChangeKind::ContentModified,
                    ext_fp_a4,
                    Some(window),
                    cx,
                );
                if s.phase7.external_conflict.is_none() {
                    a4_fail_mask |= 1 << 10;
                }
                s.compare_view_with_disk_snapshot(rv, a4_right.clone(), window, cx);
            } else {
                a4_fail_mask |= 1 << 11;
            }
        });

        // Wait for async read-only disk snapshot comparison to finish loading in a NEW diff tab.
        for _ in 0..400 {
            let mut ready = false;
            let _ = weak.update_in(cx, |s, window, cx| {
                let _ = s.poll_all_diff_tabs(window, cx);
                if let Some(id) = s.active_diff_tab_id()
                    && Some(id) != a4_first_diff_id
                    && let Some(tab) = s.diff_tabs.get(&id)
                {
                    ready = !s.diff_loader.is_busy()
                        && s.pending_diff_pairs.is_empty()
                        && tab.active_load_request.is_none()
                        && tab.session.latest_result().is_some();
                }
            });
            if ready {
                break;
            }
            cx.background_executor()
                .timer(Duration::from_millis(10))
                .await;
        }

        let _ = weak.update_in(cx, |s, window, cx| {
            // Verify read-only disk snapshot pane is rejected by active_save_target_view()
            // and local unsaved edit + external disk file are both untouched.
            if let Some(id) = s.active_diff_tab_id() {
                if let Some(tab) = s.diff_tabs.get_mut(&id) {
                    tab.active_pane = DiffPaneSide::Right; // read-only disk snapshot
                }
                if s.active_save_target_view(cx).is_ok() {
                    a4_fail_mask |= 1 << 12;
                }
            } else {
                a4_fail_mask |= 1 << 13;
            }
            if let Some(rv) = a4_right_view_opt {
                let local_txt = s
                    .editor
                    .read(cx)
                    .app
                    .snapshot(rv)
                    .ok()
                    .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())
                    .unwrap_or_default();
                if !local_txt.contains("未保存ローカル変更_") {
                    a4_fail_mask |= 1 << 14;
                }
            }
            if let Ok(ext_raw) = std::fs::read(&a4_right) {
                let expected_ext = momiji_storage::encode(
                    "外部変更テキスト\n",
                    Encoding::ShiftJis,
                    false,
                    None,
                )
                .unwrap_or_default();
                if ext_raw != expected_ext {
                    a4_fail_mask |= 1 << 15;
                }
            } else {
                a4_fail_mask |= 1 << 16;
            }

            // 3. Isolated RecoveryStore + lightweight SessionStore diff_tabs + N-A1-04 check.
            let a4_data_dir = a4_tmp_dir.join("data");
            let _ = std::fs::create_dir_all(&a4_data_dir);
            if let (Ok(rec), Ok(sess)) = (
                momiji_storage::RecoveryStore::open(&a4_data_dir),
                momiji_storage::SessionStore::new(&a4_data_dir),
            ) {
                let _ = rec.write_autosave_detailed(
                    "a4_shell_diff_dirty",
                    1,
                    None,
                    None,
                    Encoding::ShiftJis,
                    false,
                    momiji_storage::LineEnding::Lf,
                    2,
                    "比較専用未保存テキスト\n".as_bytes(),
                );
                let default_win = momiji_storage::WindowRect {
                    x: 0,
                    y: 0,
                    width: 1000,
                    height: 700,
                };
                let st = momiji_storage::SessionState {
                    clean_exit: false,
                    active_tab: 0,
                    window: default_win,
                    tabs: Vec::new(),
                    folder_compare_tabs: Vec::new(),
                    diff_tabs: vec![
                        momiji_storage::SessionDiffTab {
                            tab_index: 0,
                            left: momiji_storage::SessionDiffSide {
                                doc_id: None,
                                path: Some(a4_left.clone()),
                                recovery_doc_id: None,
                                read_only: false,
                            },
                            right: momiji_storage::SessionDiffSide {
                                doc_id: None,
                                path: Some(a4_right.clone()),
                                recovery_doc_id: None,
                                read_only: false,
                            },
                            options_bits: 0,
                            swapped: false,
                            active_pane_right: true,
                            sync_scroll: true,
                            split_ratio_pct: 50,
                            visual_top_row: 0,
                        },
                        momiji_storage::SessionDiffTab {
                            tab_index: 1,
                            left: momiji_storage::SessionDiffSide {
                                doc_id: None,
                                path: Some(a4_missing.clone()),
                                recovery_doc_id: None,
                                read_only: false,
                            },
                            right: momiji_storage::SessionDiffSide {
                                doc_id: None,
                                path: Some(a4_right.clone()),
                                recovery_doc_id: None,
                                read_only: false,
                            },
                            options_bits: 0,
                            swapped: false,
                            active_pane_right: false,
                            sync_scroll: true,
                            split_ratio_pct: 50,
                            visual_top_row: 0,
                        },
                    ],
                };
                if sess.save(&st).is_ok() {
                    if let Ok(Some(restored)) = sess.restore(default_win, 16 * 1024 * 1024) {
                        if restored.diff_tabs.len() != 2
                            || restored.diff_tabs[0].status
                                != momiji_storage::RestoredDiffTabStatus::Ready
                            || restored.diff_tabs[1].status
                                != momiji_storage::RestoredDiffTabStatus::MissingOrUnreadable
                            || a4_missing.exists()
                        {
                            a4_fail_mask |= 1 << 17;
                        }
                    } else {
                        a4_fail_mask |= 1 << 18;
                    }
                } else {
                    a4_fail_mask |= 1 << 19;
                }
                if let Ok(cands) = rec.scan_recovery_candidates() {
                    if cands.len() != 1
                        || cands[0].status != momiji_storage::RecoveryCandidateStatus::Valid
                    {
                        a4_fail_mask |= 1 << 20;
                    }
                } else {
                    a4_fail_mask |= 1 << 21;
                }
            } else {
                a4_fail_mask |= 1 << 22;
            }

            // Close all diff tabs created by A-4 block and clear banner.
            s.phase7.external_conflict = None;
            while let Some(pos) = s.tabs.iter().position(|t| t.diff_tab.is_some()) {
                s.remove_tab(pos, window, cx);
            }
        });
        let _ = std::fs::remove_dir_all(&a4_tmp_dir);

        // =========================================================================
        // A-4-R1 Real-Shell Verification (B-A4-01 & B-A4-02):
        //   Part 1 (B-A4-01): Real `conflict_action_*` product handlers on Shell:
        //     - Save As after switching to ANOTHER tab still saves original conflict doc
        //     - Stale `conflict_id` rejected after newer conflict event
        //     - `conflict_action_confirm_overwrite` uses ApprovedConflictReplace & updates disk
        //     - `conflict_action_discard_and_reload` fails closed on disk re-change (keeps edit)
        //       and succeeds on matching disk (updates existing doc in-place, NO extra tab)
        //   Part 2 (B-A4-02): Real `Shell::apply_restored_session` with mixed tab order:
        //     - `[Normal(f_a, doc_a), Diff(f_a[doc_a] <-> f_b[doc_b], swapped/opts/pane/scroll/split),
        //        Normal(f_b, doc_b), Diff(f_b[doc_b] <-> f_c[RO])]`
        //     - Active comparison tab (`active_tab = 1`), shared Document across normal & diff tabs,
        //       read-only non-merge, and 0 residual load reservations on teardown.
        // =========================================================================
        let mut a4_r1_conflict_mask: u32 = 0;
        let mut a4_r1_session_mask: u32 = 0;
        let r1_tmp = state_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join(format!("a4_r1_shell_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&r1_tmp);
        let c_file = r1_tmp.join("conflict_target.txt");
        let other_file = r1_tmp.join("other_tab.txt");
        let save_as_out = r1_tmp.join("conflict_saved_as.txt");
        let _ = std::fs::write(&c_file, "ORIG_CONFLICT_DOC\n");
        let _ = std::fs::write(&other_file, "OTHER_UNRELATED_TAB\n");

        let mut c_view_opt: Option<crate::ViewId> = None;
        let mut cid_1 = 0u64;
        let _ = weak.update_in(cx, |s, window, cx| {
            let views = s.editor.update(cx, |ed, _| {
                let d1 = ed
                    .app
                    .attach_opened(crate::OpenDocument::load(&c_file, Some(Encoding::Utf8))?)?;
                let v1 = ed.app.add_view(d1, Mode::Text)?;
                let d2 = ed
                    .app
                    .attach_opened(crate::OpenDocument::load(&other_file, Some(Encoding::Utf8))?)?;
                let v2 = ed.app.add_view(d2, Mode::Text)?;
                let _ = ed.app.dispatch(
                    v1,
                    CommandId::ReplaceSelection,
                    CommandArgs::Text("UNSAVED_CONFLICT_EDIT_".into()),
                );
                Ok::<_, crate::AppError>((v1, v2))
            });
            if let Ok((v1, v2)) = views {
                c_view_opt = Some(v1);
                s.tabs.push(super::Tab::new(v1, "conflict_target.txt".into()));
                let other_idx = s.tabs.len();
                s.tabs.push(super::Tab::new(v2, "other_tab.txt".into()));
                // Mutate c_file externally, record conflict on v1, then SWITCH ACTIVE TAB to other_tab!
                let _ = std::fs::write(&c_file, "EXTERNAL_DISK_V1\n");
                let fp1 = momiji_storage::FileFingerprint::capture(&c_file, u64::MAX).ok();
                cid_1 = s
                    .record_external_conflict_banner(
                        v1,
                        c_file.clone(),
                        momiji_storage::ExternalChangeKind::ContentModified,
                        fp1,
                        Some(window),
                        cx,
                    )
                    .unwrap_or(0);
                s.activate_tab(other_idx, window, cx);
                // Save As from conflict banner while other_tab is active MUST save v1 (NOT other_tab)!
                s.conflict_action_save_as(cid_1, Some(save_as_out.clone()), window, cx);
            } else {
                a4_r1_conflict_mask |= 1 << 0;
            }
        });
        for _ in 0..200 {
            if save_as_out.exists() {
                break;
            }
            cx.background_executor()
                .timer(Duration::from_millis(10))
                .await;
        }
        let saved_as_body = std::fs::read_to_string(&save_as_out).unwrap_or_default();
        if !saved_as_body.contains("UNSAVED_CONFLICT_EDIT_")
            || saved_as_body.contains("OTHER_UNRELATED_TAB")
        {
            a4_r1_conflict_mask |= 1 << 1;
        }

        // Re-open c_file fresh for explicit overwrite + stale conflict_id + discard & reload checks.
        let mut c2_view_opt: Option<crate::ViewId> = None;
        let mut tab_count_before_reload = 0usize;
        let _ = weak.update_in(cx, |s, window, cx| {
            let v = s.editor.update(cx, |ed, _| {
                let d = ed
                    .app
                    .attach_opened(crate::OpenDocument::load(&c_file, Some(Encoding::Utf8))?)?;
                let v = ed.app.add_view(d, Mode::Text)?;
                let _ = ed.app.dispatch(
                    v,
                    CommandId::ReplaceSelection,
                    CommandArgs::Text("LOCAL_OVERWRITE_".into()),
                );
                Ok::<_, crate::AppError>(v)
            });
            if let Ok(v) = v {
                c2_view_opt = Some(v);
                s.tabs.push(super::Tab::new(v, "conflict_target2.txt".into()));
                let _ = std::fs::write(&c_file, "EXTERNAL_DISK_V2\n");
                let fp2 = momiji_storage::FileFingerprint::capture(&c_file, u64::MAX).ok();
                let cid_old = s
                    .record_external_conflict_banner(
                        v,
                        c_file.clone(),
                        momiji_storage::ExternalChangeKind::ContentModified,
                        fp2,
                        Some(window),
                        cx,
                    )
                    .unwrap_or(0);
                // Trigger a NEWER conflict event -> `cid_old` MUST be rejected! (Phase 10-1-R1: a
                // second report of the same state is the same conflict, so the file really
                // changes once more.)
                let _ = std::fs::write(&c_file, "EXTERNAL_DISK_V2_AND_MORE\n");
                let newer = momiji_storage::FileFingerprint::capture(&c_file, u64::MAX).ok();
                let cid_new = s
                    .record_external_conflict_banner(
                        v,
                        c_file.clone(),
                        momiji_storage::ExternalChangeKind::ContentModified,
                        newer,
                        Some(window),
                        cx,
                    )
                    .unwrap_or(0);
                s.conflict_action_confirm_overwrite(cid_old, window, cx);
                if s.phase7.external_conflict.as_ref().map(|c| c.conflict_id) != Some(cid_new) {
                    a4_r1_conflict_mask |= 1 << 2;
                }
                // Now execute with valid `cid_new` -> atomic ApprovedConflictReplace MUST succeed!
                s.conflict_action_confirm_overwrite(cid_new, window, cx);
            } else {
                a4_r1_conflict_mask |= 1 << 3;
            }
        });
        for _ in 0..200 {
            // (The text is in the file before the save has ended; until then "Discard & Reload"
            // is refused.)
            let saving = weak
                .update(cx, |s, cx| {
                    c2_view_opt.is_some_and(|v| {
                        let state = s.editor.read(cx).app.view_state(v);
                        state.is_ok_and(|st| st.save == crate::SaveStatus::InProgress)
                    })
                })
                .unwrap_or(false);
            if !saving
                && std::fs::read_to_string(&c_file)
                    .unwrap_or_default()
                    .contains("LOCAL_OVERWRITE_")
            {
                break;
            }
            cx.background_executor()
                .timer(Duration::from_millis(10))
                .await;
        }
        if !std::fs::read_to_string(&c_file)
            .unwrap_or_default()
            .contains("LOCAL_OVERWRITE_")
        {
            a4_r1_conflict_mask |= 1 << 4;
        }

        // Now test Discard & Reload: first fail-closed on disk re-change, then succeed in-place!
        let _ = weak.update_in(cx, |s, window, cx| {
            if let Some(v) = c2_view_opt {
                s.editor.update(cx, |ed, _| {
                    let _ = ed.app.dispatch(
                        v,
                        CommandId::ReplaceSelection,
                        CommandArgs::Text("DIRTY_BEFORE_RELOAD_".into()),
                    );
                });
                let _ = std::fs::write(&c_file, "DISK_RELOAD_V3\n");
                let fp3 = momiji_storage::FileFingerprint::capture(&c_file, u64::MAX).ok();
                let cid3 = s
                    .record_external_conflict_banner(
                        v,
                        c_file.clone(),
                        momiji_storage::ExternalChangeKind::ContentModified,
                        fp3,
                        Some(window),
                        cx,
                    )
                    .unwrap_or(0);
                // Disk changes AGAIN before reload executes -> MUST fail closed and keep DIRTY_BEFORE_RELOAD_!
                let _ = std::fs::write(&c_file, "DISK_RELOAD_V4\n");
                s.conflict_action_discard_and_reload(cid3, window, cx);
            }
        });
        cx.background_executor()
            .timer(Duration::from_millis(120))
            .await;
        let _ = weak.update_in(cx, |s, window, cx| {
            if let Some(v) = c2_view_opt {
                let txt = s
                    .editor
                    .read(cx)
                    .app
                    .snapshot(v)
                    .ok()
                    .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())
                    .unwrap_or_default();
                if !txt.contains("DIRTY_BEFORE_RELOAD_") {
                    a4_r1_conflict_mask |= 1 << 5;
                }
                // Now record fresh fingerprint for V4 and discard & reload in-place!
                let fp4 = momiji_storage::FileFingerprint::capture(&c_file, u64::MAX).ok();
                let cid4 = s
                    .record_external_conflict_banner(
                        v,
                        c_file.clone(),
                        momiji_storage::ExternalChangeKind::ContentModified,
                        fp4,
                        Some(window),
                        cx,
                    )
                    .unwrap_or(0);
                tab_count_before_reload = s.tabs.len();
                s.conflict_action_discard_and_reload(cid4, window, cx);
            }
        });
        for _ in 0..200 {
            let mut reloaded = false;
            let _ = weak.update_in(cx, |s, window, cx| {
                let _ = s.poll_all_diff_tabs(window, cx);
                reloaded = c2_view_opt.is_some_and(|v| {
                    s.editor
                        .read(cx)
                        .app
                        .snapshot(v)
                        .ok()
                        .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())
                        .is_some_and(|t| t == "DISK_RELOAD_V4\n")
                });
            });
            if reloaded {
                break;
            }
            cx.background_executor()
                .timer(Duration::from_millis(10))
                .await;
        }
        let _ = weak.update_in(cx, |s, _window, cx| {
            if let Some(v) = c2_view_opt {
                let txt = s
                    .editor
                    .read(cx)
                    .app
                    .snapshot(v)
                    .ok()
                    .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())
                    .unwrap_or_default();
                let dirty = s
                    .editor
                    .read(cx)
                    .app
                    .view_state(v)
                    .map(|st| st.dirty)
                    .unwrap_or(true);
                if txt != "DISK_RELOAD_V4\n" || dirty || s.tabs.len() != tab_count_before_reload {
                    a4_r1_conflict_mask |= 1 << 6;
                }
            }
            // Keep-edits & cancel must be no-op on doc/disk.
            if let Some(v) = c_view_opt {
                let cid5 = s
                    .record_external_conflict_banner(
                        v,
                        c_file.clone(),
                        momiji_storage::ExternalChangeKind::ContentModified,
                        None,
                        None,
                        cx,
                    )
                    .unwrap_or(0);
                s.conflict_action_cancel(cid5, cx);
                if s.phase7.external_conflict.is_some() {
                    a4_r1_conflict_mask |= 1 << 7;
                }
            }
        });

        // --- Part 2 (B-A4-02): Real Shell `apply_restored_session` with mixed order + shared Docs ---
        let f_a = r1_tmp.join("sess_a.txt");
        let f_b = r1_tmp.join("sess_b.txt");
        let f_c = r1_tmp.join("sess_c_ro.txt");
        let f_a_body: String = (1..=25).map(|i| format!("FILE_A_LINE_{i}\n")).collect();
        let f_b_body: String = (1..=25)
            .map(|i| {
                if i % 5 == 0 {
                    format!("FILE_B_MOD_{i}\n")
                } else {
                    format!("FILE_A_LINE_{i}\n")
                }
            })
            .collect();
        let _ = std::fs::write(&f_a, &f_a_body);
        let _ = std::fs::write(&f_b, &f_b_body);
        let _ = std::fs::write(&f_c, "FILE_C_RO_LINE1\n");

        let mut base_tab_count_before_restore = 0usize;
        let _ = weak.update_in(cx, |s, window, cx| {
            base_tab_count_before_restore = s.tabs.len();
            let restored = momiji_storage::RestoredSession {
                was_crash_recovery: false,
                active_tab: 1, // Active COMPARISON tab!
                window: momiji_storage::WindowRect {
                    x: 0,
                    y: 0,
                    width: 1200,
                    height: 800,
                },
                folder_compare_tabs: Vec::new(),
                tabs: vec![
                    momiji_storage::RestoredTab {
                        tab: momiji_storage::SessionTab {
                            doc_id: "doc_shared_a".into(),
                            path: Some(f_a.clone()),
                            display_mode: "Text".into(),
                            split_ratio_pct: 50,
                            caret_byte: 0,
                            selection_start: 0,
                            selection_end: 0,
                            scroll_y: 0,
                            recovery_doc_id: None,
                            is_large_file: false,
                        },
                        status: momiji_storage::RestoredTabStatus::Ready,
                    },
                    momiji_storage::RestoredTab {
                        tab: momiji_storage::SessionTab {
                            doc_id: "doc_shared_b".into(),
                            path: Some(f_b.clone()),
                            display_mode: "Text".into(),
                            split_ratio_pct: 50,
                            caret_byte: 0,
                            selection_start: 0,
                            selection_end: 0,
                            scroll_y: 0,
                            recovery_doc_id: None,
                            is_large_file: false,
                        },
                        status: momiji_storage::RestoredTabStatus::Ready,
                    },
                ],
                diff_tabs: vec![
                    momiji_storage::RestoredDiffTab {
                        tab: momiji_storage::SessionDiffTab {
                            tab_index: 1, // Interleaved between Normal A (0) and Normal B (2)!
                            left: momiji_storage::SessionDiffSide {
                                doc_id: Some("doc_shared_a".into()),
                                path: Some(f_a.clone()),
                                recovery_doc_id: None,
                                read_only: false,
                            },
                            right: momiji_storage::SessionDiffSide {
                                doc_id: Some("doc_shared_b".into()),
                                path: Some(f_b.clone()),
                                recovery_doc_id: None,
                                read_only: false,
                            },
                            options_bits: 1 << 0, // ignore_case
                            swapped: true,
                            active_pane_right: true,
                            sync_scroll: false,
                            split_ratio_pct: 65,
                            visual_top_row: 9,
                        },
                        status: momiji_storage::RestoredDiffTabStatus::Ready,
                    },
                    momiji_storage::RestoredDiffTab {
                        tab: momiji_storage::SessionDiffTab {
                            tab_index: 3, // After Normal B (2)!
                            left: momiji_storage::SessionDiffSide {
                                doc_id: Some("doc_shared_b".into()),
                                path: Some(f_b.clone()),
                                recovery_doc_id: None,
                                read_only: false,
                            },
                            right: momiji_storage::SessionDiffSide {
                                doc_id: None,
                                path: Some(f_c.clone()),
                                recovery_doc_id: None,
                                read_only: true, // Read-only disk snapshot!
                            },
                            options_bits: 0,
                            swapped: false,
                            active_pane_right: false,
                            sync_scroll: true,
                            split_ratio_pct: 50,
                            visual_top_row: 0,
                        },
                        status: momiji_storage::RestoredDiffTabStatus::Ready,
                    },
                ],
            };
            s.apply_restored_session(restored, window, cx);
        });

        for _ in 0..400 {
            let mut done = false;
            let _ = weak.update_in(cx, |s, window, cx| {
                let _ = s.poll_all_diff_tabs(window, cx);
                let restored_slice = &s.tabs[base_tab_count_before_restore..];
                done = restored_slice.len() == 4
                    && restored_slice.iter().all(|t| t.restore_slot_id.is_none())
                    && !s.diff_loader.is_busy()
                    && s.pending_diff_pairs.is_empty();
            });
            if done {
                break;
            }
            cx.background_executor()
                .timer(Duration::from_millis(10))
                .await;
        }

        let _ = weak.update_in(cx, |s, window, cx| {
            let base = base_tab_count_before_restore;
            if s.tabs.len() != base + 4 {
                a4_r1_session_mask |= 1 << 0;
            } else {
                // Verify mixed order: [Normal A, Diff 1, Normal B, Diff 2]
                if s.tabs[base].diff_tab.is_some()
                    || s.tabs[base + 1].diff_tab.is_none()
                    || s.tabs[base + 2].diff_tab.is_some()
                    || s.tabs[base + 3].diff_tab.is_none()
                {
                    a4_r1_session_mask |= 1 << 1;
                }
                // Verify active comparison tab (`base + 1`)
                if s.active != base + 1 {
                    a4_r1_session_mask |= 1 << 2;
                }
                // Phase 8-8-6-R1: a filled normal slot is an ordinary editable tab. A kept
                // placeholder mark made Undo/Redo/Cut/Paste refuse as "read-only" after a
                // restart (the wait above used to time out silently on it).
                if s.tabs[base].restore_slot_id.is_some()
                    || s.tabs[base + 2].restore_slot_id.is_some()
                {
                    a4_r1_session_mask |= 1 << 10;
                }
                s.activate_tab(base, window, cx);
                if s.active != base || s.document_edit_refusal(cx).is_some() {
                    a4_r1_session_mask |= 1 << 11;
                }
                s.activate_tab(base + 1, window, cx);
                let app = &s.editor.read(cx).app;
                let doc_a_norm = app.view_state(s.tabs[base].view).ok().map(|st| st.document);
                let doc_b_norm = app
                    .view_state(s.tabs[base + 2].view)
                    .ok()
                    .map(|st| st.document);

                if let Some(d1_id) = s.tabs[base + 1].diff_tab
                    && let Some(d1) = s.diff_tabs.get(&d1_id)
                {
                    // Verify swap, active_pane, sync_scroll, split_ratio, visual_top_row, options
                    if !d1.swapped
                        || d1.active_pane != DiffPaneSide::Right
                        || d1.scroll.sync_scroll
                        || (d1.split_ratio - 0.65).abs() > 0.02
                        || d1.scroll.visual_top_row != 9
                        || !d1.session.options().ignore_case
                    {
                        a4_r1_session_mask |= 1 << 3;
                    }
                    // Verify shared Document (same DocumentId, independent ViewId!)
                    let lv1 = d1.side_view(DiffPaneSide::Left);
                    let rv1 = d1.side_view(DiffPaneSide::Right);
                    let d1_l_doc = lv1.and_then(|v| app.view_state(v).ok()).map(|st| st.document);
                    let d1_r_doc = rv1.and_then(|v| app.view_state(v).ok()).map(|st| st.document);
                    if d1_l_doc != doc_a_norm
                        || lv1 == Some(s.tabs[base].view)
                        || d1_r_doc != doc_b_norm
                        || rv1 == Some(s.tabs[base + 2].view)
                    {
                        a4_r1_session_mask |= 1 << 4;
                    }
                } else {
                    a4_r1_session_mask |= 1 << 5;
                }

                if let Some(d2_id) = s.tabs[base + 3].diff_tab
                    && let Some(d2) = s.diff_tabs.get(&d2_id)
                {
                    let lv2 = d2.side_view(DiffPaneSide::Left);
                    let d2_l_doc = lv2.and_then(|v| app.view_state(v).ok()).map(|st| st.document);
                    // Shared Document across normal tab + multiple diff tabs!
                    if d2_l_doc != doc_b_norm || lv2 == Some(s.tabs[base + 2].view) {
                        a4_r1_session_mask |= 1 << 6;
                    }
                    // Right side MUST remain read-only disk snapshot (NOT merged into editable doc)!
                    if !d2.side_read_only(DiffPaneSide::Right, app) {
                        a4_r1_session_mask |= 1 << 7;
                    }
                } else {
                    a4_r1_session_mask |= 1 << 8;
                }
            }

            // Clean up all A-4-R1 tabs and verify 0 residual load reservations.
            while s.tabs.len() > base_tab_count_before_restore {
                s.remove_tab(s.tabs.len() - 1, window, cx);
            }
            if s.diff_loader.outstanding_count() != 0 || s.diff_loader.load_budget_usage().0 != 0 {
                a4_r1_session_mask |= 1 << 9;
            }
        });
        let _ = std::fs::remove_dir_all(&r1_tmp);

        // =========================================================================
        // A-4-R2 Real-Shell Reload Budget & Shared-Scope Verification (B-A4-R1-01):
        //   - Shared-view expansion after conflict detection -> fail-closed
        //   - Cancel during reload -> preserves unsaved edits & frees reservations
        //   - Final diff_loader outstanding == 0 && reserved == 0
        // =========================================================================
        let mut a4_r2_reload_mask: u32 = 0;
        let r2_reload_tmp = state_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join(format!("a4_r2_reload_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&r2_reload_tmp);
        let r2_doc_file = r2_reload_tmp.join("scope_check.txt");
        let _ = std::fs::write(&r2_doc_file, "SCOPE_BASE\n");
        let _ = weak.update_in(cx, |s, window, cx| {
            let opened = s.editor.update(cx, |ed, _| {
                let d = ed
                    .app
                    .attach_opened(crate::OpenDocument::load(&r2_doc_file, Some(Encoding::Utf8))?)?;
                let v = ed.app.add_view(d, Mode::Text)?;
                let _ = ed.app.dispatch(
                    v,
                    CommandId::ReplaceSelection,
                    CommandArgs::Text("SCOPE_LOCAL_".into()),
                );
                Ok::<_, crate::AppError>((d, v))
            });
            if let Ok((doc_id, v1)) = opened {
                let _ = std::fs::write(&r2_doc_file, "SCOPE_EXTERNAL\n");
                let fp = momiji_storage::FileFingerprint::capture(&r2_doc_file, u64::MAX).ok();
                let cid = s
                    .record_external_conflict_banner(
                        v1,
                        r2_doc_file.clone(),
                        momiji_storage::ExternalChangeKind::ContentModified,
                        fp,
                        Some(window),
                        cx,
                    )
                    .unwrap_or(0);
                // Add an EXTRA shared view after conflict detection -> expands shared scope!
                let v2 = s.editor.update(cx, |ed, _| ed.app.add_view(doc_id, Mode::Text).ok());
                s.conflict_action_discard_and_reload(cid, window, cx);
                // MUST be rejected immediately (no pending reload, local edit preserved)!
                let still_local = s
                    .editor
                    .read(cx)
                    .app
                    .snapshot(v1)
                    .ok()
                    .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())
                    .is_some_and(|t| t.contains("SCOPE_LOCAL_"));
                if !still_local || s.diff_loader.is_busy() {
                    a4_r2_reload_mask |= 1 << 0;
                }
                s.conflict_action_cancel(cid, cx);
                if let Some(v2) = v2 {
                    s.editor.update(cx, |ed, _| ed.close_view(v2));
                }
                s.editor.update(cx, |ed, _| ed.close_view(v1));
            } else {
                a4_r2_reload_mask |= 1 << 1;
            }
            if s.diff_loader.outstanding_count() != 0 || s.diff_loader.load_budget_usage().0 != 0 {
                a4_r2_reload_mask |= 1 << 2;
            }
        });
        let _ = std::fs::remove_dir_all(&r2_reload_tmp);

        let report = format!(
            "A3_GPUI_HARNESS_STATUS={}\nA3_R1_SHELL_SAFETY_STATUS={}\nA3_R2_SHELL_SAFETY_STATUS={}\nA3_R3_SHELL_SAFETY_STATUS={}\nA4_SHELL_INTEGRATION_STATUS={}\nA4_R1_CONFLICT_SHELL_STATUS={}\nA4_R1_SESSION_RESTORE_STATUS={}\nA4_R2_RELOAD_BUDGET_STATUS={}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\nmulti_tab_3_reserved_bytes={}\ndisplay_index_segments={}\ndisplay_index_bytes={}\npool_peak_workers={}\nload_peak_outstanding={}\nload_peak_terminal_events={}\nload_peak_budget_bytes={}\nload_final_outstanding={}\nload_final_reserved_bytes={}\n",
            if functional_checks_ok { "PASS" } else { "FAIL" },
            if r1_safety_ok { "PASS" } else { "FAIL" },
            if r2_safety_ok { "PASS" } else { "FAIL" },
            if r3_safety_ok { "PASS" } else { "FAIL" },
            if a4_fail_mask == 0 {
                "PASS".to_string()
            } else {
                format!("FAIL({a4_fail_mask:#x})")
            },
            if a4_r1_conflict_mask == 0 {
                "PASS".to_string()
            } else {
                format!("FAIL({a4_r1_conflict_mask:#x})")
            },
            if a4_r1_session_mask == 0 {
                "PASS".to_string()
            } else {
                format!("FAIL({a4_r1_session_mask:#x})")
            },
            if a4_r2_reload_mask == 0 {
                "PASS".to_string()
            } else {
                format!("FAIL({a4_r2_reload_mask:#x})")
            },
            format_metrics("start_compare_accept", &start_accept_ms),
            format_metrics("gui_cancel_accept", &cancel_accept_ms),
            format_metrics("result_display_reflect", &reflect_ms),
            format_metrics("diff_navigation", &nav_ms),
            format_metrics("sync_scroll", &sync_scroll_ms),
            format_metrics("option_change_response", &option_change_ms),
            format_metrics("merge_accept", &merge_accept_ms),
            format_metrics("merge_complete", &merge_complete_ms),
            format_metrics("tab_close_response", &tab_close_ms),
            format_metrics("load_accept", &load_accept_ms),
            format_metrics("load_cancel_accept", &load_cancel_accept_ms),
            format_metrics("load_reject_full", &load_reject_full_ms),
            format_metrics("load_poll_terminal", &load_poll_terminal_ms),
            multi_tab_mem_bytes,
            display_index_segments,
            display_index_bytes,
            pool_peak_workers,
            load_peak_outstanding,
            load_peak_terminal_events,
            load_peak_budget_bytes,
            load_final_outstanding,
            load_final_reserved_bytes,
        );
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&state_path)
        {
            let _ = f.write_all(report.as_bytes());
        }
        let _ = cx.update(|_, cx| cx.quit());
    })
    .detach();
}

/// Real-Shell SIGKILL crash-recovery Child Process (A-4-R2 §5 / B-A4-R1-02):
/// Runs in an isolated `MOMIJI_DATA_DIR` & `MOMIJI_A4_R2_WORKDIR`, creates real normal + comparison
/// tabs, edits through real `App::dispatch`, invokes REAL `Shell::trigger_private_autosave()`
/// (2 generations) and REAL `Shell::persist_phase7_session(false, ...)`, signals readiness via
/// `state_path`, and waits to be terminated by SIGKILL from the test harness.
pub(super) fn run_a4_r2_crash_child(
    state_path: PathBuf,
    _shell: &mut Shell,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    cx.spawn_in(window, async move |weak, cx| {
        let work_dir = std::env::var_os("MOMIJI_A4_R2_WORKDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| state_path.parent().unwrap().to_path_buf());
        let shared_path = work_dir.join("shared.txt");
        let diff_sjis_path = work_dir.join("diff_sjis.txt");
        let ro_snap_path = work_dir.join("ro_snap.txt");
        let will_delete_path = work_dir.join("will_be_deleted.txt");
        let orphan_dirty_path = work_dir.join("orphan_dirty.txt");

        let mut sjis_view_opt: Option<crate::ViewId> = None;

        let _ = weak.update_in(cx, |s, window, cx| {
            // Remove initial blank tab if present.
            let opened = s.editor.update(cx, |ed, _| {
                let d_shared = ed.app.attach_opened(crate::OpenDocument::load(
                    &shared_path,
                    Some(Encoding::Utf8),
                )?)?;
                let v_shared_norm = ed.app.add_view(d_shared, Mode::Text)?;
                let v_shared_diff = ed.app.add_view(d_shared, Mode::Text)?;

                let d_sjis = ed.app.attach_opened(crate::OpenDocument::load(
                    &diff_sjis_path,
                    Some(Encoding::ShiftJis),
                )?)?;
                let v_sjis_diff = ed.app.add_view(d_sjis, Mode::Text)?;

                // Untitled UTF-8 BOM mixed-EOL document (no path on disk!)
                let d_bom = ed.app.attach_recovered_with_fingerprint(
                    "無題BOM混在1\r\n無題BOM混在2\n無題BOM混在3\r",
                    Encoding::Utf8Bom,
                    true,
                    None,
                    None,
                )?;
                let v_bom_diff = ed.app.add_view(d_bom, Mode::Text)?;

                // Comparison-only document paired with a file that will be deleted before restart (N-A1-04)
                let d_del = ed.app.attach_opened(crate::OpenDocument::load(
                    &will_delete_path,
                    Some(Encoding::Utf8),
                )?)?;
                let v_del_diff = ed.app.add_view(d_del, Mode::Text)?;
                let d_orphan = ed.app.attach_opened(crate::OpenDocument::load(
                    &orphan_dirty_path,
                    Some(Encoding::Utf8),
                )?)?;
                let v_orphan_diff = ed.app.add_view(d_orphan, Mode::Text)?;

                // Edit through real App::dispatch!
                let _ = ed.app.dispatch(
                    v_shared_norm,
                    CommandId::ReplaceSelection,
                    CommandArgs::Text("SHARED_DIRTY_".into()),
                );
                let _ = ed.app.dispatch(
                    v_sjis_diff,
                    CommandId::ReplaceSelection,
                    CommandArgs::Text("第一世代SJIS_".into()),
                );
                let _ = ed.app.dispatch(
                    v_orphan_diff,
                    CommandId::ReplaceSelection,
                    CommandArgs::Text("ORPHAN_INDEP_".into()),
                );
                Ok::<_, crate::AppError>((
                    v_shared_norm,
                    v_shared_diff,
                    v_sjis_diff,
                    v_bom_diff,
                    v_del_diff,
                    v_orphan_diff,
                ))
            });

            if let Ok((
                v_shared_norm,
                v_shared_diff,
                v_sjis_diff,
                v_bom_diff,
                v_del_diff,
                v_orphan_diff,
            )) = opened
            {
                sjis_view_opt = Some(v_sjis_diff);
                s.tabs.clear();
                s.active = 0;
                // Tab 0: Normal tab for shared.txt
                s.tabs
                    .push(super::Tab::new(v_shared_norm, "shared.txt".into()));

                // Tab 1: Comparison tab #1 (shared.txt <-> diff_sjis.txt, swapped, right active, ignore_case)
                let d1 = s.create_diff_tab(
                    DiffSideSource::AppView {
                        view: v_shared_diff,
                        read_only: false,
                    },
                    DiffSideMeta {
                        label: "shared.txt".into(),
                        encoding: Some(Encoding::Utf8),
                        line_endings: None,
                    },
                    DiffSideSource::AppView {
                        view: v_sjis_diff,
                        read_only: false,
                    },
                    DiffSideMeta {
                        label: "diff_sjis.txt".into(),
                        encoding: Some(Encoding::ShiftJis),
                        line_endings: None,
                    },
                    DiffOptions {
                        ignore_case: true,
                        ..DiffOptions::default()
                    },
                    window,
                    cx,
                );
                if let Some(dt) = s.diff_tabs.get_mut(&d1) {
                    dt.swapped = true;
                    dt.active_pane = DiffPaneSide::Right;
                    dt.scroll.sync_scroll = false;
                }

                // Tab 2: Comparison tab #2 (untitled UTF-8 BOM mixed EOL <-> RO disk snapshot ro_snap.txt)
                let ro_text = std::fs::read_to_string(&ro_snap_path).unwrap_or_default();
                let d2 = s.create_diff_tab(
                    DiffSideSource::AppView {
                        view: v_bom_diff,
                        read_only: false,
                    },
                    DiffSideMeta {
                        label: "Untitled BOM".into(),
                        encoding: Some(Encoding::Utf8Bom),
                        line_endings: None,
                    },
                    DiffSideSource::read_only_text(
                        std::sync::Arc::<str>::from(ro_text),
                        Some(Encoding::Utf8),
                        false,
                        None,
                    ),
                    DiffSideMeta {
                        label: "ro_snap.txt (RO)".into(),
                        encoding: Some(Encoding::Utf8),
                        line_endings: None,
                    },
                    DiffOptions::default(),
                    window,
                    cx,
                );
                // Persist read-only snapshot path on tab 2 by using a read-only AppView? No, keep RO snapshot pure:
                // also create Tab 3 with `will_be_deleted.txt` <-> `orphan_dirty.txt` for N-A1-04!
                let _ = d2;
                let _d3 = s.create_diff_tab(
                    DiffSideSource::AppView {
                        view: v_del_diff,
                        read_only: false,
                    },
                    DiffSideMeta {
                        label: "will_be_deleted.txt".into(),
                        encoding: Some(Encoding::Utf8),
                        line_endings: None,
                    },
                    DiffSideSource::AppView {
                        view: v_orphan_diff,
                        read_only: false,
                    },
                    DiffSideMeta {
                        label: "orphan_dirty.txt".into(),
                        encoding: Some(Encoding::Utf8),
                        line_endings: None,
                    },
                    DiffOptions::default(),
                    window,
                    cx,
                );

                // Trigger REAL Shell autosave #1 (Generation 1)!
                s.trigger_private_autosave(window, cx);
            }
        });

        // Wait for autosave #1 to complete off-GUI-thread.
        for _ in 0..200 {
            let busy = weak
                .read_with(cx, |s, _| {
                    s.phase7
                        .autosave_in_flight
                        .load(std::sync::atomic::Ordering::Acquire)
                })
                .unwrap_or(false);
            if !busy {
                break;
            }
            cx.background_executor()
                .timer(Duration::from_millis(10))
                .await;
        }

        // Second edit to diff_sjis.txt -> REAL Shell autosave #2 (Generation 2) + REAL Session persist!
        let _ = weak.update_in(cx, |s, window, cx| {
            if let Some(v_sjis) = sjis_view_opt {
                s.editor.update(cx, |ed, _| {
                    let _ = ed.app.dispatch(
                        v_sjis,
                        CommandId::ReplaceSelection,
                        CommandArgs::Text("第二世代最新_".into()),
                    );
                });
            }
            s.trigger_private_autosave(window, cx);
        });
        for _ in 0..200 {
            let busy = weak
                .read_with(cx, |s, _| {
                    s.phase7
                        .autosave_in_flight
                        .load(std::sync::atomic::Ordering::Acquire)
                })
                .unwrap_or(false);
            if !busy {
                break;
            }
            cx.background_executor()
                .timer(Duration::from_millis(10))
                .await;
        }

        let _ = weak.update_in(cx, |s, window, cx| {
            // Focus Tab 1 (comparison tab #1) and persist REAL session with clean_exit = false!
            if s.tabs.len() > 1 {
                s.activate_tab(1, window, cx);
            }
            s.persist_phase7_session(false, window, cx);
        });

        // Signal parent test driver that real Shell autosave + session are durably persisted,
        // then idle until SIGKILL terminates this isolated process.
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&state_path)
        {
            let _ = f.write_all(b"A4_R2_CRASH_CHILD_READY=1\n");
        }
        loop {
            cx.background_executor()
                .timer(Duration::from_millis(50))
                .await;
        }
    })
    .detach();
}

/// Real-Shell Restart & Recovery Verification Process (A-4-R2 §5 / B-A4-R1-02):
/// Launches a fresh real `Shell` on the same isolated `MOMIJI_DATA_DIR` after `SIGKILL`,
/// runs real `restore_phase7_session_on_startup()`, verifies NO premature auto-apply before
/// user approval, executes real `restore_recovery_candidate()` approval handlers, verifies
/// shared Document connection across normal + comparison tabs, Shift_JIS CRLF latest generation,
/// untitled UTF-8 BOM mixed-EOL recovery, N-A1-04 independent recovery on missing diff tab,
/// re-autosave before save, explicit SaveAs byte verification, and 0 residual load reservations.
pub(super) fn run_a4_r2_restart_verify(
    state_path: PathBuf,
    _shell: &mut Shell,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    cx.spawn_in(window, async move |weak, cx| {
        let work_dir = std::env::var_os("MOMIJI_A4_R2_WORKDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| state_path.parent().unwrap().to_path_buf());
        let diff_sjis_path = work_dir.join("diff_sjis.txt");
        let will_delete_path = work_dir.join("will_be_deleted.txt");
        let saved_sjis_out = work_dir.join("recovered_sjis_saved.txt");

        let mut fail_mask: u32 = 0;

        // 1. Run REAL startup session restore (before user approves any recovery candidate).
        let _ = weak.update_in(cx, |s, window, cx| {
            if !s.phase7.lock_acquired {
                fail_mask |= 1 << 0;
            }
            if s.phase7.pending_recovery.len() < 4 {
                fail_mask |= 1 << 1;
            }
            let _ = s.restore_phase7_session_on_startup(window, cx);
            // BEFORE approval: pending_recovery MUST NOT be consumed, missing file MUST NOT be created,
            // and deferred comparison tab #1 MUST be waiting for user recovery approval!
            if s.phase7.pending_recovery.is_empty()
                || will_delete_path.exists()
                || s.phase7.pending_recovery_diff_tabs.is_empty()
            {
                fail_mask |= 1 << 2;
            }
            // Approve EVERY pending recovery candidate via REAL product handler!
            let mut guard = 0usize;
            while !s.phase7.pending_recovery.is_empty() && guard < 16 {
                s.restore_recovery_candidate(0, window, cx);
                guard += 1;
            }
        });

        // Wait for any async comparison tab loads triggered by recovery approval to finish.
        for _ in 0..300 {
            let mut done = false;
            let _ = weak.update_in(cx, |s, window, cx| {
                let _ = s.poll_all_diff_tabs(window, cx);
                done = !s.diff_loader.is_busy()
                    && s.pending_diff_pairs.is_empty()
                    && s.phase7.pending_recovery_diff_tabs.is_empty();
            });
            if done {
                break;
            }
            cx.background_executor()
                .timer(Duration::from_millis(10))
                .await;
        }

        // Verify all recovered Documents, shared Document across normal + diff tab, latest Shift_JIS gen,
        // UTF-8 BOM mixed EOL, N-A1-04 orphan independent recovery, and re-autosave before save!
        let mut sjis_view_for_save: Option<crate::ViewId> = None;
        let _ = weak.update_in(cx, |s, window, cx| {
            let app = &s.editor.read(cx).app;

            // Find recovered normal tab for shared.txt and recovered comparison tab #1!
            let mut found_shared_link = false;
            let mut found_sjis_gen2 = false;
            let mut found_bom_mixed = false;
            let mut found_orphan_indep = false;

            let normal_shared_doc = s.tabs.iter().find_map(|t| {
                if t.diff_tab.is_some() {
                    return None;
                }
                let txt = app
                    .snapshot(t.view)
                    .ok()
                    .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())?;
                if txt.contains("SHARED_DIRTY_") {
                    Some((t.view, app.view_state(t.view).ok()?.document))
                } else {
                    None
                }
            });

            for dt in s.diff_tabs.values() {
                if let (Some(lv), Some(rv)) = (
                    dt.side_view(DiffPaneSide::Left),
                    dt.side_view(DiffPaneSide::Right),
                ) {
                    let l_doc = app.view_state(lv).ok().map(|st| st.document);
                    let r_txt = app
                        .snapshot(rv)
                        .ok()
                        .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())
                        .unwrap_or_default();
                    let r_enc = app.file_info(rv).ok().map(|fi| fi.encoding);
                    if let Some((nv, ndoc)) = normal_shared_doc
                        && l_doc == Some(ndoc)
                        && lv != nv
                        && dt.swapped
                        && dt.active_pane == DiffPaneSide::Right
                        && !dt.scroll.sync_scroll
                        && dt.session.options().ignore_case
                    {
                        found_shared_link = true;
                    }
                    if r_txt.contains("第二世代最新_")
                        && r_txt.contains("第一世代SJIS_")
                        && r_enc == Some(Encoding::ShiftJis)
                    {
                        found_sjis_gen2 = true;
                        sjis_view_for_save = Some(rv);
                    }
                }
            }

            // Scan all live tabs for untitled UTF-8 BOM mixed-EOL and N-A1-04 orphan independent recovery.
            for t in &s.tabs {
                if t.diff_tab.is_some() {
                    continue;
                }
                let txt = app
                    .snapshot(t.view)
                    .ok()
                    .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())
                    .unwrap_or_default();
                let enc = app.file_info(t.view).ok().map(|fi| fi.encoding);
                if txt == "無題BOM混在1\r\n無題BOM混在2\n無題BOM混在3\r"
                    && enc == Some(Encoding::Utf8Bom)
                {
                    found_bom_mixed = true;
                }
                if txt.contains("ORPHAN_INDEP_") {
                    found_orphan_indep = true;
                }
            }

            if !found_shared_link {
                fail_mask |= 1 << 3;
            }
            if !found_sjis_gen2 {
                fail_mask |= 1 << 4;
            }
            if !found_bom_mixed {
                fail_mask |= 1 << 5;
            }
            if !found_orphan_indep {
                fail_mask |= 1 << 6;
            }
            if will_delete_path.exists() {
                fail_mask |= 1 << 7;
            }

            // Verify re-autosave before save works cleanly (second-crash safety).
            s.trigger_private_autosave(window, cx);
        });

        for _ in 0..200 {
            let busy = weak
                .read_with(cx, |s, _| {
                    s.phase7
                        .autosave_in_flight
                        .load(std::sync::atomic::Ordering::Acquire)
                })
                .unwrap_or(false);
            if !busy {
                break;
            }
            cx.background_executor()
                .timer(Duration::from_millis(10))
                .await;
        }

        // Explicitly SaveAs the recovered Shift_JIS CRLF document and verify exact Shift_JIS CRLF bytes!
        let _ = weak.update_in(cx, |s, window, cx| {
            if let Some(rv) = sjis_view_for_save {
                s.begin_save(rv, Some(saved_sjis_out.clone()), window, cx);
            } else {
                fail_mask |= 1 << 8;
            }
        });
        for _ in 0..200 {
            if saved_sjis_out.exists() {
                break;
            }
            cx.background_executor()
                .timer(Duration::from_millis(10))
                .await;
        }
        if let Ok(saved_raw) = std::fs::read(&saved_sjis_out) {
            let expected_saved = momiji_storage::encode(
                "第一世代SJIS_第二世代最新_原本SJIS行1\r\n原本SJIS行2\r\n",
                Encoding::ShiftJis,
                false,
                None,
            )
            .unwrap_or_default();
            if saved_raw != expected_saved {
                fail_mask |= 1 << 9;
            }
        } else {
            fail_mask |= 1 << 10;
        }
        // Verify original diff_sjis.txt on disk is 100% untouched!
        if let Ok(orig_raw) = std::fs::read(&diff_sjis_path) {
            let expected_orig = momiji_storage::encode(
                "原本SJIS行1\r\n原本SJIS行2\r\n",
                Encoding::ShiftJis,
                false,
                None,
            )
            .unwrap_or_default();
            if orig_raw != expected_orig {
                fail_mask |= 1 << 11;
            }
        } else {
            fail_mask |= 1 << 12;
        }

        // Final resource cleanup check (0 outstanding loads, 0 reserved bytes).
        let _ = weak.update_in(cx, |s, window, cx| {
            while let Some(pos) = s.tabs.iter().position(|t| t.diff_tab.is_some()) {
                s.remove_tab(pos, window, cx);
            }
            if s.diff_loader.outstanding_count() != 0 || s.diff_loader.load_budget_usage().0 != 0 {
                fail_mask |= 1 << 13;
            }
        });

        let report = format!(
            "A4_R2_REAL_SHELL_CRASH_RECOVERY_STATUS={}\n",
            if fail_mask == 0 {
                "PASS".to_string()
            } else {
                format!("FAIL({fail_mask:#x})")
            }
        );
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&state_path)
        {
            let _ = f.write_all(report.as_bytes());
        }
        let _ = cx.update(|_, cx| cx.quit());
    })
    .detach();
}

/// Real-Shell 3-Process Re-Crash Recovery Process 2 (N-A4-R2-01):
/// Starts after Process 1's SIGKILL, verifies NO premature auto-apply before approval,
/// approves recovery via REAL `restore_recovery_candidate()`, adds NEW edits to the recovered
/// shared Document & Shift_JIS comparison-only Document, verifies original persistent `doc_id`
/// continuity, runs REAL `trigger_private_autosave()` + `persist_phase7_session(false, ...)`,
/// and waits WITHOUT saving for a SECOND `SIGKILL`.
pub(super) fn run_a4_r3_recrash_mid(
    state_path: PathBuf,
    _shell: &mut Shell,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    cx.spawn_in(window, async move |weak, cx| {
        let mut mid_ok = true;
        let mut p1_doc_ids: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();

        let _ = weak.update_in(cx, |s, window, cx| {
            if !s.phase7.lock_acquired || s.phase7.pending_recovery.len() < 4 {
                mid_ok = false;
            }
            for c in &s.phase7.pending_recovery {
                if let Some(m) = &c.meta {
                    p1_doc_ids.insert(m.doc_id.clone());
                }
            }
            let _ = s.restore_phase7_session_on_startup(window, cx);
            // Must NOT auto-apply/consume recovery before explicit user approval!
            if s.phase7.pending_recovery.is_empty()
                || s.phase7.pending_recovery_diff_tabs.is_empty()
            {
                mid_ok = false;
            }
            let mut guard = 0usize;
            while !s.phase7.pending_recovery.is_empty() && guard < 16 {
                s.restore_recovery_candidate(0, window, cx);
                guard += 1;
            }
        });

        for _ in 0..300 {
            let mut done = false;
            let _ = weak.update_in(cx, |s, window, cx| {
                let _ = s.poll_all_diff_tabs(window, cx);
                done = !s.diff_loader.is_busy()
                    && s.pending_diff_pairs.is_empty()
                    && s.phase7.pending_recovery_diff_tabs.is_empty();
            });
            if done {
                break;
            }
            cx.background_executor()
                .timer(Duration::from_millis(10))
                .await;
        }

        // Apply Process 2 additional edits to BOTH the shared Document and the Shift_JIS diff-only Document,
        // verify their persistent `doc_id`s match Process 1's original `doc_id`s, and run REAL re-autosave!
        let _ = weak.update_in(cx, |s, window, cx| {
            let mut shared_view = None;
            let mut sjis_view = None;
            {
                let app = &s.editor.read(cx).app;
                for dt in s.diff_tabs.values() {
                    if let (Some(lv), Some(rv)) = (
                        dt.side_view(DiffPaneSide::Left),
                        dt.side_view(DiffPaneSide::Right),
                    ) {
                        let l_txt = app
                            .snapshot(lv)
                            .ok()
                            .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())
                            .unwrap_or_default();
                        let r_txt = app
                            .snapshot(rv)
                            .ok()
                            .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())
                            .unwrap_or_default();
                        if l_txt.contains("SHARED_DIRTY_") && r_txt.contains("第二世代最新_")
                        {
                            shared_view = Some(lv);
                            sjis_view = Some(rv);
                        }
                    }
                }
            }
            if let (Some(sv), Some(jv)) = (shared_view, sjis_view) {
                // Verify persistent doc_id continuity from Process 1!
                let s_doc = s
                    .editor
                    .read(cx)
                    .app
                    .view_state(sv)
                    .ok()
                    .map(|st| st.document);
                let j_doc = s
                    .editor
                    .read(cx)
                    .app
                    .view_state(jv)
                    .ok()
                    .map(|st| st.document);
                let s_pid = s_doc.and_then(|d| s.phase7.doc_ids.get(&d).cloned());
                let j_pid = j_doc.and_then(|d| s.phase7.doc_ids.get(&d).cloned());
                if !s_pid.as_ref().is_some_and(|id| p1_doc_ids.contains(id))
                    || !j_pid.as_ref().is_some_and(|id| p1_doc_ids.contains(id))
                {
                    mid_ok = false;
                }
                s.editor.update(cx, |ed, _| {
                    let _ = ed.app.dispatch(
                        sv,
                        CommandId::ReplaceSelection,
                        CommandArgs::Text("P2共有追記_".into()),
                    );
                    let _ = ed.app.dispatch(
                        jv,
                        CommandId::ReplaceSelection,
                        CommandArgs::Text("P2追加入力_".into()),
                    );
                });
            } else {
                mid_ok = false;
            }
            s.trigger_private_autosave(window, cx);
        });

        for _ in 0..200 {
            let busy = weak
                .read_with(cx, |s, _| {
                    s.phase7
                        .autosave_in_flight
                        .load(std::sync::atomic::Ordering::Acquire)
                })
                .unwrap_or(false);
            if !busy {
                break;
            }
            cx.background_executor()
                .timer(Duration::from_millis(10))
                .await;
        }

        let _ = weak.update_in(cx, |s, window, cx| {
            s.persist_phase7_session(false, window, cx);
        });

        let ready_line = if mid_ok {
            "A4_R3_RECRASH_MID_READY=1\n"
        } else {
            "A4_R3_RECRASH_MID_READY=FAIL\n"
        };
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&state_path)
        {
            let _ = f.write_all(ready_line.as_bytes());
        }
        // Wait WITHOUT normal save / SaveAs until terminated by SECOND SIGKILL.
        loop {
            cx.background_executor()
                .timer(Duration::from_millis(50))
                .await;
        }
    })
    .detach();
}

/// Real-Shell 3-Process Re-Crash Recovery Process 3 (N-A4-R2-01):
/// Starts after Process 2's SECOND SIGKILL, approves recovery via REAL `restore_recovery_candidate()`,
/// verifies Process 2's additional edits survived (NO rollback to older generation), shared DocumentId
/// and independent ViewId across normal & comparison tabs, Shift_JIS CRLF and UTF-8 BOM mixed-EOL,
/// N-A1-04 independent recovery, untouched originals, exact explicit SaveAs bytes, and 0 residual
/// workers / requests / reservations.
pub(super) fn run_a4_r3_recrash_final_verify(
    state_path: PathBuf,
    _shell: &mut Shell,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    cx.spawn_in(window, async move |weak, cx| {
        let work_dir = std::env::var_os("MOMIJI_A4_R2_WORKDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| state_path.parent().unwrap().to_path_buf());
        let diff_sjis_path = work_dir.join("diff_sjis.txt");
        let will_delete_path = work_dir.join("will_be_deleted.txt");
        let saved_p3_sjis_out = work_dir.join("p3_recovered_sjis_saved.txt");

        let mut fail_mask: u32 = 0;

        let _ = weak.update_in(cx, |s, window, cx| {
            if !s.phase7.lock_acquired {
                fail_mask |= 1 << 0;
            }
            // Verify Process 2 incremented autosave generation >= 3 for Shift_JIS doc!
            let max_sjis_gen = s
                .phase7
                .pending_recovery
                .iter()
                .filter_map(|c| c.meta.as_ref())
                .filter(|m| m.encoding == Encoding::ShiftJis)
                .map(|m| m.generation)
                .max()
                .unwrap_or(0);
            if max_sjis_gen < 3 {
                fail_mask |= 1 << 1;
            }
            let _ = s.restore_phase7_session_on_startup(window, cx);
            if s.phase7.pending_recovery.is_empty() {
                fail_mask |= 1 << 2;
            }
            let mut guard = 0usize;
            while !s.phase7.pending_recovery.is_empty() && guard < 16 {
                s.restore_recovery_candidate(0, window, cx);
                guard += 1;
            }
        });

        for _ in 0..300 {
            let mut done = false;
            let _ = weak.update_in(cx, |s, window, cx| {
                let _ = s.poll_all_diff_tabs(window, cx);
                done = !s.diff_loader.is_busy()
                    && s.pending_diff_pairs.is_empty()
                    && s.phase7.pending_recovery_diff_tabs.is_empty();
            });
            if done {
                break;
            }
            cx.background_executor()
                .timer(Duration::from_millis(10))
                .await;
        }

        let mut sjis_view_for_save: Option<crate::ViewId> = None;
        let _ = weak.update_in(cx, |s, _window, cx| {
            let app = &s.editor.read(cx).app;
            let mut found_shared_p2 = false;
            let mut found_sjis_p2 = false;
            let mut found_bom_mixed = false;
            let mut found_orphan_indep = false;

            let normal_shared = s.tabs.iter().find_map(|t| {
                if t.diff_tab.is_some() {
                    return None;
                }
                let txt = app
                    .snapshot(t.view)
                    .ok()
                    .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())?;
                if txt.contains("P2共有追記_") && txt.contains("SHARED_DIRTY_") {
                    Some((t.view, app.view_state(t.view).ok()?.document))
                } else {
                    None
                }
            });

            for dt in s.diff_tabs.values() {
                if let (Some(lv), Some(rv)) = (
                    dt.side_view(DiffPaneSide::Left),
                    dt.side_view(DiffPaneSide::Right),
                ) {
                    let l_doc = app.view_state(lv).ok().map(|st| st.document);
                    let r_txt = app
                        .snapshot(rv)
                        .ok()
                        .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())
                        .unwrap_or_default();
                    let r_enc = app.file_info(rv).ok().map(|fi| fi.encoding);
                    if let Some((nv, ndoc)) = normal_shared
                        && l_doc == Some(ndoc)
                        && lv != nv
                        && dt.swapped
                        && dt.active_pane == DiffPaneSide::Right
                        && !dt.scroll.sync_scroll
                        && dt.session.options().ignore_case
                    {
                        found_shared_p2 = true;
                    }
                    if r_txt.contains("P2追加入力_")
                        && r_txt.contains("第二世代最新_")
                        && r_txt.contains("第一世代SJIS_")
                        && r_enc == Some(Encoding::ShiftJis)
                    {
                        found_sjis_p2 = true;
                        sjis_view_for_save = Some(rv);
                    }
                }
            }

            for t in &s.tabs {
                if t.diff_tab.is_some() {
                    continue;
                }
                let txt = app
                    .snapshot(t.view)
                    .ok()
                    .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())
                    .unwrap_or_default();
                let enc = app.file_info(t.view).ok().map(|fi| fi.encoding);
                if txt == "無題BOM混在1\r\n無題BOM混在2\n無題BOM混在3\r"
                    && enc == Some(Encoding::Utf8Bom)
                {
                    found_bom_mixed = true;
                }
                if txt.contains("ORPHAN_INDEP_") {
                    found_orphan_indep = true;
                }
            }

            if !found_shared_p2 {
                fail_mask |= 1 << 3;
            }
            if !found_sjis_p2 {
                fail_mask |= 1 << 4;
            }
            if !found_bom_mixed {
                fail_mask |= 1 << 5;
            }
            if !found_orphan_indep {
                fail_mask |= 1 << 6;
            }
            if will_delete_path.exists() {
                fail_mask |= 1 << 7;
            }
        });

        let _ = weak.update_in(cx, |s, window, cx| {
            if let Some(rv) = sjis_view_for_save {
                s.begin_save(rv, Some(saved_p3_sjis_out.clone()), window, cx);
            } else {
                fail_mask |= 1 << 8;
            }
        });
        for _ in 0..200 {
            if saved_p3_sjis_out.exists() {
                break;
            }
            cx.background_executor()
                .timer(Duration::from_millis(10))
                .await;
        }
        if let Ok(saved_raw) = std::fs::read(&saved_p3_sjis_out) {
            let expected = momiji_storage::encode(
                "P2追加入力_第一世代SJIS_第二世代最新_原本SJIS行1\r\n原本SJIS行2\r\n",
                Encoding::ShiftJis,
                false,
                None,
            )
            .unwrap_or_default();
            if saved_raw != expected {
                fail_mask |= 1 << 9;
            }
        } else {
            fail_mask |= 1 << 10;
        }
        if let Ok(orig_raw) = std::fs::read(&diff_sjis_path) {
            let expected_orig = momiji_storage::encode(
                "原本SJIS行1\r\n原本SJIS行2\r\n",
                Encoding::ShiftJis,
                false,
                None,
            )
            .unwrap_or_default();
            if orig_raw != expected_orig {
                fail_mask |= 1 << 11;
            }
        } else {
            fail_mask |= 1 << 12;
        }

        let _ = weak.update_in(cx, |s, window, cx| {
            while let Some(pos) = s.tabs.iter().position(|t| t.diff_tab.is_some()) {
                s.remove_tab(pos, window, cx);
            }
            if s.diff_loader.outstanding_count() != 0 || s.diff_loader.load_budget_usage().0 != 0 {
                fail_mask |= 1 << 13;
            }
        });

        let report = format!(
            "A4_R3_3PROC_RECRASH_RECOVERY_STATUS={}\n",
            if fail_mask == 0 {
                "PASS".to_string()
            } else {
                format!("FAIL({fail_mask:#x})")
            }
        );
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&state_path)
        {
            let _ = f.write_all(report.as_bytes());
        }
        let _ = cx.update(|_, cx| cx.quit());
    })
    .detach();
}

/// Additional Phase A-5 real GPUI Shell integration harness (`--a5-verify`, `gui-test` only).
/// Verifies all §11 requirements end-to-end through the real `Shell`, `App`, `Document`,
/// `FolderCompareSession`, `RecoveryStore`, and `SessionStore` in an isolated workspace.
pub(super) fn run_a5_folder_scenario(
    state_path: PathBuf,
    _shell: &mut Shell,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    cx.spawn_in(window, async move |weak, cx| {
        use std::sync::Arc;
        use momiji_storage::folder_compare::{
            CopyDirection, FolderCompareConfig, FolderCompareMethod, FolderEntryStatus,
        };

        let mut fail_mask: u32 = 0;
        let base = std::env::var_os("MOMIJI_EXTERNAL_TMP")
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .unwrap_or_else(std::env::temp_dir);
        let work_dir = base.join(format!("momiji-a5-gpui-{}", std::process::id()));
        let left_dir = work_dir.join("left");
        let right_dir = work_dir.join("right");
        let _ = std::fs::remove_dir_all(&work_dir);
        let _ = std::fs::create_dir_all(left_dir.join("sub"));
        let _ = std::fs::create_dir_all(right_dir.join("sub"));

        let _ = std::fs::write(left_dir.join("diff.txt"), b"LEFT_V1\n");
        let _ = std::fs::write(right_dir.join("diff.txt"), b"RIGHT_V1\n");
        let _ = std::fs::write(left_dir.join("sub/only_left.txt"), b"ONLY_LEFT_BODY\n");
        let _ = std::fs::write(right_dir.join("only_right.txt"), b"ONLY_RIGHT_BODY\n");
        let _ = std::fs::write(left_dir.join("overwrite_me.txt"), b"NEW_COPY_BYTES\n");
        let _ = std::fs::write(right_dir.join("overwrite_me.txt"), b"OLD_BACKUP_BYTES\n");
        let _ = std::fs::write(left_dir.join("dirty_target.txt"), b"NEW_OVER_DIRTY\n");
        let _ = std::fs::write(right_dir.join("dirty_target.txt"), b"ORIG_DIRTY_CONTENT\n");
        let _ = std::fs::write(left_dir.join("ext_change.txt"), b"BEFORE_EXT_CHANGE\n");
        let _ = std::fs::write(right_dir.join("ext_change.txt"), b"ORIG_EXT_TARGET\n");
        let _ = std::fs::write(left_dir.join("bin.dat"), b"\x00\x01\x02BIN_L");
        let _ = std::fs::write(right_dir.join("bin.dat"), b"\x00\x01\x02BIN_R");

        // 1-3. Open folder compare tab via real Shell & measure start-compare GUI accept latency
        let mut folder_id = 0u64;
        let mut start_accept_ms = 0.0f64;
        let _ = weak.update_in(cx, |s, w, cx| {
            let t0 = Instant::now();
            let cfg = FolderCompareConfig {
                method: FolderCompareMethod::ExactBytes,
                recursive: true,
                ..Default::default()
            };
            folder_id = s.open_folder_compare_tab(
                left_dir.clone(),
                right_dir.clone(),
                cfg,
                true,
                w,
                cx,
            );
            start_accept_ms = t0.elapsed().as_secs_f64() * 1000.0;
        });

        let wait_idle = async |weak: &gpui::WeakEntity<Shell>, cx: &mut gpui::AsyncWindowContext| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                let running = weak
                    .update_in(cx, |s, w, cx| {
                        let _ = s.poll_all_folder_compare_tabs(w, cx);
                        s.folder_compare_tabs
                            .get(&folder_id)
                            .is_some_and(|ft| ft.session.is_running())
                    })
                    .unwrap_or(false);
                if !running {
                    break;
                }
                cx.background_executor().timer(Duration::from_millis(10)).await;
            }
        };

        wait_idle(&weak, cx).await;

        // Verify entries & states
        let mut diff_entry_idx = None;
        let _ = weak.update_in(cx, |s, _, _| {
            if let Some(ft) = s.folder_compare_tabs.get(&folder_id)
                && let Some(entries) = ft.session.entries()
            {
                diff_entry_idx = entries
                    .iter()
                    .position(|e| e.relative_path == "diff.txt" && e.status == FolderEntryStatus::Different);
                let has_left_only = entries.iter().any(|e| {
                    e.relative_path == "sub/only_left.txt" && e.status == FolderEntryStatus::LeftOnly
                });
                let has_right_only = entries.iter().any(|e| {
                    e.relative_path == "only_right.txt" && e.status == FolderEntryStatus::RightOnly
                });
                let has_bin = entries
                    .iter()
                    .any(|e| e.relative_path == "bin.dat" && e.is_binary);
                if diff_entry_idx.is_none() || !has_left_only || !has_right_only || !has_bin {
                    fail_mask |= 1 << 0;
                }
            } else {
                fail_mask |= 1 << 0;
            }
        });

        // 4-5. Open `diff.txt` in existing A-3/A-4 file diff tab from folder compare tab
        if let Some(idx) = diff_entry_idx {
            let _ = weak.update_in(cx, |s, w, cx| {
                s.open_folder_entry_in_file_diff(folder_id, idx, w, cx);
            });
            cx.background_executor().timer(Duration::from_millis(250)).await;
            let _ = weak.update_in(cx, |s, _, _| {
                if s.diff_tabs.is_empty() {
                    fail_mask |= 1 << 1;
                }
            });
        } else {
            fail_mask |= 1 << 1;
        }

        // 6-8. Prepare L->R copy plan for `sub/only_left.txt` (CreateNew) and `overwrite_me.txt` (Overwrite)
        let _ = weak.update_in(cx, |s, w, cx| {
            if let Some(ft) = s.folder_compare_tabs.get_mut(&folder_id) {
                ft.session.clear_selection();
                ft.session.select_single(0, "sub/only_left.txt".to_owned());
                ft.session.toggle_select(1, "overwrite_me.txt".to_owned());
            }
            s.request_folder_copy_plan(folder_id, CopyDirection::LeftToRight, w, cx);
        });
        wait_idle(&weak, cx).await;

        // 8a. Without overwrite approval, execution MUST fail closed & keep original bytes
        let _ = weak.update_in(cx, |s, w, cx| {
            let plan_ready = s
                .folder_compare_tabs
                .get(&folder_id)
                .and_then(|ft| ft.session.pending_copy_plan())
                .is_some();
            if !plan_ready {
                fail_mask |= 1 << 2;
            }
            s.execute_folder_copy_plan(folder_id, w, cx);
        });
        wait_idle(&weak, cx).await;
        if std::fs::read(right_dir.join("overwrite_me.txt")).ok().as_deref()
            != Some(&b"OLD_BACKUP_BYTES\n"[..])
        {
            fail_mask |= 1 << 3;
        }

        // 9-11. Re-prepare plan, explicitly approve overwrite, execute, verify bytes & backup!
        let _ = weak.update_in(cx, |s, w, cx| {
            if let Some(ft) = s.folder_compare_tabs.get_mut(&folder_id) {
                ft.session.set_overwrite_approved(true);
            }
            s.execute_folder_copy_plan(folder_id, w, cx);
        });
        wait_idle(&weak, cx).await;
        // Wait for automatic post-copy recompare to finish
        wait_idle(&weak, cx).await;

        if std::fs::read(right_dir.join("sub/only_left.txt")).ok().as_deref()
            != Some(&b"ONLY_LEFT_BODY\n"[..])
            || std::fs::read(right_dir.join("overwrite_me.txt")).ok().as_deref()
                != Some(&b"NEW_COPY_BYTES\n"[..])
        {
            fail_mask |= 1 << 4;
        }
        // Verify backup content matches OLD_BACKUP_BYTES
        let _ = weak.update_in(cx, |s, _, _| {
            let bak_ok = s
                .folder_compare_tabs
                .get(&folder_id)
                .and_then(|ft| ft.session.last_copy_report())
                .and_then(|rep| {
                    rep.items
                        .iter()
                        .find(|i| i.relative_path == "overwrite_me.txt")
                })
                .is_some_and(|item| {
                    matches!(
                        &item.outcome,
                        momiji_storage::folder_compare::CopyItemOutcome::Succeeded {
                            backup_path: Some(p),
                            ..
                        } if std::fs::read(p).ok().as_deref() == Some(&b"OLD_BACKUP_BYTES\n"[..])
                    )
                });
            if !bak_ok {
                fail_mask |= 1 << 5;
            }
        });

        // 12-13. Open `right/dirty_target.txt` in editor & make it DIRTY; also mutate `ext_change.txt`
        // externally AFTER plan creation -> both MUST be rejected while destination remains untouched!
        let dirty_path = right_dir.join("dirty_target.txt");
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(dirty_path.clone(), None, None, w, cx);
        });
        cx.background_executor().timer(Duration::from_millis(200)).await;
        let _ = weak.update_in(cx, |s, _, cx| {
            let v = s.tabs[s.active].view;
            s.editor.update(cx, |ed, _| {
                let _ = ed.app.dispatch(
                    v,
                    CommandId::ReplaceSelection,
                    CommandArgs::Text("UNSAVED_EDIT_".into()),
                );
            });
            if let Some(ft) = s.folder_compare_tabs.get_mut(&folder_id) {
                ft.session.clear_selection();
                ft.session.select_single(0, "dirty_target.txt".to_owned());
                ft.session.toggle_select(1, "ext_change.txt".to_owned());
            }
        });
        let _ = weak.update_in(cx, |s, w, cx| {
            s.request_folder_copy_plan(folder_id, CopyDirection::LeftToRight, w, cx);
        });
        wait_idle(&weak, cx).await;

        // Mutate `ext_change.txt` on disk AFTER plan creation!
        let _ = std::fs::write(right_dir.join("ext_change.txt"), b"EXTERNAL_MUTATION\n");

        let _ = weak.update_in(cx, |s, w, cx| {
            if let Some(ft) = s.folder_compare_tabs.get_mut(&folder_id) {
                ft.session.set_overwrite_approved(true);
            }
            s.execute_folder_copy_plan(folder_id, w, cx);
        });
        wait_idle(&weak, cx).await;

        if std::fs::read(&dirty_path).ok().as_deref() != Some(&b"ORIG_DIRTY_CONTENT\n"[..])
            || std::fs::read(right_dir.join("ext_change.txt")).ok().as_deref()
                != Some(&b"EXTERNAL_MUTATION\n"[..])
        {
            fail_mask |= 1 << 6;
        }

        // B-A5-01: REAL Shell + PRODUCTION LiveDocumentGuard deterministic mid-copy dirty test!
        // Open `mid_dirty.txt` CLEAN in a normal tab, approve overwrite, pause copy worker right
        // before pre-commit recheck, edit `mid_dirty.txt` on the GUI thread to make it DIRTY
        // mid-copy, then resume -> production LiveDocumentGuard MUST reject pre-commit while
        // preserving disk bytes, Document content, and Undo history! Also verify unrelated
        // document edits continue unblocked and N-A5-01 relative-path search filters in-memory.
        let mid_dirty_left = left_dir.join("mid_dirty.txt");
        let mid_dirty_right = right_dir.join("mid_dirty.txt");
        let _ = std::fs::write(&mid_dirty_left, b"NEW_MID_DIRTY_BYTES\n");
        let _ = std::fs::write(&mid_dirty_right, b"CLEAN_BEFORE_COPY\n");

        // Re-compare so `mid_dirty.txt` is in entries
        let _ = weak.update_in(cx, |s, w, cx| {
            if let Some(ft) = s.folder_compare_tabs.get_mut(&folder_id) {
                let _ = ft.session.start_compare();
            }
            s.ensure_folder_poll_running(w, cx);
        });
        wait_idle(&weak, cx).await;

        // N-A5-01: Verify in-memory relative-path search narrows visible_entry_indices WITHOUT rescan
        let _ = weak.update_in(cx, |s, _, cx| {
            if let Some(ft) = s.folder_compare_tabs.get_mut(&folder_id) {
                let gen_before = ft.session.compare_generation();
                let inp = ft.search_input.clone();
                inp.update(cx, |ti, cx| ti.set_text("mid_dirty", cx));
                ft.session.set_search_query("mid_dirty".to_owned());
                let vis = ft.session.visible_entry_indices();
                let entries = ft.session.entries().unwrap_or(&[]);
                let matched_only_mid = vis.len() == 1
                    && entries.get(vis[0]).is_some_and(|e| e.relative_path == "mid_dirty.txt");
                if !matched_only_mid || ft.session.compare_generation() != gen_before {
                    fail_mask |= 1 << 9;
                }
                // Context menu state toggle check
                ft.context_menu = Some((vis[0], "mid_dirty.txt".to_owned()));
                if ft.context_menu.is_none() {
                    fail_mask |= 1 << 9;
                }
                ft.context_menu = None;
                ft.session.set_search_query(String::new());
                inp.update(cx, |ti, cx| ti.set_text("", cx));
            }
        });

        // Open `mid_dirty_right` CLEAN in real Shell tab
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_path_in_new_tab(mid_dirty_right.clone(), None, None, w, cx);
        });
        cx.background_executor().timer(Duration::from_millis(200)).await;

        let mut mid_dirty_view = None;
        let _ = weak.update_in(cx, |s, w, cx| {
            mid_dirty_view = Some(s.tabs[s.active].view);
            if let Some(ft) = s.folder_compare_tabs.get_mut(&folder_id) {
                ft.session.clear_selection();
                ft.session.select_single(0, "mid_dirty.txt".to_owned());
            }
            s.request_folder_copy_plan(folder_id, CopyDirection::LeftToRight, w, cx);
        });
        wait_idle(&weak, cx).await;

        struct MidCopySyncFault {
            entered: Arc<std::sync::atomic::AtomicBool>,
            proceed: Arc<std::sync::atomic::AtomicBool>,
        }
        impl momiji_storage::folder_compare::CopyFaultInjector for MidCopySyncFault {
            fn before_precommit_dest_recheck(&self, rel_path: &str) {
                if rel_path == "mid_dirty.txt" {
                    self.entered.store(true, std::sync::atomic::Ordering::Release);
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !self.proceed.load(std::sync::atomic::Ordering::Acquire)
                        && Instant::now() < deadline
                    {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
            }
        }

        let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let proceed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sync_fault = Arc::new(MidCopySyncFault {
            entered: Arc::clone(&entered),
            proceed: Arc::clone(&proceed),
        });

        let _ = weak.update_in(cx, |s, w, cx| {
            if let Some(ft) = s.folder_compare_tabs.get_mut(&folder_id) {
                ft.session.set_overwrite_approved(true);
            }
            s.execute_folder_copy_plan_with_faults(folder_id, sync_fault, w, cx);
        });

        // Wait until copy worker hits `before_precommit_dest_recheck`
        let wait_enter = Instant::now() + Duration::from_secs(5);
        while !entered.load(std::sync::atomic::Ordering::Acquire) && Instant::now() < wait_enter {
            cx.background_executor().timer(Duration::from_millis(5)).await;
        }
        if !entered.load(std::sync::atomic::Ordering::Acquire) {
            fail_mask |= 1 << 10;
        }

        // Now make `mid_dirty_right` DIRTY on the real Shell GUI thread mid-copy!
        let _ = weak.update_in(cx, |s, _, cx| {
            if let Some(v) = mid_dirty_view {
                s.editor.update(cx, |ed, _| {
                    let _ = ed.app.dispatch(
                        v,
                        CommandId::ReplaceSelection,
                        CommandArgs::Text("MID_COPY_USER_EDIT_".into()),
                    );
                });
                s.sync_live_document_registry(cx);
            }
            // Verify unrelated document is NOT reserved and remains freely editable
            if s.is_path_reserved_by_folder_copy(&left_dir.join("diff.txt")) {
                fail_mask |= 1 << 10;
            }
        });
        proceed.store(true, std::sync::atomic::Ordering::Release);
        wait_idle(&weak, cx).await;

        // Verify production LiveDocumentGuard rejected the mid-copy overwrite & disk is untouched!
        let _ = weak.update_in(cx, |s, _, cx| {
            let rejected = s
                .folder_compare_tabs
                .get(&folder_id)
                .and_then(|ft| ft.session.last_copy_report())
                .and_then(|rep| rep.items.iter().find(|i| i.relative_path == "mid_dirty.txt"))
                .is_some_and(|item| {
                    matches!(
                        item.outcome,
                        momiji_storage::folder_compare::CopyItemOutcome::FailedPreCommit(
                            momiji_storage::folder_compare::CopyFailureReason::OpenDocumentConflict(_)
                        )
                    )
                });
            let disk_intact = std::fs::read(&mid_dirty_right).ok().as_deref()
                == Some(&b"CLEAN_BEFORE_COPY\n"[..]);
            let doc_intact = mid_dirty_view.is_some_and(|v| {
                s.editor
                    .read(cx)
                    .app
                    .view_state(v)
                    .ok()
                    .is_some_and(|st| st.dirty && st.undo_depth >= 1)
            });
            let res_zero = s.live_doc_registry.active_reservation_count() == 0;
            if !rejected || !disk_intact || !doc_intact || !res_zero {
                fail_mask |= 1 << 11;
            }
        });

        // 15c. A-5-R2 (B-A5-R1-01): Deterministic post-reservation arbitration on real Shell!
        // Undo `mid_dirty_view` back to clean, re-plan copy, pause worker AFTER acquiring commit
        // reservation (during final SHA-256 verification), and verify that real Shell edits,
        // IME composition, Save, and Save As to the reserved file are atomically rejected with
        // `AppError::CopyCommitInProgress`, while unrelated documents remain freely editable.
        let _ = weak.update_in(cx, |s, w, cx| {
            if let Some(v) = mid_dirty_view {
                s.editor.update(cx, |ed, _| {
                    let _ = ed.app.dispatch(v, CommandId::Undo, CommandArgs::None);
                });
                s.sync_live_document_registry(cx);
            }
            if let Some(ft) = s.folder_compare_tabs.get_mut(&folder_id) {
                ft.session.clear_selection();
                ft.session.select_single(0, "mid_dirty.txt".to_owned());
            }
            s.request_folder_copy_plan(folder_id, CopyDirection::LeftToRight, w, cx);
        });
        wait_idle(&weak, cx).await;

        struct PostReservationSyncFault {
            entered: Arc<std::sync::atomic::AtomicBool>,
            proceed: Arc<std::sync::atomic::AtomicBool>,
        }
        impl momiji_storage::folder_compare::CopyFaultInjector for PostReservationSyncFault {
            fn after_commit_reservation_before_sha256(&self, rel_path: &str) {
                if rel_path == "mid_dirty.txt" {
                    self.entered.store(true, std::sync::atomic::Ordering::Release);
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !self.proceed.load(std::sync::atomic::Ordering::Acquire)
                        && Instant::now() < deadline
                    {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
            }
        }

        let entered2 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let proceed2 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let post_res_fault = Arc::new(PostReservationSyncFault {
            entered: Arc::clone(&entered2),
            proceed: Arc::clone(&proceed2),
        });

        let _ = weak.update_in(cx, |s, w, cx| {
            if let Some(ft) = s.folder_compare_tabs.get_mut(&folder_id) {
                ft.session.set_overwrite_approved(true);
            }
            s.execute_folder_copy_plan_with_faults(folder_id, post_res_fault, w, cx);
        });

        let wait_enter2 = Instant::now() + Duration::from_secs(5);
        while !entered2.load(std::sync::atomic::Ordering::Acquire) && Instant::now() < wait_enter2 {
            cx.background_executor().timer(Duration::from_millis(5)).await;
        }
        if !entered2.load(std::sync::atomic::Ordering::Acquire) {
            fail_mask |= 1 << 12;
        }

        let _ = weak.update_in(cx, |s, _, cx| {
            let res_active = s.live_doc_registry.active_reservation_count() == 1;
            let Some(v_target) = mid_dirty_view else {
                fail_mask |= 1 << 12;
                return;
            };
            let unrelated_view = s.tabs[0].view;
            let mut arb_ok = res_active;
            s.editor.update(cx, |ed, cx| {
                // Direct edit rejected atomically via production App::apply_document
                let edit_err = ed.app.dispatch(
                    v_target,
                    CommandId::ReplaceSelection,
                    CommandArgs::Text("SHOULD_FAIL".into()),
                );
                arb_ok &= matches!(edit_err, Err(crate::AppError::CopyCommitInProgress));
                // IME composition rejected atomically
                let ime_err = ed.app.ime_set_marked(v_target, None, "へんかん", None);
                arb_ok &= matches!(ime_err, Err(crate::AppError::CopyCommitInProgress));
                // Normal Save rejected atomically
                let save_err = ed.app.dispatch(v_target, CommandId::Save, CommandArgs::None);
                arb_ok &= matches!(save_err, Err(crate::AppError::CopyCommitInProgress));
                // Save As targeting the reserved file from unrelated tab rejected atomically
                let save_as_err = ed.app.dispatch(
                    unrelated_view,
                    CommandId::SaveAs,
                    CommandArgs::SaveAs(mid_dirty_right.clone()),
                );
                arb_ok &= matches!(save_as_err, Err(crate::AppError::CopyCommitInProgress));
                // Unrelated document edit succeeds without blocking
                let un_ok = ed.app.dispatch(
                    unrelated_view,
                    CommandId::ReplaceSelection,
                    CommandArgs::Text("U".into()),
                );
                arb_ok &= un_ok.is_ok();
                let _ = ed.app.dispatch(unrelated_view, CommandId::Undo, CommandArgs::None);
                // Switch active editor view to target and dispatch_command to verify Shell notice
                let prev = ed.view;
                ed.view = v_target;
                let cmd_err = ed.dispatch_command(
                    CommandId::ReplaceSelection,
                    CommandArgs::Text("X".into()),
                    cx,
                );
                arb_ok &= matches!(cmd_err, Err(crate::AppError::CopyCommitInProgress));
                ed.view = prev;
            });
            if !arb_ok {
                fail_mask |= 1 << 12;
            }
        });
        proceed2.store(true, std::sync::atomic::Ordering::Release);
        wait_idle(&weak, cx).await;

        // 15d. A-5-R2 (B-A5-R1-02): Verify post-copy resume + Arc<CopyExecutionReport> lifetime!
        let mut held_report_arc: Option<
            Arc<momiji_storage::folder_compare::CopyExecutionReport>,
        > = None;
        let _ = weak.update_in(cx, |s, _, cx| {
            let res_zero = s.live_doc_registry.active_reservation_count() == 0
                && s.live_doc_registry.active_save_count() == 0;
            let report_arc = s
                .folder_compare_tabs
                .get(&folder_id)
                .and_then(|ft| ft.session.last_copy_report_arc());
            let copy_ok = report_arc
                .as_ref()
                .is_some_and(|r| r.succeeded_count >= 1 && r.reserved_bytes() > 0);
            let disk_updated = std::fs::read(&mid_dirty_right).ok().as_deref()
                == Some(&b"NEW_MID_DIRTY_BYTES\n"[..]);
            // After copy completes, editing `mid_dirty_view` succeeds again!
            let resume_ok = mid_dirty_view.is_some_and(|v| {
                s.editor.update(cx, |ed, _| {
                    let ok = ed
                        .app
                        .dispatch(
                            v,
                            CommandId::ReplaceSelection,
                            CommandArgs::Text("AFTER_COPY_".into()),
                        )
                        .is_ok();
                    let _ = ed.app.dispatch(v, CommandId::Undo, CommandArgs::None);
                    ok
                })
            });
            if !res_zero || !copy_ok || !disk_updated || !resume_ok {
                fail_mask |= 1 << 12;
            }
            if let Some(arc) = report_arc {
                let (_, shared_now, _, _) =
                    crate::diff_session::global_shared_memory_budget_snapshot();
                if shared_now < arc.reserved_bytes() {
                    fail_mask |= 1 << 13;
                }
                held_report_arc = Some(arc);
            } else {
                fail_mask |= 1 << 13;
            }
        });

        // 16-17. Session save & restore: folder tab restored WITHOUT carrying over old copy approval
        let _ = weak.update_in(cx, |s, w, cx| {
            s.persist_phase7_session(true, w, cx);
            // Close folder tab cleanly
            if let Some(pos) = s.tabs.iter().position(|t| t.folder_compare_tab == Some(folder_id))
            {
                s.close_folder_compare_tab(pos, folder_id, w, cx);
            }
            // Restore session
            let _ = s.restore_phase7_session_on_startup(w, cx);
            let restored_ok = s.folder_compare_tabs.values().any(|ft| {
                ft.session.left_root() == left_dir.as_path()
                    && ft.session.right_root() == right_dir.as_path()
                    && ft.session.pending_copy_plan().is_none()
            });
            if !restored_ok {
                fail_mask |= 1 << 7;
            }
        });

        // Restored file comparisons materialize asynchronously. Drain their
        // loads before closing them and checking the process-wide budget.
        let restore_deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let drained = weak.update_in(cx, |s, w, cx| {
                s.poll_all_diff_tabs(w, cx);
                s.pending_diff_pairs.is_empty() && s.diff_loader.outstanding_count() == 0
            }).unwrap_or(false);
            if drained { break; }
            if Instant::now() >= restore_deadline {
                fail_mask |= 1 << 7;
                break;
            }
            cx.background_executor().timer(Duration::from_millis(20)).await;
        }

        // Diagnostic (test-only): capture the shared-budget owners BEFORE the final teardown
        // so a non-zero post-close residue can be attributed to a concrete owner.
        let pre_close_diag = weak.update_in(cx, |s, _, _| {
            let (_, reserved, _, leases) = crate::diff_session::global_shared_memory_budget_snapshot();
            let mut out = format!(
                "DIAG_PRE_CLOSE reserved={reserved} leases={leases} diff_tabs={}\n",
                s.diff_tabs.len()
            );
            for (id, dt) in &s.diff_tabs {
                let u = dt.session.memory_usage();
                out.push_str(&format!(
                    "DIAG_PRE_CLOSE_TAB={id} reserved={} leases={} displayed={}\n",
                    u.reserved_bytes, u.active_leases, u.displayed_result_bytes
                ));
            }
            out
        }).unwrap_or_default();

        // 15 & 18. Close all folder tabs; while `held_report_arc` is still alive, its lease MUST
        // remain accounted for in the shared budget; after dropping it, budget MUST return to 0!
        let _ = weak.update_in(cx, |s, w, cx| {
            // A-6 shares the process budget with file comparisons. Close the
            // file comparisons opened from the folder and restored by this fixture.
            let diff_tabs: Vec<_> = s.tabs.iter().enumerate()
                .filter_map(|(index, tab)| tab.diff_tab.map(|_| index)).collect();
            for index in diff_tabs.into_iter().rev() {
                s.close_tab(index, w, cx);
            }
            let fids: Vec<u64> = s.folder_compare_tabs.keys().copied().collect();
            for fid in fids {
                if let Some(pos) = s.tabs.iter().position(|t| t.folder_compare_tab == Some(fid)) {
                    s.close_folder_compare_tab(pos, fid, w, cx);
                }
            }
        });
        cx.background_executor().timer(Duration::from_millis(100)).await;
        if let Some(arc) = held_report_arc.take() {
            let expected_held = arc.reserved_bytes();
            let (_, while_held, _, _) =
                crate::diff_session::global_shared_memory_budget_snapshot();
            if expected_held == 0 || while_held < expected_held {
                fail_mask |= 1 << 13;
            }
            drop(arc);
        }
        // Diagnostic (test-only): identify any remaining shared-budget lease owner.
        let lease_diag = weak.update_in(cx, |s, _, _| {
            let global = crate::diff_session::global_shared_memory_budget_snapshot();
            let mut out = format!(
                "DIAG_GLOBAL_LEASES={} DIAG_GLOBAL_RESERVED={}\n",
                global.3, global.1
            );
            for (id, dt) in &s.diff_tabs {
                let u = dt.session.memory_usage();
                out.push_str(&format!(
                    "DIAG_DIFF_TAB={id} reserved={} leases={} displayed={} uncollected={} pending={} worker={}\n",
                    u.reserved_bytes, u.active_leases, u.displayed_result_bytes,
                    u.uncollected_result_bytes, u.pending_job_bytes, u.active_worker_budget_bytes
                ));
            }
            out.push_str(&format!(
                "DIAG_TAB_COUNTS diff={} folder={} large={}\n",
                s.diff_tabs.len(), s.folder_compare_tabs.len(), s.large_diff_tabs.len()
            ));
            out
        }).unwrap_or_default();
        let pool_in_use = crate::diff_session::global_worker_pool().in_use();
        let (_, shared_budget_final, _, _) =
            crate::diff_session::global_shared_memory_budget_snapshot();
        if shared_budget_final != 0 {
            fail_mask |= 1 << 13;
        }
        let leftover_temp = std::fs::read_dir(&right_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with(".momiji-copy-"))
            });
        if pool_in_use != 0 || shared_budget_final != 0 || leftover_temp {
            fail_mask |= 1 << 8;
        }

        let _ = std::fs::remove_dir_all(&work_dir);

        let report = format!(
            "A5_GPUI_FOLDER_HARNESS_STATUS={}\nA5_R1_SHELL_LIVE_GUARD_STATUS={}\nA5_R2_SHELL_COMMIT_ARBITRATION_STATUS={}\nA5_R2_RESULT_MEMORY_LIFETIME_STATUS={}\nstart_compare_accept_ms={start_accept_ms:.3}\npool_final_in_use={pool_in_use}\nshared_budget_final_bytes={shared_budget_final}\nleftover_temp={leftover_temp}\n{pre_close_diag}{lease_diag}",
            if fail_mask == 0 {
                "PASS".to_string()
            } else {
                format!("FAIL({fail_mask:#x})")
            },
            if (fail_mask & ((1 << 9) | (1 << 10) | (1 << 11))) == 0 {
                "PASS"
            } else {
                "FAIL"
            },
            if (fail_mask & (1 << 12)) == 0 {
                "PASS"
            } else {
                "FAIL"
            },
            if (fail_mask & (1 << 13)) == 0 {
                "PASS"
            } else {
                "FAIL"
            }
        );
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&state_path)
        {
            let _ = f.write_all(report.as_bytes());
        }
        let _ = cx.update(|_, cx| cx.quit());
    })
    .detach();
}
