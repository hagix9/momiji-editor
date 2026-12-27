//! Phase 8-8-1 Stage C: `check_encodable` is the gate in front of a
//! save-with-encoding. It must accept exactly the text that reads back
//! unchanged, and report the first character that would be lost or changed.

use momiji_storage::{CodecError, DecodedText, Encoding, check_encodable, encode};

const ALL: [Encoding; 9] = [
    Encoding::Ascii,
    Encoding::Utf8,
    Encoding::Utf8Bom,
    Encoding::Utf16Le,
    Encoding::Utf16Be,
    Encoding::ShiftJis,
    Encoding::Cp932,
    Encoding::EucJp,
    Encoding::Iso2022Jp,
];

fn bom_of(encoding: Encoding) -> bool {
    matches!(encoding, Encoding::Utf8Bom)
}

fn round_trips(text: &str, encoding: Encoding) -> bool {
    round_trips_bom(text, encoding, bom_of(encoding))
}

fn round_trips_bom(text: &str, encoding: Encoding, bom: bool) -> bool {
    let Ok(bytes) = encode(text, encoding, bom, None) else {
        return false;
    };
    let decoded = DecodedText::decode(bytes, Some(encoding));
    !decoded.is_read_only() && decoded.text() == text
}

#[test]
fn check_matches_an_actual_round_trip_for_every_bmp_character() {
    for encoding in ALL {
        let mut accepted = 0usize;
        for scalar in 0u32..=0xffff {
            let Some(character) = char::from_u32(scalar) else {
                continue;
            };
            // A lone leading U+FEFF is covered by `leading_feff_needs_a_written_bom`
            // (it depends on how the file is reopened, not on the character).
            if character == '\u{feff}'
                || (character == '\u{fffe}'
                    && matches!(encoding, Encoding::Utf16Le | Encoding::Utf16Be))
            {
                // U+FFFE in BOM-less UTF-16: `leading_fffe_in_bomless_utf16_is_refused`.
                continue;
            }
            let text = character.to_string();
            let checked = check_encodable([text.as_str()], encoding, bom_of(encoding)).is_ok();
            let actual = round_trips(&text, encoding);
            assert_eq!(
                checked, actual,
                "{encoding:?} U+{scalar:04X}: check={checked} round_trip={actual}"
            );
            accepted += usize::from(checked);
        }
        assert!(accepted >= 128, "{encoding:?} accepted {accepted}");
    }
}

#[test]
fn japanese_text_round_trips_in_every_japanese_encoding() {
    let text = "日本語のテキスト、カタカナ、ひらがな。\r\n半角ｶﾅ\n1234 abc\r";
    for encoding in ALL {
        if encoding == Encoding::Ascii {
            continue;
        }
        check_encodable([text], encoding, bom_of(encoding))
            .unwrap_or_else(|e| panic!("{encoding:?}: {e}"));
        assert!(round_trips(text, encoding), "{encoding:?}");
    }
}

#[test]
fn unrepresentable_characters_are_reported_with_their_offset() {
    let text = "前文😀後文";
    for encoding in [
        Encoding::Ascii,
        Encoding::ShiftJis,
        Encoding::Cp932,
        Encoding::EucJp,
        Encoding::Iso2022Jp,
    ] {
        match check_encodable(["前文", "😀後文"], encoding, false) {
            Err(CodecError::Unrepresentable {
                byte, character, ..
            }) => {
                let expected = if encoding == Encoding::Ascii {
                    0
                } else {
                    "前文".len()
                };
                assert_eq!(byte, expected, "{encoding:?}");
                assert_eq!(
                    character,
                    if encoding == Encoding::Ascii {
                        '前'
                    } else {
                        '😀'
                    }
                );
            }
            other => panic!("{encoding:?}: {other:?}"),
        }
        assert!(!round_trips(text, encoding));
    }
    for encoding in [
        Encoding::Utf8,
        Encoding::Utf8Bom,
        Encoding::Utf16Le,
        Encoding::Utf16Be,
    ] {
        assert!(check_encodable([text], encoding, bom_of(encoding)).is_ok());
        assert!(round_trips(text, encoding), "{encoding:?}");
    }
}

#[test]
fn shift_jis_and_cp932_differences_are_caught() {
    // NEC special characters exist in CP932 only.
    assert!(check_encodable(["①"], Encoding::Cp932, false).is_ok());
    assert!(check_encodable(["①"], Encoding::ShiftJis, false).is_err());
    // Characters whose mapping differs between the two must not be silently
    // changed by the save: either accepted and exact, or refused.
    for text in [
        "〜", "～", "‖", "∥", "−", "－", "¢", "￠", "£", "￡", "¬", "￢", "¥", "\\",
    ] {
        for encoding in [
            Encoding::ShiftJis,
            Encoding::Cp932,
            Encoding::EucJp,
            Encoding::Iso2022Jp,
        ] {
            let checked = check_encodable([text], encoding, bom_of(encoding)).is_ok();
            assert_eq!(
                checked,
                round_trips(text, encoding),
                "{encoding:?} {text:?}"
            );
        }
    }
}

#[test]
fn chunk_boundaries_do_not_change_the_result() {
    let text = "あいうえお😀かきくけこ";
    for encoding in ALL {
        let whole = check_encodable([text], encoding, bom_of(encoding));
        let split = check_encodable(
            ["あいう", "えお", "😀かき", "くけこ"],
            encoding,
            bom_of(encoding),
        );
        assert_eq!(whole, split, "{encoding:?}");
    }
}

/// Reopening a saved file uses automatic detection.
fn reopens_unchanged(text: &str, encoding: Encoding, bom: bool) -> bool {
    let bytes = encode(text, encoding, bom, None).unwrap();
    let decoded = DecodedText::decode(bytes, None);
    decoded.text() == text
}

/// Review cycle 1 (L-4): in BOM-less UTF-16 a leading U+FFFE is written as
/// the opposite byte order's BOM, so the file would reopen as other text.
#[test]
fn leading_fffe_in_bomless_utf16_is_refused() {
    for encoding in [Encoding::Utf16Le, Encoding::Utf16Be] {
        let text = "\u{fffe}本文";
        assert!(matches!(
            check_encodable([text], encoding, false),
            Err(CodecError::RoundTripMismatch {
                byte: 0,
                character: '\u{fffe}',
                ..
            })
        ));
        assert!(!reopens_unchanged(text, encoding, false), "{encoding:?}");
        assert!(check_encodable([text], encoding, true).is_ok());
        assert!(reopens_unchanged(text, encoding, true), "{encoding:?}");
        assert!(check_encodable(["本文\u{fffe}"], encoding, false).is_ok());
    }
    // UTF-8 has no byte-order mark of that form.
    assert!(check_encodable(["\u{fffe}本文"], Encoding::Utf8, false).is_ok());
}

#[test]
fn leading_feff_needs_a_written_bom() {
    for encoding in [Encoding::Utf8, Encoding::Utf16Le, Encoding::Utf16Be] {
        let text = "\u{feff}本文";
        assert!(matches!(
            check_encodable(["", text], encoding, false),
            Err(CodecError::RoundTripMismatch { byte: 0, .. })
        ));
        assert!(!reopens_unchanged(text, encoding, false), "{encoding:?}");
        assert!(check_encodable([text], encoding, true).is_ok());
        assert!(reopens_unchanged(text, encoding, true), "{encoding:?}");
        // Not leading: an ordinary zero-width no-break space.
        assert!(check_encodable(["本文\u{feff}"], encoding, false).is_ok());
        assert!(round_trips_bom("本文\u{feff}", encoding, false));
    }
}
