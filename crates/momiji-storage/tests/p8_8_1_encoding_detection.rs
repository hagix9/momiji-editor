//! Phase 8-8-1 Stage B (DEF-2): automatic encoding detection must not make a
//! valid Japanese UTF-8 document read-only merely because its byte length is
//! even (and the bytes therefore also decode as BOM-less UTF-16), while every
//! genuinely ambiguous or invalid input keeps failing closed.

use momiji_storage::{DecodedText, DetectionReason, Encoding, LineEndings, detect, encode};

fn auto(bytes: &[u8]) -> DecodedText {
    DecodedText::decode(bytes, None)
}

/// A valid UTF-8 document that only UTF-8 (and BOM-less UTF-16) accept.
fn assert_editable_utf8(text: &str) {
    let bytes = text.as_bytes();
    let decoded = auto(bytes);
    assert_eq!(decoded.encoding(), Encoding::Utf8, "{text:?}");
    assert!(!decoded.is_read_only(), "{text:?} ({} bytes)", bytes.len());
    assert_eq!(decoded.text(), text);
    assert_eq!(
        decoded.detection().candidates.first(),
        Some(&Encoding::Utf8)
    );
}

#[test]
fn even_and_odd_length_japanese_utf8_is_editable() {
    for text in [
        "日本語\n",           // 10 bytes, also valid UTF-16LE/BE (the reported case)
        "日本語のテキスト\n", // 25 bytes
        "日本語",             // 9 bytes
        "テスト文書です。\r\n",
        "漢字かなカナ\r",
        "😀\n",
        "😀が\n",
        "か\u{3099}゛\n", // decomposed が + combining mark, 10 bytes
        "全角　スペース\n",
        "①②③～∥－￠", // CP932-specific characters as UTF-8
    ] {
        assert_editable_utf8(text);
    }
}

#[test]
fn utf16_alternatives_stay_listed_for_explicit_reinterpretation() {
    // Demoted, not removed: the user can still reopen the bytes as UTF-16.
    let detection = detect("日本語\n".as_bytes());
    assert_eq!(detection.suggested, Encoding::Utf8);
    assert_eq!(detection.reason, DetectionReason::Utf8Structure);
    assert!(detection.candidates.contains(&Encoding::Utf16Le));
    assert!(detection.candidates.contains(&Encoding::Utf16Be));
    // Explicit selection decodes the same bytes as UTF-16.
    let reopened = DecodedText::decode("日本語\n".as_bytes(), Some(Encoding::Utf16Le));
    assert_eq!(reopened.encoding(), Encoding::Utf16Le);
    assert_ne!(reopened.text(), "日本語\n");
}

#[test]
fn large_even_length_japanese_utf8_is_editable() {
    // 1,000,000 bytes: even, and also strictly valid BOM-less UTF-16.
    let text = "日本語\n".repeat(100_000);
    assert!(text.len().is_multiple_of(2));
    assert!(
        detect(text.as_bytes())
            .candidates
            .contains(&Encoding::Utf16Le)
    );
    assert_editable_utf8(&text);
}

#[test]
fn utf8_that_is_also_valid_shift_jis_still_requires_a_choice() {
    // "ア" is E3 82 A2: valid UTF-8 and valid Shift_JIS/CP932 (E382 + half-width A2).
    // "日本" (E6 97 A5 E6 9C AC) and decomposed "が" are also valid Shift_JIS.
    for text in ["ア", "アア", "アア\n", "日本", "か\u{3099}"] {
        let decoded = auto(text.as_bytes());
        assert!(decoded.is_read_only(), "{text:?}");
        let candidates = &decoded.detection().candidates;
        assert!(candidates.contains(&Encoding::Utf8), "{text:?}");
        assert!(candidates.contains(&Encoding::ShiftJis), "{text:?}");
    }
}

#[test]
fn utf8_with_nul_bytes_is_not_promoted() {
    // NUL bytes are what real BOM-less UTF-16 text has; keep the old behaviour.
    for bytes in [&b"a\0b\0"[..], "日\0本\0".as_bytes()] {
        let decoded = auto(bytes);
        assert!(decoded.is_read_only(), "{bytes:?}");
        assert_ne!(decoded.detection().reason, DetectionReason::Utf8Structure);
    }
}

#[test]
fn bom_less_utf16_text_is_still_detected() {
    for (encoding, expected) in [
        (Encoding::Utf16Le, "abc 日本語\n"),
        (Encoding::Utf16Be, "abc 日本語\n"),
    ] {
        let bytes = encode(expected, encoding, false, None).unwrap();
        let detection = detect(&bytes);
        assert_eq!(detection.suggested, encoding);
        assert_eq!(detection.reason, DetectionReason::Utf16BytePattern);
    }
}

#[test]
fn boms_win_and_round_trip() {
    for (encoding, bom) in [
        (Encoding::Utf8Bom, true),
        (Encoding::Utf16Le, true),
        (Encoding::Utf16Be, true),
    ] {
        let bytes = encode("日本語\n", encoding, bom, None).unwrap();
        let decoded = auto(&bytes);
        assert_eq!(decoded.detection().reason, DetectionReason::ByteOrderMark);
        assert!(!decoded.is_read_only());
        assert_eq!(decoded.text(), "日本語\n");
        assert!(decoded.has_bom());
    }
}

#[test]
fn ascii_empty_and_legacy_encodings_are_unchanged() {
    for text in ["", "ab", "abc\n", "abcd\r\n"] {
        let decoded = auto(text.as_bytes());
        assert!(!decoded.is_read_only(), "{text:?}");
        assert_eq!(decoded.detection().reason, DetectionReason::CompatibleAscii);
    }
    let jis = encode("日本語\n", Encoding::Iso2022Jp, false, None).unwrap();
    assert_eq!(detect(&jis).reason, DetectionReason::EscapeSequence);
    // Legacy multi-byte encodings keep their candidates; Shift_JIS and CP932
    // accept the same bytes, so the user still chooses.
    for encoding in [Encoding::ShiftJis, Encoding::Cp932, Encoding::EucJp] {
        let bytes = encode("日本語のテキスト\r\n", encoding, false, None).unwrap();
        let detection = detect(&bytes);
        assert!(detection.candidates.contains(&encoding), "{encoding:?}");
        assert_ne!(detection.reason, DetectionReason::Utf8Structure);
        let explicit = DecodedText::decode(bytes.clone(), Some(encoding));
        assert!(!explicit.is_read_only(), "{encoding:?}");
        assert_eq!(explicit.text(), "日本語のテキスト\r\n");
    }
}

#[test]
fn invalid_truncated_and_binary_input_fail_closed() {
    let truncated = &"日本".as_bytes()[..5];
    let cases: [&[u8]; 4] = [
        truncated,
        b"\xff\x41\xfe",
        b"\x00\x01\x02\x03\x80\x81\xfe",
        b"abc\xc3",
    ];
    for bytes in cases {
        let decoded = auto(bytes);
        assert!(
            decoded.is_read_only() || decoded.encoding() != Encoding::Utf8,
            "{bytes:?} must not open as editable UTF-8"
        );
        assert_ne!(decoded.detection().reason, DetectionReason::Utf8Structure);
    }
}

#[test]
fn line_endings_are_preserved_on_promoted_utf8() {
    let text = "一\r\n二\n三\r四";
    let decoded = auto(text.as_bytes());
    assert!(!decoded.is_read_only());
    assert_eq!(
        decoded.line_endings(),
        LineEndings {
            lf: 1,
            crlf: 1,
            cr: 1
        }
    );
}
