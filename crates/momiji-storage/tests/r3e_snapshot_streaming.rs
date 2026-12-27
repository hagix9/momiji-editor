// SPDX-License-Identifier: Apache-2.0

//! Phase 8-6-2B-R3E Work B regression: the state-holding snapshot encoder used for save targets
//! without original-byte provenance must produce bytes identical to the whole-buffer encoder for
//! every supported encoding, BOM policy and chunk boundary.

use momiji_core::Document;
use momiji_storage::{Encoding, SaveByteSource, SnapshotSaveSource, encode};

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

fn stream(source: &dyn SaveByteSource) -> Vec<u8> {
    let mut out = Vec::new();
    source.write_to(&mut out).expect("stream write");
    out
}

#[test]
fn r3e_snapshot_streaming_equals_whole_encode_for_all_encodings() {
    for encoding in all_encodings() {
        let text = representable(encoding);
        for bom in [false, true] {
            let document = Document::new(text);
            let source = SnapshotSaveSource::new(document.snapshot(), encoding, bom);
            let whole = encode(text, encoding, bom, None).expect("whole encode");
            let streamed = stream(&source);
            assert_eq!(
                whole, streamed,
                "snapshot stream must match whole encode ({encoding:?}, bom={bom})"
            );
            assert_eq!(
                source.len().expect("len"),
                whole.len(),
                "len must equal output length ({encoding:?}, bom={bom})"
            );
        }
    }
}

#[test]
fn r3e_snapshot_streaming_large_text_is_bounded_and_exact() {
    for encoding in all_encodings() {
        let mut text = String::new();
        let unit = representable(encoding);
        while text.len() < 2 * 1024 * 1024 {
            text.push_str(unit);
        }
        let document = Document::new(&text);
        let source = SnapshotSaveSource::new(document.snapshot(), encoding, false);
        let whole = encode(&text, encoding, false, None).expect("whole encode");
        assert_eq!(
            stream(&source),
            whole,
            "large snapshot stream must match ({encoding:?})"
        );
    }
}

#[test]
fn r3e_snapshot_streaming_rejects_unrepresentable() {
    let document = Document::new("日本語😀");
    let source = SnapshotSaveSource::new(document.snapshot(), Encoding::ShiftJis, false);
    assert!(source.len().is_err(), "len must report encoding failure");
    let mut out = Vec::new();
    assert!(
        source.write_to(&mut out).is_err(),
        "write must reject unrepresentable text"
    );
}

#[test]
fn r3e_snapshot_streaming_utf16_surrogate_boundary_is_exact() {
    let text = "A😀B𠮷C";
    for (encoding, bom) in [
        (Encoding::Utf16Le, false),
        (Encoding::Utf16Be, false),
        (Encoding::Utf16Le, true),
        (Encoding::Utf16Be, true),
    ] {
        let document = Document::new(text);
        let source = SnapshotSaveSource::new(document.snapshot(), encoding, bom);
        assert_eq!(
            stream(&source),
            encode(text, encoding, bom, None).unwrap(),
            "UTF-16 surrogate pairs ({encoding:?}, bom={bom})"
        );
    }
}
