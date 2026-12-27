// SPDX-License-Identifier: Apache-2.0

//! Phase 8-8-4 performance measurement (`#[cfg(feature = "gui-test")]` ONLY).
//!
//! `--p8-8-4-perf <dir>`: the Phase 8-8-4 editing operations on the production paths
//! (`Window::dispatch_action` / the real keymap). `dir` holds `small.rs` (a few thousand lines),
//! `mid.rs` (about 1 MiB), `big.txt` (32 MiB) and `many/` (documents opened together for the
//! tab-switch and close-memory measurement).
//!
//! Every editing command runs synchronously on the GUI thread, before the next frame. The
//! display time (from the dispatch to the first painted frame after it) therefore bounds the GUI
//! stall of the operation from above (total time <= display time); `stall_*` is only the time
//! of the dispatch call itself, which for an action is the queueing, not the work. Each sample is followed by an Undo that is
//! not counted (the Undo / Redo of a whole-document operation are measured separately).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gpui::{AsyncWindowContext, Context, EntityInputHandler, Keystroke, WeakEntity, Window};
use momiji_core::{BytePos, Column, LineIndex, Rectangle, Selection};

use super::Shell;
use super::a6_harness::wait_for;
use super::tab_ops::{self, CloseSet};
use crate::settings::Language;
use crate::{CommandArgs, CommandId, ViewId};

struct Report {
    lines: Vec<String>,
    pass: bool,
    state_path: PathBuf,
}

impl Report {
    fn check(&mut self, id: &str, ok: bool, detail: String) {
        self.pass &= ok;
        self.lines.push(format!(
            "P8_8_4_{id}={} {detail}",
            if ok { "PASS" } else { "FAIL" }
        ));
        let partial = self.state_path.with_file_name("fixture.partial");
        let _ = std::fs::write(partial, self.lines.join("\n"));
    }
    fn info(&mut self, id: &str, detail: String) {
        self.lines.push(format!("P8_8_4_{id}=INFO {detail}"));
        let partial = self.state_path.with_file_name("fixture.partial");
        let _ = std::fs::write(partial, self.lines.join("\n"));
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

async fn pause(cx: &mut AsyncWindowContext, ms: u64) {
    cx.background_executor()
        .timer(Duration::from_millis(ms))
        .await;
}

fn doc_len(s: &Shell, cx: &Context<Shell>) -> usize {
    let ed = s.editor.read(cx);
    ed.app.snapshot(ed.view).map_or(0, |snap| snap.byte_len())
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

fn select(s: &mut Shell, cx: &mut Context<Shell>, sels: Vec<Selection>) {
    s.editor.update(cx, |ed, _| {
        let view = ed.view;
        let _ = ed
            .app
            .dispatch(view, CommandId::SetSelection, CommandArgs::Selections(sels));
    });
}

#[derive(Clone, Copy)]
enum Setup {
    /// Caret at the start of line 10 (an indented line in the fixtures).
    CaretLine,
    /// Caret at the end of line 10.
    CaretLineEnd,
    /// The whole document selected.
    All,
    /// No selection: the command takes the whole document.
    WholeByRule,
    /// One caret at the start of each of the first 1000 lines.
    Carets1000,
    /// A rectangle over the first 1000 lines, column 0..0.
    Rect1000,
}

fn setup(s: &mut Shell, cx: &mut Context<Shell>, how: Setup) {
    s.editor.update(cx, |ed, _| ed.set_rectangle_for_test(None));
    match how {
        Setup::CaretLine => {
            let p = line_start(s, cx, 10);
            select(s, cx, vec![Selection::caret(BytePos(p))]);
        }
        Setup::CaretLineEnd => {
            let p = line_start(s, cx, 11).saturating_sub(1);
            select(s, cx, vec![Selection::caret(BytePos(p))]);
        }
        Setup::All => {
            let len = doc_len(s, cx);
            select(
                s,
                cx,
                vec![Selection {
                    anchor: BytePos(0),
                    head: BytePos(len),
                }],
            );
        }
        Setup::WholeByRule => select(s, cx, vec![Selection::caret(BytePos(0))]),
        Setup::Carets1000 => {
            let sels = (0..1000)
                .map(|l| Selection::caret(BytePos(line_start(s, cx, l))))
                .collect();
            select(s, cx, sels);
        }
        Setup::Rect1000 => {
            select(s, cx, vec![Selection::caret(BytePos(0))]);
            s.editor.update(cx, |ed, _| {
                ed.set_rectangle_for_test(Some(Rectangle {
                    rows: LineIndex(0)..LineIndex(999),
                    columns: Column(0)..Column(0),
                }))
            });
        }
    }
}

enum Op {
    Action(fn() -> Box<dyn gpui::Action>),
    Key(&'static str),
    Type(&'static str),
}

fn focus(s: &mut Shell, w: &mut Window, cx: &mut Context<Shell>) {
    let f = s.editor.read(cx).focus.clone();
    w.focus(&f);
}

/// Runs `op` once: returns (stall ms, display ms, changed).
async fn run_op(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    op: &Op,
) -> Option<(f64, Option<f64>, bool)> {
    let (rev0, p0) = weak
        .update_in(cx, |s, w, cx| {
            focus(s, w, cx);
            let ed = s.editor.read(cx);
            let rev = ed.app.view_state(ed.view).map(|st| st.revision).ok();
            (rev, ed.paint_probe.0)
        })
        .ok()?;
    let t0 = Instant::now();
    let stall = match op {
        Op::Action(make) => {
            let a = make();
            cx.update(|w, app| {
                let t = Instant::now();
                w.dispatch_action(a, app);
                t.elapsed()
            })
            .ok()?
        }
        Op::Key(k) => {
            let ks = Keystroke::parse(k).ok()?;
            cx.update(|w, app| {
                let t = Instant::now();
                w.dispatch_keystroke(ks, app);
                t.elapsed()
            })
            .ok()?
        }
        Op::Type(text) => weak
            .update_in(cx, |s, w, cx| {
                let t = Instant::now();
                s.editor
                    .update(cx, |ed, cx| ed.replace_text_in_range(None, text, w, cx));
                t.elapsed()
            })
            .ok()?,
    };
    let mut shown = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let p = weak
            .update_in(cx, |s, _, cx| {
                let p = s.editor.read(cx).paint_probe;
                if p.0 <= p0 {
                    s.editor.update(cx, |_, cx| cx.notify());
                }
                p
            })
            .ok();
        if let Some(p) = p
            && p.0 > p0
        {
            shown = p.1;
            break;
        }
        cx.background_executor()
            .timer(Duration::from_millis(1))
            .await;
    }
    // Phase 8-8-6: on a large document the whole-document commands now run in the background;
    // the measurement waits for the result so that "changed" and the following Undo refer to
    // the finished edit (the stall is still the synchronous part on the GUI thread).
    let deadline = Instant::now() + Duration::from_secs(300);
    while Instant::now() < deadline
        && weak
            .update_in(cx, |s, _, cx| s.editor.read(cx).bulk_running())
            .unwrap_or(false)
    {
        cx.background_executor()
            .timer(Duration::from_millis(5))
            .await;
    }
    let changed = weak
        .update_in(cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            ed.app.view_state(ed.view).map(|st| st.revision).ok() != rev0
        })
        .unwrap_or(false);
    Some((
        stall.as_secs_f64() * 1000.0,
        shown.map(|t1| t1.saturating_duration_since(t0).as_secs_f64() * 1000.0),
        changed,
    ))
}

async fn undo(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) -> Option<f64> {
    run_op(weak, cx, &Op::Key("cmd-z")).await.map(|x| x.0)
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

pub(super) fn run_perf(
    state_path: PathBuf,
    fixtures: PathBuf,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    cx.spawn_in(window, async move |weak, cx| {
        let mut r = Report {
            lines: Vec::new(),
            pass: true,
            state_path: state_path.clone(),
        };
        let _ = weak.update_in(cx, |s, w, cx| {
            s.language = Language::Japanese;
            s.panels.auto_indent = true;
            s.apply_style(w, cx);
        });
        type Case = (&'static str, Setup, Op);
        let ops: Vec<Case> = vec![
            ("duplicate_line", Setup::CaretLine, Op::Action(|| Box::new(super::DuplicateLines))),
            ("move_line_down", Setup::CaretLine, Op::Action(|| Box::new(super::MoveLinesDown))),
            ("delete_line", Setup::CaretLine, Op::Action(|| Box::new(super::DeleteLines))),
            ("join_line", Setup::CaretLine, Op::Action(|| Box::new(super::JoinLines))),
            ("auto_indent_enter", Setup::CaretLineEnd, Op::Key("enter")),
            ("overwrite_type", Setup::CaretLine, Op::Type("x")),
            ("indent_all", Setup::All, Op::Action(|| Box::new(super::IndentLines))),
            ("unindent_all", Setup::All, Op::Action(|| Box::new(super::UnindentLines))),
            ("comment_all", Setup::All, Op::Action(|| Box::new(super::ToggleLineComment))),
            ("upper_all", Setup::All, Op::Action(|| Box::new(super::ToUpper))),
            ("kana_half_all", Setup::All, Op::Action(|| Box::new(super::KanaToHalfwidth))),
            ("fullwidth_all", Setup::All, Op::Action(|| Box::new(super::ToFullwidth))),
            ("trim_trailing_doc", Setup::WholeByRule, Op::Action(|| Box::new(super::TrimTrailing))),
            ("remove_empty_doc", Setup::WholeByRule, Op::Action(|| Box::new(super::RemoveEmptyLines))),
            ("sort_doc", Setup::WholeByRule, Op::Action(|| Box::new(super::SortLinesAsc))),
            ("dedup_doc", Setup::WholeByRule, Op::Action(|| Box::new(super::DeduplicateLines))),
            ("multi_caret_type_1000", Setup::Carets1000, Op::Type("x")),
            ("rectangle_type_1000", Setup::Rect1000, Op::Type("x")),
            ("rectangle_tab_1000", Setup::Rect1000, Op::Key("tab")),
        ];
        let docs = [("small.rs", 20usize, 3usize), ("mid.rs", 5, 1), ("big.txt", 2, 0)];
        for (name, samples, warmup) in docs {
            let path = fixtures.join(name);
            if !open(&weak, cx, &path).await {
                r.check(&format!("PERF_OPEN_{name}"), false, "not opened".into());
                continue;
            }
            let (len, lines) = weak
                .update_in(cx, |s, _, cx| {
                    let ed = s.editor.read(cx);
                    let snap = ed.app.snapshot(ed.view).ok();
                    (
                        snap.as_ref().map_or(0, |x| x.byte_len()),
                        snap.as_ref().map_or(0, |x| x.line_count()),
                    )
                })
                .unwrap_or((0, 0));
            r.info(&format!("DOC_{name}"), format!("bytes={len} lines={lines}"));
            pause(cx, 500).await;
            for (op_name, how, op) in &ops {
                let overwrite = *op_name == "overwrite_type";
                if overwrite {
                    let _ = weak.update_in(cx, |s, _, cx| {
                        s.editor.update(cx, |ed, cx| ed.set_overwrite(true, cx))
                    });
                }
                let mut stalls = Vec::new();
                let mut shows = Vec::new();
                let mut undos = Vec::new();
                let mut unchanged = 0usize;
                for i in 0..(warmup + samples) {
                    let _ = weak.update_in(cx, |s, _, cx| setup(s, cx, *how));
                    let Some((stall, shown, changed)) = run_op(&weak, cx, op).await else {
                        break;
                    };
                    if !changed {
                        unchanged += 1;
                    }
                    let u = if changed { undo(&weak, cx).await } else { None };
                    if i >= warmup {
                        stalls.push(stall);
                        if let Some(d) = shown {
                            shows.push(d);
                        }
                        if let Some(u) = u {
                            undos.push(u);
                        }
                    }
                }
                if overwrite {
                    let _ = weak.update_in(cx, |s, _, cx| {
                        s.editor.update(cx, |ed, cx| ed.set_overwrite(false, cx))
                    });
                }
                let n = stalls.len();
                let (sm, sp, sx) = stats(stalls);
                let (dm, dp, dx) = stats(shows.clone());
                let (um, up, ux) = stats(undos);
                let detail = format!(
                    "doc={name} samples={n} unchanged={unchanged} stall_median_ms={sm:.2} stall_p95_ms={sp:.2} stall_max_ms={sx:.2} display_median_ms={dm:.2} display_p95_ms={dp:.2} display_max_ms={dx:.2} display_samples={} undo_median_ms={um:.2} undo_p95_ms={up:.2} undo_max_ms={ux:.2}",
                    shows.len()
                );
                // The small document carries the contract: GUI response 100 ms, foreground
                // display p95 50 ms. The large documents are reported (whole-document
                // operations on 1 MiB / 32 MiB are the boundary of the synchronous design).
                if name == "small.rs" {
                    r.check(
                        &format!("PERF_{op_name}"),
                        n > 0 && dx < 100.0 && dp < 50.0,
                        detail,
                    );
                } else {
                    r.info(&format!("PERF_{op_name}_{}", name.replace('.', "_")), detail);
                }
            }
            // Undo / redo of one whole-document operation (sort).
            let _ = weak.update_in(cx, |s, _, cx| setup(s, cx, Setup::WholeByRule));
            let _ = run_op(&weak, cx, &Op::Action(|| Box::new(super::SortLinesAsc))).await;
            let u = run_op(&weak, cx, &Op::Key("cmd-z")).await;
            let rd = run_op(&weak, cx, &Op::Key("cmd-shift-z")).await;
            let _ = undo(&weak, cx).await;
            r.info(
                &format!("PERF_UNDO_REDO_SORT_{}", name.replace('.', "_")),
                format!(
                    "undo_stall_ms={:.2} undo_display_ms={:?} redo_stall_ms={:.2} redo_display_ms={:?}",
                    u.map_or(f64::NAN, |x| x.0),
                    u.and_then(|x| x.1),
                    rd.map_or(f64::NAN, |x| x.0),
                    rd.and_then(|x| x.1)
                ),
            );
            // Leave the document unchanged.
            tab_ops::set_close_prompt_answer(Some(1));
            let _ = weak.update_in(cx, |s, w, cx| {
                let i = s.active;
                s.close_tab(i, w, cx);
            });
            pause(cx, 300).await;
            tab_ops::set_close_prompt_answer(None);
        }

        // ---- Many documents: tab switch display, then close all and let the memory settle.
        let many = fixtures.join("many");
        let mut paths: Vec<PathBuf> = std::fs::read_dir(&many)
            .map(|d| d.filter_map(|e| e.ok()).map(|e| e.path()).collect())
            .unwrap_or_default();
        paths.sort();
        let _ = std::fs::write(state_path.with_file_name("phase-many-start"), "1");
        for p in &paths {
            let _ = open(&weak, cx, p).await;
        }
        let _ = open(&weak, cx, &fixtures.join("big.txt")).await;
        let count = weak.update_in(cx, |s, _, _| s.tabs.len()).unwrap_or(0);
        let _ = std::fs::write(state_path.with_file_name("phase-many-open"), "1");
        pause(cx, 3000).await;
        let mut sw = Vec::new();
        for i in 0..65 {
            let Some((_, shown, _)) = run_op(
                &weak,
                cx,
                &Op::Key(if i % 7 == 6 { "ctrl-shift-tab" } else { "ctrl-tab" }),
            )
            .await
            else {
                break;
            };
            if i >= 5
                && let Some(d) = shown
            {
                sw.push(d);
            }
        }
        let got = sw.len();
        let (m, p95, mx) = stats(sw);
        r.check(
            "PERF_TAB_SWITCH_MANY",
            got >= 54 && p95 < 50.0,
            format!("tabs={count} samples={got} median_ms={m:.2} p95_ms={p95:.2} max_ms={mx:.2} (limit p95 50)"),
        );
        tab_ops::set_close_prompt_answer(Some(1));
        let _ = weak.update_in(cx, |s, w, cx| {
            if let Some(id) = s.tabs.first().map(|t| t.id) {
                s.close_tab_set(id, CloseSet::All, w, cx);
            }
        });
        pause(cx, 500).await;
        tab_ops::set_close_prompt_answer(None);
        let left = weak.update_in(cx, |s, _, _| s.tabs.len()).unwrap_or(0);
        let _ = std::fs::write(state_path.with_file_name("phase-many-closed"), "1");
        r.info("MANY_CLOSED", format!("opened_tabs={count} tabs_after_close={left}"));
        // The sampler reads the settled RSS during this pause.
        pause(cx, 8000).await;

        let mut report = r.lines.join("\n");
        report.push_str(&format!(
            "\nP8_8_4_PERF_STATUS={}\n",
            if r.pass { "PASS" } else { "FAIL" }
        ));
        super::harness::finish(&weak, cx, &state_path, &report, r.pass);
        let _ = ViewId(0);
    })
    .detach();
}
