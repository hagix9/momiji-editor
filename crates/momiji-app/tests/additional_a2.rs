// SPDX-License-Identifier: Apache-2.0

//! Additional Phase A-2 comprehensive test suite:
//! - Diff engine correctness, boundary values, oracle & deterministic property tests
//! - All 9 encodings, invalid bytes, unrepresentable chars, binary rejection, Unicode graphemes
//! - All 8 comparison options + equivalence classification
//! - Merge Transaction builder, single-step Undo/Redo, N-A1-01 stale-rejection contracts
//! - Async background session, cancellation + real worker stop, stale out-of-order rejection
//! - N-A1-02 multi-layered resource budgets (step, memory, edit distance, stack, lines, hunks)
//! - Engine performance & cancel-stop latency measurement

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use momiji_app::diff_session::{
    DecodeCompareError, DiffSession, DiffSessionError, DiffSideSource, compare_raw_bytes_exact,
    decode_bytes_for_comparison, looks_binary_for_diff,
};
use momiji_app::{App, CommandArgs, CommandId, Mode, OpenDocument};
use momiji_core::diff::{
    DiffBudget, DiffCompleteness, DiffContext, DiffEquivalence, DiffLimitReason, DiffOptions,
    DiffResult, DiffSessionId, DiffSideIdentity, DiffTargetId, IntralineKind, MergeDirection,
    MergeError, MergeRequest, MergeSelection, build_merge_transaction, compute_diff,
    compute_diff_with_hasher, compute_snapshot_diff,
};
use momiji_core::{BytePos, Document, Edit, Transaction};
use momiji_storage::{Encoding, encode};
use unicode_segmentation::UnicodeSegmentation;

// ---------------------------------------------------------------------------
// Helpers: independent simple O(N*M) LCS oracle & deterministic PRNG
// ---------------------------------------------------------------------------

/// Independent naive O(N*M) LCS length oracle for small line sequences.
fn naive_lcs_len(a: &[&str], b: &[&str]) -> usize {
    let n = a.len();
    let m = b.len();
    let mut dp = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if a[i] == b[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }
    dp[0][0]
}

struct XorShift64(u64);

impl XorShift64 {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

/// Applies all hunks from `diff` in `LeftToRight` or `RightToLeft` direction on `Document`s
/// and asserts exact reconstruction of the other side.
fn assert_roundtrip_reconstructs(left_str: &str, right_str: &str) {
    let mut l_doc = Document::new(left_str);
    let mut r_doc = Document::new(right_str);
    let l_snap = l_doc.snapshot();
    let r_snap = r_doc.snapshot();

    let sid = Some(DiffSessionId(42));
    let left_id = DiffSideIdentity {
        target_id: DiffTargetId::Document(l_snap.revision().document_id()),
        revision: Some(l_snap.revision()),
        read_only: false,
    };
    let right_id = DiffSideIdentity {
        target_id: DiffTargetId::Document(r_snap.revision().document_id()),
        revision: Some(r_snap.revision()),
        read_only: false,
    };

    let diff = compute_snapshot_diff(
        &l_snap,
        &r_snap,
        DiffOptions::default(),
        DiffBudget::default(),
        None,
        DiffContext {
            session_id: sid,
            compare_generation: 1,
            left: Some(left_id),
            right: Some(right_id),
            exact_bytes_equal: None,
        },
    );
    assert!(
        diff.meta.completeness.is_complete(),
        "expected complete diff, got {:?}",
        diff.meta.completeness
    );

    if diff.hunks.is_empty() {
        assert_eq!(left_str, right_str);
        return;
    }

    // Reconstruct Right from Left (RightToLeft into Left).
    let tx_r2l = build_merge_transaction(
        &diff,
        &MergeRequest {
            session_id: sid,
            expected_generation: 1,
            expected_options: DiffOptions::default(),
            current_left: left_id,
            current_right: right_id,
            direction: MergeDirection::RightToLeft,
            selection: MergeSelection::AllHunks,
            left_snapshot: &l_snap,
            right_snapshot: &r_snap,
        },
    )
    .expect("R2L tx");
    l_doc.apply(tx_r2l, l_snap.revision()).expect("apply R2L");
    let l_after = l_doc.snapshot();
    assert_eq!(
        l_after
            .text(BytePos(0)..BytePos(l_after.byte_len()))
            .unwrap(),
        right_str,
        "R2L reconstruction mismatch"
    );

    // Reconstruct Left from Right (LeftToRight into Right).
    let tx_l2r = build_merge_transaction(
        &diff,
        &MergeRequest {
            session_id: sid,
            expected_generation: 1,
            expected_options: DiffOptions::default(),
            current_left: left_id,
            current_right: right_id,
            direction: MergeDirection::LeftToRight,
            selection: MergeSelection::AllHunks,
            left_snapshot: &l_snap,
            right_snapshot: &r_snap,
        },
    )
    .expect("L2R tx");
    r_doc.apply(tx_l2r, r_snap.revision()).expect("apply L2R");
    let r_after = r_doc.snapshot();
    assert_eq!(
        r_after
            .text(BytePos(0)..BytePos(r_after.byte_len()))
            .unwrap(),
        left_str,
        "L2R reconstruction mismatch"
    );
}

fn split_exact_lines(s: &str) -> Vec<&str> {
    if s.is_empty() {
        return Vec::new();
    }
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            out.push(&s[start..=i]);
            i += 1;
            start = i;
        } else if bytes[i] == b'\r' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                out.push(&s[start..=i + 1]);
                i += 2;
            } else {
                out.push(&s[start..=i]);
                i += 1;
            }
            start = i;
        } else {
            i += 1;
        }
    }
    if start < bytes.len() {
        out.push(&s[start..]);
    }
    out
}

// ---------------------------------------------------------------------------
// 1. Algorithm correctness, boundaries, symmetry, hash collision, oracle, property tests
// ---------------------------------------------------------------------------

#[test]
fn a2_algorithm_boundary_cases_and_roundtrip() {
    let cases = [
        ("", ""),
        ("", "hello\n"),
        ("hello\n", ""),
        ("same\nline\n", "same\nline\n"),
        ("single", "single"),
        ("single_a", "single_b"),
        ("a\nb\nc\n", "X\na\nb\nc\n"),          // head add
        ("X\na\nb\nc\n", "a\nb\nc\n"),          // head delete
        ("a\nb\nc\n", "a\nb\nc\nZ\n"),          // tail add
        ("a\nb\nc\nZ\n", "a\nb\nc\n"),          // tail delete
        ("a\nb\nc\nd\n", "a\nB\nc\nD\n"),       // multi-hunk modify
        ("x\nx\nx\nx\n", "x\ny\nx\ny\nx\n"),    // repeated lines / low unique anchors
        ("a\nb", "a\nb\n"),                     // trailing newline difference
        ("a\r\nb\nc\r", "a\nb\r\nc\n"),         // mixed line endings
        ("only_no_eol", "only_no_eol\nsecond"), // no trailing newline to multi-line
    ];

    for (l, r) in cases {
        assert_roundtrip_reconstructs(l, r);
    }
}

#[test]
fn a2_algorithm_symmetry_and_determinism() {
    let left = "h1\na\nb\nc\nd\ne\nf\n";
    let right = "h1\na\nX\nY\nc\nd\nZ\nf\n";

    let d1 = compute_diff(
        left,
        right,
        DiffOptions::default(),
        DiffBudget::default(),
        None,
        DiffContext::default(),
    );
    let d2 = compute_diff(
        left,
        right,
        DiffOptions::default(),
        DiffBudget::default(),
        None,
        DiffContext::default(),
    );
    // Strict deterministic reproducibility.
    assert_eq!(d1, d2);

    // Symmetry: swapping left and right swaps added/removed counts and preserves equal count.
    let swapped = compute_diff(
        right,
        left,
        DiffOptions::default(),
        DiffBudget::default(),
        None,
        DiffContext::default(),
    );
    assert!(swapped.meta.completeness.is_complete());
    assert_eq!(d1.meta.stats.equal_lines, swapped.meta.stats.equal_lines);
    assert_eq!(d1.meta.stats.added_lines, swapped.meta.stats.removed_lines);
    assert_eq!(d1.meta.stats.removed_lines, swapped.meta.stats.added_lines);
    assert_eq!(d1.hunks.len(), swapped.hunks.len());
}

#[test]
fn a2_hash_collision_safety_multi_line() {
    let left = "line1\nline2\nline3\nline4\nline5\n";
    let right = "line1\nLINE2\nline3\nLINE4\nline5\n";
    let res = compute_diff_with_hasher(
        left,
        right,
        DiffOptions::default(),
        DiffBudget::default(),
        None,
        DiffContext::default(),
        |_| 0xDEAD_BEEF_u64,
    );
    assert!(res.meta.completeness.is_complete());
    assert_eq!(res.hunks.len(), 2);
    assert_eq!(res.meta.stats.equal_lines, 3);
}

#[test]
fn a2_fixed_seed_property_and_naive_lcs_oracle() {
    let alphabet = ["alpha\n", "beta\n", "gamma\n", "delta\n", "eps\n", "zeta\n"];
    let mut rng = XorShift64(0x2026_A200_1234_5678);

    for case_idx in 0..60 {
        let n = (rng.next() % 24) as usize;
        let m = (rng.next() % 24) as usize;
        let mut left = String::new();
        let mut right = String::new();
        for _ in 0..n {
            left.push_str(alphabet[(rng.next() as usize) % alphabet.len()]);
        }
        for _ in 0..m {
            right.push_str(alphabet[(rng.next() as usize) % alphabet.len()]);
        }

        // 1. Round-trip reconstruction invariant must always hold.
        assert_roundtrip_reconstructs(&left, &right);

        // 2. Compare against independent naive LCS oracle:
        //    equal_lines <= naive_lcs_len, and edit distance is bounded and valid.
        let diff = compute_diff(
            &left,
            &right,
            DiffOptions::default(),
            DiffBudget::default(),
            None,
            DiffContext::default(),
        );
        assert!(diff.meta.completeness.is_complete(), "case {case_idx}");
        let l_lines = split_exact_lines(&left);
        let r_lines = split_exact_lines(&right);
        let oracle_lcs = naive_lcs_len(&l_lines, &r_lines);
        assert!(
            diff.meta.stats.equal_lines <= oracle_lcs,
            "case {case_idx}: equal_lines {} exceeded oracle LCS {}",
            diff.meta.stats.equal_lines,
            oracle_lcs
        );
        // Verify total line accounting.
        assert_eq!(
            diff.meta.stats.equal_lines
                + diff.meta.stats.removed_lines
                + diff.meta.stats.modified_lines,
            l_lines.len(),
            "case {case_idx}: left line accounting"
        );
        assert_eq!(
            diff.meta.stats.equal_lines
                + diff.meta.stats.added_lines
                + diff.meta.stats.modified_lines,
            r_lines.len(),
            "case {case_idx}: right line accounting"
        );
    }
}

#[test]
fn a2_s38_backward_compatibility_preserved() {
    let mut app = App::new();
    let d1 = app.create_document("a\nb\nc\n").unwrap();
    let d2 = app.create_document("a\nX\nc\n").unwrap();
    let v1 = app.add_view(d1, Mode::Text).unwrap();
    let v2 = app.add_view(d2, Mode::Text).unwrap();
    let summary = app.diff_views(v1, v2).unwrap();
    assert!(!summary.truncated);
    assert_eq!(summary.added, 1);
    assert_eq!(summary.removed, 1);
}

// ---------------------------------------------------------------------------
// 2. All 9 encodings, invalid bytes, unrepresentable chars, binary, Unicode graphemes
// ---------------------------------------------------------------------------

#[test]
fn a2_all_nine_encodings_decode_and_cross_encoding_logical_compare() {
    let ascii_text = "hello\nworld\n";
    let jp_text = "こんにちは\n紅葉エディタ\n";

    let all_encodings: &[(Encoding, &str, bool)] = &[
        (Encoding::Ascii, ascii_text, false),
        (Encoding::Utf8, jp_text, false),
        (Encoding::Utf8Bom, jp_text, true),
        (Encoding::Utf16Le, jp_text, true),
        (Encoding::Utf16Be, jp_text, true),
        (Encoding::ShiftJis, jp_text, false),
        (Encoding::Cp932, jp_text, false),
        (Encoding::EucJp, jp_text, false),
        (Encoding::Iso2022Jp, jp_text, false),
    ];

    for &(enc, text, bom) in all_encodings {
        let bytes = encode(text, enc, bom, None).expect("encode fixture");
        let decoded = decode_bytes_for_comparison(&bytes, Some(enc))
            .unwrap_or_else(|e| panic!("failed decoding {enc:?}: {e}"));
        assert_eq!(decoded.encoding, enc);
        let expected_logical = if enc == Encoding::Utf8Bom && bom {
            format!("\u{FEFF}{text}")
        } else {
            text.to_owned()
        };
        assert_eq!(decoded.text, expected_logical, "mismatch for {enc:?}");
    }

    // Cross-encoding comparison: UTF-8 vs Shift_JIS with identical logical Japanese text.
    let utf8_bytes = encode(jp_text, Encoding::Utf8, false, None).unwrap();
    let sjis_bytes = encode(jp_text, Encoding::ShiftJis, false, None).unwrap();
    assert!(!compare_raw_bytes_exact(&utf8_bytes, &sjis_bytes));

    let dec_utf8 = decode_bytes_for_comparison(&utf8_bytes, Some(Encoding::Utf8)).unwrap();
    let dec_sjis = decode_bytes_for_comparison(&sjis_bytes, Some(Encoding::ShiftJis)).unwrap();

    // Logical comparison reports LogicalEqual (NOT ExactBytesEqual).
    let res_logical = compute_diff(
        &dec_utf8.text,
        &dec_sjis.text,
        DiffOptions {
            ignore_encoding_logical: true,
            ..DiffOptions::default()
        },
        DiffBudget::default(),
        None,
        DiffContext {
            exact_bytes_equal: Some(dec_utf8.raw_sha256 == dec_sjis.raw_sha256),
            ..DiffContext::default()
        },
    );
    assert!(res_logical.hunks.is_empty());
    assert_eq!(res_logical.meta.equivalence, DiffEquivalence::LogicalEqual);

    // Exact-byte mode reports Different when raw bytes differ across encodings.
    let res_exact = compute_diff(
        &dec_utf8.text,
        &dec_sjis.text,
        DiffOptions {
            require_exact_bytes: true,
            ..DiffOptions::default()
        },
        DiffBudget::default(),
        None,
        DiffContext {
            exact_bytes_equal: Some(dec_utf8.raw_sha256 == dec_sjis.raw_sha256),
            ..DiffContext::default()
        },
    );
    assert_eq!(res_exact.meta.equivalence, DiffEquivalence::Different);
}

#[test]
fn a2_invalid_bytes_and_binary_rejected_fail_closed() {
    // Invalid UTF-8 must be rejected (never silently replaced with U+FFFD).
    let invalid_utf8 = b"valid\n\xFF\xFE\x80\n";
    let err = decode_bytes_for_comparison(invalid_utf8, Some(Encoding::Utf8)).unwrap_err();
    assert!(matches!(
        err,
        DecodeCompareError::InvalidByteSequence {
            encoding: Encoding::Utf8,
            ..
        }
    ));

    // Binary input with NUL bytes must be rejected for text comparison.
    let binary = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
    assert!(looks_binary_for_diff(binary, None));
    assert_eq!(
        decode_bytes_for_comparison(binary, None),
        Err(DecodeCompareError::BinaryInput)
    );
    assert!(compare_raw_bytes_exact(binary, binary));
    assert!(!compare_raw_bytes_exact(
        binary,
        b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIEND"
    ));
}

#[test]
fn a2_unrepresentable_character_merge_rejected_fail_closed() {
    // Load a Shift_JIS file into App via OpenDocument, then try merging an emoji into it.
    let base = std::env::var_os("MOMIJI_EXTERNAL_TMP")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let tmp_dir = base.join(format!("momiji-a2-tests-{}", std::process::id()));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let sjis_path = tmp_dir.join("target_sjis.txt");
    let sjis_bytes = encode("日本語テスト\n", Encoding::ShiftJis, false, None).unwrap();
    std::fs::write(&sjis_path, &sjis_bytes).unwrap();

    let mut app = App::new();
    let opened = OpenDocument::load(&sjis_path, Some(Encoding::ShiftJis)).unwrap();
    let right_doc = app.attach_opened(opened).unwrap();
    let right_view = app.add_view(right_doc, Mode::Text).unwrap();

    // Left contains an emoji unrepresentable in Shift_JIS.
    let left_doc = app.create_document("日本語テスト🍁\n").unwrap();
    let left_view = app.add_view(left_doc, Mode::Text).unwrap();

    let mut session = DiffSession::new(
        DiffSideSource::AppView {
            view: left_view,
            read_only: false,
        },
        DiffSideSource::AppView {
            view: right_view,
            read_only: false,
        },
        DiffOptions::default(),
    );
    session.run_compare_sync(&app).unwrap();

    let err = session
        .apply_merge_to_app(
            &mut app,
            MergeDirection::LeftToRight,
            MergeSelection::AllHunks,
        )
        .unwrap_err();
    assert!(
        matches!(err, DiffSessionError::UnrepresentableInTarget(_)),
        "expected UnrepresentableInTarget, got {err:?}"
    );

    // Target document must remain completely unmodified on failure.
    let snap = app.snapshot(right_view).unwrap();
    assert_eq!(
        snap.text(BytePos(0)..BytePos(snap.byte_len())).unwrap(),
        "日本語テスト\n"
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn a2_unicode_grapheme_intraline_never_splits_clusters() {
    // Combining acute (e + U+0301), combining dakuten (か + U+3099), ZWJ emoji (👩‍💻),
    // IVS (葛 + U+E0100), fullwidth/halfwidth, and tabs.
    let left = "abc\te\u{0301} か\u{3099} 👩\u{200D}💻 葛\u{E0100} 全角Ａ\n";
    let right = "abc\te\u{0301} が 👩\u{200D}🔬 葛\u{E0101} 半角A\n";

    let res = compute_diff(
        left,
        right,
        DiffOptions::default(),
        DiffBudget::default(),
        None,
        DiffContext::default(),
    );
    assert!(res.meta.completeness.is_complete());
    assert_eq!(res.hunks.len(), 1);
    let row = &res.hunks[0].rows[0];
    assert!(!row.left_intraline.is_empty());
    assert!(!row.right_intraline.is_empty());

    let left_content = left.trim_end_matches('\n');
    let right_content = right.trim_end_matches('\n');

    let left_boundaries: Vec<usize> = left_content
        .grapheme_indices(true)
        .map(|(i, _)| i)
        .chain(std::iter::once(left_content.len()))
        .collect();
    let right_boundaries: Vec<usize> = right_content
        .grapheme_indices(true)
        .map(|(i, _)| i)
        .chain(std::iter::once(right_content.len()))
        .collect();

    for span in &row.left_intraline {
        assert!(left_content.is_char_boundary(span.range.start));
        assert!(left_content.is_char_boundary(span.range.end));
        assert!(
            left_boundaries.contains(&span.range.start)
                && left_boundaries.contains(&span.range.end),
            "left intraline span {:?} split a grapheme cluster",
            span.range
        );
    }
    for span in &row.right_intraline {
        assert!(right_content.is_char_boundary(span.range.start));
        assert!(right_content.is_char_boundary(span.range.end));
        assert!(
            right_boundaries.contains(&span.range.start)
                && right_boundaries.contains(&span.range.end),
            "right intraline span {:?} split a grapheme cluster",
            span.range
        );
    }
    assert!(
        row.left_intraline
            .iter()
            .any(|s| s.kind == IntralineKind::Changed)
    );
}

// ---------------------------------------------------------------------------
// 3. All 8 comparison options + equivalence + original text preservation
// ---------------------------------------------------------------------------

#[test]
fn a2_all_eight_options_and_whitespace_distinction() {
    // 1. ignore_case
    let d = compute_diff(
        "Hello World\n",
        "hello world\n",
        DiffOptions {
            ignore_case: true,
            ..DiffOptions::default()
        },
        DiffBudget::default(),
        None,
        DiffContext::default(),
    );
    assert!(d.hunks.is_empty());
    assert_eq!(d.meta.equivalence, DiffEquivalence::OptionsNormalizedEqual);

    // 2. ignore_trailing_whitespace
    let d = compute_diff(
        "foo   \t\n",
        "foo\n",
        DiffOptions {
            ignore_trailing_whitespace: true,
            ..DiffOptions::default()
        },
        DiffBudget::default(),
        None,
        DiffContext::default(),
    );
    assert!(d.hunks.is_empty());

    // 3 vs 4. ignore_whitespace_change vs ignore_all_whitespace (MUST differ!)
    let ws_change = compute_diff(
        "a  b\n",
        "ab\n",
        DiffOptions {
            ignore_whitespace_change: true,
            ..DiffOptions::default()
        },
        DiffBudget::default(),
        None,
        DiffContext::default(),
    );
    assert_eq!(
        ws_change.hunks.len(),
        1,
        "ignore_whitespace_change must NOT treat 'a  b' and 'ab' as equal"
    );

    let ws_change_eq = compute_diff(
        "a    b\n",
        "a\tb\n",
        DiffOptions {
            ignore_whitespace_change: true,
            ..DiffOptions::default()
        },
        DiffBudget::default(),
        None,
        DiffContext::default(),
    );
    assert!(
        ws_change_eq.hunks.is_empty(),
        "ignore_whitespace_change must treat 'a    b' and 'a\\tb' as equal"
    );

    let ws_all = compute_diff(
        "a  b\n",
        "ab\n",
        DiffOptions {
            ignore_all_whitespace: true,
            ..DiffOptions::default()
        },
        DiffBudget::default(),
        None,
        DiffContext::default(),
    );
    assert!(
        ws_all.hunks.is_empty(),
        "ignore_all_whitespace must treat 'a  b' and 'ab' as equal"
    );

    // 5. ignore_blank_lines
    let d = compute_diff(
        "a\n\n\nb\n",
        "a\nb\n",
        DiffOptions {
            ignore_blank_lines: true,
            ..DiffOptions::default()
        },
        DiffBudget::default(),
        None,
        DiffContext::default(),
    );
    assert!(d.hunks.is_empty());
    assert_eq!(d.meta.equivalence, DiffEquivalence::OptionsNormalizedEqual);

    // 6. ignore_line_endings
    let d = compute_diff(
        "a\r\nb\r",
        "a\nb\n",
        DiffOptions {
            ignore_line_endings: true,
            ..DiffOptions::default()
        },
        DiffBudget::default(),
        None,
        DiffContext::default(),
    );
    assert!(d.hunks.is_empty());

    // 7. ignore_bom
    let bom_off = compute_diff(
        "\u{FEFF}hello\n",
        "hello\n",
        DiffOptions::default(),
        DiffBudget::default(),
        None,
        DiffContext::default(),
    );
    assert_eq!(bom_off.hunks.len(), 1);
    let bom_on = compute_diff(
        "\u{FEFF}hello\n",
        "hello\n",
        DiffOptions {
            ignore_bom: true,
            ..DiffOptions::default()
        },
        DiffBudget::default(),
        None,
        DiffContext::default(),
    );
    assert!(bom_on.hunks.is_empty());

    // 8. require_exact_bytes with unsaved (unverified) buffer -> ExactBytesUnverified
    let unverified = compute_diff(
        "same\n",
        "same\n",
        DiffOptions {
            require_exact_bytes: true,
            ..DiffOptions::default()
        },
        DiffBudget::default(),
        None,
        DiffContext {
            exact_bytes_equal: None,
            ..DiffContext::default()
        },
    );
    assert_eq!(
        unverified.meta.equivalence,
        DiffEquivalence::ExactBytesUnverified
    );
}

#[test]
fn a2_merge_copies_original_text_and_preserves_ignored_differences() {
    // Line 0 differs only in case, internal whitespace amount, trailing whitespace, and CRLF (all ignored by options).
    // Line 1 actually differs ("OLD" vs "NEW").
    let mut app = App::new();
    let l_doc = app.create_document("Hello   World  \nNEW_VALUE\n").unwrap();
    let r_doc = app.create_document("hello world\r\nOLD_VALUE\n").unwrap();
    let l_view = app.add_view(l_doc, Mode::Text).unwrap();
    let r_view = app.add_view(r_doc, Mode::Text).unwrap();

    let opts = DiffOptions {
        ignore_case: true,
        ignore_whitespace_change: true,
        ignore_trailing_whitespace: true,
        ignore_line_endings: true,
        ..DiffOptions::default()
    };

    let mut session = DiffSession::new(
        DiffSideSource::AppView {
            view: l_view,
            read_only: false,
        },
        DiffSideSource::AppView {
            view: r_view,
            read_only: false,
        },
        opts,
    );
    let diff = session.run_compare_sync(&app).unwrap();
    assert_eq!(diff.hunks.len(), 1);
    assert_eq!(diff.hunks[0].left_lines, 1..2);
    assert_eq!(diff.hunks[0].right_lines, 1..2);

    // Apply L->R: line 0 on right MUST keep its original "hello world\r\n" untouched!
    session
        .apply_merge_to_app(
            &mut app,
            MergeDirection::LeftToRight,
            MergeSelection::SingleHunk(0),
        )
        .unwrap();

    let r_after = app.snapshot(r_view).unwrap();
    assert_eq!(
        r_after
            .text(BytePos(0)..BytePos(r_after.byte_len()))
            .unwrap(),
        "hello world\r\nNEW_VALUE\n"
    );
}

// ---------------------------------------------------------------------------
// 4. Merge Transaction, Undo/Redo, and N-A1-01 stale-rejection matrix
// ---------------------------------------------------------------------------

#[test]
fn a2_merge_single_multi_all_and_single_step_undo_redo() {
    let mut app = App::new();
    let l_doc = app
        .create_document("L0\ncommon1\nL2\ncommon2\nL4\n")
        .unwrap();
    let r_doc = app
        .create_document("R0\ncommon1\nR2\ncommon2\nR4\n")
        .unwrap();
    let l_view = app.add_view(l_doc, Mode::Text).unwrap();
    let r_view = app.add_view(r_doc, Mode::Text).unwrap();

    let mut session = DiffSession::new(
        DiffSideSource::AppView {
            view: l_view,
            read_only: false,
        },
        DiffSideSource::AppView {
            view: r_view,
            read_only: false,
        },
        DiffOptions::default(),
    );
    let diff = session.run_compare_sync(&app).unwrap();
    assert_eq!(diff.hunks.len(), 3);

    // Merge hunks 0 and 2 in a single atomic transaction.
    session
        .apply_merge_to_app(
            &mut app,
            MergeDirection::LeftToRight,
            MergeSelection::MultipleHunks(vec![2, 0]),
        )
        .unwrap();
    let r_snap = app.snapshot(r_view).unwrap();
    assert_eq!(
        r_snap.text(BytePos(0)..BytePos(r_snap.byte_len())).unwrap(),
        "L0\ncommon1\nR2\ncommon2\nL4\n"
    );

    // Single Undo must revert BOTH merged hunks atomically.
    app.dispatch(r_view, CommandId::Undo, CommandArgs::None)
        .unwrap();
    let r_undone = app.snapshot(r_view).unwrap();
    assert_eq!(
        r_undone
            .text(BytePos(0)..BytePos(r_undone.byte_len()))
            .unwrap(),
        "R0\ncommon1\nR2\ncommon2\nR4\n"
    );

    // Single Redo must restore BOTH merged hunks atomically.
    app.dispatch(r_view, CommandId::Redo, CommandArgs::None)
        .unwrap();
    let r_redone = app.snapshot(r_view).unwrap();
    assert_eq!(
        r_redone
            .text(BytePos(0)..BytePos(r_redone.byte_len()))
            .unwrap(),
        "L0\ncommon1\nR2\ncommon2\nL4\n"
    );
}

#[test]
fn a2_n_a1_01_stale_and_unsafe_merge_rejections() {
    let mut app = App::new();
    let l_doc = app.create_document("a\nb\n").unwrap();
    let r_doc = app.create_document("a\nX\n").unwrap();
    let l_view = app.add_view(l_doc, Mode::Text).unwrap();
    let r_view = app.add_view(r_doc, Mode::Text).unwrap();

    let mut session = DiffSession::new(
        DiffSideSource::AppView {
            view: l_view,
            read_only: false,
        },
        DiffSideSource::AppView {
            view: r_view,
            read_only: false,
        },
        DiffOptions::default(),
    );
    let diff = session.run_compare_sync(&app).unwrap().clone();

    let l_snap = app.snapshot(l_view).unwrap();
    let r_snap = app.snapshot(r_view).unwrap();
    let left_id = DiffSideIdentity {
        target_id: DiffTargetId::Document(l_snap.revision().document_id()),
        revision: Some(l_snap.revision()),
        read_only: false,
    };
    let right_id = DiffSideIdentity {
        target_id: DiffTargetId::Document(r_snap.revision().document_id()),
        revision: Some(r_snap.revision()),
        read_only: false,
    };

    // 1. Session ID mismatch
    let err = build_merge_transaction(
        &diff,
        &MergeRequest {
            session_id: Some(DiffSessionId(999_999)),
            expected_generation: diff.meta.compare_generation,
            expected_options: DiffOptions::default(),
            current_left: left_id,
            current_right: right_id,
            direction: MergeDirection::LeftToRight,
            selection: MergeSelection::AllHunks,
            left_snapshot: &l_snap,
            right_snapshot: &r_snap,
        },
    )
    .unwrap_err();
    assert_eq!(err, MergeError::SessionMismatch);

    // 2. Generation mismatch
    let err = build_merge_transaction(
        &diff,
        &MergeRequest {
            session_id: diff.meta.session_id,
            expected_generation: diff.meta.compare_generation + 1,
            expected_options: DiffOptions::default(),
            current_left: left_id,
            current_right: right_id,
            direction: MergeDirection::LeftToRight,
            selection: MergeSelection::AllHunks,
            left_snapshot: &l_snap,
            right_snapshot: &r_snap,
        },
    )
    .unwrap_err();
    assert_eq!(err, MergeError::StaleGeneration);

    // 3. Options changed
    let err = build_merge_transaction(
        &diff,
        &MergeRequest {
            session_id: diff.meta.session_id,
            expected_generation: diff.meta.compare_generation,
            expected_options: DiffOptions {
                ignore_case: true,
                ..DiffOptions::default()
            },
            current_left: left_id,
            current_right: right_id,
            direction: MergeDirection::LeftToRight,
            selection: MergeSelection::AllHunks,
            left_snapshot: &l_snap,
            right_snapshot: &r_snap,
        },
    )
    .unwrap_err();
    assert_eq!(err, MergeError::OptionsChanged);

    // 4. Target swapped
    let err = build_merge_transaction(
        &diff,
        &MergeRequest {
            session_id: diff.meta.session_id,
            expected_generation: diff.meta.compare_generation,
            expected_options: DiffOptions::default(),
            current_left: right_id,
            current_right: left_id,
            direction: MergeDirection::LeftToRight,
            selection: MergeSelection::AllHunks,
            left_snapshot: &r_snap,
            right_snapshot: &l_snap,
        },
    )
    .unwrap_err();
    assert_eq!(err, MergeError::TargetChanged);

    // 5. Self-merge (same DocumentId on both sides)
    let mut self_diff = diff.clone();
    self_diff.meta.right = self_diff.meta.left;
    let err = build_merge_transaction(
        &self_diff,
        &MergeRequest {
            session_id: self_diff.meta.session_id,
            expected_generation: self_diff.meta.compare_generation,
            expected_options: DiffOptions::default(),
            current_left: left_id,
            current_right: left_id,
            direction: MergeDirection::LeftToRight,
            selection: MergeSelection::AllHunks,
            left_snapshot: &l_snap,
            right_snapshot: &l_snap,
        },
    )
    .unwrap_err();
    assert_eq!(err, MergeError::SelfMergeNotAllowed);

    // 6. Read-only target rejected
    let mut ro_right = right_id;
    ro_right.read_only = true;
    let err = build_merge_transaction(
        &diff,
        &MergeRequest {
            session_id: diff.meta.session_id,
            expected_generation: diff.meta.compare_generation,
            expected_options: DiffOptions::default(),
            current_left: left_id,
            current_right: ro_right,
            direction: MergeDirection::LeftToRight,
            selection: MergeSelection::AllHunks,
            left_snapshot: &l_snap,
            right_snapshot: &r_snap,
        },
    )
    .unwrap_err();
    assert_eq!(err, MergeError::TargetReadOnly);

    // 7. Partial/incomplete diff result rejected
    let mut partial_diff = diff.clone();
    partial_diff.meta.completeness =
        DiffCompleteness::PartialLimitReached(DiffLimitReason::EditDistanceExceeded);
    let err = build_merge_transaction(
        &partial_diff,
        &MergeRequest {
            session_id: partial_diff.meta.session_id,
            expected_generation: partial_diff.meta.compare_generation,
            expected_options: DiffOptions::default(),
            current_left: left_id,
            current_right: right_id,
            direction: MergeDirection::LeftToRight,
            selection: MergeSelection::AllHunks,
            left_snapshot: &l_snap,
            right_snapshot: &r_snap,
        },
    )
    .unwrap_err();
    assert!(matches!(err, MergeError::ResultNotMergeable(_)));

    // 8. Overlapping/invalid hunk ranges rejected
    let mut overlap_diff = diff.clone();
    let mut h1 = overlap_diff.hunks[0].clone();
    h1.id = 1;
    overlap_diff.hunks.push(h1);
    let err = build_merge_transaction(
        &overlap_diff,
        &MergeRequest {
            session_id: overlap_diff.meta.session_id,
            expected_generation: overlap_diff.meta.compare_generation,
            expected_options: DiffOptions::default(),
            current_left: left_id,
            current_right: right_id,
            direction: MergeDirection::LeftToRight,
            selection: MergeSelection::AllHunks,
            left_snapshot: &l_snap,
            right_snapshot: &r_snap,
        },
    )
    .unwrap_err();
    assert_eq!(err, MergeError::OverlappingOrInvalidRange);

    // 9. Revision mismatch after editing target document in App (must leave document untouched)
    let edit_tx = Transaction {
        edits: vec![Edit {
            range: BytePos(0)..BytePos(0),
            replacement: "edited\n".into(),
        }],
        selections: None,
    };
    app.apply_checked_transaction(r_view, r_snap.revision(), edit_tx)
        .unwrap();
    let err = session
        .apply_merge_to_app(
            &mut app,
            MergeDirection::LeftToRight,
            MergeSelection::AllHunks,
        )
        .unwrap_err();
    assert!(matches!(
        err,
        DiffSessionError::Merge(MergeError::StaleRevision)
    ));
    let after = app.snapshot(r_view).unwrap();
    assert_eq!(
        after.text(BytePos(0)..BytePos(after.byte_len())).unwrap(),
        "edited\na\nX\n"
    );

    // 10. Session options change invalidates merge until recomputed
    session.set_options(DiffOptions {
        ignore_case: true,
        ..DiffOptions::default()
    });
    let err = session
        .apply_merge_to_app(
            &mut app,
            MergeDirection::LeftToRight,
            MergeSelection::AllHunks,
        )
        .unwrap_err();
    assert!(matches!(
        err,
        DiffSessionError::Merge(MergeError::StaleGeneration)
    ));
}

// ---------------------------------------------------------------------------
// 5. Async background diff, cancel + real worker stop, stale out-of-order rejection,
//    and N-A1-02 resource budget enforcement
// ---------------------------------------------------------------------------

#[test]
fn a2_async_cancel_real_worker_stop_recompute_and_stale_rejection() {
    let mut app = App::new();
    // Large enough to keep worker busy briefly during cancel test.
    let mut left_text = String::with_capacity(512 * 1024);
    let mut right_text = String::with_capacity(512 * 1024);
    for i in 0..8_000 {
        left_text.push_str(&format!("left_line_{i:05}_payload_data\n"));
        right_text.push_str(&format!("right_line_{i:05}_different_data\n"));
    }

    let l_doc = app.create_document(&left_text).unwrap();
    let r_doc = app.create_document(&right_text).unwrap();
    let l_view = app.add_view(l_doc, Mode::Text).unwrap();
    let r_view = app.add_view(r_doc, Mode::Text).unwrap();

    let mut session = DiffSession::new(
        DiffSideSource::AppView {
            view: l_view,
            read_only: false,
        },
        DiffSideSource::AppView {
            view: r_view,
            read_only: false,
        },
        DiffOptions::default(),
    );

    // Start async compare and cancel + wait for ACTUAL worker stop.
    let gen1 = session.schedule_compare(&app).unwrap();
    assert_eq!(gen1, 1);
    let stop_elapsed = session.cancel_and_wait_worker();
    assert!(
        stop_elapsed < Duration::from_secs(2),
        "worker did not stop promptly: {stop_elapsed:?}"
    );

    // Out-of-order stale result injection (old generation) MUST be rejected.
    let stale_result = DiffResult {
        meta: compute_diff(
            "a\n",
            "b\n",
            DiffOptions::default(),
            DiffBudget::default(),
            None,
            DiffContext {
                session_id: Some(session.id()),
                compare_generation: gen1,
                left: None,
                right: None,
                exact_bytes_equal: None,
            },
        )
        .meta,
        hunks: Vec::new(),
        left_line_count: 1,
        right_line_count: 1,
    };
    assert!(!session.try_accept_result(&app, stale_result).unwrap());
    assert!(session.stale_results_dropped() >= 1);

    // Recompute on small updated text and verify completion.
    let small_l = app.create_document("a\nb\nc\n").unwrap();
    let small_r = app.create_document("a\nB\nc\n").unwrap();
    let sv_l = app.add_view(small_l, Mode::Text).unwrap();
    let sv_r = app.add_view(small_r, Mode::Text).unwrap();
    session.set_sides(
        DiffSideSource::AppView {
            view: sv_l,
            read_only: false,
        },
        DiffSideSource::AppView {
            view: sv_r,
            read_only: false,
        },
    );

    // Rapid consecutive schedule calls must keep pending queue bounded (<= 1).
    for _ in 0..10 {
        session.schedule_compare(&app).unwrap();
        assert!(session.pending_queue_len() <= 1);
    }

    let latest = session
        .wait_for_latest(&app, Duration::from_secs(5))
        .unwrap()
        .expect("latest diff result");
    assert!(latest.meta.completeness.is_complete());
    assert_eq!(latest.hunks.len(), 1);

    // Close session stops workers and rejects further operations.
    session.close();
    assert!(session.is_closed());
    assert!(matches!(
        session.schedule_compare(&app),
        Err(DiffSessionError::SessionClosed)
    ));
}

#[test]
fn a2_n_a1_02_resource_budgets_enforced_even_on_small_inputs() {
    // 1. Step budget exceeded on a small input -> BudgetExceeded (never Complete).
    let left = (0..50).map(|i| format!("L{i}\n")).collect::<String>();
    let right = (0..50).map(|i| format!("R{i}\n")).collect::<String>();
    let res = compute_diff(
        &left,
        &right,
        DiffOptions::default(),
        DiffBudget {
            max_steps: 20,
            ..DiffBudget::default()
        },
        None,
        DiffContext::default(),
    );
    assert_eq!(
        res.meta.completeness,
        DiffCompleteness::BudgetExceeded(DiffLimitReason::StepBudgetExceeded)
    );
    assert!(!res.meta.completeness.is_complete());
    assert!(!res.meta.completeness.is_merge_safe());

    // 2. Memory budget exceeded -> BudgetExceeded.
    let res_mem = compute_diff(
        &left,
        &right,
        DiffOptions::default(),
        DiffBudget {
            max_memory_bytes: 128,
            ..DiffBudget::default()
        },
        None,
        DiffContext::default(),
    );
    assert_eq!(
        res_mem.meta.completeness,
        DiffCompleteness::BudgetExceeded(DiffLimitReason::MemoryBudgetExceeded)
    );

    // 3. Edit distance cap D_max exceeded -> PartialLimitReached (never Complete).
    let res_dmax = compute_diff(
        &left,
        &right,
        DiffOptions::default(),
        DiffBudget {
            max_edit_distance: 2,
            ..DiffBudget::default()
        },
        None,
        DiffContext::default(),
    );
    assert_eq!(
        res_dmax.meta.completeness,
        DiffCompleteness::PartialLimitReached(DiffLimitReason::EditDistanceExceeded)
    );
    assert!(!res_dmax.meta.completeness.is_merge_safe());

    // 4. Line count cap exceeded -> BudgetExceeded.
    let res_lines = compute_diff(
        &left,
        &right,
        DiffOptions::default(),
        DiffBudget {
            max_lines: 10,
            ..DiffBudget::default()
        },
        None,
        DiffContext::default(),
    );
    assert_eq!(
        res_lines.meta.completeness,
        DiffCompleteness::BudgetExceeded(DiffLimitReason::LineCountExceeded)
    );

    // 5. Hunk count cap exceeded -> PartialLimitReached.
    let many_hunks_l = (0..20)
        .map(|i| format!("same_{i}\nleft_{i}\n"))
        .collect::<String>();
    let many_hunks_r = (0..20)
        .map(|i| format!("same_{i}\nright_{i}\n"))
        .collect::<String>();
    let res_hunks = compute_diff(
        &many_hunks_l,
        &many_hunks_r,
        DiffOptions::default(),
        DiffBudget {
            max_hunks: 3,
            ..DiffBudget::default()
        },
        None,
        DiffContext::default(),
    );
    assert_eq!(
        res_hunks.meta.completeness,
        DiffCompleteness::PartialLimitReached(DiffLimitReason::HunkCountExceeded)
    );
    assert_eq!(res_hunks.hunks.len(), 3);

    // 6. Huge single line -> intraline safely skipped without panic or stack overflow.
    let huge_l = format!("{}\n", "あ".repeat(10_000));
    let huge_r = format!("{}い\n", "あ".repeat(10_000));
    let res_huge = compute_diff(
        &huge_l,
        &huge_r,
        DiffOptions::default(),
        DiffBudget {
            max_graphemes_per_line: 1_024,
            ..DiffBudget::default()
        },
        None,
        DiffContext::default(),
    );
    assert!(res_huge.meta.completeness.is_complete());
    assert_eq!(res_huge.hunks.len(), 1);
    assert!(res_huge.hunks[0].intraline_truncated);
    assert_eq!(res_huge.meta.stats.intraline_pairs_skipped, 1);

    // 7. Pre-set cancel flag -> Cancelled immediately.
    let cancel = Arc::new(AtomicBool::new(true));
    let res_cancel = compute_diff(
        &left,
        &right,
        DiffOptions::default(),
        DiffBudget::default(),
        Some(&cancel),
        DiffContext::default(),
    );
    assert_eq!(res_cancel.meta.completeness, DiffCompleteness::Cancelled);
}

// ---------------------------------------------------------------------------
// 6. Engine performance & cancel-stop benchmark test
//    (Runs lightweight sanity in default `cargo test`, full 1 MiB / 10 MiB / 64 MiB
//     benchmark when `MOMIJI_A2_PERF=1` is set under `--release`.)
// ---------------------------------------------------------------------------

fn generate_synthetic_source(
    target_bytes: usize,
    modify_every_n_lines: usize,
) -> (String, String, usize) {
    let mut left = String::with_capacity(target_bytes + 128);
    let mut right = String::with_capacity(target_bytes + 128);
    let mut line_idx = 0usize;
    while left.len() < target_bytes {
        let base = format!(
            "fn process_record_{line_idx:06}(input: &str) -> usize {{ input.len() + {line_idx} }}\n"
        );
        left.push_str(&base);
        if modify_every_n_lines > 0 && line_idx.is_multiple_of(modify_every_n_lines) {
            right.push_str(&format!(
                "fn process_record_{line_idx:06}(input: &str) -> usize {{ input.len() + {} }}\n",
                line_idx + 1
            ));
        } else {
            right.push_str(&base);
        }
        line_idx += 1;
    }
    (left, right, line_idx)
}

#[test]
fn a2_engine_performance_and_cancel_benchmark() {
    let full_perf = std::env::var("MOMIJI_A2_PERF").ok().as_deref() == Some("1");

    if !full_perf {
        // Lightweight verification in regular test runs (keeps 0 ignored / 0 skip).
        let (l, r, _) = generate_synthetic_source(64 * 1024, 50);
        let res = compute_diff(
            &l,
            &r,
            DiffOptions::default(),
            DiffBudget::default(),
            None,
            DiffContext::default(),
        );
        assert!(res.meta.completeness.is_complete());
        return;
    }

    // 1. 1 MiB x 2 complete diff (5 trials, p95 <= 150 ms)
    let (l1, r1, lines1) = generate_synthetic_source(1024 * 1024, 100);
    let mut times_1m = Vec::new();
    for _ in 0..5 {
        let t0 = Instant::now();
        let res = compute_diff(
            &l1,
            &r1,
            DiffOptions::default(),
            DiffBudget::default(),
            None,
            DiffContext::default(),
        );
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(
            res.meta.completeness.is_complete(),
            "1 MiB diff must be Complete, got {:?}",
            res.meta.completeness
        );
        times_1m.push(elapsed_ms);
    }
    let raw_1m = times_1m.clone();
    times_1m.sort_by(|a, b| a.total_cmp(b));
    let med_1m = times_1m[times_1m.len() / 2];
    let p95_1m = times_1m[times_1m.len() - 1];
    eprintln!(
        "[A2-PERF] 1MiB x 2 ({} bytes, {} lines, 1% diff, UTF-8, default opts): trials={raw_1m:?} median={:.2}ms p95/max={:.2}ms (Complete)",
        l1.len(),
        lines1,
        med_1m,
        p95_1m
    );
    assert!(p95_1m <= 150.0, "1 MiB p95 {p95_1m:.2}ms exceeded 150ms");

    // 2. 10 MiB x 2 background diff (5 trials, p95 <= 800 ms)
    let (l10, r10, lines10) = generate_synthetic_source(10 * 1024 * 1024, 200);
    let mut times_10m = Vec::new();
    for _ in 0..5 {
        let t0 = Instant::now();
        let res = compute_diff(
            &l10,
            &r10,
            DiffOptions::default(),
            DiffBudget::default(),
            None,
            DiffContext::default(),
        );
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(
            res.meta.completeness.is_complete(),
            "10 MiB diff must be Complete, got {:?}",
            res.meta.completeness
        );
        times_10m.push(elapsed_ms);
    }
    let raw_10m = times_10m.clone();
    times_10m.sort_by(|a, b| a.total_cmp(b));
    let med_10m = times_10m[times_10m.len() / 2];
    let p95_10m = times_10m[times_10m.len() - 1];
    eprintln!(
        "[A2-PERF] 10MiB x 2 ({} bytes, {} lines, 0.5% diff, UTF-8, default opts): trials={raw_10m:?} median={:.2}ms p95/max={:.2}ms (Complete)",
        l10.len(),
        lines10,
        med_10m,
        p95_10m
    );
    assert!(p95_10m <= 800.0, "10 MiB p95 {p95_10m:.2}ms exceeded 800ms");

    // 3. 64 MiB cancel response (wait until worker starts, measure accept vs real worker stop <= 200 ms)
    let (l64, r64, lines64) = generate_synthetic_source(64 * 1024 * 1024, 5);
    let started = Arc::new(AtomicBool::new(false));
    let started_worker = Arc::clone(&started);
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_worker = Arc::clone(&cancel);
    let handle = std::thread::spawn(move || {
        started_worker.store(true, Ordering::Release);
        compute_diff(
            &l64,
            &r64,
            DiffOptions::default(),
            DiffBudget::default(),
            Some(&cancel_worker),
            DiffContext::default(),
        )
    });
    while !started.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
    std::thread::sleep(Duration::from_millis(15));
    let t_cancel = Instant::now();
    cancel.store(true, Ordering::Relaxed);
    let accept_ms = t_cancel.elapsed().as_secs_f64() * 1000.0;
    let cancelled_res = handle.join().expect("worker join");
    let stop_ms = t_cancel.elapsed().as_secs_f64() * 1000.0;
    eprintln!(
        "[A2-PERF] 64MiB cancel ({} lines, 20% diff): cancel_accept={:.4}ms worker_stop={:.2}ms completeness={:?}",
        lines64, accept_ms, stop_ms, cancelled_res.meta.completeness
    );
    assert_eq!(cancelled_res.meta.completeness, DiffCompleteness::Cancelled);
    assert!(
        stop_ms <= 200.0,
        "64 MiB cancel worker stop {stop_ms:.2}ms exceeded 200ms"
    );
}
