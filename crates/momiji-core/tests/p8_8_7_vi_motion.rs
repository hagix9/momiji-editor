// SPDX-License-Identifier: Apache-2.0
//! Phase 8-8-7: Vi motions (grapheme boundaries, word classes, line endings, scan limit).

use momiji_core::vi::{
    MAX_SCAN_GRAPHEMES, clamp_normal, cluster_at, cluster_left, cluster_right, find_in_line,
    first_non_blank, last_cluster_start, word_backward, word_end, word_forward,
};
use momiji_core::{BytePos, Document, LineIndex};

fn doc(text: &str) -> momiji_core::Snapshot {
    Document::new(text).snapshot()
}

fn b(n: usize) -> BytePos {
    BytePos(n)
}

#[test]
fn w_b_e_follow_ascii_words_punctuation_and_blanks() {
    let s = doc("foo.bar  baz\n");
    assert_eq!(word_forward(&s, b(0), 1, false).unwrap().pos, b(3)); // .
    assert_eq!(word_forward(&s, b(3), 1, false).unwrap().pos, b(4)); // bar
    assert_eq!(word_forward(&s, b(4), 1, false).unwrap().pos, b(9)); // baz
    assert_eq!(word_forward(&s, b(0), 3, false).unwrap().pos, b(9));
    // W treats foo.bar as one WORD.
    assert_eq!(word_forward(&s, b(0), 1, true).unwrap().pos, b(9));
    assert_eq!(word_backward(&s, b(9), 1, false).unwrap().pos, b(4));
    assert_eq!(word_backward(&s, b(9), 1, true).unwrap().pos, b(0));
    assert_eq!(word_end(&s, b(0), 1, false).unwrap().pos, b(2));
    assert_eq!(word_end(&s, b(2), 1, false).unwrap().pos, b(3));
    assert_eq!(word_end(&s, b(0), 1, true).unwrap().pos, b(6));
}

#[test]
fn japanese_classes_are_separate_words() {
    // ひらがな / カタカナ / 漢字 / ASCII change class.
    let text = "これはテスト漢字abc";
    let s = doc(text);
    let kata = text.find('テ').unwrap();
    let kanji = text.find('漢').unwrap();
    let ascii = text.find('a').unwrap();
    assert_eq!(word_forward(&s, b(0), 1, false).unwrap().pos, b(kata));
    assert_eq!(word_forward(&s, b(kata), 1, false).unwrap().pos, b(kanji));
    assert_eq!(word_forward(&s, b(kanji), 1, false).unwrap().pos, b(ascii));
    assert_eq!(word_backward(&s, b(ascii), 1, false).unwrap().pos, b(kanji));
    let last_kata = text.find('ト').unwrap();
    assert_eq!(word_end(&s, b(kata), 1, false).unwrap().pos, b(last_kata));
}

#[test]
fn empty_lines_are_words_for_w_and_b_but_skipped_by_e() {
    let s = doc("ab\n\ncd\n");
    assert_eq!(word_forward(&s, b(0), 1, false).unwrap().pos, b(3)); // empty line
    assert_eq!(word_forward(&s, b(3), 1, false).unwrap().pos, b(4)); // cd
    assert_eq!(word_backward(&s, b(4), 1, false).unwrap().pos, b(3));
    assert_eq!(word_backward(&s, b(3), 1, false).unwrap().pos, b(0));
    assert_eq!(word_end(&s, b(1), 1, false).unwrap().pos, b(5)); // d
}

#[test]
fn crlf_and_cr_line_endings_are_never_split() {
    for ending in ["\r\n", "\r", "\n"] {
        let text = format!("ab{ending}cd{ending}");
        let s = doc(&text);
        let second = 2 + ending.len();
        assert_eq!(word_forward(&s, b(0), 1, false).unwrap().pos, b(second));
        assert_eq!(word_backward(&s, b(second), 1, false).unwrap().pos, b(0));
        assert_eq!(cluster_right(&s, b(0), 5, false).unwrap(), b(1));
        assert_eq!(cluster_right(&s, b(0), 5, true).unwrap(), b(2));
        assert_eq!(last_cluster_start(&s, LineIndex(0)).unwrap(), b(1));
        assert_eq!(clamp_normal(&s, b(2)).unwrap(), b(1));
    }
}

#[test]
fn combining_marks_and_emoji_move_as_one_cluster() {
    // e + U+0301, family emoji (ZWJ sequence), then x.
    let text = "e\u{301}👨‍👩‍👧x\n";
    let s = doc(text);
    let emoji = "e\u{301}".len();
    let x = text.find('x').unwrap();
    assert_eq!(cluster_right(&s, b(0), 1, false).unwrap(), b(emoji));
    assert_eq!(cluster_right(&s, b(emoji), 1, false).unwrap(), b(x));
    assert_eq!(cluster_left(&s, b(x), 1).unwrap(), b(emoji));
    assert_eq!(cluster_at(&s, b(emoji)).unwrap(), b(emoji)..b(x));
    assert_eq!(cluster_at(&s, b(0)).unwrap(), b(0)..b(emoji));
    assert_eq!(
        find_in_line(&s, b(0), "x", true, false, 1).unwrap(),
        Some(b(x))
    );
    // t stops one cluster before the target: at the emoji, never inside it.
    assert_eq!(
        find_in_line(&s, b(0), "x", true, true, 1).unwrap(),
        Some(b(emoji))
    );
}

#[test]
fn find_in_line_counts_and_stays_on_the_line() {
    let s = doc("a-b-c-d\nx-y\n");
    assert_eq!(
        find_in_line(&s, b(0), "-", true, false, 2).unwrap(),
        Some(b(3))
    );
    assert_eq!(find_in_line(&s, b(0), "-", true, false, 4).unwrap(), None);
    assert_eq!(
        find_in_line(&s, b(6), "-", false, false, 1).unwrap(),
        Some(b(5))
    );
    assert_eq!(
        find_in_line(&s, b(6), "-", false, true, 1).unwrap(),
        Some(b(6))
    );
    assert_eq!(find_in_line(&s, b(0), "y", true, false, 1).unwrap(), None);
}

#[test]
fn first_non_blank_and_line_ends() {
    let s = doc("  \tfoo\n\n   \n");
    assert_eq!(first_non_blank(&s, LineIndex(0)).unwrap(), b(3));
    assert_eq!(first_non_blank(&s, LineIndex(1)).unwrap(), b(7)); // empty line
    assert_eq!(first_non_blank(&s, LineIndex(2)).unwrap(), b(11)); // all blank: line end
    assert_eq!(last_cluster_start(&s, LineIndex(1)).unwrap(), b(7)); // empty line
}

#[test]
fn no_trailing_newline_and_empty_document() {
    let s = doc("ab cd");
    assert_eq!(word_forward(&s, b(3), 1, false).unwrap().pos, b(5)); // document end
    assert_eq!(word_end(&s, b(3), 1, false).unwrap().pos, b(4));
    assert_eq!(clamp_normal(&s, b(5)).unwrap(), b(4));
    let empty = doc("");
    assert_eq!(word_forward(&empty, b(0), 3, false).unwrap().pos, b(0));
    assert_eq!(word_backward(&empty, b(0), 3, false).unwrap().pos, b(0));
    assert_eq!(word_end(&empty, b(0), 3, false).unwrap().pos, b(0));
    assert_eq!(clamp_normal(&empty, b(0)).unwrap(), b(0));
    assert_eq!(cluster_right(&empty, b(0), 3, false).unwrap(), b(0));
}

#[test]
fn a_huge_count_on_a_huge_word_stops_at_the_scan_limit() {
    // One word longer than the scan budget: w stops and says so instead of scanning on.
    let text = "a".repeat(MAX_SCAN_GRAPHEMES + 10);
    let s = doc(&text);
    let moved = word_forward(&s, b(0), 99_999, false).unwrap();
    assert!(moved.truncated);
    assert!(moved.pos.0 <= MAX_SCAN_GRAPHEMES + 1);
    let back = word_backward(&s, b(text.len()), 99_999, false).unwrap();
    assert!(back.truncated);
}
