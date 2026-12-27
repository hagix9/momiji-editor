// SPDX-License-Identifier: Apache-2.0

//! Phase 8-8-6 performance measurement (`#[cfg(feature = "gui-test")]` ONLY).
//!
//! `--p8-8-6-perf <dir>`: the background bulk edit and the multiple-cursor commands on the
//! production paths. `dir` holds `small.rs`, `mid.rs` (1 MiB), `big.txt` (32 MiB),
//! `u64.txt` (64 MiB UTF-8), `sjis64.txt` (64 MiB Shift_JIS), `cp932_64.txt` (64 MiB CP932),
//! `longlines.txt` (100 KiB lines) and `matches.txt` (many matches).
//!
//! For each bulk edit: the synchronous start on the GUI thread ("start"), the longest gap of
//! the GUI thread while the job runs ("gap", from a 16 ms ticker), the background preparation
//! ("prepare"), the commit on the GUI thread ("commit"), the first painted frame after the
//! result ("display") and the whole edit ("total"). Cancellation: the time from the request to
//! the end of the job. RSS is read by the sampler at the `phase-*` markers.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gpui::{AsyncWindowContext, Context, EntityInputHandler, WeakEntity, Window};
use momiji_core::{BytePos, LineIndex, Selection};

use super::Shell;
use super::a6_harness::wait_for;
use super::editor::EditorAction;
use super::tab_ops::{self, CloseSet};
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
            "P8_8_6_{id}={} {detail}",
            if ok { "PASS" } else { "FAIL" }
        ));
        self.flush();
    }
    fn info(&mut self, id: &str, detail: String) {
        self.lines.push(format!("P8_8_6_{id}=INFO {detail}"));
        self.flush();
    }
    fn flush(&self) {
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

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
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

fn doc_len(s: &Shell, cx: &Context<Shell>) -> usize {
    let ed = s.editor.read(cx);
    ed.app.snapshot(ed.view).map_or(0, |snap| snap.byte_len())
}

fn revision(s: &Shell, cx: &Context<Shell>) -> Option<momiji_core::Revision> {
    let ed = s.editor.read(cx);
    ed.app.view_state(ed.view).ok().map(|st| st.revision)
}

fn line_starts(s: &Shell, cx: &Context<Shell>, count: usize) -> Vec<Selection> {
    let ed = s.editor.read(cx);
    let Ok(snap) = ed.app.snapshot(ed.view) else {
        return Vec::new();
    };
    let lines = snap.line_count().max(1);
    let step = (lines / count.max(1)).max(1);
    (0..count)
        .filter_map(|i| {
            let line = (i * step).min(lines - 1);
            snap.line_range(LineIndex(line), false)
                .ok()
                .map(|r| Selection::caret(r.start))
        })
        .collect()
}

fn focus(s: &mut Shell, w: &mut Window, cx: &mut Context<Shell>) {
    let f = s.editor.read(cx).focus.clone();
    w.focus(&f);
}

fn mark(state_path: &Path, name: &str) {
    let _ = std::fs::write(state_path.with_file_name(name), "1");
}

/// Waits for the first frame painted after `p0`.
async fn next_paint(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    p0: u64,
) -> Option<Instant> {
    let deadline = Instant::now() + Duration::from_secs(10);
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
    pause(cx, 800).await;
    tab_ops::set_close_prompt_answer(None);
}

#[derive(Clone, Copy)]
enum Bulk {
    IndentAll,
    /// The first 20,000 lines: an edit that fits the undo limit on the large documents, so
    /// the applied path (prepare and commit) is measured there too.
    IndentHead,
    UpperAll,
    TrimTrailingDoc,
    ReplaceAll(&'static str, &'static str),
    /// Phase 8-8-6-R1: ⌘Z / ⇧⌘Z as the user presses them (a large step goes to the
    /// background, a small one is applied at once).
    Undo,
    Redo,
}

impl Bulk {
    fn name(self) -> &'static str {
        match self {
            Self::IndentAll => "indent_all",
            Self::IndentHead => "indent_head_20k",
            Self::UpperAll => "upper_all",
            Self::TrimTrailingDoc => "trim_trailing_no_change",
            Self::ReplaceAll(..) => "replace_all_panel",
            Self::Undo => "undo",
            Self::Redo => "redo",
        }
    }
}

fn start(s: &mut Shell, w: &mut Window, cx: &mut Context<Shell>, op: Bulk) {
    focus(s, w, cx);
    let len = doc_len(s, cx);
    match op {
        Bulk::IndentAll => {
            select(
                s,
                cx,
                vec![Selection {
                    anchor: BytePos(0),
                    head: BytePos(len),
                }],
            );
            let args = s.indent_args();
            s.run_edit_command(CommandId::Indent, args, w, cx);
        }
        Bulk::IndentHead => {
            let end = {
                let ed = s.editor.read(cx);
                ed.app.snapshot(ed.view).ok().and_then(|snap| {
                    let line = 20_000.min(snap.line_count().saturating_sub(1));
                    snap.line_range(LineIndex(line), false)
                        .ok()
                        .map(|r| r.start)
                })
            }
            .unwrap_or(BytePos(len));
            select(
                s,
                cx,
                vec![Selection {
                    anchor: BytePos(0),
                    head: end,
                }],
            );
            let args = s.indent_args();
            s.run_edit_command(CommandId::Indent, args, w, cx);
        }
        Bulk::UpperAll => {
            select(
                s,
                cx,
                vec![Selection {
                    anchor: BytePos(0),
                    head: BytePos(len),
                }],
            );
            s.run_edit_command(CommandId::TransformUppercase, CommandArgs::None, w, cx);
        }
        Bulk::TrimTrailingDoc => {
            select(s, cx, vec![Selection::caret(BytePos(0))]);
            s.run_scoped_edit_command(CommandId::TrimTrailing, CommandArgs::None, ("", ""), w, cx);
        }
        Bulk::Undo => s.route(EditorAction::Undo, w, cx),
        Bulk::Redo => s.route(EditorAction::Redo, w, cx),
        Bulk::ReplaceAll(find, replace) => {
            s.panels.find_input.update(cx, |i, cx| i.set_text(find, cx));
            s.panels
                .replace_input
                .update(cx, |i, cx| i.set_text(replace, cx));
            s.do_replace_all(w, cx);
        }
    }
}

fn running(s: &Shell, cx: &Context<Shell>) -> bool {
    s.editor.read(cx).bulk_running() || s.panels.replace_coord.is_running()
}

struct Sample {
    start: f64,
    gap: f64,
    prepare: Option<f64>,
    commit: Option<f64>,
    display: Option<f64>,
    total: f64,
    changed: bool,
    notice: String,
}

/// Runs one bulk edit and measures it; the GUI thread gap is the longest time between two
/// ticks of a 16 ms timer (less the 16 ms).
async fn run_bulk(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    op: Bulk,
) -> Option<Sample> {
    let rev0 = weak
        .update_in(cx, |s, _, cx| {
            s.editor.update(cx, |ed, _| ed.multi.last_bulk_stats = None);
            revision(s, cx)
        })
        .ok()?;
    let t0 = Instant::now();
    let start_ms = weak
        .update_in(cx, |s, w, cx| {
            let t = Instant::now();
            start(s, w, cx, op);
            ms(t.elapsed())
        })
        .ok()?;
    let mut gap: f64 = 0.0;
    let mut last = Instant::now();
    let deadline = Instant::now() + Duration::from_secs(600);
    let p_done = loop {
        cx.background_executor()
            .timer(Duration::from_millis(16))
            .await;
        let now = Instant::now();
        gap = gap.max(ms(now - last) - 16.0);
        last = now;
        let (still, probe) = weak
            .update_in(cx, |s, _, cx| {
                (running(s, cx), s.editor.read(cx).paint_probe.0)
            })
            .ok()?;
        if !still {
            break probe;
        }
        if now > deadline {
            return None;
        }
    };
    let done_at = Instant::now();
    let shown = next_paint(weak, cx, p_done).await;
    let total = ms(done_at - t0);
    let (stats, changed, notice) = weak
        .update_in(cx, |s, _, cx| {
            (
                s.editor.read(cx).multi.last_bulk_stats,
                revision(s, cx) != rev0,
                s.notice.as_ref().map(|n| n.to_string()).unwrap_or_default(),
            )
        })
        .ok()?;
    Some(Sample {
        start: start_ms,
        gap,
        prepare: stats.map(|st| st.prepare_micros as f64 / 1000.0),
        commit: stats.map(|st| st.commit_micros as f64 / 1000.0),
        display: shown.map(|t| ms(t.saturating_duration_since(done_at))),
        total,
        changed,
        notice,
    })
}

async fn undo(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) -> f64 {
    weak.update_in(cx, |s, _, cx| {
        let t = Instant::now();
        s.editor.update(cx, |ed, _| {
            let view = ed.view;
            let _ = ed.app.dispatch(view, CommandId::Undo, CommandArgs::None);
        });
        ms(t.elapsed())
    })
    .unwrap_or(f64::NAN)
}

fn fmt_opt(values: &[Option<f64>]) -> String {
    let v: Vec<f64> = values.iter().flatten().copied().collect();
    let (m, p, x) = stats(v);
    format!("median={m:.2} p95={p:.2} max={x:.2}")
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
            s.apply_style(w, cx);
        });
        let active = cx.update(|w, _| w.is_window_active()).ok();
        r.info("WINDOW_START", format!("active={active:?}"));
        mark(&state_path, "phase-start");

        // ---- Bulk edits per document.
        let docs: [(&str, usize, &[Bulk]); 8] = [
            ("small.rs", 5, &[Bulk::IndentAll, Bulk::UpperAll]),
            ("mid.rs", 5, &[Bulk::IndentAll, Bulk::UpperAll, Bulk::TrimTrailingDoc]),
            ("matches.txt", 3, &[Bulk::ReplaceAll("foo", "FOO")]),
            ("longlines.txt", 3, &[Bulk::IndentAll, Bulk::UpperAll]),
            ("big.txt", 2, &[Bulk::IndentHead, Bulk::IndentAll, Bulk::UpperAll, Bulk::ReplaceAll("a", "A")]),
            ("u64.txt", 2, &[Bulk::IndentHead, Bulk::IndentAll, Bulk::UpperAll]),
            ("sjis64.txt", 2, &[Bulk::IndentHead, Bulk::IndentAll]),
            ("cp932_64.txt", 1, &[Bulk::IndentAll]),
        ];
        // `MOMIJI_P886_ONLY=<doc>` runs that document alone (a fresh process per document for
        // the memory contracts) and skips the later sections.
        let only = std::env::var("MOMIJI_P886_ONLY").ok();
        r.info("ONLY", format!("{only:?}"));
        for (name, samples, ops) in docs {
            if only.as_deref().is_some_and(|o| o != name) {
                continue;
            }
            let tag = name.replace('.', "_");
            let path = fixtures.join(name);
            if !open(&weak, cx, &path).await {
                r.check(&format!("OPEN_{tag}"), false, "not opened".into());
                continue;
            }
            let (len, lines) = weak
                .update_in(cx, |s, _, cx| {
                    let ed = s.editor.read(cx);
                    let snap = ed.app.snapshot(ed.view).ok();
                    (snap.as_ref().map_or(0, |x| x.byte_len()), snap.as_ref().map_or(0, |x| x.line_count()))
                })
                .unwrap_or_default();
            let file_bytes = std::fs::metadata(&path).map_or(0, |m| m.len());
            r.info(&format!("DOC_{tag}"), format!("file_bytes={file_bytes} text_bytes={len} lines={lines}"));
            pause(cx, 1500).await;
            mark(&state_path, &format!("phase-open-{tag}"));
            // `MOMIJI_P886_OP=<name>` (with `MOMIJI_P886_ONLY`): one operation, so a fresh
            // process measures the peak memory of that operation alone.
            let only_op = std::env::var("MOMIJI_P886_OP").ok();
            for op in ops.iter().copied() {
                if only_op.as_deref().is_some_and(|o| o != op.name()) {
                    continue;
                }
                let mut all = Vec::new();
                let mut undos: Vec<f64> = Vec::new();
                let mut replays: Vec<(Bulk, Sample)> = Vec::new();
                for _ in 0..samples {
                    let Some(sample) = run_bulk(&weak, cx, op).await else {
                        r.check(&format!("BULK_{}_{tag}", op.name()), false, "did not finish".into());
                        break;
                    };
                    mark(&state_path, &format!("phase-bulk-{}-{tag}", op.name()));
                    if sample.changed {
                        // R1: undo, redo and undo again through the keys, each measured
                        // like a bulk edit (start, GUI gaps, commit).
                        for step in [Bulk::Undo, Bulk::Redo, Bulk::Undo] {
                            match run_bulk(&weak, cx, step).await {
                                Some(x) => {
                                    if matches!(step, Bulk::Undo) {
                                        undos.push(x.total);
                                    }
                                    replays.push((step, x));
                                }
                                None => r.check(&format!("REPLAY_{}_{}_{tag}", step.name(), op.name()), false, "did not finish".into()),
                            }
                        }
                    }
                    all.push(sample);
                    pause(cx, 300).await;
                }
                for step in [Bulk::Undo, Bulk::Redo] {
                    let xs: Vec<&Sample> = replays.iter().filter(|(k, _)| k.name() == step.name()).map(|(_, x)| x).collect();
                    if xs.is_empty() {
                        continue;
                    }
                    let starts: Vec<f64> = xs.iter().map(|x| x.start).collect();
                    let gaps: Vec<f64> = xs.iter().map(|x| x.gap).collect();
                    let commits: Vec<Option<f64>> = xs.iter().map(|x| x.commit).collect();
                    let max_start = starts.iter().copied().fold(0.0, f64::max);
                    let max_gap = gaps.iter().copied().fold(0.0, f64::max);
                    let max_commit = commits.iter().flatten().copied().fold(0.0, f64::max);
                    let all_changed = xs.iter().all(|x| x.changed);
                    r.check(
                        &format!("REPLAY_{}_{}_{tag}", step.name(), op.name()),
                        max_start < 100.0 && max_gap < 100.0 && max_commit < 100.0 && all_changed,
                        format!(
                            "doc={name} after={} samples={} changed_all={all_changed} start[{}] gui_gap[{}] prepare[{}] commit[{}] display[{}] total[{}] notice={:?}",
                            op.name(),
                            xs.len(),
                            fmt_opt(&starts.iter().map(|v| Some(*v)).collect::<Vec<_>>()),
                            fmt_opt(&gaps.iter().map(|v| Some(*v)).collect::<Vec<_>>()),
                            fmt_opt(&xs.iter().map(|x| x.prepare).collect::<Vec<_>>()),
                            fmt_opt(&commits),
                            fmt_opt(&xs.iter().map(|x| x.display).collect::<Vec<_>>()),
                            fmt_opt(&xs.iter().map(|x| Some(x.total)).collect::<Vec<_>>()),
                            xs.last().map(|x| x.notice.clone()).unwrap_or_default()
                        ),
                    );
                }
                if all.is_empty() {
                    continue;
                }
                let starts: Vec<f64> = all.iter().map(|x| x.start).collect();
                let gaps: Vec<f64> = all.iter().map(|x| x.gap).collect();
                let commits: Vec<Option<f64>> = all.iter().map(|x| x.commit).collect();
                let max_start = starts.iter().copied().fold(0.0, f64::max);
                let max_gap = gaps.iter().copied().fold(0.0, f64::max);
                let max_commit = commits.iter().flatten().copied().fold(0.0, f64::max);
                let displays: Vec<Option<f64>> = all.iter().map(|x| x.display).collect();
                let detail = format!(
                    "doc={name} samples={} changed={} start[{}] gui_gap[{}] prepare[{}] commit[{}] display[{}] total[{}] undo[{}] notice={:?}",
                    all.len(),
                    all.iter().filter(|x| x.changed).count(),
                    fmt_opt(&starts.iter().map(|v| Some(*v)).collect::<Vec<_>>()),
                    fmt_opt(&gaps.iter().map(|v| Some(*v)).collect::<Vec<_>>()),
                    fmt_opt(&all.iter().map(|x| x.prepare).collect::<Vec<_>>()),
                    fmt_opt(&commits),
                    fmt_opt(&displays),
                    fmt_opt(&all.iter().map(|x| Some(x.total)).collect::<Vec<_>>()),
                    fmt_opt(&undos.iter().map(|v| Some(*v)).collect::<Vec<_>>()),
                    all.last().map(|x| x.notice.clone()).unwrap_or_default()
                );
                // The GUI-return contract (100 ms) holds for the start, every gap while the
                // job runs and the commit. Undo of a whole-document edit is reported.
                r.check(
                    &format!("BULK_{}_{tag}", op.name()),
                    max_start < 100.0 && max_gap < 100.0 && max_commit < 100.0,
                    detail,
                );
            }
            // Cancellation latency on the large documents.
            if len >= 32 * 1024 * 1024 && std::env::var_os("MOMIJI_P886_OP").is_none() {
                let rev0 = weak.update_in(cx, |s, _, cx| revision(s, cx)).ok().flatten();
                let _ = weak.update_in(cx, |s, w, cx| start(s, w, cx, Bulk::IndentAll));
                pause(cx, 100).await;
                let t = Instant::now();
                let _ = weak.update_in(cx, |s, _, cx| s.cancel_bulk_edit(cx));
                let _ = wait_for(&weak, cx, |s, _, cx| (!running(s, cx)).then_some(())).await;
                let latency = ms(t.elapsed());
                let same = weak.update_in(cx, |s, _, cx| revision(s, cx)).ok().flatten() == rev0;
                r.info(
                    &format!("CANCEL_{tag}"),
                    format!("cancel_to_end_ms={latency:.1} document_unchanged={same} (cooperative: checked between steps and every 1024 items)"),
                );
                r.check(&format!("CANCEL_UNCHANGED_{tag}"), same, format!("cancel_to_end_ms={latency:.1}"));
            }
            let _ = weak.update_in(cx, |s, _, cx| {
                s.panels.find_input.update(cx, |i, cx| i.set_text("", cx));
                s.panels.replace_input.update(cx, |i, cx| i.set_text("", cx));
            });
            close_all(&weak, cx).await;
            pause(cx, 2000).await;
            mark(&state_path, &format!("phase-closed-{tag}"));
        }

        // ---- Repeated bulk edits: memory growth (RSS at each marker).
        if only.is_none() && open(&weak, cx, &fixtures.join("big.txt")).await {
            pause(cx, 1500).await;
            for i in 0..5 {
                let _ = run_bulk(&weak, cx, Bulk::IndentAll).await;
                let _ = undo(&weak, cx).await;
                pause(cx, 1500).await;
                mark(&state_path, &format!("phase-repeat-{i}"));
            }
            close_all(&weak, cx).await;
            pause(cx, 2000).await;
            mark(&state_path, "phase-repeat-closed");
        }

        // ---- Multiple cursors on mid.rs: 1, 10, 100, 1000, 9999 carets.
        if only.is_none() && open(&weak, cx, &fixtures.join("mid.rs")).await {
            pause(cx, 1000).await;
            for count in [1usize, 10, 100, 1000, 9_999] {
                let mut types = Vec::new();
                let mut displays = Vec::new();
                let mut pastes = Vec::new();
                let mut adds = Vec::new();
                for _ in 0..5 {
                    // Typing at every caret (synchronous) and its display.
                    let p0 = weak.update_in(cx, |s, w, cx| {
                        focus(s, w, cx);
                        let carets = line_starts(s, cx, count);
                        select(s, cx, carets);
                        s.editor.read(cx).paint_probe.0
                    }).unwrap_or(0);
                    let t0 = Instant::now();
                    let stall = weak
                        .update_in(cx, |s, w, cx| {
                            let t = Instant::now();
                            s.editor.update(cx, |ed, cx| ed.replace_text_in_range(None, "x", w, cx));
                            ms(t.elapsed())
                        })
                        .unwrap_or(f64::NAN);
                    let shown = next_paint(&weak, cx, p0).await;
                    types.push(stall);
                    displays.push(shown.map(|t| ms(t.saturating_duration_since(t0))));
                    let _ = undo(&weak, cx).await;
                    // Paste at every caret (background from 1000 carets).
                    let _ = weak.update_in(cx, |s, _, cx| {
                        let carets = line_starts(s, cx, count);
                        select(s, cx, carets);
                        crate::native::clipboard::write(cx, gpui::ClipboardItem::new_string("abc".into()));
                    });
                    let t0 = Instant::now();
                    let _ = weak.update_in(cx, |s, w, cx| s.route(EditorAction::Paste, w, cx));
                    let _ = wait_for(&weak, cx, |s, _, cx| (!running(s, cx)).then_some(())).await;
                    pastes.push(ms(t0.elapsed()));
                    let _ = undo(&weak, cx).await;
                    // Adding one more caret below with `count` carets.
                    let add = weak
                        .update_in(cx, |s, w, cx| {
                            let carets = line_starts(s, cx, count);
                            select(s, cx, carets);
                            let t = Instant::now();
                            s.run_cursor_command(super::CursorCommand::AddBelow, w, cx);
                            ms(t.elapsed())
                        })
                        .unwrap_or(f64::NAN);
                    adds.push(add);
                }
                let (tm, tp, tx) = stats(types);
                let (am, ap, ax) = stats(adds);
                let (pm, pp, px_) = stats(pastes);
                let detail = format!(
                    "doc=mid.rs carets={count} type_stall median={tm:.2} p95={tp:.2} max={tx:.2} type_display[{}] paste_total median={pm:.2} p95={pp:.2} max={px_:.2} add_below median={am:.2} p95={ap:.2} max={ax:.2}",
                    fmt_opt(&displays)
                );
                let (_, dp, dx) = stats(displays.iter().flatten().copied().collect());
                // Up to 1000 carets typing must stay within the display contract; above that
                // it is reported (the GUI return of 100 ms still applies).
                let ok = if count <= 1000 { dp < 50.0 && dx < 100.0 } else { tx < 100.0 && ax < 100.0 };
                r.check(&format!("MULTICURSOR_{count}"), ok, detail);
            }
            let _ = weak.update_in(cx, |s, w, cx| s.run_cursor_command(super::CursorCommand::Single, w, cx));
            close_all(&weak, cx).await;
        }

        // ---- Select all occurrences on the many-match document (up to the limit).
        if only.is_none() && open(&weak, cx, &fixtures.join("matches.txt")).await {
            pause(cx, 1000).await;
            let mut times = Vec::new();
            for _ in 0..5 {
                let t = weak
                    .update_in(cx, |s, w, cx| {
                        select(s, cx, vec![Selection::caret(BytePos(1))]);
                        let t = Instant::now();
                        s.run_cursor_command(super::CursorCommand::AllOccurrences, w, cx);
                        (ms(t.elapsed()), s.notice.as_ref().map(|n| n.to_string()).unwrap_or_default())
                    })
                    .unwrap_or_default();
                times.push(t);
            }
            let notice = times.last().map(|t| t.1.clone()).unwrap_or_default();
            let (m, p, x) = stats(times.into_iter().map(|t| t.0).collect());
            r.check(
                "SELECT_ALL_OCCURRENCES_LIMIT",
                x < 100.0,
                format!("doc=matches.txt stall median={m:.2} p95={p:.2} max={x:.2} notice={notice:?}"),
            );
            close_all(&weak, cx).await;
        }

        mark(&state_path, "phase-end");
        pause(cx, 2500).await;
        let mut report = r.lines.join("\n");
        report.push_str(&format!(
            "\nP8_8_6_PERF_STATUS={}\n",
            if r.pass { "PASS" } else { "FAIL" }
        ));
        super::harness::finish(&weak, cx, &state_path, &report, r.pass);
    })
    .detach();
}
