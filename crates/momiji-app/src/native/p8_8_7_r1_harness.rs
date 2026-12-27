// SPDX-License-Identifier: Apache-2.0

//! Phase 8-8-7-R1 GUI verification (`#[cfg(feature = "gui-test")]` ONLY): the limited fixes of
//! the Vi mode after the independent audit.
//!
//! - IA-01: an undo or redo through Vi keeps the cursors and selections the history restores
//!   (the same as the editor's own undo and redo from the same point).
//! - IA-02: a counted undo or redo runs every step it can, also across a large step that runs
//!   in the background; it gives the GUI back between slices; Esc, another tab, an edit, a
//!   closed tab stop it, and what ran is reported.
//! - IA-03: a VISUAL BLOCK insert or change over more rows than the cursor limit is refused
//!   before anything changes; a block whose carets cannot be placed does not enter INSERT
//!   and leaves no partial change.
//! - IA-05: block yank timings (measurement).
//! - IA-06: the status bar's line and column follow the Vi cursor in VISUAL modes.
//!
//! Keys go through `Window::dispatch_keystroke` (the real interceptor, key bindings and input
//! handler). Several keys sent inside one update reach the shell before any background job can
//! come back, which makes the "stop while it runs" checks deterministic. The clipboard is the
//! isolated store of a gui-test build. The process exits with status 1 when a check fails; the
//! report ends with `P8_8_7_R1_STATUS=PASS|FAIL`.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui::{AsyncWindowContext, Context, Keystroke, WeakEntity};
use momiji_core::vi_parse::ViMode;
use momiji_core::{BytePos, Selection};

use super::Shell;
use super::a6_harness::wait_for;
use super::editor::EditorAction;
use super::p8_8_7_harness::{
    caret, char_key, focus_editor, named, new_doc, notice, pause, reset_tabs, select, selections,
    send, set_vi, state, text, vi,
};
use crate::settings::Language;
use crate::{CommandArgs, CommandId};

type State = (String, Vec<Selection>, bool, usize, usize);

struct Report {
    lines: Vec<String>,
    pass: bool,
    state_path: PathBuf,
}

impl Report {
    fn check(&mut self, id: &str, ok: bool, detail: String) {
        self.pass &= ok;
        self.lines.push(format!(
            "P8_8_7_R1_{id}={} {detail}",
            if ok { "PASS" } else { "FAIL" }
        ));
        let partial = self.state_path.with_file_name("fixture.partial");
        let _ = std::fs::write(partial, self.lines.join("\n"));
    }

    fn measure(&mut self, id: &str, value: String) {
        self.lines.push(format!("P8_8_7_R1_MEASURE_{id}={value}"));
    }
}

fn short(st: &State) -> String {
    format!(
        "len={} sels={} dirty={} undo={} redo={}",
        st.0.len(),
        st.1.len(),
        st.2,
        st.3,
        st.4
    )
}

/// Inserts `t` at every selection as one edit (one undo step).
fn insert(s: &mut Shell, cx: &mut Context<Shell>, t: &str) {
    s.editor.update(cx, |ed, _| {
        let view = ed.view;
        let _ = ed.app.dispatch(
            view,
            CommandId::ReplaceSelection,
            CommandArgs::Text(t.to_owned()),
        );
    });
}

/// `n` separate edits, each its own undo step, each appending `{prefix}{i},` at the end.
/// Returns the text after each one.
fn steps(s: &mut Shell, cx: &mut Context<Shell>, n: usize, prefix: &str) -> Vec<String> {
    let mut texts = Vec::with_capacity(n);
    for i in 0..n {
        let end = text(s, cx).len();
        select(s, cx, vec![caret(end)]);
        insert(s, cx, &format!("{prefix}{i},"));
        texts.push(text(s, cx));
    }
    texts
}

/// Carets at the start of the first `n` lines.
fn line_carets(s: &Shell, cx: &Context<Shell>, n: usize) -> Vec<Selection> {
    let ed = s.editor.read(cx);
    let Ok(snap) = ed.app.snapshot(ed.view) else {
        return Vec::new();
    };
    (0..n.min(snap.line_count()))
        .filter_map(|line| {
            snap.line_range(momiji_core::LineIndex(line), false)
                .ok()
                .map(|r| Selection::caret(r.start))
        })
        .collect()
}

fn undo_route(s: &mut Shell, w: &mut gpui::Window, cx: &mut Context<Shell>, forward: bool) {
    let action = if forward {
        EditorAction::Redo
    } else {
        EditorAction::Undo
    };
    s.route(action, w, cx);
}

/// Waits until no background job runs and the document state stopped changing.
async fn settle(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) -> State {
    let _ = wait_for(weak, cx, |s, _, cx| {
        (!s.editor.read(cx).bulk_running()).then_some(())
    })
    .await;
    let mut last: Option<State> = None;
    let mut stable = 0;
    for _ in 0..400 {
        let now = weak
            .update_in(cx, |s, _, cx| {
                (state(s, cx), s.editor.read(cx).bulk_running())
            })
            .ok();
        match now {
            Some((st, false)) => {
                if last.as_ref() == Some(&st) {
                    stable += 1;
                } else {
                    stable = 0;
                }
                last = Some(st);
            }
            _ => stable = 0,
        }
        if stable >= 6 {
            break;
        }
        pause(cx, 25).await;
    }
    last.unwrap_or_default()
}

/// Sends `keys` inside one update (no background result can come back in between).
async fn keys_now(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext, keys: &[Keystroke]) {
    focus_editor(weak, cx).await;
    let keys = keys.to_vec();
    let _ = cx.update(|w, app| {
        for k in keys {
            w.dispatch_keystroke(k, app);
        }
    });
}

fn chars(keys: &str) -> Vec<Keystroke> {
    keys.chars()
        .map(|c| match c {
            '\u{1b}' => named("escape"),
            '\u{12}' => named("ctrl-r"),
            '\u{16}' => named("ctrl-v"),
            c => char_key(&c.to_string()),
        })
        .collect()
}

fn mode(s: &Shell) -> ViMode {
    s.vi.probe().0
}

fn register(s: &Shell) -> Option<String> {
    s.vi.probe().2.map(|r| r.text.clone())
}

fn lines(n: usize, f: impl Fn(usize) -> String) -> String {
    let mut t = String::new();
    for i in 0..n {
        t.push_str(&f(i));
        t.push('\n');
    }
    t
}

/// Waits (up to 60 s) until no Vi block command and no background job is pending, polling
/// every 4 ms on the GUI thread; returns the longest gap between two polls (how long the GUI
/// thread was busy at a stretch meanwhile).
async fn wait_idle_gap(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) -> Duration {
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut last = Instant::now();
    let mut gap = Duration::ZERO;
    while Instant::now() < deadline {
        let busy = weak
            .update_in(cx, |s, _, cx| {
                s.vi.probe_yank_pending()
                    || s.editor.read(cx).bulk_running()
                    || s.vi.probe_replay().is_some()
            })
            .unwrap_or(false);
        let now = Instant::now();
        gap = gap.max(now - last);
        last = now;
        if !busy {
            break;
        }
        cx.background_executor()
            .timer(Duration::from_millis(4))
            .await;
    }
    gap
}

use super::test_os::rss_kib;

pub(super) fn run(state_path: PathBuf, window: &mut gpui::Window, cx: &mut Context<Shell>) {
    cx.spawn_in(window, async move |weak, cx| {
        let mut r = Report {
            lines: Vec::new(),
            pass: true,
            state_path: state_path.clone(),
        };
        let _ = weak.update_in(cx, |s, w, cx| {
            s.language = Language::Japanese;
            s.apply_style(w, cx);
            set_vi(s, true, cx);
        });

        // ================================================================ IA-01
        // A1: n cursors restored by `u` / Ctrl+r are those the editor's own undo / redo
        //     restores from the same point (text, selections, dirty, history depths).
        for n in [2usize, 10, 100, 1000] {
            let _ = new_doc(&weak, cx, &lines(n.max(2), |i| format!("line{i}"))).await;
            let _ = weak.update_in(cx, |s, _, cx| {
                let carets = line_carets(s, cx, n);
                select(s, cx, carets);
                insert(s, cx, "X");
            });
            let _ = settle(&weak, cx).await;
            vi(&weak, cx, "u").await;
            let vi_undo = settle(&weak, cx).await;
            let vi_mode_after = weak.update_in(cx, |s, _, _| mode(s)).ok();
            let _ = weak.update_in(cx, |s, w, cx| undo_route(s, w, cx, true));
            let _ = settle(&weak, cx).await;
            let _ = weak.update_in(cx, |s, w, cx| undo_route(s, w, cx, false));
            let editor_undo = settle(&weak, cx).await;
            vi(&weak, cx, "\u{12}").await;
            let vi_redo = settle(&weak, cx).await;
            let _ = weak.update_in(cx, |s, w, cx| undo_route(s, w, cx, false));
            let _ = settle(&weak, cx).await;
            let _ = weak.update_in(cx, |s, w, cx| undo_route(s, w, cx, true));
            let editor_redo = settle(&weak, cx).await;
            // A further Vi command is refused with a notice; no cursor is dropped.
            vi(&weak, cx, "x").await;
            let after_x = weak
                .update_in(cx, |s, _, cx| (state(s, cx), notice(s)))
                .ok();
            let ok = vi_undo == editor_undo
                && vi_redo == editor_redo
                && vi_undo.1.len() == n
                && vi_redo.1.len() == n
                && !vi_undo.0.contains('X')
                && vi_mode_after == Some(ViMode::Normal)
                && after_x
                    .as_ref()
                    .is_some_and(|(st, msg)| *st == vi_redo && msg.contains("複数カーソル"));
            r.check(
                &format!("A1_UNDO_REDO_KEEP_{n}_CURSORS"),
                ok,
                format!(
                    "vi_undo=[{}] editor_undo=[{}] vi_redo=[{}] editor_redo=[{}] same_sel_undo={} same_sel_redo={} x_refused={}",
                    short(&vi_undo),
                    short(&editor_undo),
                    short(&vi_redo),
                    short(&editor_redo),
                    vi_undo.1 == editor_undo.1,
                    vi_redo.1 == editor_redo.1,
                    after_x.as_ref().is_some_and(|(st, _)| *st == vi_redo),
                ),
            );
            reset_tabs(&weak, cx).await;
        }

        // A5: 1000 cursors on a document of at least 256 KiB: `u` / Ctrl+r run in the
        //     background and still restore the 1000 cursors, the same as the editor's own.
        let _ = new_doc(&weak, cx, &lines(20_000, |i| format!("line{i:06} 非同期の取り消し"))).await;
        let _ = weak.update_in(cx, |s, _, cx| {
            let carets = line_carets(s, cx, 1000);
            select(s, cx, carets);
            insert(s, cx, "X");
        });
        let _ = settle(&weak, cx).await;
        let a5_bg = weak
            .update_in(cx, |s, _, cx| {
                let ed = s.editor.read(cx);
                ed.app.replay_in_background(ed.view, false)
            })
            .ok();
        vi(&weak, cx, "u").await;
        let a5_vi_undo = settle(&weak, cx).await;
        let _ = weak.update_in(cx, |s, w, cx| undo_route(s, w, cx, true));
        let _ = settle(&weak, cx).await;
        let _ = weak.update_in(cx, |s, w, cx| undo_route(s, w, cx, false));
        let a5_editor_undo = settle(&weak, cx).await;
        vi(&weak, cx, "\u{12}").await;
        let a5_vi_redo = settle(&weak, cx).await;
        let _ = weak.update_in(cx, |s, w, cx| undo_route(s, w, cx, false));
        let _ = settle(&weak, cx).await;
        let _ = weak.update_in(cx, |s, w, cx| undo_route(s, w, cx, true));
        let a5_editor_redo = settle(&weak, cx).await;
        r.check(
            "A5_BACKGROUND_UNDO_REDO_KEEP_1000_CURSORS",
            a5_bg == Some(true)
                && a5_vi_undo == a5_editor_undo
                && a5_vi_redo == a5_editor_redo
                && a5_vi_undo.1.len() == 1000
                && a5_vi_redo.1.len() == 1000
                && !a5_vi_undo.0.contains('X'),
            format!(
                "background={a5_bg:?} vi_undo=[{}] editor_undo=[{}] vi_redo=[{}] editor_redo=[{}]",
                short(&a5_vi_undo),
                short(&a5_editor_undo),
                short(&a5_vi_redo),
                short(&a5_editor_redo)
            ),
        );
        reset_tabs(&weak, cx).await;

        // A2: from INSERT: ⌘Z (the editor's undo) keeps the cursors; Esc back to NORMAL keeps
        //     them too.
        let _ = new_doc(&weak, cx, &lines(10, |i| format!("row{i}"))).await;
        let _ = weak.update_in(cx, |s, _, cx| {
            let carets = line_carets(s, cx, 10);
            select(s, cx, carets);
            insert(s, cx, "Q");
        });
        let _ = settle(&weak, cx).await;
        vi(&weak, cx, "i").await;
        let in_insert = weak.update_in(cx, |s, _, _| mode(s)).ok();
        send(&weak, cx, named("cmd-z")).await;
        let a2_undo = settle(&weak, cx).await;
        vi(&weak, cx, "\u{1b}").await;
        let a2_esc = weak
            .update_in(cx, |s, _, cx| (selections(s, cx).len(), mode(s)))
            .ok();
        r.check(
            "A2_INSERT_CMD_Z_AND_ESC_KEEP_CURSORS",
            in_insert == Some(ViMode::Insert)
                && a2_undo.1.len() == 10
                && !a2_undo.0.contains('Q')
                && a2_esc == Some((10, ViMode::Normal)),
            format!("insert={in_insert:?} undo=[{}] esc={a2_esc:?}", short(&a2_undo)),
        );
        reset_tabs(&weak, cx).await;

        // A3: Vi off: the editor's undo keeps the cursors (unchanged behaviour).
        let _ = weak.update_in(cx, |s, _, cx| set_vi(s, false, cx));
        let _ = new_doc(&weak, cx, &lines(10, |i| format!("row{i}"))).await;
        let _ = weak.update_in(cx, |s, _, cx| {
            let carets = line_carets(s, cx, 10);
            select(s, cx, carets);
            insert(s, cx, "Q");
        });
        let _ = settle(&weak, cx).await;
        send(&weak, cx, named("cmd-z")).await;
        let a3 = settle(&weak, cx).await;
        r.check(
            "A3_VI_OFF_UNDO_KEEPS_CURSORS",
            a3.1.len() == 10 && !a3.0.contains('Q'),
            short(&a3),
        );
        let _ = weak.update_in(cx, |s, _, cx| set_vi(s, true, cx));
        reset_tabs(&weak, cx).await;

        // A4: a VISUAL BLOCK insert: `u` / Ctrl+r restore what the editor's own undo / redo
        //     restore (text and selections).
        let _ = new_doc(&weak, cx, &lines(5, |_| "abcd".to_owned())).await;
        vi(&weak, cx, "l\u{16}jjI").await;
        send(&weak, cx, char_key("Z")).await;
        vi(&weak, cx, "\u{1b}").await;
        let a4_typed = settle(&weak, cx).await;
        vi(&weak, cx, "u").await;
        let a4_vi = settle(&weak, cx).await;
        let _ = weak.update_in(cx, |s, w, cx| undo_route(s, w, cx, true));
        let _ = settle(&weak, cx).await;
        let _ = weak.update_in(cx, |s, w, cx| undo_route(s, w, cx, false));
        let a4_editor = settle(&weak, cx).await;
        r.check(
            "A4_BLOCK_INSERT_UNDO_SAME_AS_EDITOR",
            a4_typed.0.matches('Z').count() == 3
                && a4_vi == a4_editor
                && !a4_vi.0.contains('Z'),
            format!(
                "typed=[{}] vi=[{}] editor=[{}] same_sel={}",
                short(&a4_typed),
                short(&a4_vi),
                short(&a4_editor),
                a4_vi.1 == a4_editor.1
            ),
        );
        reset_tabs(&weak, cx).await;

        // ================================================================ IA-02
        // B1: `u`, `2u`, `10u`, `100u` and the counted redos run exactly that many steps;
        //     `99999u` stops at the end of the history and says so.
        let _ = new_doc(&weak, cx, "").await;
        let b1 = weak
            .update_in(cx, |s, _, cx| {
                let before = state(s, cx);
                let texts = steps(s, cx, 130, "s");
                (before, texts, state(s, cx))
            })
            .ok();
        let mut b1_ok = b1
            .as_ref()
            .is_some_and(|(before, _, after)| after.3 == before.3 + 130);
        let mut b1_detail = format!(
            "setup_depth={:?}",
            b1.as_ref().map(|(b, _, a)| (b.3, a.3))
        );
        if let Some((before, texts, _)) = &b1 {
            let t = |i: usize| texts[i].clone();
            for (keys, want) in [
                ("u", t(128)),
                ("2u", t(126)),
                ("10u", t(116)),
                ("100u", t(16)),
                ("100\u{12}", t(116)),
                ("10\u{12}", t(126)),
                ("2\u{12}", t(128)),
                ("\u{12}", t(129)),
            ] {
                vi(&weak, cx, keys).await;
                let got = settle(&weak, cx).await;
                let ok = got.0 == want;
                b1_ok &= ok;
                b1_detail.push_str(&format!(" {:?}={}", keys.replace('\u{12}', "^R"), ok));
            }
            vi(&weak, cx, "99999u").await;
            let all = settle(&weak, cx).await;
            let msg = weak.update_in(cx, |s, _, _| notice(s)).unwrap_or_default();
            let end_ok = all.3 == 0 && all.0.is_empty() && !all.2 && msg.contains("履歴の終わり");
            b1_ok &= end_ok;
            b1_detail.push_str(&format!(
                " 99999u=[{}] notice={msg:?} base_dirty={}",
                short(&all),
                before.2
            ));
            vi(&weak, cx, "99999\u{12}").await;
            let back = settle(&weak, cx).await;
            let back_ok = back.0 == t(129) && back.4 == 0;
            b1_ok &= back_ok;
            b1_detail.push_str(&format!(" 99999^R={back_ok}"));
        }
        r.check("B1_COUNTS_RUN_EXACTLY", b1_ok, b1_detail);
        reset_tabs(&weak, cx).await;

        // B2: 1000 small steps: `1000u` gives the GUI back (the key returns quickly) and still
        //     runs all 1000.
        let _ = new_doc(&weak, cx, "").await;
        let b2 = weak
            .update_in(cx, |s, _, cx| {
                let base = state(s, cx);
                let texts = steps(s, cx, 1000, "t");
                (base, texts.last().cloned().unwrap_or_default(), state(s, cx))
            })
            .ok();
        vi(&weak, cx, "1000").await;
        let rss_before = rss_kib();
        let started = Instant::now();
        let key = send(&weak, cx, char_key("u")).await;
        let b2_gap = wait_idle_gap(&weak, cx).await;
        let b2_after = settle(&weak, cx).await;
        let total = started.elapsed();
        let rss_after = rss_kib();
        r.measure(
            "B2_COUNTED_UNDO_1000",
            format!(
                "key_ms={:.2} max_gui_gap_ms={:.1} total_ms_incl_settle={:.0} rss_kib_before={rss_before:?} rss_kib_after={rss_after:?}",
                key.as_secs_f64() * 1000.0,
                b2_gap.as_secs_f64() * 1000.0,
                total.as_secs_f64() * 1000.0
            ),
        );
        r.check(
            "B2_1000_SMALL_STEPS_GUI_RETURNS",
            b2.as_ref().is_some_and(|(base, _, full)| {
                full.3 == base.3 + 1000 && b2_after.3 == base.3 && b2_after.0 == base.0
            }) && key < Duration::from_millis(100),
            format!(
                "key_ms={:.2} after=[{}] setup={:?}",
                key.as_secs_f64() * 1000.0,
                short(&b2_after),
                b2.as_ref().map(|(b, _, f)| (b.3, f.3))
            ),
        );
        reset_tabs(&weak, cx).await;

        // B3..B5, B7, B8 use a document with five steps: two small, one large (1000 cursors,
        // undone in the background), two small.
        async fn mixed(
            weak: &WeakEntity<Shell>,
            cx: &mut AsyncWindowContext,
        ) -> Option<(State, Vec<String>)> {
            // At least 256 KiB, so that a step of 1000 changes runs in the background.
            let _ = new_doc(weak, cx, &lines(20_000, |i| format!("row{i:06} 背景で戻す試験の行"))).await;
            let made = weak
                .update_in(cx, |s, _, cx| {
                    let base = state(s, cx);
                    let mut texts = vec![base.0.clone()];
                    select(s, cx, vec![caret(0)]);
                    insert(s, cx, "a");
                    texts.push(text(s, cx));
                    select(s, cx, vec![caret(0)]);
                    insert(s, cx, "b");
                    texts.push(text(s, cx));
                    let carets = line_carets(s, cx, 1000);
                    select(s, cx, carets);
                    insert(s, cx, "Y");
                    texts.push(text(s, cx));
                    select(s, cx, vec![caret(0)]);
                    insert(s, cx, "c");
                    texts.push(text(s, cx));
                    select(s, cx, vec![caret(0)]);
                    insert(s, cx, "d");
                    texts.push(text(s, cx));
                    (base, texts)
                })
                .ok()?;
            let _ = settle(weak, cx).await;
            Some(made)
        }

        // B3: `5u` across the large step runs all five; `5 Ctrl+r` all five back.
        let b3 = mixed(&weak, cx).await;
        vi(&weak, cx, "5u").await;
        let b3_undo = settle(&weak, cx).await;
        vi(&weak, cx, "5\u{12}").await;
        let b3_redo = settle(&weak, cx).await;
        r.check(
            "B3_COUNT_GOES_ON_AFTER_BACKGROUND_STEP",
            b3.as_ref().is_some_and(|(base, texts)| {
                b3_undo.0 == texts[0]
                    && b3_undo.3 == base.3
                    && b3_redo.0 == texts[5]
                    && b3_redo.4 == 0
            }),
            format!(
                "undo=[{}] matches={:?} redo=[{}]",
                short(&b3_undo),
                b3.as_ref()
                    .map(|(_, t)| t.iter().position(|x| *x == b3_undo.0)),
                short(&b3_redo)
            ),
        );
        reset_tabs(&weak, cx).await;

        // B4: Esc while the large step runs in the background: the two small steps done stay,
        //     the large step and the rest are not run, the notice says 2 of 5.
        let b4 = mixed(&weak, cx).await;
        keys_now(&weak, cx, &chars("5u\u{1b}")).await;
        let b4_after = settle(&weak, cx).await;
        pause(cx, 300).await;
        let b4_later = settle(&weak, cx).await;
        let b4_msg = weak.update_in(cx, |s, _, _| notice(s)).unwrap_or_default();
        r.check(
            "B4_ESC_DURING_BACKGROUND_STEP_STOPS",
            b4.as_ref().is_some_and(|(base, texts)| {
                b4_after.0 == texts[3] && b4_after.3 == base.3 + 3 && b4_after.4 == 2
            }) && b4_later == b4_after
                && b4_msg.contains("中止")
                && b4_msg.contains("2 / 5"),
            format!(
                "after=[{}] at={:?} stable={} notice={b4_msg:?}",
                short(&b4_after),
                b4.as_ref()
                    .map(|(_, t)| t.iter().position(|x| *x == b4_after.0)),
                b4_later == b4_after
            ),
        );
        reset_tabs(&weak, cx).await;

        // B5: Esc while small steps run in slices: what ran stays, nothing runs afterwards,
        //     the notice gives the number done.
        let _ = new_doc(&weak, cx, "").await;
        let b5 = weak
            .update_in(cx, |s, _, cx| {
                let base = state(s, cx);
                let texts = steps(s, cx, 1000, "u");
                (base, texts)
            })
            .ok();
        super::vi_mode::ONE_STEP_SLICES.store(true, std::sync::atomic::Ordering::SeqCst);
        keys_now(&weak, cx, &chars("1000u\u{1b}")).await;
        let b5_after = settle(&weak, cx).await;
        pause(cx, 300).await;
        let b5_later = settle(&weak, cx).await;
        let b5_msg = weak.update_in(cx, |s, _, _| notice(s)).unwrap_or_default();
        super::vi_mode::ONE_STEP_SLICES.store(false, std::sync::atomic::Ordering::SeqCst);
        let b5_done = b5_after.4;
        r.check(
            "B5_ESC_DURING_SLICES_STOPS",
            b5.as_ref().is_some_and(|(base, texts)| {
                b5_done > 0
                    && b5_done < 1000
                    && b5_after.3 == base.3 + 1000 - b5_done
                    && b5_after.0 == texts[999 - b5_done]
            }) && b5_later == b5_after
                && b5_msg.contains(&format!("{b5_done} / 1000")),
            format!(
                "done={b5_done} after=[{}] stable={} notice={b5_msg:?}",
                short(&b5_after),
                b5_later == b5_after
            ),
        );
        reset_tabs(&weak, cx).await;

        // B6: an edit between two slices stops the count: the edit stays, nothing more is
        //     undone, the notice says it was interrupted.
        let _ = new_doc(&weak, cx, "").await;
        let b6 = weak
            .update_in(cx, |s, _, cx| {
                let base = state(s, cx);
                let _ = steps(s, cx, 1000, "v");
                base
            })
            .ok();
        super::vi_mode::ONE_STEP_SLICES.store(true, std::sync::atomic::Ordering::SeqCst);
        focus_editor(&weak, cx).await;
        let _ = cx.update(|w, app| {
            for k in chars("1000u") {
                w.dispatch_keystroke(k, app);
            }
        });
        let _ = weak.update_in(cx, |s, _, cx| {
            select(s, cx, vec![caret(0)]);
            insert(s, cx, "Q");
        });
        let b6_after = settle(&weak, cx).await;
        pause(cx, 300).await;
        let b6_later = settle(&weak, cx).await;
        let b6_msg = weak.update_in(cx, |s, _, _| notice(s)).unwrap_or_default();
        super::vi_mode::ONE_STEP_SLICES.store(false, std::sync::atomic::Ordering::SeqCst);
        r.check(
            "B6_EDIT_BETWEEN_SLICES_STOPS",
            b6.as_ref().is_some_and(|base| {
                b6_after.0.starts_with('Q') && b6_after.4 == 0 && b6_after.3 > base.3 + 1
            }) && b6_later == b6_after
                && b6_msg.contains("中断"),
            format!(
                "after=[{}] stable={} notice={b6_msg:?}",
                short(&b6_after),
                b6_later == b6_after
            ),
        );
        reset_tabs(&weak, cx).await;

        // B7: another tab while the large step runs: the other document is untouched; back
        //     in the first, the large step and the rest were not run.
        let _ = new_doc(&weak, cx, "other\n").await;
        let other = weak.update_in(cx, |s, _, _| s.active).unwrap_or(0);
        let b7 = mixed(&weak, cx).await;
        let first = weak.update_in(cx, |s, _, _| s.active).unwrap_or(0);
        keys_now(&weak, cx, &chars("5u")).await;
        let _ = weak.update_in(cx, |s, w, cx| s.activate_tab(other, w, cx));
        let b7_other = settle(&weak, cx).await;
        pause(cx, 300).await;
        let b7_msg = weak.update_in(cx, |s, _, _| notice(s)).unwrap_or_default();
        let _ = weak.update_in(cx, |s, w, cx| s.activate_tab(first, w, cx));
        let b7_first = settle(&weak, cx).await;
        pause(cx, 300).await;
        let b7_later = settle(&weak, cx).await;
        r.check(
            "B7_TAB_SWITCH_STOPS",
            b7_other.0 == "other\n"
                && b7.as_ref().is_some_and(|(base, texts)| {
                    b7_first.0 == texts[3] && b7_first.3 == base.3 + 3
                })
                && b7_later == b7_first
                && b7_msg.contains("中断"),
            format!(
                "other={:?} first=[{}] at={:?} notice={b7_msg:?}",
                b7_other.0,
                short(&b7_first),
                b7.as_ref()
                    .map(|(_, t)| t.iter().position(|x| *x == b7_first.0))
            ),
        );
        reset_tabs(&weak, cx).await;

        // B8: closing the tab while the large step runs: nothing else is touched and Vi
        //     still works in the remaining tab.
        let _ = new_doc(&weak, cx, "keep me\n").await;
        let keep = weak.update_in(cx, |s, _, _| s.active).unwrap_or(0);
        let _ = mixed(&weak, cx).await;
        let closing = weak.update_in(cx, |s, _, _| s.active).unwrap_or(0);
        keys_now(&weak, cx, &chars("5u")).await;
        super::tab_ops::set_close_prompt_answer(Some(1));
        let _ = weak.update_in(cx, |s, w, cx| s.close_tab(closing, w, cx));
        let _ = settle(&weak, cx).await;
        super::tab_ops::set_close_prompt_answer(None);
        pause(cx, 300).await;
        let _ = weak.update_in(cx, |s, w, cx| s.activate_tab(keep.min(s.tabs.len() - 1), w, cx));
        let b8_keep = settle(&weak, cx).await;
        vi(&weak, cx, "x").await;
        let b8_x = settle(&weak, cx).await;
        r.check(
            "B8_CLOSE_TAB_DURING_COUNT",
            b8_keep.0 == "keep me\n" && b8_x.0 == "eep me\n",
            format!("keep={:?} after_x={:?}", b8_keep.0, b8_x.0),
        );
        reset_tabs(&weak, cx).await;

        // B10: the background step cancelled by the editor itself (the status bar's cancel, not a
        //      Vi key) while the count waits for it: the count ends there, nothing more is
        //      undone, the notice gives what ran.
        let b10 = mixed(&weak, cx).await;
        keys_now(&weak, cx, &chars("5u")).await;
        let b10_waiting = weak
            .update_in(cx, |s, _, cx| {
                let waiting = s.editor.read(cx).bulk_running() && s.vi.probe_replay().is_some();
                s.editor.update(cx, |ed, cx| ed.cancel_bulk_edit(cx));
                waiting
            })
            .unwrap_or(false);
        let b10_after = settle(&weak, cx).await;
        pause(cx, 300).await;
        let b10_later = settle(&weak, cx).await;
        let b10_msg = weak.update_in(cx, |s, _, _| notice(s)).unwrap_or_default();
        r.check(
            "B10_EDITOR_CANCEL_OF_BACKGROUND_STEP_ENDS_COUNT",
            b10_waiting
                && b10.as_ref().is_some_and(|(base, texts)| {
                    b10_after.0 == texts[3] && b10_after.3 == base.3 + 3 && b10_after.4 == 2
                })
                && b10_later == b10_after
                && b10_msg.contains("2 / 5"),
            format!(
                "waiting={b10_waiting} after=[{}] at={:?} notice={b10_msg:?}",
                short(&b10_after),
                b10.as_ref()
                    .map(|(_, t)| t.iter().position(|x| *x == b10_after.0))
            ),
        );
        reset_tabs(&weak, cx).await;

        // B9: a counted undo over a multi-cursor step keeps the cursors the history restores.
        let _ = new_doc(&weak, cx, &lines(10, |i| format!("m{i}"))).await;
        let _ = weak.update_in(cx, |s, _, cx| {
            let carets = line_carets(s, cx, 10);
            select(s, cx, carets);
            insert(s, cx, "K");
            select(s, cx, vec![caret(0)]);
            insert(s, cx, "z");
        });
        let _ = settle(&weak, cx).await;
        vi(&weak, cx, "2u").await;
        let b9_vi = settle(&weak, cx).await;
        let _ = weak.update_in(cx, |s, w, cx| {
            undo_route(s, w, cx, true);
            undo_route(s, w, cx, true);
        });
        let _ = settle(&weak, cx).await;
        let _ = weak.update_in(cx, |s, w, cx| {
            undo_route(s, w, cx, false);
            undo_route(s, w, cx, false);
        });
        let b9_editor = settle(&weak, cx).await;
        r.check(
            "B9_COUNTED_UNDO_KEEPS_CURSORS",
            b9_vi == b9_editor && b9_vi.1.len() == 10 && !b9_vi.0.contains('K'),
            format!("vi=[{}] editor=[{}]", short(&b9_vi), short(&b9_editor)),
        );
        reset_tabs(&weak, cx).await;

        // ================================================================ IA-03
        // C1: VISUAL BLOCK `I` over 1 .. 10000 rows places one caret per row; over 10000 it is
        //     refused before anything changes (text, register, mode, history), quickly.
        let big = lines(50_001, |i| format!("ab{i:05}"));
        let _ = new_doc(&weak, cx, &big).await;
        vi(&weak, cx, "yy").await; // a known register
        let mut c1_ok = true;
        let mut c1_detail = String::new();
        for rows in [1usize, 10, 100, 1000, 9_999, 10_000, 10_001, 50_000] {
            let down = if rows > 1 {
                format!("{}j", rows - 1)
            } else {
                String::new()
            };
            vi(&weak, cx, &format!("gg\u{16}{down}l")).await;
            let before = weak
                .update_in(cx, |s, _, cx| (state(s, cx), register(s), mode(s)))
                .ok();
            let rss0 = rss_kib();
            let took = send(&weak, cx, char_key("I")).await;
            let rss1 = rss_kib();
            let after = weak
                .update_in(cx, |s, _, cx| (state(s, cx), register(s), mode(s), notice(s)))
                .ok();
            let ok = match (&before, &after) {
                (Some(b), Some(a)) if rows <= 10_000 => {
                    a.2 == ViMode::Insert && a.0.1.len() == rows && a.0.0 == b.0.0
                }
                (Some(b), Some(a)) => {
                    a.0 == b.0
                        && a.1 == b.1
                        && a.2 == ViMode::VisualBlock
                        && a.3.contains("10000")
                        && took < Duration::from_millis(100)
                }
                _ => false,
            };
            c1_ok &= ok;
            c1_detail.push_str(&format!(
                " rows{rows}={ok}({:.1}ms,{:?})",
                took.as_secs_f64() * 1000.0,
                after.as_ref().map(|a| (a.0.1.len(), a.2))
            ));
            r.measure(
                &format!("C1_BLOCK_I_{rows}"),
                format!(
                    "key_ms={:.2} rss_kib_before={rss0:?} rss_kib_after={rss1:?}",
                    took.as_secs_f64() * 1000.0
                ),
            );
            vi(&weak, cx, "\u{1b}\u{1b}").await;
            let _ = settle(&weak, cx).await;
        }
        r.check("C1_BLOCK_INSERT_CURSOR_LIMIT", c1_ok, c1_detail);

        // C2: `c` over 10001 rows: refused before the block is deleted (text, register,
        //     history, mode unchanged); `c` over 100 rows works and `u` takes it back.
        vi(&weak, cx, "gg\u{16}10000jl").await;
        let c2_before = weak
            .update_in(cx, |s, _, cx| (state(s, cx), register(s)))
            .ok();
        vi(&weak, cx, "c").await;
        let c2_after = weak
            .update_in(cx, |s, _, cx| (state(s, cx), register(s), mode(s), notice(s)))
            .ok();
        vi(&weak, cx, "\u{1b}\u{1b}gg\u{16}99jlc").await;
        let c2_small = weak
            .update_in(cx, |s, _, cx| (state(s, cx), mode(s)))
            .ok();
        vi(&weak, cx, "\u{1b}u").await;
        let c2_undo = settle(&weak, cx).await;
        r.check(
            "C2_BLOCK_CHANGE_LIMIT_NO_PARTIAL",
            matches!((&c2_before, &c2_after), (Some(b), Some(a))
                if a.0 == b.0 && a.1 == b.1 && a.2 == ViMode::VisualBlock && a.3.contains("10000"))
                && c2_small.as_ref().is_some_and(|(st, m)| {
                    *m == ViMode::Insert && st.1.len() == 100 && st.0.len() == big.len() - 200
                })
                && c2_undo.0 == big,
            format!(
                "refused={:?} small={:?} undo_ok={}",
                c2_after.as_ref().map(|a| (a.0 == c2_before.as_ref().map_or_else(Default::default, |b| b.0.clone()), a.2, a.3.clone())),
                c2_small.as_ref().map(|(st, m)| (st.1.len(), *m, st.0.len())),
                c2_undo.0 == big
            ),
        );
        reset_tabs(&weak, cx).await;

        // C3: mixed rows (tab, full width, combining mark, emoji, ZWJ sequence, short and long
        //     lines): one caret per row on a cluster boundary; typing inserts once per row;
        //     `u` restores the text.
        let mixed_rows = "a\tbcd\n日本語x\ne\u{301}fgh\n😀zz\n👨\u{200d}👩\u{200d}👧yy\ns\nlonger line\n";
        let _ = new_doc(&weak, cx, mixed_rows).await;
        vi(&weak, cx, "l\u{16}6jlI").await;
        let c3_carets = weak
            .update_in(cx, |s, _, cx| {
                let ed = s.editor.read(cx);
                let snap = ed.app.snapshot(ed.view).ok();
                let sels = selections(s, cx);
                let valid = snap.as_ref().is_some_and(|snap| {
                    sels.iter()
                        .all(|sel| snap.validate_position(sel.head).is_ok())
                });
                (sels.len(), valid, mode(s))
            })
            .ok();
        send(&weak, cx, char_key("Z")).await;
        vi(&weak, cx, "\u{1b}").await;
        let c3_typed = settle(&weak, cx).await;
        vi(&weak, cx, "u").await;
        let c3_undo = settle(&weak, cx).await;
        r.check(
            "C3_MIXED_ROWS_ONE_CARET_EACH",
            c3_carets == Some((7, true, ViMode::Insert))
                && c3_typed.0.matches('Z').count() == 7
                && c3_undo.0 == mixed_rows,
            format!(
                "carets={c3_carets:?} typed={:?} undo_ok={}",
                c3_typed.0,
                c3_undo.0 == mixed_rows
            ),
        );
        reset_tabs(&weak, cx).await;

        // C4: read-only: block `I` / `c` refused, nothing changes, mode kept.
        let _ = new_doc(&weak, cx, &lines(5, |_| "abcd".to_owned())).await;
        let _ = weak.update_in(cx, |s, _, cx| {
            s.editor.update(cx, |ed, _| {
                let v = ed.view;
                let _ = ed.app.set_view_read_only(v, true);
            });
        });
        vi(&weak, cx, "\u{16}jl").await;
        let c4_before = weak.update_in(cx, |s, _, cx| state(s, cx)).ok();
        vi(&weak, cx, "c").await;
        let c4_c = weak
            .update_in(cx, |s, _, cx| (state(s, cx), mode(s), notice(s)))
            .ok();
        vi(&weak, cx, "I").await;
        let c4_i = weak
            .update_in(cx, |s, _, cx| (state(s, cx), mode(s)))
            .ok();
        r.check(
            "C4_READ_ONLY_BLOCK_REFUSED",
            matches!((&c4_before, &c4_c), (Some(b), Some(a))
                if a.0.0 == b.0 && a.1 != ViMode::Insert && !a.2.is_empty())
                && c4_i
                    .as_ref()
                    .is_some_and(|(st, m)| *m != ViMode::Insert && Some(&st.0) == c4_before.as_ref().map(|b| &b.0)),
            format!(
                "c={:?} i={:?}",
                c4_c.as_ref().map(|a| (a.1, a.2.clone())),
                c4_i.as_ref().map(|a| a.1)
            ),
        );
        reset_tabs(&weak, cx).await;

        // C5: carets that cannot be placed (forced failure of the selection): no INSERT, the
        //     register is unchanged and the deletion of `c` is taken back.
        let c5_text = lines(5, |_| "abcd".to_owned());
        let _ = new_doc(&weak, cx, &c5_text).await;
        vi(&weak, cx, "yy").await;
        let c5_reg = weak.update_in(cx, |s, _, _| register(s)).ok().flatten();
        let c5_depth = weak.update_in(cx, |s, _, cx| state(s, cx).3).unwrap_or(0);
        super::vi_mode::FAIL_NEXT_BLOCK_PLACEMENT
            .store(true, std::sync::atomic::Ordering::SeqCst);
        vi(&weak, cx, "\u{16}jlc").await;
        let c5_c = settle(&weak, cx).await;
        let c5_c_meta = weak
            .update_in(cx, |s, _, _| (register(s), mode(s), notice(s)))
            .ok();
        super::vi_mode::FAIL_NEXT_BLOCK_PLACEMENT
            .store(true, std::sync::atomic::Ordering::SeqCst);
        // Phase 8-8-7-R2 (R1-IA-01): a refused block command now stays in VISUAL BLOCK (it
        // used to leave it for NORMAL); Esc first so the next block starts from NORMAL as it
        // did, instead of Ctrl+V ending the block. The checks below are unchanged.
        vi(&weak, cx, "\u{1b}").await;
        vi(&weak, cx, "\u{16}jlI").await;
        let c5_i = settle(&weak, cx).await;
        let c5_i_meta = weak
            .update_in(cx, |s, _, _| (register(s), mode(s)))
            .ok();
        super::vi_mode::FAIL_NEXT_BLOCK_PLACEMENT
            .store(false, std::sync::atomic::Ordering::SeqCst);
        r.check(
            "C5_PLACEMENT_FAILURE_NO_INSERT_NO_PARTIAL",
            c5_c.0 == c5_text
                && c5_c.3 == c5_depth
                && c5_c_meta.as_ref().is_some_and(|(reg, m, msg)| {
                    *reg == c5_reg && *m != ViMode::Insert && msg.contains("置けなかった")
                })
                && c5_i.0 == c5_text
                && c5_i_meta
                    .as_ref()
                    .is_some_and(|(reg, m)| *reg == c5_reg && *m != ViMode::Insert),
            format!(
                "c=[{}] c_meta={:?} i=[{}] i_mode={:?}",
                short(&c5_c),
                c5_c_meta.as_ref().map(|m| (m.0 == c5_reg, m.1, m.2.clone())),
                short(&c5_i),
                c5_i_meta.as_ref().map(|m| (m.0 == c5_reg, m.1))
            ),
        );
        reset_tabs(&weak, cx).await;

        // ================================================================ IA-05
        // D1: block yank over 1000 / 10000 / 50000 rows: the key returns quickly (2000 rows and
        //     more are copied in the background) and the register gets every row.
        let wide = lines(50_001, |i| format!("行{i:06} line text 日本語 0123456789"));
        let _ = new_doc(&weak, cx, &wide).await;
        let mut d1_ok = true;
        let mut d1_detail = String::new();
        for rows in [1_000usize, 10_000, 50_000] {
            vi(&weak, cx, &format!("gg\u{16}{}j3e", rows - 1)).await;
            let rss0 = rss_kib();
            let started = Instant::now();
            let took = send(&weak, cx, char_key("y")).await;
            let gap = wait_idle_gap(&weak, cx).await;
            let total = started.elapsed();
            let rss1 = rss_kib();
            let got = weak
                .update_in(cx, |s, _, _| (register(s), mode(s)))
                .ok();
            // Rows 0.. of the block: the first 3 words of each line ("行000000 line text").
            let want: Vec<String> = (0..rows).map(|i| format!("行{i:06} line text")).collect();
            let want = want.join("\n");
            let ok = took < Duration::from_millis(100)
                && got.as_ref().is_some_and(|(reg, m)| reg.as_deref() == Some(want.as_str()) && *m == ViMode::Normal);
            d1_ok &= ok;
            d1_detail.push_str(&format!(
                " rows{rows}={ok}(key {:.1}ms, total {:.0}ms, reg_len {:?})",
                took.as_secs_f64() * 1000.0,
                total.as_secs_f64() * 1000.0,
                got.as_ref().and_then(|g| g.0.as_ref().map(|t| t.len()))
            ));
            let apply_ms = super::vi_mode::LAST_BLOCK_APPLY_US.swap(0, std::sync::atomic::Ordering::SeqCst) as f64 / 1000.0;
            let gap_ms = gap.as_secs_f64() * 1000.0;
            d1_ok &= apply_ms < 100.0 && gap_ms < 100.0;
            r.measure(
                &format!("D1_BLOCK_YANK_{rows}"),
                format!(
                    "key_ms={:.2} gui_apply_ms={apply_ms:.2} max_gui_gap_ms={gap_ms:.1} until_register_ms={:.1} rss_kib_before={rss0:?} rss_kib_after={rss1:?}",
                    took.as_secs_f64() * 1000.0,
                    total.as_secs_f64() * 1000.0
                ),
            );
            let _ = settle(&weak, cx).await;
        }
        r.check("D1_LARGE_BLOCK_YANK_RETURNS_AND_COPIES_ALL", d1_ok, d1_detail);

        // D2: a pending yank: another key is refused, Esc cancels, an edit or another tab drops
        //     the result; the register keeps what it had each time.
        super::vi_mode::BLOCK_YANK_TEST_DELAY_MS.store(400, std::sync::atomic::Ordering::SeqCst);
        vi(&weak, cx, "ggyy").await;
        let base_reg = weak.update_in(cx, |s, _, _| register(s)).ok().flatten();
        // (a) another key refused, then Esc cancels.
        vi(&weak, cx, "gg\u{16}2999jly").await;
        let a_pending = weak.update_in(cx, |s, _, _| s.vi.probe_yank_pending()).ok();
        let a_before = weak.update_in(cx, |s, _, cx| state(s, cx)).ok();
        vi(&weak, cx, "x").await;
        let a_after_x = weak
            .update_in(cx, |s, _, cx| (state(s, cx), notice(s)))
            .ok();
        vi(&weak, cx, "\u{1b}").await;
        pause(cx, 600).await;
        let a_end = weak
            .update_in(cx, |s, _, _| (register(s), s.vi.probe_yank_pending()))
            .ok();
        let d2a = a_pending == Some(true)
            && matches!((&a_before, &a_after_x), (Some(b), Some((st, msg))) if st == b && msg.contains("処理中"))
            && a_end == Some((base_reg.clone(), false));
        // (b) an edit while it copies: dropped.
        vi(&weak, cx, "\u{1b}gg\u{16}2999jly").await;
        let _ = weak.update_in(cx, |s, _, cx| {
            select(s, cx, vec![caret(0)]);
            insert(s, cx, "E");
        });
        pause(cx, 600).await;
        let b_end = weak
            .update_in(cx, |s, _, _| (register(s), s.vi.probe_yank_pending(), notice(s)))
            .ok();
        let d2b = b_end
            .as_ref()
            .is_some_and(|(reg, pending, msg)| *reg == base_reg && !pending && msg.contains("取りやめ"));
        // (c) another tab while it copies: dropped.
        let big_tab = weak.update_in(cx, |s, _, _| s.active).unwrap_or(0);
        let _ = new_doc(&weak, cx, "small\n").await;
        let small_tab = weak.update_in(cx, |s, _, _| s.active).unwrap_or(0);
        let _ = weak.update_in(cx, |s, w, cx| s.activate_tab(big_tab, w, cx));
        pause(cx, 50).await;
        vi(&weak, cx, "gg\u{16}2999jly").await;
        let _ = weak.update_in(cx, |s, w, cx| s.activate_tab(small_tab, w, cx));
        pause(cx, 600).await;
        let c_end = weak
            .update_in(cx, |s, _, cx| (register(s), s.vi.probe_yank_pending(), text(s, cx)))
            .ok();
        let d2c = c_end
            .as_ref()
            .is_some_and(|(reg, pending, t)| *reg == base_reg && !pending && t == "small\n");
        // (d) Vi turned off while a large block delete is planned: nothing is deleted.
        let _ = weak.update_in(cx, |s, w, cx| s.activate_tab(big_tab, w, cx));
        pause(cx, 50).await;
        let d_before = weak.update_in(cx, |s, _, cx| state(s, cx)).ok();
        vi(&weak, cx, "gg\u{16}2999jld").await;
        let _ = weak.update_in(cx, |s, _, cx| s.toggle_vi_mode(cx));
        pause(cx, 600).await;
        let _ = settle(&weak, cx).await;
        let d_end = weak
            .update_in(cx, |s, _, cx| (state(s, cx), s.vi.enabled, s.vi.probe_yank_pending()))
            .ok();
        let d2d = matches!((&d_before, &d_end), (Some(b), Some((st, false, false))) if st.0 == b.0);
        let _ = weak.update_in(cx, |s, _, cx| set_vi(s, true, cx));
        super::vi_mode::BLOCK_YANK_TEST_DELAY_MS.store(0, std::sync::atomic::Ordering::SeqCst);
        r.check(
            "D2_PENDING_YANK_REFUSE_CANCEL_DROP",
            d2a && d2b && d2c && d2d,
            format!(
                "refuse_and_esc={d2a} edit_drops={d2b} tab_drops={d2c} vi_off_drops={d2d} pending={a_pending:?} b={:?}",
                b_end.as_ref().map(|b| (b.0 == base_reg, b.1, b.2.clone()))
            ),
        );
        reset_tabs(&weak, cx).await;

        // D3: block delete over 1000 / 10000 / 50000 rows: the key returns quickly, every row
        //     loses its block, `u` restores the text.
        let _ = new_doc(&weak, cx, &wide).await;
        let mut d3_ok = true;
        let mut d3_detail = String::new();
        for rows in [1_000usize, 10_000, 50_000] {
            vi(&weak, cx, &format!("gg\u{16}{}j3e", rows - 1)).await;
            let started = Instant::now();
            let took = send(&weak, cx, char_key("d")).await;
            let gap = wait_idle_gap(&weak, cx).await;
            let deleted = settle(&weak, cx).await;
            let d3_apply = super::vi_mode::LAST_BLOCK_APPLY_US.swap(0, std::sync::atomic::Ordering::SeqCst) as f64 / 1000.0;
            let total = started.elapsed();
            let cut = deleted.0.lines().take(rows).all(|l| l.ends_with(" 日本語 0123456789") && !l.contains("line text"));
            let kept = deleted.0.lines().nth(rows).is_some_and(|l| l.contains("line text"));
            vi(&weak, cx, "u").await;
            let undone = settle(&weak, cx).await;
            let gap_ms = gap.as_secs_f64() * 1000.0;
            let ok = took < Duration::from_millis(100)
                && gap_ms < 100.0
                && cut
                && kept
                && undone.0 == wide;
            d3_ok &= ok;
            d3_detail.push_str(&format!(
                " rows{rows}={ok}(key {:.1}ms, total {:.0}ms, cut={cut} kept={kept} undo={})",
                took.as_secs_f64() * 1000.0,
                total.as_secs_f64() * 1000.0,
                undone.0 == wide
            ));
            r.measure(
                &format!("D3_BLOCK_DELETE_{rows}"),
                format!(
                    "key_ms={:.2} gui_apply_ms={:.2} max_gui_gap_ms={gap_ms:.1} until_done_ms={:.0}",
                    took.as_secs_f64() * 1000.0,
                    d3_apply,
                    total.as_secs_f64() * 1000.0
                ),
            );
        }
        r.check("D3_LARGE_BLOCK_DELETE_RETURNS", d3_ok, d3_detail);
        reset_tabs(&weak, cx).await;

        // ================================================================ IA-06
        // E1: in VISUAL modes the status position is the Vi cursor; elsewhere the caret.
        let _ = new_doc(&weak, cx, "abcdef\nghijkl\n").await;
        let pos = |s: &Shell, cx: &Context<Shell>| {
            s.vi_status_position(cx)
                .unwrap_or_else(|| selections(s, cx).first().map_or(BytePos(0), |x| x.head))
        };
        vi(&weak, cx, "vll").await;
        let e_v = weak.update_in(cx, |s, _, cx| pos(s, cx)).ok();
        vi(&weak, cx, "\u{1b}Vj").await;
        let e_line = weak.update_in(cx, |s, _, cx| pos(s, cx)).ok();
        vi(&weak, cx, "\u{1b}gg\u{16}jl").await;
        let e_block = weak.update_in(cx, |s, _, cx| pos(s, cx)).ok();
        vi(&weak, cx, "\u{1b}").await;
        let e_normal = weak
            .update_in(cx, |s, _, cx| (s.vi_status_position(cx), pos(s, cx)))
            .ok();
        r.check(
            "E1_VISUAL_STATUS_FOLLOWS_VI_CURSOR",
            e_v == Some(BytePos(2))
                && e_line == Some(BytePos(9))
                && e_block == Some(BytePos(8))
                && e_normal.is_some_and(|(vi_pos, _)| vi_pos.is_none()),
            format!("v={e_v:?} V={e_line:?} block={e_block:?} normal={e_normal:?}"),
        );
        reset_tabs(&weak, cx).await;

        let _ = weak.update_in(cx, |s, _, cx| set_vi(s, false, cx));
        let mut report = r.lines.join("\n");
        report.push_str(&format!(
            "\nP8_8_7_R1_STATUS={}\n",
            if r.pass { "PASS" } else { "FAIL" }
        ));
        super::harness::finish(&weak, cx, &state_path, &report, r.pass);
    })
    .detach();
}
