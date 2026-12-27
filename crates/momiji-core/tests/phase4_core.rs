// SPDX-License-Identifier: Apache-2.0

use std::path::Path;

use momiji_core::ops::{
    LineOp, TextTransform, matching_bracket, next_word_boundary, plan_line_op, plan_text_transform,
    previous_word_boundary,
};
use momiji_core::search::{DEFAULT_MAX_MATCHES, SearchError, SearchOptions, SearchQuery};
use momiji_core::syntax::{FileType, TokenKind, highlight_line};
use momiji_core::{BytePos, Document, Selection};

fn text_of(doc: &Document) -> String {
    doc.snapshot().chunks().collect()
}

fn apply_line(doc: &mut Document, op: LineOp) {
    let rev = doc.revision();
    let tx = plan_line_op(&doc.snapshot(), doc.selections(), op).unwrap();
    doc.apply(tx, rev).unwrap();
}

fn apply_transform(doc: &mut Document, tf: TextTransform) {
    let rev = doc.revision();
    let tx = plan_text_transform(&doc.snapshot(), doc.selections(), tf).unwrap();
    doc.apply(tx, rev).unwrap();
}

#[test]
fn line_ops_preserve_mixed_newlines_and_support_undo_redo() {
    let mut doc = Document::new("alpha\r\nbeta\ngamma");
    doc.set_selections(vec![Selection::caret(BytePos(0))])
        .unwrap();
    apply_line(&mut doc, LineOp::Duplicate);
    assert_eq!(text_of(&doc), "alpha\r\nalpha\r\nbeta\ngamma");

    doc.undo().unwrap();
    assert_eq!(text_of(&doc), "alpha\r\nbeta\ngamma");
    doc.redo().unwrap();
    assert_eq!(text_of(&doc), "alpha\r\nalpha\r\nbeta\ngamma");

    // Delete duplicated second line
    doc.set_selections(vec![Selection::caret(BytePos(7))])
        .unwrap();
    apply_line(&mut doc, LineOp::Delete);
    assert_eq!(text_of(&doc), "alpha\r\nbeta\ngamma");

    // Move first line down, then back up
    doc.set_selections(vec![Selection::caret(BytePos(0))])
        .unwrap();
    apply_line(&mut doc, LineOp::MoveDown);
    assert_eq!(text_of(&doc), "beta\nalpha\r\ngamma");
    apply_line(&mut doc, LineOp::MoveUp);
    assert_eq!(text_of(&doc), "alpha\r\nbeta\ngamma");

    // Join first two lines
    doc.set_selections(vec![Selection::caret(BytePos(0))])
        .unwrap();
    apply_line(&mut doc, LineOp::Join);
    assert_eq!(text_of(&doc), "alpha beta\ngamma");
}

#[test]
fn indent_unindent_trim_sort_and_deduplicate_work_atomically() {
    let mut doc = Document::new("b  \na\t\nb  \n");
    doc.set_selections(vec![Selection {
        anchor: BytePos(0),
        head: BytePos(doc.snapshot().byte_len()),
    }])
    .unwrap();
    apply_line(&mut doc, LineOp::TrimTrailing);
    assert_eq!(text_of(&doc), "b\na\nb\n");

    doc.set_selections(vec![Selection {
        anchor: BytePos(0),
        head: BytePos(6),
    }])
    .unwrap();
    apply_line(
        &mut doc,
        LineOp::Indent {
            tab_width: 4,
            use_spaces: true,
        },
    );
    assert_eq!(text_of(&doc), "    b\n    a\n    b\n");
    apply_line(&mut doc, LineOp::Unindent { tab_width: 4 });
    assert_eq!(text_of(&doc), "b\na\nb\n");

    apply_line(&mut doc, LineOp::SortAscending);
    assert_eq!(text_of(&doc), "a\nb\nb\n");
    apply_line(&mut doc, LineOp::Deduplicate);
    assert_eq!(text_of(&doc), "a\nb\n");
    doc.undo().unwrap();
    assert_eq!(text_of(&doc), "a\nb\nb\n");
}

#[test]
fn text_transforms_handle_japanese_voiced_kana_and_tabs() {
    let mut doc = Document::new("ＡＢＣ ｶﾞｷﾞｸﾞ こんにちは");
    let len = doc.snapshot().byte_len();
    doc.set_selections(vec![Selection {
        anchor: BytePos(0),
        head: BytePos(len),
    }])
    .unwrap();
    apply_transform(&mut doc, TextTransform::Halfwidth);
    assert_eq!(text_of(&doc), "ABC ｶﾞｷﾞｸﾞ こんにちは");

    let len = doc.snapshot().byte_len();
    doc.set_selections(vec![Selection {
        anchor: BytePos(0),
        head: BytePos(len),
    }])
    .unwrap();
    apply_transform(&mut doc, TextTransform::Fullwidth);
    assert_eq!(text_of(&doc), "ＡＢＣ\u{3000}ガギグ\u{3000}こんにちは");

    let len = doc.snapshot().byte_len();
    doc.set_selections(vec![Selection {
        anchor: BytePos(0),
        head: BytePos(len),
    }])
    .unwrap();
    apply_transform(&mut doc, TextTransform::Katakana);
    assert_eq!(text_of(&doc), "ＡＢＣ\u{3000}ガギグ\u{3000}コンニチハ");

    let len = doc.snapshot().byte_len();
    doc.set_selections(vec![Selection {
        anchor: BytePos(0),
        head: BytePos(len),
    }])
    .unwrap();
    apply_transform(&mut doc, TextTransform::Hiragana);
    assert_eq!(text_of(&doc), "ＡＢＣ\u{3000}がぎぐ\u{3000}こんにちは");

    let mut case_doc = Document::new("Momiji😀Test");
    case_doc
        .set_selections(vec![Selection {
            anchor: BytePos(0),
            head: BytePos(case_doc.snapshot().byte_len()),
        }])
        .unwrap();
    apply_transform(&mut case_doc, TextTransform::Uppercase);
    assert_eq!(text_of(&case_doc), "MOMIJI😀TEST");
    apply_transform(&mut case_doc, TextTransform::Lowercase);
    assert_eq!(text_of(&case_doc), "momiji😀test");

    let mut tab_doc = Document::new("あ\tX");
    tab_doc
        .set_selections(vec![Selection {
            anchor: BytePos(0),
            head: BytePos(tab_doc.snapshot().byte_len()),
        }])
        .unwrap();
    apply_transform(&mut tab_doc, TextTransform::TabsToSpaces(4));
    assert_eq!(text_of(&tab_doc), "あ  X");
    apply_transform(&mut tab_doc, TextTransform::SpacesToTabs(4));
    assert_eq!(text_of(&tab_doc), "あ\tX");
}

#[test]
fn word_navigation_and_matching_brackets_support_japanese() {
    let doc = Document::new("hello 東京(テスト[1])");
    let snap = doc.snapshot();
    let w1 = next_word_boundary(&snap, BytePos(0)).unwrap();
    assert_eq!(snap.text(BytePos(0)..w1).unwrap(), "hello");
    let w2 = next_word_boundary(&snap, w1).unwrap();
    assert_eq!(snap.text(w1..w2).unwrap(), " 東京");
    assert_eq!(previous_word_boundary(&snap, w1).unwrap(), BytePos(0));

    let open_paren = doc
        .snapshot()
        .text(BytePos(0)..BytePos(doc.snapshot().byte_len()))
        .unwrap()
        .find('(')
        .unwrap();
    let pair = matching_bracket(&snap, BytePos(open_paren))
        .unwrap()
        .unwrap();
    assert_eq!(snap.text(pair.0.clone()).unwrap(), "(");
    assert_eq!(snap.text(pair.1.clone()).unwrap(), ")");
    let back = matching_bracket(&snap, pair.1.start).unwrap().unwrap();
    assert_eq!(back.1, pair.0);
}

#[test]
fn search_and_replace_handle_regex_captures_zero_width_and_invalid_patterns() {
    assert!(matches!(
        SearchQuery::compile("", SearchOptions::default()),
        Err(SearchError::EmptyPattern)
    ));
    assert!(matches!(
        SearchQuery::compile(
            "([unclosed",
            SearchOptions {
                regex: true,
                ..Default::default()
            }
        ),
        Err(SearchError::InvalidRegex(_))
    ));
    // Backreferences are unsupported by Rust regex and rejected cleanly.
    assert!(matches!(
        SearchQuery::compile(
            r"(a)\1",
            SearchOptions {
                regex: true,
                ..Default::default()
            }
        ),
        Err(SearchError::InvalidRegex(_))
    ));

    // Zero-width regex must terminate safely without infinite loop.
    let doc = Document::new("前😀後");
    let zero = SearchQuery::compile(
        "^|",
        SearchOptions {
            regex: true,
            ..Default::default()
        },
    )
    .unwrap();
    let hits = zero.find_all(&doc.snapshot(), None, 100).unwrap();
    assert!(!hits.is_empty() && hits.len() <= 10);

    // Whole word + case sensitivity + wrap_around
    let doc = Document::new("foo Foo foobar foo");
    let q = SearchQuery::compile(
        "foo",
        SearchOptions {
            case_sensitive: true,
            whole_word: true,
            wrap_around: true,
            ..Default::default()
        },
    )
    .unwrap();
    let all = q
        .find_all(&doc.snapshot(), None, DEFAULT_MAX_MATCHES)
        .unwrap();
    assert_eq!(all.len(), 2);
    let wrapped = q
        .find_next(&doc.snapshot(), BytePos(16), None)
        .unwrap()
        .unwrap();
    assert_eq!(wrapped.range, BytePos(0)..BytePos(3));
    let prev = q
        .find_previous(&doc.snapshot(), BytePos(0), None)
        .unwrap()
        .unwrap();
    assert_eq!(prev.range, BytePos(15)..BytePos(18));

    // Regex capture replace-all with single undo
    let mut doc = Document::new("item-12, item-34");
    let rx = SearchQuery::compile(
        r"item-(\d+)",
        SearchOptions {
            regex: true,
            case_sensitive: true,
            ..Default::default()
        },
    )
    .unwrap();
    let rev = doc.revision();
    let (tx, count) = rx
        .replace_all_transaction(&doc.snapshot(), None, "[$1]", DEFAULT_MAX_MATCHES)
        .unwrap();
    assert_eq!(count, 2);
    doc.apply(tx, rev).unwrap();
    assert_eq!(text_of(&doc), "[12], [34]");
    doc.undo().unwrap();
    assert_eq!(text_of(&doc), "item-12, item-34");
}

#[test]
fn syntax_highlighting_detects_python_and_rust_without_mutating_text() {
    assert_eq!(
        FileType::detect(Some(Path::new("main.py")), None),
        FileType::Python
    );
    assert_eq!(
        FileType::detect(None, Some("#!/usr/bin/env python3")),
        FileType::Python
    );
    assert_eq!(
        FileType::detect(Some(Path::new("lib.rs")), None),
        FileType::Rust
    );

    let line = r#"def greet(name: str): # comment "ignored""#;
    let spans = highlight_line(FileType::Python, line, None);
    assert!(
        spans
            .iter()
            .any(|s| s.kind == TokenKind::Keyword && &line[s.range.clone()] == "def")
    );
    assert!(
        spans
            .iter()
            .any(|s| s.kind == TokenKind::Type && &line[s.range.clone()] == "str")
    );
    assert!(spans.iter().any(|s| s.kind == TokenKind::Comment && line[s.range.clone()].starts_with("# comment")));

    // Long line truncation safety
    let long_line = "let x = 1; ".repeat(4000);
    let long_spans = highlight_line(FileType::Rust, &long_line, None);
    assert!(!long_spans.is_empty());
    assert!(long_spans.last().unwrap().range.end <= momiji_core::syntax::MAX_HIGHLIGHT_BYTES);
}
