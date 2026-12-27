// SPDX-License-Identifier: Apache-2.0
use momiji_core::{BytePos, Column, Document, EditError, LineIndex, ScalarPos, Utf16Pos};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[test]
fn encoding_positions_round_trip_and_reject_split_scalars() {
    let text = "ASCIIひらがなカタカナ漢字ｶﾅＡ１e\u{301}😀👩‍💻葛\u{e0100}\t\r\n\n終";
    let snapshot = Document::new(text).snapshot();
    let mut units = 0;
    for (scalar, (byte, character)) in text.char_indices().enumerate() {
        assert_eq!(
            snapshot.byte_to_scalar(BytePos(byte)),
            Ok(ScalarPos(scalar))
        );
        assert_eq!(
            snapshot.scalar_to_byte(ScalarPos(scalar)),
            Ok(BytePos(byte))
        );
        assert_eq!(snapshot.byte_to_utf16(BytePos(byte)), Ok(Utf16Pos(units)));
        assert_eq!(snapshot.utf16_to_byte(Utf16Pos(units)), Ok(BytePos(byte)));
        for interior in 1..character.len_utf8() {
            assert_eq!(
                snapshot.byte_to_utf16(BytePos(byte + interior)),
                Err(EditError::NotScalarBoundary)
            );
        }
        if character.len_utf16() == 2 {
            assert_eq!(
                snapshot.utf16_to_byte(Utf16Pos(units + 1)),
                Err(EditError::NotScalarBoundary)
            );
        }
        units += character.len_utf16();
    }
    assert_eq!(snapshot.utf16_len(), units);
    assert_eq!(
        snapshot.utf16_to_byte(Utf16Pos(units)),
        Ok(BytePos(text.len()))
    );
    assert_eq!(
        snapshot.utf16_to_byte(Utf16Pos(units + 1)),
        Err(EditError::OutOfBounds)
    );
    assert_eq!(
        snapshot.validate_position(BytePos(usize::MAX)),
        Err(EditError::OutOfBounds)
    );
}

#[test]
fn mixed_lines_and_logical_columns_are_independent() {
    let snapshot = Document::new("Aあ\tか\u{3099}👩‍💻Z\r\n\nｶ\r末尾").snapshot();
    assert_eq!(snapshot.line_count(), 4);
    assert_eq!(snapshot.line(LineIndex(0)).unwrap(), "Aあ\tか\u{3099}👩‍💻Z");
    assert_eq!(snapshot.line(LineIndex(1)).unwrap(), "");
    assert_eq!(snapshot.line(LineIndex(2)).unwrap(), "ｶ");
    let first = snapshot.line_range(LineIndex(0), false).unwrap();
    let whole = snapshot.line_selection(LineIndex(0)).unwrap().range();
    assert_eq!(snapshot.text(first.end..whole.end).unwrap(), "\r\n");
    assert_eq!(
        snapshot.validate_position(BytePos(first.end.0 + 1)),
        Err(EditError::SplitCrLf)
    );
    assert_eq!(snapshot.logical_column(first.end, 4), Ok(Column(9)));
    assert_eq!(
        snapshot.logical_column(first.end, 0),
        Err(EditError::InvalidTabWidth)
    );
    assert_eq!(
        snapshot.logical_column(BytePos("Aあ\tか".len()), 4),
        Err(EditError::NotGraphemeBoundary)
    );
    assert_eq!(snapshot.line(LineIndex(4)), Err(EditError::OutOfBounds));
    assert_eq!(Document::new("").snapshot().line_count(), 1);
    let empty = Document::new("").snapshot();
    assert_eq!(empty.next_grapheme(BytePos(0)), Ok(None));
    assert_eq!(empty.previous_grapheme(BytePos(0)), Ok(None));
    assert_eq!(
        Document::new("A\r").snapshot().line(LineIndex(1)).unwrap(),
        ""
    );
    assert_eq!(
        Document::new("A\r\n")
            .snapshot()
            .line(LineIndex(1))
            .unwrap(),
        ""
    );
}

#[test]
fn rope_chunk_seams_follow_unicode_grapheme_boundaries() {
    for prelude in [700, 951, 975, 983, 995, 1001, 1022, 1023] {
        let text = format!(
            "{}👩{}\u{200d}💻🇯🇵🇨🇦{}葛\u{e0100}\r\n末",
            "x".repeat(prelude),
            "\u{308}".repeat(560),
            "🇦".repeat(800)
        );
        let snapshot = Document::new(&text).snapshot();
        assert!(snapshot.chunks().count() > 2);
        let expected: Vec<_> = text
            .grapheme_indices(true)
            .map(|(position, _)| BytePos(position))
            .chain(std::iter::once(BytePos(text.len())))
            .collect();
        for pair in expected.windows(2) {
            assert_eq!(
                snapshot.next_grapheme(pair[0]),
                Ok(Some(pair[1])),
                "prelude {prelude} boundary {}",
                pair[0].0
            );
            assert_eq!(
                snapshot.previous_grapheme(pair[1]),
                Ok(Some(pair[0])),
                "prelude {prelude} boundary {}",
                pair[1].0
            );
        }
        let line = snapshot.line(LineIndex(0)).unwrap();
        let column = line.graphemes(true).map(UnicodeWidthStr::width).sum();
        assert_eq!(
            snapshot.logical_column(BytePos(line.len()), 4),
            Ok(Column(column))
        );
    }
}

#[test]
fn long_line_range_access_does_not_materialize_the_whole_text() {
    let text = format!("始{}末", "😀".repeat(65_536));
    let snapshot = Document::new(&text).snapshot();
    let end = BytePos(text.len());
    assert_eq!(snapshot.line_count(), 1);
    assert_eq!(
        snapshot.text(BytePos(end.0 - "末".len())..end).unwrap(),
        "末"
    );
    let middle = BytePos("始".len() + "😀".len() * 32_768);
    assert_eq!(snapshot.byte_to_utf16(middle), Ok(Utf16Pos(1 + 2 * 32_768)));
    assert_eq!(
        snapshot.previous_grapheme(end),
        Ok(Some(BytePos(end.0 - 3)))
    );
}
