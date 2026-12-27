// SPDX-License-Identifier: Apache-2.0

//! Phase 8-8-7-R2 GUI verification (`#[cfg(feature = "gui-test")]` ONLY): the last limited
//! fixes of the Vi mode after the R1 independent re-audit.
//!
//! - R1-IA-01: a VISUAL BLOCK change (`c`), insert (`I`) or append (`A`) whose carets cannot
//!   all be placed is refused with nothing changed: text, revision, dirty state, the undo and
//!   redo history (depths and what undo and redo actually do), selections, the rectangle, and
//!   the Vi mode, cursor, anchor and register are compared before and after. Synchronous and
//!   background paths; a failure on one row only; a background plan cancelled or outdated;
//!   the normal change, insert and append with undo and redo.
//! - R1-IA-02: background block plans: how many are queued or running at once (cancelled ones
//!   included) over 10 and 100 start/cancel cycles, a retry right after a cancel, another tab,
//!   an edit, Vi off; peak and final RSS; the time to quit while one runs.
//!
//! Keys go through `Window::dispatch_keystroke` (the real interceptor, key bindings and input
//! handler). Failures are injected only by gui-test hooks. The process exits with status 1
//! when a check fails; the report ends with `P8_8_7_R2_STATUS=PASS|FAIL`.

use std::path::PathBuf;
use std::sync::atomic::Ordering::SeqCst;
use std::time::{Duration, Instant};

use gpui::{AsyncWindowContext, Context, Keystroke, WeakEntity};
use momiji_core::Selection;
use momiji_core::vi_parse::ViMode;

use super::Shell;
use super::a6_harness::wait_for;
use super::editor::EditorAction;
use super::p8_8_7_harness::{
    caret, char_key, focus_editor, named, new_doc, notice, pause, reset_tabs, select, set_vi, text,
    vi,
};
use super::vi_mode::{
    BLOCK_PLANS_LIVE, BLOCK_PLANS_PEAK, BLOCK_YANK_TEST_DELAY_MS, DROP_ONE_BLOCK_CARET,
    FAIL_NEXT_BLOCK_PLACEMENT,
};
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
            "P8_8_7_R2_{id}={} {detail}",
            if ok { "PASS" } else { "FAIL" }
        ));
        let partial = self.state_path.with_file_name("fixture.partial");
        let _ = std::fs::write(partial, self.lines.join("\n"));
    }

    fn measure(&mut self, id: &str, value: String) {
        self.lines.push(format!("P8_8_7_R2_MEASURE_{id}={value}"));
    }
}

/// Everything a refused block command must leave as it was.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Full {
    text: String,
    revision: String,
    dirty: bool,
    undo: usize,
    redo: usize,
    selections: Vec<Selection>,
    rectangle: String,
    vi: String,
}

fn full(s: &Shell, cx: &Context<Shell>) -> Full {
    let ed = s.editor.read(cx);
    let st = ed.app.view_state(ed.view).ok();
    Full {
        text: text(s, cx),
        revision: format!("{:?}", st.as_ref().map(|st| st.revision)),
        dirty: st.as_ref().is_some_and(|st| st.dirty),
        undo: st.as_ref().map_or(0, |st| st.undo_depth),
        redo: st.as_ref().map_or(0, |st| st.redo_depth),
        selections: st.map(|st| st.selections).unwrap_or_default(),
        rectangle: format!("{:?}", ed.probe_rectangle()),
        vi: s.vi.probe_full(),
    }
}

/// The fields that differ (empty: identical).
fn differ(a: &Full, b: &Full) -> String {
    let mut out = Vec::new();
    if a.text != b.text {
        out.push(format!("text({}->{})", a.text.len(), b.text.len()));
    }
    if a.revision != b.revision {
        out.push("revision".to_owned());
    }
    if a.dirty != b.dirty {
        out.push(format!("dirty({}->{})", a.dirty, b.dirty));
    }
    if a.undo != b.undo {
        out.push(format!("undo({}->{})", a.undo, b.undo));
    }
    if a.redo != b.redo {
        out.push(format!("redo({}->{})", a.redo, b.redo));
    }
    if a.selections != b.selections {
        out.push(format!(
            "selections({}->{})",
            a.selections.len(),
            b.selections.len()
        ));
    }
    if a.rectangle != b.rectangle {
        out.push("rectangle".to_owned());
    }
    if a.vi != b.vi {
        out.push(format!("vi[{}]->[{}]", a.vi, b.vi));
    }
    out.join(",")
}

fn short(f: &Full) -> String {
    format!(
        "len={} dirty={} undo={} redo={} sels={}",
        f.text.len(),
        f.dirty,
        f.undo,
        f.redo,
        f.selections.len()
    )
}

fn route(s: &mut Shell, w: &mut gpui::Window, cx: &mut Context<Shell>, forward: bool) {
    let action = if forward {
        EditorAction::Redo
    } else {
        EditorAction::Undo
    };
    s.route(action, w, cx);
}

async fn settle(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) -> Full {
    let _ = wait_for(weak, cx, |s, _, cx| {
        (!s.editor.read(cx).bulk_running() && !s.vi.probe_yank_pending()).then_some(())
    })
    .await;
    let mut last: Option<Full> = None;
    let mut stable = 0;
    for _ in 0..400 {
        let now = weak
            .update_in(cx, |s, _, cx| {
                (full(s, cx), s.editor.read(cx).bulk_running())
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
        if stable >= 4 {
            break;
        }
        pause(cx, 20).await;
    }
    last.unwrap_or_default()
}

/// What undo and redo do from here (the editor's own commands, so the Vi state is not
/// involved): the text after one undo and back, and after one redo and back. Leaves the text
/// where it was.
async fn history(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) -> Vec<String> {
    let st = settle(weak, cx).await;
    let mut out = Vec::new();
    if st.undo > 0 {
        let _ = weak.update_in(cx, |s, w, cx| route(s, w, cx, false));
        out.push(format!("u:{}", settle(weak, cx).await.text));
        let _ = weak.update_in(cx, |s, w, cx| route(s, w, cx, true));
        out.push(format!("u-back:{}", settle(weak, cx).await.text));
    }
    if st.redo > 0 {
        let _ = weak.update_in(cx, |s, w, cx| route(s, w, cx, true));
        out.push(format!("r:{}", settle(weak, cx).await.text));
        let _ = weak.update_in(cx, |s, w, cx| route(s, w, cx, false));
        out.push(format!("r-back:{}", settle(weak, cx).await.text));
    }
    out.push(format!("depths:{}/{}", st.undo, st.redo));
    out
}

/// Sends `keys` inside one update (no background result can come back in between).
async fn keys_now(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext, keys: &str) {
    focus_editor(weak, cx).await;
    let keys: Vec<Keystroke> = keys
        .chars()
        .map(|c| match c {
            '\u{1b}' => named("escape"),
            '\u{16}' => named("ctrl-v"),
            c => char_key(&c.to_string()),
        })
        .collect();
    let _ = cx.update(|w, app| {
        for k in keys {
            w.dispatch_keystroke(k, app);
        }
    });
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

/// `n` separate edits at the end of the text (one undo step each).
fn steps(s: &mut Shell, cx: &mut Context<Shell>, n: usize, prefix: &str) {
    for i in 0..n {
        let end = text(s, cx).len();
        select(s, cx, vec![caret(end)]);
        insert(s, cx, &format!("{prefix}{i},"));
    }
}

fn lines(n: usize, f: impl Fn(usize) -> String) -> String {
    let mut t = String::new();
    for i in 0..n {
        t.push_str(&f(i));
        t.push('\n');
    }
    t
}

fn mode(s: &Shell) -> ViMode {
    s.vi.probe().0
}

fn register(s: &Shell) -> Option<String> {
    s.vi.probe().2.map(|r| r.text.clone())
}

use super::test_os::rss_kib;

/// Waits (up to 30 s) until no background block plan is queued or running.
async fn wait_plans_ended(cx: &mut AsyncWindowContext) -> bool {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if BLOCK_PLANS_LIVE.load(SeqCst) == 0 {
            return true;
        }
        pause(cx, 10).await;
    }
    false
}

#[derive(Clone, Copy, Debug)]
enum Hook {
    /// No caret of the block can be placed.
    Fail,
    /// The caret of one row (the first) cannot be placed.
    DropOne,
}

fn arm(hook: Hook) {
    match hook {
        Hook::Fail => FAIL_NEXT_BLOCK_PLACEMENT.store(true, SeqCst),
        Hook::DropOne => DROP_ONE_BLOCK_CARET.store(true, SeqCst),
    }
}

fn disarm() {
    FAIL_NEXT_BLOCK_PLACEMENT.store(false, SeqCst);
    DROP_ONE_BLOCK_CARET.store(false, SeqCst);
}

/// A refused block command: from NORMAL at the start of the document, `enter` selects the
/// block, then `op` runs with `hook` armed. Everything must be as before, undo and redo must
/// do what they did before, and the refusal is announced.
async fn refused(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    r: &mut Report,
    id: &str,
    enter: &str,
    op: &str,
    hook: Hook,
) {
    let before_history = history(weak, cx).await;
    let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![caret(0)]));
    vi(weak, cx, "\u{1b}").await;
    vi(weak, cx, enter).await;
    let before = settle(weak, cx).await;
    let before_mode = weak.update_in(cx, |s, _, _| mode(s)).ok();
    arm(hook);
    vi(weak, cx, op).await;
    let after = settle(weak, cx).await;
    disarm();
    let msg = weak
        .update_in(cx, |s, _, _| notice(s))
        .ok()
        .unwrap_or_default();
    let after_history = history(weak, cx).await;
    let diff = differ(&before, &after);
    let ok = diff.is_empty()
        && before_mode == Some(ViMode::VisualBlock)
        && before_history == after_history
        && msg.contains("置けなかった");
    r.check(
        id,
        ok,
        format!(
            "before=[{}] after=[{}] diff=[{}] history_same={} history_steps={} notice={msg:?}",
            short(&before),
            short(&after),
            diff,
            before_history == after_history,
            before_history.len()
        ),
    );
}

pub(super) fn run(state_path: PathBuf, window: &mut gpui::Window, cx: &mut Context<Shell>) {
    cx.spawn_in(window, async move |weak, cx| {
        let root = state_path
            .parent()
            .expect("validated fixture path")
            .join("p887r2");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::create_dir_all(&root);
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
        let five = lines(5, |_| "abcd".to_owned());

        // ================================================================ R1-IA-01
        // A1 / A2 / A3: `c`, `I`, `A` on a 3-row block of an edited (dirty) document with two
        //     undo steps; no caret can be placed.
        for (id, op) in [
            ("A1_BLOCK_CHANGE_FAILURE_KEEPS_ALL", "c"),
            ("A2_BLOCK_INSERT_FAILURE_KEEPS_ALL", "I"),
            ("A3_BLOCK_APPEND_FAILURE_KEEPS_ALL", "A"),
        ] {
            let _ = new_doc(&weak, cx, &five).await;
            let _ = weak.update_in(cx, |s, _, cx| steps(s, cx, 2, "e"));
            refused(&weak, cx, &mut r, id, "\u{16}jjl", op, Hook::Fail).await;
            reset_tabs(&weak, cx).await;
        }

        // A4: an existing redo step must stay the redo step (the failed change neither clears
        //     it nor becomes it).
        for (id, op) in [
            ("A4_EXISTING_REDO_KEPT_CHANGE", "c"),
            ("A4_EXISTING_REDO_KEPT_INSERT", "I"),
        ] {
            let _ = new_doc(&weak, cx, &five).await;
            let _ = weak.update_in(cx, |s, w, cx| {
                steps(s, cx, 3, "e");
                route(s, w, cx, false);
            });
            refused(&weak, cx, &mut r, id, "\u{16}jjl", op, Hook::Fail).await;
            reset_tabs(&weak, cx).await;
        }

        // A5: a saved, unchanged file (not dirty, no history).
        {
            let path = root.join("a5-saved.txt");
            let _ = std::fs::write(&path, &five);
            let p = path.clone();
            let _ = weak.update_in(cx, |s, w, cx| s.open_path_in_new_tab(p, None, None, w, cx));
            let opened = wait_for(&weak, cx, |s, _, cx| {
                let view = s.editor.read(cx).view;
                let at = s.editor.read(cx).app.document_path(view).ok().flatten()?;
                (at == path && text(s, cx) == five).then_some(())
            })
            .await
            .is_some();
            let clean = weak
                .update_in(cx, |s, _, cx| full(s, cx))
                .ok()
                .is_some_and(|f| !f.dirty && f.undo == 0 && f.redo == 0);
            r.check(
                "A5_SAVED_FILE_OPENED_CLEAN",
                opened && clean,
                format!("opened={opened} clean={clean}"),
            );
            refused(
                &weak,
                cx,
                &mut r,
                "A5_SAVED_FILE_FAILURE_STAYS_CLEAN",
                "\u{16}jjl",
                "c",
                Hook::Fail,
            )
            .await;
            reset_tabs(&weak, cx).await;
        }

        // A6: a dirty document with undo and redo, tabs, wide characters and an emoji.
        {
            let wide = lines(6, |i| format!("日本\tab{i}😀x"));
            let _ = new_doc(&weak, cx, &wide).await;
            let _ = weak.update_in(cx, |s, w, cx| {
                steps(s, cx, 2, "語");
                route(s, w, cx, false);
            });
            refused(
                &weak,
                cx,
                &mut r,
                "A6_DIRTY_WIDE_TEXT_FAILURE_KEEPS_ALL",
                "\u{16}jjjll",
                "c",
                Hook::Fail,
            )
            .await;
            reset_tabs(&weak, cx).await;
        }

        // A7: only one row's caret cannot be placed: the whole command is refused (no change
        //     on the other rows, no INSERT with fewer cursors).
        for (id, op) in [
            ("A7_ONE_ROW_FAILS_CHANGE_REFUSED", "c"),
            ("A7_ONE_ROW_FAILS_INSERT_REFUSED", "I"),
            ("A7_ONE_ROW_FAILS_APPEND_REFUSED", "A"),
        ] {
            let _ = new_doc(&weak, cx, &five).await;
            let _ = weak.update_in(cx, |s, _, cx| steps(s, cx, 1, "e"));
            refused(&weak, cx, &mut r, id, "\u{16}jjl", op, Hook::DropOne).await;
            reset_tabs(&weak, cx).await;
        }

        // A8: the background path (3000 rows: the block is planned in the background and its
        //     edits run as a background bulk edit).
        let rows3k = lines(3_000, |i| format!("row{i:05} abcdef"));
        for (id, hook) in [
            ("A8_BACKGROUND_CHANGE_FAILURE_KEEPS_ALL", Hook::Fail),
            ("A8_BACKGROUND_CHANGE_ONE_ROW_FAILS_REFUSED", Hook::DropOne),
        ] {
            let _ = new_doc(&weak, cx, &rows3k).await;
            let _ = weak.update_in(cx, |s, w, cx| {
                steps(s, cx, 2, "e");
                route(s, w, cx, false);
            });
            refused(&weak, cx, &mut r, id, "\u{16}Gl", "c", hook).await;
            reset_tabs(&weak, cx).await;
        }

        // A9: a background `c` while its plan is still being made: Esc, an edit, another tab.
        //     Nothing of the change is applied; the edit and the history stay what they are.
        BLOCK_YANK_TEST_DELAY_MS.store(300, SeqCst);
        for case in ["escape", "edit", "tab"] {
            let _ = new_doc(&weak, cx, &rows3k).await;
            vi(&weak, cx, "yy").await;
            let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![caret(0)]));
            vi(&weak, cx, "\u{1b}\u{16}Gl").await;
            let before = settle(&weak, cx).await;
            let reg_before = weak.update_in(cx, |s, _, _| register(s)).ok().flatten();
            let doc_tab = weak.update_in(cx, |s, _, _| s.active).unwrap_or(0);
            keys_now(&weak, cx, "c").await;
            let pending = weak.update_in(cx, |s, _, _| s.vi.probe_yank_pending()).unwrap_or(false);
            let mut expected = before.text.clone();
            match case {
                "escape" => keys_now(&weak, cx, "\u{1b}").await,
                "edit" => {
                    let _ = weak.update_in(cx, |s, _, cx| {
                        let end = text(s, cx).len();
                        select(s, cx, vec![caret(end)]);
                        insert(s, cx, "Z");
                    });
                    expected.push('Z');
                }
                _ => {
                    let _ = weak.update_in(cx, |s, w, cx| s.new_tab(w, cx));
                    pause(cx, 50).await;
                    let _ = weak.update_in(cx, |s, w, cx| s.activate_tab(doc_tab, w, cx));
                }
            }
            let ended = wait_plans_ended(cx).await;
            let after = settle(&weak, cx).await;
            let (m, reg) = weak
                .update_in(cx, |s, _, _| (mode(s), register(s)))
                .ok()
                .unwrap_or((ViMode::Normal, None));
            let undo_ok = if case == "edit" {
                after.undo == before.undo + 1
            } else {
                after.undo == before.undo && after.redo == before.redo
            };
            let ok = pending
                && ended
                && after.text == expected
                && reg == reg_before
                && m != ViMode::Insert
                && undo_ok
                && (case != "escape" || differ(&before, &after).is_empty());
            r.check(
                &format!("A9_BACKGROUND_PLAN_{}_NOTHING_APPLIED", case.to_uppercase()),
                ok,
                format!(
                    "pending={pending} ended={ended} text_ok={} register_same={} mode={m:?} undo_ok={undo_ok} diff=[{}]",
                    after.text == expected,
                    reg == reg_before,
                    differ(&before, &after)
                ),
            );
            reset_tabs(&weak, cx).await;
        }
        BLOCK_YANK_TEST_DELAY_MS.store(0, SeqCst);

        // A10: the normal block change, insert and append, typed text on every row, undo and
        //      redo through Vi.
        for (id, enter, op, typed, expect_rows) in [
            ("A10_BLOCK_CHANGE_OK", "\u{16}jjl", "c", "Z", "Zcd"),
            ("A10_BLOCK_INSERT_OK", "\u{16}jj", "I", "Y", "Yabcd"),
            ("A10_BLOCK_APPEND_OK", "\u{16}jjl", "A", "W", "abWcd"),
        ] {
            let _ = new_doc(&weak, cx, &five).await;
            vi(&weak, cx, enter).await;
            vi(&weak, cx, op).await;
            let in_insert = weak
                .update_in(cx, |s, _, cx| (mode(s), full(s, cx).selections.len()))
                .ok();
            vi(&weak, cx, typed).await;
            vi(&weak, cx, "\u{1b}").await;
            let edited = settle(&weak, cx).await;
            let want: String = (0..5)
                .map(|i| {
                    if i < 3 {
                        format!("{expect_rows}\n")
                    } else {
                        "abcd\n".to_owned()
                    }
                })
                .collect();
            // `c`: the typed text, then the change; `I` / `A`: the typed text only.
            let undos = if op == "c" { 2 } else { 1 };
            for _ in 0..undos {
                vi(&weak, cx, "u").await;
                let _ = settle(&weak, cx).await;
            }
            let undone = settle(&weak, cx).await;
            for _ in 0..undos {
                vi(&weak, cx, "\u{12}").await;
                let _ = settle(&weak, cx).await;
            }
            let redone = settle(&weak, cx).await;
            let undo_target = five.clone();
            let ok = in_insert == Some((ViMode::Insert, 3))
                && edited.text == want
                && undone.text == undo_target
                && redone.text == want;
            r.check(
                id,
                ok,
                format!(
                    "insert={in_insert:?} edited_ok={} undone_ok={} redone_ok={}",
                    edited.text == want,
                    undone.text == undo_target,
                    redone.text == want
                ),
            );
            reset_tabs(&weak, cx).await;
        }
        {
            let _ = new_doc(&weak, cx, &rows3k).await;
            vi(&weak, cx, "\u{16}Gl").await;
            vi(&weak, cx, "c").await;
            let _ = settle(&weak, cx).await;
            let in_insert = weak
                .update_in(cx, |s, _, cx| (mode(s), full(s, cx).selections.len()))
                .ok();
            vi(&weak, cx, "Q").await;
            vi(&weak, cx, "\u{1b}").await;
            let edited = settle(&weak, cx).await;
            let all_rows = edited.text.lines().count() == 3_000
                && edited.text.lines().all(|l| l.starts_with("Qw"));
            vi(&weak, cx, "u").await;
            let _ = settle(&weak, cx).await;
            vi(&weak, cx, "u").await;
            let undone = settle(&weak, cx).await;
            r.check(
                "A10_BACKGROUND_BLOCK_CHANGE_OK",
                in_insert == Some((ViMode::Insert, 3_000)) && all_rows && undone.text == rows3k,
                format!(
                    "insert={in_insert:?} all_rows={all_rows} undone_ok={}",
                    undone.text == rows3k
                ),
            );
            reset_tabs(&weak, cx).await;
        }

        // ================================================================ R1-IA-02
        let wide = lines(50_001, |i| format!("行{i:06} line text 日本語 0123456789"));
        // B1: 10 and 100 start / cancel cycles of a 50,000-row block yank, each cycle in one
        //     update (start, then Esc at once). At most one background plan may be queued or
        //     running at a time, cancelled ones included.
        for n in [10usize, 100] {
            let _ = new_doc(&weak, cx, &wide).await;
            vi(&weak, cx, "yy").await;
            let before = settle(&weak, cx).await;
            let reg_before = weak.update_in(cx, |s, _, _| register(s)).ok().flatten();
            let _ = wait_plans_ended(cx).await;
            BLOCK_PLANS_PEAK.store(0, SeqCst);
            let rss_start = rss_kib().unwrap_or(0);
            let mut rss_peak = rss_start;
            let mut refused = 0usize;
            let started = Instant::now();
            for i in 0..n {
                keys_now(&weak, cx, "\u{1b}gg\u{16}Gly\u{1b}").await;
                if weak
                    .update_in(cx, |s, _, _| notice(s).contains("前の矩形"))
                    .unwrap_or(false)
                {
                    refused += 1;
                }
                if i % 5 == 0 {
                    rss_peak = rss_peak.max(rss_kib().unwrap_or(0));
                }
                pause(cx, 1).await;
            }
            let cycles = started.elapsed();
            let ended = wait_plans_ended(cx).await;
            rss_peak = rss_peak.max(rss_kib().unwrap_or(0));
            vi(&weak, cx, "\u{1b}").await;
            let after = settle(&weak, cx).await;
            pause(cx, 300).await;
            let rss_end = rss_kib().unwrap_or(0);
            let reg_after = weak.update_in(cx, |s, _, _| register(s)).ok().flatten();
            let peak = BLOCK_PLANS_PEAK.load(SeqCst);
            let same = after.text == before.text
                && after.undo == before.undo
                && after.redo == before.redo
                && reg_after == reg_before;
            r.check(
                &format!("B1_{n}_CYCLES_AT_MOST_ONE_PLAN"),
                peak <= 1 && ended && same,
                format!(
                    "peak_live={peak} ended={ended} refused={refused} unchanged={same} cycles_ms={}",
                    cycles.as_millis()
                ),
            );
            r.measure(
                &format!("B1_{n}_CYCLES_RSS"),
                format!(
                    "start_mib={:.1} peak_sampled_mib={:.1} end_mib={:.1}",
                    rss_start as f64 / 1024.0,
                    rss_peak as f64 / 1024.0,
                    rss_end as f64 / 1024.0
                ),
            );
            reset_tabs(&weak, cx).await;
        }

        // B2: a retry right after a cancel, while the cancelled plan has not ended, is refused
        //     with a notice; once it has ended, the same command runs.
        {
            BLOCK_YANK_TEST_DELAY_MS.store(300, SeqCst);
            let _ = new_doc(&weak, cx, &wide).await;
            let _ = wait_plans_ended(cx).await;
            BLOCK_PLANS_PEAK.store(0, SeqCst);
            keys_now(&weak, cx, "gg\u{16}Gly\u{1b}").await;
            keys_now(&weak, cx, "y").await;
            let retry = weak
                .update_in(cx, |s, _, _| (notice(s), s.vi.probe_yank_pending()))
                .ok()
                .unwrap_or_default();
            let ended = wait_plans_ended(cx).await;
            BLOCK_YANK_TEST_DELAY_MS.store(0, SeqCst);
            keys_now(&weak, cx, "y").await;
            let _ = settle(&weak, cx).await;
            let reg_rows = weak
                .update_in(cx, |s, _, _| register(s).map(|t| t.lines().count()))
                .ok()
                .flatten();
            let peak = BLOCK_PLANS_PEAK.load(SeqCst);
            r.check(
                "B2_RETRY_WHILE_CANCELLED_PLAN_RUNS_REFUSED",
                retry.0.contains("前の矩形") && !retry.1 && ended && peak <= 1
                    && reg_rows == Some(50_001),
                format!(
                    "notice={:?} pending_after_retry={} ended={ended} peak_live={peak} register_rows={reg_rows:?}",
                    retry.0, retry.1
                ),
            );
            reset_tabs(&weak, cx).await;
        }

        // B3: Vi off while a plan runs: dropped, the plan ends, nothing changes.
        {
            BLOCK_YANK_TEST_DELAY_MS.store(300, SeqCst);
            let _ = new_doc(&weak, cx, &wide).await;
            vi(&weak, cx, "yy").await;
            let before = settle(&weak, cx).await;
            let reg_before = weak.update_in(cx, |s, _, _| register(s)).ok().flatten();
            keys_now(&weak, cx, "gg\u{16}Gld").await;
            let _ = weak.update_in(cx, |s, _, cx| set_vi(s, false, cx));
            let ended = wait_plans_ended(cx).await;
            let after = settle(&weak, cx).await;
            let _ = weak.update_in(cx, |s, _, cx| set_vi(s, true, cx));
            let reg_after = weak.update_in(cx, |s, _, _| register(s)).ok().flatten();
            BLOCK_YANK_TEST_DELAY_MS.store(0, SeqCst);
            r.check(
                "B3_VI_OFF_DURING_PLAN_NOTHING_APPLIED",
                ended
                    && after.text == before.text
                    && after.undo == before.undo
                    && reg_after == reg_before,
                format!(
                    "ended={ended} text_same={} undo_same={} register_same={}",
                    after.text == before.text,
                    after.undo == before.undo,
                    reg_after == reg_before
                ),
            );
            reset_tabs(&weak, cx).await;
        }

        // B4: measurement: block yank and block change over 10,000 and 50,000 rows; how long
        //     the key holds the GUI, the longest GUI gap until done, RSS.
        {
            let _ = new_doc(&weak, cx, &wide).await;
            for rows in [10_000usize, 50_000] {
                let rss0 = rss_kib().unwrap_or(0);
                vi(&weak, cx, "\u{1b}gg").await;
                vi(&weak, cx, "\u{16}").await;
                vi(&weak, cx, &format!("{}j", rows - 1)).await;
                vi(&weak, cx, "l").await;
                let t = Instant::now();
                keys_now(&weak, cx, "y").await;
                let key = t.elapsed();
                let mut gap = Duration::ZERO;
                let mut last = Instant::now();
                let mut rss_peak = rss0;
                while weak
                    .update_in(cx, |s, _, _| s.vi.probe_yank_pending())
                    .unwrap_or(false)
                {
                    let now = Instant::now();
                    gap = gap.max(now - last);
                    last = now;
                    rss_peak = rss_peak.max(rss_kib().unwrap_or(0));
                    cx.background_executor()
                        .timer(Duration::from_millis(4))
                        .await;
                }
                let total = t.elapsed();
                r.measure(
                    &format!("B4_BLOCK_YANK_{rows}"),
                    format!(
                        "key_ms={:.2} max_gui_gap_ms={:.1} until_done_ms={:.0} rss_start_mib={:.1} rss_peak_sampled_mib={:.1}",
                        key.as_secs_f64() * 1000.0,
                        gap.as_secs_f64() * 1000.0,
                        total.as_secs_f64() * 1000.0,
                        rss0 as f64 / 1024.0,
                        rss_peak as f64 / 1024.0
                    ),
                );
            }
            reset_tabs(&weak, cx).await;
        }

        // B6: measurement of the changed paths: a VISUAL BLOCK change that succeeds (sync under
        //     2,000 rows, background above), one refused over the cursor limit, one whose
        //     placement fails in the background, and the undo of a large change. How long the
        //     key holds the GUI, the longest GUI gap until done, sampled RSS.
        {
            async fn measure_op(
                weak: &WeakEntity<Shell>,
                cx: &mut AsyncWindowContext,
                r: &mut Report,
                id: &str,
                rows: usize,
                op: &str,
                hook: Option<Hook>,
            ) {
                vi(weak, cx, "\u{1b}").await;
                let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![caret(0)]));
                vi(weak, cx, "\u{1b}gg").await;
                if rows > 0 {
                    vi(weak, cx, "\u{16}").await;
                    vi(weak, cx, &format!("{}j", rows - 1)).await;
                    vi(weak, cx, "l").await;
                }
                if let Some(hook) = hook {
                    arm(hook);
                }
                let rss0 = rss_kib().unwrap_or(0);
                let t = Instant::now();
                keys_now(weak, cx, op).await;
                let key = t.elapsed();
                let mut gap = Duration::ZERO;
                let mut last = Instant::now();
                let mut rss_peak = rss0;
                while weak
                    .update_in(cx, |s, _, cx| {
                        s.vi.probe_yank_pending() || s.editor.read(cx).bulk_running()
                    })
                    .unwrap_or(false)
                {
                    let now = Instant::now();
                    gap = gap.max(now - last);
                    last = now;
                    rss_peak = rss_peak.max(rss_kib().unwrap_or(0));
                    cx.background_executor()
                        .timer(Duration::from_millis(4))
                        .await;
                }
                let total = t.elapsed();
                disarm();
                let state = weak
                    .update_in(cx, |s, _, cx| {
                        let sels = s
                            .editor
                            .read(cx)
                            .app
                            .view_state(s.editor.read(cx).view)
                            .map(|v| v.selections.len())
                            .unwrap_or(0);
                        (mode(s), sels)
                    })
                    .ok();
                r.measure(
                    id,
                    format!(
                        "key_ms={:.2} max_gui_gap_ms={:.1} until_done_ms={:.0} rss_start_mib={:.1} rss_peak_sampled_mib={:.1} end={:?}",
                        key.as_secs_f64() * 1000.0,
                        gap.as_secs_f64() * 1000.0,
                        total.as_secs_f64() * 1000.0,
                        rss0 as f64 / 1024.0,
                        rss_peak as f64 / 1024.0,
                        state
                    ),
                );
            }
            let big = lines(12_000, |i| format!("行{i:06} line text 日本語 0123456789"));
            for (rows, label) in [(1_000usize, "1000_SYNC"), (3_000, "3000_BG"), (10_000, "10000_BG")] {
                let _ = new_doc(&weak, cx, &big).await;
                measure_op(&weak, cx, &mut r, &format!("B6_BLOCK_CHANGE_{label}"), rows, "c", None).await;
                vi(&weak, cx, "\u{1b}").await;
                measure_op(&weak, cx, &mut r, &format!("B6_UNDO_AFTER_CHANGE_{label}"), 0, "u", None).await;
                reset_tabs(&weak, cx).await;
            }
            let _ = new_doc(&weak, cx, &big).await;
            measure_op(&weak, cx, &mut r, "B6_REFUSED_OVER_LIMIT_10001", 10_001, "c", None).await;
            measure_op(&weak, cx, &mut r, "B6_PLACEMENT_FAILURE_10000_BG", 10_000, "c", Some(Hook::Fail)).await;
            measure_op(&weak, cx, &mut r, "B6_PLACEMENT_FAILURE_1000_SYNC", 1_000, "c", Some(Hook::Fail)).await;
            reset_tabs(&weak, cx).await;
        }

        // B5: an outdated plan result after a refusal does not change anything later: a
        //     cancelled change, then a normal command, then the late result.
        {
            BLOCK_YANK_TEST_DELAY_MS.store(300, SeqCst);
            let _ = new_doc(&weak, cx, &rows3k).await;
            keys_now(&weak, cx, "\u{16}Glc\u{1b}").await;
            vi(&weak, cx, "\u{1b}").await;
            vi(&weak, cx, "x").await;
            let after_x = settle(&weak, cx).await;
            let ended = wait_plans_ended(cx).await;
            pause(cx, 100).await;
            let later = settle(&weak, cx).await;
            BLOCK_YANK_TEST_DELAY_MS.store(0, SeqCst);
            let m = weak.update_in(cx, |s, _, _| mode(s)).ok();
            r.check(
                "B5_LATE_CANCELLED_PLAN_NOT_APPLIED",
                ended && differ(&after_x, &later).is_empty() && m != Some(ViMode::Insert),
                format!("ended={ended} diff=[{}] mode={m:?}", differ(&after_x, &later)),
            );
            reset_tabs(&weak, cx).await;
        }

        // ================================================================ end
        let mut report = r.lines.join("\n");
        report.push_str(&format!(
            "\nP8_8_7_R2_STATUS={}\n",
            if r.pass { "PASS" } else { "FAIL" }
        ));
        if !r.pass {
            super::harness::finish(&weak, cx, &state_path, &report, false);
            return;
        }
        // Q: quit (the app's own quit request, as the menu) while a background block plan
        //    is still being made (held 3 s by the test delay). The time from the request to
        //    the process exit is measured by the runner from the epoch below.
        let _ = new_doc(&weak, cx, &wide).await;
        BLOCK_YANK_TEST_DELAY_MS.store(3_000, SeqCst);
        keys_now(&weak, cx, "gg\u{16}Gly").await;
        let live = BLOCK_PLANS_LIVE.load(SeqCst);
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        report.push_str(&format!(
            "P8_8_7_R2_QUIT_DURING_PLAN=REQUESTED live={live}\nrequest_unix_ms={at}\n"
        ));
        if std::fs::write(&state_path, &report).is_err() {
            std::process::exit(3);
        }
        super::set_quit_prompt_answer(Some(1));
        let _ = weak.update_in(cx, |s, w, cx| s.request_quit(w, cx));
        // The window is gone; the application quits when its last window closes. If it did
        // not, end here so the runner sees a long exit instead of a hang.
        pause(cx, 15_000).await;
        std::process::exit(4);
    })
    .detach();
}
