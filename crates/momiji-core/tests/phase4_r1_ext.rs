// SPDX-License-Identifier: Apache-2.0

//! Phase 4-R1 & Phase 4-EXT core regression tests:
//! - B-01: Replace-all & find-next/prev beyond 50,000 matches, resource cap, cancel, single Undo
//! - B-02: Context-preserving regex captures (word/line boundaries, zero-width, selection, literal)
//! - NB-01: Display-capped match scan vs truncation flag
//! - Phase 4-EXT: Line-oriented Simple Grep (matching, non-matching, dedup, order, EOLs, Unicode, scope)
//! - B-06: S15, S22, S38, S39/S46, S45, S47, S64 core features

use std::path::Path;
use std::sync::atomic::AtomicBool;

use momiji_core::phase4_extras::{
    DiffLineKind, ReferenceError, ReferenceTarget, auto_indent_newline_transaction,
    complete_prefix, compute_line_diff, extract_outline, extract_safe_reference,
    format_copy_colored_html, format_copy_quoted, format_copy_with_line_numbers,
};
use momiji_core::search::{DEFAULT_DISPLAY_MAX_MATCHES, DEFAULT_REPLACE_MAX_EDITS};
use momiji_core::syntax::{CustomHighlightRule, FileType, TokenKind, highlight_line_with_rules};
use momiji_core::{
    BytePos, Document, ExtractMode, SearchError, SearchOptions, SearchQuery, Selection,
};

#[test]
fn b01_replace_all_over_50000_matches_and_single_undo_redo() {
    // 50,005 occurrences including Japanese characters
    let count_target = 50_005usize;
    let initial: String = (0..count_target).map(|_| "花x ").collect();
    let mut doc = Document::new(&initial);
    let snap = doc.snapshot();
    let query = SearchQuery::compile("花x", SearchOptions::default()).unwrap();

    let (tx, replaced) = query
        .replace_all_transaction(&snap, None, "紅葉Y", DEFAULT_REPLACE_MAX_EDITS)
        .unwrap();
    assert_eq!(replaced, count_target);
    let rev = doc.revision();
    doc.apply(tx, rev).unwrap();

    let after = doc.snapshot();
    assert!(
        !after
            .text(BytePos(0)..BytePos(after.byte_len()))
            .unwrap()
            .contains("花x")
    );
    assert_eq!(
        after
            .text(BytePos(0)..BytePos(after.byte_len()))
            .unwrap()
            .matches("紅葉Y")
            .count(),
        count_target
    );

    // Single Undo restores all 50,005 replacements atomically.
    doc.undo().unwrap();
    let undone = doc.snapshot();
    assert_eq!(
        undone.text(BytePos(0)..BytePos(undone.byte_len())).unwrap(),
        initial
    );

    // Single Redo reapplies all 50,005 replacements.
    doc.redo().unwrap();
    let redone = doc.snapshot();
    assert_eq!(
        redone
            .text(BytePos(0)..BytePos(redone.byte_len()))
            .unwrap()
            .matches("紅葉Y")
            .count(),
        count_target
    );
}

#[test]
fn b01_find_next_and_previous_work_beyond_50000_matches() {
    let n = 50_010usize;
    let text: String = (0..n).map(|_| "ab ").collect();
    let doc = Document::new(&text);
    let snap = doc.snapshot();
    let query = SearchQuery::compile(
        "ab",
        SearchOptions {
            wrap_around: true,
            ..Default::default()
        },
    )
    .unwrap();

    // Jump directly past the 50,005th match (each "ab " is 3 bytes).
    let pos_50005 = BytePos(50_005 * 3);
    let next = query.find_next(&snap, pos_50005, None).unwrap().unwrap();
    assert_eq!(next.range, pos_50005..BytePos(pos_50005.0 + 2));

    // Previous from 50,005th match lands on 50,004th match.
    let prev = query
        .find_previous(&snap, pos_50005, None)
        .unwrap()
        .unwrap();
    let pos_50004 = BytePos(50_004 * 3);
    assert_eq!(prev.range, pos_50004..BytePos(pos_50004.0 + 2));

    // Wrap-around from past end lands on first match.
    let wrapped = query
        .find_next(&snap, BytePos(snap.byte_len()), None)
        .unwrap()
        .unwrap();
    assert_eq!(wrapped.range, BytePos(0)..BytePos(2));
}

#[test]
fn b01_replace_all_resource_limit_and_cancel_never_return_partial_success() {
    let text = "a ".repeat(200);
    let doc = Document::new(&text);
    let snap = doc.snapshot();
    let query = SearchQuery::compile("a", SearchOptions::default()).unwrap();

    let err = query
        .replace_all_transaction(&snap, None, "b", 50)
        .unwrap_err();
    assert_eq!(err, SearchError::ResourceLimitExceeded { limit: 50 });

    let cancel = AtomicBool::new(true);
    let err = query
        .replace_all_with_control(&snap, None, "b", 1_000, Some(&cancel))
        .unwrap_err();
    assert_eq!(err, SearchError::Cancelled);
}

#[test]
fn nb01_display_cap_distinguishes_exact_count_from_truncated() {
    let text = "hit ".repeat(DEFAULT_DISPLAY_MAX_MATCHES + 50);
    let doc = Document::new(&text);
    let snap = doc.snapshot();
    let query = SearchQuery::compile("hit", SearchOptions::default()).unwrap();

    let scan = query
        .find_all_with_control(&snap, None, DEFAULT_DISPLAY_MAX_MATCHES, None)
        .unwrap();
    assert_eq!(scan.matches.len(), DEFAULT_DISPLAY_MAX_MATCHES);
    assert_eq!(scan.total_count, DEFAULT_DISPLAY_MAX_MATCHES);
    assert!(scan.truncated);
    assert!(!scan.cancelled);

    let small_doc = Document::new("hit hit hit");
    let small_scan = query
        .find_all_with_control(
            &small_doc.snapshot(),
            None,
            DEFAULT_DISPLAY_MAX_MATCHES,
            None,
        )
        .unwrap();
    assert_eq!(small_scan.total_count, 3);
    assert!(!small_scan.truncated);
}

#[test]
fn b02_regex_replace_preserves_context_word_and_line_boundaries() {
    // Word boundary + line start/end + capture group + Japanese
    let text = "foo foobar\nfoo bar\n日本語 foo\n";
    let mut doc = Document::new(text);
    let snap = doc.snapshot();
    let opts = SearchOptions {
        regex: true,
        case_sensitive: true,
        ..Default::default()
    };

    // Match `foo` only at start of line (`^(foo)`):
    let q_line = SearchQuery::compile("^(foo)", opts).unwrap();
    // Single replace on second line's `foo` (byte 11..14) MUST succeed in full context.
    let tx_one = q_line
        .replace_one_in_scope(&snap, BytePos(11)..BytePos(14), None, "[$1]")
        .unwrap()
        .expect("line-start anchor must match in document context");
    assert_eq!(tx_one.edits[0].replacement, "[foo]");

    // Single replace on `foo` after `日本語 ` MUST return None because it is not at line start!
    let jp_foo_start = text.rfind("foo").unwrap();
    let tx_none = q_line
        .replace_one_in_scope(
            &snap,
            BytePos(jp_foo_start)..BytePos(jp_foo_start + 3),
            None,
            "[$1]",
        )
        .unwrap();
    assert!(tx_none.is_none());

    // Replace-all with `\b(foo)\b` must NOT touch `foobar`.
    let q_word = SearchQuery::compile(r"\b(foo)\b", opts).unwrap();
    let (tx_all, count) = q_word
        .replace_all_transaction(&snap, None, "<$1>", DEFAULT_REPLACE_MAX_EDITS)
        .unwrap();
    assert_eq!(count, 3);
    let rev = doc.revision();
    doc.apply(tx_all, rev).unwrap();
    let out = doc.snapshot();
    assert_eq!(
        out.text(BytePos(0)..BytePos(out.byte_len())).unwrap(),
        "<foo> foobar\n<foo> bar\n日本語 <foo>\n"
    );

    // Zero-width regex `^` replace-all inserts prefix once per line without infinite loop.
    let q_zero = SearchQuery::compile("^", opts).unwrap();
    let mut doc2 = Document::new("a\nb");
    let (tx_z, z_count) = q_zero
        .replace_all_transaction(&doc2.snapshot(), None, "> ", DEFAULT_REPLACE_MAX_EDITS)
        .unwrap();
    assert_eq!(z_count, 2);
    let rev2 = doc2.revision();
    doc2.apply(tx_z, rev2).unwrap();
    let out2 = doc2.snapshot();
    assert_eq!(
        out2.text(BytePos(0)..BytePos(out2.byte_len())).unwrap(),
        "> a\n> b"
    );

    // Literal search MUST NOT interpret `$1` as capture expansion.
    let q_lit = SearchQuery::compile("foo", SearchOptions::default()).unwrap();
    let mut doc3 = Document::new("foo");
    let (tx_lit, _) = q_lit
        .replace_all_transaction(&doc3.snapshot(), None, "$1-$0", DEFAULT_REPLACE_MAX_EDITS)
        .unwrap();
    let rev3 = doc3.revision();
    doc3.apply(tx_lit, rev3).unwrap();
    assert_eq!(
        doc3.snapshot()
            .text(BytePos(0)..BytePos(doc3.snapshot().byte_len()))
            .unwrap(),
        "$1-$0"
    );

    // Unsupported regex features (backreference, lookaround) are cleanly rejected.
    assert!(matches!(
        SearchQuery::compile(r"(a)\1", opts),
        Err(SearchError::InvalidRegex(_))
    ));
    assert!(matches!(
        SearchQuery::compile(r"(?=foo)", opts),
        Err(SearchError::InvalidRegex(_))
    ));
}

#[test]
fn ext_simple_grep_matching_non_matching_regex_dedup_eols_unicode_and_scope() {
    let log = "\
2026-11-29 INFO Service started\n\
2026-11-29 ERROR Connection failed ERROR twice\r\n\
2026-11-29 WARN Retry scheduled\r\
2026-11-29 ERROR 日本語テスト 🇯🇵 e\u{0301}\n\
2026-11-29 INFO Service stopped";

    let doc = Document::new(log);
    let snap = doc.snapshot();

    // 1. Literal matching lines: dedups multiple hits on line 2, preserves original order & mixed EOLs.
    let q_err = SearchQuery::compile("ERROR", SearchOptions::default()).unwrap();
    let m = q_err
        .extract_lines(
            &snap,
            None,
            ExtractMode::MatchingLines,
            1000,
            1024 * 1024,
            None,
        )
        .unwrap();
    assert_eq!(m.total_matched_lines, 2);
    assert_eq!(m.lines[0].line.0, 1);
    assert_eq!(m.lines[0].match_ranges.len(), 2);
    assert_eq!(m.lines[0].line_ending, "\r\n");
    assert_eq!(m.lines[1].line.0, 3);
    assert_eq!(m.lines[1].line_ending, "\n");
    assert_eq!(
        m.to_output_text(),
        "2026-11-29 ERROR Connection failed ERROR twice\r\n2026-11-29 ERROR 日本語テスト 🇯🇵 e\u{0301}\n"
    );

    // 2. Non-matching lines: preserves CR and no-trailing-EOL on last line.
    let nm = q_err
        .extract_lines(
            &snap,
            None,
            ExtractMode::NonMatchingLines,
            1000,
            1024 * 1024,
            None,
        )
        .unwrap();
    assert_eq!(nm.total_matched_lines, 3);
    assert_eq!(
        nm.to_output_text(),
        "2026-11-29 INFO Service started\n2026-11-29 WARN Retry scheduled\r2026-11-29 INFO Service stopped"
    );

    // 3. Regex ERROR|WARN
    let q_re = SearchQuery::compile(
        "ERROR|WARN",
        SearchOptions {
            regex: true,
            ..Default::default()
        },
    )
    .unwrap();
    let m_re = q_re
        .extract_lines(
            &snap,
            None,
            ExtractMode::MatchingLines,
            1000,
            1024 * 1024,
            None,
        )
        .unwrap();
    assert_eq!(m_re.total_matched_lines, 3);

    // 4. Scoped extraction (only lines 0..2).
    let scope_end = log.find("2026-11-29 WARN").unwrap();
    let scoped = q_err
        .extract_lines(
            &snap,
            Some(BytePos(0)..BytePos(scope_end)),
            ExtractMode::MatchingLines,
            1000,
            1024 * 1024,
            None,
        )
        .unwrap();
    assert_eq!(scoped.total_matched_lines, 1);
    assert_eq!(scoped.lines[0].line.0, 1);

    // 5. Truncation and cancellation flags.
    let trunc = q_re
        .extract_lines(
            &snap,
            None,
            ExtractMode::MatchingLines,
            1,
            1024 * 1024,
            None,
        )
        .unwrap();
    assert!(trunc.truncated);
    assert_eq!(trunc.lines.len(), 1);

    let cancel = AtomicBool::new(true);
    let canc = q_re
        .extract_lines(
            &snap,
            None,
            ExtractMode::MatchingLines,
            1000,
            1024 * 1024,
            Some(&cancel),
        )
        .unwrap();
    assert!(canc.cancelled);

    // 6. Zero-width regex `^` matches all lines including empty lines.
    let doc_empty = Document::new("a\n\nb");
    let q_z = SearchQuery::compile(
        "^",
        SearchOptions {
            regex: true,
            ..Default::default()
        },
    )
    .unwrap();
    let z = q_z
        .extract_lines(
            &doc_empty.snapshot(),
            None,
            ExtractMode::MatchingLines,
            100,
            1024,
            None,
        )
        .unwrap();
    assert_eq!(z.total_matched_lines, 3);
}

#[test]
fn b06_core_extras_s15_s22_s38_s39_s45_s46_s47_s64() {
    // S15: Auto-indent newline for Python (`:`)
    let mut py = Document::new("def greet():");
    let tx = auto_indent_newline_transaction(
        &py.snapshot(),
        &[Selection::caret(BytePos(12))],
        "\n",
        4,
        true,
        FileType::Python,
    )
    .unwrap();
    let rev = py.revision();
    py.apply(tx, rev).unwrap();
    assert_eq!(
        py.snapshot()
            .text(BytePos(0)..BytePos(py.snapshot().byte_len()))
            .unwrap(),
        "def greet():\n    "
    );

    // S22: Copy with line numbers, quoted, and escaped colored HTML
    let sample = Document::new("fn main() { let x = \"<script>&\"; }\n");
    let snap = sample.snapshot();
    assert!(
        format_copy_with_line_numbers(&snap, None)
            .unwrap()
            .starts_with("   1: fn main()")
    );
    assert!(
        format_copy_quoted(&snap, None, "> ")
            .unwrap()
            .starts_with("> fn main()")
    );
    let html = format_copy_colored_html(&snap, None, FileType::Rust).unwrap();
    assert!(html.contains("&lt;script&gt;&amp;"));
    assert!(!html.contains("<script>"));

    // S38: Simple line diff
    let left = Document::new("a\nb\nc\n");
    let right = Document::new("a\nx\nc\nd\n");
    let diff = compute_line_diff(&left.snapshot(), &right.snapshot(), 100);
    assert_eq!(diff.removed, 1);
    assert_eq!(diff.added, 2);
    assert!(
        diff.entries
            .iter()
            .any(|e| e.kind == DiffLineKind::Added && e.text == "x")
    );

    // S39 / S46: Outline extraction (Python & Rust & Markdown)
    let py_src = Document::new("class App:\n    def run(self):\n        pass\n");
    let py_out = extract_outline(&py_src.snapshot(), FileType::Python);
    assert_eq!(py_out.len(), 2);
    assert_eq!(py_out[0].kind, "class");
    assert_eq!(py_out[1].kind, "def");

    // S45: Custom regex highlight rule
    let rule = CustomHighlightRule::compile("TODO|FIXME", TokenKind::RegexHighlight).unwrap();
    let spans = highlight_line_with_rules("// TODO fix", FileType::PlainText, &[rule]);
    assert!(spans.iter().any(|s| s.kind == TokenKind::RegexHighlight));

    // S47: Local word completion
    let comp_doc = Document::new("let momiji_editor = 1;\nmom");
    let (prefix, cands) = complete_prefix(
        &comp_doc.snapshot(),
        BytePos(comp_doc.snapshot().byte_len()),
        FileType::Rust,
        &["momiji_extra".into()],
        10,
    )
    .unwrap();
    assert_eq!(prefix, "mom");
    assert!(cands.contains(&"momiji_editor".to_owned()));
    assert!(cands.contains(&"momiji_extra".to_owned()));

    // S64: Safe URL & relative path validation
    let link_doc =
        Document::new("https://example.com javascript:alert(1) ../secret.txt docs/readme.md");
    let lsnap = link_doc.snapshot();
    assert_eq!(
        extract_safe_reference(&lsnap, BytePos(5), None),
        Ok(Some(ReferenceTarget::Url("https://example.com".into())))
    );
    let js_pos = BytePos("https://example.com ".len() + 3);
    assert_eq!(
        extract_safe_reference(&lsnap, js_pos, None),
        Err(ReferenceError::DisallowedScheme("javascript".into()))
    );
    let trav_pos = BytePos("https://example.com javascript:alert(1) ".len() + 2);
    assert_eq!(
        extract_safe_reference(&lsnap, trav_pos, Some(Path::new("/tmp/root"))),
        Err(ReferenceError::PathTraversal)
    );
    let ok_rel = BytePos(lsnap.byte_len() - 2);
    assert!(matches!(
        extract_safe_reference(&lsnap, ok_rel, Some(Path::new("/tmp/root"))),
        Ok(Some(ReferenceTarget::RelativeFile(_)))
    ));
}
