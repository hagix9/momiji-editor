// SPDX-License-Identifier: Apache-2.0

//! Phase 4 common editing operations, text conversions, word navigation, and bracket matching.

use std::collections::BTreeSet;
use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::{BytePos, Edit, EditError, LineIndex, Selection, Snapshot, Transaction};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextTransform {
    Uppercase,
    Lowercase,
    Halfwidth,
    Fullwidth,
    Hiragana,
    Katakana,
    TabsToSpaces(usize),
    SpacesToTabs(usize),
    /// Phase 8-8-4 B-6: fullwidth ASCII letters, digits and symbols (U+FF01..U+FF5E) only.
    AlnumHalfwidth,
    /// Phase 8-8-4 B-6: ASCII letters, digits and symbols (`!`..`~`) only.
    AlnumFullwidth,
    /// Phase 8-8-4 B-6: fullwidth katakana and kana punctuation only (voiced kana split).
    KanaHalfwidth,
    /// Phase 8-8-4 B-6: halfwidth katakana only (a following voiced mark is combined).
    KanaFullwidth,
    /// Phase 8-8-4 B-6: ideographic space (U+3000) to an ASCII space only.
    SpaceHalfwidth,
    /// Phase 8-8-4 B-6: ASCII space to an ideographic space only.
    SpaceFullwidth,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LineOp {
    Duplicate,
    MoveUp,
    MoveDown,
    Delete,
    Join,
    Split,
    Indent {
        tab_width: usize,
        use_spaces: bool,
    },
    Unindent {
        tab_width: usize,
    },
    TrimTrailing,
    TrimLeading,
    SortAscending,
    SortDescending,
    Deduplicate,
    /// Phase 8-8-4 B-8: duplicates compared after Unicode lowercasing; the first line is kept.
    DeduplicateIgnoreCase,
    /// Phase 8-8-4 B-7: removes lines that are empty or hold only spaces, tabs or U+3000.
    RemoveEmptyLines,
    /// Phase 8-8-4 B-7: keeps the first line of every run of blank lines.
    CollapseBlankLines,
    /// Phase 8-8-4 B-7: like `TrimTrailing`, but a Markdown hard break (two or more ASCII
    /// spaces after other text) is kept.
    TrimTrailingKeepHardBreaks,
}

fn is_blank_line(body: &str) -> bool {
    body.chars().all(|c| matches!(c, ' ' | '\t' | '\u{3000}'))
}

/// Number of lines that carry content: a document that ends with a line break has an empty
/// final line after it, which whole-document operations must leave alone (Phase 8-8-4: sorting
/// the whole document used to move that empty line to the top and drop the final line break).
fn content_line_count(snapshot: &Snapshot) -> usize {
    let count = snapshot.line_count();
    if count > 1
        && snapshot
            .line_range(LineIndex(count - 1), true)
            .is_ok_and(|r| r.is_empty())
    {
        count - 1
    } else {
        count
    }
}

/// Phase 8-8-4: the line spans (`start..end` line indices, merged and sorted) that the line
/// operations take for `selections` (a selection ending at the start of a line does not take
/// that line). The GUI uses it to tell a one-line selection before running a command.
pub fn line_spans(
    snapshot: &Snapshot,
    selections: &[Selection],
) -> Result<Vec<Range<usize>>, EditError> {
    let mut sorted = selections.to_vec();
    sorted.sort_by_key(|s| s.range().start);
    selected_line_spans(snapshot, &sorted)
}

/// Returns unique sorted line ranges covered by the current selections.
fn selected_line_spans(
    snapshot: &Snapshot,
    selections: &[Selection],
) -> Result<Vec<Range<usize>>, EditError> {
    let mut spans: Vec<Range<usize>> = Vec::new();
    for sel in selections {
        let range = sel.range();
        let start_line = snapshot.byte_to_line(range.start)?.0;
        let mut end_line = snapshot.byte_to_line(range.end)?.0;
        if range.end > range.start {
            let end_line_start = snapshot.line_range(LineIndex(end_line), false)?.start;
            if range.end == end_line_start && end_line > start_line {
                end_line -= 1;
            }
        }
        let span = start_line..(end_line + 1);
        if let Some(prev) = spans.last_mut()
            && prev.end >= span.start
        {
            prev.end = prev.end.max(span.end);
        } else {
            spans.push(span);
        }
    }
    Ok(spans)
}

fn dominant_newline(snapshot: &Snapshot) -> &'static str {
    let sample_lines = snapshot.line_count().min(64);
    let mut lf = 0usize;
    let mut crlf = 0usize;
    let mut cr = 0usize;
    for i in 0..sample_lines {
        if let (Ok(body), Ok(full)) = (
            snapshot.line_range(LineIndex(i), false),
            snapshot.line_range(LineIndex(i), true),
        ) && let Ok(eol) = snapshot.text(body.end..full.end)
        {
            match eol.as_str() {
                "\r\n" => crlf += 1,
                "\n" => lf += 1,
                "\r" => cr += 1,
                _ => {}
            }
        }
    }
    if crlf > lf && crlf >= cr {
        "\r\n"
    } else if cr > lf && cr > crlf {
        "\r"
    } else {
        "\n"
    }
}

/// Plans a single atomic transaction for a line-based editing command.
pub fn plan_line_op(
    snapshot: &Snapshot,
    selections: &[Selection],
    op: LineOp,
) -> Result<Transaction, EditError> {
    if selections.is_empty() {
        return Err(EditError::InvalidRange);
    }
    let spans = selected_line_spans(snapshot, selections)?;
    let line_count = snapshot.line_count();
    let default_eol = dominant_newline(snapshot);
    let mut edits = Vec::new();
    let mut next_selections = Vec::new();

    match op {
        LineOp::Duplicate => {
            let mut delta: isize = 0;
            for span in spans {
                let first_start = snapshot.line_range(LineIndex(span.start), true)?.start;
                let last_full = snapshot.line_range(LineIndex(span.end - 1), true)?;
                let last_body = snapshot.line_range(LineIndex(span.end - 1), false)?;
                let chunk = snapshot.text(first_start..last_full.end)?;
                let has_eol = last_full.end > last_body.end;
                let insertion = if has_eol {
                    chunk.clone()
                } else {
                    format!("{default_eol}{chunk}")
                };
                let insert_at = last_full.end;
                let new_start = (insert_at.0 as isize + delta) as usize
                    + if has_eol { 0 } else { default_eol.len() };
                let new_end = new_start + chunk.len();
                delta += insertion.len() as isize;
                edits.push(Edit {
                    range: insert_at..insert_at,
                    replacement: insertion,
                });
                next_selections.push(Selection {
                    anchor: BytePos(new_start),
                    head: BytePos(new_end),
                });
            }
        }
        LineOp::MoveUp => {
            for span in spans {
                if span.start == 0 {
                    continue;
                }
                let prev_line = LineIndex(span.start - 1);
                let prev_full = snapshot.line_range(prev_line, true)?;
                let prev_body = snapshot.line_range(prev_line, false)?;
                let block_start = snapshot.line_range(LineIndex(span.start), true)?.start;
                let block_full = snapshot.line_range(LineIndex(span.end - 1), true)?;
                let block_body = snapshot.line_range(LineIndex(span.end - 1), false)?;
                let prev_text = snapshot.text(prev_body.start..prev_body.end)?;
                let prev_eol = snapshot.text(prev_body.end..prev_full.end)?;
                let block_text = snapshot.text(block_start..block_body.end)?;
                let block_eol = snapshot.text(block_body.end..block_full.end)?;
                let sep = if block_eol.is_empty() {
                    if prev_eol.is_empty() {
                        default_eol
                    } else {
                        prev_eol.as_str()
                    }
                } else {
                    block_eol.as_str()
                };
                let trailing = if block_eol.is_empty() {
                    ""
                } else {
                    prev_eol.as_str()
                };
                let replacement = format!("{block_text}{sep}{prev_text}{trailing}");
                edits.push(Edit {
                    range: prev_full.start..block_full.end,
                    replacement,
                });
                next_selections.push(Selection::caret(prev_full.start));
            }
        }
        LineOp::MoveDown => {
            for span in spans {
                if span.end >= line_count {
                    continue;
                }
                let block_start = snapshot.line_range(LineIndex(span.start), true)?.start;
                let block_full = snapshot.line_range(LineIndex(span.end - 1), true)?;
                let block_body = snapshot.line_range(LineIndex(span.end - 1), false)?;
                let next_line = LineIndex(span.end);
                let next_full = snapshot.line_range(next_line, true)?;
                let next_body = snapshot.line_range(next_line, false)?;
                let block_text = snapshot.text(block_start..block_body.end)?;
                let block_eol = snapshot.text(block_body.end..block_full.end)?;
                let next_text = snapshot.text(next_body.start..next_body.end)?;
                let next_eol = snapshot.text(next_body.end..next_full.end)?;
                let sep = if next_eol.is_empty() {
                    if block_eol.is_empty() {
                        default_eol
                    } else {
                        block_eol.as_str()
                    }
                } else {
                    next_eol.as_str()
                };
                let trailing = if next_eol.is_empty() {
                    ""
                } else {
                    block_eol.as_str()
                };
                let caret_offset = next_text.len() + sep.len();
                let replacement = format!("{next_text}{sep}{block_text}{trailing}");
                edits.push(Edit {
                    range: block_start..next_full.end,
                    replacement,
                });
                next_selections.push(Selection::caret(BytePos(block_start.0 + caret_offset)));
            }
        }
        LineOp::Delete => {
            let mut removed = 0usize;
            for span in spans {
                let mut start = snapshot.line_range(LineIndex(span.start), true)?.start;
                let end = snapshot.line_range(LineIndex(span.end - 1), true)?.end;
                let body_end = snapshot.line_range(LineIndex(span.end - 1), false)?.end;
                if end == body_end && span.start > 0 {
                    // Deleting the final line without trailing newline: also remove preceding EOL.
                    let prev_body_end = snapshot.line_range(LineIndex(span.start - 1), false)?.end;
                    start = prev_body_end;
                }
                let caret = BytePos(start.0.saturating_sub(removed));
                removed += end.0 - start.0;
                edits.push(Edit {
                    range: start..end,
                    replacement: String::new(),
                });
                next_selections.push(Selection::caret(caret));
            }
        }
        LineOp::Join => {
            let mut delta: isize = 0;
            for span in spans {
                let end_line = if span.end - span.start == 1 {
                    (span.end).min(line_count - 1)
                } else {
                    span.end - 1
                };
                if end_line <= span.start {
                    continue;
                }
                let start = snapshot.line_range(LineIndex(span.start), false)?.start;
                let end = snapshot.line_range(LineIndex(end_line), false)?.end;
                let mut joined = String::new();
                for line_idx in span.start..=end_line {
                    let r = snapshot.line_range(LineIndex(line_idx), false)?;
                    let t = snapshot.text(r)?;
                    if line_idx > span.start {
                        let trimmed = t.trim_start_matches([' ', '\t']);
                        if !joined.is_empty() && !trimmed.is_empty() && !joined.ends_with(' ') {
                            joined.push(' ');
                        }
                        joined.push_str(trimmed);
                    } else {
                        joined.push_str(&t);
                    }
                }
                let caret = (start.0 as isize + delta + joined.len() as isize) as usize;
                delta += joined.len() as isize - (end.0 - start.0) as isize;
                edits.push(Edit {
                    range: start..end,
                    replacement: joined,
                });
                next_selections.push(Selection::caret(BytePos(caret)));
            }
        }
        LineOp::Split => {
            let mut delta: isize = 0;
            for sel in selections {
                let r = sel.range();
                let caret = (r.start.0 as isize + delta + default_eol.len() as isize) as usize;
                delta += default_eol.len() as isize - (r.end.0 - r.start.0) as isize;
                edits.push(Edit {
                    range: r,
                    replacement: default_eol.to_owned(),
                });
                next_selections.push(Selection::caret(BytePos(caret)));
            }
        }
        LineOp::Indent {
            tab_width,
            use_spaces,
        } => {
            if tab_width == 0 {
                return Err(EditError::InvalidTabWidth);
            }
            let prefix = if use_spaces {
                " ".repeat(tab_width)
            } else {
                "\t".to_owned()
            };
            let mut delta: isize = 0;
            for span in &spans {
                let first_start = snapshot.line_range(LineIndex(span.start), false)?.start;
                let last_end = snapshot.line_range(LineIndex(span.end - 1), false)?.end;
                let new_start = (first_start.0 as isize + delta) as usize;
                for line_idx in span.clone() {
                    let r = snapshot.line_range(LineIndex(line_idx), false)?;
                    edits.push(Edit {
                        range: r.start..r.start,
                        replacement: prefix.clone(),
                    });
                    delta += prefix.len() as isize;
                }
                let new_end = (last_end.0 as isize + delta) as usize;
                if span.end - span.start > 1 || selections.iter().any(|s| !s.range().is_empty()) {
                    next_selections.push(Selection {
                        anchor: BytePos(new_start),
                        head: BytePos(new_end),
                    });
                } else if let Some(first) = selections.first() {
                    next_selections.push(Selection::caret(BytePos(
                        (first.head.0 as isize + delta) as usize,
                    )));
                }
            }
        }
        LineOp::Unindent { tab_width } => {
            if tab_width == 0 {
                return Err(EditError::InvalidTabWidth);
            }
            let mut total_removed = 0usize;
            for span in &spans {
                let first_start = snapshot.line_range(LineIndex(span.start), false)?.start;
                let last_end = snapshot.line_range(LineIndex(span.end - 1), false)?.end;
                let new_start = first_start.0.saturating_sub(total_removed);
                for line_idx in span.clone() {
                    let r = snapshot.line_range(LineIndex(line_idx), false)?;
                    let probe_end = BytePos(r.end.0.min(r.start.0 + tab_width));
                    let head = snapshot.text(r.start..probe_end)?;
                    let remove_bytes = if head.starts_with('\t') {
                        1
                    } else {
                        head.bytes()
                            .take_while(|&b| b == b' ')
                            .take(tab_width)
                            .count()
                    };
                    if remove_bytes > 0 {
                        total_removed += remove_bytes;
                        edits.push(Edit {
                            range: r.start..BytePos(r.start.0 + remove_bytes),
                            replacement: String::new(),
                        });
                    }
                }
                if !edits.is_empty() {
                    let new_end = last_end.0.saturating_sub(total_removed);
                    if span.end - span.start > 1 || selections.iter().any(|s| !s.range().is_empty())
                    {
                        next_selections.push(Selection {
                            anchor: BytePos(new_start),
                            head: BytePos(new_end),
                        });
                    } else if let Some(first) = selections.first() {
                        next_selections.push(Selection::caret(BytePos(
                            first.head.0.saturating_sub(total_removed),
                        )));
                    }
                }
            }
        }
        LineOp::TrimTrailing | LineOp::TrimLeading | LineOp::TrimTrailingKeepHardBreaks => {
            let mut removed = 0usize;
            for span in spans {
                for line_idx in span {
                    let r = snapshot.line_range(LineIndex(line_idx), false)?;
                    let line = snapshot.text(r.clone())?;
                    let trimmed = if op == LineOp::TrimLeading {
                        line.trim_start_matches([' ', '\t', '\u{3000}'])
                    } else {
                        let trimmed = line.trim_end_matches([' ', '\t', '\u{3000}']);
                        let tail = &line[trimmed.len()..];
                        if op == LineOp::TrimTrailingKeepHardBreaks
                            && !trimmed.is_empty()
                            && tail.len() >= 2
                            && tail.bytes().all(|b| b == b' ')
                        {
                            line.as_str()
                        } else {
                            trimmed
                        }
                    };
                    if trimmed.len() != line.len() {
                        removed += line.len() - trimmed.len();
                        edits.push(Edit {
                            range: r,
                            replacement: trimmed.to_owned(),
                        });
                    }
                }
            }
            if !edits.is_empty()
                && let Some(first) = selections.first()
            {
                next_selections.push(Selection::caret(BytePos(
                    first.range().start.0.saturating_sub(removed),
                )));
            }
        }
        LineOp::SortAscending
        | LineOp::SortDescending
        | LineOp::Deduplicate
        | LineOp::DeduplicateIgnoreCase
        | LineOp::RemoveEmptyLines
        | LineOp::CollapseBlankLines => {
            let content_lines = content_line_count(snapshot);
            for span in spans {
                let (start_line, end_line) = if span.end - span.start == 1
                    && matches!(
                        op,
                        LineOp::SortAscending
                            | LineOp::SortDescending
                            | LineOp::Deduplicate
                            | LineOp::DeduplicateIgnoreCase
                    ) {
                    (0, content_lines)
                } else {
                    (span.start, span.end.min(content_lines.max(span.start + 1)))
                };
                if end_line <= start_line
                    || (end_line == start_line + 1
                        && !matches!(op, LineOp::RemoveEmptyLines | LineOp::CollapseBlankLines))
                {
                    continue;
                }
                let range_start = snapshot.line_range(LineIndex(start_line), false)?.start;
                let range_end = snapshot.line_range(LineIndex(end_line - 1), true)?;
                let last_body = snapshot.line_range(LineIndex(end_line - 1), false)?;
                let has_final_eol = range_end.end > last_body.end;
                let mut rows: Vec<(String, String)> = Vec::with_capacity(end_line - start_line);
                for idx in start_line..end_line {
                    let b = snapshot.line_range(LineIndex(idx), false)?;
                    let f = snapshot.line_range(LineIndex(idx), true)?;
                    rows.push((snapshot.text(b.clone())?, snapshot.text(b.end..f.end)?));
                }
                match op {
                    LineOp::SortAscending => rows.sort_by(|a, b| a.0.cmp(&b.0)),
                    LineOp::SortDescending => rows.sort_by(|a, b| b.0.cmp(&a.0)),
                    LineOp::Deduplicate => {
                        let mut seen = BTreeSet::new();
                        rows.retain(|(body, _)| seen.insert(body.clone()));
                    }
                    LineOp::DeduplicateIgnoreCase => {
                        let mut seen = BTreeSet::new();
                        rows.retain(|(body, _)| seen.insert(body.to_lowercase()));
                    }
                    LineOp::RemoveEmptyLines => rows.retain(|(body, _)| !is_blank_line(body)),
                    LineOp::CollapseBlankLines => {
                        let mut previous_blank = false;
                        rows.retain(|(body, _)| {
                            let blank = is_blank_line(body);
                            let keep = !(blank && previous_blank);
                            previous_blank = blank;
                            keep
                        });
                    }
                    _ => {}
                }
                let mut replacement = String::new();
                for (i, (body, eol)) in rows.iter().enumerate() {
                    replacement.push_str(body);
                    let is_last = i + 1 == rows.len();
                    if !is_last || has_final_eol {
                        if eol.is_empty() {
                            replacement.push_str(default_eol);
                        } else {
                            replacement.push_str(eol);
                        }
                    }
                }
                if snapshot.text(range_start..range_end.end)? != replacement {
                    edits.push(Edit {
                        range: range_start..range_end.end,
                        replacement,
                    });
                }
                next_selections.push(Selection::caret(range_start));
            }
        }
    }

    Ok(Transaction {
        edits,
        selections: (!next_selections.is_empty()).then_some(next_selections),
    })
}

/// Plans a single atomic transaction transforming the selected ranges (or the current line if collapsed).
pub fn plan_text_transform(
    snapshot: &Snapshot,
    selections: &[Selection],
    transform: TextTransform,
) -> Result<Transaction, EditError> {
    if selections.is_empty() {
        return Err(EditError::InvalidRange);
    }
    if let TextTransform::TabsToSpaces(w) | TextTransform::SpacesToTabs(w) = transform
        && w == 0
    {
        return Err(EditError::InvalidTabWidth);
    }
    let mut ranges: Vec<Range<BytePos>> = Vec::new();
    for sel in selections {
        let r = sel.range();
        let target = if r.is_empty() {
            let line = snapshot.byte_to_line(r.start)?;
            snapshot.line_range(line, false)?
        } else {
            r
        };
        if let Some(prev) = ranges.last_mut()
            && prev.end >= target.start
        {
            prev.end = prev.end.max(target.end);
        } else {
            ranges.push(target);
        }
    }
    let mut edits = Vec::new();
    let mut next_selections = Vec::new();
    let mut delta: isize = 0;
    for range in ranges {
        let original = snapshot.text(range.clone())?;
        let converted = apply_transform(&original, transform);
        let new_start = (range.start.0 as isize + delta) as usize;
        let new_end = new_start + converted.len();
        delta += converted.len() as isize - original.len() as isize;
        if converted != original {
            edits.push(Edit {
                range,
                replacement: converted,
            });
        }
        next_selections.push(Selection {
            anchor: BytePos(new_start),
            head: BytePos(new_end),
        });
    }
    Ok(Transaction {
        edits,
        selections: Some(next_selections),
    })
}

/// Phase 8-8-6: [`plan_text_transform`] with an undo budget. Each range is converted in pieces
/// of whole lines (at most about 1 MiB of text each, a longer line is one piece), only changed
/// pieces become edits, and the plan is refused (`SizeLimit`) as soon as the running
/// [`crate::UndoBudget`] of its changed pieces exceeds `undo_max_bytes`: such an edit
/// could not be undone and `PreparedEdit::prepare` would refuse it, so a whole-document
/// transform of a large file is not built in full (memory). The resulting text and selections
/// are those of `plan_text_transform` (every transform works within a line).
pub fn plan_text_transform_within(
    snapshot: &Snapshot,
    selections: &[Selection],
    transform: TextTransform,
    undo_max_bytes: usize,
) -> Result<Transaction, EditError> {
    const PIECE: usize = 1 << 20;
    if selections.is_empty() {
        return Err(EditError::InvalidRange);
    }
    if let TextTransform::TabsToSpaces(w) | TextTransform::SpacesToTabs(w) = transform
        && w == 0
    {
        return Err(EditError::InvalidTabWidth);
    }
    let mut ranges: Vec<Range<BytePos>> = Vec::new();
    for sel in selections {
        let r = sel.range();
        let target = if r.is_empty() {
            let line = snapshot.byte_to_line(r.start)?;
            snapshot.line_range(line, false)?
        } else {
            r
        };
        if let Some(prev) = ranges.last_mut()
            && prev.end >= target.start
        {
            prev.end = prev.end.max(target.end);
        } else {
            ranges.push(target);
        }
    }
    let mut edits = Vec::new();
    let mut next_selections = Vec::new();
    let mut delta: isize = 0;
    let mut budget = crate::UndoBudget::new(undo_max_bytes);
    for range in ranges {
        let new_start = (range.start.0 as isize + delta) as usize;
        let mut converted_len = 0usize;
        let mut at = range.start;
        while at < range.end {
            // The piece ends at the first line start at or after `at + PIECE` (or the range
            // end), so no line is split.
            let mut end = range.end;
            if range.end.0 - at.0 > PIECE {
                // `at + PIECE` may fall inside a multi-byte character: step back to a
                // character boundary (at most 3 bytes) before asking for its line.
                let mut probe = at.0 + PIECE;
                let line = loop {
                    match snapshot.byte_to_line(BytePos(probe)) {
                        Ok(line) => break line,
                        Err(_) if probe > at.0 + 1 && at.0 + PIECE - probe < 4 => probe -= 1,
                        Err(error) => return Err(error),
                    }
                };
                let next = LineIndex(line.0 + 1);
                if next.0 < snapshot.line_count() {
                    let start = snapshot.line_range(next, false)?.start;
                    if start > at && start < range.end {
                        end = start;
                    }
                }
            }
            let piece = at..end;
            let original = snapshot.text(piece.clone())?;
            let converted = apply_transform(&original, transform);
            converted_len += converted.len();
            if converted != original {
                budget.add(original.len(), converted.len())?;
                edits.push(Edit {
                    range: piece,
                    replacement: converted,
                });
            }
            at = end;
        }
        delta += converted_len as isize - (range.end.0 - range.start.0) as isize;
        next_selections.push(Selection {
            anchor: BytePos(new_start),
            head: BytePos(new_start + converted_len),
        });
    }
    Ok(Transaction {
        edits,
        selections: Some(next_selections),
    })
}

pub fn apply_transform(input: &str, transform: TextTransform) -> String {
    match transform {
        TextTransform::Uppercase => input.to_uppercase(),
        TextTransform::Lowercase => input.to_lowercase(),
        TextTransform::Hiragana => to_hiragana(input),
        TextTransform::Katakana => to_katakana(input),
        TextTransform::Halfwidth => to_halfwidth(input),
        TextTransform::Fullwidth => to_fullwidth(input),
        TextTransform::TabsToSpaces(tab_width) => tabs_to_spaces(input, tab_width),
        TextTransform::SpacesToTabs(tab_width) => spaces_to_tabs(input, tab_width),
        TextTransform::AlnumHalfwidth => input
            .chars()
            .map(|c| match c {
                '\u{FF01}'..='\u{FF5E}' => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
                _ => c,
            })
            .collect(),
        TextTransform::AlnumFullwidth => input
            .chars()
            .map(|c| match c {
                '!'..='~' => char::from_u32(c as u32 + 0xFEE0).unwrap_or(c),
                _ => c,
            })
            .collect(),
        TextTransform::KanaHalfwidth => {
            let mut out = String::with_capacity(input.len());
            for c in input.chars() {
                match fullwidth_kana_to_halfwidth(c) {
                    Some(hw) => out.push_str(hw),
                    None => out.push(c),
                }
            }
            out
        }
        TextTransform::KanaFullwidth => {
            let mut out = String::with_capacity(input.len());
            let mut chars = input.chars().peekable();
            while let Some(c) = chars.next() {
                if let Some(&next) = chars.peek()
                    && let Some(voiced) = halfwidth_kana_voiced_to_fullwidth(c, next)
                {
                    out.push(voiced);
                    chars.next();
                } else if let Some(fw) = halfwidth_kana_to_fullwidth(c) {
                    out.push(fw);
                } else {
                    out.push(c);
                }
            }
            out
        }
        TextTransform::SpaceHalfwidth => input.replace('\u{3000}', " "),
        TextTransform::SpaceFullwidth => input.replace(' ', "\u{3000}"),
    }
}

/// Phase 8-8-4 B-1: the indentation (ASCII spaces and tabs only, unchanged) at the start of
/// the line holding `pos`, up to `pos`.
pub fn leading_indent_before(snapshot: &Snapshot, pos: BytePos) -> Result<String, EditError> {
    let line = snapshot.byte_to_line(pos)?;
    let body = snapshot.line_range(line, false)?;
    let end = BytePos(pos.0.min(body.end.0).max(body.start.0));
    let text = snapshot.text(body.start..end)?;
    Ok(text
        .chars()
        .take_while(|c| matches!(c, ' ' | '\t'))
        .collect())
}

/// Phase 8-8-4 B-3: the whole lines (line break included) touched by the selections, merged,
/// in document order. Used for copy / cut without a selection.
pub fn whole_line_ranges(
    snapshot: &Snapshot,
    selections: &[Selection],
) -> Result<Vec<Range<BytePos>>, EditError> {
    let mut sorted = selections.to_vec();
    sorted.sort_by_key(|s| s.range().start);
    selected_line_spans(snapshot, &sorted)?
        .into_iter()
        .map(|span| {
            Ok(snapshot.line_range(LineIndex(span.start), true)?.start
                ..snapshot.line_range(LineIndex(span.end - 1), true)?.end)
        })
        .collect()
}

/// Phase 8-8-4 B-4: toggles a line comment (`prefix`, e.g. `//` or `#`) on every line touched
/// by the selections. Blank lines are left alone. When every non-blank line already starts
/// with `prefix` after its indentation the prefix (and one following space) is removed;
/// otherwise `prefix ` is inserted at the smallest indentation of those lines. Returns an
/// empty transaction when there is nothing to change.
pub fn plan_toggle_line_comment(
    snapshot: &Snapshot,
    selections: &[Selection],
    prefix: &str,
) -> Result<Transaction, EditError> {
    if selections.is_empty() || prefix.is_empty() {
        return Err(EditError::InvalidRange);
    }
    let mut sorted = selections.to_vec();
    sorted.sort_by_key(|s| s.range().start);
    let spans = selected_line_spans(snapshot, &sorted)?;
    let mut lines: Vec<(BytePos, String)> = Vec::new();
    for span in spans {
        for idx in span {
            let r = snapshot.line_range(LineIndex(idx), false)?;
            let body = snapshot.text(r.clone())?;
            // A `#!` interpreter line is never commented out or uncommented.
            let shebang = idx == 0 && prefix == "#" && body.starts_with("#!");
            if !is_blank_line(&body) && !shebang {
                lines.push((r.start, body));
            }
        }
    }
    if lines.is_empty() {
        return Ok(Transaction {
            edits: Vec::new(),
            selections: None,
        });
    }
    let indent_len = |body: &str| body.len() - body.trim_start_matches([' ', '\t']).len();
    let all_commented = lines
        .iter()
        .all(|(_, body)| body[indent_len(body)..].starts_with(prefix));
    let mut edits = Vec::new();
    if all_commented {
        for (start, body) in &lines {
            let at = indent_len(body);
            let mut len = prefix.len();
            if body[at + len..].starts_with(' ') {
                len += 1;
            }
            edits.push(Edit {
                range: BytePos(start.0 + at)..BytePos(start.0 + at + len),
                replacement: String::new(),
            });
        }
    } else {
        let column = lines
            .iter()
            .map(|(_, body)| indent_len(body))
            .min()
            .unwrap_or(0);
        for (start, _) in &lines {
            let at = BytePos(start.0 + column);
            edits.push(Edit {
                range: at..at,
                replacement: format!("{prefix} "),
            });
        }
    }
    Ok(Transaction {
        edits,
        selections: None,
    })
}

/// Phase 8-8-4 B-9: typing `text` in overwrite mode. A selection is replaced as usual. A caret
/// replaces as many following grapheme clusters as `text` has, but never a line break (at the
/// end of a line the text is inserted). Text containing a line break is inserted. Carets end
/// after the typed text.
pub fn plan_overwrite_input(
    snapshot: &Snapshot,
    selections: &[Selection],
    text: &str,
) -> Result<Transaction, EditError> {
    if selections.is_empty() {
        return Err(EditError::InvalidRange);
    }
    let mut sorted = selections.to_vec();
    sorted.sort_by_key(|s| s.range().start);
    sorted.dedup_by_key(|s| s.range());
    let insert_only = text.contains(['\n', '\r']);
    let count = text.graphemes(true).count();
    let mut ranges: Vec<Range<BytePos>> = Vec::with_capacity(sorted.len());
    for (i, sel) in sorted.iter().enumerate() {
        let r = sel.range();
        let range = if !r.is_empty() || insert_only {
            r
        } else {
            let body_end = snapshot
                .line_range(snapshot.byte_to_line(r.start)?, false)?
                .end;
            let limit = sorted
                .get(i + 1)
                .map_or(body_end, |n| BytePos(n.range().start.0.min(body_end.0)));
            let mut end = r.start;
            for _ in 0..count {
                if end >= limit {
                    break;
                }
                match snapshot.next_grapheme(end)? {
                    Some(next) if next <= limit => end = next,
                    _ => break,
                }
            }
            r.start..end
        };
        if let Some(previous) = ranges.last()
            && range.start < previous.end
        {
            return Err(EditError::InvalidRange);
        }
        ranges.push(range);
    }
    let mut edits = Vec::with_capacity(ranges.len());
    let mut carets = Vec::with_capacity(ranges.len());
    let mut delta: isize = 0;
    for range in ranges {
        let start = (range.start.0 as isize + delta) as usize;
        carets.push(Selection::caret(BytePos(start + text.len())));
        delta += text.len() as isize - (range.end.0 - range.start.0) as isize;
        edits.push(Edit {
            range,
            replacement: text.to_owned(),
        });
    }
    Ok(Transaction {
        edits,
        selections: Some(carets),
    })
}

fn to_hiragana(input: &str) -> String {
    input
        .chars()
        .map(|c| match c as u32 {
            0x30A1..=0x30F6 | 0x30FD | 0x30FE => char::from_u32(c as u32 - 0x60).unwrap_or(c),
            _ => c,
        })
        .collect()
}

fn to_katakana(input: &str) -> String {
    input
        .chars()
        .map(|c| match c as u32 {
            0x3041..=0x3096 | 0x309D | 0x309E => char::from_u32(c as u32 + 0x60).unwrap_or(c),
            _ => c,
        })
        .collect()
}

fn to_halfwidth(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for c in input.chars() {
        match c {
            '\u{3000}' => out.push(' '),
            '\u{FF01}'..='\u{FF5E}' => {
                out.push(char::from_u32(c as u32 - 0xFEE0).unwrap_or(c));
            }
            _ => {
                if let Some(hw) = fullwidth_kana_to_halfwidth(c) {
                    out.push_str(hw);
                } else {
                    out.push(c);
                }
            }
        }
    }
    out
}

fn to_fullwidth(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ' ' => out.push('\u{3000}'),
            '!'..='~' => out.push(char::from_u32(c as u32 + 0xFEE0).unwrap_or(c)),
            _ => {
                if let Some(&next) = chars.peek()
                    && let Some(voiced) = halfwidth_kana_voiced_to_fullwidth(c, next)
                {
                    out.push(voiced);
                    chars.next();
                } else if let Some(fw) = halfwidth_kana_to_fullwidth(c) {
                    out.push(fw);
                } else {
                    out.push(c);
                }
            }
        }
    }
    out
}

fn fullwidth_kana_to_halfwidth(c: char) -> Option<&'static str> {
    Some(match c {
        '。' => "｡",
        '「' => "｢",
        '」' => "｣",
        '、' => "､",
        '・' => "･",
        'ヲ' => "ｦ",
        'ァ' => "ｧ",
        'ィ' => "ｨ",
        'ゥ' => "ｩ",
        'ェ' => "ｪ",
        'ォ' => "ｫ",
        'ャ' => "ｬ",
        'ュ' => "ｭ",
        'ョ' => "ｮ",
        'ッ' => "ｯ",
        'ー' => "ｰ",
        'ア' => "ｱ",
        'イ' => "ｲ",
        'ウ' => "ｳ",
        'エ' => "ｴ",
        'オ' => "ｵ",
        'カ' => "ｶ",
        'キ' => "ｷ",
        'ク' => "ｸ",
        'ケ' => "ｹ",
        'コ' => "ｺ",
        'サ' => "ｻ",
        'シ' => "ｼ",
        'ス' => "ｽ",
        'セ' => "ｾ",
        'ソ' => "ｿ",
        'タ' => "ﾀ",
        'チ' => "ﾁ",
        'ツ' => "ﾂ",
        'テ' => "ﾃ",
        'ト' => "ﾄ",
        'ナ' => "ﾅ",
        'ニ' => "ﾆ",
        'ヌ' => "ﾇ",
        'ネ' => "ﾈ",
        'ノ' => "ﾉ",
        'ハ' => "ﾊ",
        'ヒ' => "ﾋ",
        'フ' => "ﾌ",
        'ヘ' => "ﾍ",
        'ホ' => "ﾎ",
        'マ' => "ﾏ",
        'ミ' => "ﾐ",
        'ム' => "ﾑ",
        'メ' => "ﾒ",
        'モ' => "ﾓ",
        'ヤ' => "ﾔ",
        'ユ' => "ﾕ",
        'ヨ' => "ﾖ",
        'ラ' => "ﾗ",
        'リ' => "ﾘ",
        'ル' => "ﾙ",
        'レ' => "ﾚ",
        'ロ' => "ﾛ",
        'ワ' => "ﾜ",
        'ン' => "ﾝ",
        'ガ' => "ｶﾞ",
        'ギ' => "ｷﾞ",
        'グ' => "ｸﾞ",
        'ゲ' => "ｹﾞ",
        'ゴ' => "ｺﾞ",
        'ザ' => "ｻﾞ",
        'ジ' => "ｼﾞ",
        'ズ' => "ｽﾞ",
        'ゼ' => "ｾﾞ",
        'ゾ' => "ｿﾞ",
        'ダ' => "ﾀﾞ",
        'ヂ' => "ﾁﾞ",
        'ヅ' => "ﾂﾞ",
        'デ' => "ﾃﾞ",
        'ド' => "ﾄﾞ",
        'バ' => "ﾊﾞ",
        'ビ' => "ﾋﾞ",
        'ブ' => "ﾌﾞ",
        'ベ' => "ﾍﾞ",
        'ボ' => "ﾎﾞ",
        'パ' => "ﾊﾟ",
        'ピ' => "ﾋﾟ",
        'プ' => "ﾌﾟ",
        'ペ' => "ﾍﾟ",
        'ポ' => "ﾎﾟ",
        'ヴ' => "ｳﾞ",
        // The spacing voiced / semi-voiced marks (source review L3: round trip with ﾞﾟ).
        '゛' => "ﾞ",
        '゜' => "ﾟ",
        _ => return None,
    })
}

fn halfwidth_kana_voiced_to_fullwidth(base: char, mark: char) -> Option<char> {
    match mark {
        'ﾞ' => Some(match base {
            'ｶ' => 'ガ',
            'ｷ' => 'ギ',
            'ｸ' => 'グ',
            'ｹ' => 'ゲ',
            'ｺ' => 'ゴ',
            'ｻ' => 'ザ',
            'ｼ' => 'ジ',
            'ｽ' => 'ズ',
            'ｾ' => 'ゼ',
            'ｿ' => 'ゾ',
            'ﾀ' => 'ダ',
            'ﾁ' => 'ヂ',
            'ﾂ' => 'ヅ',
            'ﾃ' => 'デ',
            'ﾄ' => 'ド',
            'ﾊ' => 'バ',
            'ﾋ' => 'ビ',
            'ﾌ' => 'ブ',
            'ﾍ' => 'ベ',
            'ﾎ' => 'ボ',
            'ｳ' => 'ヴ',
            _ => return None,
        }),
        'ﾟ' => Some(match base {
            'ﾊ' => 'パ',
            'ﾋ' => 'ピ',
            'ﾌ' => 'プ',
            'ﾍ' => 'ペ',
            'ﾎ' => 'ポ',
            _ => return None,
        }),
        _ => None,
    }
}

fn halfwidth_kana_to_fullwidth(c: char) -> Option<char> {
    Some(match c {
        '｡' => '。',
        '｢' => '「',
        '｣' => '」',
        '､' => '、',
        '･' => '・',
        'ｦ' => 'ヲ',
        'ｧ' => 'ァ',
        'ｨ' => 'ィ',
        'ｩ' => 'ゥ',
        'ｪ' => 'ェ',
        'ｫ' => 'ォ',
        'ｬ' => 'ャ',
        'ｭ' => 'ュ',
        'ｮ' => 'ョ',
        'ｯ' => 'ッ',
        'ｰ' => 'ー',
        'ｱ' => 'ア',
        'ｲ' => 'イ',
        'ｳ' => 'ウ',
        'ｴ' => 'エ',
        'ｵ' => 'オ',
        'ｶ' => 'カ',
        'ｷ' => 'キ',
        'ｸ' => 'ク',
        'ｹ' => 'ケ',
        'ｺ' => 'コ',
        'ｻ' => 'サ',
        'ｼ' => 'シ',
        'ｽ' => 'ス',
        'ｾ' => 'セ',
        'ｿ' => 'ソ',
        'ﾀ' => 'タ',
        'ﾁ' => 'チ',
        'ﾂ' => 'ツ',
        'ﾃ' => 'テ',
        'ﾄ' => 'ト',
        'ﾅ' => 'ナ',
        'ﾆ' => 'ニ',
        'ﾇ' => 'ヌ',
        'ﾈ' => 'ネ',
        'ﾉ' => 'ノ',
        'ﾊ' => 'ハ',
        'ﾋ' => 'ヒ',
        'ﾌ' => 'フ',
        'ﾍ' => 'ヘ',
        'ﾎ' => 'ホ',
        'ﾏ' => 'マ',
        'ﾐ' => 'ミ',
        'ﾑ' => 'ム',
        'ﾒ' => 'メ',
        'ﾓ' => 'モ',
        'ﾔ' => 'ヤ',
        'ﾕ' => 'ユ',
        'ﾖ' => 'ヨ',
        'ﾗ' => 'ラ',
        'ﾘ' => 'リ',
        'ﾙ' => 'ル',
        'ﾚ' => 'レ',
        'ﾛ' => 'ロ',
        'ﾜ' => 'ワ',
        'ﾝ' => 'ン',
        'ﾞ' => '゛',
        'ﾟ' => '゜',
        _ => return None,
    })
}

fn tabs_to_spaces(input: &str, tab_width: usize) -> String {
    let mut out = String::with_capacity(input.len());
    let mut col = 0usize;
    for cluster in input.graphemes(true) {
        if cluster == "\n" || cluster == "\r" || cluster == "\r\n" {
            out.push_str(cluster);
            col = 0;
        } else if cluster == "\t" {
            let spaces = tab_width - (col % tab_width);
            out.extend(std::iter::repeat_n(' ', spaces));
            col += spaces;
        } else {
            out.push_str(cluster);
            col += cluster.width();
        }
    }
    out
}

fn spaces_to_tabs(input: &str, tab_width: usize) -> String {
    let mut out = String::with_capacity(input.len());
    let mut col = 0usize;
    let mut pending_spaces = 0usize;
    for cluster in input.graphemes(true) {
        if cluster == " " {
            pending_spaces += 1;
            col += 1;
            if col.is_multiple_of(tab_width) {
                if pending_spaces >= 2 {
                    out.push('\t');
                } else {
                    out.extend(std::iter::repeat_n(' ', pending_spaces));
                }
                pending_spaces = 0;
            }
        } else {
            if pending_spaces > 0 {
                out.extend(std::iter::repeat_n(' ', pending_spaces));
                pending_spaces = 0;
            }
            if cluster == "\n" || cluster == "\r" || cluster == "\r\n" {
                out.push_str(cluster);
                col = 0;
            } else if cluster == "\t" {
                out.push('\t');
                col += tab_width - (col % tab_width);
            } else {
                out.push_str(cluster);
                col += cluster.width();
            }
        }
    }
    if pending_spaces > 0 {
        out.extend(std::iter::repeat_n(' ', pending_spaces));
    }
    out
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum WordClass {
    Space,
    AsciiWord,
    FullwidthAlnum,
    Hiragana,
    Katakana,
    Kanji,
    Punct,
}

fn word_class(cluster: &str) -> WordClass {
    let Some(c) = cluster.chars().next() else {
        return WordClass::Space;
    };
    word_class_of_char(c)
}

/// The [`WordClass`] of a grapheme cluster, from its first scalar (Phase 8-8-7: shared with
/// the Vi word motions, which scan without copying the line).
pub(crate) fn word_class_of_char(c: char) -> WordClass {
    if c.is_whitespace() {
        WordClass::Space
    } else if c.is_ascii_alphanumeric() || c == '_' {
        WordClass::AsciiWord
    } else if matches!(
        c as u32,
        0xFF10..=0xFF19 | 0xFF21..=0xFF3A | 0xFF41..=0xFF5A | 0xFF3F
    ) {
        WordClass::FullwidthAlnum
    } else if matches!(c as u32, 0x3040..=0x309F) {
        WordClass::Hiragana
    } else if matches!(c as u32, 0x30A0..=0x30FF | 0xFF66..=0xFF9F) {
        WordClass::Katakana
    } else if matches!(c as u32, 0x4E00..=0x9FFF | 0x3400..=0x4DBF) {
        WordClass::Kanji
    } else {
        WordClass::Punct
    }
}

/// Phase 8-8-6: whether `range` is exactly the word [`word_range_at`] gives at its start,
/// looking only at the graphemes inside and next to it (no line copy), so testing many
/// matches stays linear. Line endings end a word.
pub(crate) fn is_whole_word(snapshot: &Snapshot, range: &Range<BytePos>) -> bool {
    if range.is_empty() {
        return false;
    }
    let Ok(inner) = snapshot.text(range.clone()) else {
        return false;
    };
    if inner.contains(['\r', '\n']) {
        return false;
    }
    let mut clusters = inner.graphemes(true);
    let Some(first) = clusters.next() else {
        return false;
    };
    let class = word_class(first);
    if clusters.any(|g| word_class(g) != class) {
        return false;
    }
    let neighbour = |from: Option<BytePos>, to: Option<BytePos>| -> bool {
        match (from, to) {
            (Some(a), Some(b)) => snapshot
                .text(a..b)
                .is_ok_and(|g| g.contains(['\r', '\n']) || word_class(&g) != class),
            _ => true,
        }
    };
    let before = snapshot.previous_grapheme(range.start).ok().flatten();
    let after = snapshot.next_grapheme(range.end).ok().flatten();
    neighbour(before, Some(range.start)) && neighbour(Some(range.end), after)
}

/// Returns the Sakura-compatible word byte range containing `pos` on its logical line.
///
/// Groups contiguous grapheme clusters sharing the same [`WordClass`] (ASCII identifier/number
/// including `_`, fullwidth alphanumeric, hiragana, katakana including halfwidth, kanji,
/// whitespace, or punctuation/emoji). Never crosses line endings or splits grapheme clusters.
pub fn word_range_at(snapshot: &Snapshot, pos: BytePos) -> Result<Range<BytePos>, EditError> {
    snapshot.validate_position(pos)?;
    let line = snapshot.byte_to_line(pos)?;
    let body = snapshot.line_range(line, false)?;
    if body.is_empty() {
        return Ok(body.start..body.start);
    }
    let slice = snapshot.text(body.clone())?;
    let clusters: Vec<(usize, &str)> = slice.grapheme_indices(true).collect();
    if clusters.is_empty() {
        return Ok(body.start..body.start);
    }
    let rel = pos.0.saturating_sub(body.start.0);
    let idx = if rel >= slice.len() {
        clusters.len() - 1
    } else {
        clusters
            .iter()
            .position(|(off, g)| rel >= *off && rel < *off + g.len())
            .unwrap_or(clusters.len() - 1)
    };
    let target_class = word_class(clusters[idx].1);
    let mut start_idx = idx;
    while start_idx > 0 && word_class(clusters[start_idx - 1].1) == target_class {
        start_idx -= 1;
    }
    let mut end_idx = idx + 1;
    while end_idx < clusters.len() && word_class(clusters[end_idx].1) == target_class {
        end_idx += 1;
    }
    let start_byte = BytePos(body.start.0 + clusters[start_idx].0);
    let end_byte = if end_idx < clusters.len() {
        BytePos(body.start.0 + clusters[end_idx].0)
    } else {
        body.end
    };
    Ok(start_byte..end_byte)
}

/// Finds the next word boundary from `pos` on the current line or crossing into the next line.
pub fn next_word_boundary(snapshot: &Snapshot, pos: BytePos) -> Result<BytePos, EditError> {
    let line = snapshot.byte_to_line(pos)?;
    let body = snapshot.line_range(line, false)?;
    if pos >= body.end {
        return Ok(snapshot.next_grapheme(pos)?.unwrap_or(pos));
    }
    let slice = snapshot.text(pos..body.end)?;
    let mut iter = slice.grapheme_indices(true).peekable();
    let Some((_, first)) = iter.next() else {
        return Ok(body.end);
    };
    let mut cls = word_class(first);
    if cls == WordClass::Space {
        while let Some(&(_, g)) = iter.peek() {
            if word_class(g) != WordClass::Space {
                cls = word_class(g);
                break;
            }
            iter.next();
        }
    }
    for (idx, g) in iter {
        if word_class(g) != cls {
            return Ok(BytePos(pos.0 + idx));
        }
    }
    Ok(body.end)
}

/// Finds the previous word boundary from `pos` on the current line or crossing into the previous line.
pub fn previous_word_boundary(snapshot: &Snapshot, pos: BytePos) -> Result<BytePos, EditError> {
    let line = snapshot.byte_to_line(pos)?;
    let body = snapshot.line_range(line, false)?;
    if pos <= body.start {
        return Ok(snapshot.previous_grapheme(pos)?.unwrap_or(pos));
    }
    let slice = snapshot.text(body.start..pos)?;
    let clusters: Vec<(usize, &str)> = slice.grapheme_indices(true).collect();
    let mut i = clusters.len();
    while i > 0 && word_class(clusters[i - 1].1) == WordClass::Space {
        i -= 1;
    }
    if i == 0 {
        return Ok(body.start);
    }
    let cls = word_class(clusters[i - 1].1);
    while i > 0 && word_class(clusters[i - 1].1) == cls {
        i -= 1;
    }
    Ok(BytePos(body.start.0 + clusters[i].0))
}

const BRACKET_PAIRS: [(char, char); 7] = [
    ('(', ')'),
    ('[', ']'),
    ('{', '}'),
    ('「', '」'),
    ('『', '』'),
    ('（', '）'),
    ('【', '】'),
];

const MAX_BRACKET_SCAN_BYTES: usize = 64 * 1024;

pub type BracketPair = (Range<BytePos>, Range<BytePos>);

/// Finds the matching bracket byte range for a bracket at or immediately before `pos`.
pub fn matching_bracket(
    snapshot: &Snapshot,
    pos: BytePos,
) -> Result<Option<BracketPair>, EditError> {
    snapshot.validate_position(pos)?;
    let mut probe = pos;
    let mut found: Option<(Range<BytePos>, char, char, bool)> = None;
    for candidate in [Some(pos), snapshot.previous_grapheme(pos)?]
        .into_iter()
        .flatten()
    {
        let Some(next) = snapshot.next_grapheme(candidate)? else {
            continue;
        };
        let text = snapshot.text(candidate..next)?;
        let mut chars = text.chars();
        if let (Some(ch), None) = (chars.next(), chars.next()) {
            for (open, close) in BRACKET_PAIRS {
                if ch == open {
                    probe = candidate;
                    found = Some((candidate..next, open, close, true));
                    break;
                } else if ch == close {
                    probe = candidate;
                    found = Some((candidate..next, open, close, false));
                    break;
                }
            }
        }
        if found.is_some() {
            break;
        }
    }
    let Some((origin, open, close, forward)) = found else {
        return Ok(None);
    };
    let len = snapshot.byte_len();
    let mut depth = 0usize;
    if forward {
        let mut scan_end = (origin.end.0 + MAX_BRACKET_SCAN_BYTES).min(len);
        while scan_end > origin.end.0 && snapshot.validate_position(BytePos(scan_end)).is_err() {
            scan_end -= 1;
        }
        let text = snapshot.text(origin.end..BytePos(scan_end))?;
        for (idx, ch) in text.char_indices() {
            if ch == open {
                depth += 1;
            } else if ch == close {
                if depth == 0 {
                    let start = BytePos(origin.end.0 + idx);
                    let end = BytePos(start.0 + ch.len_utf8());
                    return Ok(Some((origin, start..end)));
                }
                depth -= 1;
            }
        }
    } else {
        let mut scan_start = probe.0.saturating_sub(MAX_BRACKET_SCAN_BYTES);
        while scan_start < probe.0 && snapshot.validate_position(BytePos(scan_start)).is_err() {
            scan_start += 1;
        }
        let text = snapshot.text(BytePos(scan_start)..probe)?;
        for (idx, ch) in text.char_indices().rev() {
            if ch == close {
                depth += 1;
            } else if ch == open {
                if depth == 0 {
                    let start = BytePos(scan_start + idx);
                    let end = BytePos(start.0 + ch.len_utf8());
                    return Ok(Some((origin, start..end)));
                }
                depth -= 1;
            }
        }
    }
    Ok(None)
}
