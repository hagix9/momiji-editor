// SPDX-License-Identifier: Apache-2.0
//! Phase 8-8-6: multiple cursors, rectangles with Unicode, and prepared (background) edits.

use std::sync::atomic::{AtomicBool, Ordering};

use momiji_core::multicursor::{
    MAX_SELECTIONS, Needle, Occurrence, add_caret_vertical, add_occurrence, byte_at_column,
    carets_at_line_ends, find_occurrences, occurrence_needle, remove_selection_at,
    select_all_occurrences,
};
use momiji_core::{
    BytePos, Column, Document, Edit, EditError, HistoryLimits, LineIndex, PreparedEdit, Rectangle,
    Selection, Transaction,
};

fn text(document: &Document) -> String {
    let s = document.snapshot();
    s.text(BytePos(0)..BytePos(s.byte_len())).unwrap()
}

#[test]
fn vertical_carets_keep_the_display_column_across_wide_text_and_tabs() {
    // "ab|" is column 2; on "日本" column 2 is after "日"; on "\tx" the tab spans 0..4, so the
    // caret stays before it; on "x" (shorter) the caret goes to the line end.
    let document = Document::new("abc\n日本\n\tx\nx\n");
    let snap = document.snapshot();
    let start = vec![Selection::caret(BytePos(2))];
    let one = add_caret_vertical(&snap, &start, true, 4).unwrap();
    assert_eq!(one[1].head, BytePos(4 + 3)); // after 日
    let two = add_caret_vertical(&snap, &one, true, 4).unwrap();
    let tab_line = snap.line_range(LineIndex(2), false).unwrap().start;
    assert_eq!(two[2].head, tab_line); // the tab is not split
    let three = add_caret_vertical(&snap, &two, true, 4).unwrap();
    assert_eq!(
        three[3].head,
        snap.line_range(LineIndex(3), false).unwrap().start
    );
    // Above the first line nothing is added.
    assert_eq!(add_caret_vertical(&snap, &start, false, 4).unwrap(), start);
    // Combining marks and ZWJ emoji are never split.
    let document = Document::new("e\u{301}x\n👨‍👩‍👧y\n");
    let snap = document.snapshot();
    let column = byte_at_column(&snap, LineIndex(1), Column(1), 4).unwrap();
    assert_eq!(
        column,
        BytePos(snap.line_range(LineIndex(1), false).unwrap().start.0)
    );
    let column = byte_at_column(&snap, LineIndex(1), Column(2), 4).unwrap();
    assert_eq!(
        column.0,
        snap.line_range(LineIndex(1), false).unwrap().start.0 + "👨‍👩‍👧".len()
    );
    assert_eq!(
        byte_at_column(&snap, LineIndex(0), Column(1), 4).unwrap(),
        BytePos(3)
    );
}

#[test]
fn occurrences_of_a_word_match_whole_words_and_wrap() {
    let document = Document::new("foo food foo\nbar foo\n");
    let snap = document.snapshot();
    let caret = vec![Selection::caret(BytePos(1))];
    let (needle, word) = occurrence_needle(&snap, &caret).unwrap().unwrap();
    assert!(needle.whole_word);
    assert_eq!(word, Some(BytePos(0)..BytePos(3)));
    let found = find_occurrences(&snap, &needle, None, 100).unwrap();
    assert_eq!(found.len(), 3, "food is not a whole-word match");

    let first = vec![Selection {
        anchor: BytePos(0),
        head: BytePos(3),
    }];
    let Occurrence::Added { selections, added } =
        add_occurrence(&snap, &first, &needle, BytePos(0)..BytePos(3), true).unwrap()
    else {
        panic!()
    };
    assert_eq!(added, BytePos(9)..BytePos(12));
    let Occurrence::Added { selections, added } =
        add_occurrence(&snap, &selections, &needle, added, true).unwrap()
    else {
        panic!()
    };
    assert_eq!(added, BytePos(17)..BytePos(20));
    // Wraps around and finds nothing new.
    assert_eq!(
        add_occurrence(&snap, &selections, &needle, added, true).unwrap(),
        Occurrence::AllSelected
    );
    // Backwards from the first one wraps to the last.
    let Occurrence::Added { added, .. } =
        add_occurrence(&snap, &first, &needle, BytePos(0)..BytePos(3), false).unwrap()
    else {
        panic!()
    };
    assert_eq!(added, BytePos(17)..BytePos(20));
}

#[test]
fn selected_text_matches_anywhere_case_sensitively_and_in_japanese() {
    let document = Document::new("日本語と日本、にほん。Foo foo\n");
    let snap = document.snapshot();
    let sel = vec![Selection {
        anchor: BytePos(0),
        head: BytePos("日本".len()),
    }];
    let (needle, _) = occurrence_needle(&snap, &sel).unwrap().unwrap();
    assert!(!needle.whole_word);
    assert_eq!(find_occurrences(&snap, &needle, None, 10).unwrap().len(), 2);
    let case = Needle {
        text: "Foo".into(),
        whole_word: false,
    };
    assert_eq!(find_occurrences(&snap, &case, None, 10).unwrap().len(), 1);
    // A match that would split a combining sequence is not an occurrence.
    let document = Document::new("e\u{301} e\n");
    let snap = document.snapshot();
    let e = Needle {
        text: "e".into(),
        whole_word: false,
    };
    assert_eq!(
        find_occurrences(&snap, &e, None, 10).unwrap(),
        vec![BytePos(4)..BytePos(5)]
    );
}

#[test]
fn select_all_is_bounded_and_leaves_selections_unchanged_past_the_limit() {
    let many = "x ".repeat(MAX_SELECTIONS + 1);
    let document = Document::new(&many);
    let snap = document.snapshot();
    let caret = vec![Selection::caret(BytePos(0))];
    assert_eq!(
        select_all_occurrences(&snap, &caret).err(),
        Some(EditError::SizeLimit)
    );
    let fits = "x ".repeat(MAX_SELECTIONS);
    let document = Document::new(&fits);
    let snap = document.snapshot();
    assert_eq!(
        select_all_occurrences(&snap, &caret)
            .unwrap()
            .unwrap()
            .len(),
        MAX_SELECTIONS
    );
    // A caret on whitespace has nothing to select.
    let document = Document::new("a  b");
    assert_eq!(
        select_all_occurrences(&document.snapshot(), &[Selection::caret(BytePos(2))]).unwrap(),
        None
    );
}

#[test]
fn line_end_carets_and_caret_removal() {
    let document = Document::new("ab\ncd\nef\n");
    let snap = document.snapshot();
    let sel = vec![Selection {
        anchor: BytePos(1),
        head: BytePos(6), // start of "ef": that line is not covered
    }];
    let carets = carets_at_line_ends(&snap, &sel).unwrap();
    assert_eq!(
        carets,
        vec![Selection::caret(BytePos(2)), Selection::caret(BytePos(5))]
    );
    assert_eq!(
        remove_selection_at(&carets, BytePos(5)),
        Some(vec![Selection::caret(BytePos(2))])
    );
    // The last caret is never removed.
    assert_eq!(
        remove_selection_at(&[Selection::caret(BytePos(2))], BytePos(2)),
        None
    );
    let lines = "\n".repeat(MAX_SELECTIONS + 1);
    let document = Document::new(&lines);
    let all = vec![Selection {
        anchor: BytePos(0),
        head: BytePos(lines.len()),
    }];
    assert_eq!(
        carets_at_line_ends(&document.snapshot(), &all).err(),
        Some(EditError::SizeLimit)
    );
}

#[test]
fn many_caret_edit_is_one_atomic_undo_step() {
    let mut document = Document::new("a\r\nb\nc\rd");
    let carets: Vec<_> = [1usize, 4, 6, 8]
        .into_iter()
        .map(|p| Selection::caret(BytePos(p)))
        .collect();
    document.set_selections(carets.clone()).unwrap();
    let edits = carets
        .iter()
        .map(|c| Edit {
            range: c.range(),
            replacement: "あ".into(),
        })
        .collect();
    document
        .apply_undoable(
            Transaction {
                edits,
                selections: None,
            },
            document.revision(),
        )
        .unwrap();
    assert_eq!(text(&document), "aあ\r\nbあ\ncあ\rdあ");
    assert_eq!(document.selections().len(), 4);
    document.undo().unwrap();
    assert_eq!(text(&document), "a\r\nb\nc\rd");
    assert_eq!(document.selections(), carets.as_slice());
    // A conflicting edit set is refused as a whole: nothing is partly applied.
    let before = document.revision();
    let bad = Transaction {
        edits: vec![
            Edit {
                range: BytePos(0)..BytePos(1),
                replacement: "x".into(),
            },
            Edit {
                range: BytePos(0)..BytePos(1),
                replacement: "y".into(),
            },
        ],
        selections: None,
    };
    assert_eq!(
        document.apply_undoable(bad, before).err(),
        Some(EditError::ConflictingEdits)
    );
    assert_eq!(document.revision(), before);
    assert_eq!(text(&document), "a\r\nb\nc\rd");
}

#[test]
fn rectangle_with_wide_and_combining_text_keeps_graphemes_and_pads_only_on_input() {
    let mut document = Document::new("日本語\nab\ne\u{301}xy\n👨‍👩‍👧z\n");
    let rect = Rectangle {
        rows: LineIndex(0)..LineIndex(4),
        columns: Column(1)..Column(3),
    };
    let snap = document.snapshot();
    let copied = rect.copy(&snap, 4).unwrap();
    // A wide character or ZWJ sequence spanning a boundary is taken whole, the combining mark
    // stays with e, and a short row is copied with virtual space (the existing contract).
    assert_eq!(copied, vec!["日本", "b ", "xy", "👨‍👩‍👧z"]);
    // Selecting changes nothing; typing pads the short row only then.
    let rev = document.revision();
    rect.replace(&mut document, rev, 4, "|").unwrap();
    let after = text(&document);
    assert!(after.starts_with("|語\na|\ne\u{301}|\n"), "{after}");
    document.undo().unwrap();
    assert_eq!(text(&document), "日本語\nab\ne\u{301}xy\n👨‍👩‍👧z\n");
    // Virtual space: a rectangle past every line end pads with spaces on input only.
    let mut document = Document::new("a\nbcd\n");
    let rect = Rectangle {
        rows: LineIndex(0)..LineIndex(2),
        columns: Column(5)..Column(5),
    };
    let rev = document.revision();
    rect.replace(&mut document, rev, 4, "!").unwrap();
    assert_eq!(text(&document), "a    !\nbcd  !\n");
    document.undo().unwrap();
    assert_eq!(text(&document), "a\nbcd\n");
}

#[test]
fn prepared_edit_matches_the_synchronous_edit_and_checks_its_base() {
    let source = "one\ntwo\nthree\n".repeat(200);
    let edits = |doc: &Document| -> Transaction {
        let snap = doc.snapshot();
        let edits = (0..snap.line_count() - 1)
            .map(|line| {
                let start = snap.line_range(LineIndex(line), false).unwrap().start;
                Edit {
                    range: start..start,
                    replacement: "\t".into(),
                }
            })
            .collect();
        Transaction {
            edits,
            selections: None,
        }
    };
    let mut sync = Document::new(&source);
    let tx = edits(&sync);
    sync.apply_undoable(tx, sync.revision()).unwrap();

    let mut background = Document::new(&source);
    let prepared = PreparedEdit::prepare(
        &background.snapshot(),
        background.selections(),
        background.history_limits(),
        edits(&background),
        true,
        &|| false,
    )
    .unwrap();
    assert!(prepared.snapshot_after().is_some());
    let applied = background.commit_prepared(prepared).unwrap();
    assert_eq!(applied.changes.len(), 600);
    assert_eq!(text(&background), text(&sync));
    assert_eq!(background.selections(), sync.selections());
    background.undo().unwrap();
    assert_eq!(text(&background), source);
    background.redo().unwrap();
    assert_eq!(text(&background), text(&sync));

    // A preparation against an older revision, other selections or other limits is refused.
    let mut doc = Document::new(&source);
    let prepared = doc.prepare_undoable(edits(&doc)).unwrap();
    let rev = doc.revision();
    doc.apply_undoable(
        Transaction {
            edits: vec![Edit {
                range: BytePos(0)..BytePos(0),
                replacement: "x".into(),
            }],
            selections: None,
        },
        rev,
    )
    .unwrap();
    let before = text(&doc);
    assert_eq!(
        doc.commit_prepared(prepared).err(),
        Some(EditError::StaleRevision)
    );
    assert_eq!(text(&doc), before);
    let prepared = doc.prepare_undoable(edits(&doc)).unwrap();
    doc.set_selections(vec![Selection::caret(BytePos(2))])
        .unwrap();
    assert_eq!(
        doc.commit_prepared(prepared).err(),
        Some(EditError::StaleRevision)
    );
    let prepared = doc.prepare_undoable(edits(&doc)).unwrap();
    doc.set_read_only(true);
    assert_eq!(
        doc.commit_prepared(prepared).err(),
        Some(EditError::ReadOnly)
    );
    assert_eq!(text(&doc), before);
}

#[test]
fn prepared_edit_is_cancellable_and_respects_the_undo_limit() {
    let source = "line\n".repeat(10_000);
    let doc = Document::new(&source);
    let snap = doc.snapshot();
    let tx = || Transaction {
        edits: (0..10_000)
            .map(|line| {
                let start = BytePos(line * 5);
                Edit {
                    range: start..start,
                    replacement: "  ".into(),
                }
            })
            .collect(),
        selections: None,
    };
    let flag = AtomicBool::new(true);
    let cancelled = || flag.load(Ordering::Acquire);
    assert_eq!(
        PreparedEdit::prepare(
            &snap,
            doc.selections(),
            doc.history_limits(),
            tx(),
            true,
            &cancelled
        )
        .err(),
        Some(EditError::Cancelled)
    );
    let small = HistoryLimits {
        max_entries: 4,
        max_bytes: 1024,
    };
    assert_eq!(
        PreparedEdit::prepare(&snap, doc.selections(), small, tx(), true, &|| false).err(),
        Some(EditError::SizeLimit)
    );
    // Without the undo requirement (not a user edit) the same edit is prepared.
    assert!(PreparedEdit::prepare(&snap, doc.selections(), small, tx(), false, &|| false).is_ok());
}

#[test]
fn vertical_carets_keep_the_first_column_across_a_short_line() {
    use momiji_core::multicursor as mc;
    let doc = Document::new("abcdef\nx\nabcdef");
    let snapshot = doc.snapshot();
    let (one, column) =
        mc::add_caret_vertical_at(&snapshot, &[Selection::caret(BytePos(4))], true, 4, None)
            .unwrap();
    assert_eq!(column, Column(4));
    assert_eq!(one.last().unwrap().head, BytePos(8));
    let (two, _) = mc::add_caret_vertical_at(&snapshot, &one, true, 4, Some(column)).unwrap();
    assert_eq!(two.last().unwrap().head, BytePos(13));
    // Without the kept column the short line's column would be used.
    let plain = mc::add_caret_vertical(&snapshot, &one, true, 4).unwrap();
    assert_eq!(plain.last().unwrap().head, BytePos(10));
}

/// Phase 8-8-6 (memory): the budgeted transform and Replace All give the same text as the
/// unbudgeted ones within the budget, also when a range is converted in several pieces (over
/// 1 MiB), and are refused (`SizeLimit`) once the changed text could not be undone.
#[test]
fn budgeted_plans_match_the_plain_ones_and_refuse_over_budget() {
    use momiji_core::ops::{TextTransform, plan_text_transform, plan_text_transform_within};
    use momiji_core::{SearchError, SearchOptions, SearchQuery};
    // About 2.6 MiB: Latin, Japanese, half-width kana with a voiced mark, CRLF and a long line.
    let mut body = String::new();
    for i in 0..40_000 {
        body.push_str(&format!("line {i}\tabc ÄÖ ß 日本語 ひらがな ｶﾞｷﾞ ab\r\n"));
    }
    body.push_str(&"x".repeat(1_500_000));
    body.push('\n');
    // Pieces are cut about every 1 MiB; a body of only 3-byte characters (with line breaks)
    // makes such a cut fall inside a character, which must still work.
    // Two bodies over 1 MiB: 3-byte characters (the cut falls inside a character) and lines
    // ending in CRLF (the cut falls between CR and LF).
    let mut wide = String::new();
    for _ in 0..60_000 {
        wide.push_str("あいうえおかきくけこ\n");
    }
    let mut crlf = String::new();
    // 17-byte lines: 1 MiB is 16 (mod 17), the place between CR and LF.
    for _ in 0..100_000 {
        crlf.push_str("abcdefghijklmno\r\n");
    }
    for (wide, tf) in [
        (&wide, TextTransform::Katakana),
        (&wide, TextTransform::Uppercase),
        (&crlf, TextTransform::Uppercase),
    ] {
        assert!(wide.len() > 1 << 20);
        let wd = Document::new(wide);
        let ws = wd.snapshot();
        let whole = [Selection {
            anchor: BytePos(0),
            head: BytePos(ws.byte_len()),
        }];
        assert_ne!((1usize << 20) % 3, 0);
        let plain = plan_text_transform(&ws, &whole, tf).unwrap();
        let budgeted = plan_text_transform_within(&ws, &whole, tf, usize::MAX).unwrap();
        assert_eq!(budgeted.selections, plain.selections, "{tf:?}");
        let run = |tx: Transaction| {
            let mut d = Document::new(wide);
            let rev = d.snapshot().revision();
            d.apply(tx, rev).unwrap();
            text(&d)
        };
        assert_eq!(run(budgeted), run(plain), "{tf:?}");
    }
    let doc = Document::new(&body);
    let snap = doc.snapshot();
    let all = [Selection {
        anchor: BytePos(0),
        head: BytePos(snap.byte_len()),
    }];
    let apply = |tx: Transaction| {
        let mut d = Document::new(&body);
        let rev = d.snapshot().revision();
        d.apply(tx, rev).unwrap();
        text(&d)
    };
    for tf in [
        TextTransform::Uppercase,
        TextTransform::Lowercase,
        TextTransform::Fullwidth,
        TextTransform::KanaFullwidth,
        TextTransform::Katakana,
        TextTransform::TabsToSpaces(4),
    ] {
        let plain = plan_text_transform(&snap, &all, tf).unwrap();
        let budgeted = plan_text_transform_within(&snap, &all, tf, usize::MAX).unwrap();
        assert!(budgeted.edits.len() > 1, "{tf:?} was not split into pieces");
        assert_eq!(budgeted.selections, plain.selections, "{tf:?}");
        assert_eq!(apply(budgeted), apply(plain), "{tf:?}");
    }
    assert_eq!(
        plan_text_transform_within(&snap, &all, TextTransform::Uppercase, 1 << 20).err(),
        Some(EditError::SizeLimit)
    );
    // Nothing to change costs nothing: no edits, not refused.
    let upper = Document::new("ABC\nDEF\n");
    let us = upper.snapshot();
    let tx = plan_text_transform_within(
        &us,
        &[Selection {
            anchor: BytePos(0),
            head: BytePos(us.byte_len()),
        }],
        TextTransform::Uppercase,
        0,
    )
    .unwrap();
    assert!(tx.edits.is_empty());

    let query = SearchQuery::compile("ab", SearchOptions::default()).unwrap();
    let (plain, n1) = query
        .replace_all_with_control(&snap, None, "AB", 1_000_000, None)
        .unwrap();
    let (budgeted, n2) = query
        .replace_all_within_undo(&snap, None, "AB", 1_000_000, None, usize::MAX)
        .unwrap();
    assert_eq!(n1, n2);
    assert_eq!(apply(budgeted), apply(plain));
    assert_eq!(
        query
            .replace_all_within_undo(&snap, None, "AB", 1_000_000, None, 64 * 1024)
            .err(),
        Some(SearchError::Edit(EditError::SizeLimit))
    );
    // A replacement equal to the match changes nothing and is not counted.
    assert!(
        query
            .replace_all_within_undo(&snap, None, "ab", 1_000_000, None, 0)
            .is_ok()
    );
}
