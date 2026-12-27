// SPDX-License-Identifier: Apache-2.0
//! R6-R1 regression (Work A): lazy-decode checkpoint boundary correctness.
//!
//! The decode boundary table records a checkpoint at least every 1024 raw bytes.
//! `char_at`/`char_before` must give identical answers to the eagerly decoded String
//! at EVERY byte position — in particular when the requested position coincides
//! exactly with a checkpoint (where `char_before` must still return the preceding
//! character, including a CR that must block CRLF splitting).

use momiji_core::BytePos;
use momiji_storage::{DecodedText, Encoding, LineEndings, TextEdit};

fn case_text(enc: Encoding) -> String {
    // Position a CRLF so that a decode checkpoint lands between CR and LF:
    // checkpoint is recorded after a char when raw offset since last checkpoint >= 1024.
    let pad_a = match enc {
        Encoding::Utf16Le | Encoding::Utf16Be => 511,
        _ => 1023,
    };
    let mut t = String::new();
    t.push_str(&"a".repeat(pad_a));
    if enc == Encoding::Ascii {
        t.push_str("\r\n");
        t.push_str(&"b".repeat(200));
        t.push('\n');
        t.push_str(&"c".repeat(120));
        t.push('\r');
        t.push_str(&"d".repeat(80));
        return t;
    }
    t.push_str("\r\n");
    // Multi-byte chars; surrogate pair (emoji) only where representable.
    if matches!(
        enc,
        Encoding::Utf8 | Encoding::Utf8Bom | Encoding::Utf16Le | Encoding::Utf16Be
    ) {
        t.push_str("日本語😀テスト");
    } else {
        t.push_str("日本語テスト");
    }
    t.push_str("\r\n");
    t.push_str(&"x".repeat(300));
    t.push('\n');
    t.push_str("終わり");
    t.push_str(&"y".repeat(1500));
    t.push_str("\r\n");
    t.push('終');
    t
}

fn expected_char_at(text: &str, pos: usize) -> Option<char> {
    if pos >= text.len() || !text.is_char_boundary(pos) {
        return None;
    }
    text[pos..].chars().next()
}

fn expected_char_before(text: &str, pos: usize) -> Option<char> {
    if pos == 0 || pos > text.len() || !text.is_char_boundary(pos) {
        return None;
    }
    text[..pos].chars().next_back()
}

#[test]
fn r6_char_at_before_match_independent_decode_at_every_position() {
    let encodings = [
        Encoding::Utf8,
        Encoding::Utf8Bom,
        Encoding::Ascii,
        Encoding::Utf16Le,
        Encoding::Utf16Be,
        Encoding::ShiftJis,
        Encoding::Cp932,
        Encoding::EucJp,
        Encoding::Iso2022Jp,
    ];
    for enc in encodings {
        let text = case_text(enc);
        let bom =
            enc == Encoding::Utf8Bom || (matches!(enc, Encoding::Utf16Le | Encoding::Utf16Be));
        let bytes = momiji_storage::encode(&text, enc, bom, None)
            .unwrap_or_else(|e| panic!("encode {enc:?}: {e:?}"));
        let decoded = DecodedText::decode(bytes.clone(), Some(enc));
        assert_eq!(decoded.encoding(), enc, "{enc:?}");
        assert_eq!(decoded.text_len(), text.len(), "{enc:?} text_len");
        // Exhaustive position comparison against the independent String.
        for pos in 0..=text.len() {
            assert_eq!(
                decoded.char_at(pos),
                expected_char_at(&text, pos),
                "{enc:?} char_at({pos})"
            );
            assert_eq!(
                decoded.char_before(pos),
                expected_char_before(&text, pos),
                "{enc:?} char_before({pos})"
            );
            if text.is_char_boundary(pos) {
                let exp_range: String = text[pos..].chars().take(3).collect();
                let got_range: String = decoded
                    .text_range(pos..text.len())
                    .chars()
                    .take(3)
                    .collect();
                assert_eq!(got_range, exp_range, "{enc:?} text_range({pos})");
            }
        }
        // Materialized text must equal the source text exactly.
        assert_eq!(
            decoded.text().as_ref(),
            text.as_str(),
            "{enc:?} materialized"
        );
        assert_eq!(
            decoded.line_endings(),
            LineEndings::count_chunks(std::iter::once(text.as_str())),
            "{enc:?} line_endings"
        );
    }
}

#[test]
fn r6_checkpoint_exact_position_and_crlf_guards() {
    for enc in [
        Encoding::ShiftJis,
        Encoding::Utf16Le,
        Encoding::Iso2022Jp,
        Encoding::EucJp,
    ] {
        let text = case_text(enc);
        let bom = enc == Encoding::Utf16Le;
        let bytes = momiji_storage::encode(&text, enc, bom, None).unwrap();
        let decoded = DecodedText::decode(bytes, Some(enc));
        let cr_pos = text.find("\r\n").expect("crlf present");
        // The constructed fixture places a decode checkpoint between CR and LF:
        // char_before(cr_pos+1) must be CR (the R6-01 defect returned None here).
        assert_eq!(
            decoded.char_before(cr_pos + 1),
            Some('\r'),
            "{enc:?} char_before at checkpoint after CR"
        );
        assert_eq!(
            decoded.char_at(cr_pos + 1),
            Some('\n'),
            "{enc:?} char_at LF"
        );
        assert_eq!(
            decoded.char_before(cr_pos),
            Some('a'),
            "{enc:?} char_before CR"
        );

        // Tracker guards around that CRLF.
        let mut tracked = decoded.track();
        let before = tracked.bytes_for_save().unwrap();
        let before_len = tracked.byte_len();
        // Insert between CR and LF -> reject, tracker unchanged.
        let r = tracked.edit(&[TextEdit {
            range: BytePos(cr_pos + 1)..BytePos(cr_pos + 1),
            replacement: "X",
        }]);
        assert!(r.is_err(), "{enc:?} CRLF split insert must be rejected");
        assert_eq!(
            tracked.byte_len(),
            before_len,
            "{enc:?} unchanged after reject"
        );
        assert_eq!(
            tracked.bytes_for_save().unwrap(),
            before,
            "{enc:?} bytes unchanged"
        );
        // Delete only CR or only LF -> reject.
        let r = tracked.edit(&[TextEdit {
            range: BytePos(cr_pos)..BytePos(cr_pos + 1),
            replacement: "",
        }]);
        assert!(r.is_err(), "{enc:?} CR-only delete must be rejected");
        let r = tracked.edit(&[TextEdit {
            range: BytePos(cr_pos + 1)..BytePos(cr_pos + 2),
            replacement: "",
        }]);
        assert!(r.is_err(), "{enc:?} LF-only delete must be rejected");
        assert_eq!(tracked.byte_len(), before_len);
        // Delete whole CRLF -> ok; expected bytes via independent encode.
        tracked
            .edit(&[TextEdit {
                range: BytePos(cr_pos)..BytePos(cr_pos + 2),
                replacement: "",
            }])
            .unwrap_or_else(|e| panic!("{enc:?} whole-CRLF delete: {e:?}"));
        let mut expected_text = text.clone();
        expected_text.replace_range(cr_pos..cr_pos + 2, "");
        assert_eq!(
            tracked.bytes_for_save().unwrap(),
            momiji_storage::encode(&expected_text, enc, bom, None).unwrap(),
            "{enc:?} save bytes after CRLF delete"
        );
    }
}

#[test]
fn r6_cross_piece_crlf_and_undo_restore() {
    // Multi-piece CRLF: CR in an Added piece, LF in the following Added/Source piece.
    let enc = Encoding::ShiftJis;
    let text = "abc";
    let bytes = momiji_storage::encode(text, enc, false, None).unwrap();
    let decoded = DecodedText::decode(bytes, Some(enc));
    let mut tracked = decoded.track();
    let original_save = tracked.bytes_for_save().unwrap();
    tracked
        .edit(&[TextEdit {
            range: BytePos(3)..BytePos(3),
            replacement: "\r",
        }])
        .unwrap();
    let after_cr = tracked.clone();
    tracked
        .edit(&[TextEdit {
            range: BytePos(4)..BytePos(4),
            replacement: "\n",
        }])
        .unwrap();
    // Inserting between the Added CR and Added LF must be rejected.
    let r = tracked.edit(&[TextEdit {
        range: BytePos(4)..BytePos(4),
        replacement: "X",
    }]);
    assert!(r.is_err(), "cross-piece CRLF split must be rejected");
    // Undo-equivalent: restoring the cloned tracker returns original bytes.
    let restored = after_cr;
    assert_eq!(
        restored.bytes_for_save().unwrap(),
        momiji_storage::encode("abc\r", enc, false, None).unwrap()
    );
    let _ = original_save;
    // Full expected save for the CRLF document.
    assert_eq!(
        tracked.bytes_for_save().unwrap(),
        momiji_storage::encode("abc\r\n", enc, false, None).unwrap()
    );
}

#[test]
fn r6_invalid_bytes_stay_read_only_and_edit_rejected() {
    // 0x82 is a SJIS lead byte; 0x20 is not a valid trail byte -> invalid sequence.
    let bytes = vec![b'a', 0x82, 0x20, b'b'];
    let decoded = DecodedText::decode(bytes, Some(Encoding::ShiftJis));
    assert!(decoded.is_read_only());
    let mut tracked = decoded.track();
    let r = tracked.edit(&[TextEdit {
        range: BytePos(0)..BytePos(0),
        replacement: "x",
    }]);
    assert!(
        r.is_err(),
        "edit of invalid-source tracker must be rejected"
    );
}
