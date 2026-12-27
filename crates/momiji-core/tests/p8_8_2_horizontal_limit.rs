// SPDX-License-Identifier: Apache-2.0
//! Phase 8-8-2: horizontal scroll limit used by the horizontal scrollbar and the
//! wheel. Scrolling to the limit must always show the end of the line.
use momiji_core::{BytePos, Document, EditError, LineIndex, ScalarPos};

fn tail_width(text: &str, line: usize, from_scalar: usize, tab_width: usize) -> usize {
    let snapshot = Document::new(text).snapshot();
    let body = snapshot.line_range(LineIndex(line), false).unwrap();
    let first = snapshot.byte_to_scalar(body.start).unwrap().0;
    let from = snapshot
        .scalar_to_byte(ScalarPos(first + from_scalar))
        .unwrap();
    // Snap like the renderer: back to the previous grapheme boundary.
    let mut at = from;
    while snapshot.logical_column(at, tab_width).is_err() {
        at = BytePos(at.0 - 1);
    }
    let end = snapshot.logical_column(body.end, tab_width).unwrap().0;
    end - snapshot.logical_column(at, tab_width).unwrap().0
}

fn limit(text: &str, line: usize, columns: usize, tab_width: usize) -> usize {
    Document::new(text)
        .snapshot()
        .horizontal_scroll_limit(LineIndex(line), columns, tab_width)
        .unwrap()
}

#[test]
fn short_lines_do_not_scroll() {
    assert_eq!(limit("", 0, 80, 4), 0);
    assert_eq!(limit("abc\n", 0, 80, 4), 0);
    assert_eq!(limit("abc\n", 1, 80, 4), 0);
    assert_eq!(limit(&"あ".repeat(40), 0, 80, 4), 0);
}

#[test]
fn ascii_and_fullwidth_lines_end_exactly_at_the_right_edge() {
    let ascii = "a".repeat(1000);
    assert_eq!(limit(&ascii, 0, 80, 4), 920);
    assert_eq!(tail_width(&ascii, 0, 920, 4), 80);
    let wide = "漢".repeat(1000);
    assert_eq!(limit(&wide, 0, 80, 4), 960);
    assert_eq!(tail_width(&wide, 0, 960, 4), 80);
    // Mixed, with CRLF line endings: the ending is not part of the line.
    let mixed = format!("短い行\r\n{}\r\n終", "aあ".repeat(500));
    let l = limit(&mixed, 1, 81, 4);
    assert!(tail_width(&mixed, 1, l, 4) <= 81);
    assert!(tail_width(&mixed, 1, l.saturating_sub(2), 4) > 81 - 3);
}

#[test]
fn tabs_combining_marks_emoji_and_zwj_never_hide_the_line_end() {
    let cases = [
        format!("{}end", "\tx".repeat(300)),
        format!("{}end", "e\u{301}".repeat(400)),
        format!("{}end", "😀👩\u{200d}💻".repeat(200)),
        format!("{}end", "ｶﾅ葛\u{e0100}".repeat(300)),
    ];
    for text in &cases {
        for columns in [1usize, 2, 7, 40, 120] {
            for tab_width in [1usize, 2, 4, 8] {
                let l = limit(text, 0, columns, tab_width);
                let w = tail_width(text, 0, l, tab_width);
                assert!(
                    w <= columns.max(tab_width).max(2),
                    "tail {w} > {columns} cols (tab {tab_width}) at {l} for {:?}",
                    &text[..12]
                );
                assert!(l > 0);
            }
        }
    }
}

#[test]
fn a_one_mebibyte_line_is_bounded_work() {
    let text = format!("{}末尾", "あいうえおABCDE".repeat(1024 * 1024 / 20));
    let started = std::time::Instant::now();
    let l = limit(&text, 0, 200, 4);
    let elapsed = started.elapsed();
    assert!(tail_width(&text, 0, l, 4) <= 200);
    // Only the last 3 × 200 scalars are scanned (generous bound for debug builds).
    assert!(elapsed.as_millis() < 200, "{elapsed:?}");
}

#[test]
fn invalid_arguments_are_rejected() {
    let snapshot = Document::new("abc").snapshot();
    assert_eq!(
        snapshot.horizontal_scroll_limit(LineIndex(0), 10, 0),
        Err(EditError::InvalidTabWidth)
    );
    assert_eq!(
        snapshot.horizontal_scroll_limit(LineIndex(5), 10, 4),
        Err(EditError::OutOfBounds)
    );
}
