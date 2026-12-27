// SPDX-License-Identifier: Apache-2.0
//! Phase 8-9-1: Markdown list continuation and inline marker toggles.

use momiji_core::markdown_edit::{list_newline, list_prefix, toggle_inline_marker};
use momiji_core::{BytePos, Document, Selection, Snapshot};

fn doc(text: &str) -> Document {
    Document::new(text)
}

fn all(s: &Snapshot) -> String {
    s.text(BytePos(0)..BytePos(s.byte_len())).expect("text")
}

fn apply(
    text: &str,
    sels: Vec<Selection>,
    plan: impl Fn(&Snapshot, &[Selection]) -> momiji_core::Transaction,
) -> (String, Vec<Selection>) {
    let mut d = doc(text);
    let snap = d.snapshot();
    let tx = plan(&snap, &sels);
    let sel = tx.selections.clone().expect("selections");
    let rev = snap.revision();
    d.apply(tx, rev).expect("apply");
    (all(&d.snapshot()), sel)
}

fn caret(p: usize) -> Selection {
    Selection::caret(BytePos(p))
}

#[test]
fn prefixes() {
    let cases = [
        ("- a", Some((2, "- "))),
        ("* a", Some((2, "* "))),
        ("+ a", Some((2, "+ "))),
        ("  - a", Some((4, "  - "))),
        ("1. a", Some((3, "2. "))),
        ("9) a", Some((3, "10) "))),
        ("- [ ] a", Some((6, "- [ ] "))),
        ("- [x] a", Some((6, "- [ ] "))),
        ("3. [X] a", Some((7, "4. [ ] "))),
        ("> a", Some((2, "> "))),
        ("> > a", Some((4, "> > "))),
        (">a", Some((1, "> "))),
        ("-", Some((1, "- "))),
        ("- ", Some((2, "- "))),
    ];
    for (line, want) in cases {
        let got = list_prefix(line).map(|p| (p.len, p.next));
        assert_eq!(got, want.map(|(l, n)| (l, n.to_owned())), "{line:?}");
    }
    for line in [
        "",
        "a",
        "-a",
        "1.a",
        "* * *",
        "- - -",
        "---",
        "___",
        "1234567890. a",
        "#1 a",
        "日本語",
    ] {
        assert_eq!(list_prefix(line), None, "{line:?}");
    }
}

#[test]
fn continuation_and_end() {
    let plan = |s: &Snapshot, sel: &[Selection]| {
        list_newline(s, sel, "\n", true)
            .expect("plan")
            .expect("list")
    };
    // Continue a bullet, in Japanese text.
    let (text, sel) = apply("- 項目", vec![caret("- 項目".len())], plan);
    assert_eq!(text, "- 項目\n- ");
    assert_eq!(sel, vec![caret(text.len())]);
    // Numbered and task lists.
    let (text, _) = apply("1. a", vec![caret(4)], plan);
    assert_eq!(text, "1. a\n2. ");
    let (text, _) = apply("- [x] done", vec![caret(10)], plan);
    assert_eq!(text, "- [x] done\n- [ ] ");
    // Split an item in the middle: the rest moves to the new item.
    let (text, sel) = apply("- abcd", vec![caret(4)], plan);
    assert_eq!(text, "- ab\n- cd");
    assert_eq!(sel, vec![caret(7)]);
    // An empty item ends the list (prefix removed, no new line).
    let (text, sel) = apply("- a\n- ", vec![caret(6)], plan);
    assert_eq!(text, "- a\n");
    assert_eq!(sel, vec![caret(4)]);
    let (text, _) = apply("> q\n> ", vec![caret(6)], plan);
    assert_eq!(text, "> q\n");
    // An empty task item without a trailing space also ends the list.
    let (text, _) = apply("- [ ] a\n- [ ]", vec![caret(13)], plan);
    assert_eq!(text, "- [ ] a\n");
    // CRLF documents keep their line breaks.
    let mut d = doc("- a\r\n- b");
    let snap = d.snapshot();
    let tx = list_newline(&snap, &[caret(8)], "\r\n", true)
        .unwrap()
        .unwrap();
    d.apply(tx, snap.revision()).unwrap();
    assert_eq!(all(&d.snapshot()), "- a\r\n- b\r\n- ");
}

#[test]
fn not_a_list_or_unsupported_falls_back() {
    let none = |text: &str, sels: Vec<Selection>| {
        let d = doc(text);
        list_newline(&d.snapshot(), &sels, "\n", true).unwrap()
    };
    assert!(none("plain", vec![caret(5)]).is_none());
    // Caret inside the prefix: plain Enter.
    assert!(none("- a", vec![caret(1)]).is_none());
    // Two carets on one line, and a selection across lines: plain Enter.
    assert!(none("- abc", vec![caret(3), caret(5)]).is_none());
    assert!(
        none(
            "- a\n- b",
            vec![Selection {
                anchor: BytePos(2),
                head: BytePos(6)
            }]
        )
        .is_none()
    );
}

#[test]
fn multi_cursor_is_one_edit_and_keeps_order() {
    let text = "- a\nplain\n1. b";
    let d = doc(text);
    // Primary caret last in the list: the order must be kept.
    let sels = vec![caret(14), caret(3), caret(9)];
    let snap = d.snapshot();
    let tx = list_newline(&snap, &sels, "\n", true).unwrap().unwrap();
    let mut d = d;
    let want_sel = tx.selections.clone().unwrap();
    d.apply(tx, snap.revision()).unwrap();
    let out = all(&d.snapshot());
    assert_eq!(out, "- a\n- \nplain\n\n1. b\n2. ");
    assert_eq!(want_sel, vec![caret(out.len()), caret(6), caret(13)]);
    // One undo step restores everything.
    d.undo().unwrap();
    assert_eq!(all(&d.snapshot()), text);
}

#[test]
fn inline_markers() {
    let bold = |s: &Snapshot, sel: &[Selection]| toggle_inline_marker(s, sel, "**").unwrap();
    let sel = |a: usize, h: usize| Selection {
        anchor: BytePos(a),
        head: BytePos(h),
    };
    // Wrap and keep the text selected.
    let (text, s) = apply("ab 日本 cd", vec![sel(3, 9)], bold);
    assert_eq!(text, "ab **日本** cd");
    assert_eq!(s, vec![sel(5, 11)]);
    // Unwrap when the marker is just outside the selection.
    let (text, s) = apply("ab **日本** cd", vec![sel(5, 11)], bold);
    assert_eq!(text, "ab 日本 cd");
    assert_eq!(s, vec![sel(3, 9)]);
    // Unwrap when the selection includes the markers.
    let (text, _) = apply("**x**", vec![sel(0, 5)], bold);
    assert_eq!(text, "x");
    // Empty selection: two markers, caret between.
    let (text, s) = apply("a", vec![caret(1)], bold);
    assert_eq!(text, "a****");
    assert_eq!(s, vec![caret(3)]);
    // The `*` of a bold run is not an italic marker: italic around a bold word wraps it
    // (bold italic) instead of removing a star of the bold markers.
    let italic = |s: &Snapshot, sel: &[Selection]| toggle_inline_marker(s, sel, "*").unwrap();
    let (text, _) = apply("**bold**", vec![sel(2, 6)], italic);
    assert_eq!(text, "***bold***");
    // ... and it is undone the same way.
    let (text, _) = apply("***bold***", vec![sel(3, 7)], italic);
    assert_eq!(text, "**bold**");
    // Backward selection stays backward; several selections are one edit.
    let (text, s) = apply("a b", vec![sel(1, 0), sel(2, 3)], |s, x| {
        toggle_inline_marker(s, x, "`").unwrap()
    });
    assert_eq!(text, "`a` `b`");
    assert_eq!(s, vec![sel(2, 1), sel(5, 6)]);
}

#[test]
fn inline_marker_refuses_overlap() {
    // Unwrapping the first and wrapping the second would need overlapping edits.
    let d = doc("*a*b");
    let sels = vec![
        Selection {
            anchor: BytePos(1),
            head: BytePos(2),
        },
        Selection {
            anchor: BytePos(2),
            head: BytePos(3),
        },
    ];
    assert!(toggle_inline_marker(&d.snapshot(), &sels, "*").is_err());
}
