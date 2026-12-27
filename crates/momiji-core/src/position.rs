// SPDX-License-Identifier: Apache-2.0
use std::ops::Range;

use ropey::{Rope, RopeSlice};
use unicode_segmentation::{GraphemeCursor, GraphemeIncomplete};
use unicode_width::UnicodeWidthStr;

use crate::{EditError, Snapshot};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BytePos(pub usize);

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ScalarPos(pub usize);

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Utf16Pos(pub usize);

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LineIndex(pub usize);

/// A logical column in the fixed-cell model, independent of GUI coordinates.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Column(pub usize);

impl Snapshot {
    pub fn byte_len(&self) -> usize {
        self.rope.len_bytes()
    }

    pub fn scalar_len(&self) -> usize {
        self.rope.len_chars()
    }

    pub fn utf16_len(&self) -> usize {
        self.rope.len_utf16_cu()
    }

    pub fn line_count(&self) -> usize {
        self.rope.len_lines()
    }

    pub fn chunks(&self) -> impl Iterator<Item = &str> + '_ {
        self.rope.chunks()
    }

    /// Collects only the requested range; a range may include part of a line ending.
    pub fn text(&self, range: Range<BytePos>) -> Result<String, EditError> {
        Ok(byte_slice(&self.rope, range)?.into())
    }

    /// Physical encoding boundary. Use `validate_position` for an editing boundary.
    pub fn byte_to_scalar(&self, position: BytePos) -> Result<ScalarPos, EditError> {
        byte_to_scalar(&self.rope, position).map(ScalarPos)
    }

    pub fn scalar_to_byte(&self, position: ScalarPos) -> Result<BytePos, EditError> {
        self.rope
            .try_char_to_byte(position.0)
            .map(BytePos)
            .map_err(|_| EditError::OutOfBounds)
    }

    pub fn byte_to_utf16(&self, position: BytePos) -> Result<Utf16Pos, EditError> {
        let scalar = byte_to_scalar(&self.rope, position)?;
        Ok(Utf16Pos(self.rope.char_to_utf16_cu(scalar)))
    }

    pub fn utf16_to_byte(&self, position: Utf16Pos) -> Result<BytePos, EditError> {
        let scalar = self
            .rope
            .try_utf16_cu_to_char(position.0)
            .map_err(|_| EditError::OutOfBounds)?;
        if self.rope.char_to_utf16_cu(scalar) != position.0 {
            return Err(EditError::NotScalarBoundary);
        }
        Ok(BytePos(self.rope.char_to_byte(scalar)))
    }

    /// Rejects out-of-bounds, UTF-8 continuation, and CRLF-interior offsets.
    pub fn validate_position(&self, position: BytePos) -> Result<(), EditError> {
        validate_position(&self.rope, position)
    }

    pub fn byte_to_line(&self, position: BytePos) -> Result<LineIndex, EditError> {
        self.validate_position(position)?;
        Ok(LineIndex(self.rope.byte_to_line(position.0)))
    }

    pub fn line_range(
        &self,
        line: LineIndex,
        include_ending: bool,
    ) -> Result<Range<BytePos>, EditError> {
        if line.0 >= self.line_count() {
            return Err(EditError::OutOfBounds);
        }
        let start = self.rope.line_to_byte(line.0);
        let mut end = self.rope.line_to_byte(line.0 + 1);
        if !include_ending && start < end {
            match self.rope.byte(end - 1) {
                b'\n' => {
                    end -= 1;
                    if start < end && self.rope.byte(end - 1) == b'\r' {
                        end -= 1;
                    }
                }
                b'\r' => end -= 1,
                _ => {}
            }
        }
        Ok(BytePos(start)..BytePos(end))
    }

    pub fn line(&self, line: LineIndex) -> Result<String, EditError> {
        self.text(self.line_range(line, false)?)
    }

    /// Phase 8-8-2: the smallest scalar offset from the start of `line` from which the
    /// rest of the line fits in `columns` cells, for horizontal scrolling. Only the last
    /// `3 × columns` scalars are scanned (no more than a GUI row shapes from its start), and widths are over-estimated (a tab is always
    /// `tab_width` cells, every non-empty grapheme at least one), so a view scrolled to
    /// the returned offset always shows the line end. Lines that obviously fit return 0
    /// without scanning.
    pub fn horizontal_scroll_limit(
        &self,
        line: LineIndex,
        columns: usize,
        tab_width: usize,
    ) -> Result<usize, EditError> {
        if tab_width == 0 {
            return Err(EditError::InvalidTabWidth);
        }
        let columns = columns.max(1);
        let body = self.line_range(line, false)?;
        let first = self.rope.byte_to_char(body.start.0);
        let last = self.rope.byte_to_char(body.end.0);
        if (last - first).saturating_mul(tab_width.max(2)) <= columns {
            return Ok(0);
        }
        let window_start = last.saturating_sub(columns.saturating_mul(3)).max(first);
        let mut at = BytePos(self.rope.char_to_byte(window_start));
        let mut segments: Vec<(BytePos, usize)> = Vec::new();
        let mut scan = GraphemeScan::new(&self.rope, at, true);
        while at < body.end {
            let next = scan.step()?.unwrap_or(body.end).min(body.end);
            if next <= at {
                break;
            }
            let width = match byte_slice(&self.rope, at..next)?.as_str() {
                Some("\t") => tab_width,
                Some(content) => content.width().max(1),
                None => String::from(byte_slice(&self.rope, at..next)?)
                    .width()
                    .max(1),
            };
            segments.push((at, width));
            at = next;
        }
        let mut used = 0usize;
        let mut fit_start = BytePos(self.rope.char_to_byte(window_start));
        for &(start, width) in segments.iter().rev() {
            used = used.saturating_add(width);
            if used > columns {
                break;
            }
            fit_start = start;
        }
        if used <= columns {
            // The whole scanned window fits; its start is a valid (reachable) limit.
            return Ok(window_start - first);
        }
        Ok(self.rope.byte_to_char(fit_start.0) - first)
    }

    pub fn next_grapheme(&self, from: BytePos) -> Result<Option<BytePos>, EditError> {
        self.validate_position(from)?;
        GraphemeScan::new(&self.rope, from, true).step()
    }

    pub fn previous_grapheme(&self, from: BytePos) -> Result<Option<BytePos>, EditError> {
        self.validate_position(from)?;
        GraphemeScan::new(&self.rope, from, false).step()
    }

    /// Converts a grapheme boundary in the line body, including its end, to a
    /// fixed-cell column. GUI shaping and hit testing use their own coordinates.
    pub fn logical_column(&self, position: BytePos, tab_width: usize) -> Result<Column, EditError> {
        if tab_width == 0 {
            return Err(EditError::InvalidTabWidth);
        }
        let line = self.byte_to_line(position)?;
        let mut at = self.line_range(line, false)?.start;
        let mut column = 0usize;
        let mut graphemes = GraphemeScan::new(&self.rope, at, true);
        while at < position {
            let next = graphemes.step()?.ok_or(EditError::OutOfBounds)?;
            if next > position {
                return Err(EditError::NotGraphemeBoundary);
            }
            column = column
                .checked_add(grapheme_width(&self.rope, at..next, column, tab_width)?)
                .ok_or(EditError::SizeLimit)?;
            at = next;
        }
        Ok(Column(column))
    }
}

pub(crate) fn byte_to_scalar(rope: &Rope, position: BytePos) -> Result<usize, EditError> {
    let scalar = rope
        .try_byte_to_char(position.0)
        .map_err(|_| EditError::OutOfBounds)?;
    if rope.char_to_byte(scalar) != position.0 {
        return Err(EditError::NotScalarBoundary);
    }
    Ok(scalar)
}

pub(crate) fn byte_slice(rope: &Rope, range: Range<BytePos>) -> Result<RopeSlice<'_>, EditError> {
    if range.start > range.end {
        return Err(EditError::InvalidRange);
    }
    let start = byte_to_scalar(rope, range.start)?;
    let end = byte_to_scalar(rope, range.end)?;
    Ok(rope.slice(start..end))
}

pub(crate) fn splits_crlf(rope: &Rope, position: BytePos) -> bool {
    let byte = position.0;
    byte > 0 && byte < rope.len_bytes() && rope.byte(byte - 1) == b'\r' && rope.byte(byte) == b'\n'
}

pub(crate) fn validate_position(rope: &Rope, position: BytePos) -> Result<(), EditError> {
    byte_to_scalar(rope, position)?;
    if splits_crlf(rope, position) {
        return Err(EditError::SplitCrLf);
    }
    Ok(())
}

pub(crate) struct GraphemeScan<'a> {
    rope: &'a Rope,
    cursor: GraphemeCursor,
    chunk: &'a str,
    start: usize,
    forward: bool,
}

impl<'a> GraphemeScan<'a> {
    pub(crate) fn new(rope: &'a Rope, position: BytePos, forward: bool) -> Self {
        let initial_byte = if forward {
            position.0
        } else {
            position.0.saturating_sub(1)
        };
        let (chunk, start, _, _) = rope.chunk_at_byte(initial_byte);
        Self {
            rope,
            cursor: GraphemeCursor::new(position.0, rope.len_bytes(), true),
            chunk,
            start,
            forward,
        }
    }

    pub(crate) fn step(&mut self) -> Result<Option<BytePos>, EditError> {
        loop {
            let boundary = if self.forward {
                self.cursor.next_boundary(self.chunk, self.start)
            } else {
                self.cursor.prev_boundary(self.chunk, self.start)
            };
            match boundary {
                Ok(boundary) => return Ok(boundary.map(BytePos)),
                Err(GraphemeIncomplete::PreContext(end)) if end > 0 => {
                    let (context, start, _, _) = self.rope.chunk_at_byte(end - 1);
                    self.cursor.provide_context(&context[..end - start], start);
                }
                Err(GraphemeIncomplete::NextChunk)
                    if self.start + self.chunk.len() < self.rope.len_bytes() =>
                {
                    (self.chunk, self.start, _, _) =
                        self.rope.chunk_at_byte(self.start + self.chunk.len());
                }
                Err(GraphemeIncomplete::PrevChunk) if self.start > 0 => {
                    (self.chunk, self.start, _, _) = self.rope.chunk_at_byte(self.start - 1);
                }
                Err(_) => return Err(EditError::NotGraphemeBoundary),
            }
        }
    }
}

pub(crate) fn grapheme_width(
    rope: &Rope,
    range: Range<BytePos>,
    column: usize,
    tab_width: usize,
) -> Result<usize, EditError> {
    let slice = byte_slice(rope, range)?;
    let width = match slice.as_str() {
        Some("\t") => tab_width - column % tab_width,
        Some(content) => content.width(),
        None => String::from(slice).width(),
    };
    Ok(width)
}
