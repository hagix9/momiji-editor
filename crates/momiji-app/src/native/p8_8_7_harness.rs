// SPDX-License-Identifier: Apache-2.0

//! Phase 8-8-7 GUI verification (`#[cfg(feature = "gui-test")]` ONLY): Vi mode.
//!
//! Runs inside the real Shell window. Every key goes through `Window::dispatch_keystroke`,
//! that is the application keystroke interceptor, the key bindings, the editor's key handler
//! and its input handler, in that order, exactly as typed keys do. Compositions use the
//! editor's own input-method entry points (`replace_and_mark_text_in_range`). The clipboard is
//! the isolated store of a gui-test build: the user's clipboard is never read or changed.
//! Real IME, menus and mouse input are verified in the real GUI acceptance, not here.
//!
//! The process exits with status 1 when any check fails; the report ends with
//! `P8_8_7_STATUS=PASS|FAIL`.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui::{
    AsyncWindowContext, ClipboardItem, Context, EntityInputHandler, Focusable, Keystroke,
    Modifiers, WeakEntity, Window,
};
use momiji_core::vi_parse::ViMode;
use momiji_core::{BytePos, Selection};

use super::Shell;
use super::a6_harness::wait_for;
use super::outline_panel::TabViewMode;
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
            "P8_8_7_{id}={} {detail}",
            if ok { "PASS" } else { "FAIL" }
        ));
        let partial = self.state_path.with_file_name("fixture.partial");
        let _ = std::fs::write(partial, self.lines.join("\n"));
    }

    fn measure(&mut self, id: &str, value: String) {
        self.lines.push(format!("P8_8_7_MEASURE_{id}={value}"));
    }
}

pub(super) fn text(s: &Shell, cx: &Context<Shell>) -> String {
    let ed = s.editor.read(cx);
    ed.app
        .snapshot(ed.view)
        .ok()
        .and_then(|snap| snap.text(BytePos(0)..BytePos(snap.byte_len())).ok())
        .unwrap_or_default()
}

pub(super) fn view(s: &Shell, cx: &Context<Shell>) -> ViewId {
    s.editor.read(cx).view
}

pub(super) fn selections(s: &Shell, cx: &Context<Shell>) -> Vec<Selection> {
    let ed = s.editor.read(cx);
    ed.app
        .view_state(ed.view)
        .map(|st| st.selections)
        .unwrap_or_default()
}

pub(super) fn head(s: &Shell, cx: &Context<Shell>) -> usize {
    selections(s, cx)
        .first()
        .map_or(usize::MAX, |sel| sel.head.0)
}

pub(super) fn state(
    s: &Shell,
    cx: &Context<Shell>,
) -> (String, Vec<Selection>, bool, usize, usize) {
    let ed = s.editor.read(cx);
    let st = ed.app.view_state(ed.view).ok();
    (
        text(s, cx),
        selections(s, cx),
        st.as_ref().is_some_and(|st| st.dirty),
        st.as_ref().map_or(0, |st| st.undo_depth),
        st.as_ref().map_or(0, |st| st.redo_depth),
    )
}

pub(super) fn select(s: &mut Shell, cx: &mut Context<Shell>, sels: Vec<Selection>) {
    s.editor.update(cx, |ed, _| {
        let view = ed.view;
        let _ = ed
            .app
            .dispatch(view, CommandId::SetSelection, CommandArgs::Selections(sels));
    });
}

pub(super) fn caret(p: usize) -> Selection {
    Selection::caret(BytePos(p))
}

pub(super) fn set_text(s: &mut Shell, cx: &mut Context<Shell>, t: &str) {
    s.editor.update(cx, |ed, _| {
        let view = ed.view;
        let len = ed.app.snapshot(view).map_or(0, |snap| snap.byte_len());
        let _ = ed.app.dispatch(
            view,
            CommandId::SetSelection,
            CommandArgs::Selections(vec![Selection {
                anchor: BytePos(0),
                head: BytePos(len),
            }]),
        );
        let _ = ed.app.dispatch(
            view,
            CommandId::ReplaceSelection,
            CommandArgs::Text(t.to_owned()),
        );
    });
}

pub(super) fn notice(s: &Shell) -> String {
    s.notice.as_ref().map(|n| n.to_string()).unwrap_or_default()
}

pub(super) fn mode(s: &Shell) -> ViMode {
    s.vi.probe().0
}

pub(super) fn clipboard_text(cx: &Context<Shell>) -> Option<String> {
    super::clipboard::read(cx).and_then(|item| item.text())
}

/// A typed character: `key_char` is the character, as AppKit reports it.
pub(super) fn char_key(c: &str) -> Keystroke {
    let upper = c.chars().any(|ch| ch.is_uppercase()) || "$^~:?*#%_+{}|<>\"!@&()".contains(c);
    Keystroke {
        key: c.to_lowercase(),
        key_char: Some(c.to_owned()),
        modifiers: Modifiers {
            shift: upper,
            ..Modifiers::default()
        },
    }
}

pub(super) fn named(key: &str) -> Keystroke {
    super::test_os::key(key)
}

pub(super) async fn pause(cx: &mut AsyncWindowContext, ms: u64) {
    cx.background_executor()
        .timer(Duration::from_millis(ms))
        .await;
}

pub(super) async fn focus_editor(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) {
    let _ = weak.update_in(cx, |s, w, cx| {
        let focus = s.editor.read(cx).focus.clone();
        w.focus(&focus);
    });
    pause(cx, 20).await;
}

/// Sends one keystroke through the real dispatch; returns the GUI thread time it took.
pub(super) async fn send(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    k: Keystroke,
) -> Duration {
    let _ = weak;
    let took = cx
        .update(|w, app| {
            let started = Instant::now();
            w.dispatch_keystroke(k, app);
            started.elapsed()
        })
        .unwrap_or(Duration::MAX);
    pause(cx, 15).await;
    took
}

/// Types `keys` (one character each) into the focused editor; returns the slowest key.
pub(super) async fn vi(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    keys: &str,
) -> Duration {
    focus_editor(weak, cx).await;
    let mut slowest = Duration::ZERO;
    for c in keys.chars() {
        let k = match c {
            '\u{1b}' => named("escape"),
            '\n' => named("enter"),
            '\u{16}' => named("ctrl-v"),
            '\u{12}' => named("ctrl-r"),
            '\u{6}' => named("ctrl-f"),
            '\u{2}' => named("ctrl-b"),
            '\u{4}' => named("ctrl-d"),
            '\u{15}' => named("ctrl-u"),
            c => char_key(&c.to_string()),
        };
        slowest = slowest.max(send(weak, cx, k).await);
    }
    slowest
}

pub(super) async fn reset_tabs(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) {
    tab_ops::set_close_prompt_answer(Some(1));
    let _ = weak.update_in(cx, |s, w, cx| {
        s.notice = None;
        if let Some(id) = s.tabs.first().map(|t| t.id) {
            s.close_tab_set(id, CloseSet::All, w, cx);
        }
    });
    let _ = wait_for(weak, cx, |s, _, cx| {
        (!s.bulk_op_running && !s.prompting && !s.editor.read(cx).bulk_running()).then_some(())
    })
    .await;
    tab_ops::set_close_prompt_answer(None);
    pause(cx, 50).await;
}

pub(super) async fn new_doc(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    t: &str,
) -> ViewId {
    let t = t.to_owned();
    let v = weak
        .update_in(cx, |s, w, cx| {
            s.new_tab(w, cx);
            set_text(s, cx, &t);
            select(s, cx, vec![caret(0)]);
            view(s, cx)
        })
        .expect("shell alive");
    pause(cx, 30).await;
    v
}

pub(super) fn set_vi(s: &mut Shell, on: bool, cx: &mut Context<Shell>) {
    if s.vi.enabled != on {
        s.toggle_vi_mode(cx);
    }
}

pub(super) fn big_text() -> String {
    let mut t = String::with_capacity(4_400_000);
    for i in 0..200_000 {
        t.push_str(&format!("行{i:06} line text 日本語 0123456789\n"));
    }
    t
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
            // The isolated test clipboard holds a sentinel; no Vi command may change it.
            super::clipboard::write(cx, ClipboardItem::new_string("SENTINEL-P887".into()));
        });

        // ---- D1: off by default; typing edits as before; the status says 通常.
        let _ = new_doc(&weak, cx, "abc\n").await;
        vi(&weak, cx, "jx").await;
        let d1 = weak
            .update_in(cx, |s, _, cx| {
                (
                    s.vi.enabled,
                    text(s, cx),
                    s.vi_status_label(false),
                    s.vi_command_view(cx).is_none(),
                )
            })
            .unwrap_or_default();
        r.check(
            "D1_DEFAULT_OFF_TYPING_UNCHANGED",
            !d1.0 && d1.1 == "jxabc\n" && d1.2 == "通常" && d1.3,
            format!("enabled={} text={:?} label={:?}", d1.0, d1.1, d1.2),
        );
        reset_tabs(&weak, cx).await;

        // ---- S1: switching on and off changes nothing in the document or its history.
        let _ = new_doc(&weak, cx, "one two\nthree\n").await;
        let s1 = weak
            .update_in(cx, |s, _, cx| {
                set_text(s, cx, "one two\nthree\nfour\n");
                select(
                    s,
                    cx,
                    vec![Selection {
                        anchor: BytePos(2),
                        head: BytePos(9),
                    }],
                );
                let before = state(s, cx);
                set_vi(s, true, cx);
                let on = state(s, cx);
                let label_on = s.vi_status_label(false);
                set_vi(s, false, cx);
                let off = state(s, cx);
                (before == on && on == off, label_on, before.2, before.3)
            })
            .unwrap_or_default();
        r.check(
            "S1_TOGGLE_KEEPS_TEXT_SELECTION_DIRTY_HISTORY",
            s1.0 && s1.1 == "Vi: NORMAL" && s1.2 && s1.3 > 0,
            format!("same={} label_on={:?} dirty={} undo_depth={}", s1.0, s1.1, s1.2, s1.3),
        );
        reset_tabs(&weak, cx).await;
        let _ = weak.update_in(cx, |s, _, cx| set_vi(s, true, cx));

        // ---- N1: NORMAL never inserts: unknown keys, digits and Tab, and text or a
        //      composition sent straight to the input handler (dictation, character viewer).
        let _ = new_doc(&weak, cx, "abc\n").await;
        vi(&weak, cx, "Q&\u{1b}").await;
        let _ = weak.update_in(cx, |_, _, _| {});
        send(&weak, cx, named("tab")).await;
        let n1 = weak
            .update_in(cx, |s, w, cx| {
                s.editor
                    .update(cx, |ed, cx| ed.replace_text_in_range(None, "ZZ", w, cx));
                s.editor.update(cx, |ed, cx| {
                    ed.replace_and_mark_text_in_range(None, "にほ", None, w, cx)
                });
                (text(s, cx), s.editor.read(cx).composing(), mode(s))
            })
            .unwrap_or_default();
        r.check(
            "N1_NORMAL_NEVER_INSERTS_TEXT",
            n1.0 == "abc\n" && !n1.1 && n1.2 == ViMode::Normal,
            format!("text={:?} composing={} mode={:?}", n1.0, n1.1, n1.2),
        );

        // ---- M1: motions on clusters, words, lines, with counts.
        let _ = new_doc(&weak, cx, "日本語 abc\nxy\n\nlast line\n").await;
        let mut m1 = Vec::new();
        for (keys, expect) in [
            ("l", 3usize),
            ("w", 10),
            ("b", 0),
            ("$", 12),
            ("0", 0),
            ("j", 14),
            ("G", 18),
            ("gg", 0),
            ("3j", 18),
            ("2k", 14),
            ("fy", 15),
            ("e", 21), // `e` skips the empty line (Vi)
        ] {
            vi(&weak, cx, keys).await;
            let got = weak.update_in(cx, |s, _, cx| head(s, cx)).unwrap_or(9999);
            m1.push((keys, expect, got));
        }
        r.check(
            "M1_MOTIONS_CLUSTERS_WORDS_LINES_COUNTS",
            m1.iter().all(|(_, e, g)| e == g),
            format!("{m1:?}"),
        );

        // ---- E1: operators, counts, one undo step each, redo; the clipboard is untouched.
        let _ = new_doc(&weak, cx, "foo bar baz\nline2\nline3\nline4\n").await;
        vi(&weak, cx, "dw").await;
        let e1_dw = weak.update_in(cx, |s, _, cx| text(s, cx)).unwrap_or_default();
        vi(&weak, cx, "j2dd").await;
        let e1_dd = weak.update_in(cx, |s, _, cx| text(s, cx)).unwrap_or_default();
        vi(&weak, cx, "u").await;
        let e1_u = weak.update_in(cx, |s, _, cx| text(s, cx)).unwrap_or_default();
        vi(&weak, cx, "\u{12}").await;
        let e1_r = weak.update_in(cx, |s, _, cx| text(s, cx)).unwrap_or_default();
        vi(&weak, cx, "uuP").await;
        let e1_p = weak
            .update_in(cx, |s, _, cx| (text(s, cx), clipboard_text(cx)))
            .unwrap_or_default();
        r.check(
            "E1_OPERATORS_COUNTS_ONE_UNDO_EACH_CLIPBOARD_UNTOUCHED",
            e1_dw == "bar baz\nline2\nline3\nline4\n"
                && e1_dd == "bar baz\nline4\n"
                && e1_u == "bar baz\nline2\nline3\nline4\n"
                && e1_r == "bar baz\nline4\n"
                && e1_p.0 == "line2\nline3\nfoo bar baz\nline2\nline3\nline4\n"
                && e1_p.1.as_deref() == Some("SENTINEL-P887"),
            format!(
                "dw={e1_dw:?} 2dd={e1_dd:?} u={e1_u:?} redo={e1_r:?} uuP={:?} clipboard={:?}",
                e1_p.0, e1_p.1
            ),
        );

        // ---- I1: INSERT uses the normal input path; Esc returns to NORMAL one character left.
        let _ = new_doc(&weak, cx, "ac\n").await;
        vi(&weak, cx, "a").await;
        let i1_mode = weak.update_in(cx, |s, _, _| mode(s)).ok();
        vi(&weak, cx, "b").await; // typed through the input handler
        let i1_typed = weak.update_in(cx, |s, _, cx| (text(s, cx), head(s, cx))).ok();
        vi(&weak, cx, "\u{1b}").await;
        let i1_back = weak
            .update_in(cx, |s, _, cx| (mode(s), head(s, cx), s.vi_status_label(false)))
            .ok();
        vi(&weak, cx, "o").await;
        vi(&weak, cx, "z\u{1b}").await;
        let i1_o = weak.update_in(cx, |s, _, cx| text(s, cx)).unwrap_or_default();
        r.check(
            "I1_INSERT_TYPING_ESC_BACK_ONE_OPEN_LINE",
            i1_mode == Some(ViMode::Insert)
                && i1_typed == Some(("abc\n".into(), 2))
                && i1_back == Some((ViMode::Normal, 1, "Vi: NORMAL".into()))
                && i1_o == "abc\nz\n",
            format!("mode={i1_mode:?} typed={i1_typed:?} back={i1_back:?} o={i1_o:?}"),
        );

        // ---- J1: a composition in INSERT: no key reaches Vi; the first Esc cancels the
        //      composition (INSERT stays), the second returns to NORMAL; switching Vi off during
        //      a composition is refused and keeps it.
        let _ = new_doc(&weak, cx, "x\n").await;
        vi(&weak, cx, "i").await;
        let _ = weak.update_in(cx, |s, w, cx| {
            s.editor.update(cx, |ed, cx| {
                ed.replace_and_mark_text_in_range(None, "にほん", None, w, cx)
            });
        });
        // (On macOS a key typed during a composition goes to the input method first; the
        // interceptor also stands aside while composing. A simulated key would commit the
        // composition here, so the real IME acceptance covers typing during a composition.)
        let j1_during = weak
            .update_in(cx, |s, _, cx| {
                let composing = s.editor.read(cx).composing();
                let before = s.vi.enabled;
                s.toggle_vi_mode(cx);
                (composing, mode(s), before == s.vi.enabled, notice(s))
            })
            .ok();
        send(&weak, cx, named("escape")).await;
        let j1_first = weak
            .update_in(cx, |s, _, cx| (s.editor.read(cx).composing(), mode(s), text(s, cx)))
            .ok();
        send(&weak, cx, named("escape")).await;
        let j1_second = weak.update_in(cx, |s, _, _| mode(s)).ok();
        r.check(
            "J1_COMPOSITION_ESC_CANCELS_FIRST_THEN_NORMAL_TOGGLE_REFUSED",
            j1_during
                .as_ref()
                .is_some_and(|d| d.0 && d.1 == ViMode::Insert && d.2 && d.3.contains("変換中"))
                && j1_first
                    .as_ref()
                    .is_some_and(|f| !f.0 && f.1 == ViMode::Insert && f.2 == "x\n")
                && j1_second == Some(ViMode::Normal),
            format!("during={j1_during:?} first_esc={j1_first:?} second_esc={j1_second:?}"),
        );
        // A committed composition in INSERT is inserted, and one undo removes it.
        vi(&weak, cx, "i").await;
        let j2 = weak
            .update_in(cx, |s, w, cx| {
                s.editor.update(cx, |ed, cx| {
                    ed.replace_and_mark_text_in_range(None, "かな", None, w, cx);
                    ed.replace_text_in_range(None, "仮名", w, cx);
                });
                text(s, cx)
            })
            .unwrap_or_default();
        vi(&weak, cx, "\u{1b}u").await;
        let j2_undo = weak.update_in(cx, |s, _, cx| text(s, cx)).unwrap_or_default();
        r.check(
            "J2_COMMIT_IN_INSERT_THEN_UNDO",
            j2 == "仮名x\n" && j2_undo == "x\n",
            format!("committed={j2:?} undone={j2_undo:?}"),
        );

        // ---- J3: after text typed in INSERT, Esc leaves the Vi cursor on the last typed
        //      character, and the next command starts there, not where INSERT began (G-2,
        //      found with the real IME: Esc, then `a` or `x`).
        let _ = new_doc(&weak, cx, "abc\n").await;
        let commit = |text: &'static str| {
            move |s: &mut Shell, w: &mut Window, cx: &mut Context<Shell>| {
                s.editor.update(cx, |ed, cx| {
                    ed.replace_and_mark_text_in_range(None, text, None, w, cx);
                    ed.replace_text_in_range(None, text, w, cx);
                });
            }
        };
        vi(&weak, cx, "i").await;
        let _ = weak.update_in(cx, commit("日本"));
        vi(&weak, cx, "\u{1b}a").await;
        let _ = weak.update_in(cx, commit("語"));
        vi(&weak, cx, "\u{1b}").await;
        let j3_append = weak.update_in(cx, |s, _, cx| text(s, cx)).unwrap_or_default();
        vi(&weak, cx, "x").await;
        let j3_delete = weak
            .update_in(cx, |s, _, cx| (text(s, cx), head(s, cx), mode(s)))
            .ok();
        r.check(
            "J3_ESC_FROM_INSERT_MOVES_VI_CURSOR",
            j3_append == "日本語abc\n"
                && j3_delete
                    .as_ref()
                    .is_some_and(|d| d.0 == "日本abc\n" && d.1 == 6 && d.2 == ViMode::Normal),
            format!("after_a={j3_append:?} after_x={j3_delete:?}"),
        );

        // ---- V1: VISUAL, VISUAL LINE and VISUAL BLOCK (the editor's rectangle).
        let _ = new_doc(&weak, cx, "hello world\nab日本\ncd漢字\n").await;
        vi(&weak, cx, "vll").await;
        let v1_sel = weak
            .update_in(cx, |s, _, cx| {
                (selections(s, cx), mode(s), s.vi_status_label(false))
            })
            .ok();
        // The box is on the Vi cursor (the last selected cluster), not on the selection's
        // exclusive end; a caret moved by other means is drawn where it is.
        let v1_box = weak
            .update_in(cx, |s, _, cx| s.editor.read(cx).vi_block_probe())
            .ok()
            .flatten();
        vi(&weak, cx, "d").await;
        let v1_d = weak.update_in(cx, |s, _, cx| text(s, cx)).unwrap_or_default();
        vi(&weak, cx, "Vy").await;
        let v1_y = weak
            .update_in(cx, |s, _, _| {
                s.vi.probe()
                    .2
                    .map(|reg| (reg.text.clone(), reg.kind))
            })
            .ok()
            .flatten();
        vi(&weak, cx, "j\u{16}jl").await;
        let v1_block = weak
            .update_in(cx, |s, _, cx| (s.editor.read(cx).has_rectangle(), mode(s)))
            .ok();
        vi(&weak, cx, "d").await;
        let v1_bd = weak
            .update_in(cx, |s, _, cx| (text(s, cx), s.editor.read(cx).has_rectangle(), mode(s)))
            .ok();
        r.check(
            "V1_VISUAL_LINE_BLOCK",
            v1_sel.as_ref().is_some_and(|v| {
                v.0 == vec![Selection {
                    anchor: BytePos(0),
                    head: BytePos(3),
                }] && v.1 == ViMode::Visual
                    && v.2 == "Vi: VISUAL"
            }) && v1_box == Some(BytePos(2)..BytePos(3))
                && v1_d == "lo world\nab日本\ncd漢字\n"
                && v1_y
                    == Some((
                        "lo world\n".into(),
                        momiji_core::vi_plan::RegisterKind::Lines,
                    ))
                && v1_block == Some((true, ViMode::VisualBlock))
                && v1_bd == Some(("lo world\n日本\n漢字\n".into(), false, ViMode::Normal)),
            format!("sel={v1_sel:?} box={v1_box:?} d={v1_d:?} Vy={v1_y:?} block={v1_block:?} block_d={v1_bd:?}"),
        );

        // ---- R1: read-only: changes refused with a notice, motions still work.
        let _ = new_doc(&weak, cx, "abc def\n").await;
        let _ = weak.update_in(cx, |s, _, cx| {
            s.editor.update(cx, |ed, _| {
                let v = ed.view;
                let _ = ed.app.set_view_read_only(v, true);
            });
        });
        vi(&weak, cx, "x").await;
        let r1_x = weak
            .update_in(cx, |s, _, cx| (text(s, cx), notice(s)))
            .unwrap_or_default();
        vi(&weak, cx, "ddi").await;
        let r1_rest = weak
            .update_in(cx, |s, _, cx| (text(s, cx), mode(s)))
            .ok();
        vi(&weak, cx, "w").await;
        let r1_w = weak.update_in(cx, |s, _, cx| head(s, cx)).unwrap_or(0);
        let _ = weak.update_in(cx, |s, _, cx| {
            s.editor.update(cx, |ed, _| {
                let v = ed.view;
                let _ = ed.app.set_view_read_only(v, false);
            });
        });
        r.check(
            "R1_READ_ONLY_REFUSED_MOTIONS_WORK",
            r1_x.0 == "abc def\n"
                && r1_x.1.contains("読み取り専用")
                && r1_rest == Some(("abc def\n".into(), ViMode::Normal))
                && r1_w == 4,
            format!("x={r1_x:?} dd_i={r1_rest:?} w_head={r1_w}"),
        );

        // ---- C1: several cursors: a Vi command is refused with a notice and every cursor
        //      stays; Esc returns to one cursor (the editor's own Esc).
        let _ = new_doc(&weak, cx, "aaa\nbbb\n").await;
        let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![caret(0), caret(4)]));
        vi(&weak, cx, "x").await;
        let c1 = weak
            .update_in(cx, |s, _, cx| (text(s, cx), selections(s, cx).len(), notice(s)))
            .unwrap_or_default();
        vi(&weak, cx, "\u{1b}").await;
        let c1_esc = weak.update_in(cx, |s, _, cx| selections(s, cx).len()).unwrap_or(0);
        r.check(
            "C1_MULTI_CURSOR_REFUSED_NOT_DROPPED",
            c1.0 == "aaa\nbbb\n" && c1.1 == 2 && c1.2.contains("複数カーソル") && c1_esc == 1,
            format!("text={:?} carets={} notice={:?} after_esc={c1_esc}", c1.0, c1.1, c1.2),
        );

        // ---- T1: pending keys and VISUAL never carry over to another tab.
        let _ = new_doc(&weak, cx, "first\n").await;
        let first = weak.update_in(cx, |s, _, _| s.active).unwrap_or(0);
        let _ = new_doc(&weak, cx, "second\nline\n").await;
        let second = weak.update_in(cx, |s, _, _| s.active).unwrap_or(0);
        vi(&weak, cx, "vl").await;
        let _ = weak.update_in(cx, |s, w, cx| s.activate_tab(first, w, cx));
        pause(cx, 30).await;
        vi(&weak, cx, "d").await; // pending in the first tab
        let _ = weak.update_in(cx, |s, w, cx| s.activate_tab(second, w, cx));
        pause(cx, 30).await;
        vi(&weak, cx, "d").await; // only one d here: nothing deleted
        let t1 = weak
            .update_in(cx, |s, _, cx| (text(s, cx), mode(s), s.vi_status_label(false)))
            .ok();
        vi(&weak, cx, "\u{1b}").await;
        r.check(
            "T1_TAB_SWITCH_DROPS_PENDING_AND_VISUAL",
            t1.as_ref().is_some_and(|t| {
                t.0 == "second\nline\n" && t.1 == ViMode::Normal && t.2 == "Vi: NORMAL d"
            }),
            format!("{t1:?}"),
        );
        // ---- T2: INSERT in one tab; the other tab shows NORMAL as soon as it is shown, and
        //      a typed `x` there is the NORMAL command, not text.
        vi(&weak, cx, "i").await;
        let _ = weak.update_in(cx, |s, w, cx| s.activate_tab(first, w, cx));
        pause(cx, 60).await;
        let t2_label = weak
            .update_in(cx, |s, _, _| s.vi_status_label(false))
            .unwrap_or_default();
        vi(&weak, cx, "x").await;
        let t2_text = weak.update_in(cx, |s, _, cx| text(s, cx)).unwrap_or_default();
        r.check(
            "T2_OTHER_TAB_STARTS_IN_NORMAL",
            t2_label == "Vi: NORMAL" && t2_text == "irst\n",
            format!("label={t2_label:?} text={t2_text:?}"),
        );
        reset_tabs(&weak, cx).await;

        // ---- L1: no Vi outside the plain-text editor: Markdown and outline views, the find
        //      field.
        let _ = new_doc(&weak, cx, "# head\nbody\n").await;
        let l1_md = weak
            .update_in(cx, |s, w, cx| {
                s.set_tab_view_mode(TabViewMode::MarkdownEdit, w, cx);
                (s.vi_status_label(false), s.vi_command_view(cx).is_none())
            })
            .ok();
        vi(&weak, cx, "x").await;
        let l1_md_text = weak.update_in(cx, |s, _, cx| text(s, cx)).unwrap_or_default();
        let _ = weak.update_in(cx, |s, w, cx| {
            s.set_tab_view_mode(TabViewMode::Outline, w, cx)
        });
        pause(cx, 30).await;
        let l1_outline = weak
            .update_in(cx, |s, _, cx| s.vi_command_view(cx).is_none())
            .unwrap_or(false);
        let _ = weak.update_in(cx, |s, w, cx| s.set_tab_view_mode(TabViewMode::Text, w, cx));
        pause(cx, 30).await;
        let _ = weak.update_in(cx, |s, w, cx| s.toggle_find(w, cx));
        pause(cx, 30).await;
        for c in ["j", "k", "x"] {
            send(&weak, cx, char_key(c)).await;
        }
        let l1_find = weak
            .update_in(cx, |s, w, cx| {
                let t = s.panels.find_input.read(cx).text();
                s.close_find_panel(w, cx);
                (t, text(s, cx))
            })
            .unwrap_or_default();
        r.check(
            "L1_NO_VI_IN_MARKDOWN_OUTLINE_FIND_FIELD",
            l1_md.as_ref().is_some_and(|m| m.0 == "Vi:—" && m.1)
                && l1_md_text.contains('x')
                && l1_outline
                && l1_find.0.ends_with("jkx")
                && l1_find.1 == l1_md_text,
            format!(
                "markdown={l1_md:?} markdown_text={l1_md_text:?} outline_off={l1_outline} find={l1_find:?}"
            ),
        );
        reset_tabs(&weak, cx).await;

        // ---- S2: search goes through the editor's own find: `*` `n` `N` `#` move between the
        //      matches of the word under the cursor; `/` opens the find field and gives it the
        //      keys (typed text goes to the field, not to the document).
        let _ = new_doc(&weak, cx, "foo bar foo bar foo\n").await;
        let mut s2 = Vec::new();
        for keys in ["*", "n", "N", "#"] {
            vi(&weak, cx, keys).await;
            s2.push(weak.update_in(cx, |s, _, cx| head(s, cx)).unwrap_or(usize::MAX));
        }
        vi(&weak, cx, "/").await;
        let s2_open = weak
            .update_in(cx, |s, w, cx| {
                let focused = s.panels.find_input.read(cx).focus_handle(cx).is_focused(w);
                (s.panels.show_find, focused)
            })
            .ok();
        send(&weak, cx, char_key("x")).await;
        let s2_after = weak
            .update_in(cx, |s, w, cx| {
                let field = s.panels.find_input.read(cx).text();
                let doc = text(s, cx);
                s.close_find_panel(w, cx);
                (field, doc, mode(s))
            })
            .ok();
        r.check(
            "S2_SEARCH_USES_EDITOR_FIND",
            s2 == [8, 16, 8, 0]
                && s2_open == Some((true, true))
                && s2_after.as_ref().is_some_and(|a| {
                    a.0.ends_with('x') && a.1 == "foo bar foo bar foo\n" && a.2 == ViMode::Normal
                }),
            format!("heads(* n N #)={s2:?} slash={s2_open:?} after={s2_after:?}"),
        );
        reset_tabs(&weak, cx).await;

        // ---- K1: counts are capped; an over-large count is refused with a notice.
        let _ = new_doc(&weak, cx, "a\nb\n").await;
        vi(&weak, cx, "100000").await;
        let k1 = weak
            .update_in(cx, |s, _, cx| (notice(s), s.vi.probe().1, text(s, cx)))
            .unwrap_or_default();
        vi(&weak, cx, "99999j").await;
        let k1_j = weak.update_in(cx, |s, _, cx| head(s, cx)).unwrap_or(0);
        r.check(
            "K1_COUNT_CAP",
            k1.0.contains("99999") && !k1.1 && k1.2 == "a\nb\n" && k1_j == 2,
            format!("notice={:?} pending={} text={:?} 99999j_head={k1_j}", k1.0, k1.1, k1.2),
        );

        // ---- B1: a large document: motions and a large delete stay quick, a large undo
        //      runs in the background (the R1 path) and restores the text.
        let big = big_text();
        let _ = new_doc(&weak, cx, &big).await;
        let b1_g = vi(&weak, cx, "G").await;
        let b1_gg = vi(&weak, cx, "gg").await;
        let b1_j = vi(&weak, cx, "50000j").await;
        let b1_w = vi(&weak, cx, "99w").await;
        let b1_yank = vi(&weak, cx, "ggVGy").await;
        let b1_put = vi(&weak, cx, "P").await;
        let b1_put_len = weak.update_in(cx, |s, _, cx| text(s, cx).len()).unwrap_or(0);
        let b1_put_undo = vi(&weak, cx, "u").await;
        let _ = wait_for(&weak, cx, |s, _, cx| {
            (!s.editor.read(cx).bulk_running()).then_some(())
        })
        .await;
        let b1_case = vi(&weak, cx, "ggVGU").await;
        let b1_case_undo = vi(&weak, cx, "u").await;
        let _ = wait_for(&weak, cx, |s, _, cx| {
            (!s.editor.read(cx).bulk_running()).then_some(())
        })
        .await;
        let b1_block = vi(&weak, cx, "gg\u{16}50000jllly").await;
        // Phase 8-8-7-R1 (IA-05): a block of 2000 rows or more is copied in the background and
        // Vi keys are refused meanwhile; the next command waits for the copy (the register).
        let b1_block_reg = wait_for(&weak, cx, |s, _, _| {
            (!s.vi.probe_yank_pending()).then(|| s.vi.probe().2.map(|r| r.text.len()))
        })
        .await
        .flatten();
        let b1_indent = vi(&weak, cx, "gg>G").await;
        let b1_indent_bg = weak
            .update_in(cx, |s, _, cx| s.editor.read(cx).bulk_running())
            .unwrap_or(false);
        let _ = wait_for(&weak, cx, |s, _, cx| {
            (!s.editor.read(cx).bulk_running()).then_some(())
        })
        .await;
        vi(&weak, cx, "u").await;
        let _ = wait_for(&weak, cx, |s, _, cx| {
            (!s.editor.read(cx).bulk_running()).then_some(())
        })
        .await;
        let b1_back = weak.update_in(cx, |s, _, cx| text(s, cx) == big).unwrap_or(false);
        r.measure(
            "B1_LARGE_KEY_MS",
            format!(
                "ggVGy={:.2} P={:.2} P_undo={:.2} ggVGU={:.2} U_undo={:.2} block_50000_rows_y={:.2} >G={:.2}(background={b1_indent_bg})",
                b1_yank.as_secs_f64() * 1e3,
                b1_put.as_secs_f64() * 1e3,
                b1_put_undo.as_secs_f64() * 1e3,
                b1_case.as_secs_f64() * 1e3,
                b1_case_undo.as_secs_f64() * 1e3,
                b1_block.as_secs_f64() * 1e3,
                b1_indent.as_secs_f64() * 1e3
            ),
        );
        r.check(
            "B2_LARGE_YANK_PUT_CASE_INDENT_RESTORED",
            b1_put_len == 2 * big.len() && b1_back && b1_block_reg.is_some_and(|n| n > 0),
            format!(
                "put_len={b1_put_len} expected={} restored={b1_back} block_register_bytes={b1_block_reg:?}",
                2 * big.len()
            ),
        );
        let b1_dd = vi(&weak, cx, "gg99999dd").await;
        let b1_after = weak
            .update_in(cx, |s, _, cx| text(s, cx).len())
            .unwrap_or(0);
        let b1_u = vi(&weak, cx, "u").await;
        let b1_done = wait_for(&weak, cx, |s, _, cx| {
            (!s.editor.read(cx).bulk_running()).then_some(())
        })
        .await
        .is_some();
        let b1_restored = weak
            .update_in(cx, |s, _, cx| text(s, cx) == big)
            .unwrap_or(false);
        r.measure(
            "B1_KEY_MS",
            format!(
                "G={:.2} gg={:.2} 50000j={:.2} 99w={:.2} 99999dd={:.2} u={:.2}",
                b1_g.as_secs_f64() * 1e3,
                b1_gg.as_secs_f64() * 1e3,
                b1_j.as_secs_f64() * 1e3,
                b1_w.as_secs_f64() * 1e3,
                b1_dd.as_secs_f64() * 1e3,
                b1_u.as_secs_f64() * 1e3
            ),
        );
        r.check(
            "B1_LARGE_DOCUMENT_DELETE_AND_BACKGROUND_UNDO",
            b1_after == big.len() - big.lines().take(99_999).map(|l| l.len() + 1).sum::<usize>()
                && b1_done
                && b1_restored
                && b1_u < Duration::from_millis(100),
            format!(
                "after_len={b1_after} undo_done={b1_done} restored={b1_restored} undo_key_ms={:.2}",
                b1_u.as_secs_f64() * 1e3
            ),
        );
        reset_tabs(&weak, cx).await;

        // ---- X1: the clipboard was never changed by Vi, and Vi off again behaves as before.
        let x1 = weak
            .update_in(cx, |s, _, cx| {
                set_vi(s, false, cx);
                clipboard_text(cx)
            })
            .ok()
            .flatten();
        let _ = new_doc(&weak, cx, "q\n").await;
        vi(&weak, cx, "dd").await;
        let x1_text = weak.update_in(cx, |s, _, cx| text(s, cx)).unwrap_or_default();
        r.check(
            "X1_CLIPBOARD_UNCHANGED_AND_OFF_AGAIN_TYPES",
            x1.as_deref() == Some("SENTINEL-P887") && x1_text == "ddq\n",
            format!("clipboard={x1:?} text={x1_text:?}"),
        );

        let mut report = r.lines.join("\n");
        report.push_str(&format!(
            "\nP8_8_7_STATUS={}\n",
            if r.pass { "PASS" } else { "FAIL" }
        ));
        super::harness::finish(&weak, cx, &state_path, &report, r.pass);
    })
    .detach();
}
