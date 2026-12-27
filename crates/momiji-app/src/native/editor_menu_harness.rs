// SPDX-License-Identifier: Apache-2.0
//! gui-test only: the menu of a right click in the text, and Ctrl and the wheel. The menu is
//! opened with `Shell::open_editor_menu`, the body of the element's listener, at places taken
//! from the painted frame; keys go through the window's real dispatch. Each check prints
//! `P10_4_M_<id>=PASS|FAIL`. The clipboard is the test store of `clipboard.rs`.

use super::*;
use editor_menu::EditorMenuItem;
use gpui::{EntityInputHandler, Modifiers, MouseMoveEvent, Pixels, Point};
use momiji_core::BytePos;
use std::path::PathBuf;
use std::time::Duration;

type Weak = gpui::WeakEntity<Shell>;
type Acx = gpui::AsyncWindowContext;
type Cx<'a> = Context<'a, Shell>;

const KEY: &str = if cfg!(windows) { "ctrl" } else { "cmd" };

/// Half and full width, mixed, tabs, uneven lines, an empty line, emoji and combining marks.
const TEXT: &str = "abcdefghijkl0123456789\n日本語の文章がここにあります\nab日本cd語ef漢字gh\na\tb\tcdefg\thi\nshort\n\ne👨‍👩‍👧x か\u{3099}き y z 0123\n最後の行 last line 0123\n";

struct Scenes {
    weak: Weak,
    dir: PathBuf,
    lines: String,
    pass: bool,
}

/// What an action can change.
#[derive(Clone, Debug, PartialEq)]
struct Seen {
    text: String,
    selections: Vec<(usize, usize)>,
    rectangle: Option<(usize, usize, usize, usize)>,
    undo: usize,
    redo: usize,
    clipboard: Option<String>,
}

fn seen(s: &Shell, cx: &Cx) -> Seen {
    let ed = s.editor.read(cx);
    let state = ed.app.view_state(ed.view).expect("view");
    let snap = ed.app.snapshot(ed.view).expect("text");
    Seen {
        text: snap
            .text(BytePos(0)..BytePos(snap.byte_len()))
            .expect("text"),
        selections: (state.selections.iter())
            .map(|x| (x.anchor.0, x.head.0))
            .collect(),
        rectangle: (ed.rectangle_for_test()).map(|r| {
            (
                r.rows.start.0,
                r.rows.end.0,
                r.columns.start.0,
                r.columns.end.0,
            )
        }),
        undo: state.undo_depth,
        redo: state.redo_depth,
        clipboard: clipboard::read(cx).and_then(|c| c.text()),
    }
}

fn set_clipboard(cx: &Cx, text: &str) {
    clipboard::write(cx, gpui::ClipboardItem::new_string(text.into()));
}

fn press(button: MouseButton, at: Point<Pixels>, alt: bool) -> gpui::MouseDownEvent {
    gpui::MouseDownEvent {
        button,
        position: at,
        modifiers: Modifiers {
            alt,
            ..Modifiers::default()
        },
        click_count: 1,
        first_mouse: false,
    }
}

impl Scenes {
    fn check(&mut self, id: &str, ok: bool, detail: String) {
        self.pass &= ok;
        let word = if ok { "PASS" } else { "FAIL" };
        let detail = detail.replace('\n', "\\n");
        self.lines
            .push_str(&format!("P10_4_M_{id}={word} {detail}\n"));
        let _ = std::fs::write(self.dir.with_file_name("fixture.partial"), &self.lines);
    }

    fn now<R>(&self, cx: &mut Acx, f: impl FnOnce(&mut Shell, &mut Window, &mut Cx) -> R) -> R {
        self.weak.update_in(cx, f).expect("window")
    }

    async fn pause(&self, cx: &mut Acx, ms: u64) {
        let timer = cx.background_executor().timer(Duration::from_millis(ms));
        timer.await;
    }

    /// Waits until the frame shows the text as it is now.
    async fn painted(&self, cx: &mut Acx) {
        for _ in 0..200 {
            self.now(cx, |s, _, cx| s.editor.update(cx, |_, cx| cx.notify()));
            self.pause(cx, 15).await;
            let done = self.now(cx, |s, _, cx| {
                let ed = s.editor.read(cx);
                let state = ed.app.view_state(ed.view).expect("view");
                ed.frame_revision() == Some(state.revision)
            });
            if done {
                return;
            }
        }
    }

    async fn open(&self, cx: &mut Acx, text: &str) {
        self.now(cx, |s, w, cx| {
            s.open_text_in_new_tab(text, "無題", w, cx);
            s.focus_editor(w, cx);
        });
        self.pause(cx, 40).await;
        self.painted(cx).await;
    }

    async fn key(&self, cx: &mut Acx, key: &str) {
        self.now(cx, |s, w, cx| s.focus_editor(w, cx));
        let stroke = gpui::Keystroke::parse(key).expect("key");
        let _ = cx.update(|w, app| w.dispatch_keystroke(stroke, app));
        self.pause(cx, 25).await;
    }

    /// The middle of the left edge of the character at `byte`, moved right by `dx`.
    fn place(&self, cx: &mut Acx, byte: usize, dx: f32) -> Point<Pixels> {
        self.now(cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            let (rect, _) = ed.painted_rect(BytePos(byte)).expect("a painted place");
            gpui::point(rect.left() + px(dx), rect.top() + rect.size.height / 2.)
        })
    }

    fn right_click(&self, cx: &mut Acx, at: Point<Pixels>) -> bool {
        self.now(cx, |s, w, cx| {
            s.open_editor_menu(&press(MouseButton::Right, at, false), w, cx);
            s.editor_menu.is_some()
        })
    }

    fn choose(&self, cx: &mut Acx, action: EditorAction) {
        self.now(cx, |s, w, cx| {
            s.run_editor_menu_item(EditorMenuItem::Edit(action), w, cx);
        });
    }

    fn enabled(&self, cx: &mut Acx) -> Vec<EditorMenuItem> {
        self.now(cx, |s, _, cx| {
            let items = s.editor_menu_items(cx).into_iter();
            items.filter(|(_, on)| *on).map(|(i, _)| i).collect()
        })
    }

    fn seen(&self, cx: &mut Acx) -> Seen {
        self.now(cx, |s, _, cx| seen(s, cx))
    }

    fn select(&self, cx: &mut Acx, ranges: &[(usize, usize)]) {
        let all = ranges.iter().map(|(a, h)| momiji_core::Selection {
            anchor: BytePos(*a),
            head: BytePos(*h),
        });
        let all: Vec<_> = all.collect();
        self.now(cx, |s, _, cx| {
            s.editor.update(cx, |ed, cx| {
                let view = ed.view;
                ed.set_rectangle_for_test(None);
                ed.app
                    .dispatch(
                        view,
                        crate::CommandId::SetSelection,
                        crate::CommandArgs::Selections(all),
                    )
                    .expect("selection");
                cx.notify();
            })
        });
    }

    /// Draws a rectangle with the mouse, from one painted place to another.
    fn drag_rectangle(&self, cx: &mut Acx, from: Point<Pixels>, to: Point<Pixels>) {
        self.now(cx, |s, w, cx| {
            s.editor.update(cx, |ed, cx| {
                ed.mouse_down(&press(MouseButton::Left, from, true), w, cx);
                let event = MouseMoveEvent {
                    position: to,
                    pressed_button: Some(MouseButton::Left),
                    modifiers: Modifiers {
                        alt: true,
                        ..Modifiers::default()
                    },
                };
                ed.mouse_drag(&event, w, cx);
                let up = gpui::MouseUpEvent {
                    button: MouseButton::Left,
                    position: to,
                    modifiers: Modifiers::default(),
                    click_count: 1,
                };
                ed.handle_test_input(&gpui::PlatformInput::MouseUp(up), w, cx);
            })
        });
    }
}

pub(super) fn run(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    cx.spawn_in(window, async move |weak, cx| {
        let dir = state_path.parent().expect("folder").join("p104m");
        std::fs::create_dir_all(&dir).expect("folder");
        let mut t = Scenes {
            weak: weak.clone(),
            dir,
            lines: String::new(),
            pass: true,
        };
        let _ = weak.update(cx, |s, _| s.isolated = false);
        ordinary_selection(&mut t, cx).await;
        rectangle(&mut t, cx).await;
        rectangle_scrolled(&mut t, cx).await;
        other_states(&mut t, cx).await;
        composing_and_held(&mut t, cx).await;
        ai_items(&mut t, cx).await;
        zoom(&mut t, cx).await;
        t.lines.push_str(&format!(
            "P10_4_MENU_STATUS={}\n",
            if t.pass { "PASS" } else { "FAIL" }
        ));
        super::harness::finish(&weak, cx, &state_path, &t.lines, t.pass);
    })
    .detach();
}

const ALL: [EditorAction; 7] = [
    EditorAction::Undo,
    EditorAction::Redo,
    EditorAction::Cut,
    EditorAction::Copy,
    EditorAction::Paste,
    EditorAction::DeleteForward,
    EditorAction::SelectAll,
];

fn edits(actions: &[EditorAction]) -> Vec<EditorMenuItem> {
    actions.iter().map(|a| EditorMenuItem::Edit(*a)).collect()
}

async fn ordinary_selection(t: &mut Scenes, cx: &mut Acx) {
    t.now(cx, |_, _, cx| set_clipboard(cx, "貼"));
    t.open(cx, TEXT).await;
    let before = t.seen(cx);
    let at = t.place(cx, 5, 1.0);
    let opened = t.right_click(cx, at);
    let shown = t.seen(cx);
    let offered = t.enabled(cx);
    t.pause(cx, 60).await; // The menu is painted once.
    t.key(cx, "escape").await;
    let closed = t.now(cx, |s, w, cx| {
        s.editor_menu.is_none() && s.editor.read(cx).focus.is_focused(w)
    });
    let mut want = before.clone();
    want.selections = vec![(5, 5)];
    t.check(
        "N1_NO_SELECTION_MOVES_THE_CARET_ONLY",
        opened
            && shown == want
            && closed
            && t.seen(cx) == want
            && offered == edits(&[EditorAction::Paste, EditorAction::SelectAll]),
        format!("{:?} offered={offered:?} closed={closed}", shown.selections),
    );

    t.select(cx, &[(3, 9)]);
    let before = t.seen(cx);
    let at = t.place(cx, 6, 1.0);
    let opened = t.right_click(cx, at);
    let inside = t.seen(cx);
    let offered = t.enabled(cx);
    t.now(cx, |s, _, _| s.editor_menu = None);
    let at = t.place(cx, 15, 1.0);
    let again = t.right_click(cx, at);
    let outside = t.seen(cx);
    // The characters right before and right after the selection are outside.
    let mut beside = Vec::new();
    for (byte, dx) in [(3, -2.0), (9, 2.0)] {
        t.now(cx, |s, _, _| s.editor_menu = None);
        t.select(cx, &[(3, 9)]);
        let at = t.place(cx, byte, dx);
        t.right_click(cx, at);
        beside.push(t.seen(cx).selections);
    }
    let again = again && beside == [vec![(3, 3)], vec![(9, 9)]];
    t.now(cx, |s, _, _| s.editor_menu = None);
    t.check(
        "N2_INSIDE_KEEPS_AND_OUTSIDE_MOVES",
        opened
            && again
            && inside == before
            && outside.selections == vec![(15, 15)]
            && outside.text == before.text
            && outside.undo == before.undo
            && offered == edits(&ALL[2..]),
        format!("{:?} -> {:?}", inside.selections, outside.selections),
    );

    let mut all_equal = true;
    let mut detail = String::new();
    for (action, key) in keys() {
        t.now(cx, |_, _, cx| set_clipboard(cx, "貼り付け"));
        t.select(cx, &[(3, 9)]);
        let start = t.seen(cx);
        t.key(cx, &key).await;
        let by_key = t.seen(cx);
        t.key(cx, &format!("{KEY}-z")).await;
        let undone = t.seen(cx);
        t.now(cx, |_, _, cx| set_clipboard(cx, "貼り付け"));
        t.select(cx, &[(3, 9)]);
        t.painted(cx).await;
        let at = t.place(cx, 6, 1.0);
        t.right_click(cx, at);
        t.choose(cx, action);
        let by_menu = t.seen(cx);
        let changes = action != EditorAction::Copy;
        let changed = (by_menu.text != start.text) == changes;
        if changes {
            t.painted(cx).await;
            let at = t.place(cx, 0, 1.0);
            t.right_click(cx, at);
            t.choose(cx, EditorAction::Undo);
        }
        let ok = same(&by_key, &by_menu)
            && changed
            && undone.text == start.text
            && t.seen(cx).text == start.text;
        all_equal &= ok;
        detail.push_str(&format!("{action:?}={ok} "));
    }
    t.check("N3_MENU_AND_KEYS_DO_THE_SAME", all_equal, detail);
}

fn keys() -> [(EditorAction, String); 4] {
    [
        (EditorAction::Copy, format!("{KEY}-c")),
        (EditorAction::Cut, format!("{KEY}-x")),
        (EditorAction::Paste, format!("{KEY}-v")),
        (EditorAction::DeleteForward, "delete".into()),
    ]
}

/// Equal but for the length of the undo history, which the first run made longer.
fn same(a: &Seen, b: &Seen) -> bool {
    a.text == b.text
        && a.selections == b.selections
        && a.rectangle == b.rectangle
        && a.clipboard == b.clipboard
}

/// The byte where line `line` of `text` starts.
fn line_start(text: &str, line: usize) -> usize {
    text.split_inclusive('\n').take(line).map(str::len).sum()
}

async fn rectangle(t: &mut Scenes, cx: &mut Acx) {
    // A rectangle over ASCII: every result is known.
    t.open(cx, "abcdef\nghijkl\nmnopqr\n").await;
    let (from, to, middle) = (
        t.place(cx, 1, 0.0),
        t.place(cx, 14 + 4, 0.0),
        t.place(cx, 7 + 2, 2.0),
    );
    let mut results = Vec::new();
    for (action, text, copied) in [
        (
            EditorAction::Copy,
            "abcdef\nghijkl\nmnopqr\n",
            "bcd\nhij\nnop",
        ),
        (EditorAction::Cut, "aef\ngkl\nmqr\n", "bcd\nhij\nnop"),
        (EditorAction::Paste, "a1ef\ng2kl\nm3qr\n", "1\n2\n3"),
        (EditorAction::DeleteForward, "aef\ngkl\nmqr\n", "1\n2\n3"),
    ] {
        t.now(cx, |_, _, cx| set_clipboard(cx, "1\n2\n3"));
        t.painted(cx).await;
        t.drag_rectangle(cx, from, to);
        let before = t.seen(cx);
        let opened = t.right_click(cx, middle);
        let kept = t.seen(cx) == before && before.rectangle == Some((0, 3, 1, 4));
        let offered = t.enabled(cx);
        t.pause(cx, 40).await;
        t.choose(cx, action);
        let after = t.seen(cx);
        let mut ok = opened
            && kept
            && offered.contains(&EditorMenuItem::Edit(action))
            && after.text == text
            && after.clipboard.as_deref() == Some(copied);
        if action == EditorAction::Copy {
            ok &= after.rectangle == before.rectangle;
        } else {
            ok &= after.undo == before.undo + 1;
            t.painted(cx).await;
            t.right_click(cx, from);
            t.choose(cx, EditorAction::Undo);
            ok &= t.seen(cx).text == before.text;
            t.painted(cx).await;
            t.right_click(cx, from);
            t.choose(cx, EditorAction::Redo);
            ok &= t.seen(cx).text == text;
            t.now(cx, |s, w, cx| s.route(EditorAction::Undo, w, cx));
        }
        results.push((action, ok, kept));
    }
    t.check(
        "R1_COPY_CUT_PASTE_DELETE_UNDO_REDO",
        results.iter().all(|r| r.1),
        format!("(action, ok, kept at the right click) {results:?}"),
    );

    // Closing changes nothing; a right click outside gives an ordinary caret and no edit.
    t.painted(cx).await;
    t.drag_rectangle(cx, from, to);
    let before = t.seen(cx);
    t.right_click(cx, middle);
    t.key(cx, "escape").await;
    let cancelled = t.seen(cx);
    // Column 5 of the middle row: right of the rectangle.
    let beside = t.place(cx, 7 + 5, 3.0);
    t.right_click(cx, beside);
    let outside = t.seen(cx);
    t.now(cx, |s, _, _| s.editor_menu = None);
    t.check(
        "R2_CLOSING_KEEPS_IT_AND_OUTSIDE_EDITS_NOTHING",
        cancelled == before
            && outside.rectangle.is_none()
            && outside.selections.len() == 1
            && outside.text == before.text
            && outside.undo == before.undo
            && outside.clipboard == before.clipboard,
        format!("{:?} -> {:?}", cancelled.rectangle, outside.selections),
    );

    // A rectangle without width is a caret in every row, and pasting fills them all.
    t.open(cx, "abcdef\nghijkl\nmnopqr\n").await;
    let (from, to) = (t.place(cx, 2, 0.0), t.place(cx, 14 + 2, 0.0));
    t.drag_rectangle(cx, from, to);
    let before = t.seen(cx);
    let at = t.place(cx, 7 + 2, 1.0);
    t.right_click(cx, at);
    let kept = t.seen(cx) == before && before.rectangle == Some((0, 3, 2, 2));
    let offered = t.enabled(cx);
    t.now(cx, |_, _, cx| set_clipboard(cx, "*"));
    t.choose(cx, EditorAction::Paste);
    let after = t.seen(cx);
    t.check(
        "R6_WITHOUT_WIDTH",
        kept && after.text == "ab*cdef\ngh*ijkl\nmn*opqr\n"
            && offered == edits(&[EditorAction::Paste, EditorAction::SelectAll]),
        format!("kept={kept} {:?} offered={offered:?}", after.text),
    );

    // The mixed text: the same as with the keys, whatever the cells hold.
    t.open(cx, TEXT).await;
    let start = |line, extra| line_start(TEXT, line) + extra;
    let cases = [
        ("half_width", start(0, 2), start(0, 9), 0.0),
        ("full_width", start(1, 3), start(1, 15), 0.0),
        ("mixed_lines", start(0, 4), start(2, 15), 0.0),
        ("tabs", start(3, 2), start(3, 7), 0.0),
        ("through_short_and_empty", start(3, 0), start(6, 20), 0.0),
        ("past_the_line_ends", start(4, 3), start(5, 0), 90.0),
        ("emoji_and_marks", start(6, 0), start(6, 24), 0.0),
        ("all_lines", start(0, 2), start(7, 13), 0.0),
    ];
    let mut detail = String::new();
    let mut ok = true;
    let mut changed_text = 0;
    for (name, from, to, dx) in cases {
        for (action, key) in keys() {
            for paste in ["＊", "1\n2"] {
                if action != EditorAction::Paste && paste != "＊" {
                    continue;
                }
                let mut ends = Vec::new();
                let mut kept = true;
                for menu in [false, true] {
                    t.now(cx, |_, _, cx| set_clipboard(cx, paste));
                    t.painted(cx).await;
                    let (a, b) = (t.place(cx, from, 0.0), t.place(cx, to, dx));
                    t.drag_rectangle(cx, a, b);
                    let before = t.seen(cx);
                    kept &= before.rectangle.is_some() && before.text == TEXT;
                    if menu {
                        let inside = gpui::point(a.x + px(1.0), a.y);
                        t.right_click(cx, inside);
                        kept &= t.seen(cx) == before;
                        t.choose(cx, action);
                    } else {
                        t.key(cx, &key).await;
                    }
                    let after = t.seen(cx);
                    if after.text != TEXT {
                        changed_text += 1;
                        kept &= after.undo == before.undo + 1;
                        t.now(cx, |s, w, cx| s.route(EditorAction::Undo, w, cx));
                    }
                    kept &= t.seen(cx).text == TEXT;
                    let error = t.now(cx, |s, _, cx| {
                        s.editor
                            .read(cx)
                            .last_error_for_test()
                            .map(|e| format!("{e:?}"))
                    });
                    ends.push((after, error));
                }
                let equal = same(&ends[0].0, &ends[1].0);
                if !(equal && kept) {
                    ok = false;
                    detail.push_str(&format!("{name}/{action:?}: kept={kept} {ends:?} "));
                }
            }
        }
        detail.push_str(&format!("{name} "));
    }
    t.check(
        "R3_MIXED_TEXT_SAME_AS_THE_KEYS",
        ok && changed_text >= 32,
        format!("changed={changed_text} {detail}"),
    );

    // Read-only: copying works, nothing that changes the text is offered or runs.
    t.painted(cx).await;
    let (a, b) = (t.place(cx, 2, 0.0), t.place(cx, start(2, 6), 0.0));
    t.drag_rectangle(cx, a, b);
    set_read_only(t, cx, true);
    let before = t.seen(cx);
    t.right_click(cx, gpui::point(a.x + px(1.0), a.y));
    let offered = t.enabled(cx);
    for action in [
        EditorAction::Cut,
        EditorAction::Paste,
        EditorAction::DeleteForward,
        EditorAction::Undo,
    ] {
        t.right_click(cx, gpui::point(a.x + px(1.0), a.y));
        t.choose(cx, action);
    }
    let after = t.seen(cx);
    set_read_only(t, cx, false);
    t.check(
        "R4_READ_ONLY_ONLY_COPIES",
        after == before
            && before.rectangle.is_some()
            && offered == edits(&[EditorAction::Copy, EditorAction::SelectAll]),
        format!("offered={offered:?} unchanged={}", after == before),
    );
}

fn set_read_only(t: &Scenes, cx: &mut Acx, on: bool) {
    t.now(cx, |s, _, cx| {
        s.editor.update(cx, |ed, _| {
            let view = ed.view;
            ed.app.set_view_read_only(view, on).expect("read only");
        })
    });
}

async fn rectangle_scrolled(t: &mut Scenes, cx: &mut Acx) {
    let line: String = (0..60).map(|i| format!("{i:03}日本 ")).collect();
    let text = format!("{line}\n{line}\n{line}\n");
    let wrapped = t.now(cx, |s, w, cx| {
        let was = std::mem::replace(&mut s.wrap, false);
        s.apply_style(w, cx);
        was
    });
    t.open(cx, &text).await;
    // Only what is shown is laid out, so the rows are found before scrolling.
    let top = t.place(cx, 0, 0.0).y;
    let low = t.place(cx, 2 * (line.len() + 1), 0.0).y;
    t.now(cx, |s, w, cx| {
        let at = s.editor.read(cx).frame_bounds().expect("frame").center();
        let event = gpui::ScrollWheelEvent {
            position: at,
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(-900.0), px(0.0))),
            modifiers: Modifiers::default(),
            touch_phase: gpui::TouchPhase::Moved,
        };
        s.editor.update(cx, |ed, cx| {
            ed.handle_test_input(&gpui::PlatformInput::ScrollWheel(event), w, cx)
        });
    });
    t.painted(cx).await;
    t.pause(cx, 60).await;
    let moved = t.now(cx, |s, _, cx| s.editor.read(cx).horizontal_offset());
    let b = t.now(cx, |s, _, cx| {
        s.editor.read(cx).frame_bounds().expect("frame")
    });
    let x = b.left() + b.size.width / 2.;
    let (from, to) = (gpui::point(x, top), gpui::point(x + px(120.0), low));
    let mut ends = Vec::new();
    let mut kept = moved > 0;
    for menu in [false, true] {
        t.painted(cx).await;
        t.drag_rectangle(cx, from, to);
        let before = t.seen(cx);
        if menu {
            t.right_click(cx, gpui::point(x + px(40.0), top));
            kept &= t.seen(cx) == before;
            kept &= t.now(cx, |s, _, cx| s.editor.read(cx).horizontal_offset()) == moved;
            t.choose(cx, EditorAction::Cut);
        } else {
            t.key(cx, &format!("{KEY}-x")).await;
        }
        ends.push(t.seen(cx));
        t.now(cx, |s, w, cx| s.route(EditorAction::Undo, w, cx));
        // Undo shows the change, which may scroll back.
        t.painted(cx).await;
        let now = t.now(cx, |s, _, cx| s.editor.read(cx).horizontal_offset());
        kept &= now == moved;
    }
    t.check(
        "R5_SCROLLED_SIDEWAYS_SAME_AS_THE_KEYS",
        kept && same(&ends[0], &ends[1]) && ends[0].text != text,
        format!("offset={moved} kept={kept} copied={:?}", ends[1].clipboard),
    );
    t.now(cx, |s, w, cx| {
        s.wrap = wrapped;
        s.apply_style(w, cx);
    });
}

async fn other_states(t: &mut Scenes, cx: &mut Acx) {
    // Several selections stay when one of them is clicked, and all are cut.
    t.now(cx, |_, _, cx| set_clipboard(cx, "x"));
    t.open(cx, "aaa bbb ccc\nddd\n").await;
    t.select(cx, &[(0, 3), (8, 11)]);
    let before = t.seen(cx);
    let at = t.place(cx, 9, 1.0);
    t.right_click(cx, at);
    let kept = t.seen(cx) == before;
    t.choose(cx, EditorAction::Cut);
    let after = t.seen(cx);
    t.check(
        "S1_SEVERAL_SELECTIONS",
        kept && after.text == " bbb \nddd\n" && after.clipboard.as_deref() == Some("aaa\nccc"),
        format!("kept={kept} {after:?}"),
    );

    // Markdown: the editing view and the left half of the split view.
    let mut ok = true;
    let mut detail = String::new();
    for mode in [
        outline_panel::TabViewMode::MarkdownEdit,
        outline_panel::TabViewMode::MarkdownSplit,
    ] {
        t.open(cx, "# 見出し\n\n本文です。\n").await;
        t.now(cx, |s, w, cx| s.set_tab_view_mode(mode, w, cx));
        t.pause(cx, 80).await;
        t.painted(cx).await;
        t.select(cx, &[(2, 11)]);
        let at = t.place(cx, 5, 1.0);
        let opened = t.right_click(cx, at);
        t.pause(cx, 40).await;
        t.choose(cx, EditorAction::DeleteForward);
        let after = t.seen(cx);
        ok &= opened && after.text == "# \n\n本文です。\n";
        detail.push_str(&format!("{mode:?}: opened={opened} {:?} ", after.text));
    }
    t.check("S2_MARKDOWN_VIEWS", ok, detail);

    // A preview has no caret: nothing that edits runs there.
    t.now(cx, |s, w, cx| {
        s.set_tab_view_mode(outline_panel::TabViewMode::MarkdownPreview, w, cx)
    });
    let offered = t.enabled(cx);
    t.now(cx, |s, w, cx| {
        s.set_tab_view_mode(outline_panel::TabViewMode::MarkdownEdit, w, cx)
    });
    t.pause(cx, 80).await;
    t.painted(cx).await;
    t.select(cx, &[(4, 10)]);
    let at = t.place(cx, 7, 1.0);
    let opened = t.right_click(cx, at);
    // The key keeps the view; the menu must not act on the hidden selection.
    t.now(cx, |s, w, cx| {
        s.set_tab_view_mode(outline_panel::TabViewMode::MarkdownPreview, w, cx)
    });
    t.now(cx, |_, _, cx| set_clipboard(cx, "x"));
    t.choose(cx, EditorAction::Copy);
    let copied = t.seen(cx).clipboard;
    t.check(
        "S3_NOTHING_RUNS_IN_THE_PREVIEW",
        opened
            && !offered.contains(&EditorMenuItem::Edit(EditorAction::Paste))
            && copied.as_deref() == Some("x"),
        format!("{offered:?} opened={opened} {copied:?}"),
    );

    // A key of another command: the menu goes when the focus does.
    t.open(cx, "find me\n").await;
    t.select(cx, &[(0, 4)]);
    let at = t.place(cx, 2, 1.0);
    let opened = t.right_click(cx, at);
    t.pause(cx, 60).await;
    let drawn = t.now(cx, |s, _, _| s.editor_menu.is_some());
    let stroke = gpui::Keystroke::parse(&format!("{KEY}-f")).expect("key");
    let _ = cx.update(|w, app| w.dispatch_keystroke(stroke, app));
    t.pause(cx, 120).await;
    let gone = t.now(cx, |s, w, cx| {
        s.editor_menu.is_none() && s.panels.find_input.read(cx).focus_handle(cx).is_focused(w)
    });
    t.check(
        "S7_ANOTHER_FIELD_CLOSES_THE_MENU",
        opened && drawn && gone,
        format!("opened={opened} drawn={drawn} gone={gone}"),
    );
    t.key(cx, "escape").await;

    // Vi NORMAL: the menu opens, the mode stays, Esc closes the menu only.
    t.open(cx, "one two\nthree\n").await;
    t.now(cx, |s, _, cx| s.toggle_vi_mode(cx));
    t.pause(cx, 60).await;
    t.painted(cx).await;
    let mode = t.now(cx, |s, _, _| format!("{:?}", s.vi.mode));
    let before = t.seen(cx);
    let at = t.place(cx, 4, 1.0);
    let opened = t.right_click(cx, at);
    t.key(cx, "escape").await;
    let after = t.seen(cx);
    let mode_after = t.now(cx, |s, _, _| format!("{:?}", s.vi.mode));
    let closed = t.now(cx, |s, _, _| s.editor_menu.is_none());
    t.now(cx, |s, _, cx| s.toggle_vi_mode(cx));
    t.check(
        "S4_VI",
        opened && closed && mode == mode_after && after.text == before.text,
        format!("{mode} -> {mode_after} {:?}", after.selections),
    );

    // The menu of one tab does nothing in another.
    t.open(cx, "first\n").await;
    t.select(cx, &[(0, 5)]);
    let at = t.place(cx, 2, 1.0);
    t.right_click(cx, at);
    let menu = t.now(cx, |s, _, _| s.editor_menu);
    t.open(cx, "second\n").await;
    t.select(cx, &[(0, 6)]);
    t.now(cx, |s, _, _| s.editor_menu = menu);
    t.choose(cx, EditorAction::DeleteForward);
    let after = t.seen(cx);
    t.check(
        "S5_NOT_IN_ANOTHER_TAB",
        after.text == "second\n",
        format!("{:?}", after.text),
    );

    // At the corner of the window the menu is still drawn; a large document opens it too.
    let big = "0123456789 日本語の行\n".repeat(200_000);
    t.open(cx, &big).await;
    let corner = t.now(cx, |s, _, cx| {
        let b = s.editor.read(cx).frame_bounds().expect("frame");
        gpui::point(b.right() - px(40.0), b.bottom() - px(20.0))
    });
    let started = std::time::Instant::now();
    let opened = t.right_click(cx, corner);
    let took = started.elapsed().as_millis();
    t.pause(cx, 60).await;
    t.choose(cx, EditorAction::SelectAll);
    let all = t.seen(cx).selections;
    t.check(
        "S6_LARGE_DOCUMENT",
        opened && all == vec![(0, big.len())] && took < 100,
        format!("bytes={} open_ms={took} {all:?}", big.len()),
    );
}

async fn composing_and_held(t: &mut Scenes, cx: &mut Acx) {
    t.open(cx, "本文\n").await;
    t.select(cx, &[(0, 0)]);
    t.now(cx, |s, w, cx| {
        s.editor.update(cx, |ed, cx| {
            ed.replace_and_mark_text_in_range(None, "きょう", None, w, cx)
        })
    });
    t.painted(cx).await;
    let before = t.seen(cx);
    let at = t.now(cx, |s, _, cx| {
        s.editor.read(cx).frame_bounds().expect("frame").center()
    });
    let opened = t.right_click(cx, at);
    let still = t.now(cx, |s, _, cx| s.any_ime_composing(cx));
    let after = t.seen(cx);
    t.now(cx, |s, w, cx| {
        s.editor
            .update(cx, |ed, cx| ed.replace_text_in_range(None, "今日", w, cx))
    });
    let done = t.seen(cx);
    t.check(
        "I1_A_COMPOSITION_IS_NOT_TOUCHED",
        !opened && still && after == before && done.text == "今日本文\n",
        format!("opened={opened} still={still} {:?}", done.text),
    );

    // While text typed at start is held, nothing in the menu changes the document.
    t.now(cx, |s, _, cx| {
        s.editor
            .update(cx, |ed, _| ed.hold_input(Some(String::from("待"))))
    });
    let before = t.seen(cx);
    t.painted(cx).await;
    let at = t.place(cx, 3, 1.0);
    t.right_click(cx, at);
    let offered = t.enabled(cx);
    t.choose(cx, EditorAction::Paste);
    let after = t.seen(cx);
    let held = t.now(cx, |s, _, cx| s.editor.read(cx).held_input.clone());
    t.now(cx, |s, _, cx| {
        s.editor.update(cx, |ed, _| ed.hold_input(None))
    });
    t.check(
        "I2_HELD_INPUT_IS_NOT_TOUCHED",
        after.text == before.text
            && held.as_deref() == Some("待")
            && offered == edits(&[EditorAction::SelectAll]),
        format!("held={held:?} offered={offered:?}"),
    );
}

async fn ai_items(t: &mut Scenes, cx: &mut Acx) {
    fn ai(items: &[EditorMenuItem]) -> usize {
        let ai = |i: &&EditorMenuItem| matches!(i, EditorMenuItem::Ai(_));
        items.iter().filter(ai).count()
    }
    t.open(cx, "abcdef\nghijkl\nmnopqr\n").await;
    t.select(cx, &[(0, 4)]);
    let off = t.now(cx, |s, _, cx| s.editor_menu_items(cx).len());
    t.now(cx, |s, _, _| s.ai.settings.enabled = true);
    let one = ai(&t.enabled(cx));
    t.select(cx, &[(0, 2), (8, 10)]);
    let several = ai(&t.enabled(cx));
    t.select(cx, &[(1, 1)]);
    let none = ai(&t.enabled(cx));
    t.painted(cx).await;
    let (a, b) = (t.place(cx, 1, 0.0), t.place(cx, 18, 0.0));
    t.drag_rectangle(cx, a, b);
    t.right_click(cx, gpui::point(a.x + px(2.0), a.y));
    let rectangle = ai(&t.enabled(cx));
    let ran = t.now(cx, |s, w, cx| {
        let item = EditorMenuItem::Ai(crate::ai_features::AiFeatureKind::ALL[0]);
        s.run_editor_menu_item(item, w, cx);
        s.ai.controller.panel_open
    });
    t.now(cx, |s, _, _| s.ai.settings.enabled = false);
    let all = crate::ai_features::AiFeatureKind::ALL.len();
    t.check(
        "A1_ONLY_FOR_ONE_ORDINARY_SELECTION",
        off == 7 && (one, several, none, rectangle, ran) == (all, 0, 0, 0, false),
        format!("off={off} one={one} several={several} none={none} rectangle={rectangle}"),
    );
}

/// The wheel with Ctrl as the system sends it (Windows), or a pinch (macOS).
async fn zoom(t: &mut Scenes, cx: &mut Acx) {
    t.open(cx, TEXT).await;
    let (a, b) = (
        t.place(cx, 2, 0.0),
        t.place(cx, line_start(TEXT, 2) + 6, 0.0),
    );
    t.drag_rectangle(cx, a, b);
    let before = t.seen(cx);
    let size = t.now(cx, |s, _, _| s.font_size);
    let turn = |t: &Scenes, cx: &mut Acx, turns: f64| {
        t.now(cx, |s, w, cx| {
            #[cfg(windows)]
            wheel_zoom::send_wheel(w, (turns * 120.0) as i16, true, (300, 300));
            #[cfg(not(windows))]
            {
                pinch::inject_synthetic_magnification(turns / 14.0);
                s.drain_pending_magnification(w, cx);
            }
            let _ = (s, w, cx);
        });
    };
    let active = t.now(cx, |_, w, _| w.is_window_active());
    turn(t, cx, 3.0);
    t.pause(cx, 200).await;
    let larger = t.now(cx, |s, _, _| s.font_size);
    t.painted(cx).await;
    let kept = t.seen(cx) == before;
    turn(t, cx, -100.0);
    t.pause(cx, 200).await;
    let least = t.now(cx, |s, _, _| s.font_size);
    turn(t, cx, 200.0);
    t.pause(cx, 200).await;
    let most = t.now(cx, |s, _, _| s.font_size);
    for _ in 0..60 {
        turn(t, cx, -0.25);
    }
    t.pause(cx, 300).await;
    let slow = t.now(cx, |s, _, _| s.font_size);
    let last = t.seen(cx) == before;
    t.now(cx, |s, w, cx| s.set_font_size(size, false, w, cx));
    t.check(
        "Z1_ONLY_THE_SIZE_CHANGES",
        active
            && kept
            && last
            && (larger - size - 3.0).abs() < 0.1
            && (least, most) == (10.0, 36.0)
            && (slow - 21.0).abs() < 0.3,
        format!("active={active} {size} {larger} {least} {most} {slow} kept={kept}/{last}"),
    );

    // Without Ctrl the wheel scrolls and the size stays.
    #[cfg(windows)]
    {
        t.open(cx, &"行\n".repeat(500)).await;
        let top = |s: &mut Shell, _: &mut Window, cx: &mut Cx| s.editor.read(cx).test_view_top();
        let from = t.now(cx, top);
        t.now(cx, |s, w, cx| {
            let b = s.editor.read(cx).frame_bounds().expect("frame").center();
            let scale = w.scale_factor();
            let origin = w.bounds().origin;
            let place = |a: Pixels, o: Pixels| (f32::from(a + o) * scale) as i16;
            wheel_zoom::send_wheel(w, -360, false, (place(b.x, origin.x), place(b.y, origin.y)));
        });
        t.pause(cx, 300).await;
        let to = t.now(cx, top);
        let same_size = t.now(cx, |s, _, _| s.font_size) == size;
        t.check(
            "Z2_THE_WHEEL_ALONE_SCROLLS",
            to > from && same_size,
            format!("{from:?} -> {to:?} same_size={same_size}"),
        );
    }
}
