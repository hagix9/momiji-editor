// SPDX-License-Identifier: Apache-2.0
use momiji_core::{
    AnchorAffinity, BytePos, Document, Edit, EditError, HistoryLimits, Selection, Transaction,
};

fn edit(start: usize, end: usize, text: &str) -> Edit {
    Edit {
        range: BytePos(start)..BytePos(end),
        replacement: text.into(),
    }
}

fn transaction(edits: Vec<Edit>) -> Transaction {
    Transaction {
        edits,
        selections: None,
    }
}

fn read(document: &Document) -> String {
    let snapshot = document.snapshot();
    snapshot
        .text(BytePos(0)..BytePos(snapshot.byte_len()))
        .unwrap()
}

#[test]
fn grouped_edits_undo_redo_restore_selection_and_saved_state() {
    let mut document = Document::new("前😀後\r\n終");
    let initial = document.revision();
    let reverse = Selection {
        anchor: BytePos(7),
        head: BytePos(3),
    };
    document.set_selections(vec![reverse]).unwrap();
    let snapshot = document.snapshot();
    let result = document
        .apply(
            transaction(vec![edit(7, 10, "次"), edit(3, 7, "東京")]),
            initial,
        )
        .unwrap();
    assert_eq!(read(&document), "前東京次\r\n終");
    assert_eq!(snapshot.text(BytePos(0)..BytePos(10)).unwrap(), "前😀後");
    assert_eq!(result.changes[0].before, BytePos(3)..BytePos(7));
    assert_eq!(result.changes[0].after, BytePos(3)..BytePos(9));
    assert_eq!(document.undo_depth(), 1);
    assert!(document.history_bytes() > 0);
    assert!(document.is_dirty());
    document.mark_saved(result.revision).unwrap();
    assert!(!document.is_dirty());
    document.undo().unwrap().unwrap();
    assert_eq!(read(&document), "前😀後\r\n終");
    assert_eq!(document.selections(), &[reverse]);
    assert_eq!(document.revision().content_state(), initial.content_state());
    assert!(document.is_dirty());
    document.redo().unwrap().unwrap();
    assert_eq!(read(&document), "前東京次\r\n終");
    assert!(!document.is_dirty());
    assert!(document.revision().generation() > result.revision.generation());
}

#[test]
fn stale_invalid_and_read_only_operations_leave_document_unchanged() {
    let mut document = Document::new("A😀\r\nB");
    let initial = document.revision();
    for (edits, error) in [
        (vec![edit(1, 2, "x")], EditError::NotScalarBoundary),
        (vec![edit(6, 7, "x")], EditError::SplitCrLf),
        (
            vec![edit(1, 5, "x"), edit(2, 5, "y")],
            EditError::NotScalarBoundary,
        ),
        (
            vec![edit(0, 5, "x"), edit(1, 5, "y")],
            EditError::ConflictingEdits,
        ),
        (
            vec![edit(0, 0, "x"), edit(0, 0, "y")],
            EditError::ConflictingEdits,
        ),
        (vec![edit(4, 2, "x")], EditError::InvalidRange),
        (vec![edit(0, 200, "x")], EditError::OutOfBounds),
    ] {
        assert_eq!(document.apply(transaction(edits), initial), Err(error));
        assert_eq!(document.revision(), initial);
        assert_eq!(read(&document), "A😀\r\nB");
        assert_eq!(document.history_bytes(), 0);
    }
    assert_eq!(
        document.apply(
            Transaction {
                edits: vec![edit(0, 1, "")],
                selections: Some(vec![Selection::caret(BytePos(200))])
            },
            initial,
        ),
        Err(EditError::OutOfBounds)
    );
    assert_eq!(read(&document), "A😀\r\nB");
    let foreign = Document::new("A😀\r\nB").revision();
    assert_eq!(
        document.apply(transaction(vec![]), foreign),
        Err(EditError::StaleRevision)
    );
    assert_eq!(document.mark_saved(foreign), Err(EditError::StaleRevision));
    document.set_read_only(true);
    assert_eq!(
        document.apply(transaction(vec![edit(0, 1, "a")]), initial),
        Err(EditError::ReadOnly)
    );
    assert_eq!(document.undo(), Err(EditError::ReadOnly));
    assert_eq!(document.redo(), Err(EditError::ReadOnly));
    document
        .set_selections(vec![Selection::caret(BytePos(1))])
        .unwrap();
    assert_eq!(document.selections()[0].head, BytePos(1));
}

#[test]
fn overlapping_selections_normalize_and_anchors_follow_affinity() {
    let mut document = Document::new("abcdef");
    let initial = document.snapshot();
    document
        .set_selections(vec![
            Selection {
                anchor: BytePos(3),
                head: BytePos(1),
            },
            Selection {
                anchor: BytePos(2),
                head: BytePos(4),
            },
            Selection::caret(BytePos(2)),
            Selection::caret(BytePos(6)),
            Selection::caret(BytePos(6)),
        ])
        .unwrap();
    assert_eq!(
        document.selections(),
        &[
            Selection {
                anchor: BytePos(4),
                head: BytePos(1)
            },
            Selection::caret(BytePos(6)),
        ]
    );
    let before = initial.anchor(BytePos(2), AnchorAffinity::Before).unwrap();
    let after = initial.anchor(BytePos(2), AnchorAffinity::After).unwrap();
    let applied = document
        .apply(transaction(vec![edit(1, 4, "日本")]), initial.revision())
        .unwrap();
    let next = document.snapshot();
    assert_eq!(
        applied.rebase_anchor(before, &next).unwrap().position,
        BytePos(1)
    );
    assert_eq!(
        applied.rebase_anchor(after, &next).unwrap().position,
        BytePos(7)
    );
    assert_eq!(
        applied.rebase_anchor(after, &initial),
        Err(EditError::StaleRevision)
    );
    assert_eq!(
        document.selections()[0],
        Selection {
            anchor: BytePos(7),
            head: BytePos(1)
        }
    );
    assert_eq!(document.selections()[1], Selection::caret(BytePos(9)));
    assert_eq!(
        document.apply(transaction(vec![]), initial.revision()),
        Err(EditError::StaleRevision)
    );
}

#[test]
fn crlf_formed_by_edit_stays_atomic_and_inverse_is_preserved() {
    let mut document = Document::new("A\nB\rX\n");
    document
        .set_selections(vec![Selection::caret(BytePos(1))])
        .unwrap();
    document
        .apply(
            transaction(vec![edit(1, 1, "\r"), edit(4, 5, "")]),
            document.revision(),
        )
        .unwrap();
    assert_eq!(read(&document), "A\r\nB\r\n");
    assert_eq!(document.selections()[0].head, BytePos(3));
    document.undo().unwrap();
    assert_eq!(read(&document), "A\nB\rX\n");
    assert_eq!(document.selections()[0].head, BytePos(1));
    document.redo().unwrap();
    assert_eq!(read(&document), "A\r\nB\r\n");
}

#[test]
fn no_op_select_and_transient_preview_do_not_create_history() {
    let mut document = Document::new("前😀後");
    let initial = document.revision();
    let preview = document
        .snapshot()
        .preview_replace(BytePos(3)..BytePos(7), "東京")
        .unwrap();
    assert_eq!(
        preview
            .text(BytePos(0)..BytePos(preview.byte_len()))
            .unwrap(),
        "前東京後"
    );
    let result = document
        .apply(
            Transaction {
                edits: vec![edit(3, 7, "😀")],
                selections: Some(vec![Selection::caret(BytePos(7))]),
            },
            initial,
        )
        .unwrap();
    assert_eq!(result.revision, initial);
    assert!(result.changes.is_empty());
    assert_eq!(read(&document), "前😀後");
    assert_eq!(document.undo_depth(), 0);
    assert_eq!(document.selections(), &[Selection::caret(BytePos(7))]);
    assert!(!document.is_dirty());
}

#[test]
fn history_budgets_and_save_completions_track_content_identity() {
    let mut document = Document::with_history_limits(
        "A",
        HistoryLimits {
            max_entries: 2,
            max_bytes: 1024,
        },
    );
    let old = document.revision();
    for suffix in ["x", "y", "z"] {
        document
            .apply(transaction(vec![edit(1, 1, suffix)]), document.revision())
            .unwrap();
    }
    assert_eq!(document.undo_depth(), 2);
    document.mark_saved(old).unwrap();
    assert!(document.is_dirty());
    assert!(
        !document
            .retained_content_states()
            .any(|state| state == old.content_state())
    );
    document.undo().unwrap();
    let saved = document.revision();
    document.mark_saved(saved).unwrap();
    document.redo().unwrap();
    assert!(document.is_dirty());
    document.undo().unwrap();
    assert!(!document.is_dirty());
    let old_redo = document.retained_content_states().max().unwrap();
    document
        .apply(transaction(vec![edit(1, 1, "別")]), document.revision())
        .unwrap();
    assert_eq!(document.redo_depth(), 0);
    assert!(
        !document
            .retained_content_states()
            .any(|state| state == old_redo)
    );
    document
        .apply(
            transaction(vec![edit(0, 0, &"x".repeat(2048))]),
            document.revision(),
        )
        .unwrap();
    assert_eq!(document.history_bytes(), 0);
    assert_eq!(document.undo_depth(), 0);
}

#[test]
fn synthetic_edit_sequences_round_trip_against_a_string_model() {
    let mut seed = 729_031u32;
    let mut choose = |bound: usize| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 8) as usize % bound
    };
    let pieces = ["", "A", "ｶ", "漢", "👩‍💻", "e\u{301}", "\r", "\n", "\r\n"];
    for _ in 0..96 {
        let mut expected = String::from("A😀\r\n終");
        let mut document = Document::new(&expected);
        for _ in 0..24 {
            let before = expected.clone();
            let offsets: Vec<_> = expected
                .char_indices()
                .map(|(at, _)| at)
                .chain(std::iter::once(expected.len()))
                .filter(|&at| {
                    !(at != 0
                        && at < expected.len()
                        && &expected.as_bytes()[at - 1..at + 1] == b"\r\n")
                })
                .collect();
            let mut order = std::array::from_fn::<_, 4, _>(|_| offsets[choose(offsets.len())]);
            order.sort_unstable();
            let first = pieces[choose(pieces.len())];
            let second = pieces[choose(pieces.len())];
            let mut changes = vec![edit(order[0], order[1], first)];
            if order[0] != order[2] {
                changes.push(edit(order[2], order[3], second));
                expected.replace_range(order[2]..order[3], second);
            }
            expected.replace_range(order[0]..order[1], first);

            let applied = document
                .apply(transaction(changes), document.revision())
                .unwrap();
            assert_eq!(read(&document), expected);
            if !applied.changes.is_empty() {
                document.undo().unwrap().unwrap();
                assert_eq!(read(&document), before);
                document.redo().unwrap().unwrap();
                assert_eq!(read(&document), expected);
            }
        }
    }
}
