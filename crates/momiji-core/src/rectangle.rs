// SPDX-License-Identifier: Apache-2.0
use std::ops::Range;

use crate::{
    Applied, BytePos, Column, Document, Edit, EditError, LineIndex, Revision, Snapshot,
    Transaction,
    position::{GraphemeScan, grapheme_width},
};

const MAX_RECTANGLE_COLUMN: usize = 65_536;

/// A range of logical lines and fixed-cell columns. Both ends are exclusive.
/// Nonempty selections that touch only part of a wide grapheme or tab include
/// the entire grapheme. A zero-width insertion snaps left at such a position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rectangle {
    pub rows: Range<LineIndex>,
    pub columns: Range<Column>,
}

impl Rectangle {
    pub fn copy(&self, snapshot: &Snapshot, tab_width: usize) -> Result<Vec<String>, EditError> {
        self.validate(snapshot, tab_width)?;
        (self.rows.start.0..self.rows.end.0)
            .map(|line| {
                let row = self.span(snapshot, LineIndex(line), tab_width)?;
                let mut text = snapshot.text(row.bytes)?;
                let padding = self
                    .columns
                    .end
                    .0
                    .saturating_sub(row.width.max(self.columns.start.0));
                text.try_reserve(padding)
                    .map_err(|_| EditError::SizeLimit)?;
                text.extend(std::iter::repeat_n(' ', padding));
                Ok(text)
            })
            .collect()
    }

    pub fn delete(
        &self,
        document: &mut Document,
        expected: Revision,
        tab_width: usize,
    ) -> Result<Applied, EditError> {
        self.edit(document, expected, tab_width, |_| "")
    }

    pub fn replace(
        &self,
        document: &mut Document,
        expected: Revision,
        tab_width: usize,
        replacement: &str,
    ) -> Result<Applied, EditError> {
        self.edit(document, expected, tab_width, |_| replacement)
    }

    /// Clipboard rows are already separated by the caller. Each input row
    /// replaces the corresponding selected row as one transaction.
    pub fn paste(
        &self,
        document: &mut Document,
        expected: Revision,
        tab_width: usize,
        rows: &[&str],
    ) -> Result<Applied, EditError> {
        if rows.len() != self.rows.end.0.saturating_sub(self.rows.start.0) {
            return Err(EditError::InvalidRectangle);
        }
        self.edit(document, expected, tab_width, |row| rows[row])
    }

    fn edit<'a>(
        &self,
        document: &mut Document,
        expected: Revision,
        tab_width: usize,
        replacement: impl Fn(usize) -> &'a str,
    ) -> Result<Applied, EditError> {
        if expected != document.revision() {
            return Err(EditError::StaleRevision);
        }
        if document.is_read_only() {
            return Err(EditError::ReadOnly);
        }
        let transaction =
            self.replacement_transaction(&document.snapshot(), tab_width, replacement)?;
        document.apply(transaction, expected)
    }

    /// Plans the same bounded, all-or-nothing edit without modifying a document.
    /// Application callers can preserve the original bytes through their storage boundary.
    pub fn replacement_transaction<'a>(
        &self,
        snapshot: &Snapshot,
        tab_width: usize,
        replacement: impl Fn(usize) -> &'a str,
    ) -> Result<Transaction, EditError> {
        self.validate(snapshot, tab_width)?;
        let mut edits = Vec::new();
        for (row_index, line) in (self.rows.start.0..self.rows.end.0).enumerate() {
            let new = replacement(row_index);
            if new.contains(['\r', '\n']) {
                return Err(EditError::InvalidRectangle);
            }
            let row = self.span(snapshot, LineIndex(line), tab_width)?;
            if row.bytes.is_empty() && new.is_empty() {
                continue;
            }
            let padding = if new.is_empty() {
                0
            } else {
                self.columns.start.0.saturating_sub(row.width)
            };
            let mut text = String::new();
            let size = padding.checked_add(new.len()).ok_or(EditError::SizeLimit)?;
            text.try_reserve_exact(size)
                .map_err(|_| EditError::SizeLimit)?;
            text.extend(std::iter::repeat_n(' ', padding));
            text.push_str(new);
            edits.push(Edit {
                range: row.bytes,
                replacement: text,
            });
        }
        Ok(Transaction {
            edits,
            selections: None,
        })
    }

    /// Returns the byte span painted or edited on one row of this rectangle.
    pub fn row_byte_range(
        &self,
        snapshot: &Snapshot,
        line: LineIndex,
        tab_width: usize,
    ) -> Result<Range<BytePos>, EditError> {
        self.validate(snapshot, tab_width)?;
        if !self.rows.contains(&line) {
            return Err(EditError::InvalidRectangle);
        }
        Ok(self.span(snapshot, line, tab_width)?.bytes)
    }

    fn validate(&self, snapshot: &Snapshot, tab_width: usize) -> Result<(), EditError> {
        if tab_width == 0 {
            return Err(EditError::InvalidTabWidth);
        }
        if self.rows.is_empty()
            || self.rows.end.0 > snapshot.line_count()
            || self.columns.start > self.columns.end
        {
            return Err(EditError::InvalidRectangle);
        }
        if self.columns.end.0 > MAX_RECTANGLE_COLUMN {
            return Err(EditError::SizeLimit);
        }
        Ok(())
    }

    fn span(
        &self,
        snapshot: &Snapshot,
        line: LineIndex,
        tab_width: usize,
    ) -> Result<RowSpan, EditError> {
        let body = snapshot.line_range(line, false)?;
        let mut at = body.start;
        let mut column = 0usize;
        let mut selection = None;
        let mut graphemes = GraphemeScan::new(&snapshot.rope, at, true);
        while at < body.end && column < self.columns.end.0 {
            let next = graphemes.step()?.ok_or(EditError::OutOfBounds)?;
            let width = grapheme_width(&snapshot.rope, at..next, column, tab_width)?;
            let end_column = column.checked_add(width).ok_or(EditError::SizeLimit)?;
            if end_column > self.columns.start.0 || column == self.columns.start.0 {
                if self.columns.is_empty() {
                    return Ok(RowSpan {
                        bytes: at..at,
                        width: end_column,
                    });
                }
                let bytes = selection.get_or_insert(at..next);
                bytes.end = next;
            }
            at = next;
            column = end_column;
        }
        Ok(RowSpan {
            bytes: selection.unwrap_or(at..at),
            width: column,
        })
    }
}

struct RowSpan {
    bytes: Range<BytePos>,
    width: usize,
}
