// SPDX-License-Identifier: Apache-2.0
//! Phase 8-9-1-R1 (P891-IA-05): no list continuation inside a fenced code block.

use momiji_core::markdown_edit::{in_code_fence, list_newline};
use momiji_core::{BytePos, Document, LineIndex, Selection};

fn enter_at_end_of(text: &str, line_text: &str) -> Option<String> {
    let mut d = Document::new(text);
    let at = text.find(line_text).expect("line") + line_text.len();
    let snap = d.snapshot();
    let tx = list_newline(&snap, &[Selection::caret(BytePos(at))], "\n", true).expect("plan")?;
    d.apply(tx, snap.revision()).expect("apply");
    let s = d.snapshot();
    Some(s.text(BytePos(0)..BytePos(s.byte_len())).expect("text"))
}

fn fence(text: &str, line: usize) -> bool {
    let d = Document::new(text);
    in_code_fence(&d.snapshot(), LineIndex(line)).expect("scan")
}

#[test]
fn backtick_and_tilde_fences() {
    let t = "- a\n```\n- b\n```\n- c\n~~~ rust\n- d\n~~~\n";
    assert!(!fence(t, 0));
    assert!(fence(t, 2));
    assert!(!fence(t, 4));
    assert!(fence(t, 6));
    assert_eq!(
        enter_at_end_of(t, "- b"),
        None,
        "inside ``` no continuation"
    );
    assert_eq!(
        enter_at_end_of(t, "- d"),
        None,
        "inside ~~~ no continuation"
    );
    assert_eq!(
        enter_at_end_of(t, "- c").as_deref(),
        Some("- a\n```\n- b\n```\n- c\n- \n~~~ rust\n- d\n~~~\n"),
        "outside: continues"
    );
}

#[test]
fn unclosed_fence_lasts_to_the_end() {
    let t = "- a\n```\n- b\n- c\n";
    assert!(fence(t, 3));
    assert_eq!(enter_at_end_of(t, "- c"), None);
}

#[test]
fn nested_markers_do_not_close() {
    // A longer opening fence is closed only by one at least as long; the other character
    // and a fence with text after it are code.
    let t = "````\n```\n~~~\n``` x\n- in\n````\n- out\n";
    assert!(fence(t, 4));
    assert_eq!(enter_at_end_of(t, "- in"), None);
    assert!(!fence(t, 6));
    assert!(enter_at_end_of(t, "- out").is_some());
}

#[test]
fn indented_fence_in_a_list_item() {
    let t = "- item\n  ```\n  - code\n  ```\n- next\n";
    assert!(fence(t, 2));
    assert_eq!(enter_at_end_of(t, "  - code"), None);
    assert!(enter_at_end_of(t, "- next").is_some());
}

#[test]
fn backticks_in_info_string_are_not_a_fence() {
    let t = "``` a`b\n- x\n";
    assert!(!fence(t, 1));
    assert!(enter_at_end_of(t, "- x").is_some());
}

#[test]
fn lines_past_the_scan_limit_are_treated_as_outside() {
    let pad = "x\n".repeat(momiji_core::markdown_edit::CODE_FENCE_SCAN_LIMIT / 2 + 10);
    let t = format!("```\n{pad}- far\n");
    let lines = t.lines().count();
    assert!(!fence(&t, lines - 1));
}

/// The cost of one Enter at the end of a list line just inside the scan limit (the worst case:
/// the scan reads the text from the start). Printed for the performance record; the bound is
/// the edit model contract (5 ms) in a release build, ten times that in a debug build.
#[test]
fn enter_cost_at_the_scan_limit() {
    let unit = "本文の行です。text line 0123456789\n";
    let pad = unit.repeat(momiji_core::markdown_edit::CODE_FENCE_SCAN_LIMIT / unit.len() - 2);
    let t = format!("{pad}- item\n");
    let d = Document::new(&t);
    let snap = d.snapshot();
    let at = BytePos(t.len() - 1);
    let mut ms = Vec::new();
    for _ in 0..21 {
        let started = std::time::Instant::now();
        let tx = list_newline(&snap, &[Selection::caret(at)], "\n", true).expect("plan");
        ms.push(started.elapsed().as_secs_f64() * 1e3);
        assert!(tx.is_some());
    }
    ms.sort_by(|a, b| a.total_cmp(b));
    let p95 = ms[(ms.len() * 95).div_ceil(100) - 1];
    println!(
        "P8_9_1_R1_FENCE_SCAN text_bytes={} p95_ms={p95:.3} max_ms={:.3}",
        t.len(),
        ms[ms.len() - 1]
    );
    let bound = if cfg!(debug_assertions) { 50.0 } else { 5.0 };
    assert!(p95 <= bound, "p95 {p95:.3} ms > {bound} ms");
}

/// Several cursors: each gets the judgement of its own line (one forward scan for all).
#[test]
fn many_cursors_inside_and_outside_fences() {
    let t = "- a\n```\n- b\n```\n- c\n~~~\n- d\n~~~\n- e\n";
    let mut d = Document::new(t);
    let snap = d.snapshot();
    let carets: Vec<Selection> = ["- a", "- b", "- c", "- d", "- e"]
        .iter()
        .map(|l| Selection::caret(BytePos(t.find(l).expect("line") + l.len())))
        .collect();
    // Given in reverse order: the plan sorts them, the result does not depend on the order.
    let rev: Vec<Selection> = carets.iter().rev().cloned().collect();
    let tx = list_newline(&snap, &rev, "\n", true)
        .expect("plan")
        .expect("lists");
    d.apply(tx, snap.revision()).expect("apply");
    let s = d.snapshot();
    let out = s.text(BytePos(0)..BytePos(s.byte_len())).expect("text");
    assert_eq!(
        out,
        "- a\n- \n```\n- b\n\n```\n- c\n- \n~~~\n- d\n\n~~~\n- e\n- \n"
    );
}

/// Phase 8-9-1-R1 self-review: the cost of Enter with 1,000 cursors on list lines spread
/// over a document of the scan limit stays bounded (one scan, not one per cursor).
#[test]
fn enter_cost_with_many_cursors() {
    let unit = "本文の行です。text line 0123456789\n";
    let block = format!("{}- item\n", unit.repeat(45));
    let n = 1000;
    let t = block.repeat(n);
    assert!(t.len() <= momiji_core::markdown_edit::CODE_FENCE_SCAN_LIMIT + block.len());
    let d = Document::new(&t);
    let snap = d.snapshot();
    let carets: Vec<Selection> = (1..=n)
        .map(|k| Selection::caret(BytePos(k * block.len() - 1)))
        .collect();
    let mut ms = Vec::new();
    for _ in 0..11 {
        let started = std::time::Instant::now();
        let tx = list_newline(&snap, &carets, "\n", true).expect("plan");
        ms.push(started.elapsed().as_secs_f64() * 1e3);
        assert!(tx.is_some());
    }
    ms.sort_by(|a, b| a.total_cmp(b));
    let p95 = ms[(ms.len() * 95).div_ceil(100) - 1];
    println!(
        "P8_9_1_R1_FENCE_SCAN_MANY cursors={n} text_bytes={} p95_ms={p95:.3} max_ms={:.3}",
        t.len(),
        ms[ms.len() - 1]
    );
    let bound = if cfg!(debug_assertions) { 500.0 } else { 50.0 };
    assert!(p95 <= bound, "p95 {p95:.3} ms > {bound} ms");
}
