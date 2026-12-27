// SPDX-License-Identifier: Apache-2.0
//! Compile-time isolated (`#[cfg(feature = "gui-test")]`) Phase 7 real-GPUI acceptance scenarios.
//! Never compiled into the shipping `--features native` product binary.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use gpui::{Context, Window};
use momiji_core::{BytePos, Selection};
use momiji_storage::large_file::SearchCompleteness;
use momiji_storage::{Encoding, encode};

use super::Shell;
use super::outline_panel::TabViewMode;
use crate::{CommandArgs, CommandId, Mode, OpenDocument};

fn write_state(path: &Path, body: &str) {
    let temp = path.with_extension("next");
    if let Ok(mut file) = super::test_os::new_private_file().open(&temp) {
        let _ = file
            .write_all(body.as_bytes())
            .and_then(|_| file.sync_all())
            .and_then(|_| fs::rename(&temp, path));
    }
}

pub(super) fn self_rss_mib() -> f64 {
    super::test_os::rss_kib().unwrap_or(0) as f64 / 1024.0
}

/// Computes `(median, p95, max)` using nearest-rank `sorted[ceil(0.95 * N) - 1]`.
fn stats_ms(mut v: Vec<f64>) -> (f64, f64, f64) {
    if v.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let med = v[v.len() / 2];
    let idx = ((v.len() as f64 * 0.95).ceil() as usize)
        .saturating_sub(1)
        .min(v.len() - 1);
    let max_v = *v.last().unwrap();
    (med, v[idx], max_v)
}

pub(super) fn run_phase7_scenario(
    scenario: String,
    state_path: PathBuf,
    _shell: &mut Shell,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    let workdir = std::env::var_os("MOMIJI_P7_WORKDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| state_path.parent().unwrap().to_path_buf());

    cx.spawn_in(window, async move |weak, cx| {
        for _ in 0..100 {
            cx.background_executor()
                .timer(Duration::from_millis(50))
                .await;
            let ready = weak
                .update_in(cx, |s, _, cx| s.editor.read(cx).frame_bounds().is_some())
                .unwrap_or(false);
            if ready {
                break;
            }
        }

        match scenario.as_str() {
            "perf" => run_perf_scenario(weak, cx, workdir, state_path).await,
            "crash-phase1" => run_crash_phase1(weak, cx, workdir, state_path).await,
            "crash-phase2" => run_crash_phase2(weak, cx, workdir, state_path).await,
            "crash-phase3" => run_crash_phase3(weak, cx, workdir, state_path).await,
            "save-faults" => run_save_faults(weak, cx, workdir, state_path).await,
            "session-save" => run_session_save(weak, cx, workdir, state_path).await,
            "session-verify" => run_session_verify(weak, cx, workdir, state_path, false).await,
            "session-user-switch" => run_session_verify(weak, cx, workdir, state_path, true).await,
            other => {
                write_state(
                    &state_path,
                    &format!(
                        "pid={}\nresult=FAIL\nerror=unknown_scenario:{other}\n",
                        std::process::id()
                    ),
                );
            }
        }
    })
    .detach();
}

async fn run_perf_scenario(
    weak: gpui::WeakEntity<Shell>,
    cx: &mut gpui::AsyncWindowContext,
    workdir: PathBuf,
    state_path: PathBuf,
) {
    let p_1g = workdir.join("nonsparse_1gib.log");
    let p_64m = workdir.join("editable_64mib.txt");
    let p_grep = workdir.join("grep_folder");

    // 1. B-P7-R3-02 §3.1: Non-sparse 1 GiB open via real Shell::open_large_file_tab()
    //    and measure actual GPUI `paint` callback completion time containing body text (NO fixed sleep).
    let mut t_1g_ms = Vec::new();
    let mut rss_1g_max = 0.0_f64;
    let mut body_1g_ok = true;
    for _ in 0..5 {
        let prev_seq = weak
            .update_in(cx, |s, _, _| {
                s.phase7
                    .last_large_paint
                    .lock()
                    .ok()
                    .and_then(|g| g.map(|(seq, _, _)| seq))
                    .unwrap_or(0)
            })
            .unwrap_or(0);
        let t0 = Instant::now();
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_large_file_tab(p_1g.clone(), Some(Encoding::Utf8), w, cx);
        });
        let mut paint_ms = None;
        for _ in 0..500 {
            let observed = weak
                .update_in(cx, |s, _, _| {
                    s.phase7.last_large_paint.lock().ok().and_then(|g| *g)
                })
                .ok()
                .flatten();
            if let Some((seq, painted_at, has_marker)) = observed
                && seq > prev_seq
                && has_marker
            {
                paint_ms = Some(painted_at.saturating_duration_since(t0).as_secs_f64() * 1000.0);
                break;
            }
            cx.background_executor()
                .timer(Duration::from_millis(2))
                .await;
        }
        if let Some(ms) = paint_ms {
            t_1g_ms.push(ms);
        } else {
            body_1g_ok = false;
        }
        rss_1g_max = rss_1g_max.max(self_rss_mib());
        let _ = weak.update_in(cx, |s, w, cx| {
            if s.tabs.len() > 1 {
                s.remove_tab(s.tabs.len() - 1, w, cx);
            }
        });
        cx.background_executor()
            .timer(Duration::from_millis(20))
            .await;
    }
    let rss_after_tab_close = self_rss_mib();
    let (med_1g, p95_1g, max_1g) = stats_ms(t_1g_ms.clone());

    // 2. B-P7-R3-02 §3.4: 1 GiB search cancel via real Shell::start_large_file_search / cancel_large_file_search.
    //    Explicitly verify real worker is active BEFORE cancel, and result is Cancelled (not Complete).
    let _ = weak.update_in(cx, |s, w, cx| {
        s.open_large_file_tab(p_1g.clone(), Some(Encoding::Utf8), w, cx);
    });
    for _ in 0..200 {
        let ready = weak
            .update_in(cx, |s, _, _| {
                s.tabs.get(s.active).is_some_and(|t| t.large_file.is_some())
            })
            .unwrap_or(false);
        if ready {
            break;
        }
        cx.background_executor()
            .timer(Duration::from_millis(10))
            .await;
    }
    let _ = weak.update_in(cx, |s, w, cx| {
        s.start_large_file_search("NONEXISTENT_CANCEL_NEEDLE_XYZ".into(), false, w, cx);
    });
    let mut worker_was_active_before_cancel = false;
    for _ in 0..200 {
        let active = weak
            .update_in(cx, |s, _, _| {
                s.tabs
                    .get(s.active)
                    .and_then(|t| t.large_file.as_ref())
                    .map(|lf| lf.search_worker_active.load(Ordering::Acquire))
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        if active {
            worker_was_active_before_cancel = true;
            break;
        }
        cx.background_executor()
            .timer(Duration::from_millis(2))
            .await;
    }
    let t_cancel_start = Instant::now();
    let _ = weak.update_in(cx, |s, _, cx| {
        s.cancel_large_file_search(cx);
    });
    let cancel_ui_ms = t_cancel_start.elapsed().as_secs_f64() * 1000.0;
    let mut cancel_worker_stop_ms = 999.0_f64;
    let mut cancel_finalize_ms = 999.0_f64;
    let mut cancel_was_cancelled = false;
    for _ in 0..500 {
        let (worker_active, is_cancelled) = weak
            .update_in(cx, |s, _, _| {
                s.tabs
                    .get(s.active)
                    .and_then(|t| t.large_file.as_ref())
                    .map(|lf| {
                        (
                            lf.search_worker_active.load(Ordering::Acquire),
                            matches!(
                                lf.search_result.as_ref().map(|r| &r.completeness),
                                Some(SearchCompleteness::Cancelled { .. })
                            ),
                        )
                    })
                    .unwrap_or((false, false))
            })
            .unwrap_or((false, false));
        if !worker_active && cancel_worker_stop_ms >= 999.0 {
            cancel_worker_stop_ms = t_cancel_start.elapsed().as_secs_f64() * 1000.0;
        }
        if !worker_active && is_cancelled {
            cancel_finalize_ms = t_cancel_start.elapsed().as_secs_f64() * 1000.0;
            cancel_was_cancelled = true;
            break;
        }
        cx.background_executor()
            .timer(Duration::from_millis(2))
            .await;
    }
    let _ = weak.update_in(cx, |s, w, cx| {
        if s.tabs.len() > 1 {
            s.remove_tab(s.tabs.len() - 1, w, cx);
        }
    });

    // 3. B-P7-R3-02 §3.4: Large-file Grep started via real Shell::start_grep() -> result selection via Shell::open_grep_match().
    let _ = weak.update_in(cx, |s, w, cx| {
        s.panels.grep_root = Some(p_grep.clone());
        s.panels
            .grep_query_input
            .update(cx, |inp, cx| inp.set_text("GREP_NEEDLE_P7R2", cx));
        s.panels
            .grep_glob_input
            .update(cx, |inp, cx| inp.set_text("", cx));
        s.panels.search_options.case_sensitive = true;
        s.panels.search_options.regex = false;
        s.start_grep(w, cx);
    });
    let mut grep_matches = 0usize;
    let mut grep_hit_target = None;
    for _ in 0..400 {
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
        let done = weak
            .update_in(cx, |s, _, _| {
                if !s.panels.grep_running
                    && let Some(sum) = &s.panels.grep_summary
                {
                    let hit = sum
                        .matches
                        .iter()
                        .find(|m| {
                            m.path.ends_with("large_80mib.log") && m.byte_offset > 1024 * 1024
                        })
                        .cloned();
                    return Some((sum.matches.len(), hit));
                }
                None
            })
            .ok()
            .flatten();
        if let Some((cnt, hit)) = done {
            grep_matches = cnt;
            grep_hit_target = hit;
            break;
        }
    }
    let mut grep_jump_ok = false;
    if let Some(hit) = grep_hit_target {
        let target_path = hit.path.clone();
        let target_enc = hit.encoding;
        let target_off = hit.byte_offset as u64;
        let _ = weak.update_in(cx, |s, w, cx| {
            s.open_grep_match(hit, w, cx);
        });
        for _ in 0..100 {
            cx.background_executor()
                .timer(Duration::from_millis(25))
                .await;
            let jumped = weak
                .update_in(cx, |s, _, _| {
                    s.tabs
                        .get(s.active)
                        .and_then(|t| t.large_file.as_ref())
                        .map(|lf| {
                            lf.path == target_path
                                && lf.encoding == target_enc
                                && lf.viewport_byte >= target_off.saturating_sub(4096)
                                && lf
                                    .viewport
                                    .lines
                                    .iter()
                                    .any(|l| l.text.contains("GREP_NEEDLE_P7R2"))
                        })
                        .unwrap_or(false)
                })
                .unwrap_or(false);
            if jumped {
                grep_jump_ok = true;
                break;
            }
        }
        let _ = weak.update_in(cx, |s, w, cx| {
            if s.tabs.len() > 1 {
                s.remove_tab(s.tabs.len() - 1, w, cx);
            }
        });
    }

    // 4. 64 MiB real GPUI editing event response (20 edits + real Editor::layout_now)
    let mut edit_64m_ms = Vec::new();
    let p_64m_clone = p_64m.clone();
    let opened_64m = cx
        .background_executor()
        .spawn(async move { OpenDocument::load(&p_64m_clone, Some(Encoding::Utf8)) })
        .await;
    let mut edit_64m_ok = false;
    if let Ok(doc_64m) = opened_64m {
        let times = weak
            .update_in(cx, |s, w, cx| {
                let bounds = s.editor.read(cx).frame_bounds();
                let view = s.editor.update(cx, |ed, _| {
                    let id = ed.app.attach_opened(doc_64m).ok()?;
                    ed.app.add_view(id, Mode::Text).ok()
                });
                let (Some(bounds), Some(view)) = (bounds, view) else {
                    return Vec::new();
                };
                s.tabs.push(super::Tab::new(view, "64m.txt".into()));
                let idx = s.tabs.len() - 1;
                s.activate_tab(idx, w, cx);
                let mut ts = Vec::new();
                s.editor.update(cx, |ed, _| {
                    for i in 0..20usize {
                        let _ = ed.app.dispatch(
                            ed.view,
                            CommandId::SetSelection,
                            CommandArgs::Selections(vec![Selection::caret(BytePos(1024 + i * 16))]),
                        );
                        let t0 = Instant::now();
                        let _ = ed.app.dispatch(
                            ed.view,
                            CommandId::ReplaceSelection,
                            CommandArgs::Text("桜".into()),
                        );
                        let _ = ed.layout_now(bounds, w);
                        ts.push(t0.elapsed().as_secs_f64() * 1000.0);
                    }
                });
                ts
            })
            .unwrap_or_default();
        edit_64m_ok = times.len() == 20;
        edit_64m_ms = times;
    }
    let (med_64m, p95_64m, max_64m) = stats_ms(edit_64m_ms);

    let pass = body_1g_ok
        && t_1g_ms.len() == 5
        && p95_1g <= 1000.0
        && rss_1g_max <= 256.0
        && worker_was_active_before_cancel
        && cancel_was_cancelled
        && cancel_ui_ms <= 100.0
        && grep_jump_ok
        && edit_64m_ok
        && p95_64m <= 50.0;
    let trials_str: Vec<String> = t_1g_ms.iter().map(|v| format!("{v:.2}")).collect();
    let body = format!(
        "pid={}\nresult={}\n1gib_body_ok={body_1g_ok}\n1gib_trials_ms={}\n1gib_med_ms={med_1g:.2}\n1gib_p95_ms={p95_1g:.2}\n1gib_max_ms={max_1g:.2}\n1gib_max_rss_mib={rss_1g_max:.1}\nrss_after_tab_close_mib={rss_after_tab_close:.1}\ncancel_worker_active_before={worker_was_active_before_cancel}\ncancel_was_cancelled={cancel_was_cancelled}\ncancel_ui_ms={cancel_ui_ms:.3}\ncancel_worker_stop_ms={cancel_worker_stop_ms:.2}\ncancel_finalize_ms={cancel_finalize_ms:.2}\ngrep_matches={grep_matches}\ngrep_jump_ok={grep_jump_ok}\nedit_64m_ok={edit_64m_ok}\nedit_64m_med_ms={med_64m:.2}\nedit_64m_p95_ms={p95_64m:.2}\nedit_64m_max_ms={max_64m:.2}\n",
        std::process::id(),
        if pass { "PASS" } else { "FAIL" },
        trials_str.join(","),
    );
    write_state(&state_path, &body);
    let _ = cx.update(|_, cx| cx.quit());
}

async fn run_crash_phase1(
    weak: gpui::WeakEntity<Shell>,
    cx: &mut gpui::AsyncWindowContext,
    workdir: PathBuf,
    state_path: PathBuf,
) {
    let f_sjis = workdir.join("orig_sjis_crlf.txt");
    let f_u16 = workdir.join("orig_u16le_bom_lf.txt");
    let f_mixed = workdir.join("orig_utf8_mixed.txt");

    let mut loaded = Vec::new();
    for (p, enc) in [
        (&f_sjis, Some(Encoding::ShiftJis)),
        (&f_u16, Some(Encoding::Utf16Le)),
        (&f_mixed, Some(Encoding::Utf8)),
    ] {
        let p_c = p.clone();
        if let Ok(doc) = cx
            .background_executor()
            .spawn(async move { OpenDocument::load(&p_c, enc) })
            .await
        {
            loaded.push((p.clone(), doc));
        }
    }

    let _ = weak.update_in(cx, |s, w, cx| {
        let _ = s.editor.update(cx, |ed, _| {
            ed.app.dispatch(
                s.tabs[0].view,
                CommandId::ReplaceSelection,
                CommandArgs::Text("UNTITLED_CRASH_DRAFT_LINE1\n".into()),
            )
        });
        for (idx, (p, doc)) in loaded.into_iter().enumerate() {
            let view = s.editor.update(cx, |ed, _| {
                let id = ed.app.attach_opened(doc).unwrap();
                let v = ed.app.add_view(id, Mode::Text).unwrap();
                let _ = ed.app.dispatch(
                    v,
                    CommandId::SetSelection,
                    CommandArgs::Selections(vec![Selection::caret(BytePos(0))]),
                );
                let prefix = match idx {
                    0 => "編集SJIS\r\n",
                    1 => "編集U16\n",
                    _ => "編集MIXED\r\n",
                };
                let _ = ed.app.dispatch(
                    v,
                    CommandId::ReplaceSelection,
                    CommandArgs::Text(prefix.into()),
                );
                v
            });
            s.tabs
                .push(super::Tab::new(view, super::shell_io::path_label(&p)));
            s.register_external_watcher(view, p, w, cx);
        }
        if s.tabs.len() > 1 {
            s.activate_tab(1, w, cx);
        }
        // Trigger autosave immediately — baseline_sha256 is already bound to LoadedFile (no watcher wait needed!)
        s.trigger_private_autosave(w, cx);
        s.persist_phase7_session(false, w, cx);
    });

    let data_dir = std::env::var_os("MOMIJI_DATA_DIR")
        .map(PathBuf::from)
        .unwrap();
    let autosave_dir = data_dir.join("autosave");
    let mut meta_count = 0usize;
    for _ in 0..100 {
        cx.background_executor()
            .timer(Duration::from_millis(50))
            .await;
        let in_flight = weak
            .update_in(cx, |s, _, _| {
                s.phase7.autosave_in_flight.load(Ordering::Acquire)
            })
            .unwrap_or(false);
        meta_count = fs::read_dir(&autosave_dir)
            .map(|rd| {
                rd.flatten()
                    .filter(|e| e.file_name().to_str().is_some_and(|n| n.ends_with(".meta")))
                    .count()
            })
            .unwrap_or(0);
        if !in_flight && meta_count >= 4 {
            break;
        }
    }

    write_state(
        &state_path,
        &format!(
            "pid={}\nresult={}\nautosave_metas={meta_count}\n",
            std::process::id(),
            if meta_count >= 4 {
                "READY_FOR_SIGKILL"
            } else {
                "FAIL"
            }
        ),
    );
    cx.background_executor()
        .timer(Duration::from_secs(30))
        .await;
}

async fn run_crash_phase2(
    weak: gpui::WeakEntity<Shell>,
    cx: &mut gpui::AsyncWindowContext,
    workdir: PathBuf,
    state_path: PathBuf,
) {
    let f_sjis = workdir.join("orig_sjis_crlf.txt");
    let f_u16 = workdir.join("orig_u16le_bom_lf.txt");
    let f_mixed = workdir.join("orig_utf8_mixed.txt");

    let (cands_len, restored_ok) = weak
        .update_in(cx, |s, w, cx| {
            let n = s.phase7.pending_recovery.len();
            let mut found_sjis = false;
            let mut found_u16 = false;
            let mut found_mixed = false;
            let mut found_untitled = false;
            let mut sjis_view = None;

            for i in 0..n {
                s.restore_recovery_candidate(i, w, cx);
                let v = s.tabs[s.active].view;
                let ed = s.editor.read(cx);
                let st = ed.app.view_state(v).unwrap();
                let info = ed.app.file_info(v).unwrap();
                let snap = ed.app.snapshot(v).unwrap();
                let txt = snap.text(BytePos(0)..BytePos(snap.byte_len())).unwrap();
                let le = ed.app.line_endings(v).unwrap();
                if !st.dirty {
                    return (n, false);
                }
                if info.recovered_source_path.as_deref() == Some(f_sjis.as_path())
                    && info.encoding == Encoding::ShiftJis
                    && !info.has_bom
                    && info.baseline_sha256.is_some()
                    && txt.starts_with("編集SJIS\r\n")
                {
                    found_sjis = true;
                    sjis_view = Some(v);
                } else if info.recovered_source_path.as_deref() == Some(f_u16.as_path())
                    && info.encoding == Encoding::Utf16Le
                    && info.has_bom
                    && info.baseline_sha256.is_some()
                    && txt.starts_with("編集U16\n")
                {
                    found_u16 = true;
                } else if info.recovered_source_path.as_deref() == Some(f_mixed.as_path())
                    && info.encoding == Encoding::Utf8
                    && le.lf > 0
                    && le.crlf > 0
                    && le.cr > 0
                    && info.baseline_sha256.is_some()
                    && txt.starts_with("編集MIXED\r\n")
                {
                    found_mixed = true;
                } else if info.recovered_source_path.is_none()
                    && txt.contains("UNTITLED_CRASH_DRAFT_LINE1")
                {
                    found_untitled = true;
                }
            }

            if let Some(v) = sjis_view {
                let _ = s.editor.update(cx, |ed, _| {
                    let _ = ed.app.dispatch(
                        v,
                        CommandId::SetSelection,
                        CommandArgs::Selections(vec![Selection::caret(BytePos(0))]),
                    );
                    ed.app.dispatch(
                        v,
                        CommandId::ReplaceSelection,
                        CommandArgs::Text("再編集V2\r\n".into()),
                    )
                });
                s.trigger_private_autosave(w, cx);
            }

            (n, found_sjis && found_u16 && found_mixed && found_untitled)
        })
        .unwrap_or((0, false));

    let data_dir = std::env::var_os("MOMIJI_DATA_DIR")
        .map(PathBuf::from)
        .unwrap();
    let autosave_dir = data_dir.join("autosave");
    let mut meta_count = 0usize;
    for _ in 0..100 {
        cx.background_executor()
            .timer(Duration::from_millis(50))
            .await;
        let in_flight = weak
            .update_in(cx, |s, _, _| {
                s.phase7.autosave_in_flight.load(Ordering::Acquire)
            })
            .unwrap_or(false);
        meta_count = fs::read_dir(&autosave_dir)
            .map(|rd| {
                rd.flatten()
                    .filter(|e| e.file_name().to_str().is_some_and(|n| n.ends_with(".meta")))
                    .count()
            })
            .unwrap_or(0);
        if !in_flight && meta_count >= 8 {
            break;
        }
    }

    write_state(
        &state_path,
        &format!(
            "pid={}\nresult={}\ncands_len={cands_len}\nrestored_ok={restored_ok}\nmetas_after_reedit={meta_count}\n",
            std::process::id(),
            if restored_ok && meta_count >= 8 {
                "READY_FOR_RECRASH_SIGKILL"
            } else {
                "FAIL"
            }
        ),
    );
    cx.background_executor()
        .timer(Duration::from_secs(30))
        .await;
}

/// B-P7-R3-02 §3.2: Re-save recovered documents through the REAL product `Shell::begin_save()`
/// pipeline (backup -> PendingCommit -> disk write -> async post-save journal completion).
async fn run_crash_phase3(
    weak: gpui::WeakEntity<Shell>,
    cx: &mut gpui::AsyncWindowContext,
    workdir: PathBuf,
    state_path: PathBuf,
) {
    let f_sjis = workdir.join("orig_sjis_crlf.txt");
    let f_u16 = workdir.join("orig_u16le_bom_lf.txt");
    let out_sjis = workdir.join("resaved_sjis_v2.txt");
    let out_u16 = workdir.join("resaved_u16.txt");

    let (cands_n, sjis_view_text, u16_view_text) = weak
        .update_in(cx, |s, w, cx| {
            let n = s.phase7.pending_recovery.len();
            let mut sjis_vt = None;
            let mut u16_vt = None;
            for i in 0..n {
                s.restore_recovery_candidate(i, w, cx);
                let v = s.tabs[s.active].view;
                let (info, txt) = {
                    let ed = s.editor.read(cx);
                    let info = ed.app.file_info(v).unwrap();
                    let snap = ed.app.snapshot(v).unwrap();
                    let txt = snap.text(BytePos(0)..BytePos(snap.byte_len())).unwrap();
                    (info, txt)
                };
                if sjis_vt.is_none()
                    && info.recovered_source_path.as_deref() == Some(f_sjis.as_path())
                    && txt.starts_with("再編集V2\r\n編集SJIS\r\n")
                {
                    sjis_vt = Some((v, txt));
                } else if u16_vt.is_none()
                    && info.recovered_source_path.as_deref() == Some(f_u16.as_path())
                    && txt.starts_with("編集U16\n")
                {
                    u16_vt = Some((v, txt));
                }
            }
            if let Some((v, _)) = &sjis_vt {
                s.begin_save(*v, Some(out_sjis.clone()), w, cx);
            }
            if let Some((v, _)) = &u16_vt {
                s.begin_save(*v, Some(out_u16.clone()), w, cx);
            }
            (n, sjis_vt, u16_vt)
        })
        .unwrap_or((0, None, None));

    // Wait for BOTH (1) real Shell save completion notification (!dirty) and (2) async journal cleanup.
    let mut sjis_save_done = false;
    let mut u16_save_done = false;
    let mut pending_cleanups_empty = false;
    for _ in 0..160 {
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
        let _ = weak.update_in(cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            if let Some((v, _)) = &sjis_view_text
                && ed.app.view_state(*v).ok().is_some_and(|st| !st.dirty)
                && out_sjis.exists()
            {
                sjis_save_done = true;
            }
            if let Some((v, _)) = &u16_view_text
                && ed.app.view_state(*v).ok().is_some_and(|st| !st.dirty)
                && out_u16.exists()
            {
                u16_save_done = true;
            }
            pending_cleanups_empty = !s.phase7.recovery.as_ref().is_some_and(|r| r.has_obsolete());
        });
        if sjis_save_done && u16_save_done {
            // Allow async post-save journal completion task to settle
            cx.background_executor()
                .timer(Duration::from_millis(150))
                .await;
            break;
        }
    }

    let data_dir = std::env::var_os("MOMIJI_DATA_DIR")
        .map(PathBuf::from)
        .unwrap();
    let pending_commit_left = fs::read_dir(data_dir.join("autosave"))
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_name().to_str().is_some_and(|n| n.ends_with(".meta")))
                .filter(|e| {
                    fs::read_to_string(e.path())
                        .map(|s| s.contains("stage=pending_commit"))
                        .unwrap_or(false)
                })
                .count()
        })
        .unwrap_or(99);

    let saved_sjis_v2 = sjis_view_text
        .as_ref()
        .map(|(_, txt)| {
            let expected = encode(txt, Encoding::ShiftJis, false, None).unwrap();
            fs::read(&out_sjis).ok().as_deref() == Some(expected.as_slice())
        })
        .unwrap_or(false);
    let saved_u16 = u16_view_text
        .as_ref()
        .map(|(_, txt)| {
            let expected = encode(txt, Encoding::Utf16Le, true, None).unwrap();
            fs::read(&out_u16).ok().as_deref() == Some(expected.as_slice())
        })
        .unwrap_or(false);

    let ok = sjis_save_done
        && u16_save_done
        && saved_sjis_v2
        && saved_u16
        && pending_cleanups_empty
        && pending_commit_left == 0;
    write_state(
        &state_path,
        &format!(
            "pid={}\nresult={}\ncands={cands_n}\nshell_save_sjis_done={sjis_save_done}\nshell_save_u16_done={u16_save_done}\nsaved_sjis_v2={saved_sjis_v2}\nsaved_u16={saved_u16}\npending_commit_left={pending_commit_left}\npending_cleanups_empty={pending_cleanups_empty}\n",
            std::process::id(),
            if ok { "PASS" } else { "FAIL" }
        ),
    );
    let _ = cx.update(|_, cx| cx.quit());
}

/// B-P7-R3-02 §3.2: Real product `Shell::begin_save()` failure-mode matrix (5 fault cases).
async fn run_save_faults(
    weak: gpui::WeakEntity<Shell>,
    cx: &mut gpui::AsyncWindowContext,
    workdir: PathBuf,
    state_path: PathBuf,
) {
    let data_dir = std::env::var_os("MOMIJI_DATA_DIR")
        .map(PathBuf::from)
        .unwrap();
    let autosave_dir = data_dir.join("autosave");
    let f_sjis = workdir.join("fault_sjis.txt");
    let orig_sjis = encode("原本\r\n", Encoding::ShiftJis, false, None).unwrap();
    fs::write(&f_sjis, &orig_sjis).unwrap();

    let opened = cx
        .background_executor()
        .spawn({
            let p = f_sjis.clone();
            async move { OpenDocument::load(&p, Some(Encoding::ShiftJis)) }
        })
        .await
        .unwrap();

    let v_sjis = weak
        .update_in(cx, |s, w, cx| {
            let v = s.editor.update(cx, |ed, _| {
                let id = ed.app.attach_opened(opened).unwrap();
                ed.app.add_view(id, Mode::Text).unwrap()
            });
            s.tabs.push(super::Tab::new(v, "fault_sjis.txt".into()));
            let idx = s.tabs.len() - 1;
            s.activate_tab(idx, w, cx);
            v
        })
        .unwrap();

    // Fault 1: Unrepresentable Shift_JIS emoji -> begin_save fails closed, original untouched, dirty preserved.
    let _ = weak.update_in(cx, |s, w, cx| {
        let _ = s.editor.update(cx, |ed, _| {
            ed.app.dispatch(
                v_sjis,
                CommandId::ReplaceSelection,
                CommandArgs::Text("🍁".into()),
            )
        });
        s.begin_save(v_sjis, None, w, cx);
    });
    cx.background_executor()
        .timer(Duration::from_millis(250))
        .await;
    let fault1_unrepresentable_ok = weak
        .update_in(cx, |s, _, cx| {
            s.editor
                .read(cx)
                .app
                .view_state(v_sjis)
                .ok()
                .is_some_and(|st| st.dirty)
                && fs::read(&f_sjis).ok().as_deref() == Some(orig_sjis.as_slice())
        })
        .unwrap_or(false);

    // Undo emoji, insert valid Shift_JIS text for remaining fault cases.
    let _ = weak.update_in(cx, |s, _, cx| {
        let _ = s.editor.update(cx, |ed, _| {
            let _ = ed.app.dispatch(v_sjis, CommandId::Undo, CommandArgs::None);
            ed.app.dispatch(
                v_sjis,
                CommandId::ReplaceSelection,
                CommandArgs::Text("追記".into()),
            )
        });
    });

    // Fault 2: Recovery lock unavailable -> begin_save fails closed before touching disk.
    let _ = weak.update_in(cx, |s, w, cx| {
        s.phase7.lock_acquired = false;
        s.begin_save(v_sjis, None, w, cx);
    });
    let fault2_lock_unavail_ok = weak
        .update_in(cx, |s, _, cx| {
            let ok = s.notice.is_some()
                && s.editor
                    .read(cx)
                    .app
                    .view_state(v_sjis)
                    .ok()
                    .is_some_and(|st| st.dirty)
                && fs::read(&f_sjis).ok().as_deref() == Some(orig_sjis.as_slice());
            s.phase7.lock_acquired = true;
            ok
        })
        .unwrap_or(false);

    // Fault 3: Journal creation failure (read-only autosave dir) -> begin_save fails closed before overwriting.
    super::test_os::set_mode(&autosave_dir, 0o500);
    let _ = weak.update_in(cx, |s, w, cx| {
        s.begin_save(v_sjis, None, w, cx);
    });
    cx.background_executor()
        .timer(Duration::from_millis(250))
        .await;
    let fault3_journal_fail_ok = weak
        .update_in(cx, |s, _, cx| {
            s.editor
                .read(cx)
                .app
                .view_state(v_sjis)
                .ok()
                .is_some_and(|st| st.dirty)
                && fs::read(&f_sjis).ok().as_deref() == Some(orig_sjis.as_slice())
        })
        .unwrap_or(false);
    super::test_os::set_mode(&autosave_dir, 0o700);

    // Fault 4: Edit during in-flight save -> disk write succeeds for R1 while doc remains dirty with R2 edit!
    let _ = weak.update_in(cx, |s, w, cx| {
        s.begin_save(v_sjis, None, w, cx);
        let _ = s.editor.update(cx, |ed, _| {
            ed.app.dispatch(
                v_sjis,
                CommandId::ReplaceSelection,
                CommandArgs::Text("保存中追加入力".into()),
            )
        });
    });
    cx.background_executor()
        .timer(Duration::from_millis(350))
        .await;
    let fault4_edit_during_save_ok = weak
        .update_in(cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            let st = ed.app.view_state(v_sjis).unwrap();
            let snap = ed.app.snapshot(v_sjis).unwrap();
            let txt = snap.text(BytePos(0)..BytePos(snap.byte_len())).unwrap();
            let disk_updated = fs::read(&f_sjis).ok().as_deref() != Some(orig_sjis.as_slice());
            st.dirty && txt.contains("保存中追加入力") && disk_updated
        })
        .unwrap_or(false);

    // Fault 5: Post-save cleanup retry queue works cleanly without losing saved state.
    let fault5_cleanup_retry_ok = {
        let _ = weak.update_in(cx, |s, _, cx| {
            if let Some(store) = &s.phase7.recovery {
                store.note_save_begun("d_retry_test", 1, 1, std::path::Path::new("d_retry_test"));
                store.note_saved("d_retry_test", 1, 1);
            }
            s.sweep_recovery_records(cx);
        });
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        weak.update_in(cx, |s, _, _| {
            s.phase7
                .recovery
                .as_ref()
                .is_some_and(|r| !r.has_obsolete())
        })
        .unwrap_or(false)
    };

    let all_ok = fault1_unrepresentable_ok
        && fault2_lock_unavail_ok
        && fault3_journal_fail_ok
        && fault4_edit_during_save_ok
        && fault5_cleanup_retry_ok;
    write_state(
        &state_path,
        &format!(
            "pid={}\nresult={}\nfault1_unrepresentable_ok={fault1_unrepresentable_ok}\nfault2_lock_unavail_ok={fault2_lock_unavail_ok}\nfault3_journal_fail_ok={fault3_journal_fail_ok}\nfault4_edit_during_save_ok={fault4_edit_during_save_ok}\nfault5_cleanup_retry_ok={fault5_cleanup_retry_ok}\n",
            std::process::id(),
            if all_ok { "PASS" } else { "FAIL" }
        ),
    );
    let _ = cx.update(|_, cx| cx.quit());
}

async fn run_session_save(
    weak: gpui::WeakEntity<Shell>,
    cx: &mut gpui::AsyncWindowContext,
    workdir: PathBuf,
    state_path: PathBuf,
) {
    let f_text = workdir.join("01_text.txt");
    let f_outline = workdir.join("02_outline.txt");
    let f_md_edit = workdir.join("03_md_edit.md");
    let f_md_split = workdir.join("04_md_split.md");
    let f_md_prev = workdir.join("05_md_prev.md");
    let f_missing = workdir.join("06_will_be_deleted.txt");
    let f_large = workdir.join("nonsparse_1gib.log");

    let mut docs = Vec::new();
    for p in [
        &f_text,
        &f_outline,
        &f_md_edit,
        &f_md_split,
        &f_md_prev,
        &f_missing,
    ] {
        let p_c = p.clone();
        docs.push((
            p.clone(),
            cx.background_executor()
                .spawn(async move { OpenDocument::load(&p_c, Some(Encoding::Utf8)) })
                .await
                .unwrap(),
        ));
    }

    let _ = weak.update_in(cx, |s, w, cx| {
        let _ = s.editor.update(cx, |ed, _| {
            ed.app.dispatch(
                s.tabs[0].view,
                CommandId::ReplaceSelection,
                CommandArgs::Text("SESSION_UNTITLED_BODY\n".into()),
            )
        });
        let configs = [
            (TabViewMode::Text, 0.50f32, 7usize, 7usize, 120usize), // caret=7, scroll viewport=120
            (TabViewMode::Outline, 0.50f32, 0usize, 0usize, 0usize),
            (TabViewMode::MarkdownEdit, 0.50f32, 3usize, 9usize, 0usize),
            (TabViewMode::MarkdownSplit, 0.65f32, 10usize, 4usize, 0usize),
            (
                TabViewMode::MarkdownPreview,
                0.35f32,
                0usize,
                0usize,
                0usize,
            ),
            (TabViewMode::Text, 0.50f32, 0usize, 0usize, 0usize),
        ];
        for ((p, doc), (mode, ratio, anchor, head, vp)) in docs.into_iter().zip(configs) {
            let view = s.editor.update(cx, |ed, _| {
                let id = ed.app.attach_opened(doc).unwrap();
                let v = ed.app.add_view(id, Mode::Text).unwrap();
                let _ = ed.app.dispatch(
                    v,
                    CommandId::SetSelection,
                    CommandArgs::Selections(vec![Selection {
                        anchor: BytePos(anchor),
                        head: BytePos(head),
                    }]),
                );
                let _ = ed.app.set_viewport(v, BytePos(vp));
                v
            });
            let mut tab = super::Tab::new(view, super::shell_io::path_label(&p));
            tab.outline.view_mode = mode;
            if mode == TabViewMode::Outline {
                tab.outline.selected_id = Some(momiji_core::outline::OutlineNodeId(0x1234abcd));
            }
            tab.markdown_split_ratio = Some(ratio);
            s.tabs.push(tab);
        }
        let lv = s.editor.update(cx, |ed, _| {
            let id = ed.app.create_document("").unwrap();
            ed.app.add_view(id, Mode::Text).unwrap()
        });
        let mut ltab = super::Tab::new(lv, super::shell_io::path_label(&f_large));
        ltab.lazy_large_file = Some((f_large.clone(), None, 4096));
        s.tabs.push(ltab);

        s.activate_tab(4, w, cx);
        s.trigger_private_autosave(w, cx);
        s.persist_phase7_session(true, w, cx);
    });

    cx.background_executor()
        .timer(Duration::from_millis(400))
        .await;
    write_state(
        &state_path,
        &format!("pid={}\nresult=PASS\n", std::process::id()),
    );
    let _ = cx.update(|_, cx| cx.quit());
}

async fn run_session_verify(
    weak: gpui::WeakEntity<Shell>,
    cx: &mut gpui::AsyncWindowContext,
    workdir: PathBuf,
    state_path: PathBuf,
    simulate_user_switch: bool,
) {
    let _ = weak.update_in(cx, |s, w, cx| {
        let _ = s.restore_phase7_session_on_startup(w, cx);
        if simulate_user_switch && s.tabs.len() > 1 {
            // User manually switches to tab 1 while async loads are still in flight!
            s.activate_tab(1, w, cx);
        }
    });
    for _ in 0..80 {
        cx.background_executor()
            .timer(Duration::from_millis(50))
            .await;
        let pending = weak
            .update_in(cx, |s, _, _| {
                s.tabs
                    .iter()
                    .filter(|t| t.pending_session_path.is_some() && t.lazy_large_file.is_none())
                    .count()
            })
            .unwrap_or(0);
        if pending == 0 {
            break;
        }
    }

    if simulate_user_switch {
        let (ok, active) = weak
            .update_in(cx, |s, _, _| (s.active == 1 && s.tabs.len() == 7, s.active))
            .unwrap_or((false, 99));
        write_state(
            &state_path,
            &format!(
                "pid={}\nresult={}\nuser_switch_kept_active_1={ok}\nactive={active}\n",
                std::process::id(),
                if ok { "PASS" } else { "FAIL" }
            ),
        );
        let _ = cx.update(|_, cx| cx.quit());
        return;
    }

    let f_missing = workdir.join("06_will_be_deleted.txt");
    let rss = self_rss_mib();
    let pre_activate_ok = weak
        .update_in(cx, |s, w, cx| {
            let labels: Vec<String> = s.tabs.iter().map(|t| t.label.to_string()).collect();
            let count_ok = s.tabs.len() == 7;
            let active_ok = s.active == 4;
            let order_ok = labels.get(1).map(String::as_str) == Some("01_text.txt")
                && labels.get(2).map(String::as_str) == Some("02_outline.txt")
                && labels.get(3).map(String::as_str) == Some("03_md_edit.md")
                && labels.get(4).map(String::as_str) == Some("04_md_split.md")
                && labels.get(5).map(String::as_str) == Some("05_md_prev.md")
                && labels.get(6).map(String::as_str) == Some("nonsparse_1gib.log");
            let untitled_ok = s.tabs.first().is_some_and(|t| {
                let ed = s.editor.read(cx);
                let dirty = ed.app.view_state(t.view).ok().is_some_and(|st| st.dirty);
                let txt = ed
                    .app
                    .snapshot(t.view)
                    .ok()
                    .and_then(|sn| sn.text(BytePos(0)..BytePos(sn.byte_len())).ok())
                    .unwrap_or_default();
                dirty && txt == "SESSION_UNTITLED_BODY\n"
            });
            let caret_and_scroll_ok = s.tabs.get(1).is_some_and(|t| {
                s.editor
                    .read(cx)
                    .app
                    .view_state(t.view)
                    .ok()
                    .is_some_and(|st| {
                        st.selections
                            .first()
                            .is_some_and(|sel| sel.head == BytePos(7))
                            && st.viewport == BytePos(120)
                    })
            });
            let win_bounds = w.bounds();
            let window_bounds_ok = f32::from(win_bounds.size.width) >= 470.0
                && f32::from(win_bounds.size.height) >= 320.0;
            let outline_ok = s.tabs.get(2).is_some_and(|t| {
                t.outline.view_mode == TabViewMode::Outline
                    && t.outline.selected_id
                        == Some(momiji_core::outline::OutlineNodeId(0x1234abcd))
            });
            let split_ratio_ok = s
                .tabs
                .get(4)
                .and_then(|t| t.markdown_split_ratio)
                .is_some_and(|r| (r - 0.65).abs() < 0.02)
                && s.tabs
                    .get(5)
                    .and_then(|t| t.markdown_split_ratio)
                    .is_some_and(|r| (r - 0.35).abs() < 0.02);
            let sel_ok = s.tabs.get(4).is_some_and(|t| {
                s.editor
                    .read(cx)
                    .app
                    .view_state(t.view)
                    .ok()
                    .and_then(|st| st.selections.first().copied())
                    .is_some_and(|sel| sel.anchor == BytePos(10) && sel.head == BytePos(4))
            });
            let lazy_large_before_click = s.tabs.get(6).is_some_and(|t| {
                t.lazy_large_file
                    .as_ref()
                    .is_some_and(|(_, _, vp)| *vp == 4096)
                    && t.large_file.is_none()
            });
            // Now click/activate inactive large-file tab 6 to verify lazy materialization at byte 4096!
            if s.tabs.len() > 6 {
                s.activate_tab(6, w, cx);
            }
            (
                count_ok,
                active_ok,
                order_ok,
                untitled_ok,
                caret_and_scroll_ok,
                window_bounds_ok,
                outline_ok,
                split_ratio_ok,
                sel_ok,
                lazy_large_before_click,
            )
        })
        .unwrap_or((
            false, false, false, false, false, false, false, false, false, false,
        ));

    // Wait for tab 6 lazy large file to materialize at saved byte 4096!
    let mut lazy_materialized_at_4096 = false;
    for _ in 0..100 {
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
        let ready = weak
            .update_in(cx, |s, _, _| {
                s.tabs.get(6).is_some_and(|t| {
                    t.lazy_large_file.is_none()
                        && t.large_file
                            .as_ref()
                            .is_some_and(|lf| lf.viewport_byte == 4096)
                })
            })
            .unwrap_or(false);
        if ready {
            lazy_materialized_at_4096 = true;
            break;
        }
    }

    let missing_not_created = !f_missing.exists();
    let (
        count_ok,
        active_ok,
        order_ok,
        untitled_ok,
        caret_and_scroll_ok,
        window_bounds_ok,
        outline_ok,
        split_ratio_ok,
        sel_ok,
        lazy_large_before_click,
    ) = pre_activate_ok;
    let all_ok = count_ok
        && active_ok
        && order_ok
        && untitled_ok
        && caret_and_scroll_ok
        && window_bounds_ok
        && outline_ok
        && split_ratio_ok
        && sel_ok
        && lazy_large_before_click
        && lazy_materialized_at_4096
        && missing_not_created
        && rss <= 256.0;

    write_state(
        &state_path,
        &format!(
            "pid={}\nresult={}\ncount_ok={count_ok}\nactive_ok={active_ok}\norder_ok={order_ok}\nuntitled_ok={untitled_ok}\ncaret_and_scroll_ok={caret_and_scroll_ok}\nwindow_bounds_ok={window_bounds_ok}\noutline_ok={outline_ok}\nsplit_ratio_ok={split_ratio_ok}\nsel_ok={sel_ok}\nlazy_large_before_click={lazy_large_before_click}\nlazy_materialized_at_4096={lazy_materialized_at_4096}\nmissing_not_created={missing_not_created}\nrss_mib={rss:.1}\n",
            std::process::id(),
            if all_ok { "PASS" } else { "FAIL" }
        ),
    );
    let _ = cx.update(|_, cx| cx.quit());
}
