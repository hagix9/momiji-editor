// SPDX-License-Identifier: Apache-2.0
//! Phase 8-9-1: small Markdown editing helpers (list continuation on Enter and inline marker
//! toggles). Pure planning functions: they return one [`Transaction`] (edits plus the
//! resulting selections) that the caller applies through the normal edit path, so undo,
//! read-only checks and encodings behave as for any other edit.

use std::ops::Range;

use crate::{BytePos, Edit, EditError, Selection, Snapshot, Transaction};

/// The list or quote prefix of a line: its length in bytes and the prefix a continued line
/// starts with.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ListPrefix {
    /// Bytes of the line taken by indentation, marker and the space after it.
    pub len: usize,
    /// What a new line continuing the list starts with (next number, unchecked task).
    pub next: String,
}

/// Recognises a list item (`-`, `*`, `+`, `1.`, `1)`, optionally followed by a task box) or a
/// block quote (`>`) at the start of `line` (without its line break). A thematic break such
/// as `* * *` or `- - -` is not a list.
pub fn list_prefix(line: &str) -> Option<ListPrefix> {
    let indent_len = line.len() - line.trim_start_matches([' ', '\t']).len();
    let indent = &line[..indent_len];
    let rest = &line[indent_len..];
    if is_thematic_break(rest) {
        return None;
    }
    if rest.starts_with('>') {
        let quote_len = rest.len() - rest.trim_start_matches(['>', ' ']).len();
        let quote = &rest[..quote_len];
        let next = if quote.ends_with(' ') {
            format!("{indent}{quote}")
        } else {
            format!("{indent}{quote} ")
        };
        return Some(ListPrefix {
            len: indent_len + quote_len,
            next,
        });
    }
    let bytes = rest.as_bytes();
    let (marker_len, next_marker) = match bytes.first()? {
        b'-' | b'*' | b'+' => (1, (bytes[0] as char).to_string()),
        b'0'..=b'9' => {
            let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
            if digits > 9 {
                return None;
            }
            let delim = *bytes.get(digits)?;
            if delim != b'.' && delim != b')' {
                return None;
            }
            let number: u64 = rest[..digits].parse().ok()?;
            (digits + 1, format!("{}{}", number + 1, delim as char))
        }
        _ => return None,
    };
    // The marker must be followed by a space or a tab (or end the line: an empty item).
    let after_marker = &rest[marker_len..];
    let space_len = match after_marker.as_bytes().first() {
        None => 0,
        Some(b' ' | b'\t') => 1,
        Some(_) => return None,
    };
    let mut len = indent_len + marker_len + space_len;
    let mut next = format!("{indent}{next_marker} ");
    let content = &line[len..];
    for task in ["[ ] ", "[x] ", "[X] "] {
        // A task box followed by a space, or ending the line (an empty task item).
        let bare = &task[..3];
        if content.starts_with(task) || content.trim_end_matches(['\r', '\n']) == bare {
            len += if content.starts_with(task) {
                task.len()
            } else {
                bare.len()
            };
            next.push_str("[ ] ");
            break;
        }
    }
    if space_len == 0 && len < line.len() {
        return None;
    }
    Some(ListPrefix { len, next })
}

/// CommonMark thematic break: three or more of the same `-`, `*` or `_`, with only spaces or
/// tabs between them.
fn is_thematic_break(rest: &str) -> bool {
    let marks: Vec<char> = rest.chars().filter(|c| !matches!(c, ' ' | '\t')).collect();
    marks.len() >= 3 && matches!(marks[0], '-' | '*' | '_') && marks.iter().all(|c| *c == marks[0])
}

/// Plans Enter for Markdown lists. `None` when no selection is in a list item (the caller
/// keeps its own Enter), or when two selections share a line (the plain Enter handles that).
///
/// For each selection on a list item, after the prefix:
/// - an empty item (nothing after the prefix, caret at the end of the line, no selected text)
///   ends the list: the prefix is removed and no line break is inserted;
/// - otherwise the selection is replaced by a line break and the continued prefix.
///
/// Other selections get a line break followed by `indent_others` (their leading indentation
/// when `true`). Selections keep their original order (the primary one stays primary).
pub fn list_newline(
    snapshot: &Snapshot,
    selections: &[Selection],
    newline: &str,
    indent_others: bool,
) -> Result<Option<Transaction>, EditError> {
    if selections.is_empty() {
        return Ok(None);
    }
    let mut order: Vec<usize> = (0..selections.len()).collect();
    order.sort_by_key(|&i| selections[i].range().start);
    let mut planned: Vec<(usize, Range<BytePos>, String, usize)> =
        Vec::with_capacity(selections.len());
    let mut any_list = false;
    let mut last_line = None;
    // The selections are visited in document order, so one forward scan finds the fences for
    // all of them (at most `CODE_FENCE_SCAN_LIMIT` bytes per Enter, whatever the cursor count).
    let mut fences = FenceScan::default();
    for &i in &order {
        let range = selections[i].range();
        let line = snapshot.byte_to_line(range.start)?;
        if snapshot.byte_to_line(range.end)? != line || last_line == Some(line) {
            return Ok(None);
        }
        last_line = Some(line);
        let body = snapshot.line_range(line, false)?;
        let text = snapshot.text(body.clone())?;
        let caret_in_line = range.start.0 - body.start.0;
        // Phase 8-9-1-R1 (P891-IA-05): a list-like line inside a fenced code block is code.
        let prefix = list_prefix(&text)
            .filter(|p| p.len <= caret_in_line)
            .filter(|_| !matches!(fences.inside(snapshot, line), Ok(true)));
        match prefix {
            Some(prefix) => {
                any_list = true;
                let content_empty = text[prefix.len..].trim().is_empty();
                if content_empty && range.is_empty() && range.end == body.end {
                    // End the list: drop the prefix, keep the caret on this (now empty) line.
                    planned.push((i, body.clone(), String::new(), 0));
                } else {
                    let replacement = format!("{newline}{}", prefix.next);
                    let caret = replacement.len();
                    planned.push((i, range, replacement, caret));
                }
            }
            None => {
                let indent = if indent_others {
                    crate::ops::leading_indent_before(snapshot, range.start)?
                } else {
                    String::new()
                };
                let replacement = format!("{newline}{indent}");
                let caret = replacement.len();
                planned.push((i, range, replacement, caret));
            }
        }
    }
    if !any_list {
        return Ok(None);
    }
    Ok(Some(commit(selections.len(), planned)))
}

/// Phase 8-9-1-R1 (P891-IA-05): how far from the start of the document a code fence is
/// looked for: the part of the document the preview parses (`MarkdownLimits::default()`).
/// A line further down is treated as outside any fence (as before), so an Enter never scans
/// more than this.
pub const CODE_FENCE_SCAN_LIMIT: usize = 2 * 1024 * 1024;

/// A code fence line: its character (`` ` `` or `~`), its length and what follows it.
fn fence_marker(line: &str) -> Option<(u8, usize, &str)> {
    let t = line.trim_start_matches([' ', '\t']);
    let c = *t.as_bytes().first()?;
    if c != b'`' && c != b'~' {
        return None;
    }
    let n = t.bytes().take_while(|&b| b == c).count();
    (n >= 3).then(|| (c, n, &t[n..]))
}

/// Phase 8-9-1-R1 (P891-IA-05): whether line `line` lies inside a fenced code block, counting
/// fences (`` ``` `` or `~~~`, three or more, any indentation) from the start of the document.
/// A fence is closed by a line of the same character, at least as long, with nothing after
/// it; other fence lines inside are code. An unclosed fence lasts to the end. Lines after
/// [`CODE_FENCE_SCAN_LIMIT`] bytes are reported outside (not scanned). Block quote fences
/// (`> ```) are not recognised.
pub fn in_code_fence(snapshot: &Snapshot, line: crate::LineIndex) -> Result<bool, EditError> {
    FenceScan::default().inside(snapshot, line)
}

/// A forward scan for code fences: asked about lines in increasing order, it reads each part
/// of the document once.
#[derive(Default)]
struct FenceScan {
    /// Where the scan stopped (the start of a line).
    pos: usize,
    open: Option<(u8, usize)>,
}

impl FenceScan {
    fn inside(&mut self, snapshot: &Snapshot, line: crate::LineIndex) -> Result<bool, EditError> {
        let start = snapshot.line_range(line, false)?.start;
        if start.0 > CODE_FENCE_SCAN_LIMIT {
            return Ok(false);
        }
        if start.0 < self.pos {
            *self = Self::default();
        }
        let part = snapshot.text(BytePos(self.pos)..start)?;
        for l in part.lines() {
            let Some((c, n, rest)) = fence_marker(l) else {
                continue;
            };
            match self.open {
                None => {
                    if c == b'~' || !rest.contains('`') {
                        self.open = Some((c, n));
                    }
                }
                Some((oc, on)) => {
                    if c == oc && n >= on && rest.trim().is_empty() {
                        self.open = None;
                    }
                }
            }
        }
        self.pos = start.0;
        Ok(self.open.is_some())
    }
}

/// Toggles an inline marker (`**`, `*`, `` ` ``) around every selection:
/// - text already surrounded by the marker (just outside the selection, or as its first and
///   last characters) is unwrapped;
/// - other selected text is wrapped and stays selected;
/// - an empty selection gets the marker twice with the caret between them.
///
/// Refuses (`InvalidRange`) when the resulting edits of two selections would overlap.
pub fn toggle_inline_marker(
    snapshot: &Snapshot,
    selections: &[Selection],
    marker: &str,
) -> Result<Transaction, EditError> {
    let m = marker.len();
    if m == 0 || selections.is_empty() {
        return Err(EditError::InvalidRange);
    }
    let len = snapshot.byte_len();
    let text_at = |r: Range<usize>| -> Option<String> {
        if r.end > len {
            return None;
        }
        snapshot.text(BytePos(r.start)..BytePos(r.end)).ok()
    };
    let mut order: Vec<usize> = (0..selections.len()).collect();
    order.sort_by_key(|&i| selections[i].range().start);
    // (index, edits for this selection, new selection relative to the first edit start)
    let mut edits: Vec<Edit> = Vec::new();
    let mut new_sel: Vec<Option<Selection>> = vec![None; selections.len()];
    let mut delta: isize = 0;
    let mut last_end = 0usize;
    for &i in &order {
        let r = selections[i].range();
        let (s, e) = (r.start.0, r.end.0);
        // The markers just outside. With a run of one repeated character (`*`, `**`, `` ` ``),
        // count the whole run on each side: `*` is italic in runs of 1 or 3 (`***x***` is
        // bold italic), `**` is bold in runs of 2 or 3, other markers only in a run of their
        // own length. So the `*` of `**bold**` is not an italic marker around `bold`.
        let run_char = marker
            .bytes()
            .next()
            .filter(|c| marker.bytes().all(|b| b == *c) && c.is_ascii());
        let outside = match run_char {
            Some(c) => {
                let run_before = (0..s)
                    .rev()
                    .take_while(|&i| text_at(i..i + 1).is_some_and(|t| t.as_bytes() == [c]))
                    .count();
                let run_after = (e..len)
                    .take_while(|&i| text_at(i..i + 1).is_some_and(|t| t.as_bytes() == [c]))
                    .count();
                let fits = |run: usize| run == m || (run == 3 && (c == b'*' || c == b'_'));
                fits(run_before) && fits(run_after)
            }
            None => {
                s >= m
                    && text_at(s - m..s).as_deref() == Some(marker)
                    && text_at(e..e + m).as_deref() == Some(marker)
            }
        };
        let selected = text_at(s..e).ok_or(EditError::InvalidRange)?;
        let local: Vec<Edit>;
        let (ns, ne): (isize, isize);
        if s != e && outside {
            local = vec![
                Edit {
                    range: BytePos(s - m)..BytePos(s),
                    replacement: String::new(),
                },
                Edit {
                    range: BytePos(e)..BytePos(e + m),
                    replacement: String::new(),
                },
            ];
            ns = (s - m) as isize + delta;
            ne = ns + (e - s) as isize;
        } else if s != e
            && selected.len() >= 2 * m
            && selected.starts_with(marker)
            && selected.ends_with(marker)
        {
            let inner = selected[m..selected.len() - m].to_owned();
            ns = s as isize + delta;
            ne = ns + inner.len() as isize;
            local = vec![Edit {
                range: r.clone(),
                replacement: inner,
            }];
        } else {
            ns = (s + m) as isize + delta;
            ne = ns + (e - s) as isize;
            local = vec![Edit {
                range: r.clone(),
                replacement: format!("{marker}{selected}{marker}"),
            }];
        }
        let first = local.first().map_or(s, |x| x.range.start.0);
        if first < last_end {
            return Err(EditError::InvalidRange);
        }
        for x in &local {
            delta += x.replacement.len() as isize - (x.range.end.0 - x.range.start.0) as isize;
            last_end = x.range.end.0;
        }
        let anchor = BytePos(ns.max(0) as usize);
        let head = BytePos(ne.max(0) as usize);
        let backward = selections[i].head < selections[i].anchor;
        new_sel[i] = Some(if backward {
            Selection {
                anchor: head,
                head: anchor,
            }
        } else {
            Selection { anchor, head }
        });
        edits.extend(local);
    }
    Ok(Transaction {
        edits,
        selections: Some(
            new_sel
                .into_iter()
                .map(|s| s.expect("every selection"))
                .collect(),
        ),
    })
}

/// Builds the transaction from per-selection `(index, range, replacement, caret offset)` in
/// document order, keeping the selections' original order.
fn commit(count: usize, planned: Vec<(usize, Range<BytePos>, String, usize)>) -> Transaction {
    let mut carets = vec![Selection::caret(BytePos(0)); count];
    let mut edits = Vec::with_capacity(planned.len());
    let mut delta: isize = 0;
    for (i, range, replacement, caret) in planned {
        let start = (range.start.0 as isize + delta) as usize;
        carets[i] = Selection::caret(BytePos(start + caret));
        delta += replacement.len() as isize - (range.end.0 - range.start.0) as isize;
        edits.push(Edit { range, replacement });
    }
    Transaction {
        edits,
        selections: Some(carets),
    }
}
