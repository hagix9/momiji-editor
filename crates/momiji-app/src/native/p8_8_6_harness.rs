// SPDX-License-Identifier: Apache-2.0

//! Phase 8-8-6 GUI verification (`#[cfg(feature = "gui-test")]` ONLY).
//!
//! Runs inside the real Shell window and drives the production paths: multiple cursors
//! (B), keyboard rectangles (C), a composition committed to several places (D), the
//! background bulk edit with its discard conditions and cancellation (E/F), many-caret paste
//! (G) and the key bindings of the new commands (H). Keys go through the real keymap
//! (`Window::dispatch_keystroke`). The clipboard is the isolated store of a gui-test build
//! (`native::clipboard`): the user's clipboard is never read or changed. Real IME, real menus
//! and real mouse input are verified in the real GUI acceptance, not here.
//!
//! The process exits with status 1 when any check fails; the report ends with
//! `P8_8_6_STATUS=PASS|FAIL`.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui::{
    Action, AsyncWindowContext, Context, EntityInputHandler, KeyContext, Keystroke, WeakEntity,
    Window,
};
use momiji_core::{BytePos, Selection};

use super::a6_harness::wait_for;
use super::editor::EditorAction;
use super::tab_ops::{self, CloseSet};
use super::{CursorCommand, Shell};
use crate::settings::Language;
use crate::{CommandArgs, CommandId, SaveStatus, ViewId};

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
        let partial = self.state_path.with_file_name("fixture.partial");
        let _ = std::fs::write(partial, self.lines.join("\n"));
    }
}

fn text_of(s: &Shell, cx: &Context<Shell>, view: ViewId) -> String {
    s.editor
        .read(cx)
        .app
        .snapshot(view)
        .ok()
        .and_then(|snap| snap.text(BytePos(0)..BytePos(snap.byte_len())).ok())
        .unwrap_or_default()
}

fn active_text(s: &Shell, cx: &Context<Shell>) -> String {
    text_of(s, cx, active_view(s, cx))
}

fn active_view(s: &Shell, cx: &Context<Shell>) -> ViewId {
    s.editor.read(cx).view
}

fn selections(s: &Shell, cx: &Context<Shell>) -> Vec<Selection> {
    let ed = s.editor.read(cx);
    ed.app
        .view_state(ed.view)
        .map(|st| st.selections)
        .unwrap_or_default()
}

fn ranges(s: &Shell, cx: &Context<Shell>) -> Vec<(usize, usize)> {
    selections(s, cx)
        .iter()
        .map(|sel| (sel.range().start.0, sel.range().end.0))
        .collect()
}

fn revision(s: &Shell, cx: &Context<Shell>) -> Option<momiji_core::Revision> {
    let ed = s.editor.read(cx);
    ed.app.view_state(ed.view).ok().map(|st| st.revision)
}

fn select(s: &mut Shell, cx: &mut Context<Shell>, sels: Vec<Selection>) {
    s.editor.update(cx, |ed, _| {
        let view = ed.view;
        let _ = ed
            .app
            .dispatch(view, CommandId::SetSelection, CommandArgs::Selections(sels));
    });
}

fn caret(p: usize) -> Selection {
    Selection::caret(BytePos(p))
}

fn range(a: usize, b: usize) -> Selection {
    Selection {
        anchor: BytePos(a),
        head: BytePos(b),
    }
}

/// Replaces the whole document (synchronously, through the app's own command).
fn set_text(s: &mut Shell, cx: &mut Context<Shell>, text: &str) {
    s.editor.update(cx, |ed, _| {
        let view = ed.view;
        let len = ed.app.snapshot(view).map_or(0, |snap| snap.byte_len());
        let _ = ed.app.dispatch(
            view,
            CommandId::SetSelection,
            CommandArgs::Selections(vec![range(0, len)]),
        );
        let _ = ed.app.dispatch(
            view,
            CommandId::ReplaceSelection,
            CommandArgs::Text(text.to_owned()),
        );
    });
}

fn undo(s: &mut Shell, cx: &mut Context<Shell>) {
    s.editor.update(cx, |ed, _| {
        let view = ed.view;
        let _ = ed.app.dispatch(view, CommandId::Undo, CommandArgs::None);
    });
}

fn typed(s: &mut Shell, w: &mut Window, cx: &mut Context<Shell>, text: &str) {
    s.editor
        .update(cx, |ed, cx| ed.replace_text_in_range(None, text, w, cx));
}

fn compose(s: &mut Shell, w: &mut Window, cx: &mut Context<Shell>, text: &str) {
    s.editor.update(cx, |ed, cx| {
        ed.replace_and_mark_text_in_range(None, text, None, w, cx)
    });
}

fn composing(s: &Shell, cx: &Context<Shell>) -> bool {
    s.editor.read(cx).composing()
}

fn notice(s: &Shell) -> String {
    s.notice.as_ref().map(|n| n.to_string()).unwrap_or_default()
}

fn status_label(s: &Shell, cx: &Context<Shell>) -> String {
    s.selection_status_label(cx)
        .map(|l| l.to_string())
        .unwrap_or_default()
}

fn has_rectangle(s: &Shell, cx: &Context<Shell>) -> bool {
    s.editor.read(cx).has_rectangle()
}

fn bulk_running(s: &Shell, cx: &Context<Shell>) -> bool {
    s.editor.read(cx).bulk_running()
}

fn dirty(s: &Shell, cx: &Context<Shell>) -> bool {
    let ed = s.editor.read(cx);
    ed.app.view_state(ed.view).is_ok_and(|st| st.dirty)
}

fn keystroke(key: &str) -> Keystroke {
    super::test_os::key(key)
}

fn context(names: &[&'static str]) -> KeyContext {
    let mut c = KeyContext::default();
    for n in names {
        c.add(*n);
    }
    c
}

fn resolved(cx: &Context<Shell>, key: &str, stack: &[KeyContext]) -> Option<Box<dyn Action>> {
    let keymap = cx.key_bindings();
    let keymap = keymap.borrow();
    let (bindings, _) = keymap.bindings_for_input(&[keystroke(key)], stack);
    bindings.first().map(|b| b.action().boxed_clone())
}

async fn pause(cx: &mut AsyncWindowContext, ms: u64) {
    cx.background_executor()
        .timer(Duration::from_millis(ms))
        .await;
}

async fn queue_done(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) -> bool {
    wait_for(weak, cx, |s, _, cx| {
        let busy = s.bulk_op_running
            || s.prompting
            || bulk_running(s, cx)
            || !s.opening_paths.is_empty()
            || s.all_live_views_with_labels().iter().any(|(v, _)| {
                s.editor
                    .read(cx)
                    .app
                    .view_state(*v)
                    .is_ok_and(|st| st.save == SaveStatus::InProgress)
            });
        (!busy).then_some(())
    })
    .await
    .is_some()
}

/// Phase 8-8-6-R1: no large edit of any path runs and the application-wide permit is free
/// (the background thread has returned and its result has been dropped or committed).
async fn all_large_done(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) -> bool {
    wait_for(weak, cx, |s, _, cx| {
        (!bulk_running(s, cx)
            && !s.panels.replace_coord.is_running()
            && crate::bulk_gate::BulkGate::global().holder().is_none())
        .then_some(())
    })
    .await
    .is_some()
}

/// Sends one keystroke to the editor and returns how long the GUI thread took to handle it,
/// without the pause of [`key`] (the state right after the key is checked next).
async fn key_now(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext, k: &str) -> Duration {
    focus_editor(weak, cx).await;
    cx.update(|w, app| {
        let started = Instant::now();
        w.dispatch_keystroke(keystroke(k), app);
        started.elapsed()
    })
    .unwrap_or(Duration::MAX)
}

fn gate_holder() -> Option<crate::bulk_gate::BulkKind> {
    crate::bulk_gate::BulkGate::global().holder()
}

fn start_replace_all(
    s: &mut Shell,
    w: &mut Window,
    cx: &mut Context<Shell>,
    find: &str,
    with: &str,
) {
    s.panels.find_input.update(cx, |i, cx| i.set_text(find, cx));
    s.panels
        .replace_input
        .update(cx, |i, cx| i.set_text(with, cx));
    s.do_replace_all(w, cx);
}

async fn bulk_done(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) -> bool {
    wait_for(weak, cx, |s, _, cx| (!bulk_running(s, cx)).then_some(()))
        .await
        .is_some()
}

async fn reset_tabs(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) {
    tab_ops::set_close_prompt_answer(Some(1));
    let _ = weak.update_in(cx, |s, w, cx| {
        s.notice = None;
        if let Some(id) = s.tabs.first().map(|t| t.id) {
            s.close_tab_set(id, CloseSet::All, w, cx);
        }
    });
    let _ = queue_done(weak, cx).await;
    tab_ops::set_close_prompt_answer(None);
    pause(cx, 50).await;
}

async fn new_doc(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext, text: &str) -> ViewId {
    let t = text.to_owned();
    let view = weak
        .update_in(cx, |s, w, cx| {
            s.new_tab(w, cx);
            set_text(s, cx, &t);
            select(s, cx, vec![caret(0)]);
            active_view(s, cx)
        })
        .expect("shell alive");
    pause(cx, 30).await;
    view
}

async fn focus_editor(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) {
    let _ = weak.update_in(cx, |s, w, cx| {
        let focus = s.editor.read(cx).focus.clone();
        w.focus(&focus);
    });
    pause(cx, 20).await;
}

async fn key(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext, k: &str) {
    focus_editor(weak, cx).await;
    let _ = cx.update(|w, app| {
        w.dispatch_keystroke(keystroke(k), app);
    });
    pause(cx, 40).await;
}

/// A document large enough to be edited in the background (about 4 MiB, 200,000 lines).
fn big_text() -> String {
    let mut text = String::with_capacity(4_400_000);
    for i in 0..200_000 {
        text.push_str(&format!("行{i:06} line text 日本語 0123456789\n"));
    }
    text
}

/// Starts an indentation of the whole document as the user would (⌘A then the command).
fn start_indent_all(s: &mut Shell, w: &mut Window, cx: &mut Context<Shell>) -> Duration {
    let len = s
        .editor
        .read(cx)
        .app
        .snapshot(active_view(s, cx))
        .map_or(0, |snap| snap.byte_len());
    select(s, cx, vec![range(0, len)]);
    let args = s.indent_args();
    let started = Instant::now();
    s.run_edit_command(CommandId::Indent, args, w, cx);
    started.elapsed()
}

pub(super) fn run(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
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

        // ---- M1: carets added below by key keep the display column (CJK, a tab), typing
        //      goes to every caret and one Undo removes it everywhere.
        let _ = new_doc(&weak, cx, "日本語\nab\n\tc\n").await;
        let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![caret(3)]));
        key(&weak, cx, "alt-cmd-down").await;
        key(&weak, cx, "alt-cmd-down").await;
        let m1 = weak
            .update_in(cx, |s, w, cx| {
                let carets = ranges(s, cx);
                let label = status_label(s, cx);
                typed(s, w, cx, "X");
                let after = active_text(s, cx);
                undo(s, cx);
                let undone = active_text(s, cx);
                (
                    carets == vec![(3, 3), (12, 12), (13, 13)]
                        && label.contains("3 カーソル")
                        && after == "日X本語\nabX\nX\tc\n"
                        && undone == "日本語\nab\n\tc\n",
                    format!("carets={carets:?} label={label:?} after={after:?} undone={undone:?}"),
                )
            })
            .unwrap_or_default();
        r.check("M1_ADD_BELOW_DISPLAY_COLUMN_TYPE_ONE_UNDO", m1.0, m1.1);

        // ---- M2: next occurrence (whole words only), undo last, skip.
        let _ = weak.update_in(cx, |s, _, cx| {
            set_text(s, cx, "foo bar foo baz foo\nfoofoo foo\n");
            select(s, cx, vec![caret(1)]);
        });
        for _ in 0..4 {
            key(&weak, cx, "alt-cmd-g").await;
        }
        let four = weak.update_in(cx, |s, _, cx| ranges(s, cx)).unwrap_or_default();
        key(&weak, cx, "alt-cmd-u").await;
        let three = weak.update_in(cx, |s, _, cx| ranges(s, cx)).unwrap_or_default();
        key(&weak, cx, "alt-cmd-k").await;
        let m2 = weak
            .update_in(cx, |s, w, cx| {
                let skipped = ranges(s, cx);
                typed(s, w, cx, "Q");
                let after = active_text(s, cx);
                undo(s, cx);
                let undone = active_text(s, cx);
                (
                    four == vec![(0, 3), (8, 11), (16, 19), (27, 30)]
                        && three == vec![(0, 3), (8, 11), (16, 19)]
                        && skipped == vec![(0, 3), (8, 11), (27, 30)]
                        && after == "Q bar Q baz foo\nfoofoo Q\n"
                        && undone == "foo bar foo baz foo\nfoofoo foo\n",
                    format!(
                        "four={four:?} three={three:?} skipped={skipped:?} after={after:?} undone={undone:?}"
                    ),
                )
            })
            .unwrap_or_default();
        r.check("M2_NEXT_OCCURRENCE_UNDO_LAST_SKIP", m2.0, m2.1);

        // ---- M3: select all occurrences; Esc goes back to the primary caret.
        let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![caret(1)]));
        key(&weak, cx, "ctrl-cmd-g").await;
        let all = weak
            .update_in(cx, |s, _, cx| (ranges(s, cx), notice(s), status_label(s, cx)))
            .unwrap_or_default();
        key(&weak, cx, "escape").await;
        let single = weak.update_in(cx, |s, _, cx| ranges(s, cx)).unwrap_or_default();
        r.check(
            "M3_SELECT_ALL_OCCURRENCES_ESC_SINGLE",
            all.0 == vec![(0, 3), (8, 11), (16, 19), (27, 30)]
                && all.1.contains('4')
                && single == vec![(3, 3)],
            format!("all={:?} notice={:?} label={:?} after_esc={single:?}", all.0, all.1, all.2),
        );

        // ---- M4: carets at the ends of the selected lines.
        let _ = weak.update_in(cx, |s, _, cx| {
            set_text(s, cx, "a\nbb\nccc");
            select(s, cx, vec![range(0, 8)]);
        });
        key(&weak, cx, "alt-cmd-i").await;
        let m4 = weak
            .update_in(cx, |s, w, cx| {
                let carets = ranges(s, cx);
                typed(s, w, cx, ";");
                let after = active_text(s, cx);
                undo(s, cx);
                (
                    carets == vec![(1, 1), (4, 4), (8, 8)] && after == "a;\nbb;\nccc;",
                    format!("carets={carets:?} after={after:?}"),
                )
            })
            .unwrap_or_default();
        r.check("M4_CURSORS_AT_LINE_ENDS", m4.0, m4.1);

        // ---- M5: more matches than the cursor limit: refused, selections unchanged.
        let _ = weak.update_in(cx, |s, _, cx| {
            set_text(s, cx, &"x ".repeat(momiji_core::multicursor::MAX_SELECTIONS + 1));
            select(s, cx, vec![caret(0)]);
        });
        key(&weak, cx, "ctrl-cmd-g").await;
        let m5 = weak
            .update_in(cx, |s, _, cx| (ranges(s, cx), notice(s)))
            .unwrap_or_default();
        r.check(
            "M5_CURSOR_LIMIT_REFUSED_UNCHANGED",
            m5.0 == vec![(0, 0)] && m5.1.contains("上限"),
            format!("selections={:?} notice={:?}", m5.0, m5.1),
        );

        // ---- M6: adding a caret above at the first line / below at the last line does
        //      nothing harmful; carets on lines without that column go to the line end.
        let _ = weak.update_in(cx, |s, _, cx| {
            set_text(s, cx, "abcdef\nx\nabcdef");
            select(s, cx, vec![caret(4)]);
        });
        key(&weak, cx, "alt-cmd-down").await;
        key(&weak, cx, "alt-cmd-down").await;
        key(&weak, cx, "alt-cmd-down").await;
        let m6 = weak.update_in(cx, |s, _, cx| ranges(s, cx)).unwrap_or_default();
        r.check(
            "M6_ADD_BELOW_SHORT_LINE_AND_LAST_LINE",
            m6 == vec![(4, 4), (8, 8), (13, 13)],
            format!("carets={m6:?}"),
        );
        reset_tabs(&weak, cx).await;

        // ---- R1: keyboard rectangle over wide characters; copy keeps the columns; typing
        //      replaces every row (virtual space only on input) with one Undo.
        let _ = new_doc(&weak, cx, "あいう\nabcdef\nx\n").await;
        for k in ["alt-shift-cmd-right", "alt-shift-cmd-right", "alt-shift-cmd-down", "alt-shift-cmd-down"] {
            key(&weak, cx, k).await;
        }
        let r1 = weak
            .update_in(cx, |s, w, cx| {
                let rect = has_rectangle(s, cx);
                s.route(EditorAction::Copy, w, cx);
                let copied = crate::native::clipboard::read(cx)
                    .and_then(|c| c.text())
                    .unwrap_or_default();
                typed(s, w, cx, "Z");
                let after = active_text(s, cx);
                undo(s, cx);
                let undone = active_text(s, cx);
                (
                    rect && copied == "あ\nab\nx "
                        && after == "Zいう\nZcdef\nZ\n"
                        && undone == "あいう\nabcdef\nx\n",
                    format!("rect={rect} copied={copied:?} after={after:?} undone={undone:?}"),
                )
            })
            .unwrap_or_default();
        r.check("R1_KEYBOARD_RECTANGLE_COPY_TYPE_UNDO", r1.0, r1.1);

        // ---- R2: rectangle to cursors; Esc clears a rectangle.
        let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![caret(0)]));
        key(&weak, cx, "alt-shift-cmd-down").await;
        key(&weak, cx, "alt-shift-cmd-right").await;
        let r2 = weak
            .update_in(cx, |s, w, cx| {
                let before = has_rectangle(s, cx);
                s.run_cursor_command(CursorCommand::RectToCursors, w, cx);
                (before, has_rectangle(s, cx), ranges(s, cx))
            })
            .unwrap_or_default();
        key(&weak, cx, "alt-shift-cmd-right").await;
        let rect_again = weak.update_in(cx, |s, _, cx| has_rectangle(s, cx)).unwrap_or_default();
        key(&weak, cx, "escape").await;
        let r2b = weak
            .update_in(cx, |s, _, cx| (has_rectangle(s, cx), ranges(s, cx).len()))
            .unwrap_or_default();
        r.check(
            "R2_RECT_TO_CURSORS_AND_ESC",
            r2.0 && !r2.1 && r2.2 == vec![(0, 3), (10, 11)] && rect_again && !r2b.0 && r2b.1 == 1,
            format!(
                "rect_before={} rect_after={} selections={:?} rect_again={rect_again} after_esc_rect={} count={}",
                r2.0, r2.1, r2.2, r2b.0, r2b.1
            ),
        );
        reset_tabs(&weak, cx).await;

        // ---- I1: a composition with three carets is shown at the primary caret only and
        //      committed to all three in one undoable edit; no caret is dropped.
        let _ = new_doc(&weak, cx, "ab\nab\nab\n").await;
        let i1 = weak
            .update_in(cx, |s, w, cx| {
                select(s, cx, vec![caret(1), caret(4), caret(7)]);
                compose(s, w, cx, "に");
                compose(s, w, cx, "にほ");
                let during = (
                    composing(s, cx),
                    active_text(s, cx),
                    ranges(s, cx).len(),
                    status_label(s, cx),
                );
                typed(s, w, cx, "日本");
                let after = active_text(s, cx);
                let carets = ranges(s, cx);
                undo(s, cx);
                let undone = active_text(s, cx);
                (
                    during.0
                        && during.1 == "ab\nab\nab\n"
                        && during.2 == 3
                        && during.3.contains('3')
                        && !composing(s, cx)
                        && after == "a日本b\na日本b\na日本b\n"
                        && carets == vec![(7, 7), (16, 16), (25, 25)]
                        && undone == "ab\nab\nab\n",
                    format!("during={during:?} after={after:?} carets={carets:?} undone={undone:?}"),
                )
            })
            .unwrap_or_default();
        r.check("I1_MULTI_CARET_COMPOSITION_COMMIT_ALL_ONE_UNDO", i1.0, i1.1);

        // ---- I2: Esc cancels the composition: nothing entered, the carets stay.
        let _ = weak.update_in(cx, |s, w, cx| {
            select(s, cx, vec![caret(1), caret(4), caret(7)]);
            compose(s, w, cx, "か");
        });
        key(&weak, cx, "escape").await;
        let i2 = weak
            .update_in(cx, |s, _, cx| (composing(s, cx), active_text(s, cx), ranges(s, cx).len()))
            .unwrap_or_default();
        r.check(
            "I2_COMPOSITION_CANCEL_KEEPS_CARETS",
            !i2.0 && i2.1 == "ab\nab\nab\n" && i2.2 == 3,
            format!("composing={} text={:?} carets={}", i2.0, i2.1, i2.2),
        );

        // ---- I3: a command while composing commits the composition to every caret first.
        let i3 = weak
            .update_in(cx, |s, w, cx| {
                select(s, cx, vec![caret(0), caret(3)]);
                compose(s, w, cx, "ほ");
                s.run_cursor_command(CursorCommand::Single, w, cx);
                let after = active_text(s, cx);
                undo(s, cx);
                (
                    !composing(s, cx) && after == "ほab\nほab\nab\n",
                    format!("after={after:?}"),
                )
            })
            .unwrap_or_default();
        r.check("I3_COMMAND_COMMITS_COMPOSITION_TO_ALL", i3.0, i3.1);

        // ---- I4: a composition into a rectangle is committed as a rectangle.
        let _ = weak.update_in(cx, |s, _, cx| {
            set_text(s, cx, "abc\nabc\n");
            select(s, cx, vec![caret(1)]);
        });
        key(&weak, cx, "alt-shift-cmd-right").await;
        key(&weak, cx, "alt-shift-cmd-down").await;
        let i4 = weak
            .update_in(cx, |s, w, cx| {
                let rect = has_rectangle(s, cx);
                compose(s, w, cx, "か");
                let shown = active_text(s, cx);
                typed(s, w, cx, "下");
                let after = active_text(s, cx);
                undo(s, cx);
                let undone = active_text(s, cx);
                (
                    rect && shown == "abc\nabc\n"
                        && after == "a下c\na下c\n"
                        && undone == "abc\nabc\n",
                    format!("rect={rect} shown={shown:?} after={after:?} undone={undone:?}"),
                )
            })
            .unwrap_or_default();
        r.check("I4_RECTANGLE_COMPOSITION_COMMITS_AS_RECTANGLE", i4.0, i4.1);
        reset_tabs(&weak, cx).await;

        // ---- P1: a paste with as many lines as carets gives each caret its line; another
        //      paste goes to every caret. One Undo each.
        let _ = new_doc(&weak, cx, "1\n2\n3\n").await;
        let p1 = weak
            .update_in(cx, |s, w, cx| {
                select(s, cx, vec![caret(0), caret(2), caret(4)]);
                crate::native::clipboard::write(cx, gpui::ClipboardItem::new_string("a\nb\nc".into()));
                s.route(EditorAction::Paste, w, cx);
                let distributed = active_text(s, cx);
                undo(s, cx);
                select(s, cx, vec![caret(0), caret(2), caret(4)]);
                crate::native::clipboard::write(cx, gpui::ClipboardItem::new_string("zz".into()));
                s.route(EditorAction::Paste, w, cx);
                let same = active_text(s, cx);
                undo(s, cx);
                let undone = active_text(s, cx);
                (
                    distributed == "a1\nb2\nc3\n" && same == "zz1\nzz2\nzz3\n" && undone == "1\n2\n3\n",
                    format!("distributed={distributed:?} same={same:?} undone={undone:?}"),
                )
            })
            .unwrap_or_default();
        r.check("P1_DISTRIBUTED_AND_SHARED_PASTE", p1.0, p1.1);
        reset_tabs(&weak, cx).await;

        // ---- B1: a bulk edit of a large document runs in the background: the GUI gets
        //      control back at once, the result is committed in one step and undone in one.
        let big = big_text();
        let _ = new_doc(&weak, cx, &big).await;
        let started = weak
            .update_in(cx, |s, w, cx| {
                let stall = start_indent_all(s, w, cx);
                (stall, bulk_running(s, cx), active_text(s, cx) == big, status_label(s, cx))
            })
            .unwrap_or_default();
        let done = bulk_done(&weak, cx).await;
        let b1 = weak
            .update_in(cx, |s, _, cx| {
                let text = active_text(s, cx);
                let indented = text.lines().all(|l| l.starts_with('\t') || l.starts_with(' '))
                    && text.len() > big.len();
                let stats = s.editor.read(cx).multi.last_bulk_stats;
                let n = notice(s);
                undo(s, cx);
                let undone = active_text(s, cx) == big;
                (indented, stats, n, undone)
            })
            .unwrap_or_default();
        let commit_ms = b1.1.map_or(u128::MAX, |st| st.commit_micros / 1000);
        r.check(
            "B1_BACKGROUND_BULK_EDIT_COMMIT_ONE_UNDO",
            started.0 < Duration::from_millis(100)
                && started.1
                && started.2
                && done
                && b1.0
                && commit_ms < 100
                && (b1.2.contains("適用しました") || b1.2.contains("変更しました"))
                && b1.3,
            format!(
                "start_stall_ms={} running={} unchanged_while_running={} label={:?} done={done} indented={} stats={:?} notice={:?} undone={}",
                started.0.as_millis(),
                started.1,
                started.2,
                started.3,
                b1.0,
                b1.1,
                b1.2,
                b1.3
            ),
        );

        // ---- B2: ⌘. cancels: the document and its revision are unchanged.
        let before = weak.update_in(cx, |s, _, cx| revision(s, cx)).ok().flatten();
        let _ = weak.update_in(cx, start_indent_all);
        key(&weak, cx, "cmd-.").await;
        let done = bulk_done(&weak, cx).await;
        let b2 = weak
            .update_in(cx, |s, _, cx| (revision(s, cx), active_text(s, cx) == big, notice(s)))
            .unwrap_or_default();
        r.check(
            "B2_CANCEL_KEY_DOCUMENT_UNCHANGED",
            done && b2.0.is_some() && b2.0 == before && b2.1 && b2.2.contains("取り消しました"),
            format!("done={done} same_revision={} same_text={} notice={:?}", b2.0 == before, b2.1, b2.2),
        );

        // ---- B3: Esc also cancels.
        let _ = weak.update_in(cx, start_indent_all);
        key(&weak, cx, "escape").await;
        let done = bulk_done(&weak, cx).await;
        let b3 = weak
            .update_in(cx, |s, _, cx| (revision(s, cx), active_text(s, cx) == big, notice(s)))
            .unwrap_or_default();
        r.check(
            "B3_ESC_CANCELS_BULK_EDIT",
            done && b3.0 == before && b3.1 && b3.2.contains("取り消しました"),
            format!("done={done} same_revision={} same_text={} notice={:?}", b3.0 == before, b3.1, b3.2),
        );

        // ---- B4: a second bulk edit while one runs is refused (no queue, nothing lost).
        let b4 = weak
            .update_in(cx, |s, w, cx| {
                start_indent_all(s, w, cx);
                let args = s.indent_args();
                s.run_edit_command(CommandId::Indent, args, w, cx);
                notice(s)
            })
            .unwrap_or_default();
        let done = bulk_done(&weak, cx).await;
        let once = weak
            .update_in(cx, |s, _, cx| {
                let text = active_text(s, cx);
                let first = text.lines().next().unwrap_or_default().to_owned();
                undo(s, cx);
                (first, active_text(s, cx) == big)
            })
            .unwrap_or_default();
        r.check(
            "B4_SECOND_BULK_EDIT_REFUSED_FIRST_APPLIED_ONCE",
            done && b4.contains("別の大きな編集") && (once.0 == "\t行000000 line text 日本語 0123456789" || once.0.starts_with("    行")) && !once.0.starts_with("\t\t") && once.1,
            format!("notice={b4:?} first_line={:?} undone={}", once.0, once.1),
        );

        // ---- B5: an edit made while the job runs: the stale result is discarded.
        let b5 = weak
            .update_in(cx, |s, w, cx| {
                start_indent_all(s, w, cx);
                select(s, cx, vec![caret(0)]);
                typed(s, w, cx, "Z");
            })
            .is_ok();
        let done = bulk_done(&weak, cx).await;
        let b5r = weak
            .update_in(cx, |s, _, cx| {
                let ok = active_text(s, cx) == format!("Z{big}");
                let n = notice(s);
                undo(s, cx);
                (ok, n, active_text(s, cx) == big)
            })
            .unwrap_or_default();
        r.check(
            "B5_EDITED_MEANWHILE_DISCARDED",
            b5 && done && b5r.0 && b5r.1.contains("変更された") && b5r.2,
            format!("done={done} only_the_edit={} notice={:?} undone={}", b5r.0, b5r.1, b5r.2),
        );

        // ---- B6: the document became read-only meanwhile: discarded.
        let _ = weak.update_in(cx, |s, w, cx| {
            start_indent_all(s, w, cx);
            s.editor.update(cx, |ed, _| {
                let view = ed.view;
                let _ = ed.app.set_view_read_only(view, true);
            });
        });
        let done = bulk_done(&weak, cx).await;
        let b6 = weak
            .update_in(cx, |s, _, cx| {
                let res = (active_text(s, cx) == big, notice(s));
                s.editor.update(cx, |ed, _| {
                    let view = ed.view;
                    let _ = ed.app.set_view_read_only(view, false);
                });
                res
            })
            .unwrap_or_default();
        r.check(
            "B6_READ_ONLY_MEANWHILE_DISCARDED",
            done && b6.0 && b6.1.contains("読み取り専用"),
            format!("done={done} unchanged={} notice={:?}", b6.0, b6.1),
        );

        // ---- B7: a composition in progress when the result arrives: discarded.
        let _ = weak.update_in(cx, |s, w, cx| {
            start_indent_all(s, w, cx);
            select(s, cx, vec![caret(0)]);
            compose(s, w, cx, "あ");
        });
        let done = bulk_done(&weak, cx).await;
        let b7 = weak
            .update_in(cx, |s, _, cx| {
                let n = notice(s);
                s.editor.update(cx, |ed, _| {
                    let view = ed.view;
                    let _ = ed.app.ime_cancel(view);
                });
                (active_text(s, cx) == big, n)
            })
            .unwrap_or_default();
        r.check(
            "B7_COMPOSING_AT_COMMIT_DISCARDED",
            done && b7.0 && b7.1.contains("入力中"),
            format!("done={done} unchanged={} notice={:?}", b7.0, b7.1),
        );

        // ---- B8: the tab was switched: not applied in the background, the focus stays.
        let va = weak.update_in(cx, |s, _, cx| active_view(s, cx)).ok();
        let vb = weak
            .update_in(cx, |s, w, cx| {
                start_indent_all(s, w, cx);
                s.new_tab(w, cx);
                active_view(s, cx)
            })
            .ok();
        let done = bulk_done(&weak, cx).await;
        let b8 = weak
            .update_in(cx, |s, _, cx| {
                let a = va.map(|v| text_of(s, cx, v) == big).unwrap_or(false);
                (a, vb == Some(active_view(s, cx)), active_text(s, cx), notice(s))
            })
            .unwrap_or_default();
        r.check(
            "B8_TAB_SWITCH_NOT_APPLIED_FOCUS_KEPT",
            done && b8.0 && b8.1 && b8.2.is_empty() && b8.3.contains("タブを切り替えた"),
            format!("done={done} a_unchanged={} still_b={} b_text_len={} notice={:?}", b8.0, b8.1, b8.2.len(), b8.3),
        );
        reset_tabs(&weak, cx).await;

        // ---- B9: Replace All of the search panel on a large document: prepared in the
        //      background, committed at once, one Undo.
        let _ = new_doc(&weak, cx, &big).await;
        let b9_start = weak
            .update_in(cx, |s, w, cx| {
                s.panels.find_input.update(cx, |i, cx| i.set_text("line", cx));
                s.panels.replace_input.update(cx, |i, cx| i.set_text("LINE", cx));
                let started = Instant::now();
                s.do_replace_all(w, cx);
                started.elapsed()
            })
            .unwrap_or_default();
        let done = wait_for(&weak, cx, |s, _, cx| {
            active_text(s, cx).starts_with("行000000 LINE").then_some(())
        })
        .await
        .is_some();
        let b9 = weak
            .update_in(cx, |s, _, cx| {
                let count = active_text(s, cx).matches("LINE").count();
                let n = notice(s);
                undo(s, cx);
                (count, n, active_text(s, cx) == big)
            })
            .unwrap_or_default();
        r.check(
            "B9_REPLACE_ALL_PREPARED_IN_BACKGROUND_ONE_UNDO",
            b9_start < Duration::from_millis(100) && done && b9.0 == 200_000 && b9.1.contains("200000") && b9.2,
            format!("start_stall_ms={} done={done} replaced={} notice={:?} undone={}", b9_start.as_millis(), b9.0, b9.1, b9.2),
        );
        let _ = weak.update_in(cx, |s, _, cx| {
            s.panels.find_input.update(cx, |i, cx| i.set_text("", cx));
            s.panels.replace_input.update(cx, |i, cx| i.set_text("", cx));
        });

        // ---- B10: a large paste to many carets runs in the background and is one Undo.
        let b10 = weak
            .update_in(cx, |s, w, cx| {
                // Every 100th line start (each line is 41 bytes).
                let carets: Vec<Selection> = (0..2_000).map(|i| caret(i * 100 * 41)).collect();
                select(s, cx, carets);
                let n = ranges(s, cx).len();
                crate::native::clipboard::write(cx, gpui::ClipboardItem::new_string("P".repeat(64)));
                let started = Instant::now();
                s.route(EditorAction::Paste, w, cx);
                (n, started.elapsed(), bulk_running(s, cx))
            })
            .unwrap_or_default();
        let done = bulk_done(&weak, cx).await;
        let b10r = weak
            .update_in(cx, |s, _, cx| {
                let grew = active_text(s, cx).len() == big.len() + b10.0 * 64;
                undo(s, cx);
                (grew, active_text(s, cx) == big, dirty(s, cx))
            })
            .unwrap_or_default();
        r.check(
            "B10_MANY_CARET_PASTE_BACKGROUND_ONE_UNDO",
            b10.0 >= 1_000 && b10.1 < Duration::from_millis(100) && b10.2 && done && b10r.0 && b10r.1,
            format!("carets={} start_stall_ms={} running={} done={done} grew={} undone={}", b10.0, b10.1.as_millis(), b10.2, b10r.0, b10r.1),
        );
        reset_tabs(&weak, cx).await;

        // ==== Phase 8-8-6-R1: one large edit at a time in the whole application, large undo
        //      and redo in the background.
        let _ = new_doc(&weak, cx, &big).await;

        // ---- R1_1a: Replace All while a bulk edit runs: refused, the bulk edit is applied
        //      once and nothing of the Replace All.
        let r1a = weak
            .update_in(cx, |s, w, cx| {
                start_indent_all(s, w, cx);
                let holder = gate_holder();
                start_replace_all(s, w, cx, "line", "LINE");
                (holder, notice(s))
            })
            .unwrap_or_default();
        let done = all_large_done(&weak, cx).await;
        let r1a_after = weak
            .update_in(cx, |s, _, cx| {
                let text = active_text(s, cx);
                let first = text.lines().next().unwrap_or_default().to_owned();
                let ok = !text.contains("LINE") && (first.starts_with('\t') || first.starts_with("    ")) && !first.starts_with("\t\t");
                undo(s, cx);
                (ok, active_text(s, cx) == big)
            })
            .unwrap_or_default();
        r.check(
            "R1_1A_REPLACE_ALL_REFUSED_WHILE_BULK_EDIT_RUNS",
            r1a.0 == Some(crate::bulk_gate::BulkKind::Edit) && r1a.1.contains("別の大きな編集") && done && r1a_after.0 && r1a_after.1,
            format!("holder={:?} notice={:?} done={done} applied_once_no_replace={} undone={}", r1a.0, r1a.1, r1a_after.0, r1a_after.1),
        );

        // ---- R1_1b: a bulk edit while Replace All runs: refused, Replace All applies alone.
        let r1b = weak
            .update_in(cx, |s, w, cx| {
                start_replace_all(s, w, cx, "line", "LINE");
                let holder = gate_holder();
                start_indent_all(s, w, cx);
                (holder, notice(s), bulk_running(s, cx))
            })
            .unwrap_or_default();
        // Once Replace All's own task has started (a few frames later) and while its
        // background scan still runs, the permit is still held and a bulk edit is refused.
        pause(cx, 30).await;
        let r1b_later = weak
            .update_in(cx, |s, w, cx| {
                let running = s.panels.replace_coord.is_running();
                let holder = gate_holder();
                start_indent_all(s, w, cx);
                (running, holder, bulk_running(s, cx))
            })
            .unwrap_or_default();
        let done = all_large_done(&weak, cx).await;
        let r1b_after = weak
            .update_in(cx, |s, _, cx| {
                let text = active_text(s, cx);
                let ok = text.matches("LINE").count() == 200_000 && text.starts_with("行000000");
                undo(s, cx);
                (ok, active_text(s, cx) == big)
            })
            .unwrap_or_default();
        r.check(
            "R1_1B_BULK_EDIT_REFUSED_WHILE_REPLACE_ALL_RUNS",
            r1b.0 == Some(crate::bulk_gate::BulkKind::ReplaceAll)
                && r1b.1.contains("別の大きな編集")
                && !r1b.2
                && r1b_later.0
                && r1b_later.1 == Some(crate::bulk_gate::BulkKind::ReplaceAll)
                && !r1b_later.2
                && done
                && r1b_after.0
                && r1b_after.1,
            format!(
                "holder={:?} notice={:?} bulk_started={} later_running={} later_holder={:?} later_bulk_started={} done={done} replaced_only={} undone={}",
                r1b.0, r1b.1, r1b.2, r1b_later.0, r1b_later.1, r1b_later.2, r1b_after.0, r1b_after.1
            ),
        );

        // ---- R1_2: cancel, then at once a start from the other path: still refused (the
        //      cancelled job's thread has not returned); after it has, the start works.
        let r1c = weak
            .update_in(cx, |s, w, cx| {
                start_indent_all(s, w, cx);
                s.cancel_bulk_edit(cx);
                start_replace_all(s, w, cx, "line", "LINE");
                (gate_holder(), notice(s))
            })
            .unwrap_or_default();
        let done = all_large_done(&weak, cx).await;
        let unchanged = weak.update_in(cx, |s, _, cx| active_text(s, cx) == big).unwrap_or(false);
        let _ = weak.update_in(cx, |s, w, cx| start_replace_all(s, w, cx, "line", "LINE"));
        let done2 = all_large_done(&weak, cx).await;
        let r1c_after = weak
            .update_in(cx, |s, _, cx| {
                let n = active_text(s, cx).matches("LINE").count();
                undo(s, cx);
                (n, active_text(s, cx) == big)
            })
            .unwrap_or_default();
        r.check(
            "R1_2_RESTART_AFTER_CANCEL_WAITS_FOR_RELEASE",
            r1c.0 == Some(crate::bulk_gate::BulkKind::Edit) && r1c.1.contains("別の大きな編集") && done && unchanged && done2 && r1c_after.0 == 200_000 && r1c_after.1,
            format!("holder_after_cancel={:?} notice={:?} done={done} unchanged={unchanged} restarted_replaced={} undone={}", r1c.0, r1c.1, r1c_after.0, r1c_after.1),
        );

        // ---- R1_3: a job that fails (Replace All over the undo budget) releases the permit:
        //      the next large edit starts.
        let long = "L".repeat(200);
        let dirty_before = weak.update_in(cx, |s, _, cx| dirty(s, cx)).unwrap_or(false);
        let _ = weak.update_in(cx, |s, w, cx| start_replace_all(s, w, cx, "line", &long));
        let done = all_large_done(&weak, cx).await;
        let r1d = weak
            .update_in(cx, |s, w, cx| {
                let failed = (active_text(s, cx) == big, notice(s), dirty(s, cx));
                start_indent_all(s, w, cx);
                (failed, bulk_running(s, cx))
            })
            .unwrap_or_default();
        let done2 = all_large_done(&weak, cx).await;
        let _ = weak.update_in(cx, |s, _, cx| undo(s, cx));
        r.check(
            "R1_3_FAILED_JOB_RELEASES_THE_PERMIT",
            done && r1d.0.0 && r1d.0.1.contains("元に戻せなく") && r1d.0.2 == dirty_before && r1d.1 && done2,
            format!("done={done} unchanged={} notice={:?} dirty={} (before {dirty_before}) next_started={} done2={done2}", r1d.0.0, r1d.0.1, r1d.0.2, r1d.1),
        );

        // A large step to undo for R1_4 to R1_6: every line indented.
        let _ = weak.update_in(cx, start_indent_all);
        let _ = all_large_done(&weak, cx).await;
        let indented = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();

        // ---- R1_4: ⌘Z on the large step runs in the background (the GUI returns at once);
        //      an edit during its preparation: discarded, the history keeps the step.
        let r1e = key_now(&weak, cx, "cmd-z").await;
        let r1e_start = weak
            .update_in(cx, |s, w, cx| {
                let running = bulk_running(s, cx);
                let kind = s.editor.read(cx).bulk_kind();
                select(s, cx, vec![caret(0)]);
                typed(s, w, cx, "Z");
                (running, kind)
            })
            .unwrap_or_default();
        let done = all_large_done(&weak, cx).await;
        let r1e_after = weak
            .update_in(cx, |s, _, cx| {
                let only_edit = active_text(s, cx) == format!("Z{indented}");
                let n = notice(s);
                undo(s, cx);
                let step_kept = active_text(s, cx) == indented;
                (only_edit, n, step_kept)
            })
            .unwrap_or_default();
        r.check(
            "R1_4_EDIT_DURING_LARGE_UNDO_PREPARATION_DISCARDED",
            r1e < Duration::from_millis(100) && r1e_start.0 && r1e_start.1 == Some(crate::bulk_gate::BulkKind::Undo) && done && r1e_after.0 && r1e_after.1.contains("変更された") && r1e_after.2,
            format!("key_stall_ms={} running={} kind={:?} done={done} only_the_edit={} notice={:?} step_kept={}", r1e.as_millis(), r1e_start.0, r1e_start.1, r1e_after.0, r1e_after.1, r1e_after.2),
        );

        // ---- R1_5: ⌘Z then a tab switch during the preparation: not applied, focus kept;
        //      back on the tab the undo works and ⇧⌘Z redoes in the background too.
        let view_a = weak.update_in(cx, |s, _, cx| active_view(s, cx)).ok();
        let undo_stall = key_now(&weak, cx, "cmd-z").await;
        let switched = weak
            .update_in(cx, |s, w, cx| {
                let running = bulk_running(s, cx);
                s.new_tab(w, cx);
                (running, active_view(s, cx))
            })
            .ok();
        let done = all_large_done(&weak, cx).await;
        let r1f = weak
            .update_in(cx, |s, w, cx| {
                let still_b = switched.as_ref().is_some_and(|x| x.1 == active_view(s, cx));
                let n = notice(s);
                if let Some(index) = s.tabs.iter().position(|t| Some(t.view) == view_a) {
                    s.activate_tab(index, w, cx);
                }
                (still_b, n, active_text(s, cx) == indented)
            })
            .unwrap_or_default();
        let _ = key_now(&weak, cx, "cmd-z").await;
        let done_undo = all_large_done(&weak, cx).await;
        let undone = weak.update_in(cx, |s, _, cx| (active_text(s, cx) == big, notice(s))).unwrap_or_default();
        let redo_stall = key_now(&weak, cx, "shift-cmd-z").await;
        let redo_running = weak
            .update_in(cx, |s, _, cx| (bulk_running(s, cx), s.editor.read(cx).bulk_kind()))
            .unwrap_or_default();
        let done_redo = all_large_done(&weak, cx).await;
        let redone = weak.update_in(cx, |s, _, cx| (active_text(s, cx) == indented, notice(s))).unwrap_or_default();
        r.check(
            "R1_5_TAB_SWITCH_DURING_LARGE_UNDO_THEN_UNDO_AND_REDO",
            switched.as_ref().is_some_and(|x| x.0) && done && r1f.0 && r1f.1.contains("タブを切り替えた") && r1f.2
                && done_undo && undone.0 && undone.1.contains("元に戻しました")
                && undo_stall < Duration::from_millis(100) && redo_stall < Duration::from_millis(100) && redo_running.0 && redo_running.1 == Some(crate::bulk_gate::BulkKind::Redo)
                && done_redo && redone.0 && redone.1.contains("やり直しました"),
            format!(
                "undo_stall_ms={} redo_stall_ms={} running={:?} done={done} still_b={} notice={:?} a_unchanged={} undone={} undo_notice={:?} redo_running={:?} redone={} redo_notice={:?}",
                undo_stall.as_millis(), redo_stall.as_millis(), switched.as_ref().map(|x| x.0), r1f.0, r1f.1, r1f.2, undone.0, undone.1, redo_running, redone.0, redone.1
            ),
        );

        // ---- R1_6: a large undo and a Replace All share the one permit.
        let _ = key_now(&weak, cx, "cmd-z").await;
        let r1g = weak
            .update_in(cx, |s, w, cx| {
                let holder = gate_holder();
                start_replace_all(s, w, cx, "line", "LINE");
                (holder, notice(s))
            })
            .unwrap_or_default();
        let done = all_large_done(&weak, cx).await;
        let r1g_after = weak.update_in(cx, |s, _, cx| active_text(s, cx) == big).unwrap_or(false);
        r.check(
            "R1_6_REPLACE_ALL_REFUSED_DURING_LARGE_UNDO",
            r1g.0 == Some(crate::bulk_gate::BulkKind::Undo) && r1g.1.contains("別の大きな編集") && done && r1g_after,
            format!("holder={:?} notice={:?} done={done} undone_only={r1g_after}", r1g.0, r1g.1),
        );
        let _ = weak.update_in(cx, |s, _, cx| {
            s.panels.find_input.update(cx, |i, cx| i.set_text("", cx));
            s.panels.replace_input.update(cx, |i, cx| i.set_text("", cx));
        });
        reset_tabs(&weak, cx).await;

        // ---- R1_7 (Phase 8-8-6-R1 §8): ⌫ at three carets removes a whole emoji with ZWJ,
        //      a base letter with its combining mark and a CRLF pair, in one Undo step;
        //      overlapping and touching selections merge into one; typing at several carets of
        //      a read-only document changes nothing.
        let original = "a\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}b\r\nか\u{3099}c\r\nz";
        let _ = new_doc(&weak, cx, original).await;
        let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![caret(19), caret(22), caret(28)]));
        key(&weak, cx, "backspace").await;
        let r1h = weak
            .update_in(cx, |s, _, cx| {
                let after = active_text(s, cx);
                let carets = ranges(s, cx);
                undo(s, cx);
                (after, carets, active_text(s, cx))
            })
            .unwrap_or_default();
        let r1h_merge = weak
            .update_in(cx, |s, w, cx| {
                set_text(s, cx, "hello world\n");
                select(s, cx, vec![range(0, 5), range(3, 8), caret(8)]);
                let merged = ranges(s, cx);
                typed(s, w, cx, "X");
                let after = active_text(s, cx);
                undo(s, cx);
                (merged, after, active_text(s, cx))
            })
            .unwrap_or_default();
        let r1h_ro = weak
            .update_in(cx, |s, w, cx| {
                set_text(s, cx, "a\nb\nc\n");
                select(s, cx, vec![caret(0), caret(2), caret(4)]);
                s.editor.update(cx, |ed, _| {
                    let view = ed.view;
                    let _ = ed.app.set_view_read_only(view, true);
                });
                s.notice = None;
                typed(s, w, cx, "Q");
                let typed_text = active_text(s, cx);
                (typed_text, ranges(s, cx).len())
            })
            .unwrap_or_default();
        key(&weak, cx, "backspace").await;
        let r1h_ro2 = weak
            .update_in(cx, |s, _, cx| {
                let text = active_text(s, cx);
                // Input at a read-only document is ignored without a notice; the document
                // stays read-only (the status bar shows 読み取り専用 from this state).
                let ed = s.editor.read(cx);
                let n = ed.app.view_state(ed.view).is_ok_and(|st| st.read_only);
                s.editor.update(cx, |ed, _| {
                    let view = ed.view;
                    let _ = ed.app.set_view_read_only(view, false);
                });
                (text, n)
            })
            .unwrap_or_default();
        r.check(
            "R1_7_MULTI_CARET_GRAPHEMES_CRLF_OVERLAP_READ_ONLY",
            r1h.0 == "abc\r\nz"
                && r1h.2 == original
                && r1h_merge.0 == vec![(0, 8)]
                && r1h_merge.1 == "Xrld\n"
                && r1h_merge.2 == "hello world\n"
                && r1h_ro.0 == "a\nb\nc\n"
                && r1h_ro.1 == 3
                && r1h_ro2.0 == "a\nb\nc\n"
                && r1h_ro2.1,
            format!(
                "backspace_after={:?} carets={:?} undone={} merged={:?} typed={:?} merge_undone={} read_only_typed={:?} carets_kept={} read_only_backspace={:?} read_only_status={:?}",
                r1h.0, r1h.1, r1h.2 == original, r1h_merge.0, r1h_merge.1, r1h_merge.2 == "hello world\n", r1h_ro.0, r1h_ro.1, r1h_ro2.0, r1h_ro2.1
            ),
        );
        reset_tabs(&weak, cx).await;

        // ---- K1: the new commands' default keys resolve to their actions in the editor and
        //      are not taken over by text fields.
        let k1 = weak
            .update_in(cx, |_, _, cx| {
                let editor = [context(&["MomijiShell"]), context(&["MomijiEditor"])];
                let field = [context(&["MomijiShell"]), context(&["MomijiTextInput"])];
                let table: [(&str, Box<dyn Action>); 12] = [
                    ("alt-cmd-up", Box::new(super::AddCursorAbove)),
                    ("alt-cmd-down", Box::new(super::AddCursorBelow)),
                    ("alt-cmd-g", Box::new(super::AddNextOccurrence)),
                    ("alt-shift-cmd-g", Box::new(super::AddPrevOccurrence)),
                    ("alt-cmd-k", Box::new(super::SkipOccurrence)),
                    ("alt-cmd-u", Box::new(super::UndoLastCursor)),
                    ("ctrl-cmd-g", Box::new(super::SelectAllOccurrences)),
                    ("alt-cmd-i", Box::new(super::CursorsAtLineEnds)),
                    ("alt-shift-cmd-up", Box::new(super::RectExtendUp)),
                    ("alt-shift-cmd-down", Box::new(super::RectExtendDown)),
                    ("alt-shift-cmd-left", Box::new(super::RectExtendLeft)),
                    ("alt-shift-cmd-right", Box::new(super::RectExtendRight)),
                ];
                let mut wrong = Vec::new();
                for (k, action) in &table {
                    let got = resolved(cx, k, &editor);
                    if !got.as_ref().is_some_and(|g| g.partial_eq(action.as_ref())) {
                        wrong.push(format!("{k}->{:?}", got.map(|g| g.name())));
                    }
                    if resolved(cx, k, &field).is_some_and(|g| g.partial_eq(action.as_ref())) {
                        wrong.push(format!("{k} active in a text field"));
                    }
                }
                let cancel = resolved(cx, "cmd-.", &field)
                    .is_some_and(|g| g.partial_eq(&super::CancelBulkEdit));
                (wrong.is_empty() && cancel, format!("wrong={wrong:?} cancel_global={cancel}"))
            })
            .unwrap_or_default();
        r.check("K1_DEFAULT_KEYS_RESOLVE_IN_EDITOR_ONLY", k1.0, k1.1);

        let mut report = r.lines.join("\n");
        report.push_str(&format!(
            "\nP8_8_6_STATUS={}\n",
            if r.pass { "PASS" } else { "FAIL" }
        ));
        super::harness::finish(&weak, cx, &state_path, &report, r.pass);
    })
    .detach();
}
