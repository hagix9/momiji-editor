// SPDX-License-Identifier: Apache-2.0
use momiji_core::{BytePos, Column, Document, EditError, LineIndex, Rectangle};

fn read(document: &Document) -> String {
    let snapshot = document.snapshot();
    snapshot
        .text(BytePos(0)..BytePos(snapshot.byte_len()))
        .unwrap()
}

#[test]
fn rectangle_copy_paste_and_delete_keep_line_endings_and_graphemes() {
    let original = "前\r\nAあZ\r\nAか\u{3099}Z\nA👩‍💻Z\rA\tZ\r\nA\n\n後";
    let mut document = Document::new(original);
    let rectangle = Rectangle {
        rows: LineIndex(1)..LineIndex(7),
        columns: Column(2)..Column(3),
    };
    assert_eq!(
        rectangle.copy(&document.snapshot(), 4).unwrap(),
        ["あ", "か\u{3099}", "👩‍💻", "\t", " ", " "]
    );
    let revision = document.revision();
    rectangle
        .paste(
            &mut document,
            revision,
            4,
            &["甲", "乙", "丙", "丁", "戊", "己"],
        )
        .unwrap();
    let changed = "前\r\nA甲Z\r\nA乙Z\nA丙Z\rA丁Z\r\nA 戊\n  己\n後";
    assert_eq!(read(&document), changed);
    assert_eq!(document.undo_depth(), 1);
    document.undo().unwrap();
    assert_eq!(read(&document), original);
    document.redo().unwrap();
    assert_eq!(read(&document), changed);
    document.undo().unwrap();
    let revision = document.revision();
    rectangle.delete(&mut document, revision, 4).unwrap();
    assert_eq!(read(&document), "前\r\nAZ\r\nAZ\nAZ\rAZ\r\nA\n\n後");
    assert_eq!(document.redo_depth(), 0);
}

#[test]
fn zero_width_insertions_preserve_wide_clusters_and_trailing_rows() {
    let mut document = Document::new("ＡZ\r\n");
    let rectangle = Rectangle {
        rows: LineIndex(0)..LineIndex(2),
        columns: Column(1)..Column(1),
    };
    let revision = document.revision();
    rectangle.replace(&mut document, revision, 4, "X").unwrap();
    assert_eq!(read(&document), "XＡZ\r\n X");
    document.undo().unwrap();
    assert_eq!(read(&document), "ＡZ\r\n");
    assert_eq!(rectangle.copy(&document.snapshot(), 4).unwrap(), ["", ""]);
}

#[test]
fn invalid_paste_and_bounds_are_fail_atomic() {
    let mut document = Document::new("Ａ\r\na\n");
    let rectangle = Rectangle {
        rows: LineIndex(0)..LineIndex(2),
        columns: Column(0)..Column(2),
    };
    let revision = document.revision();
    assert_eq!(
        rectangle.paste(&mut document, revision, 4, &["x", "y\n"]),
        Err(EditError::InvalidRectangle)
    );
    assert_eq!(
        rectangle.paste(&mut document, revision, 4, &["x"]),
        Err(EditError::InvalidRectangle)
    );
    assert_eq!(
        rectangle.delete(&mut document, revision, 0),
        Err(EditError::InvalidTabWidth)
    );
    let out = Rectangle {
        rows: LineIndex(0)..LineIndex(4),
        ..rectangle
    };
    assert_eq!(
        out.copy(&document.snapshot(), 4),
        Err(EditError::InvalidRectangle)
    );
    assert_eq!(document.revision(), revision);
    assert_eq!(document.undo_depth(), 0);
    assert_eq!(read(&document), "Ａ\r\na\n");
}

#[test]
fn planned_replacement_and_visual_spans_use_the_same_clusters() {
    let mut document = Document::new("前\ta\u{301}\r\n😀\n");
    let rectangle = Rectangle {
        rows: LineIndex(0)..LineIndex(2),
        columns: Column(1)..Column(3),
    };
    let snapshot = document.snapshot();
    let first = rectangle
        .row_byte_range(&snapshot, LineIndex(0), 4)
        .unwrap();
    let second = rectangle
        .row_byte_range(&snapshot, LineIndex(1), 4)
        .unwrap();
    assert_eq!(snapshot.text(first.clone()).unwrap(), "前\t");
    assert_eq!(snapshot.text(second.clone()).unwrap(), "😀");
    let transaction = rectangle
        .replacement_transaction(&snapshot, 4, |_| "X")
        .unwrap();
    assert_eq!(transaction.edits[0].range, first);
    assert_eq!(transaction.edits[1].range, second);
    document.apply(transaction, document.revision()).unwrap();
    assert_eq!(
        document.snapshot().chunks().collect::<String>(),
        "Xa\u{301}\r\nX\n"
    );
    document.undo().unwrap();
    assert_eq!(
        document.snapshot().chunks().collect::<String>(),
        "前\ta\u{301}\r\n😀\n"
    );
}
