// SPDX-License-Identifier: Apache-2.0
//! Phase 8-8-7-R2 (R1-IA-01): the carets of a VISUAL BLOCK insert, append or change are
//! planned before anything is committed, on a copy of the text after the change's edits, and
//! all or nothing.

use momiji_core::multicursor::MAX_SELECTIONS;
use momiji_core::vi::at_column;
use momiji_core::vi_parse::{Parsed, Parser, ViCommand, ViKey, ViMode, VisualOp};
use momiji_core::vi_plan::{Context, Effect, block_carets, plan};
use momiji_core::{BytePos, Document, Edit, EditError, LineIndex, Selection, Snapshot};

fn snap(text: &str) -> Snapshot {
    Document::new(text).snapshot()
}

/// The plan of a VISUAL BLOCK command `op` over the block from `anchor` to `cursor`.
fn block_plan(
    text: &str,
    anchor: usize,
    cursor: usize,
    op: VisualOp,
) -> momiji_core::vi_plan::Plan {
    let snapshot = snap(text);
    let ctx = Context {
        snapshot: &snapshot,
        cursor: BytePos(cursor),
        anchor: BytePos(anchor),
        mode: ViMode::VisualBlock,
        tab_width: 4,
        page_rows: 10,
        want_column: None,
        last_find: None,
        register: None,
        line_ending: "\n",
    };
    plan(&ctx, &ViCommand::VisualOp(op)).unwrap()
}

/// Applies `edits` to a document for real (what a commit gives).
fn committed(text: &str, edits: &[(std::ops::Range<BytePos>, String)]) -> Snapshot {
    let mut doc = Document::new(text);
    let rev = doc.revision();
    let tx = momiji_core::Transaction {
        edits: edits
            .iter()
            .map(|(range, replacement)| Edit {
                range: range.clone(),
                replacement: replacement.clone(),
            })
            .collect(),
        selections: None,
    };
    doc.apply(tx, rev).unwrap();
    doc.snapshot()
}

fn text_of(s: &Snapshot) -> String {
    s.text(BytePos(0)..BytePos(s.byte_len())).unwrap()
}

#[test]
fn with_edits_is_the_committed_text_and_leaves_the_snapshot_alone() {
    for text in [
        "abcd\nabcd\nabcd\n",
        "日本\tab😀x\r\n日本\tab😀x\r\n",
        "a\u{0301}b\u{200d}c\n\n",
    ] {
        let s = snap(text);
        let len = text.len();
        let edits = vec![
            (BytePos(0)..BytePos(1), String::new()),
            (BytePos(len / 2)..BytePos(len / 2), "Z".to_owned()),
        ];
        // Positions must be valid for the text; skip inputs where the middle is not a
        // boundary (the commit refuses them the same way).
        let after = s.with_edits(
            edits
                .iter()
                .map(|(r, t)| Edit {
                    range: r.clone(),
                    replacement: t.clone(),
                })
                .collect(),
        );
        match after {
            Ok(after) => assert_eq!(text_of(&after), text_of(&committed(text, &edits))),
            Err(_) => {
                let mut doc = Document::new(text);
                let rev = doc.revision();
                let tx = momiji_core::Transaction {
                    edits: edits
                        .iter()
                        .map(|(r, t)| Edit {
                            range: r.clone(),
                            replacement: t.clone(),
                        })
                        .collect(),
                    selections: None,
                };
                assert!(doc.apply(tx, rev).is_err());
            }
        }
        assert_eq!(text_of(&s), text);
    }
}

/// `c`: the carets planned before the commit are those the old code found after it.
#[test]
fn change_carets_match_the_text_after_the_commit() {
    let cases = [
        ("abcd\nabcd\nabcd\nabcd\n", 0, 11),
        ("日本\tab0😀x\n日本\tab1😀x\n日本\tab2😀x\n", 0, 40),
        ("abcdef\nab\nabcdef\n", 2, 16),
    ];
    for (text, anchor, cursor) in cases {
        let p = block_plan(text, anchor, cursor, VisualOp::Change);
        let Effect::BlockInsert { rows, column } = p.effect.clone() else {
            panic!("no block insert for {text:?}");
        };
        let planned = block_carets(&snap(text), &p.edits, &rows, column, 4).unwrap();
        let after = committed(text, &p.edits);
        let expected: Vec<Selection> = (rows.start.0..rows.end.0)
            .map(|line| Selection::caret(at_column(&after, LineIndex(line), column, 4).unwrap()))
            .collect();
        assert_eq!(planned, expected, "{text:?}");
        assert_eq!(planned.len(), rows.end.0 - rows.start.0);
    }
}

/// `I` / `A`: no edits; one caret per row, also on a short row (at its end).
#[test]
fn insert_and_append_carets_cover_every_row() {
    let text = "abcdef\nab\nabcdef\n";
    for (op, column) in [
        (VisualOp::BlockInsert(false), 2),
        (VisualOp::BlockInsert(true), 4),
    ] {
        let p = block_plan(text, 2, 13, op);
        assert!(p.edits.is_empty());
        let Effect::BlockInsert { rows, column: c } = p.effect.clone() else {
            panic!("no block insert");
        };
        assert_eq!(c, column);
        let carets = block_carets(&snap(text), &p.edits, &rows, c, 4).unwrap();
        assert_eq!(carets.len(), 3);
        // The short middle row gets its caret at its end (byte 9 = after "ab").
        assert_eq!(carets[1], Selection::caret(BytePos(9)));
    }
}

/// All or nothing: a row beyond the text, an empty or reversed row set, more rows than the
/// cursor limit, an invalid tab width: refused, no partial list.
#[test]
fn block_carets_refuse_instead_of_dropping_rows() {
    let s = snap("abcd\nabcd\nabcd\n");
    let lines = s.line_count();
    assert_eq!(
        block_carets(&s, &[], &(LineIndex(1)..LineIndex(lines + 1)), 1, 4),
        Err(EditError::OutOfBounds)
    );
    assert_eq!(
        block_carets(&s, &[], &(LineIndex(2)..LineIndex(2)), 1, 4),
        Err(EditError::InvalidRange)
    );
    #[allow(clippy::reversed_empty_ranges)]
    let reversed = LineIndex(2)..LineIndex(1);
    assert_eq!(
        block_carets(&s, &[], &reversed, 1, 4),
        Err(EditError::InvalidRange)
    );
    assert!(block_carets(&s, &[], &(LineIndex(0)..LineIndex(2)), 1, 0).is_err());
    let big = snap(&"x\n".repeat(MAX_SELECTIONS + 2));
    assert_eq!(
        block_carets(
            &big,
            &[],
            &(LineIndex(0)..LineIndex(MAX_SELECTIONS + 1)),
            0,
            4
        ),
        Err(EditError::SizeLimit)
    );
    assert_eq!(
        block_carets(&big, &[], &(LineIndex(0)..LineIndex(MAX_SELECTIONS)), 0, 4).map(|c| c.len()),
        Ok(MAX_SELECTIONS)
    );
}

/// The parser still produces VISUAL BLOCK `c`, `I`, `A` (the commands this file plans).
#[test]
fn block_keys_parse() {
    let mut parser = Parser::default();
    for (key, want) in [
        ("c", ViCommand::VisualOp(VisualOp::Change)),
        ("I", ViCommand::VisualOp(VisualOp::BlockInsert(false))),
        ("A", ViCommand::VisualOp(VisualOp::BlockInsert(true))),
    ] {
        match parser.feed(&ViKey::Char(key.to_owned()), ViMode::VisualBlock) {
            Parsed::Command(command) => assert_eq!(command, want),
            other => panic!("{key}: {other:?}"),
        }
    }
}
