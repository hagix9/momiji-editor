use momiji_core::BytePos;
use momiji_storage::{
    CodecError, DecodedText, DetectionReason, Encoding, LineEnding, LineEndings, TextEdit, detect,
    encode,
};

fn edit(range: std::ops::Range<usize>, replacement: &str) -> TextEdit<'_> {
    TextEdit {
        range: BytePos(range.start)..BytePos(range.end),
        replacement,
    }
}

fn open(bytes: &[u8], encoding: Encoding) -> DecodedText {
    DecodedText::decode(bytes, Some(encoding))
}

#[test]
fn utf8_and_utf16_bom_and_mixed_line_endings_are_preserved() {
    let text = "前😀後\r\n次\n最終\r";
    for (encoding, bom) in [
        (Encoding::Utf8, false),
        (Encoding::Utf8Bom, true),
        (Encoding::Utf16Le, false),
        (Encoding::Utf16Le, true),
        (Encoding::Utf16Be, false),
        (Encoding::Utf16Be, true),
    ] {
        let original = encode(text, encoding, bom, None).unwrap();
        let loaded = open(&original, encoding);
        assert_eq!(loaded.text(), text);
        assert_eq!(loaded.has_bom(), bom);
        assert_eq!(
            loaded.line_endings(),
            LineEndings {
                crlf: 1,
                lf: 1,
                cr: 1
            }
        );
        assert!(loaded.line_endings().is_mixed());
        assert_eq!(loaded.apply(&[]).unwrap(), original);

        let emoji = text.find('😀').unwrap();
        let changed = loaded
            .apply(&[edit(emoji..emoji + '😀'.len_utf8(), "東京")])
            .unwrap();
        assert_eq!(
            changed,
            encode("前東京後\r\n次\n最終\r", encoding, bom, None).unwrap()
        );
    }
}

#[test]
fn shift_jis_and_windows_code_page_have_distinct_mappings() {
    let wave_dash = [0x81, 0x60];
    let extension = [0xed, 0x40];
    assert_eq!(open(&wave_dash, Encoding::ShiftJis).text(), "〜");
    assert_eq!(open(&wave_dash, Encoding::Cp932).text(), "～");
    assert!(open(&extension, Encoding::ShiftJis).is_read_only());
    assert_eq!(open(&extension, Encoding::Cp932).text(), "纊");
    assert_eq!(
        encode("〜", Encoding::ShiftJis, false, None).unwrap(),
        wave_dash
    );
    assert_eq!(
        encode("～", Encoding::Cp932, false, None).unwrap(),
        wave_dash
    );
    assert_eq!(
        encode("\u{e757}", Encoding::Cp932, false, None).unwrap(),
        [0xf9, 0xfc]
    );
    assert_eq!(open(&[0xf9, 0xfc], Encoding::Cp932).text(), "\u{e757}");
    assert!(matches!(
        encode("～", Encoding::ShiftJis, false, None),
        Err(CodecError::Unrepresentable { byte: 0, .. })
    ));
}

#[test]
fn cp932_noncanonical_duplicates_survive_two_edits_and_undo_snapshot() {
    let original = b"A\xed\x40\r\n\xfa\x5cZ\r";
    let loaded = open(original, Encoding::Cp932);
    assert_eq!(loaded.text(), "A纊\r\n纊Z\r");
    let first = loaded.track();
    let mut current = first.clone();
    current.edit(&[edit(0..1, "B")]).unwrap();
    let second = current.clone();
    current.edit(&[edit(9..10, "X")]).unwrap();
    assert_eq!(
        current.bytes_for_save().unwrap(),
        b"B\xed\x40\r\n\xfa\x5cX\r"
    );
    assert_eq!(
        second.bytes_for_save().unwrap(),
        b"B\xed\x40\r\n\xfa\x5cZ\r"
    );
    assert_eq!(first.bytes_for_save().unwrap(), original);
}

#[test]
fn iso_2022_jp_reconnects_original_shifted_slices() {
    let original = b"P\x1b$@F|K\\8l\x1b(B\r\nQ\x1b(B";
    let loaded = open(original, Encoding::Iso2022Jp);
    assert_eq!(loaded.text(), "P日本語\r\nQ");
    assert_eq!(loaded.apply(&[]).unwrap(), original);

    let edited = loaded.apply(&[edit(4..7, "/")]).unwrap();
    assert_eq!(open(&edited, Encoding::Iso2022Jp).text(), "P日/語\r\nQ");
    assert!(edited.starts_with(b"P\x1b$@F|"));
    assert!(edited.ends_with(b"8l\x1b(B\r\nQ\x1b(B"));
    assert_eq!(
        open(
            &encode("前¥‾ｶ末", Encoding::Iso2022Jp, false, None).unwrap(),
            Encoding::Iso2022Jp
        )
        .text(),
        "前¥‾ｶ末"
    );
}

#[test]
fn state_and_source_range_lookup_crosses_sparse_checkpoints() {
    let text = "日本".repeat(1600) + "\r\n末";
    for encoding in [
        Encoding::Iso2022Jp,
        Encoding::EucJp,
        Encoding::Utf16Le,
        Encoding::ShiftJis,
    ] {
        let bytes = encode(&text, encoding, false, None).unwrap();
        let loaded = open(&bytes, encoding);
        let edited = loaded
            .apply(&[edit(3012..3015, "a"), edit(9602..9605, "b")])
            .unwrap();
        let mut expected = text.clone();
        expected.replace_range(9602..9605, "b");
        expected.replace_range(3012..3015, "a");
        assert_eq!(open(&edited, encoding).text(), expected);
    }
}

#[test]
fn explicit_conversion_supports_ascii_and_euc_jis0212() {
    assert_eq!(
        encode(
            "A\r\nB\nC\r",
            Encoding::Ascii,
            false,
            Some(LineEnding::CrLf)
        )
        .unwrap(),
        b"A\r\nB\r\nC\r\n"
    );
    let raw = b"\xa4\xa2\x8e\xb6\x8f\xb0\xa1";
    let loaded = open(raw, Encoding::EucJp);
    assert_eq!(loaded.text(), "あｶ丂");
    assert_eq!(
        encode(&loaded.text(), Encoding::EucJp, false, None).unwrap(),
        raw
    );
}

#[test]
fn ambiguous_encodings_require_confirmation_and_show_evidence() {
    assert_eq!(detect(b"abc\n").reason, DetectionReason::CompatibleAscii);
    assert!(!DecodedText::decode(&b"abc\n"[..], None).is_read_only());
    let ambiguous = DecodedText::decode(&[0x81, 0x60][..], None);
    assert!(
        ambiguous
            .detection()
            .candidates
            .contains(&Encoding::ShiftJis)
    );
    assert!(ambiguous.detection().candidates.contains(&Encoding::Cp932));
    assert!(ambiguous.is_read_only());
    assert_eq!(
        ambiguous.track().edit(&[edit(0..0, "x")]),
        Err(CodecError::EncodingNeedsSelection)
    );
    assert_eq!(detect(b"a\0b\0").suggested, Encoding::Utf16Le);
    assert_eq!(detect(b"\0a\0b").suggested, Encoding::Utf16Be);
    assert_eq!(
        detect(b"\x1b$B8l\x1b(B").reason,
        DetectionReason::EscapeSequence
    );
}

#[test]
fn invalid_payloads_remain_byte_exact_and_cannot_be_edited() {
    let invalid: &[(Encoding, &[u8], usize)] = &[
        (Encoding::Utf8Bom, b"\xef\xbb\xbfA\xffZ", 4),
        (Encoding::Utf16Le, &[0xff, 0xfe, 0, 0xd8, 0x41], 2),
        (Encoding::Ascii, &[0x41, 0x88], 1),
        (Encoding::Cp932, &[0x81, 0x30], 0),
        (Encoding::EucJp, &[0x8f, 0xa1], 0),
        (Encoding::Iso2022Jp, b"\x1b$B8\x1b(B", 3),
    ];
    for &(encoding, raw, at) in invalid {
        let loaded = open(raw, encoding);
        assert!(loaded.is_read_only());
        assert_eq!(loaded.first_invalid_byte(), Some(at));
        assert_eq!(loaded.original_bytes(), raw);
        assert_eq!(loaded.track().bytes_for_save().unwrap(), raw);
        assert!(matches!(
            loaded.track().edit(&[edit(0..0, "x")]),
            Err(CodecError::InvalidSource { byte, .. }) if byte == at
        ));
    }
}

#[test]
fn invalid_boundaries_and_overlap_leave_provenance_intact() {
    let raw = "前\r\n後".as_bytes();
    let mut tracker = open(raw, Encoding::Utf8).track();
    for invalid in [edit(1..3, "x"), edit(4..4, "x"), edit(100..100, "x")] {
        assert!(matches!(
            tracker.edit(&[invalid]),
            Err(CodecError::InvalidRange(_))
        ));
    }
    assert_eq!(
        tracker.edit(&[edit(0..3, "x"), edit(0..0, "y")]),
        Err(CodecError::OverlappingEdits)
    );
    assert_eq!(tracker.bytes_for_save().unwrap(), raw);
    tracker.edit(&[edit(0..3, "X"), edit(5..8, "Y")]).unwrap();
    assert_eq!(tracker.bytes_for_save().unwrap(), b"X\r\nY");
}

#[test]
fn unrepresentable_edit_is_detected_at_save_in_current_text_coordinates() {
    let mut tracker = open(b"A\rB", Encoding::Ascii).track();
    tracker.edit(&[edit(0..0, "Z"), edit(2..3, "😀")]).unwrap();
    assert_eq!(tracker.byte_len(), 7);
    assert_eq!(
        tracker.bytes_for_save(),
        Err(CodecError::Unrepresentable {
            encoding: Encoding::Ascii,
            character: '😀',
            byte: 3
        }),
    );
}

#[test]
fn deterministic_malformed_byte_corpus_round_trips_original() {
    let mut state = 0x9cd1_7ab8_u32;
    for length in 0..=80 {
        let raw: Vec<_> = (0..length)
            .map(|_| {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                (state >> 24) as u8
            })
            .collect();
        for encoding in [
            Encoding::Utf8,
            Encoding::Utf8Bom,
            Encoding::Utf16Le,
            Encoding::Utf16Be,
            Encoding::Ascii,
            Encoding::ShiftJis,
            Encoding::Cp932,
            Encoding::EucJp,
            Encoding::Iso2022Jp,
        ] {
            assert_eq!(open(&raw, encoding).track().bytes_for_save().unwrap(), raw);
        }
    }
}
