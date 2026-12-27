//! Phase 8-8-2 Stage F: Shift_JIS / CP932 detection.
//!
//! - only one of them reads the bytes: that one, editable;
//! - both read the whole document identically: the preferred one (default CP932), editable;
//! - both read it but some character differs: the user chooses (read-only);
//! - invalid bytes, or a remaining UTF-8 / EUC-JP / strict BOM-less UTF-16 reading:
//!   nothing is decided (fail closed; IA-01). Ordinary documents of a few hundred bytes
//!   or more are almost never valid UTF-16 too; short even-length ones often are, so
//!   the tests use odd-length variants for the decided cases and check the even ones
//!   separately.
//!
//! The process-wide preference is never changed in this binary (see
//! `p8_8_2_legacy_preference.rs` in momiji-app); `detect_with_preference` is pure.

use momiji_storage::{
    DecodedText, DetectionReason, Encoding, detect, detect_with_preference, encode,
};

fn sjis(text: &str) -> Vec<u8> {
    encode(text, Encoding::ShiftJis, false, None).unwrap()
}

fn cp932(text: &str) -> Vec<u8> {
    encode(text, Encoding::Cp932, false, None).unwrap()
}

/// The same text made odd in length (one ASCII byte appended when needed), so that no
/// UTF-16 reading remains.
fn odd(text: &str) -> String {
    if sjis(text).len().is_multiple_of(2) {
        format!("{text}a")
    } else {
        text.to_owned()
    }
}

fn utf16_reads(bytes: &[u8]) -> bool {
    detect(bytes)
        .candidates
        .iter()
        .any(|c| matches!(c, Encoding::Utf16Le | Encoding::Utf16Be))
}

/// Level-1 kanji in JIS order: varied lead and trail bytes, as in ordinary text.
fn varied_kanji() -> String {
    let mut out = String::new();
    for lead in 0x88u8..=0x98 {
        for trail in (0x40u8..=0x7e).chain(0x80..=0xfc) {
            let decoded = DecodedText::decode(vec![lead, trail], Some(Encoding::ShiftJis));
            if !decoded.is_read_only() {
                out.push_str(&decoded.text());
            }
        }
    }
    out
}

const COMMON: &str = "日本語のテキスト、カタカナ。\r\n半角ｶﾅ abc 123\n二行目\r三行目";

#[test]
fn common_characters_follow_the_preference_and_are_editable() {
    for text in [
        COMMON,
        "日本語\n",     // 7 bytes
        "日本語の\r\n", // 10 bytes: even, also strictly valid BOM-less UTF-16
        "日本語のテキスト\n",
        "漢字かなカナ\r\n",
        "全角　空白と記号「」『』【】※\n",
    ] {
        let text = &odd(text);
        let bytes = sjis(text);
        assert!(!utf16_reads(&bytes), "{text:?}");
        assert_eq!(bytes, cp932(text), "{text:?}: same bytes in both");
        let d = detect_with_preference(&bytes, Encoding::Cp932);
        assert_eq!(d.suggested, Encoding::Cp932, "{text:?}");
        assert_eq!(
            d.reason,
            DetectionReason::LegacyJapaneseEquivalent,
            "{text:?}"
        );
        assert!(d.candidates.contains(&Encoding::ShiftJis));
        let d = detect_with_preference(&bytes, Encoding::ShiftJis);
        assert_eq!(d.suggested, Encoding::ShiftJis, "{text:?}");
        assert_eq!(d.reason, DetectionReason::LegacyJapaneseEquivalent);
        assert!(d.candidates.contains(&Encoding::Cp932));
        // Other values fall back to the default.
        assert_eq!(
            detect_with_preference(&bytes, Encoding::Utf8).suggested,
            Encoding::Cp932
        );
        // The whole-document decode (default preference) is editable and exact.
        let decoded = DecodedText::decode(bytes.clone(), None);
        assert_eq!(decoded.encoding(), Encoding::Cp932, "{text:?}");
        assert!(!decoded.is_read_only(), "{text:?}");
        assert_eq!(decoded.text(), text.as_str());
    }
}

#[test]
fn plain_detect_is_unchanged_for_sample_based_callers() {
    // Grep and the large-file view judge a leading sample with `detect`; it keeps the
    // previous rule (no equality decision on a sample).
    let d = detect(&sjis(COMMON));
    assert_eq!(d.reason, DetectionReason::StrictDecoding);
    assert!(d.candidates.len() > 1);
}

#[test]
fn only_cp932_valid_opens_as_cp932() {
    // NEC special characters and IBM extensions exist only in CP932.
    for text in ["①②③ 丸数字\n", "髙橋さん\r\n", "№ ㈱ ∵ ≒\n", "ⅰⅱⅲ\r\n"]
    {
        let text = &if cp932(text).len().is_multiple_of(2) {
            format!("{text}a")
        } else {
            text.to_owned()
        };
        let bytes = cp932(text);
        let d = detect_with_preference(&bytes, Encoding::ShiftJis);
        assert_eq!(d.suggested, Encoding::Cp932, "{text:?}");
        assert_eq!(
            d.reason,
            DetectionReason::LegacyJapaneseStructure,
            "{text:?}"
        );
        let decoded = DecodedText::decode(bytes, None);
        assert_eq!(decoded.encoding(), Encoding::Cp932);
        assert!(!decoded.is_read_only(), "{text:?}");
        assert_eq!(decoded.text(), text.as_str());
    }
}

#[test]
fn characters_read_differently_still_ask_the_user() {
    // 0x8160 is U+301C in Shift_JIS but U+FF5E in CP932, and so on.
    for text in ["波〜ダッシュ\n", "‖", "−１", "¢と£", "¬"] {
        let Ok(bytes) = encode(text, Encoding::ShiftJis, false, None) else {
            continue;
        };
        let as_sjis = DecodedText::decode(bytes.clone(), Some(Encoding::ShiftJis));
        let as_cp932 = DecodedText::decode(bytes.clone(), Some(Encoding::Cp932));
        if as_sjis.text() == as_cp932.text() {
            continue; // this table maps the character the same way in both
        }
        let d = detect_with_preference(&bytes, Encoding::Cp932);
        assert_eq!(d.reason, DetectionReason::StrictDecoding, "{text:?}");
        let decoded = DecodedText::decode(bytes, None);
        assert!(decoded.is_read_only(), "{text:?} must ask the user");
    }
    // At least the wave dash differs in this implementation.
    let wave = sjis("〜");
    assert_ne!(
        DecodedText::decode(wave.clone(), Some(Encoding::ShiftJis)).text(),
        DecodedText::decode(wave, Some(Encoding::Cp932)).text()
    );
}

#[test]
fn a_difference_at_the_very_end_is_found_over_the_whole_document() {
    // Equality is judged over the whole input, never over a leading sample.
    let mut bytes = sjis(&"共通の文字だけの行です。\r\n".repeat(20_000));
    bytes.extend(sjis("最後に〜"));
    assert!(bytes.len() > 500_000);
    let d = detect_with_preference(&bytes, Encoding::Cp932);
    assert_eq!(d.reason, DetectionReason::StrictDecoding);
    assert!(DecodedText::decode(bytes, None).is_read_only());
}

#[test]
fn utf8_and_euc_jp_readings_keep_the_choice_open() {
    // "é" in UTF-8 is also halfwidth "ﾃｩ" in Shift_JIS / CP932.
    let both_utf8 = "é".repeat(8).into_bytes();
    let d = detect_with_preference(&both_utf8, Encoding::Cp932);
    assert!(d.candidates.contains(&Encoding::Utf8));
    assert_ne!(d.reason, DetectionReason::LegacyJapaneseEquivalent);
    assert_ne!(d.reason, DetectionReason::LegacyJapaneseStructure);
    // "亜" in EUC-JP (B0 A1) is also halfwidth "ｰ｡" in Shift_JIS / CP932.
    let both_euc = encode("亜亜亜", Encoding::EucJp, false, None).unwrap();
    let d = detect_with_preference(&both_euc, Encoding::Cp932);
    assert!(d.candidates.contains(&Encoding::EucJp), "{d:?}");
    assert_ne!(d.reason, DetectionReason::LegacyJapaneseEquivalent);
    assert_ne!(d.reason, DetectionReason::LegacyJapaneseStructure);
    assert!(DecodedText::decode(both_euc, None).is_read_only());
}

#[test]
fn invalid_truncated_nul_and_utf16_inputs_keep_their_protection() {
    let mut stray = sjis("日本語");
    stray.extend([0x88, 0x20]); // lead byte with an invalid trail byte in both
    stray.extend(sjis("続き"));
    let mut truncated = sjis("日本語");
    truncated.push(0x88); // lead byte without its trail byte
    let mut with_nul = sjis("日本語");
    with_nul.extend([0, 0]);
    let utf16 = encode("日本語 text\n", Encoding::Utf16Le, false, None).unwrap();
    for bytes in [stray, truncated, with_nul, utf16] {
        assert!(
            DecodedText::decode(bytes.clone(), None).is_read_only(),
            "{bytes:02x?}"
        );
        let d = detect_with_preference(&bytes, Encoding::Cp932);
        assert_ne!(
            d.reason,
            DetectionReason::LegacyJapaneseEquivalent,
            "{bytes:02x?}"
        );
        assert_ne!(
            d.reason,
            DetectionReason::LegacyJapaneseStructure,
            "{bytes:02x?}"
        );
    }
}

#[test]
fn ascii_empty_bom_and_explicit_choices_are_untouched() {
    for bytes in [&b""[..], b"plain ascii\r\n", b"\xef\xbb\xbfBOM"] {
        assert_eq!(
            detect_with_preference(bytes, Encoding::ShiftJis),
            detect(bytes)
        );
    }
    // An explicit encoding always wins.
    let bytes = sjis(COMMON);
    let explicit = DecodedText::decode(bytes.clone(), Some(Encoding::ShiftJis));
    assert_eq!(explicit.encoding(), Encoding::ShiftJis);
    let explicit = DecodedText::decode(bytes, Some(Encoding::EucJp));
    assert_eq!(explicit.encoding(), Encoding::EucJp);
}

#[test]
fn line_endings_are_kept() {
    for text in [
        "一行目\n二行目\n",
        "一行目\r\n二行目\r\n",
        "一行目\r二行目\r",
        "混在\r\n\n\r",
    ] {
        let text = &odd(text);
        let decoded = DecodedText::decode(sjis(text), None);
        assert!(!decoded.is_read_only());
        assert_eq!(decoded.text(), text.as_str());
    }
}

#[test]
fn a_large_document_is_judged_in_full() {
    // 8 MiB here (debug build); 64 MiB is measured with the release build in the GUI
    // harness and the performance record.
    // Ordinary varied text, even length: no UTF-16 reading remains, so it is decided.
    let kanji = varied_kanji();
    let mut text = String::new();
    let mut chars = kanji.chars().cycle();
    while text.len() < 12 * 1024 * 1024 {
        text.extend(chars.by_ref().take(30));
        text.push_str("、ABC 123。\r\n");
    }
    let mut bytes = sjis(&text);
    if bytes.len() % 2 == 1 {
        bytes.push(b'\n');
    }
    assert!(!utf16_reads(&bytes));
    let started = std::time::Instant::now();
    let decoded = DecodedText::decode(bytes, None);
    assert_eq!(decoded.encoding(), Encoding::Cp932);
    assert!(!decoded.is_read_only());
    eprintln!("8 MiB legacy decode: {:?}", started.elapsed());
}

#[test]
fn even_length_without_a_line_break_still_asks_when_utf16_reads_it() {
    // Pure CJK BOM-less UTF-16 has no NUL and no CR/LF byte either; without a line
    // break the UTF-16 reading is not ruled out, so the user keeps choosing.
    let mut checked = 0;
    for text in ["日本語のテキスト", "あ", "漢字"] {
        let bytes = sjis(text);
        assert_eq!(bytes.len() % 2, 0);
        let d = detect_with_preference(&bytes, Encoding::Cp932);
        if d.candidates
            .iter()
            .any(|c| matches!(c, Encoding::Utf16Le | Encoding::Utf16Be))
        {
            checked += 1;
            assert_eq!(d.reason, DetectionReason::StrictDecoding, "{text:?}");
            assert!(DecodedText::decode(bytes, None).is_read_only(), "{text:?}");
        }
    }
    assert!(checked > 0);
    // Odd length (no UTF-16 reading) is decided without a line break.
    let bytes = sjis("日本語のテキストa");
    assert_eq!(bytes.len() % 2, 1);
    let decoded = DecodedText::decode(bytes, None);
    assert!(!decoded.is_read_only());
    assert_eq!(decoded.encoding(), Encoding::Cp932);
}

#[test]
fn utf16_text_with_a_0a_or_0d_byte_stays_ambiguous() {
    // Review cycle 2 MEDIUM-A: "上" is U+4E0A and "不" U+4E0D, so a NUL-free UTF-16 text
    // can contain LF/CR bytes; such a document must keep asking.
    for text in ["上語", "上不", "不上下"] {
        for (encoding, bom) in [(Encoding::Utf16Be, false), (Encoding::Utf16Le, false)] {
            let bytes = encode(text, encoding, bom, None).unwrap();
            assert!(!bytes.contains(&0));
            // The new rule must not decide these (an all-ASCII byte sequence such as
            // `4E 0A 4E 0D` is read as ASCII by the existing rules, unchanged here).
            let d = detect_with_preference(&bytes, Encoding::Cp932);
            assert!(
                !matches!(
                    d.reason,
                    DetectionReason::LegacyJapaneseEquivalent
                        | DetectionReason::LegacyJapaneseStructure
                ),
                "{text:?} {encoding:?} decided as {:?} ({:?})",
                d.suggested,
                d.reason
            );
            assert_eq!(d.reason, detect(&bytes).reason, "{text:?} {encoding:?}");
        }
    }
    // The exact case from the review: 4E 0A 8A 9E.
    let bytes = vec![0x4e, 0x0a, 0x8a, 0x9e];
    let d = detect_with_preference(&bytes, Encoding::Cp932);
    assert_eq!(d.reason, DetectionReason::StrictDecoding, "{d:?}");
    assert!(DecodedText::decode(bytes, None).is_read_only());
}

#[test]
fn an_undecided_copy_suggests_the_same_encoding_as_a_decided_one() {
    // Even length, no line break: UTF-16 stays possible, the user is asked. The
    // suggestion still follows the preference, like the odd-length copy that is decided.
    let text = "あいうえお".repeat(40);
    let even = sjis(&text);
    let odd = sjis(&format!("{text} "));
    let d_even = detect_with_preference(&even, Encoding::Cp932);
    let d_odd = detect_with_preference(&odd, Encoding::Cp932);
    assert_eq!(d_even.reason, DetectionReason::StrictDecoding);
    assert_eq!(d_odd.reason, DetectionReason::LegacyJapaneseEquivalent);
    assert_eq!(d_even.suggested, Encoding::Cp932);
    assert_eq!(d_odd.suggested, Encoding::Cp932);
    assert!(DecodedText::decode(even, None).is_read_only());
    assert_eq!(
        detect_with_preference(&sjis(&text), Encoding::ShiftJis).suggested,
        Encoding::ShiftJis
    );
}

#[test]
fn ia01_utf16_counterexamples_with_symbols_stay_ambiguous() {
    // Independent audit IA-01: NUL-free BOM-less UTF-16 text mixing symbols (arrows,
    // geometric shapes), Cyrillic or private-use characters with CJK can also be read
    // strictly as Shift_JIS and CP932. Such input must not be decided.
    let cases: [(&str, Encoding); 6] = [
        ("→丹丼ご丰", Encoding::Utf16Be),
        ("○且", Encoding::Utf16Be),
        ("○且", Encoding::Utf16Le),
        ("丢そЖ丝が", Encoding::Utf16Be),
        ("丢そЖ丝が", Encoding::Utf16Le),
        ("→为严", Encoding::Utf16Be),
    ];
    let mut both_legacy = 0;
    for (text, encoding) in cases {
        let bytes = encode(text, encoding, false, None).unwrap();
        assert!(!bytes.contains(&0), "{text:?}");
        let sjis_ok = !DecodedText::decode(bytes.clone(), Some(Encoding::ShiftJis)).is_read_only();
        let cp932_ok = !DecodedText::decode(bytes.clone(), Some(Encoding::Cp932)).is_read_only();
        // All-ASCII bytes (for example `4E 22 30 5D 04 16 …`) are read as ASCII by the
        // existing rules, unchanged here; the others are the ambiguous case.
        if sjis_ok && cp932_ok && detect(&bytes).reason == DetectionReason::StrictDecoding {
            both_legacy += 1;
            assert!(
                DecodedText::decode(bytes.clone(), None).is_read_only(),
                "{text:?} {encoding:?}"
            );
        }
        let d = detect_with_preference(&bytes, Encoding::Cp932);
        assert!(
            !matches!(
                d.reason,
                DetectionReason::LegacyJapaneseEquivalent
                    | DetectionReason::LegacyJapaneseStructure
            ),
            "{text:?} {encoding:?} decided as {:?}",
            d.suggested
        );
        assert_eq!(d.reason, detect(&bytes).reason, "{text:?} {encoding:?}");
    }
    assert!(
        both_legacy >= 3,
        "the counterexamples must really be ambiguous: {both_legacy}"
    );
    // A private-use character in a NUL-free UTF-16 text is protected the same way.
    let mut pua = encode("丼", Encoding::Utf16Be, false, None).unwrap();
    pua.extend_from_slice(&[0xe0, 0x40]); // U+E040, also a Shift_JIS kanji code
    let d = detect_with_preference(&pua, Encoding::Cp932);
    assert_ne!(d.reason, DetectionReason::LegacyJapaneseEquivalent);
    assert_ne!(d.reason, DetectionReason::LegacyJapaneseStructure);
}

#[test]
fn short_even_documents_that_utf16_also_reads_still_ask() {
    let mut asked = 0;
    for text in ["日本語の\r\n", "日本語のテキスト", "あ", "漢字", "髙橋\r\n"] {
        let bytes = cp932(text);
        if !utf16_reads(&bytes) {
            continue;
        }
        asked += 1;
        let d = detect_with_preference(&bytes, Encoding::Cp932);
        assert_eq!(d.reason, DetectionReason::StrictDecoding, "{text:?}");
        // The suggestion still follows the rule (same as a decided copy would get).
        assert_eq!(d.suggested, Encoding::Cp932, "{text:?}");
        assert!(DecodedText::decode(bytes, None).is_read_only(), "{text:?}");
    }
    assert!(asked >= 3);
}
