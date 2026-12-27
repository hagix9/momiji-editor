// SPDX-License-Identifier: Apache-2.0

//! Phase 8-8-5 performance measurement (`#[cfg(feature = "gui-test")]` ONLY).
//!
//! `--p8-8-5-perf <dir>`: the Phase 8-8-5 additions on the production paths. `dir` holds the
//! Phase 8-8-4 fixtures `small.rs` (a few thousand lines) and `big.txt` (32 MiB).
//!
//! - key binding change (`Shell::commit_keymap`: all bindings replaced, menus reinstalled,
//!   settings saved) and the key binding list with search;
//! - ordinary typing and the edit model (`App::dispatch`, which now includes the exact Undo
//!   capacity check);
//! - paste and Replace All;
//! - the refusal of a paste too large to undo (time, then RSS read by the sampler at the phase
//!   markers);
//! - tab switching with 55 tabs in a 550 pt wide window.
//!
//! "display" is the time from the operation to the first painted frame after it (foreground
//! display response); "stall" is the time of the synchronous call on the GUI thread.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gpui::{AsyncWindowContext, Context, EntityInputHandler, WeakEntity, Window, px, size};
use momiji_core::{BytePos, LineIndex, Selection};

use super::Shell;
use super::a6_harness::wait_for;
use super::tab_ops::{self, CloseSet};
use crate::keymap::Keymap;
use crate::settings::Language;
use crate::{CommandArgs, CommandId};

struct Report {
    lines: Vec<String>,
    pass: bool,
    state_path: PathBuf,
}

impl Report {
    fn check(&mut self, id: &str, ok: bool, detail: String) {
        self.pass &= ok;
        self.lines.push(format!(
            "P8_8_5_{id}={} {detail}",
            if ok { "PASS" } else { "FAIL" }
        ));
        let _ = std::fs::write(
            self.state_path.with_file_name("fixture.partial"),
            self.lines.join("\n"),
        );
    }
    fn info(&mut self, id: &str, detail: String) {
        self.lines.push(format!("P8_8_5_{id}=INFO {detail}"));
        let _ = std::fs::write(
            self.state_path.with_file_name("fixture.partial"),
            self.lines.join("\n"),
        );
    }
}

fn stats(mut values: Vec<f64>) -> (f64, f64, f64) {
    if values.is_empty() {
        return (f64::NAN, f64::NAN, f64::NAN);
    }
    values.sort_by(|a, b| a.total_cmp(b));
    let at = |q: f64| {
        values[((values.len() as f64 * q).ceil() as usize)
            .saturating_sub(1)
            .min(values.len() - 1)]
    };
    (at(0.5), at(0.95), *values.last().unwrap_or(&f64::NAN))
}

fn fmt(name: &str, v: Vec<f64>) -> (String, f64, f64) {
    let n = v.len();
    let (m, p, x) = stats(v);
    (
        format!("{name}_n={n} {name}_median_ms={m:.2} {name}_p95_ms={p:.2} {name}_max_ms={x:.2}"),
        p,
        x,
    )
}

async fn pause(cx: &mut AsyncWindowContext, ms: u64) {
    cx.background_executor()
        .timer(Duration::from_millis(ms))
        .await;
}

fn select(s: &mut Shell, cx: &mut Context<Shell>, sels: Vec<Selection>) {
    s.editor.update(cx, |ed, _| {
        let view = ed.view;
        let _ = ed
            .app
            .dispatch(view, CommandId::SetSelection, CommandArgs::Selections(sels));
    });
}

fn line_start(s: &Shell, cx: &Context<Shell>, line: usize) -> usize {
    let ed = s.editor.read(cx);
    ed.app
        .snapshot(ed.view)
        .ok()
        .and_then(|snap| {
            let l = LineIndex(line.min(snap.line_count().saturating_sub(1)));
            snap.line_range(l, false).ok().map(|r| r.start.0)
        })
        .unwrap_or(0)
}

fn focus(s: &mut Shell, w: &mut Window, cx: &mut Context<Shell>) {
    let f = s.editor.read(cx).focus.clone();
    w.focus(&f);
}

/// Waits for the first frame painted after `p0` and returns its time.
async fn next_paint(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    p0: u64,
) -> Option<Instant> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let p = weak
            .update_in(cx, |s, _, cx| {
                let p = s.editor.read(cx).paint_probe;
                if p.0 <= p0 {
                    s.editor.update(cx, |_, cx| cx.notify());
                    cx.notify();
                }
                p
            })
            .ok();
        if let Some(p) = p
            && p.0 > p0
        {
            return p.1;
        }
        cx.background_executor()
            .timer(Duration::from_millis(1))
            .await;
    }
    None
}

/// Records whether the window is the active (key) window: an occluded or background window
/// may paint late or not at all, which makes a display measurement meaningless.
fn window_state(r: &mut Report, phase: &str, active: Option<bool>) {
    r.info(&format!("WINDOW_{phase}"), format!("active={active:?}"));
}

fn probe(s: &Shell, cx: &Context<Shell>) -> u64 {
    s.editor.read(cx).paint_probe.0
}

/// Runs `f` on the GUI thread; returns (stall ms, display ms).
async fn measure(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    f: impl FnOnce(&mut Shell, &mut Window, &mut Context<Shell>),
) -> Option<(f64, Option<f64>)> {
    let p0 = weak.update_in(cx, |s, _, cx| probe(s, cx)).ok()?;
    let t0 = Instant::now();
    let stall = weak
        .update_in(cx, |s, w, cx| {
            let t = Instant::now();
            f(s, w, cx);
            t.elapsed()
        })
        .ok()?;
    let shown = next_paint(weak, cx, p0).await;
    Some((
        stall.as_secs_f64() * 1000.0,
        shown.map(|t1| t1.saturating_duration_since(t0).as_secs_f64() * 1000.0),
    ))
}

async fn key(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    k: &str,
) -> Option<(f64, Option<f64>)> {
    let ks = super::test_os::key(k);
    let p0 = weak
        .update_in(cx, |s, w, cx| {
            focus(s, w, cx);
            probe(s, cx)
        })
        .ok()?;
    let t0 = Instant::now();
    let stall = cx
        .update(|w, app| {
            let t = Instant::now();
            w.dispatch_keystroke(ks, app);
            t.elapsed()
        })
        .ok()?;
    let shown = next_paint(weak, cx, p0).await;
    Some((
        stall.as_secs_f64() * 1000.0,
        shown.map(|t1| t1.saturating_duration_since(t0).as_secs_f64() * 1000.0),
    ))
}

async fn open(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext, path: &Path) -> bool {
    let p = path.to_path_buf();
    let _ = weak.update_in(cx, |s, w, cx| s.open_path_in_new_tab(p, None, None, w, cx));
    let want = path.to_path_buf();
    wait_for(weak, cx, move |s, _, cx| {
        let ed = s.editor.read(cx);
        let at = ed.app.document_path(ed.view).ok().flatten()?;
        (at == want && s.phase7.external_watchers.contains_key(&ed.view)).then_some(())
    })
    .await
    .is_some()
}

async fn close_all(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) {
    tab_ops::set_close_prompt_answer(Some(1));
    let _ = weak.update_in(cx, |s, w, cx| {
        if let Some(id) = s.tabs.first().map(|t| t.id) {
            s.close_tab_set(id, CloseSet::All, w, cx);
        }
    });
    pause(cx, 500).await;
    tab_ops::set_close_prompt_answer(None);
}

fn model_insert_ms(s: &mut Shell, cx: &mut Context<Shell>, at: usize) -> f64 {
    select(s, cx, vec![Selection::caret(BytePos(at))]);
    s.editor.update(cx, |ed, _| {
        let view = ed.view;
        let t = Instant::now();
        let _ = ed.app.dispatch(
            view,
            CommandId::ReplaceSelection,
            CommandArgs::Text("x".into()),
        );
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        let _ = ed.app.dispatch(view, CommandId::Undo, CommandArgs::None);
        ms
    })
}

pub(super) fn run_perf(
    state_path: PathBuf,
    fixtures: PathBuf,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    cx.spawn_in(window, async move |weak, cx| {
        let mut r = Report { lines: Vec::new(), pass: true, state_path: state_path.clone() };
        let mark = |name: &str| {
            let _ = std::fs::write(state_path.with_file_name(name), "1");
        };
        let _ = weak.update_in(cx, |s, w, cx| {
            s.language = Language::Japanese;
            s.apply_style(w, cx);
            w.activate_window();
        });
        // Phase 8-8-6: the clipboard of a gui-test build is the isolated in-process store
        // (`native::clipboard`); the user's system clipboard is never read or changed.
        if !open(&weak, cx, &fixtures.join("small.rs")).await {
            r.check("PERF_OPEN_small", false, "not opened".into());
        }
        pause(cx, 500).await;

        let active = cx.update(|w, _| w.is_window_active()).ok();
        window_state(&mut r, "START", active);
        // ---- Key binding change (bindings + menus + save), alternating two keymaps.
        let mut changed = Keymap::default();
        let _ = changed.assign("edit.join_lines", "cmd-u", false);
        let (mut stall, mut shown) = (Vec::new(), Vec::new());
        for i in 0..23 {
            let k = if i % 2 == 0 { changed.clone() } else { Keymap::default() };
            if let Some((st, sh)) = measure(&weak, cx, move |s, _, cx| s.commit_keymap(k, cx)).await
                && i >= 3
            {
                stall.push(st);
                shown.extend(sh);
            }
        }
        // Component times (bindings only / menus only), to locate the cost.
        let parts: Vec<(f64, f64, f64)> = weak
            .update_in(cx, |s, _, cx| {
                (0..20)
                    .map(|i| {
                        let k = if i % 2 == 0 { changed.clone() } else { Keymap::default() };
                        let t = Instant::now();
                        super::function_keys::apply_keymap(cx, k);
                        let a = t.elapsed().as_secs_f64() * 1000.0;
                        let t = Instant::now();
                        super::install_menus_with_ai(cx, s.language, s.ai.settings.enabled);
                        let m = t.elapsed().as_secs_f64() * 1000.0;
                        let t = Instant::now();
                        s.save_user_settings_to_disk();
                        (a, m, t.elapsed().as_secs_f64() * 1000.0)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let (pa, _, _) = fmt("bindings", parts.iter().map(|p| p.0).collect());
        let (pm, _, _) = fmt("menus", parts.iter().map(|p| p.1).collect());
        let (ps, _, _) = fmt("settings_save", parts.iter().map(|p| p.2).collect());
        r.info("PERF_KEYMAP_CHANGE_PARTS", format!("{pa} {pm} {ps}"));
        let shown_max = shown.iter().copied().fold(f64::NAN, f64::max);
        let shown_n = shown.len();
        let dx_ok = |m: &f64| shown_n >= 15 && *m < 100.0;
        let (a, _, sx) = fmt("stall", stall);
        let (b, dp, _) = fmt("display", shown);
        // A key binding change rebuilds the binding table and the menus on the GUI thread; the
        // settings file is written on a background thread (the synced write alone took 20–130 ms
        // in the first formal runs, see PARTS). Held to the display contract (p95 50 ms) and the
        // GUI control return contract (stall and display max 100 ms).
        r.check(
            "PERF_KEYMAP_CHANGE",
            sx < 100.0 && dx_ok(&shown_max) && dp < 50.0,
            format!("{a} {b} (limits: display p95 50, stall max 100, display max 100)"),
        );

        let active = cx.update(|w, _| w.is_window_active()).ok();
        window_state(&mut r, "LIST", active);
        // ---- Key binding list and search.
        let _ = weak.update_in(cx, |s, w, cx| {
            s.panels.show_settings = true;
            if !s.keymap_panel.open {
                s.toggle_keymap_panel(w, cx);
            }
        });
        pause(cx, 300).await;
        let queries = ["コメント", "", "cmd", "行", "f7", "保存", "tab", ""];
        let mut shown = Vec::new();
        for i in 0..24 {
            let q = queries[i % queries.len()].to_owned();
            if let Some((_, sh)) = measure(&weak, cx, move |s, _, cx| {
                if let Some(input) = s.keymap_panel.search.clone() {
                    input.update(cx, |inp, cx| inp.set_text(&q, cx));
                }
                cx.notify();
            })
            .await
                && i >= 4
            {
                shown.extend(sh);
            }
        }
        let (b, dp, _) = fmt("display", shown);
        r.check("PERF_KEYMAP_LIST_SEARCH", dp < 50.0, format!("{b} (limit p95 50)"));
        let _ = weak.update_in(cx, |s, w, cx| {
            s.toggle_keymap_panel(w, cx);
            s.panels.show_settings = false;
            cx.notify();
        });
        pause(cx, 300).await;

        let active = cx.update(|w, _| w.is_window_active()).ok();
        window_state(&mut r, "TYPE", active);
        // ---- Ordinary typing (display) and the edit model with the exact capacity check.
        let at = weak.update_in(cx, |s, _, cx| line_start(s, cx, 10)).unwrap_or(0);
        let mut shown = Vec::new();
        for i in 0..35 {
            let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![Selection::caret(BytePos(at))]));
            if let Some((_, sh)) = measure(&weak, cx, |s, w, cx| {
                s.editor.update(cx, |ed, cx| ed.replace_text_in_range(None, "x", w, cx));
            })
            .await
                && i >= 5
            {
                shown.extend(sh);
            }
            let _ = key(&weak, cx, "cmd-z").await;
        }
        let (b, dp, dx) = fmt("display", shown);
        r.check("PERF_TYPE_SMALL", dp < 50.0 && dx < 100.0, format!("doc=small.rs {b} (limits: p95 50, max 100)"));
        let model: Vec<f64> = weak
            .update_in(cx, |s, _, cx| (0..1000).map(|_| model_insert_ms(s, cx, at)).collect())
            .unwrap_or_default();
        let (a, mp, _) = fmt("model", model);
        r.check("PERF_MODEL_APPLY_SMALL", mp < 5.0, format!("doc=small.rs {a} (limit p95 5)"));

        // ---- Paste (about 2 KiB, 40 lines) and Replace All.
        let clip: String = (0..40).map(|i| format!("    let pasted_{i} = {i};\n")).collect();
        let mut shown = Vec::new();
        let mut pasted = 0usize;
        for i in 0..25 {
            let c = clip.clone();
            let _ = weak.update_in(cx, |s, _, cx| {
                crate::native::clipboard::write(cx, gpui::ClipboardItem::new_string(c));
                select(s, cx, vec![Selection::caret(BytePos(at))]);
            });
            let rev0 = weak
                .update_in(cx, |s, _, cx| {
                    let ed = s.editor.read(cx);
                    ed.app.view_state(ed.view).map(|st| st.revision).ok()
                })
                .ok()
                .flatten();
            if let Some((_, sh)) = key(&weak, cx, "cmd-v").await
                && i >= 5
            {
                shown.extend(sh);
            }
            let changed = weak
                .update_in(cx, |s, _, cx| {
                    let ed = s.editor.read(cx);
                    ed.app.view_state(ed.view).map(|st| st.revision).ok() != rev0
                })
                .unwrap_or(false);
            if changed {
                pasted += 1;
            }
            let _ = key(&weak, cx, "cmd-z").await;
        }
        let (b, dp, dx) = fmt("display", shown);
        r.check("PERF_PASTE_SMALL", pasted == 25 && dp < 50.0 && dx < 100.0, format!("doc=small.rs pasted={pasted}/25 {b} (limits: p95 50, max 100)"));
        let (mut stall, mut shown) = (Vec::new(), Vec::new());
        for i in 0..13 {
            if let Some((st, sh)) = measure(&weak, cx, |s, _, cx| {
                s.editor.update(cx, |ed, _| {
                    let view = ed.view;
                    let _ = ed.app.dispatch(
                        view,
                        CommandId::ReplaceAll,
                        CommandArgs::Replace {
                            pattern: "fn".into(),
                            replacement: "FN".into(),
                            options: momiji_core::SearchOptions::default(),
                        },
                    );
                });
            })
            .await
                && i >= 3
            {
                stall.push(st);
                shown.extend(sh);
            }
            let _ = key(&weak, cx, "cmd-z").await;
        }
        let (a, _, sx) = fmt("stall", stall);
        let (b, dp, _) = fmt("display", shown);
        r.check("PERF_REPLACE_ALL_SMALL", sx < 100.0 && dp < 50.0, format!("doc=small.rs {a} {b} (limits: stall max 100, display p95 50)"));
        close_all(&weak, cx).await;

        // ---- 32 MiB document: edit model, then a 33 MiB paste refused (time; RSS by markers).
        if open(&weak, cx, &fixtures.join("big.txt")).await {
            pause(cx, 1500).await;
            let (len, lines) = weak
                .update_in(cx, |s, _, cx| {
                    let ed = s.editor.read(cx);
                    ed.app.snapshot(ed.view).map_or((0, 0), |x| (x.byte_len(), x.line_count()))
                })
                .unwrap_or((0, 0));
            r.info("DOC_big_txt", format!("bytes={len} lines={lines}"));
            let at = weak.update_in(cx, |s, _, cx| line_start(s, cx, 200_000)).unwrap_or(0);
            let model: Vec<f64> = weak
                .update_in(cx, |s, _, cx| (0..300).map(|_| model_insert_ms(s, cx, at)).collect())
                .unwrap_or_default();
            let (a, mp, _) = fmt("model", model);
            r.check("PERF_MODEL_APPLY_32MIB", mp < 5.0, format!("doc=big.txt {a} (limit p95 5)"));
            mark("phase-refuse-start");
            pause(cx, 3000).await;
            let huge = "x".repeat(33 * 1024 * 1024);
            let _ = weak.update_in(cx, |s, _, cx| {
                crate::native::clipboard::write(cx, gpui::ClipboardItem::new_string(huge));
                select(s, cx, vec![Selection::caret(BytePos(at))]);
            });
            pause(cx, 300).await;
            let rev0 = weak
                .update_in(cx, |s, _, cx| {
                    let ed = s.editor.read(cx);
                    ed.app.view_state(ed.view).map(|st| st.revision).ok()
                })
                .ok()
                .flatten();
            let t = key(&weak, cx, "cmd-v").await;
            let (unchanged, note) = weak
                .update_in(cx, |s, _, cx| {
                    let ed = s.editor.read(cx);
                    (
                        ed.app.view_state(ed.view).map(|st| st.revision).ok() == rev0,
                        // An editor action's refusal is shown in the status bar.
                        ed.last_error
                            .as_ref()
                            .map(|e| super::files::describe_error(e, Language::Japanese).to_owned())
                            .unwrap_or_default(),
                    )
                })
                .unwrap_or_default();
            let _ = weak.update_in(cx, |_, _, cx| crate::native::clipboard::write(cx, gpui::ClipboardItem::new_string(String::new())));
            mark("phase-refuse-done");
            r.check(
                "PERF_REFUSE_HUGE_PASTE_32MIB",
                unchanged && note.contains("元に戻せなく"),
                format!(
                    "doc=big.txt paste_bytes={} stall_ms={:.2} display_ms={:?} unchanged={unchanged} notice={note:?} (reported; RSS before/after by the sampler)",
                    33 * 1024 * 1024,
                    t.map_or(f64::NAN, |x| x.0),
                    t.and_then(|x| x.1)
                ),
            );
            pause(cx, 8000).await;
            mark("phase-refuse-settled");
            close_all(&weak, cx).await;
        } else {
            r.check("PERF_OPEN_big", false, "not opened".into());
        }

        let active = cx.update(|w, _| w.is_window_active()).ok();
        window_state(&mut r, "TABS", active);
        // ---- 55 tabs in a 550 pt wide window: tab switching.
        let original = cx.update(|w, _| w.bounds().size).ok();
        let _ = cx.update(|w, _| w.resize(size(px(550.), px(600.))));
        for i in 0..55 {
            let _ = weak.update_in(cx, |s, w, cx| {
                s.new_tab(w, cx);
                s.editor.update(cx, |ed, cx| {
                    ed.replace_text_in_range(None, &format!("タブ {i} の文書\n"), w, cx)
                });
            });
        }
        pause(cx, 1000).await;
        let mut shown = Vec::new();
        for i in 0..65 {
            if let Some((_, sh)) = key(&weak, cx, if i % 7 == 6 { "ctrl-shift-tab" } else { "ctrl-tab" }).await
                && i >= 5
            {
                shown.extend(sh);
            }
        }
        let tabs = weak.update_in(cx, |s, _, _| s.tabs.len()).unwrap_or(0);
        let strip = weak.update_in(cx, |s, _, _| f32::from(s.tabs_scroll.bounds().size.width)).unwrap_or(0.0);
        let (b, dp, _) = fmt("display", shown);
        r.check("PERF_TAB_SWITCH_55_NARROW_550", dp < 50.0 && strip >= 100.0, format!("tabs={tabs} tab_strip_px={strip:.0} {b} (limit p95 50)"));
        if let Some(sz) = original {
            let _ = cx.update(|w, _| w.resize(sz));
        }
        close_all(&weak, cx).await;
        mark("phase-end");
        pause(cx, 3000).await;

        let mut report = r.lines.join("\n");
        report.push_str(&format!("\nP8_8_5_PERF_STATUS={}\n", if r.pass { "PASS" } else { "FAIL" }));
        super::harness::finish(&weak, cx, &state_path, &report, r.pass);
    })
    .detach();
}
