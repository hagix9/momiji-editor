// SPDX-License-Identifier: Apache-2.0

//! Phase 8-8-4 core editing operations: line operations at the document edges, whitespace
//! cleanup, sort / dedup, comment toggle, overwrite input, Japanese conversions by kind,
//! indentation copy and whole-line ranges. Every change is one transaction and one undo step.

use momiji_core::ops::{
    LineOp, TextTransform, apply_transform, leading_indent_before, plan_line_op,
    plan_overwrite_input, plan_text_transform, plan_toggle_line_comment, whole_line_ranges,
};
use momiji_core::{BytePos, Document, Selection, Transaction};

fn caret(pos: usize) -> Selection {
    Selection::caret(BytePos(pos))
}

fn sel(a: usize, h: usize) -> Selection {
    Selection {
        anchor: BytePos(a),
        head: BytePos(h),
    }
}

/// Applies `tx` and checks that one undo restores the original text exactly.
fn apply_once(text: &str, tx: Transaction) -> String {
    let mut doc = Document::new(text);
    let rev = doc.revision();
    let had_edits = !tx.edits.is_empty();
    doc.apply(tx, rev).unwrap();
    let after = doc
        .snapshot()
        .text(BytePos(0)..BytePos(doc.snapshot().byte_len()))
        .unwrap();
    if had_edits && after != text {
        doc.undo().unwrap();
        let back = doc
            .snapshot()
            .text(BytePos(0)..BytePos(doc.snapshot().byte_len()))
            .unwrap();
        assert_eq!(back, text, "one undo must restore the original");
        assert!(doc.undo().unwrap().is_none(), "exactly one undo step");
    }
    after
}

fn line_op(text: &str, sels: &[Selection], op: LineOp) -> String {
    let doc = Document::new(text);
    let tx = plan_line_op(&doc.snapshot(), sels, op).unwrap();
    apply_once(text, tx)
}

fn whole(text: &str) -> Selection {
    sel(0, text.len())
}

// ---------------------------------------------------------------- sort / dedup

#[test]
fn sort_whole_document_keeps_final_newline_and_does_not_move_the_empty_last_line() {
    // Defect found in Phase 8-8-4: the empty line after the final line break was sorted to
    // the top and the final line break dropped.
    assert_eq!(
        line_op("b\na\nc\n", &[caret(0)], LineOp::SortAscending),
        "a\nb\nc\n"
    );
    assert_eq!(
        line_op("b\na\nc\n", &[caret(0)], LineOp::SortDescending),
        "c\nb\na\n"
    );
    assert_eq!(
        line_op("b\r\na\r\n", &[caret(0)], LineOp::SortAscending),
        "a\r\nb\r\n"
    );
    // Without a final line break the last line stays without one.
    assert_eq!(line_op("b\na", &[caret(0)], LineOp::SortAscending), "a\nb");
}

#[test]
fn sort_is_code_point_order_and_stable() {
    // Code point order: uppercase before lowercase, kana by code point, no locale order.
    assert_eq!(
        line_op("b\nB\nあ\nア\na\n", &[caret(0)], LineOp::SortAscending),
        "B\na\nb\nあ\nア\n"
    );
}

#[test]
fn sort_selected_lines_only() {
    let text = "z\nc\nb\na\n";
    // Lines 1..=2 ("c", "b"); the selection ends at the start of line 3 which is excluded.
    assert_eq!(
        line_op(text, &[sel(2, 6)], LineOp::SortAscending),
        "z\nb\nc\na\n"
    );
}

#[test]
fn dedup_keeps_first_and_is_exact_by_default() {
    assert_eq!(
        line_op("a\nA\na \na\nb\n", &[caret(0)], LineOp::Deduplicate),
        "a\nA\na \nb\n"
    );
    assert_eq!(
        line_op(
            "a\nA\na \nb\nB\n",
            &[caret(0)],
            LineOp::DeduplicateIgnoreCase
        ),
        "a\na \nb\n"
    );
    // Already unique: no edit, no undo step.
    let doc = Document::new("a\nb\n");
    let tx = plan_line_op(&doc.snapshot(), &[caret(0)], LineOp::Deduplicate).unwrap();
    assert!(tx.edits.is_empty());
}

// ---------------------------------------------------------------- whitespace

#[test]
fn trim_trailing_and_leading() {
    let text = "a \t\n  b\u{3000}\n\tc\n";
    assert_eq!(
        line_op(text, &[whole(text)], LineOp::TrimTrailing),
        "a\n  b\n\tc\n"
    );
    assert_eq!(
        line_op(text, &[whole(text)], LineOp::TrimLeading),
        "a \t\nb\u{3000}\nc\n"
    );
}

#[test]
fn markdown_hard_break_is_kept() {
    let text = "line one  \nline two \n   \nthree\t\n";
    assert_eq!(
        line_op(text, &[whole(text)], LineOp::TrimTrailingKeepHardBreaks),
        "line one  \nline two\n\nthree\n"
    );
}

#[test]
fn remove_and_collapse_blank_lines() {
    let text = "a\n\n \n\u{3000}\nb\n\n\nc\n";
    assert_eq!(
        line_op(text, &[whole(text)], LineOp::RemoveEmptyLines),
        "a\nb\nc\n"
    );
    assert_eq!(
        line_op(text, &[whole(text)], LineOp::CollapseBlankLines),
        "a\n\nb\n\nc\n"
    );
    // A blank last line without a line break is removed with the break before it.
    assert_eq!(
        line_op("a\n  ", &[whole("a\n  ")], LineOp::RemoveEmptyLines),
        "a"
    );
    // The empty line after the final break is not a blank line to remove.
    assert_eq!(
        line_op("a\n", &[whole("a\n")], LineOp::RemoveEmptyLines),
        "a\n"
    );
    // CRLF is kept.
    assert_eq!(
        line_op(
            "a\r\n\r\nb\r\n",
            &[whole("a\r\n\r\nb\r\n")],
            LineOp::RemoveEmptyLines
        ),
        "a\r\nb\r\n"
    );
}

#[test]
fn empty_document_line_ops_change_nothing() {
    for op in [
        LineOp::Delete,
        LineOp::Duplicate,
        LineOp::MoveUp,
        LineOp::MoveDown,
        LineOp::Join,
        LineOp::SortAscending,
        LineOp::Deduplicate,
        LineOp::RemoveEmptyLines,
        LineOp::CollapseBlankLines,
        LineOp::TrimTrailing,
    ] {
        let doc = Document::new("");
        let tx = plan_line_op(&doc.snapshot(), &[caret(0)], op).unwrap();
        let mut doc2 = Document::new("");
        let rev = doc2.revision();
        let duplicate = op == LineOp::Duplicate;
        doc2.apply(tx, rev).unwrap();
        let len = doc2.snapshot().byte_len();
        if !duplicate {
            assert_eq!(len, 0, "{op:?} must leave an empty document empty");
            assert!(
                doc2.undo().unwrap().is_none(),
                "{op:?} must not add an undo step"
            );
        }
    }
}

// ---------------------------------------------------------------- line edges

#[test]
fn line_ops_at_document_edges() {
    // Move up at the first line / down at the last line: nothing.
    let doc = Document::new("a\nb");
    assert!(
        plan_line_op(&doc.snapshot(), &[caret(0)], LineOp::MoveUp)
            .unwrap()
            .edits
            .is_empty()
    );
    assert!(
        plan_line_op(&doc.snapshot(), &[caret(2)], LineOp::MoveDown)
            .unwrap()
            .edits
            .is_empty()
    );
    // Last line without a final break moves up with a break added between.
    assert_eq!(line_op("a\nb", &[caret(2)], LineOp::MoveUp), "b\na");
    assert_eq!(line_op("a\nb\n", &[caret(0)], LineOp::MoveDown), "b\na\n");
    // Delete the last line without a final break removes the break before it.
    assert_eq!(line_op("a\nb", &[caret(2)], LineOp::Delete), "a");
    // Duplicate the last line without a final break.
    assert_eq!(line_op("a\nb", &[caret(2)], LineOp::Duplicate), "a\nb\nb");
    // CRLF documents keep CRLF.
    assert_eq!(
        line_op("a\r\nb", &[caret(3)], LineOp::Duplicate),
        "a\r\nb\r\nb"
    );
}

#[test]
fn selection_ending_at_next_line_start_excludes_that_line() {
    // "a\n" fully selected (0..2): the caret at the start of "b" does not take "b".
    assert_eq!(line_op("a\nb\nc\n", &[sel(0, 2)], LineOp::Delete), "b\nc\n");
    assert_eq!(
        line_op("a\nb\nc\n", &[sel(0, 2)], LineOp::Duplicate),
        "a\na\nb\nc\n"
    );
}

#[test]
fn whole_line_ranges_for_copy_and_cut() {
    let doc = Document::new("one\ntwo\nthree");
    let snap = doc.snapshot();
    // Carets on adjacent lines merge into one range; the same line counts once.
    let r = whole_line_ranges(&snap, &[caret(5), caret(1), caret(6)]).unwrap();
    assert_eq!(r, vec![BytePos(0)..BytePos(8)]);
    let r = whole_line_ranges(&snap, &[caret(1), caret(2)]).unwrap();
    assert_eq!(r, vec![BytePos(0)..BytePos(4)]);
    let r = whole_line_ranges(&snap, &[caret(9)]).unwrap();
    assert_eq!(r, vec![BytePos(8)..BytePos(13)]);
}

// ---------------------------------------------------------------- indentation

#[test]
fn auto_indent_copies_spaces_and_tabs_only() {
    let doc = Document::new("\t  code\n\u{3000}本文\n    ab");
    let snap = doc.snapshot();
    assert_eq!(leading_indent_before(&snap, BytePos(7)).unwrap(), "\t  ");
    // Caret inside the indentation: only the part before the caret.
    assert_eq!(leading_indent_before(&snap, BytePos(1)).unwrap(), "\t");
    // An ideographic space is text, not indentation.
    assert_eq!(leading_indent_before(&snap, BytePos(14)).unwrap(), "");
    assert_eq!(leading_indent_before(&snap, BytePos(22)).unwrap(), "    ");
}

#[test]
fn indent_with_tab_or_spaces() {
    let text = "a\nb\n";
    assert_eq!(
        line_op(
            text,
            &[sel(0, 3)],
            LineOp::Indent {
                tab_width: 4,
                use_spaces: false
            }
        ),
        "\ta\n\tb\n"
    );
    assert_eq!(
        line_op(
            text,
            &[sel(0, 3)],
            LineOp::Indent {
                tab_width: 2,
                use_spaces: true
            }
        ),
        "  a\n  b\n"
    );
}

// ---------------------------------------------------------------- comments

fn toggle(text: &str, sels: &[Selection], prefix: &str) -> String {
    let doc = Document::new(text);
    let tx = plan_toggle_line_comment(&doc.snapshot(), sels, prefix).unwrap();
    apply_once(text, tx)
}

#[test]
fn comment_toggle_adds_at_min_indent_and_removes() {
    let text = "    a\n\n  b\n";
    let on = toggle(text, &[whole(text)], "//");
    assert_eq!(on, "  //   a\n\n  // b\n");
    assert_eq!(toggle(&on, &[whole(&on)], "//"), "    a\n\n  b\n");
    // Mixed: some lines already commented -> comment all.
    let mixed = "# a\nb\n";
    assert_eq!(toggle(mixed, &[whole(mixed)], "#"), "# # a\n# b\n");
    // Prefix without the following space is removed too.
    assert_eq!(toggle("#a\n", &[caret(0)], "#"), "a\n");
    // Only blank lines: nothing.
    let doc = Document::new("  \n\n");
    assert!(
        plan_toggle_line_comment(&doc.snapshot(), &[sel(0, 4)], "#")
            .unwrap()
            .edits
            .is_empty()
    );
    // A shebang line is left alone.
    let script = "#!/bin/sh\necho hi\n";
    let on = toggle(script, &[whole(script)], "#");
    assert_eq!(on, "#!/bin/sh\n# echo hi\n");
    assert_eq!(toggle(&on, &[whole(&on)], "#"), script);
    // Japanese text and CRLF.
    assert_eq!(toggle("日本語\r\n", &[caret(0)], "//"), "// 日本語\r\n");
}

// ---------------------------------------------------------------- overwrite

fn overwrite(text: &str, sels: &[Selection], typed: &str) -> (String, Vec<usize>) {
    let doc = Document::new(text);
    let tx = plan_overwrite_input(&doc.snapshot(), sels, typed).unwrap();
    let carets: Vec<usize> = tx
        .selections
        .clone()
        .unwrap()
        .iter()
        .map(|s| s.head.0)
        .collect();
    (apply_once(text, tx), carets)
}

#[test]
fn overwrite_replaces_graphemes_but_never_a_line_break() {
    assert_eq!(
        overwrite("abc\n", &[caret(0)], "X"),
        ("Xbc\n".into(), vec![1])
    );
    // At the end of the line the text is inserted, the break stays.
    assert_eq!(
        overwrite("ab\ncd", &[caret(2)], "X"),
        ("abX\ncd".into(), vec![3])
    );
    // A CRLF break is never overwritten either.
    assert_eq!(
        overwrite("a\r\nb", &[caret(1)], "Z"),
        ("aZ\r\nb".into(), vec![2])
    );
    // Grapheme clusters: one typed character replaces one whole cluster.
    let flag = "🇯🇵x";
    assert_eq!(overwrite(flag, &[caret(0)], "y").0, "yx");
    let combining = "か\u{3099}x"; // か + combining dakuten
    assert_eq!(overwrite(combining, &[caret(0)], "a").0, "ax");
    // Fullwidth replaced by ASCII and the other way round.
    assert_eq!(overwrite("日本", &[caret(0)], "A").0, "A本");
    // A selection is replaced as usual.
    assert_eq!(overwrite("abcd", &[sel(1, 3)], "X").0, "aXd");
    // Text with a line break is inserted.
    assert_eq!(overwrite("ab", &[caret(0)], "\n").0, "\nab");
    // Several carets.
    assert_eq!(
        overwrite("ab\ncd\n", &[caret(0), caret(3)], "X"),
        ("Xb\nXd\n".into(), vec![1, 4])
    );
    // Adjacent carets do not overlap.
    assert_eq!(overwrite("abcd", &[caret(0), caret(1)], "XY").0, "XYXYd");
}

// ---------------------------------------------------------------- conversions

#[test]
fn japanese_conversions_by_kind() {
    // The spacing voiced marks round-trip (source review L3).
    assert_eq!(apply_transform("゛゜", TextTransform::KanaHalfwidth), "ﾞﾟ");
    assert_eq!(apply_transform("ﾞﾟ", TextTransform::KanaFullwidth), "゛゜");
    let mixed = "ＡＢＣ１２３！　カタカナ ｶﾞｯｺｳ abc";
    assert_eq!(
        apply_transform(mixed, TextTransform::AlnumHalfwidth),
        "ABC123!　カタカナ ｶﾞｯｺｳ abc"
    );
    assert_eq!(
        apply_transform(mixed, TextTransform::AlnumFullwidth),
        "ＡＢＣ１２３！　カタカナ ｶﾞｯｺｳ ａｂｃ"
    );
    assert_eq!(
        apply_transform(mixed, TextTransform::KanaHalfwidth),
        "ＡＢＣ１２３！　ｶﾀｶﾅ ｶﾞｯｺｳ abc"
    );
    assert_eq!(
        apply_transform(mixed, TextTransform::KanaFullwidth),
        "ＡＢＣ１２３！　カタカナ ガッコウ abc"
    );
    assert_eq!(
        apply_transform(mixed, TextTransform::SpaceHalfwidth),
        "ＡＢＣ１２３！ カタカナ ｶﾞｯｺｳ abc"
    );
    assert_eq!(
        apply_transform("a b", TextTransform::SpaceFullwidth),
        "a\u{3000}b"
    );
    // Voiced / semi-voiced, long vowel and punctuation.
    assert_eq!(
        apply_transform("パーティー。", TextTransform::KanaHalfwidth),
        "ﾊﾟｰﾃｨｰ｡"
    );
    assert_eq!(
        apply_transform("ﾊﾟｰﾃｨｰ｡", TextTransform::KanaFullwidth),
        "パーティー。"
    );
    // Combining dakuten is left as it is.
    assert_eq!(
        apply_transform("か\u{3099}", TextTransform::KanaHalfwidth),
        "か\u{3099}"
    );
    // Iteration marks.
    assert_eq!(apply_transform("ゝゞ", TextTransform::Katakana), "ヽヾ");
    assert_eq!(apply_transform("ヽヾ", TextTransform::Hiragana), "ゝゞ");
    // Kanji, hiragana and symbols outside the kind are untouched.
    assert_eq!(
        apply_transform("漢字ひらがな〜", TextTransform::KanaHalfwidth),
        "漢字ひらがな〜"
    );
}

#[test]
fn case_conversion_with_length_change_keeps_selection_on_the_result() {
    let text = "straße x";
    let doc = Document::new(text);
    let tx = plan_text_transform(
        &doc.snapshot(),
        &[sel(0, "straße".len())],
        TextTransform::Uppercase,
    )
    .unwrap();
    let selection = tx.selections.clone().unwrap()[0];
    assert_eq!(apply_once(text, tx), "STRASSE x");
    assert_eq!(selection.range(), BytePos(0)..BytePos(7));
}

// Phase 8-8-5: the Stage C estimate test (`history_limits_keep_estimate`) moved to
// `p8_8_5_undo.rs`, where the estimate is replaced by the exact entry check (IA-01/IA-02).
