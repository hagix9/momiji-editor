// SPDX-License-Identifier: Apache-2.0

//! Phase 8-6-2B-R3D regression: the bounded streaming save must produce byte-identical output
//! to the whole-buffer encoder for every supported encoding and edit shape, including
//! ISO-2022-JP escape-state continuity across original/edited piece boundaries.

use momiji_core::BytePos;
use momiji_storage::{DecodedText, Encoding, SaveByteSource, TextEdit, TrackedText, encode};

fn all_encodings() -> [Encoding; 9] {
    [
        Encoding::Ascii,
        Encoding::Utf8,
        Encoding::Utf8Bom,
        Encoding::Utf16Le,
        Encoding::Utf16Be,
        Encoding::ShiftJis,
        Encoding::Cp932,
        Encoding::EucJp,
        Encoding::Iso2022Jp,
    ]
}

/// Text that every listed encoding can represent (ASCII is ASCII-only, ISO-2022-JP has no
/// emoji, legacy Japanese code pages have no emoji).
fn representable(encoding: Encoding) -> &'static str {
    match encoding {
        Encoding::Ascii => "plain ascii text line one\nline two\nend\n",
        Encoding::Iso2022Jp => {
            "先頭の日本語テキスト\r\n中間 ASCII 行\nカタカナ アイウエオ\r末尾 日本語\n"
        }
        Encoding::ShiftJis | Encoding::Cp932 | Encoding::EucJp => {
            "先頭の日本語テキスト\r\n中間 ASCII 行\nカタカナ アイウエオ\r末尾 日本語\n"
        }
        _ => "先頭の日本語テキスト😀\r\n中間 ASCII 行\nカタカナ アイウエオ\r末尾 日本語\n",
    }
}

/// Edited insert/delete text that the encoding can represent.
fn edit_words(encoding: Encoding) -> (&'static str, &'static str, &'static str, &'static str) {
    match encoding {
        Encoding::Ascii => ("HEAD ", "MID ", " TAIL", "REPL"),
        _ => ("冒頭追記 ", "中間挿入 ", " 末尾追記", "置換"),
    }
}

fn stream(text: &TrackedText) -> Vec<u8> {
    let mut out = Vec::new();
    text.write_to(&mut out).expect("stream write");
    out
}

fn assert_streaming_matches_whole(tracked: &TrackedText, label: &str) {
    let whole = tracked.bytes_for_save().expect("whole encode");
    let streamed = stream(tracked);
    assert_eq!(
        whole, streamed,
        "streaming output must be byte-identical to the whole-buffer encoder ({label})"
    );
    assert_eq!(
        tracked.save_len_bytes().expect("len"),
        whole.len(),
        "save_len_bytes must equal actual output length ({label})"
    );
}

/// Returns a char-boundary-safe byte offset near `fraction` of the text.
fn boundary_at(text: &str, fraction: f32) -> usize {
    let target = ((text.len() as f32) * fraction).round() as usize;
    let mut at = target.min(text.len());
    while at < text.len() && !text.is_char_boundary(at) {
        at += 1;
    }
    at
}

#[test]
fn r3d_streaming_equals_whole_buffer_for_all_encodings_and_edits() {
    for encoding in all_encodings() {
        let decoded = DecodedText::decode(
            momiji_storage::OriginalBytes::from_vec(
                encode(representable(encoding), encoding, true, None).unwrap(),
            ),
            Some(encoding),
        );
        let mut tracked = decoded.track();
        assert_streaming_matches_whole(&tracked, &format!("{encoding:?} unedited"));

        let (head, mid_ins, tail_ins, replace_with) = edit_words(encoding);
        let text = decoded.text().into_owned();

        // Insert at start.
        tracked
            .edit(&[TextEdit {
                range: BytePos(0)..BytePos(0),
                replacement: head,
            }])
            .expect("head insert");

        // Insert in the middle (offset shifts by `head`).
        let mid = head.len() + boundary_at(&text, 0.5);
        tracked
            .edit(&[TextEdit {
                range: BytePos(mid)..BytePos(mid),
                replacement: mid_ins,
            }])
            .expect("mid insert");

        // Insert at the end.
        let end = head.len() + mid_ins.len() + text.len();
        tracked
            .edit(&[TextEdit {
                range: BytePos(end)..BytePos(end),
                replacement: tail_ins,
            }])
            .expect("tail insert");
        assert_streaming_matches_whole(&tracked, &format!("{encoding:?} inserts"));

        // Delete a middle run, then replace a run.
        let del_start = head.len() + boundary_at(&text, 0.3);
        let del_end = head.len() + boundary_at(&text, 0.4);
        assert!(del_end > del_start);
        tracked
            .edit(&[TextEdit {
                range: BytePos(del_start)..BytePos(del_end),
                replacement: "",
            }])
            .expect("delete");
        assert_streaming_matches_whole(&tracked, &format!("{encoding:?} delete"));

        let rep_start = head.len() + boundary_at(&text, 0.1);
        let rep_end = head.len() + boundary_at(&text, 0.2);
        if rep_end > rep_start {
            tracked
                .edit(&[TextEdit {
                    range: BytePos(rep_start)..BytePos(rep_end),
                    replacement: replace_with,
                }])
                .expect("replace");
            assert_streaming_matches_whole(&tracked, &format!("{encoding:?} replace"));
        }
    }
}

#[test]
fn r3d_streaming_large_added_range_is_bounded_and_exact() {
    for encoding in all_encodings() {
        let decoded = DecodedText::decode(
            momiji_storage::OriginalBytes::from_vec(
                encode("base\n", encoding, false, None).unwrap(),
            ),
            Some(encoding),
        );
        let mut tracked = decoded.track();
        let unit = match encoding {
            Encoding::Ascii => "abcdefghij0123456789\n",
            Encoding::Iso2022Jp => "日本語テキストとASCII mix\n",
            _ => "日本語テキスト0123456789\n",
        };
        let mut paste = String::new();
        while paste.len() < 2 * 1024 * 1024 {
            paste.push_str(unit);
        }
        tracked
            .edit(&[TextEdit {
                range: BytePos(0)..BytePos(0),
                replacement: &paste,
            }])
            .expect("large paste");
        assert_streaming_matches_whole(&tracked, &format!("{encoding:?} large paste"));
    }
}

#[test]
fn r3d_streaming_read_only_original_is_byte_exact() {
    let raw = vec![0x41, 0xFF, 0xFE, 0x42, 0x80, 0x0A];
    let decoded = DecodedText::decode(
        momiji_storage::OriginalBytes::from_vec(raw.clone()),
        Some(Encoding::Utf8),
    );
    assert!(decoded.is_read_only(), "fixture must be read-only");
    let tracked = decoded.track();
    assert_streaming_matches_whole(&tracked, "read-only original");
    assert_eq!(stream(&tracked), raw);
}

#[test]
fn r3d_streaming_iso2022jp_state_survives_piece_boundary() {
    let src = "日本語の文章です。";
    let raw = encode(src, Encoding::Iso2022Jp, false, None).unwrap();
    let decoded = DecodedText::decode(
        momiji_storage::OriginalBytes::from_vec(raw.clone()),
        Some(Encoding::Iso2022Jp),
    );
    let mut tracked = decoded.track();
    let mut mid = 9.min(src.len());
    while mid < src.len() && !src.is_char_boundary(mid) {
        mid += 1;
    }
    // ASCII insert while the original is in JIS state: requires an ESC ( B transition.
    tracked
        .edit(&[TextEdit {
            range: BytePos(mid)..BytePos(mid),
            replacement: "ASCII",
        }])
        .expect("iso insert");
    assert_streaming_matches_whole(&tracked, "iso2022jp piece boundary");

    // Japanese insert at the head while in ASCII state: requires ESC $ B.
    tracked
        .edit(&[TextEdit {
            range: BytePos(0)..BytePos(0),
            replacement: "末尾追加の日本語",
        }])
        .expect("iso insert 2");
    assert_streaming_matches_whole(&tracked, "iso2022jp head insert");
}

#[test]
fn r3d_streaming_rejects_unrepresentable_without_output_corruption() {
    let decoded = DecodedText::decode(
        momiji_storage::OriginalBytes::from_vec(
            encode("日本語", Encoding::ShiftJis, false, None).unwrap(),
        ),
        Some(Encoding::ShiftJis),
    );
    let mut tracked = decoded.track();
    tracked
        .edit(&[TextEdit {
            range: BytePos(0)..BytePos(0),
            replacement: "😀",
        }])
        .expect("edit applies");
    assert!(
        tracked.bytes_for_save().is_err(),
        "whole-buffer path must reject emoji in Shift_JIS"
    );
    assert!(
        tracked.save_len_bytes().is_err(),
        "save_len_bytes must report the encoding failure, not swallow it"
    );
    let mut out = Vec::new();
    assert!(
        tracked.write_to(&mut out).is_err(),
        "streaming write must reject emoji in Shift_JIS"
    );
}
