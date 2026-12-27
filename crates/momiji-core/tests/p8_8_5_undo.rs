// SPDX-License-Identifier: Apache-2.0

//! Phase 8-8-5 Stage A (IA-01/IA-02): `Document::apply_undoable` accepts an edit only if the
//! undo entry it records is retained by the document's own history limits, judged on the
//! exact entry (deltas, strings and both selection lists). An accepted edit is always undoable
//! in one step; a refused edit changes nothing.

use momiji_core::{BytePos, Document, Edit, EditError, HistoryLimits, Selection, Transaction};

fn text_of(doc: &Document) -> String {
    let snap = doc.snapshot();
    snap.text(BytePos(0)..BytePos(snap.byte_len())).unwrap()
}

fn limits(max_entries: usize, max_bytes: usize) -> HistoryLimits {
    HistoryLimits {
        max_entries,
        max_bytes,
    }
}

const ROOMY: HistoryLimits = HistoryLimits {
    max_entries: 1024,
    max_bytes: usize::MAX / 4,
};

/// Accounted bytes of the entry `make()` records on a fresh document with `selections`.
fn entry_bytes(text: &str, selections: &[Selection], make: &dyn Fn() -> Transaction) -> usize {
    let mut doc = Document::with_history_limits(text, ROOMY);
    doc.set_selections(selections.to_vec()).unwrap();
    let rev = doc.revision();
    doc.apply(make(), rev).unwrap();
    assert_eq!(doc.undo_depth(), 1);
    doc.history_bytes()
}

#[derive(Debug, PartialEq)]
struct State {
    text: String,
    selections: Vec<Selection>,
    revision: momiji_core::Revision,
    dirty: bool,
    undo: usize,
    redo: usize,
    history_bytes: usize,
}

fn state(doc: &Document) -> State {
    State {
        text: text_of(doc),
        selections: doc.selections().to_vec(),
        revision: doc.revision(),
        dirty: doc.is_dirty(),
        undo: doc.undo_depth(),
        redo: doc.redo_depth(),
        history_bytes: doc.history_bytes(),
    }
}

/// Applies `make()` with `apply_undoable` under `limits`; checks that a refusal changes nothing
/// and that an acceptance is undoable in one step back to the original. Returns acceptance.
fn check(
    text: &str,
    selections: &[Selection],
    limits: HistoryLimits,
    make: &dyn Fn() -> Transaction,
) -> bool {
    let mut doc = Document::with_history_limits(text, limits);
    doc.set_selections(selections.to_vec()).unwrap();
    let before = state(&doc);
    let rev = doc.revision();
    match doc.apply_undoable(make(), rev) {
        Ok(applied) => {
            assert_ne!(applied.revision, rev);
            assert!(
                doc.undo_depth() >= 1,
                "an accepted edit must be kept in the undo history"
            );
            doc.undo().unwrap().expect("one undo step");
            assert_eq!(text_of(&doc), text, "one undo restores the original");
            assert_eq!(doc.selections(), before.selections.as_slice());
            doc.redo().unwrap().expect("redo after undo");
            true
        }
        Err(EditError::SizeLimit) => {
            assert_eq!(state(&doc), before, "a refused edit changes nothing");
            false
        }
        Err(other) => panic!("unexpected error {other:?}"),
    }
}

fn carets(positions: impl IntoIterator<Item = usize>) -> Vec<Selection> {
    positions
        .into_iter()
        .map(|p| Selection::caret(BytePos(p)))
        .collect()
}

/// Asserts refusal below, acceptance at and above the exact entry size.
fn boundary(text: &str, selections: &[Selection], make: &dyn Fn() -> Transaction) {
    let bytes = entry_bytes(text, selections, make);
    assert!(
        !check(text, selections, limits(16, bytes - 1), make),
        "just below"
    );
    assert!(check(text, selections, limits(16, bytes), make), "equal");
    assert!(
        check(text, selections, limits(16, bytes + 1), make),
        "just above"
    );
}

#[test]
fn boundary_single_insert() {
    let make = || Transaction {
        edits: vec![Edit {
            range: BytePos(0)..BytePos(0),
            replacement: "挿入".into(),
        }],
        selections: None,
    };
    boundary("abc\n", &[Selection::caret(BytePos(0))], &make);
}

#[test]
fn boundary_many_selections_multi_caret() {
    // 2,000 carets: the two selection lists dominate the entry, so leaving them out of the
    // judgement (IA-01) would accept an edit that the history then drops.
    let text = "x\n".repeat(2000);
    let sels = carets((0..2000).map(|i| i * 2));
    let make = || Transaction {
        edits: (0..2000)
            .map(|i| Edit {
                range: BytePos(i * 2)..BytePos(i * 2),
                replacement: "あ".into(),
            })
            .collect(),
        selections: Some(carets((0..2000).map(|i| i * 2 + 3 * (i + 1)))),
    };
    boundary(&text, &sels, &make);
    // The selections alone are a large part of the entry.
    let with = entry_bytes(&text, &sels, &make);
    let without = entry_bytes(&text, &[Selection::caret(BytePos(0))], &|| Transaction {
        selections: Some(vec![Selection::caret(BytePos(0))]),
        ..make()
    });
    // 2,000 selections before and after the edit, against one each.
    assert_eq!(with - without, (2000 * 2 - 2) * size_of::<Selection>());
}

#[test]
fn boundary_rectangle_like_edits() {
    // Rectangle edits: one replacement per line inside the line.
    let line = "abcdef日本語\r\n";
    let text = line.repeat(300);
    let sels: Vec<Selection> = (0..300)
        .map(|i| Selection {
            anchor: BytePos(i * line.len() + 1),
            head: BytePos(i * line.len() + 4),
        })
        .collect();
    let make = || Transaction {
        edits: (0..300)
            .map(|i| Edit {
                range: BytePos(i * line.len() + 1)..BytePos(i * line.len() + 4),
                replacement: "ＸＹ".into(),
            })
            .collect(),
        selections: None,
    };
    boundary(&text, &sels, &make);
}

#[test]
fn boundary_large_delete_insert_replace() {
    let text = "行\r\n".repeat(20_000) + "末尾\r" + &"z\n".repeat(1000);
    let n = text.len();
    let delete = || Transaction {
        edits: vec![Edit {
            range: BytePos(0)..BytePos(n),
            replacement: String::new(),
        }],
        selections: None,
    };
    let insert = || Transaction {
        edits: vec![Edit {
            range: BytePos(0)..BytePos(0),
            replacement: "挿\n".repeat(30_000),
        }],
        selections: None,
    };
    let replace = || Transaction {
        edits: vec![Edit {
            range: BytePos(3)..BytePos(n - 2),
            replacement: "置換😀\r\n".repeat(10_000),
        }],
        selections: None,
    };
    let sel = [Selection::caret(BytePos(0))];
    boundary(&text, &sel, &delete);
    boundary(&text, &sel, &insert);
    boundary(&text, &sel, &replace);
}

/// Every limit around the exact size gives a consistent answer: accepted edits are always
/// undoable, refused edits change nothing (the property `check` asserts).
#[test]
fn sweep_never_accepts_an_edit_the_history_drops() {
    let text = "a\r\nb\nc\rdé😀\n".repeat(50);
    let sels = carets([0, 3, 5]);
    let make = || Transaction {
        edits: (0..50)
            .map(|i| Edit {
                range: BytePos(i * 15)..BytePos(i * 15 + 1),
                replacement: "全角".into(),
            })
            .collect(),
        selections: None,
    };
    let bytes = entry_bytes(&text, &sels, &make);
    for max in bytes.saturating_sub(64)..=bytes + 64 {
        let accepted = check(&text, &sels, limits(4, max), &make);
        assert_eq!(accepted, max >= bytes, "max_bytes={max} bytes={bytes}");
    }
}

#[test]
fn the_documents_own_limits_are_used() {
    let make = || Transaction {
        edits: vec![Edit {
            range: BytePos(0)..BytePos(0),
            replacement: "x".repeat(10_000),
        }],
        selections: None,
    };
    let bytes = entry_bytes("", &[Selection::default()], &make);
    let small = limits(8, bytes - 1);
    let large = limits(8, bytes * 2);
    let mut a = Document::with_history_limits("", small);
    let mut b = Document::with_history_limits("", large);
    assert_eq!(a.history_limits(), small);
    assert_eq!(b.history_limits(), large);
    let ra = a.revision();
    let rb = b.revision();
    assert!(matches!(
        a.apply_undoable(make(), ra),
        Err(EditError::SizeLimit)
    ));
    assert!(b.apply_undoable(make(), rb).is_ok());
    // The defaults would accept this edit, so a check against `HistoryLimits::default()`
    // (IA-02) would let `a` silently lose its undo history.
    assert!(HistoryLimits::default().retains_entry(bytes));
}

#[test]
fn entry_count_limit() {
    let make = |c: &str| Transaction {
        edits: vec![Edit {
            range: BytePos(0)..BytePos(0),
            replacement: c.into(),
        }],
        selections: None,
    };
    // No history at all: nothing is undoable, so every real edit is refused.
    let mut none = Document::with_history_limits("", limits(0, 1 << 20));
    let r = none.revision();
    assert!(matches!(
        none.apply_undoable(make("a"), r),
        Err(EditError::SizeLimit)
    ));
    assert_eq!(text_of(&none), "");
    // One entry: the newest edit is kept (older ones are evicted, which is normal).
    let mut one = Document::with_history_limits("", limits(1, 1 << 20));
    for c in ["a", "b", "c"] {
        let r = one.revision();
        one.apply_undoable(make(c), r).unwrap();
        assert_eq!(one.undo_depth(), 1);
    }
    one.undo().unwrap().unwrap();
    assert_eq!(text_of(&one), "ba");
    assert!(one.undo().unwrap().is_none());
}

#[test]
fn no_change_transactions_are_accepted_without_history() {
    // Even with no history at all, a transaction that changes nothing is not an edit.
    let mut doc = Document::with_history_limits("same", limits(0, 0));
    let r = doc.revision();
    let applied = doc
        .apply_undoable(
            Transaction {
                edits: vec![Edit {
                    range: BytePos(0)..BytePos(4),
                    replacement: "same".into(),
                }],
                selections: Some(vec![Selection::caret(BytePos(2))]),
            },
            r,
        )
        .unwrap();
    assert_eq!(applied.revision, r);
    assert_eq!(doc.undo_depth(), 0);
    assert_eq!(doc.selections(), &[Selection::caret(BytePos(2))]);
}

#[test]
fn refusal_keeps_existing_history_redo_and_saved_state() {
    let big = || Transaction {
        edits: vec![Edit {
            range: BytePos(0)..BytePos(0),
            replacement: "y".repeat(100_000),
        }],
        selections: None,
    };
    let small = |s: &str| Transaction {
        edits: vec![Edit {
            range: BytePos(0)..BytePos(0),
            replacement: s.into(),
        }],
        selections: None,
    };
    let mut doc = Document::with_history_limits("本文\r\n", limits(64, 16 * 1024));
    // Saved state: a refusal does not make the document dirty.
    let r = doc.revision();
    doc.mark_saved(r).unwrap();
    let before = state(&doc);
    assert!(matches!(
        doc.apply_undoable(big(), r),
        Err(EditError::SizeLimit)
    ));
    assert_eq!(state(&doc), before);
    assert!(!doc.is_dirty());
    // Existing history and redo survive a refusal.
    for s in ["1", "2"] {
        let r = doc.revision();
        doc.apply_undoable(small(s), r).unwrap();
    }
    doc.undo().unwrap().unwrap();
    let before = state(&doc);
    assert_eq!((before.undo, before.redo), (1, 1));
    let r = doc.revision();
    assert!(matches!(
        doc.apply_undoable(big(), r),
        Err(EditError::SizeLimit)
    ));
    assert_eq!(
        state(&doc),
        before,
        "undo/redo kept, still dirty, same revision"
    );
    doc.redo().unwrap().unwrap();
    assert_eq!(text_of(&doc), "21本文\r\n");
    // A normal edit after a refusal works and is undoable.
    let r = doc.revision();
    doc.apply_undoable(small("3"), r).unwrap();
    doc.undo().unwrap().unwrap();
    assert_eq!(text_of(&doc), "21本文\r\n");
    // Undo/redo round trip back to the saved text.
    while doc.undo().unwrap().is_some() {}
    assert_eq!(text_of(&doc), "本文\r\n");
    assert!(!doc.is_dirty());
}

#[test]
fn read_only_and_stale_revisions_are_still_refused() {
    let mut doc = Document::new("abc");
    let stale = doc.revision();
    doc.apply_undoable(
        Transaction {
            edits: vec![Edit {
                range: BytePos(0)..BytePos(0),
                replacement: "x".into(),
            }],
            selections: None,
        },
        stale,
    )
    .unwrap();
    let edit = || Transaction {
        edits: vec![Edit {
            range: BytePos(0)..BytePos(0),
            replacement: "y".into(),
        }],
        selections: None,
    };
    assert!(matches!(
        doc.apply_undoable(edit(), stale),
        Err(EditError::StaleRevision)
    ));
    doc.set_read_only(true);
    let r = doc.revision();
    assert!(matches!(
        doc.apply_undoable(edit(), r),
        Err(EditError::ReadOnly)
    ));
    assert_eq!(text_of(&doc), "xabc");
}

/// Phase 8-8-5 (performance): the quick check made from the edits alone, before the removed
/// text is extracted, never refuses an edit whose entry fits — also when the transaction mixes
/// in edits that change nothing (dropped) and edits of equal length that do change text.
#[test]
fn quick_check_never_refuses_an_edit_that_fits() {
    let text = "abc\ndef\nghi\njkl\n";
    let make = || Transaction {
        edits: vec![
            // Equal length, no change (dropped).
            Edit {
                range: BytePos(0)..BytePos(3),
                replacement: "abc".into(),
            },
            // Equal length, a change (kept, but not counted by the quick check).
            Edit {
                range: BytePos(4)..BytePos(7),
                replacement: "DEF".into(),
            },
            // Different length (kept and counted).
            Edit {
                range: BytePos(8)..BytePos(8),
                replacement: "\t".into(),
            },
            Edit {
                range: BytePos(12)..BytePos(15),
                replacement: String::new(),
            },
        ],
        selections: None,
    };
    let sels = [Selection::caret(BytePos(0)), Selection::caret(BytePos(8))];
    let exact = entry_bytes(text, &sels, &make);
    assert!(
        check(text, &sels, limits(4, exact), &make),
        "exactly at the limit: kept"
    );
    assert!(
        !check(text, &sels, limits(4, exact - 1), &make),
        "one byte less: refused"
    );
}

/// A whole-document edit of a large text (one insertion per line) is refused by the quick
/// check, and the refusal changes nothing.
#[test]
fn whole_document_edit_too_large_is_refused_unchanged() {
    let text: String = (0..20_000).map(|i| format!("line {i}\n")).collect();
    let make = || Transaction {
        edits: text
            .match_indices('\n')
            .map(|(i, _)| Edit {
                range: BytePos(i + 1)..BytePos(i + 1),
                replacement: "\t".into(),
            })
            .collect(),
        selections: None,
    };
    assert!(!check(
        &text,
        &[Selection::caret(BytePos(0))],
        limits(8, 64 * 1024),
        &make
    ));
}

/// `check_undo_capacity` (the quick check callers make before costly preparation) refuses only
/// what `apply_undoable` refuses, and agrees with it on the boundary of a whole-line edit.
#[test]
fn check_undo_capacity_agrees_with_apply_undoable() {
    let text: String = (0..200).map(|i| format!("row {i}\n")).collect();
    let make = || Transaction {
        edits: text
            .match_indices('\n')
            .map(|(i, _)| Edit {
                range: BytePos(i + 1)..BytePos(i + 1),
                replacement: "  ".into(),
            })
            .collect(),
        selections: None,
    };
    let sels = [Selection::caret(BytePos(0))];
    let exact = entry_bytes(&text, &sels, &make);
    for max in [exact / 2, exact - 1, exact, exact + 1] {
        let mut doc = Document::with_history_limits(&text, limits(4, max));
        doc.set_selections(sels.to_vec()).unwrap();
        let quick = doc.check_undo_capacity(&make());
        let accepted = check(&text, &sels, limits(4, max), &make);
        // The quick check never refuses an accepted edit.
        assert!(!(accepted && quick.is_err()), "max={max}");
        assert_eq!(accepted, max >= exact, "max={max}");
        if quick.is_err() {
            assert_eq!(quick, Err(EditError::SizeLimit));
        }
    }
}

/// An edit of equal length that changes the text (as sorting lines does) is counted by the
/// quick check; one that changes nothing is not, and is still accepted without history.
#[test]
fn quick_check_counts_equal_length_changes_only() {
    let text = "b\na\nc\n".repeat(1000);
    let sorted = {
        let mut lines: Vec<&str> = text.lines().collect();
        lines.sort_unstable();
        lines.iter().map(|l| format!("{l}\n")).collect::<String>()
    };
    let whole = |replacement: &str| Transaction {
        edits: vec![Edit {
            range: BytePos(0)..BytePos(text.len()),
            replacement: replacement.to_owned(),
        }],
        selections: None,
    };
    let doc = Document::with_history_limits(&text, limits(4, 1024));
    assert_eq!(
        doc.check_undo_capacity(&whole(&sorted)),
        Err(EditError::SizeLimit)
    );
    assert_eq!(doc.check_undo_capacity(&whole(&text)), Ok(()));
    assert!(!check(
        &text,
        &[Selection::caret(BytePos(0))],
        limits(4, 1024),
        &|| whole(&sorted)
    ));
    let mut same = Document::with_history_limits(&text, limits(4, 1024));
    let r = same.revision();
    assert_eq!(same.apply_undoable(whole(&text), r).unwrap().revision, r);
    assert_eq!(same.undo_depth(), 0);
}
