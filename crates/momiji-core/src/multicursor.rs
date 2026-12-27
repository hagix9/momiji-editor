// SPDX-License-Identifier: Apache-2.0
//! Phase 8-8-6 (Stage B): multiple-cursor selection operations.
//!
//! Every function takes the current selections and returns the new ones; the document's
//! normalisation (`Document::set_selections`: sorted, overlaps merged) stays the single source
//! of truth. Nothing here edits text. Positions are always grapheme boundaries, and columns
//! are display columns (East Asian wide characters count two, tabs reach the next tab stop),
//! never byte or scalar counts.

use std::ops::Range;

use crate::{
    BytePos, Column, EditError, LineIndex, Selection, Snapshot,
    ops::word_range_at,
    position::{GraphemeScan, grapheme_width},
};

/// The most carets / selections a multiple-cursor operation creates (Phase 8-8-6 B-6).
/// Five times the 2,000-selection undo boundary test of Phase 8-8-5 and ten times the
/// 1,000-caret typing performance test; 10,000 selections take 320 KB per history side.
pub const MAX_SELECTIONS: usize = 10_000;

/// The result of an occurrence search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Occurrence {
    /// The selections with the new occurrence added; `added` is that occurrence.
    Added {
        selections: Vec<Selection>,
        added: Range<BytePos>,
    },
    /// Every occurrence is already selected.
    AllSelected,
    /// Nothing to search for (an empty word, e.g. a caret on an empty line).
    Nothing,
}

/// What [`add_occurrence`] searches for: the text, and whether only whole words match (a
/// caret's word, as in other editors; a selected text matches anywhere). Case-sensitive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Needle {
    pub text: String,
    pub whole_word: bool,
}

/// The byte position of the grapheme boundary on `line` at display `column`, or the line end
/// when the line is shorter. A wide character or tab that spans `column` is not split: the
/// position before it is taken.
pub fn byte_at_column(
    snapshot: &Snapshot,
    line: LineIndex,
    column: Column,
    tab_width: usize,
) -> Result<BytePos, EditError> {
    if tab_width == 0 {
        return Err(EditError::InvalidTabWidth);
    }
    let body = snapshot.line_range(line, false)?;
    let mut at = body.start;
    let mut current = 0usize;
    let mut graphemes = GraphemeScan::new(&snapshot.rope, at, true);
    while at < body.end {
        let next = graphemes.step()?.ok_or(EditError::OutOfBounds)?;
        let width = grapheme_width(&snapshot.rope, at..next, current, tab_width)?;
        let end = current.checked_add(width).ok_or(EditError::SizeLimit)?;
        if end > column.0 {
            break;
        }
        at = next;
        current = end;
    }
    Ok(at)
}

/// Adds a caret one line above the topmost selection head (`below == false`) or below the
/// bottommost one, at the same display column. Unchanged at the first / last line. Refused
/// (`SizeLimit`) past [`MAX_SELECTIONS`].
pub fn add_caret_vertical(
    snapshot: &Snapshot,
    selections: &[Selection],
    below: bool,
    tab_width: usize,
) -> Result<Vec<Selection>, EditError> {
    add_caret_vertical_at(snapshot, selections, below, tab_width, None).map(|(next, _)| next)
}

/// [`add_caret_vertical`] keeping `column` (the display column the first caret of a run of
/// these commands had, so a short line in between does not move later carets left). With
/// `None` the edge caret's own column is used. Returns the selections and the column used.
pub fn add_caret_vertical_at(
    snapshot: &Snapshot,
    selections: &[Selection],
    below: bool,
    tab_width: usize,
    column: Option<Column>,
) -> Result<(Vec<Selection>, Column), EditError> {
    let edge = if below {
        selections.iter().max_by_key(|s| s.head)
    } else {
        selections.iter().min_by_key(|s| s.head)
    };
    let Some(edge) = edge else {
        return Ok((selections.to_vec(), column.unwrap_or(Column(0))));
    };
    let column = match column {
        Some(column) => column,
        None => snapshot.logical_column(edge.head, tab_width)?,
    };
    let line = snapshot.byte_to_line(edge.head)?;
    let target = if below {
        if line.0 + 1 >= snapshot.line_count() {
            return Ok((selections.to_vec(), column));
        }
        LineIndex(line.0 + 1)
    } else {
        let Some(previous) = line.0.checked_sub(1) else {
            return Ok((selections.to_vec(), column));
        };
        LineIndex(previous)
    };
    if selections.len() >= MAX_SELECTIONS {
        return Err(EditError::SizeLimit);
    }
    let position = byte_at_column(snapshot, target, column, tab_width)?;
    let mut next = selections.to_vec();
    next.push(Selection::caret(position));
    Ok((next, column))
}

/// The needle of an occurrence command, with the range of the word it was taken from when
/// there were only carets.
pub type OccurrenceNeedle = (Needle, Option<Range<BytePos>>);

/// The needle for the occurrence commands: with only carets, the word at the primary
/// (first) caret; otherwise the text of the primary non-empty selection.
pub fn occurrence_needle(
    snapshot: &Snapshot,
    selections: &[Selection],
) -> Result<Option<OccurrenceNeedle>, EditError> {
    if let Some(selected) = selections.iter().find(|s| !s.range().is_empty()) {
        let text = snapshot.text(selected.range())?;
        return Ok(Some((
            Needle {
                text,
                whole_word: false,
            },
            None,
        )));
    }
    let Some(primary) = selections.first() else {
        return Ok(None);
    };
    let word = word_range_at(snapshot, primary.head)?;
    if word.is_empty() {
        return Ok(None);
    }
    let text = snapshot.text(word.clone())?;
    if text.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some((
        Needle {
            text,
            whole_word: true,
        },
        Some(word),
    )))
}

fn whole_word_at(snapshot: &Snapshot, range: &Range<BytePos>) -> bool {
    crate::ops::is_whole_word(snapshot, range)
}

/// Every occurrence of `needle` in `scope` (the whole text when `None`), in order, at most
/// `limit + 1` (so a caller can tell that the limit was exceeded).
pub fn find_occurrences(
    snapshot: &Snapshot,
    needle: &Needle,
    scope: Option<Range<BytePos>>,
    limit: usize,
) -> Result<Vec<Range<BytePos>>, EditError> {
    if needle.text.is_empty() {
        return Ok(Vec::new());
    }
    let scope = scope.unwrap_or(BytePos(0)..BytePos(snapshot.byte_len()));
    let text = snapshot.text(scope.clone())?;
    let mut found = Vec::new();
    for (offset, _) in text.match_indices(needle.text.as_str()) {
        let range =
            BytePos(scope.start.0 + offset)..BytePos(scope.start.0 + offset + needle.text.len());
        // Matches that split a grapheme (a combining mark after the needle, a CRLF) are not
        // occurrences.
        if snapshot.validate_position(range.start).is_err()
            || snapshot.validate_position(range.end).is_err()
            || !grapheme_boundary(snapshot, range.start)
            || !grapheme_boundary(snapshot, range.end)
        {
            continue;
        }
        if needle.whole_word && !whole_word_at(snapshot, &range) {
            continue;
        }
        found.push(range);
        if found.len() > limit {
            break;
        }
    }
    Ok(found)
}

fn grapheme_boundary(snapshot: &Snapshot, position: BytePos) -> bool {
    if position.0 == 0 || position.0 == snapshot.byte_len() {
        return true;
    }
    snapshot
        .previous_grapheme(position)
        .ok()
        .flatten()
        .and_then(|previous| snapshot.next_grapheme(previous).ok().flatten())
        == Some(position)
}

/// Adds the next (`forward`) or previous occurrence of `needle` after / before `from`,
/// wrapping around the document, skipping occurrences that are already selected.
pub fn add_occurrence(
    snapshot: &Snapshot,
    selections: &[Selection],
    needle: &Needle,
    from: Range<BytePos>,
    forward: bool,
) -> Result<Occurrence, EditError> {
    if needle.text.is_empty() {
        return Ok(Occurrence::Nothing);
    }
    if selections.len() >= MAX_SELECTIONS {
        return Err(EditError::SizeLimit);
    }
    let all = find_occurrences(snapshot, needle, None, usize::MAX - 1)?;
    let selected = |range: &Range<BytePos>| {
        selections
            .iter()
            .any(|s| s.range() == *range || overlaps(&s.range(), range))
    };
    let ordered: Box<dyn Iterator<Item = &Range<BytePos>>> = if forward {
        let split = all.partition_point(|r| r.start < from.end);
        Box::new(all[split..].iter().chain(all[..split].iter()))
    } else {
        let split = all.partition_point(|r| r.start < from.start);
        Box::new(all[..split].iter().rev().chain(all[split..].iter().rev()))
    };
    for range in ordered {
        if !selected(range) {
            let mut next = selections.to_vec();
            next.push(Selection {
                anchor: range.start,
                head: range.end,
            });
            return Ok(Occurrence::Added {
                selections: next,
                added: range.clone(),
            });
        }
    }
    Ok(Occurrence::AllSelected)
}

fn overlaps(a: &Range<BytePos>, b: &Range<BytePos>) -> bool {
    a.start < b.end && b.start < a.end
}

/// Selects every occurrence of the primary word / selection. `SizeLimit` (selections
/// unchanged) when there are more than [`MAX_SELECTIONS`].
pub fn select_all_occurrences(
    snapshot: &Snapshot,
    selections: &[Selection],
) -> Result<Option<Vec<Selection>>, EditError> {
    let Some((needle, _)) = occurrence_needle(snapshot, selections)? else {
        return Ok(None);
    };
    let found = find_occurrences(snapshot, &needle, None, MAX_SELECTIONS)?;
    if found.len() > MAX_SELECTIONS {
        return Err(EditError::SizeLimit);
    }
    Ok(Some(
        found
            .into_iter()
            .map(|r| Selection {
                anchor: r.start,
                head: r.end,
            })
            .collect(),
    ))
}

/// A caret at the end of every line each selection covers (a selection ending at the start
/// of a line does not cover that line). `SizeLimit` past [`MAX_SELECTIONS`].
pub fn carets_at_line_ends(
    snapshot: &Snapshot,
    selections: &[Selection],
) -> Result<Vec<Selection>, EditError> {
    let mut carets = Vec::new();
    for selection in selections {
        let range = selection.range();
        let first = snapshot.byte_to_line(range.start)?;
        let mut last = snapshot.byte_to_line(range.end)?;
        if last > first && snapshot.line_range(last, false)?.start == range.end {
            last = LineIndex(last.0 - 1);
        }
        for line in first.0..=last.0 {
            if carets.len() >= MAX_SELECTIONS {
                return Err(EditError::SizeLimit);
            }
            carets.push(Selection::caret(
                snapshot.line_range(LineIndex(line), false)?.end,
            ));
        }
    }
    Ok(carets)
}

/// Removes the caret or selection containing `position` (a click on it), if more than one
/// remains; `None` when nothing is there.
pub fn remove_selection_at(selections: &[Selection], position: BytePos) -> Option<Vec<Selection>> {
    if selections.len() < 2 {
        return None;
    }
    let index = selections.iter().position(|s| {
        let r = s.range();
        if r.is_empty() {
            r.start == position
        } else {
            r.start <= position && position <= r.end
        }
    })?;
    let mut next = selections.to_vec();
    next.remove(index);
    Some(next)
}
