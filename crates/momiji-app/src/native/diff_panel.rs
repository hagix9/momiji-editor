// SPDX-License-Identifier: Apache-2.0

//! Side-by-side file comparison GUI, compressed visual row index under unified
//! session memory budget (B-A3-03), bounded asynchronous comparison source loading
//! (B-A3-04), unsaved document protection & independent View ownership (B-A3-01),
//! synchronized scrolling, hunk navigation, comparison options popover, direct editing
//! via shared `Editor`/`Document`, and guarded merge controls (Additional Phase A-3 / A-3-R1).

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    ClickEvent, Context, ExternalPaths, Hsla, MouseButton, MouseDownEvent, PromptLevel,
    ScrollDelta, ScrollWheelEvent, SharedString, Window, div, px, relative,
};
use momiji_core::diff::{
    DiffCompleteness, DiffEquivalence, DiffHunk, DiffLineKind, DiffOptions, DiffResult,
    IntralineKind, IntralineSpan, MergeDirection, MergeSelection,
};
use momiji_core::{BytePos, LineIndex, Revision};
use momiji_storage::{Encoding, LineEndings};

use super::editor::{ComparisonRow, ComparisonViewport, comparison_element};
use super::{Palette, Shell, Tab, toolbar_button};
use crate::diff_session::{
    ComparisonLoadMode, DEFAULT_MAX_COMPARE_LOAD_BYTES, DiffSession, DiffSessionError,
    DiffSideSource, DiffTopology, GuiDisplayLease, LeasedLoadedTarget, LoadScheduleError,
    LoadTerminalOutcome, LoadedComparisonTarget,
};
use crate::settings::Language;
use crate::{App, AppError, DocumentId, Mode, SaveStatus, ViewId};

// ---------------------------------------------------------------------------
// B-A3-03: Compressed Visual Row Index under Unified SessionMemoryBudget
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiffPaneSide {
    Left,
    Right,
}

/// One compressed visual segment: contiguous unchanged runs collapse into a single
/// O(1) descriptor, while hunk rows borrow `IntralineSpan` slices directly from
/// `DiffResult` with ZERO intraline duplication (B-A3-03).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VisualSegmentKind {
    SharedRun {
        left_start: usize,
        right_start: usize,
    },
    LeftOnlyRun {
        left_start: usize,
    },
    RightOnlyRun {
        right_start: usize,
    },
    Hunk {
        hunk_idx: usize,
        hunk_id: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VisualSegment {
    visual_start: usize,
    len: usize,
    left_end: usize,
    right_end: usize,
    kind: VisualSegmentKind,
}

/// Borrowed view of one aligned visual row resolved on demand for the visible viewport.
/// Virtual padding rows have `None` for the absent side and are NEVER inserted into `Document`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct VisualRowRef<'a> {
    pub(crate) row_index: usize,
    pub(crate) kind: DiffLineKind,
    pub(crate) hunk_id: Option<usize>,
    pub(crate) left_line: Option<LineIndex>,
    pub(crate) right_line: Option<LineIndex>,
    pub(crate) left_intraline: &'a [IntralineSpan],
    pub(crate) right_intraline: &'a [IntralineSpan],
}

/// Compressed O(hunks) aligned visual row index whose exact allocation is pre-checked
/// and reserved under `DiffSession`'s `SessionMemoryBudget` (`GuiDisplayLease`).
#[derive(Default)]
pub(crate) struct CompressedVisualIndex {
    segments: Vec<VisualSegment>,
    total_rows: usize,
    generation: u64,
    lease: Option<GuiDisplayLease>,
}

/// Zero-allocation pre-flight estimator for `CompressedVisualIndex` (checked arithmetic).
/// Returns `(segment_count, exact_bytes_required)` before any heap allocation occurs.
pub(crate) fn estimate_compressed_visual_index(diff: &DiffResult) -> Option<(usize, usize)> {
    let mut seg_count = 0usize;
    let mut l_cursor = 0usize;
    let mut r_cursor = 0usize;

    for hunk in &diff.hunks {
        let gap_l = hunk.left_lines.start.saturating_sub(l_cursor);
        let gap_r = hunk.right_lines.start.saturating_sub(r_cursor);
        let shared = gap_l.min(gap_r);
        if shared > 0 {
            seg_count = seg_count.checked_add(1)?;
            l_cursor += shared;
            r_cursor += shared;
        }
        if l_cursor < hunk.left_lines.start {
            seg_count = seg_count.checked_add(1)?;
        }
        if r_cursor < hunk.right_lines.start {
            seg_count = seg_count.checked_add(1)?;
        }
        if !hunk.rows.is_empty() {
            seg_count = seg_count.checked_add(1)?;
        }
        l_cursor = hunk.left_lines.end;
        r_cursor = hunk.right_lines.end;
    }

    let tail_l = diff.left_line_count.saturating_sub(l_cursor);
    let tail_r = diff.right_line_count.saturating_sub(r_cursor);
    let shared_tail = tail_l.min(tail_r);
    if shared_tail > 0 {
        seg_count = seg_count.checked_add(1)?;
        l_cursor += shared_tail;
        r_cursor += shared_tail;
    }
    if l_cursor < diff.left_line_count {
        seg_count = seg_count.checked_add(1)?;
    }
    if r_cursor < diff.right_line_count {
        seg_count = seg_count.checked_add(1)?;
    }

    let bytes = seg_count.checked_mul(std::mem::size_of::<VisualSegment>())?;
    Some((seg_count, bytes))
}

impl CompressedVisualIndex {
    pub(crate) fn clear(&mut self) {
        self.segments.clear();
        self.segments.shrink_to_fit();
        self.total_rows = 0;
        self.generation = 0;
        self.lease = None;
    }

    pub(crate) fn total_rows(&self) -> usize {
        self.total_rows
    }

    /// True when no aligned visual rows were materialized. Used by the native
    /// scroll clamp guard to avoid resetting scroll to zero on partial results.
    pub(crate) fn is_empty(&self) -> bool {
        self.total_rows == 0
    }

    #[cfg(any(test, feature = "gui-test"))]
    pub(crate) fn segment_count(&self) -> usize {
        self.segments.len()
    }

    #[cfg(any(test, feature = "gui-test"))]
    pub(crate) fn reserved_bytes(&self) -> usize {
        self.lease.as_ref().map_or(0, GuiDisplayLease::bytes)
    }

    /// Builds the compressed visual index using an ALREADY pre-reserved `GuiDisplayLease`
    /// and exact-capacity allocation (`try_reserve_exact`). Fails closed on allocation failure.
    pub(crate) fn build_with_lease(
        diff: &DiffResult,
        expected_segments: usize,
        lease: GuiDisplayLease,
    ) -> Result<Self, ()> {
        let mut segments = Vec::new();
        segments
            .try_reserve_exact(expected_segments)
            .map_err(|_| ())?;
        let mut visual_cursor = 0usize;
        let mut l_cursor = 0usize;
        let mut r_cursor = 0usize;

        for (hunk_idx, hunk) in diff.hunks.iter().enumerate() {
            let gap_l = hunk.left_lines.start.saturating_sub(l_cursor);
            let gap_r = hunk.right_lines.start.saturating_sub(r_cursor);
            let shared = gap_l.min(gap_r);
            if shared > 0 {
                segments.push(VisualSegment {
                    visual_start: visual_cursor,
                    len: shared,
                    left_end: l_cursor + shared,
                    right_end: r_cursor + shared,
                    kind: VisualSegmentKind::SharedRun {
                        left_start: l_cursor,
                        right_start: r_cursor,
                    },
                });
                visual_cursor = visual_cursor.checked_add(shared).ok_or(())?;
                l_cursor += shared;
                r_cursor += shared;
            }
            if l_cursor < hunk.left_lines.start {
                let run = hunk.left_lines.start - l_cursor;
                segments.push(VisualSegment {
                    visual_start: visual_cursor,
                    len: run,
                    left_end: hunk.left_lines.start,
                    right_end: r_cursor,
                    kind: VisualSegmentKind::LeftOnlyRun {
                        left_start: l_cursor,
                    },
                });
                visual_cursor = visual_cursor.checked_add(run).ok_or(())?;
            }
            if r_cursor < hunk.right_lines.start {
                let run = hunk.right_lines.start - r_cursor;
                segments.push(VisualSegment {
                    visual_start: visual_cursor,
                    len: run,
                    left_end: hunk.left_lines.start,
                    right_end: hunk.right_lines.start,
                    kind: VisualSegmentKind::RightOnlyRun {
                        right_start: r_cursor,
                    },
                });
                visual_cursor = visual_cursor.checked_add(run).ok_or(())?;
            }
            if !hunk.rows.is_empty() {
                let len = hunk.rows.len();
                segments.push(VisualSegment {
                    visual_start: visual_cursor,
                    len,
                    left_end: hunk.left_lines.end,
                    right_end: hunk.right_lines.end,
                    kind: VisualSegmentKind::Hunk {
                        hunk_idx,
                        hunk_id: hunk.id,
                    },
                });
                visual_cursor = visual_cursor.checked_add(len).ok_or(())?;
            }
            l_cursor = hunk.left_lines.end;
            r_cursor = hunk.right_lines.end;
        }

        let tail_l = diff.left_line_count.saturating_sub(l_cursor);
        let tail_r = diff.right_line_count.saturating_sub(r_cursor);
        let shared_tail = tail_l.min(tail_r);
        if shared_tail > 0 {
            segments.push(VisualSegment {
                visual_start: visual_cursor,
                len: shared_tail,
                left_end: l_cursor + shared_tail,
                right_end: r_cursor + shared_tail,
                kind: VisualSegmentKind::SharedRun {
                    left_start: l_cursor,
                    right_start: r_cursor,
                },
            });
            visual_cursor = visual_cursor.checked_add(shared_tail).ok_or(())?;
            l_cursor += shared_tail;
            r_cursor += shared_tail;
        }
        if l_cursor < diff.left_line_count {
            let run = diff.left_line_count - l_cursor;
            segments.push(VisualSegment {
                visual_start: visual_cursor,
                len: run,
                left_end: diff.left_line_count,
                right_end: r_cursor,
                kind: VisualSegmentKind::LeftOnlyRun {
                    left_start: l_cursor,
                },
            });
            visual_cursor = visual_cursor.checked_add(run).ok_or(())?;
        }
        if r_cursor < diff.right_line_count {
            let run = diff.right_line_count - r_cursor;
            segments.push(VisualSegment {
                visual_start: visual_cursor,
                len: run,
                left_end: diff.left_line_count,
                right_end: diff.right_line_count,
                kind: VisualSegmentKind::RightOnlyRun {
                    right_start: r_cursor,
                },
            });
            visual_cursor = visual_cursor.checked_add(run).ok_or(())?;
        }

        Ok(Self {
            segments,
            total_rows: visual_cursor,
            generation: diff.meta.compare_generation,
            lease: Some(lease),
        })
    }

    /// Resolves one visual row in O(log(segments)) time, borrowing intraline spans directly
    /// from `diff` with ZERO heap allocation.
    pub(crate) fn row_at<'a>(
        &self,
        diff: &'a DiffResult,
        visual_row: usize,
    ) -> Option<VisualRowRef<'a>> {
        if visual_row >= self.total_rows || self.generation != diff.meta.compare_generation {
            return None;
        }
        let seg_idx = match self
            .segments
            .binary_search_by_key(&visual_row, |s| s.visual_start)
        {
            Ok(i) => i,
            Err(0) => return None,
            Err(i) => i - 1,
        };
        let seg = self.segments.get(seg_idx)?;
        let offset = visual_row.checked_sub(seg.visual_start)?;
        if offset >= seg.len {
            return None;
        }
        match seg.kind {
            VisualSegmentKind::SharedRun {
                left_start,
                right_start,
            } => Some(VisualRowRef {
                row_index: visual_row,
                kind: DiffLineKind::Equal,
                hunk_id: None,
                left_line: Some(LineIndex(left_start + offset)),
                right_line: Some(LineIndex(right_start + offset)),
                left_intraline: &[],
                right_intraline: &[],
            }),
            VisualSegmentKind::LeftOnlyRun { left_start } => Some(VisualRowRef {
                row_index: visual_row,
                kind: DiffLineKind::Equal,
                hunk_id: None,
                left_line: Some(LineIndex(left_start + offset)),
                right_line: None,
                left_intraline: &[],
                right_intraline: &[],
            }),
            VisualSegmentKind::RightOnlyRun { right_start } => Some(VisualRowRef {
                row_index: visual_row,
                kind: DiffLineKind::Equal,
                hunk_id: None,
                left_line: None,
                right_line: Some(LineIndex(right_start + offset)),
                left_intraline: &[],
                right_intraline: &[],
            }),
            VisualSegmentKind::Hunk { hunk_idx, hunk_id } => {
                let ar = diff.hunks.get(hunk_idx)?.rows.get(offset)?;
                Some(VisualRowRef {
                    row_index: visual_row,
                    kind: ar.kind,
                    hunk_id: Some(hunk_id),
                    left_line: ar.left_line,
                    right_line: ar.right_line,
                    left_intraline: &ar.left_intraline,
                    right_intraline: &ar.right_intraline,
                })
            }
        }
    }

    /// Finds the starting visual row of `hunk_id` in O(segments) (never scans full document lines).
    pub(crate) fn hunk_visual_row(&self, hunk_id: usize) -> Option<usize> {
        self.segments.iter().find_map(|s| match s.kind {
            VisualSegmentKind::Hunk { hunk_id: id, .. } if id == hunk_id => Some(s.visual_start),
            _ => None,
        })
    }

    #[cfg(test)]
    pub(crate) fn visual_row_to_doc_line(
        &self,
        diff: &DiffResult,
        side: DiffPaneSide,
        visual_row: usize,
    ) -> Option<LineIndex> {
        let row = self.row_at(diff, visual_row)?;
        match side {
            DiffPaneSide::Left => row.left_line,
            DiffPaneSide::Right => row.right_line,
        }
    }

    pub(crate) fn doc_line_to_visual_row(
        &self,
        diff: &DiffResult,
        side: DiffPaneSide,
        line: LineIndex,
    ) -> Option<usize> {
        let index = self.segments.partition_point(|segment| {
            let end = match side {
                DiffPaneSide::Left => segment.left_end,
                DiffPaneSide::Right => segment.right_end,
            };
            end <= line.0
        });
        let segment = self.segments.get(index)?;
        let start = match (side, segment.kind) {
            (DiffPaneSide::Left, VisualSegmentKind::SharedRun { left_start, .. })
            | (DiffPaneSide::Left, VisualSegmentKind::LeftOnlyRun { left_start }) => left_start,
            (DiffPaneSide::Right, VisualSegmentKind::SharedRun { right_start, .. })
            | (DiffPaneSide::Right, VisualSegmentKind::RightOnlyRun { right_start }) => right_start,
            (_, VisualSegmentKind::Hunk { hunk_idx, .. }) => {
                let row = diff.hunks.get(hunk_idx)?.rows.iter().position(|row| {
                    (match side {
                        DiffPaneSide::Left => row.left_line,
                        DiffPaneSide::Right => row.right_line,
                    }) == Some(line)
                })?;
                return Some(segment.visual_start + row);
            }
            _ => return None,
        };
        Some(segment.visual_start + line.0.checked_sub(start)?)
    }
}

// ---------------------------------------------------------------------------
// Synchronized Scroll, Navigation, Option Precedence, Encoding Gate
// ---------------------------------------------------------------------------

/// Synchronized vertical scroll & independent horizontal scroll state with loop-prevention guard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiffScrollState {
    pub(crate) sync_scroll: bool,
    pub(crate) visual_top_row: usize,
    pub(crate) left_top_row: usize,
    pub(crate) right_top_row: usize,
    pub(crate) left_h_col: usize,
    pub(crate) right_h_col: usize,
    /// Re-entrancy guard preventing mutual scroll feedback loops (A-3 §4.4).
    sync_guard: bool,
    pub(crate) sync_events_applied: u64,
}

impl Default for DiffScrollState {
    fn default() -> Self {
        Self {
            sync_scroll: true,
            visual_top_row: 0,
            left_top_row: 0,
            right_top_row: 0,
            left_h_col: 0,
            right_h_col: 0,
            sync_guard: false,
            sync_events_applied: 0,
        }
    }
}

impl DiffScrollState {
    pub(crate) fn toggle_sync(&mut self) {
        self.sync_scroll = !self.sync_scroll;
        if self.sync_scroll {
            self.left_top_row = self.visual_top_row;
            self.right_top_row = self.visual_top_row;
        }
    }

    pub(crate) fn scroll_vertical(
        &mut self,
        side: DiffPaneSide,
        delta_rows: isize,
        total_visual_rows: usize,
    ) {
        if self.sync_guard {
            return;
        }
        self.sync_guard = true;
        let max_row = total_visual_rows.saturating_sub(1);
        let apply = |cur: usize| -> usize {
            if delta_rows >= 0 {
                cur.saturating_add(delta_rows as usize).min(max_row)
            } else {
                cur.saturating_sub(delta_rows.unsigned_abs())
            }
        };
        if self.sync_scroll {
            let next = apply(self.visual_top_row);
            self.visual_top_row = next;
            self.left_top_row = next;
            self.right_top_row = next;
            self.sync_events_applied = self.sync_events_applied.saturating_add(1);
        } else {
            match side {
                DiffPaneSide::Left => {
                    self.left_top_row = apply(self.left_top_row);
                    self.visual_top_row = self.left_top_row;
                }
                DiffPaneSide::Right => {
                    self.right_top_row = apply(self.right_top_row);
                    self.visual_top_row = self.right_top_row;
                }
            }
        }
        self.sync_guard = false;
    }

    pub(crate) fn scroll_horizontal(&mut self, side: DiffPaneSide, delta_cols: isize) {
        let target = match side {
            DiffPaneSide::Left => &mut self.left_h_col,
            DiffPaneSide::Right => &mut self.right_h_col,
        };
        if delta_cols >= 0 {
            *target = target.saturating_add(delta_cols as usize).min(4096);
        } else {
            *target = target.saturating_sub(delta_cols.unsigned_abs());
        }
    }

    pub(crate) fn jump_to_visual_row(&mut self, row: usize, total_visual_rows: usize) {
        let clamped = row.min(total_visual_rows.saturating_sub(1));
        self.visual_top_row = clamped;
        self.left_top_row = clamped;
        self.right_top_row = clamped;
    }

    pub(crate) fn jump_top(&mut self) {
        self.visual_top_row = 0;
        self.left_top_row = 0;
        self.right_top_row = 0;
    }

    #[cfg(test)]
    pub(crate) fn jump_bottom(&mut self, total_visual_rows: usize) {
        let last = total_visual_rows.saturating_sub(1);
        self.visual_top_row = last;
        self.left_top_row = last;
        self.right_top_row = last;
    }

    pub(crate) fn clamp_to_rows(&mut self, total_visual_rows: usize) {
        let max_row = total_visual_rows.saturating_sub(1);
        self.visual_top_row = self.visual_top_row.min(max_row);
        self.left_top_row = self.left_top_row.min(max_row);
        self.right_top_row = self.right_top_row.min(max_row);
    }

    pub(crate) fn top_row_for(&self, side: DiffPaneSide) -> usize {
        if self.sync_scroll {
            self.visual_top_row
        } else {
            match side {
                DiffPaneSide::Left => self.left_top_row,
                DiffPaneSide::Right => self.right_top_row,
            }
        }
    }
}

/// Hunk navigation state bound strictly to a comparison generation so stale hunk IDs
/// are NEVER reused after edits, option changes, swaps, or re-comparisons (A-3 §4.5).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DiffNavigationState {
    pub(crate) generation: u64,
    pub(crate) current_index: Option<usize>,
    pub(crate) selected_hunk_ids: BTreeSet<usize>,
}

impl DiffNavigationState {
    pub(crate) fn invalidate(&mut self) {
        self.current_index = None;
        self.selected_hunk_ids.clear();
    }

    pub(crate) fn sync_for_result(&mut self, diff: &DiffResult) {
        if self.generation != diff.meta.compare_generation {
            self.generation = diff.meta.compare_generation;
            self.selected_hunk_ids.clear();
            self.current_index = if diff.hunks.is_empty() { None } else { Some(0) };
        } else if let Some(idx) = self.current_index
            && idx >= diff.hunks.len()
        {
            self.current_index = if diff.hunks.is_empty() {
                None
            } else {
                Some(diff.hunks.len() - 1)
            };
        }
    }

    pub(crate) fn current_hunk<'a>(&self, diff: &'a DiffResult) -> Option<&'a DiffHunk> {
        if self.generation != diff.meta.compare_generation {
            return None;
        }
        self.current_index.and_then(|idx| diff.hunks.get(idx))
    }

    pub(crate) fn first(&mut self, diff: &DiffResult) -> Option<usize> {
        self.sync_for_result(diff);
        if diff.hunks.is_empty() {
            self.current_index = None;
            return None;
        }
        self.current_index = Some(0);
        Some(0)
    }

    pub(crate) fn last(&mut self, diff: &DiffResult) -> Option<usize> {
        self.sync_for_result(diff);
        if diff.hunks.is_empty() {
            self.current_index = None;
            return None;
        }
        let idx = diff.hunks.len() - 1;
        self.current_index = Some(idx);
        Some(idx)
    }

    pub(crate) fn next(&mut self, diff: &DiffResult) -> Option<usize> {
        self.sync_for_result(diff);
        if diff.hunks.is_empty() {
            self.current_index = None;
            return None;
        }
        let next = match self.current_index {
            Some(i) if i + 1 < diff.hunks.len() => i + 1,
            Some(i) => i,
            None => 0,
        };
        self.current_index = Some(next);
        Some(next)
    }

    pub(crate) fn prev(&mut self, diff: &DiffResult) -> Option<usize> {
        self.sync_for_result(diff);
        if diff.hunks.is_empty() {
            self.current_index = None;
            return None;
        }
        let prev = match self.current_index {
            Some(i) if i > 0 => i - 1,
            Some(i) => i,
            None => 0,
        };
        self.current_index = Some(prev);
        Some(prev)
    }

    pub(crate) fn jump_to_index(&mut self, diff: &DiffResult, idx: usize) -> Option<usize> {
        self.sync_for_result(diff);
        if idx < diff.hunks.len() {
            self.current_index = Some(idx);
            Some(idx)
        } else {
            None
        }
    }

    pub(crate) fn toggle_hunk_selected(&mut self, diff: &DiffResult, hunk_id: usize) {
        self.sync_for_result(diff);
        if !diff.hunks.iter().any(|h| h.id == hunk_id) {
            return;
        }
        if !self.selected_hunk_ids.insert(hunk_id) {
            self.selected_hunk_ids.remove(&hunk_id);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiffOptionToggle {
    IgnoreCase,
    IgnoreTrailingWhitespace,
    IgnoreWhitespaceChange,
    IgnoreAllWhitespace,
    IgnoreBlankLines,
    IgnoreLineEndings,
    IgnoreBom,
    IgnoreEncodingLogical,
    RequireExactBytes,
}

pub(crate) fn apply_option_toggle(mut opts: DiffOptions, toggle: DiffOptionToggle) -> DiffOptions {
    match toggle {
        DiffOptionToggle::IgnoreCase => {
            opts.ignore_case = !opts.ignore_case;
            if opts.ignore_case {
                opts.require_exact_bytes = false;
            }
        }
        DiffOptionToggle::IgnoreTrailingWhitespace => {
            opts.ignore_trailing_whitespace = !opts.ignore_trailing_whitespace;
            if opts.ignore_trailing_whitespace {
                opts.require_exact_bytes = false;
            }
        }
        DiffOptionToggle::IgnoreWhitespaceChange => {
            opts.ignore_whitespace_change = !opts.ignore_whitespace_change;
            if opts.ignore_whitespace_change {
                opts.ignore_all_whitespace = false;
                opts.require_exact_bytes = false;
            }
        }
        DiffOptionToggle::IgnoreAllWhitespace => {
            opts.ignore_all_whitespace = !opts.ignore_all_whitespace;
            if opts.ignore_all_whitespace {
                opts.ignore_whitespace_change = false;
                opts.ignore_trailing_whitespace = false;
                opts.require_exact_bytes = false;
            }
        }
        DiffOptionToggle::IgnoreBlankLines => {
            opts.ignore_blank_lines = !opts.ignore_blank_lines;
            if opts.ignore_blank_lines {
                opts.require_exact_bytes = false;
            }
        }
        DiffOptionToggle::IgnoreLineEndings => {
            opts.ignore_line_endings = !opts.ignore_line_endings;
            if opts.ignore_line_endings {
                opts.require_exact_bytes = false;
            }
        }
        DiffOptionToggle::IgnoreBom => {
            opts.ignore_bom = !opts.ignore_bom;
            if opts.ignore_bom {
                opts.require_exact_bytes = false;
            }
        }
        DiffOptionToggle::IgnoreEncodingLogical => {
            opts.ignore_encoding_logical = !opts.ignore_encoding_logical;
            if opts.ignore_encoding_logical {
                opts.require_exact_bytes = false;
            }
        }
        DiffOptionToggle::RequireExactBytes => {
            opts.require_exact_bytes = !opts.require_exact_bytes;
            if opts.require_exact_bytes {
                opts.ignore_encoding_logical = false;
                opts.ignore_case = false;
                opts.ignore_trailing_whitespace = false;
                opts.ignore_whitespace_change = false;
                opts.ignore_all_whitespace = false;
                opts.ignore_blank_lines = false;
                opts.ignore_line_endings = false;
                opts.ignore_bom = false;
            }
        }
    }
    opts
}

/// All 9 supported encodings are safely enabled for GUI merge in A-4 §4 because:
/// - Streaming `validate_representable()` allocates 0 output buffer bytes under strict budget;
/// - Unrepresentable characters fail closed with localized encoding guidance (no silent UTF-8 fallback);
/// - Target encoding, BOM, and mixed line-ending policies are strictly preserved without auto-saving.
pub(crate) fn is_gui_merge_allowed_for_encoding(encoding: Encoding) -> bool {
    matches!(
        encoding,
        Encoding::Utf8
            | Encoding::Utf8Bom
            | Encoding::Utf16Le
            | Encoding::Utf16Be
            | Encoding::ShiftJis
            | Encoding::Cp932
            | Encoding::EucJp
            | Encoding::Iso2022Jp
            | Encoding::Ascii
    )
}

// ---------------------------------------------------------------------------
// Diff Tab, Async Load Pending State, Unsaved Doc Protection (B-A3-01/04)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct DiffSideMeta {
    pub(crate) label: SharedString,
    pub(crate) encoding: Option<Encoding>,
    pub(crate) line_endings: Option<LineEndings>,
}

impl DiffSideMeta {
    pub(crate) fn encoding_label(&self) -> &'static str {
        match self.encoding {
            Some(Encoding::Utf8) => "UTF-8",
            Some(Encoding::Utf8Bom) => "UTF-8 (BOM)",
            Some(Encoding::Utf16Le) => "UTF-16 LE",
            Some(Encoding::Utf16Be) => "UTF-16 BE",
            Some(Encoding::ShiftJis) => "Shift_JIS",
            Some(Encoding::EucJp) => "EUC-JP",
            Some(Encoding::Iso2022Jp) => "ISO-2022-JP",
            Some(Encoding::Ascii) => "ASCII",
            Some(Encoding::Cp932) => "CP932",
            None => "Text",
        }
    }

    pub(crate) fn eol_label(&self) -> &'static str {
        match self.line_endings {
            Some(e) if e.crlf > 0 && e.lf == 0 && e.cr == 0 => "CRLF",
            Some(e) if e.lf > 0 && e.crlf == 0 && e.cr == 0 => "LF",
            Some(e) if e.cr > 0 && e.lf == 0 && e.crlf == 0 => "CR",
            Some(e) if (e.lf > 0) as u8 + (e.crlf > 0) as u8 + (e.cr > 0) as u8 > 1 => "Mixed",
            _ => "—",
        }
    }
}

pub(crate) struct DiffTabState {
    pub(crate) session: DiffSession,
    pub(crate) left_meta: DiffSideMeta,
    pub(crate) right_meta: DiffSideMeta,
    pub(crate) active_pane: DiffPaneSide,
    pub(crate) split_ratio: f32,
    pub(crate) dragging_split: bool,
    pub(crate) scroll: DiffScrollState,
    pub(crate) nav: DiffNavigationState,
    /// Compressed O(hunks) visual row index budgeted under `DiffSession` (B-A3-03).
    pub(crate) visual_index: CompressedVisualIndex,
    /// True if building `visual_index` was rejected due to session memory budget exhaustion.
    pub(crate) display_budget_exceeded: bool,
    pub(crate) show_options_popover: bool,
    pub(crate) direct_edit_open: bool,
    pub(crate) confirm_all_merge: Option<MergeDirection>,
    pub(crate) last_status: Option<SharedString>,
    pub(crate) last_error: Option<SharedString>,
    pub(crate) last_observed_revs: (Option<Revision>, Option<Revision>),
    pub(crate) edit_recompare_seq: u64,
    edit_recompare_task: Option<gpui::Task<()>>,
    /// Set when an edit or debounce occurred while IME composition was active so
    /// re-comparison is guaranteed to fire immediately once IME finishes (A-3-R1 §6.2).
    pub(crate) pending_recompare_after_ime: bool,
    /// Active async source-load request ID for side replacement (for cancellation/stale drop).
    pub(crate) active_load_request: Option<u64>,
    /// Tracks whether left and right panes have been swapped (persisted in lightweight session; A-4 §10).
    pub(crate) swapped: bool,
}

impl DiffTabState {
    pub(crate) fn new(
        session: DiffSession,
        left_meta: DiffSideMeta,
        right_meta: DiffSideMeta,
    ) -> Self {
        Self {
            session,
            left_meta,
            right_meta,
            active_pane: DiffPaneSide::Left,
            split_ratio: 0.5,
            dragging_split: false,
            scroll: DiffScrollState::default(),
            nav: DiffNavigationState::default(),
            visual_index: CompressedVisualIndex::default(),
            display_budget_exceeded: false,
            show_options_popover: false,
            direct_edit_open: false,
            confirm_all_merge: None,
            last_status: None,
            last_error: None,
            last_observed_revs: (None, None),
            edit_recompare_seq: 0,
            edit_recompare_task: None,
            pending_recompare_after_ime: false,
            active_load_request: None,
            swapped: false,
        }
    }

    /// Rebuilds the compressed visual row index while strictly enforcing `SessionMemoryBudget`
    /// BEFORE allocation (B-A3-03). Releases any previous display lease first so old & new
    /// display indexes never double-consume memory budget.
    pub(crate) fn rebuild_visual_rows_from_latest(&mut self) {
        // Release old display index & its GuiDisplayLease BEFORE estimating/reserving new one.
        self.visual_index.clear();
        self.display_budget_exceeded = false;

        let Some(diff) = self.session.latest_result() else {
            self.nav.invalidate();
            self.scroll.jump_top();
            return;
        };

        let Some((seg_count, required_bytes)) = estimate_compressed_visual_index(diff) else {
            self.display_budget_exceeded = true;
            self.nav.invalidate();
            return;
        };
        let Some(lease) = self.session.try_acquire_gui_display_lease(required_bytes) else {
            self.display_budget_exceeded = true;
            self.nav.invalidate();
            return;
        };
        match CompressedVisualIndex::build_with_lease(diff, seg_count, lease) {
            Ok(index) => {
                self.visual_index = index;
                self.nav.sync_for_result(diff);
                if diff.meta.completeness.is_complete() || !self.visual_index.is_empty() {
                    self.scroll.clamp_to_rows(self.visual_index.total_rows());
                }
            }
            Err(()) => {
                self.display_budget_exceeded = true;
                self.nav.invalidate();
            }
        }
    }

    pub(crate) fn clear_display_index(&mut self) {
        self.visual_index.clear();
        self.display_budget_exceeded = false;
    }

    pub(crate) fn hunk_visual_row(&self, hunk_id: usize) -> Option<usize> {
        self.visual_index.hunk_visual_row(hunk_id)
    }

    pub(crate) fn side_view(&self, side: DiffPaneSide) -> Option<ViewId> {
        let DiffTopology::TwoWay { left, right } = self.session.topology();
        match (side, left, right) {
            (DiffPaneSide::Left, DiffSideSource::AppView { view, .. }, _) => Some(*view),
            (DiffPaneSide::Right, _, DiffSideSource::AppView { view, .. }) => Some(*view),
            _ => None,
        }
    }

    /// Returns all `AppView` IDs owned by this comparison tab (0, 1, or 2 views).
    pub(crate) fn owned_views(&self) -> Vec<(DiffPaneSide, ViewId)> {
        let mut out = Vec::new();
        if let Some(v) = self.side_view(DiffPaneSide::Left) {
            out.push((DiffPaneSide::Left, v));
        }
        if let Some(v) = self.side_view(DiffPaneSide::Right) {
            out.push((DiffPaneSide::Right, v));
        }
        out
    }

    pub(crate) fn side_read_only(&self, side: DiffPaneSide, app: &App) -> bool {
        let DiffTopology::TwoWay { left, right } = self.session.topology();
        let src = match side {
            DiffPaneSide::Left => left,
            DiffPaneSide::Right => right,
        };
        match src {
            DiffSideSource::AppView { view, read_only } => {
                *read_only || app.view_state(*view).map_or(true, |s| s.read_only)
            }
            DiffSideSource::ReadOnlyText { .. } => true,
        }
    }

    pub(crate) fn target_encoding_for_merge(
        &self,
        direction: MergeDirection,
        app: &App,
    ) -> Option<Encoding> {
        let target_side = match direction {
            MergeDirection::LeftToRight => DiffPaneSide::Right,
            MergeDirection::RightToLeft => DiffPaneSide::Left,
        };
        let view = self.side_view(target_side)?;
        app.file_info(view).ok().map(|info| info.encoding)
    }

    pub(crate) fn can_gui_merge(
        &self,
        direction: MergeDirection,
        app: &App,
        lang: Language,
    ) -> Result<(), &'static str> {
        let t = |ja, en| match lang {
            Language::Japanese => ja,
            Language::English => en,
        };
        if self.session.is_closed() {
            return Err(t("セッション終了済み", "Session closed"));
        }
        if self.display_budget_exceeded {
            return Err(t(
                "表示メモリ予算超過のためマージ不可",
                "Display budget exceeded; merge disabled",
            ));
        }
        if self.session.is_running() || self.session.has_pending_merge_prepare() {
            return Err(t("比較/マージ処理中", "Compare/merge in progress"));
        }
        let Some(diff) = self.session.latest_result() else {
            return Err(t("比較結果がありません", "No diff result"));
        };
        if self.session.is_result_stale(app) {
            return Err(t(
                "古い結果です（再比較が必要）",
                "Result is stale (re-compare required)",
            ));
        }
        if !diff.meta.completeness.is_merge_safe() {
            return Err(t(
                "部分結果/エラーのためマージ不可",
                "Not mergeable (partial/error)",
            ));
        }
        if diff.hunks.is_empty() {
            return Err(t("差分がありません", "No differences"));
        }
        let target_side = match direction {
            MergeDirection::LeftToRight => DiffPaneSide::Right,
            MergeDirection::RightToLeft => DiffPaneSide::Left,
        };
        if self.side_view(target_side).is_none() {
            return Err(t(
                "コピー先は読み取り専用テキストです",
                "Target is read-only text",
            ));
        }
        if self.side_read_only(target_side, app) {
            return Err(t("コピー先は読み取り専用です", "Target is read-only"));
        }
        if let Some(tv) = self.side_view(target_side)
            && app
                .view_state(tv)
                .is_ok_and(|st| st.save == SaveStatus::InProgress)
        {
            return Err(t(
                "コピー先が保存処理中のためマージできません",
                "Cannot merge while target is saving",
            ));
        }
        if let (Some(lv), Some(rv)) = (
            self.side_view(DiffPaneSide::Left),
            self.side_view(DiffPaneSide::Right),
        ) && let (Ok(ld), Ok(rd)) = (app.view(lv), app.view(rv))
            && ld.document == rd.document
        {
            return Err(t(
                "同一文書同士のマージは不可",
                "Cannot merge same document",
            ));
        }
        let Some(enc) = self.target_encoding_for_merge(direction, app) else {
            return Err(t(
                "コピー先の文字コードを確認できません",
                "Cannot verify target encoding",
            ));
        };
        if !is_gui_merge_allowed_for_encoding(enc) {
            return Err(t(
                "非 UTF-8 対象への GUI マージは A-4 安全保存統合で解禁予定",
                "Non-UTF-8 GUI merge unlocks in A-4 safe-save integration",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CompareSourceChoice {
    OpenTab(usize),
    File(Option<PathBuf>),
    SavedOnDisk(usize),
    Clipboard,
    EmptyText,
    /// Phase 10-3: the file as it is on disk, read-only; in this encoding when it is known.
    DiskFile(PathBuf, Option<Encoding>),
    /// Phase 10-3: a text that is shown and never edited (a recovery candidate).
    ReadOnly {
        label: SharedString,
        text: Arc<str>,
        encoding: Encoding,
        has_bom: bool,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct CompareDialogState {
    pub(crate) left: CompareSourceChoice,
    pub(crate) right: CompareSourceChoice,
    pub(crate) options: DiffOptions,
    pub(crate) error: Option<SharedString>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct TabContextMenuState {
    /// Phase 8-8-3: the right-clicked tab's stable ID (never its position).
    pub(crate) tab_id: u64,
    pub(crate) x: f32,
    pub(crate) y: f32,
}

/// Full operation snapshot captured at the start of an async side-replace load (B-A3-R1-01).
/// Re-verified atomically immediately before committing the replacement on load completion.
#[derive(Debug, Clone)]
pub(crate) struct ReplaceSideSnapshot {
    pub(crate) diff_id: u64,
    pub(crate) side: DiffPaneSide,
    pub(crate) original_view: Option<ViewId>,
    pub(crate) original_doc: Option<DocumentId>,
    pub(crate) original_revision: Option<Revision>,
    pub(crate) original_dirty: bool,
    /// Explicit discard approval is strictly bound to `(DocumentId, Revision)` and is NEVER
    /// reused if the document was edited, undone, or redone during async loading.
    pub(crate) explicit_discard_approved: Option<(DocumentId, Revision)>,
    pub(crate) handoff_completed: bool,
}

/// Snapshot of an approved conflict discard-and-reload request routed through the shared
/// `ComparisonLoadManager` (WorkerPool cap 2, 64 MiB budget, queue cap 8, outstanding cap 12)
/// so pre-commit verification re-checks every invariant before mutating the Document (B-A4-R1-01).
#[derive(Clone, Debug)]
pub(crate) struct PendingConflictReload {
    pub conflict_id: u64,
    pub view: ViewId,
    pub doc_id: DocumentId,
    pub doc_revision: Revision,
    pub path: PathBuf,
    pub approved_fingerprint: momiji_storage::FileFingerprint,
    pub shared_view_count: usize,
}

/// Pending asynchronous file/disk-original/conflict-reload load tracking
/// (B-A3-04 / B-A3-R1-01 / B-A3-R1-04 / B-A4-R1-01).
pub(crate) enum PendingDiffLoadTarget {
    NewTabPair { pair_id: u64, is_left: bool },
    ReplaceSide(ReplaceSideSnapshot),
    ConflictDiscardReload(PendingConflictReload),
}

/// One side of a pending two-sided comparison tab load.
/// Keeps `LeasedLoadedTarget` (including its `LoadMemoryLease`) alive under the unified
/// `ComparisonLoadManager` memory budget until BOTH sides are ready (B-A3-R1-03).
pub(crate) enum PendingPairSide {
    Immediate(DiffSideSource, DiffSideMeta),
    Loaded(PathBuf, LeasedLoadedTarget),
}

/// Metadata captured from `SessionDiffTab` so asynchronous session restoration preserves
/// exact tab order, active tab focus protection, shared Document identity, swap state,
/// active pane, sync-scroll, split ratio, visual top row, and read-only flags (B-A4-02).
#[derive(Clone, Debug)]
pub(crate) struct RestoredDiffTabMeta {
    pub slot_id: u64,
    pub left_doc_key: Option<String>,
    pub right_doc_key: Option<String>,
    pub left_read_only: bool,
    pub right_read_only: bool,
    pub swapped: bool,
    pub active_pane: DiffPaneSide,
    pub sync_scroll: bool,
    pub split_ratio: f32,
    pub visual_top_row: usize,
}

pub(crate) struct PendingNewDiffPair {
    pub(crate) left: Option<PendingPairSide>,
    pub(crate) right: Option<PendingPairSide>,
    pub(crate) options: DiffOptions,
    pub(crate) left_req: Option<u64>,
    pub(crate) right_req: Option<u64>,
    pub(crate) restore_meta: Option<RestoredDiffTabMeta>,
}

/// Snapshot of an unsaved `Document` that would lose its LAST surviving view if an
/// operation proceeds (B-A3-01). Stores `(doc_id, view, revision, label)` so we can
/// re-verify revision & save status after user confirmation!
#[derive(Debug, Clone)]
pub(crate) struct EndangeredDoc {
    pub(crate) doc_id: DocumentId,
    pub(crate) view: ViewId,
    pub(crate) revision: Revision,
    pub(crate) label: SharedString,
}

/// Outcome of checking whether closing `closing_views` is immediately safe or requires
/// user protection (B-A3-01 / B-A3-R1-01: fail-closed on invalid/missing view state).
#[derive(Debug)]
pub(crate) enum CloseProtectionCheck {
    SafeToProceed,
    BlockedSaveInProgress,
    BlockedImeComposing,
    BlockedInvalidState(&'static str),
    NeedsConfirmation(Vec<EndangeredDoc>),
}

// ---------------------------------------------------------------------------
// Text Slicing Helpers for Viewport-Focused Rendering
// ---------------------------------------------------------------------------

fn read_side_line_text(
    app: &App,
    source: &DiffSideSource,
    line: LineIndex,
    max_bytes: usize,
) -> String {
    match source {
        DiffSideSource::AppView { view, .. } => {
            let Ok(snap) = app.snapshot(*view) else {
                return String::new();
            };
            let Ok(range) = snap.line_range(line, false) else {
                return String::new();
            };
            let mut end = range.end.0.min(range.start.0.saturating_add(max_bytes));
            while end > range.start.0 && snap.byte_to_scalar(BytePos(end)).is_err() {
                end -= 1;
            }
            snap.text(range.start..BytePos(end)).unwrap_or_default()
        }
        DiffSideSource::ReadOnlyText { text, .. } => {
            let Some(raw) = text.split('\n').nth(line.0) else {
                return String::new();
            };
            let trimmed = raw.strip_suffix('\r').unwrap_or(raw);
            if trimmed.len() <= max_bytes {
                trimmed.to_owned()
            } else {
                let mut end = max_bytes;
                while end > 0 && !trimmed.is_char_boundary(end) {
                    end -= 1;
                }
                trimmed[..end].to_owned()
            }
        }
    }
}

fn slice_from_char_col(text: &str, h_col: usize) -> &str {
    if h_col == 0 {
        return text;
    }
    match text.char_indices().nth(h_col) {
        Some((byte_idx, _)) => &text[byte_idx..],
        None => "",
    }
}

fn render_line_with_intraline(
    line_text: &str,
    h_col: usize,
    spans: &[IntralineSpan],
    base_fg: Hsla,
    intra_bg: Hsla,
) -> gpui::Div {
    let mut row = div()
        .flex()
        .items_center()
        .whitespace_nowrap()
        .text_color(base_fg);
    let visible_start_byte = if h_col == 0 {
        0
    } else {
        line_text
            .char_indices()
            .nth(h_col)
            .map_or(line_text.len(), |(idx, _)| idx)
    };
    if visible_start_byte >= line_text.len() {
        return row.child(" ");
    }
    if spans.is_empty() {
        let display = slice_from_char_col(line_text, h_col).replace('\t', "    ");
        return row.child(if display.is_empty() {
            " ".to_owned()
        } else {
            display
        });
    }

    let mut cursor = visible_start_byte;
    let mut emitted = false;
    for span in spans {
        let s = span
            .range
            .start
            .max(visible_start_byte)
            .min(line_text.len());
        let e = span.range.end.max(visible_start_byte).min(line_text.len());
        if s >= e || !line_text.is_char_boundary(s) || !line_text.is_char_boundary(e) {
            continue;
        }
        if s > cursor && line_text.is_char_boundary(cursor) {
            let plain = line_text[cursor..s].replace('\t', "    ");
            if !plain.is_empty() {
                row = row.child(plain);
                emitted = true;
            }
        }
        let seg = line_text[s..e].replace('\t', "    ");
        if !seg.is_empty() {
            if span.kind == IntralineKind::Changed {
                row = row.child(div().bg(intra_bg).rounded_xs().child(seg));
            } else {
                row = row.child(seg);
            }
            emitted = true;
        }
        cursor = e;
    }
    if cursor < line_text.len() && line_text.is_char_boundary(cursor) {
        let tail = line_text[cursor..].replace('\t', "    ");
        if !tail.is_empty() {
            row = row.child(tail);
            emitted = true;
        }
    }
    if !emitted {
        row = row.child(" ");
    }
    row
}

// ---------------------------------------------------------------------------
// Shell Integration: B-A3-01 Unsaved Protection, B-A3-04 Async Load, §6.1-6.4
// ---------------------------------------------------------------------------

impl Shell {
    pub(super) fn active_diff_tab_id(&self) -> Option<u64> {
        self.tabs.get(self.active).and_then(|t| t.diff_tab)
    }

    pub(super) fn is_active_diff_tab(&self) -> bool {
        self.active_diff_tab_id().is_some()
    }

    /// Collects every live `(ViewId, label)` held across ALL normal tabs and ALL comparison
    /// tab sides (never relying only on `tab.view` anchor views — B-A3-01).
    pub(super) fn all_live_views_with_labels(&self) -> Vec<(ViewId, SharedString)> {
        let mut out = Vec::new();
        for tab in &self.tabs {
            if let Some(diff_id) = tab.diff_tab {
                if let Some(dt) = self.diff_tabs.get(&diff_id) {
                    if let Some(lv) = dt.side_view(DiffPaneSide::Left) {
                        out.push((lv, dt.left_meta.label.clone()));
                    }
                    if let Some(rv) = dt.side_view(DiffPaneSide::Right) {
                        out.push((rv, dt.right_meta.label.clone()));
                    }
                }
            } else {
                out.push((tab.view, tab.label.clone()));
            }
        }
        out
    }

    /// Inspects whether removing `closing_views` would cause any `Document` to lose its LAST
    /// surviving view while `SaveStatus::InProgress`, active IME composition, or `dirty == true`
    /// (B-A3-01 / B-A3-R1-01). Fails CLOSED (`BlockedInvalidState`) if any closing view or its
    /// state/IME/snapshot cannot be read.
    pub(super) fn check_views_close_protection(
        &self,
        closing_views: &[(ViewId, SharedString)],
        cx: &gpui::App,
    ) -> CloseProtectionCheck {
        let app = &self.editor.read(cx).app;
        let closing_set: BTreeSet<ViewId> = closing_views.iter().map(|(v, _)| *v).collect();
        let all_views = self.all_live_views_with_labels();

        // Count surviving views per DocumentId outside `closing_set`.
        let mut surviving_docs = BTreeSet::new();
        for (v, _) in &all_views {
            if !closing_set.contains(v)
                && let Ok(entry) = app.view(*v)
            {
                surviving_docs.insert(entry.document);
            }
        }

        let mut endangered = Vec::new();
        let mut seen_docs = BTreeSet::new();
        for (v, label) in closing_views {
            let Ok(entry) = app.view(*v) else {
                return CloseProtectionCheck::BlockedInvalidState(self.t(
                    "ビュー状態を確認できないため安全のため操作を中止しました",
                    "Aborted safely because view state could not be verified",
                ));
            };
            let doc_id = entry.document;
            if surviving_docs.contains(&doc_id) || !seen_docs.insert(doc_id) {
                continue;
            }
            let Ok(state) = app.view_state(*v) else {
                return CloseProtectionCheck::BlockedInvalidState(self.t(
                    "文書状態を確認できないため安全のため操作を中止しました",
                    "Aborted safely because document state could not be verified",
                ));
            };
            if state.save == SaveStatus::InProgress {
                return CloseProtectionCheck::BlockedSaveInProgress;
            }
            let Ok(ime) = app.ime_state(*v) else {
                return CloseProtectionCheck::BlockedInvalidState(self.t(
                    "IME 状態を確認できないため安全のため操作を中止しました",
                    "Aborted safely because IME state could not be verified",
                ));
            };
            if ime.marked.is_some() {
                return CloseProtectionCheck::BlockedImeComposing;
            }
            if state.dirty {
                let Ok(snap) = app.snapshot(*v) else {
                    return CloseProtectionCheck::BlockedInvalidState(self.t(
                        "文書リビジョンを確認できないため安全のため操作を中止しました",
                        "Aborted safely because document revision could not be verified",
                    ));
                };
                endangered.push(EndangeredDoc {
                    doc_id,
                    view: *v,
                    revision: snap.revision(),
                    label: label.clone(),
                });
            }
        }

        if endangered.is_empty() {
            CloseProtectionCheck::SafeToProceed
        } else {
            CloseProtectionCheck::NeedsConfirmation(endangered)
        }
    }

    /// Re-verifies that every `EndangeredDoc` still exists, points to the exact `DocumentId`
    /// and `Revision`, and is not `SaveStatus::InProgress` / IME-composing after confirmation
    /// (B-A3-01 / B-A3-R1-01: fail-closed on missing or unreadable view/state/snapshot).
    pub(super) fn reverify_endangered_docs_unchanged(
        &self,
        endangered: &[EndangeredDoc],
        cx: &gpui::App,
    ) -> Result<(), &'static str> {
        let app = &self.editor.read(cx).app;
        for doc in endangered {
            let Ok(entry) = app.view(doc.view) else {
                return Err(self.t(
                    "対象ビューの状態が変化したため操作を中止しました",
                    "Target view state changed; aborted for safety",
                ));
            };
            if entry.document != doc.doc_id {
                return Err(self.t(
                    "対象文書が入れ替わったため操作を中止しました",
                    "Target document changed; aborted for safety",
                ));
            }
            let Ok(state) = app.view_state(doc.view) else {
                return Err(self.t(
                    "文書状態を確認できないため操作を中止しました",
                    "Cannot verify document state; aborted for safety",
                ));
            };
            if state.save == SaveStatus::InProgress {
                return Err(self.t(
                    "保存処理が開始されたため操作を中止しました",
                    "Aborted because a save started during confirmation",
                ));
            }
            let Ok(ime) = app.ime_state(doc.view) else {
                return Err(self.t(
                    "IME 状態を確認できないため操作を中止しました",
                    "Cannot verify IME state; aborted for safety",
                ));
            };
            if ime.marked.is_some() {
                return Err(self.t(
                    "IME 入力中のため操作を中止しました",
                    "Aborted because IME composition is active",
                ));
            }
            let Ok(snap) = app.snapshot(doc.view) else {
                return Err(self.t(
                    "文書リビジョンを確認できないため操作を中止しました",
                    "Cannot verify document revision; aborted for safety",
                ));
            };
            if snap.revision() != doc.revision {
                return Err(self.t(
                    "確認中に文書が変更されたため操作を中止しました（再確認してください）",
                    "Document changed during confirmation; aborted for safety",
                ));
            }
        }
        Ok(())
    }

    /// Quit-specific close protection (Phase 8-6-2B-R5 R4-02): unlike tab close, an
    /// in-progress or uncertain body save does NOT hard-block quitting. Such a document is
    /// endangered (the user is asked to confirm a safe quit; cancelling preserves all state).
    /// Dirty documents are endangered exactly as before. IME composition and unreadable
    /// state still fail closed. Clean documents with merely stalled background runtimes
    /// (mount probes, sidecars, sync) are not endangered: the quit path cancels those
    /// runtimes and exits without waiting for their workers.
    pub(super) fn check_views_quit_protection(&self, cx: &gpui::App) -> CloseProtectionCheck {
        let app = &self.editor.read(cx).app;
        let all_views = self.all_live_views_with_labels();
        let mut endangered = Vec::new();
        let mut seen_docs = BTreeSet::new();
        for (v, label) in &all_views {
            let Ok(entry) = app.view(*v) else {
                return CloseProtectionCheck::BlockedInvalidState(self.t(
                    "ビュー状態を確認できないため安全のため終了を中止しました",
                    "Aborted safely because view state could not be verified",
                ));
            };
            // Phase 10-4-R1: a composition belongs to one view, so every view is asked, also one
            // whose document was already seen. Text held at start is kept while it is open.
            let Ok(ime) = app.ime_state(*v) else {
                return CloseProtectionCheck::BlockedInvalidState(self.t(
                    "IME 状態を確認できないため安全のため終了を中止しました",
                    "Aborted safely because IME state could not be verified",
                ));
            };
            if ime.marked.is_some() {
                return CloseProtectionCheck::BlockedImeComposing;
            }
            let doc_id = entry.document;
            if !seen_docs.insert(doc_id) {
                continue;
            }
            let Ok(state) = app.view_state(*v) else {
                return CloseProtectionCheck::BlockedInvalidState(self.t(
                    "文書状態を確認できないため安全のため終了を中止しました",
                    "Aborted safely because document state could not be verified",
                ));
            };
            if state.dirty || matches!(state.save, SaveStatus::InProgress | SaveStatus::Uncertain) {
                let Ok(snap) = app.snapshot(*v) else {
                    return CloseProtectionCheck::BlockedInvalidState(self.t(
                        "文書リビジョンを確認できないため安全のため終了を中止しました",
                        "Aborted safely because document revision could not be verified",
                    ));
                };
                endangered.push(EndangeredDoc {
                    doc_id,
                    view: *v,
                    revision: snap.revision(),
                    label: label.clone(),
                });
            }
        }
        if endangered.is_empty() {
            CloseProtectionCheck::SafeToProceed
        } else {
            CloseProtectionCheck::NeedsConfirmation(endangered)
        }
    }

    /// Re-verification for a confirmed quit (R5 R4-02): every endangered document must still
    /// exist with the exact revision the user confirmed against, and IME must stay inactive.
    /// Unlike tab-close re-verification, `InProgress`/`Uncertain` do NOT abort here: a
    /// confirmed safe quit cancels before publication where still possible, preserves the
    /// PendingCommit/recovery journals, and treats an already-started publication as
    /// uncertain (never faked as cancelled). A revision change during the prompt still
    /// aborts fail-closed so the user re-confirms against current content.
    pub(super) fn reverify_endangered_docs_for_quit(
        &self,
        endangered: &[EndangeredDoc],
        cx: &gpui::App,
    ) -> Result<(), &'static str> {
        let app = &self.editor.read(cx).app;
        for doc in endangered {
            let Ok(entry) = app.view(doc.view) else {
                return Err(self.t(
                    "対象ビューの状態が変化したため終了を中止しました",
                    "Target view state changed; aborted safely",
                ));
            };
            if entry.document != doc.doc_id {
                return Err(self.t(
                    "対象文書が入れ替わったため終了を中止しました",
                    "Target document changed; aborted safely",
                ));
            }
            if app.view_state(doc.view).is_err() {
                return Err(self.t(
                    "文書状態を確認できないため終了を中止しました",
                    "Cannot verify document state; aborted safely",
                ));
            }
            let Ok(ime) = app.ime_state(doc.view) else {
                return Err(self.t(
                    "IME 状態を確認できないため終了を中止しました",
                    "Cannot verify IME state; aborted safely",
                ));
            };
            if ime.marked.is_some() {
                return Err(self.t(
                    "IME 入力中のため終了を中止しました",
                    "Aborted because IME composition is active",
                ));
            }
            let Ok(snap) = app.snapshot(doc.view) else {
                return Err(self.t(
                    "文書リビジョンを確認できないため終了を中止しました",
                    "Cannot verify document revision; aborted safely",
                ));
            };
            if snap.revision() != doc.revision {
                return Err(self.t(
                    "確認中に文書が変更されたため終了を中止しました（再確認してください）",
                    "Document changed during confirmation; aborted safely (please confirm again)",
                ));
            }
        }
        Ok(())
    }

    /// Transactionally hands off each endangered unsaved `Document` into a fresh normal editor tab
    /// (sharing the exact same `DocumentId`, Undo history, dirty state, and existing safe-save path).
    /// On ANY failure (including partial failure when both sides are dirty), rolls back ALL
    /// newly created tabs/views and returns `Err` so callers NEVER close original views (B-A3-R1-01).
    pub(super) fn handoff_endangered_docs_to_normal_tabs(
        &mut self,
        endangered: &[EndangeredDoc],
        cx: &mut Context<Self>,
    ) -> Result<Vec<ViewId>, AppError> {
        let mut created_views: Vec<ViewId> = Vec::with_capacity(endangered.len());
        let mut created_tab_count: usize = 0;

        for doc in endangered {
            let add_res = self.editor.update(cx, |ed, _| {
                let entry = ed.app.view(doc.view)?;
                if entry.document != doc.doc_id {
                    return Err(AppError::UnknownView);
                }
                ed.app.add_view(doc.doc_id, Mode::Text)
            });
            match add_res {
                Ok(view) => {
                    created_views.push(view);
                    self.tabs.push(Tab::new(view, doc.label.clone()));
                    created_tab_count += 1;
                }
                Err(err) => {
                    // Transactional rollback: remove all tabs & views created in this batch.
                    for _ in 0..created_tab_count {
                        self.tabs.pop();
                    }
                    for view in created_views {
                        self.editor.update(cx, |ed, _| ed.close_view(view));
                    }
                    return Err(err);
                }
            }
        }
        Ok(created_views)
    }

    /// Closes a comparison tab with full unsaved-document protection (B-A3-01 / B-A3-R1-01):
    /// checks BOTH left & right views, allows Cancel / Hand off to normal tab / Explicit Discard,
    /// fails closed on invalid view state or handoff error, and re-verifies revision & save status.
    pub(super) fn close_diff_tab_protected(
        &mut self,
        index: usize,
        diff_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Phase 8-8-3 (source review cycle 2 M-A): no second prompt beside a running Save All
        // (its destination dialog owns `prompting`).
        if self.bulk_op_running {
            self.notice = Some(
                self.t(
                    "一括保存の実行中です。完了してから閉じてください",
                    "Saving documents; close when it finishes",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        let closing_views: Vec<(ViewId, SharedString)> = self
            .diff_tabs
            .get(&diff_id)
            .map(|dt| {
                dt.owned_views()
                    .into_iter()
                    .map(|(side, v)| {
                        let lbl = match side {
                            DiffPaneSide::Left => dt.left_meta.label.clone(),
                            DiffPaneSide::Right => dt.right_meta.label.clone(),
                        };
                        (v, lbl)
                    })
                    .collect()
            })
            .unwrap_or_default();

        match self.check_views_close_protection(&closing_views, cx) {
            CloseProtectionCheck::SafeToProceed => {
                self.remove_tab(index, window, cx);
            }
            CloseProtectionCheck::BlockedSaveInProgress => {
                self.report(AppError::SaveInProgress, cx);
            }
            CloseProtectionCheck::BlockedImeComposing => {
                self.notice = Some(
                    self.t(
                        "IME 未確定入力中のため比較タブを閉じられません",
                        "Cannot close diff tab while IME composition is active",
                    )
                    .into(),
                );
                cx.notify();
            }
            CloseProtectionCheck::BlockedInvalidState(msg) => {
                self.notice = Some(SharedString::from(msg));
                cx.notify();
            }
            CloseProtectionCheck::NeedsConfirmation(endangered) => {
                let names: Vec<&str> = endangered.iter().map(|d| d.label.as_ref()).collect();
                let detail = format!(
                    "{}: {}",
                    self.t(
                        "比較タブのみが参照している未保存文書があります",
                        "Unsaved documents referenced only by this diff tab"
                    ),
                    names.join(", ")
                );
                self.prompting = true;
                let answer = window.prompt(
                    PromptLevel::Warning,
                    self.t(
                        "比較タブに未保存の変更があります",
                        "Comparison tab has unsaved changes",
                    ),
                    Some(&detail),
                    &[
                        self.t("キャンセル", "Cancel"),
                        self.t("通常タブへ引き継いで閉じる", "Keep in Editor Tab & Close"),
                        self.t("破棄して閉じる", "Discard and Close"),
                    ],
                    cx,
                );
                cx.spawn_in(window, async move |weak, cx| {
                    let response = answer.await.ok();
                    let _ = weak.update_in(cx, |shell, window, cx| {
                        shell.prompting = false;
                        let Some(cur_idx) =
                            shell.tabs.iter().position(|t| t.diff_tab == Some(diff_id))
                        else {
                            return;
                        };
                        match response {
                            Some(1) => {
                                // Transactionally hand off unsaved docs before closing diff tab.
                                if let Err(err) =
                                    shell.handoff_endangered_docs_to_normal_tabs(&endangered, cx)
                                {
                                    shell.report(err, cx);
                                    return;
                                }
                                if let Some(idx) =
                                    shell.tabs.iter().position(|t| t.diff_tab == Some(diff_id))
                                {
                                    shell.remove_tab(idx, window, cx);
                                }
                            }
                            Some(2) => {
                                if let Err(msg) =
                                    shell.reverify_endangered_docs_unchanged(&endangered, cx)
                                {
                                    shell.notice = Some(SharedString::from(msg));
                                    cx.notify();
                                    return;
                                }
                                shell.remove_tab(cur_idx, window, cx);
                            }
                            _ => {
                                // Cancel: preserve diff tab, targets, selections, Document, Undo.
                                cx.notify();
                            }
                        }
                    });
                })
                .detach();
            }
        }
    }

    /// Ensures the shared `Editor` entity ALWAYS points to the currently active editable pane's
    /// `ViewId`, and closes direct-edit mode whenever a read-only pane is active (A-3-R1 §6.1).
    pub(super) fn sync_diff_direct_edit_target(
        &mut self,
        diff_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (target_view, ro, open) = {
            let app = &self.editor.read(cx).app;
            let Some(dt) = self.diff_tabs.get_mut(&diff_id) else {
                return;
            };
            let ro = dt.side_read_only(dt.active_pane, app);
            if ro {
                dt.direct_edit_open = false;
            }
            (dt.side_view(dt.active_pane), ro, dt.direct_edit_open)
        };
        if let Some(view) = target_view
            && !ro
        {
            self.editor.update(cx, |ed, cx| {
                let _ = ed.switch_view(view, window, cx);
                if open {
                    ed.focus.focus(window);
                }
            });
        }
    }

    /// Parses CLI `--diff <left> <right>` cleanly without blocking GUI on file I/O (B-A3-04).
    pub(super) fn try_open_cli_diff_from_args(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
        let Some(pos) = args.iter().position(|a| a == "--diff") else {
            return false;
        };
        if args.len() < pos + 3 {
            self.notice = Some(
                self.t(
                    "--diff には左右 2 つのファイルパスが必要です",
                    "--diff requires left and right file paths",
                )
                .into(),
            );
            return true;
        }
        let left = PathBuf::from(&args[pos + 1]);
        let right = PathBuf::from(&args[pos + 2]);
        self.open_diff_files(left, right, DiffOptions::default(), window, cx);
        true
    }

    pub(super) fn open_compare_dialog(&mut self, cx: &mut Context<Self>) {
        let left_idx = self.active;
        let right_choice = self
            .tabs
            .iter()
            .enumerate()
            .find(|(i, t)| *i != left_idx && t.diff_tab.is_none())
            .map_or(CompareSourceChoice::Clipboard, |(i, _)| {
                CompareSourceChoice::OpenTab(i)
            });
        let left_choice = if self
            .tabs
            .get(left_idx)
            .is_some_and(|t| t.diff_tab.is_none())
        {
            CompareSourceChoice::OpenTab(left_idx)
        } else {
            CompareSourceChoice::File(None)
        };
        self.compare_dialog = Some(CompareDialogState {
            left: left_choice,
            right: right_choice,
            options: DiffOptions::default(),
            error: None,
        });
        cx.notify();
    }

    pub(super) fn compare_active_with_file_dialog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let left_tab = self.active;
        if self.tabs.get(left_tab).is_none_or(|t| t.diff_tab.is_some()) {
            self.open_compare_dialog(cx);
            return;
        }
        let receiver = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(
                self.t("比較するファイルを選択", "Select File to Compare")
                    .into(),
            ),
        });
        cx.spawn_in(window, async move |weak, cx| {
            let Ok(Ok(Some(paths))) = receiver.await else {
                return;
            };
            let Some(right_path) = paths.into_iter().next() else {
                return;
            };
            let _ = weak.update_in(cx, |shell, window, cx| {
                shell.open_diff_from_choices(
                    CompareSourceChoice::OpenTab(left_tab),
                    CompareSourceChoice::File(Some(right_path)),
                    DiffOptions::default(),
                    window,
                    cx,
                );
            });
        })
        .detach();
    }

    pub(super) fn compare_tab_with_saved_original(
        &mut self,
        tab_index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_diff_from_choices(
            CompareSourceChoice::OpenTab(tab_index),
            CompareSourceChoice::SavedOnDisk(tab_index),
            DiffOptions::default(),
            window,
            cx,
        );
    }

    pub(super) fn compare_tab_with_clipboard(
        &mut self,
        tab_index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_diff_from_choices(
            CompareSourceChoice::OpenTab(tab_index),
            CompareSourceChoice::Clipboard,
            DiffOptions::default(),
            window,
            cx,
        );
    }

    /// Opens a comparison tab between `view` (sharing its live `DocumentId` via an independent
    /// `ViewId`) and a point-in-time read-only disk snapshot of `disk_path` loaded asynchronously
    /// via `ComparisonLoadManager` (A-4 §7 / §8).
    /// Opening this comparison NEVER approves overwrite, NEVER discards edits, and NEVER consumes
    /// recovery data.
    pub(super) fn compare_view_with_disk_snapshot(
        &mut self,
        view: ViewId,
        disk_path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let attached = self.editor.update(cx, |ed, _| {
            let doc_id = ed.app.view(view)?.document;
            let new_view = ed.app.add_view(doc_id, Mode::Text)?;
            let info = ed.app.file_info(new_view)?;
            let ro = ed.app.view_state(new_view)?.read_only;
            Ok::<_, AppError>((new_view, info, ro))
        });
        let (left_view, info, ro) = match attached {
            Ok(v) => v,
            Err(err) => {
                self.report(err, cx);
                return;
            }
        };
        let label = info
            .path
            .as_deref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| self.t("現在の編集", "Current Edits").to_owned());
        let left_src = DiffSideSource::AppView {
            view: left_view,
            read_only: ro,
        };
        let left_meta = DiffSideMeta {
            label: SharedString::from(label),
            encoding: Some(info.encoding),
            line_endings: Some(info.original_line_endings),
        };
        let pair_id = self.next_diff_pair_id;
        match self.diff_loader.schedule_load(
            disk_path,
            Some(info.encoding),
            ComparisonLoadMode::ReadOnlyDiskSnapshot,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
        ) {
            Ok(req_id) => {
                self.next_diff_pair_id = self.next_diff_pair_id.saturating_add(1);
                let pair = PendingNewDiffPair {
                    left: Some(PendingPairSide::Immediate(left_src, left_meta)),
                    right: None,
                    options: DiffOptions::default(),
                    left_req: None,
                    right_req: Some(req_id),
                    restore_meta: None,
                };
                self.pending_diff_loads.insert(
                    req_id,
                    PendingDiffLoadTarget::NewTabPair {
                        pair_id,
                        is_left: false,
                    },
                );
                self.pending_diff_pairs.insert(pair_id, pair);
                self.notice = Some(
                    self.t(
                        "ディスク上のスナップショットを非同期読み込み中（読取専用・上書き未承認）…",
                        "Loading read-only disk snapshot asynchronously (overwrite not approved)…",
                    )
                    .into(),
                );
                self.ensure_diff_polling(window, cx);
                cx.notify();
            }
            Err(err) => {
                self.close_side_source_view_if_any(&left_src, cx);
                self.notice = Some(SharedString::from(self.load_schedule_error_message(err)));
                cx.notify();
            }
        }
    }

    /// Opens a read-only comparison between `view` and an already-validated recovery/backup text
    /// snapshot without consuming or deleting the underlying recovery candidate (A-4 §8).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn open_diff_files(
        &mut self,
        left_path: PathBuf,
        right_path: PathBuf,
        options: DiffOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_diff_from_choices(
            CompareSourceChoice::File(Some(left_path)),
            CompareSourceChoice::File(Some(right_path)),
            options,
            window,
            cx,
        );
    }

    pub(super) fn handle_external_paths_drop(
        &mut self,
        paths: &ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Phase 8-6-NAS-FREEZE: no I/O on a path under a known network mount.
        if paths
            .paths()
            .iter()
            .any(|p| super::network_guard::is_known_network_path(p))
        {
            self.refuse_network_location(cx);
            return;
        }
        // Phase 8-8-3: classify off the GUI thread (no stat on the GUI thread), then act.
        let dropped: Vec<PathBuf> = paths.paths().to_vec();
        let bg = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            let classified = bg.spawn(async move { classify_dropped(dropped) }).await;
            let _ = weak.update_in(cx, |s, w, cx| {
                let (dirs, files, other) = classified;
                s.apply_external_paths_drop(dirs, files, other, w, cx);
            });
        })
        .detach();
    }

    /// Phase 8-8-3 drop rules (files are only ever opened, never run or interpreted):
    /// - two folders: folder comparison (existing);
    /// - exactly two files: file comparison (existing);
    /// - one file: replaces the active comparison side (existing) or opens it;
    /// - three or more files: each opens in its own tab (an open document's tab is selected);
    /// - a single folder, or folders mixed with files: folders are not opened (no recursive
    ///   scan) and a notice says so.
    pub(super) fn apply_external_paths_drop(
        &mut self,
        dirs: Vec<PathBuf>,
        files: Vec<PathBuf>,
        other: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.isolated || self.prompting {
            return;
        }
        if dirs.len() >= 2 && files.is_empty() {
            self.open_folder_compare_tab(
                dirs[0].clone(),
                dirs[1].clone(),
                momiji_storage::folder_compare::FolderCompareConfig::default(),
                true,
                window,
                cx,
            );
            return;
        }
        // Phase 8-8-4 F: two dropped files open as tabs unless the setting asks for the old
        // "compare two files" behaviour (explicit comparison stays in the Search menu).
        if dirs.is_empty() && files.len() == 2 && self.panels.drop_two_files_compare {
            self.open_diff_files(
                files[0].clone(),
                files[1].clone(),
                DiffOptions::default(),
                window,
                cx,
            );
            return;
        }
        let opened_any = !files.is_empty();
        if dirs.is_empty() && files.len() == 1 {
            if let Some(diff_id) = self.active_diff_tab_id() {
                let target_side = self
                    .diff_tabs
                    .get(&diff_id)
                    .map_or(DiffPaneSide::Right, |d| d.active_pane);
                self.replace_diff_side_with_file_protected(
                    diff_id,
                    target_side,
                    files[0].clone(),
                    window,
                    cx,
                );
            } else {
                self.open_path_dedup(files[0].clone(), window, cx);
            }
        } else {
            self.enqueue_open_paths(files);
            self.drain_pending_open_paths(window, cx);
        }
        if !dirs.is_empty() || other > 0 {
            let msg: SharedString = self
                .t(
                    "フォルダや通常のファイルでない項目は開いていません（フォルダはファイルツリーの「フォルダを開く」で開けます）",
                    "Folders and non-regular items were not opened (open a folder with the file tree's Open Folder)",
                )
                .into();
            if opened_any {
                self.notice_after_open = Some((msg.clone(), std::time::Instant::now()));
            }
            self.notice = Some(msg);
            cx.notify();
        }
    }

    /// Resolves non-disk choices immediately (issuing an independent `ViewId` for `OpenTab`
    /// so Document lifetime is strictly ref-counted across views — B-A3-01), OR returns a
    /// `(PathBuf, ComparisonLoadMode)` to be loaded asynchronously via `ComparisonLoadManager`
    /// (ZERO synchronous `std::fs::read` or `OpenDocument::load` on GUI thread — B-A3-04!).
    fn prepare_compare_choice(
        &mut self,
        choice: &CompareSourceChoice,
        cx: &mut Context<Self>,
    ) -> Result<PreparedCompareChoice, String> {
        let lang = self.language;
        let t = |ja: &'static str, en: &'static str| match lang {
            Language::Japanese => ja,
            Language::English => en,
        };
        match choice {
            CompareSourceChoice::OpenTab(idx) => {
                let Some(tab) = self.tabs.get(*idx) else {
                    return Err(
                        t("指定されたタブが見つかりません", "Selected tab not found").into(),
                    );
                };
                if tab.diff_tab.is_some() {
                    return Err(t(
                        "比較タブ自体は比較対象にできません",
                        "Cannot compare a diff tab",
                    )
                    .into());
                }
                let src_view = tab.view;
                let label = tab.label.clone();
                // Create an independent ViewId sharing the exact same DocumentId (B-A3-01).
                let attached = self.editor.update(cx, |ed, _| {
                    let doc_id = ed.app.view(src_view)?.document;
                    let new_view = ed.app.add_view(doc_id, Mode::Text)?;
                    let info = ed.app.file_info(new_view)?;
                    let ro = ed.app.view_state(new_view)?.read_only;
                    Ok::<_, AppError>((new_view, info, ro))
                });
                let (view, info, ro) = attached.map_err(|e| format!("{e}"))?;
                Ok(PreparedCompareChoice::Immediate(
                    DiffSideSource::AppView {
                        view,
                        read_only: ro,
                    },
                    DiffSideMeta {
                        label,
                        encoding: Some(info.encoding),
                        line_endings: Some(info.original_line_endings),
                    },
                ))
            }
            CompareSourceChoice::File(maybe_path) => {
                let Some(path) = maybe_path else {
                    return Err(t(
                        "ファイルパスを選択してください",
                        "Please select a file path",
                    )
                    .into());
                };
                Ok(PreparedCompareChoice::AsyncLoad(
                    path.clone(),
                    None,
                    ComparisonLoadMode::EditableDocument,
                ))
            }
            CompareSourceChoice::SavedOnDisk(idx) => {
                let Some(tab) = self.tabs.get(*idx) else {
                    return Err(t("対象タブが見つかりません", "Target tab not found").into());
                };
                let path = self
                    .editor
                    .read(cx)
                    .app
                    .file_info(tab.view)
                    .ok()
                    .and_then(|i| i.path);
                let Some(path) = path else {
                    return Err(t(
                        "未保存の新規文書にはディスク上の保存済み内容がありません",
                        "Unsaved new document has no saved file on disk",
                    )
                    .into());
                };
                Ok(PreparedCompareChoice::AsyncLoad(
                    path,
                    None,
                    ComparisonLoadMode::ReadOnlyDiskSnapshot,
                ))
            }
            CompareSourceChoice::DiskFile(path, encoding) => Ok(PreparedCompareChoice::AsyncLoad(
                path.clone(),
                *encoding,
                ComparisonLoadMode::ReadOnlyDiskSnapshot,
            )),
            CompareSourceChoice::ReadOnly {
                label,
                text,
                encoding,
                has_bom,
            } => Ok(PreparedCompareChoice::Immediate(
                DiffSideSource::read_only_text(text.clone(), Some(*encoding), *has_bom, None),
                DiffSideMeta {
                    label: label.clone(),
                    encoding: Some(*encoding),
                    line_endings: None,
                },
            )),
            CompareSourceChoice::Clipboard => {
                let text = crate::native::clipboard::read(cx)
                    .and_then(|item| item.text())
                    .unwrap_or_default();
                Ok(PreparedCompareChoice::Immediate(
                    DiffSideSource::read_only_text(
                        Arc::<str>::from(text),
                        Some(Encoding::Utf8),
                        false,
                        None,
                    ),
                    DiffSideMeta {
                        label: SharedString::from(t("クリップボード", "Clipboard")),
                        encoding: Some(Encoding::Utf8),
                        line_endings: None,
                    },
                ))
            }
            CompareSourceChoice::EmptyText => {
                let view = self
                    .editor
                    .update(cx, |editor, _| {
                        let doc = editor.app.create_document("")?;
                        editor.app.add_view(doc, Mode::Text)
                    })
                    .map_err(|e| format!("{e}"))?;
                Ok(PreparedCompareChoice::Immediate(
                    DiffSideSource::AppView {
                        view,
                        read_only: false,
                    },
                    DiffSideMeta {
                        label: SharedString::from(t("任意テキスト", "Scratch Text")),
                        encoding: Some(Encoding::Utf8),
                        line_endings: Some(LineEndings::default()),
                    },
                ))
            }
        }
    }

    fn close_side_source_view_if_any(&mut self, src: &DiffSideSource, cx: &mut Context<Self>) {
        if let DiffSideSource::AppView { view, .. } = src {
            self.editor.update(cx, |ed, _| ed.close_view(*view));
        }
    }

    pub(super) fn open_diff_from_choices(
        &mut self,
        left_choice: CompareSourceChoice,
        right_choice: CompareSourceChoice,
        options: DiffOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The new tab would throw the text being composed away.
        if self.refuse_while_composing(cx) {
            return;
        }
        // Phase 8-6-NAS-FREEZE: no I/O on a path under a known network mount.
        if [&left_choice, &right_choice].iter().any(|c| {
            matches!(c, CompareSourceChoice::File(Some(p)) | CompareSourceChoice::DiskFile(p, _) if super::network_guard::is_known_network_path(p))
        }) {
            self.refuse_network_location(cx);
            return;
        }
        // Phase 8-6-2B A-04: Always check `is_large_file_path` asynchronously off the GUI thread
        // so unprobed network/SMB paths can never trigger a blocking `lstat` on the GUI thread.
        if let (CompareSourceChoice::File(Some(left)), CompareSourceChoice::File(Some(right))) =
            (&left_choice, &right_choice)
        {
            let l_p = left.clone();
            let r_p = right.clone();
            let l_pair = left.clone();
            let r_pair = right.clone();
            let bg = cx.background_executor().clone();
            cx.spawn_in(window, async move |weak, cx| {
                let is_large = bg
                    .spawn(async move {
                        super::phase7_runtime::is_large_file_path(&l_p)
                            || super::phase7_runtime::is_large_file_path(&r_p)
                    })
                    .await;
                let _ = weak.update_in(cx, |s, w, cx| {
                    if is_large {
                        s.open_large_diff_pair([l_pair, r_pair], w, cx);
                    } else {
                        s.start_compare_from_choices_resolved(
                            left_choice,
                            right_choice,
                            options,
                            w,
                            cx,
                        );
                    }
                });
            })
            .detach();
            return;
        }
        self.start_compare_from_choices_resolved(left_choice, right_choice, options, window, cx);
    }

    fn start_compare_from_choices_resolved(
        &mut self,
        left_choice: CompareSourceChoice,
        right_choice: CompareSourceChoice,
        options: DiffOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let left_prep = match self.prepare_compare_choice(&left_choice, cx) {
            Ok(v) => v,
            Err(msg) => {
                if let Some(dlg) = self.compare_dialog.as_mut() {
                    dlg.error = Some(SharedString::from(msg.clone()));
                }
                self.notice = Some(SharedString::from(msg));
                cx.notify();
                return;
            }
        };
        let right_prep = match self.prepare_compare_choice(&right_choice, cx) {
            Ok(v) => v,
            Err(msg) => {
                if let PreparedCompareChoice::Immediate(ref src, _) = left_prep {
                    self.close_side_source_view_if_any(src, cx);
                }
                if let Some(dlg) = self.compare_dialog.as_mut() {
                    dlg.error = Some(SharedString::from(msg.clone()));
                }
                self.notice = Some(SharedString::from(msg));
                cx.notify();
                return;
            }
        };

        self.compare_dialog = None;

        match (left_prep, right_prep) {
            (
                PreparedCompareChoice::Immediate(ls, lm),
                PreparedCompareChoice::Immediate(rs, rm),
            ) => {
                self.create_diff_tab(ls, lm, rs, rm, options, window, cx);
            }
            (lp, rp) => {
                // Schedule bounded background loading via `ComparisonLoadManager` (B-A3-04 / B-A3-R1-04).
                // Never register unaccepted requests; clean up left side atomically if right fails!
                let pair_id = self.next_diff_pair_id;
                let mut pair = PendingNewDiffPair {
                    left: None,
                    right: None,
                    options,
                    left_req: None,
                    right_req: None,
                    restore_meta: None,
                };
                match lp {
                    PreparedCompareChoice::Immediate(s, m) => {
                        pair.left = Some(PendingPairSide::Immediate(s, m));
                    }
                    PreparedCompareChoice::AsyncLoad(path, encoding, mode) => {
                        match self.diff_loader.schedule_load(
                            path,
                            encoding,
                            mode,
                            DEFAULT_MAX_COMPARE_LOAD_BYTES,
                        ) {
                            Ok(req_id) => {
                                pair.left_req = Some(req_id);
                                self.pending_diff_loads.insert(
                                    req_id,
                                    PendingDiffLoadTarget::NewTabPair {
                                        pair_id,
                                        is_left: true,
                                    },
                                );
                            }
                            Err(err) => {
                                if let PreparedCompareChoice::Immediate(ref rs, _) = rp {
                                    self.close_side_source_view_if_any(rs, cx);
                                }
                                self.notice =
                                    Some(SharedString::from(self.load_schedule_error_message(err)));
                                cx.notify();
                                return;
                            }
                        }
                    }
                }
                match rp {
                    PreparedCompareChoice::Immediate(s, m) => {
                        pair.right = Some(PendingPairSide::Immediate(s, m));
                    }
                    PreparedCompareChoice::AsyncLoad(path, encoding, mode) => {
                        match self.diff_loader.schedule_load(
                            path,
                            encoding,
                            mode,
                            DEFAULT_MAX_COMPARE_LOAD_BYTES,
                        ) {
                            Ok(req_id) => {
                                pair.right_req = Some(req_id);
                                self.pending_diff_loads.insert(
                                    req_id,
                                    PendingDiffLoadTarget::NewTabPair {
                                        pair_id,
                                        is_left: false,
                                    },
                                );
                            }
                            Err(err) => {
                                // Clean up already-accepted left request or immediate view atomically!
                                if let Some(lreq) = pair.left_req.take() {
                                    self.diff_loader.cancel_request(lreq);
                                    self.pending_diff_loads.remove(&lreq);
                                }
                                if let Some(PendingPairSide::Immediate(ref ls, _)) = pair.left {
                                    self.close_side_source_view_if_any(ls, cx);
                                }
                                self.notice =
                                    Some(SharedString::from(self.load_schedule_error_message(err)));
                                self.ensure_diff_polling(window, cx);
                                cx.notify();
                                return;
                            }
                        }
                    }
                }
                self.next_diff_pair_id = self.next_diff_pair_id.saturating_add(1);
                self.pending_diff_pairs.insert(pair_id, pair);
                self.notice = Some(
                    self.t("比較対象を非同期読み込み中…", "Loading comparison targets…")
                        .into(),
                );
                self.ensure_diff_polling(window, cx);
                cx.notify();
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn create_diff_tab(
        &mut self,
        left_src: DiffSideSource,
        left_meta: DiffSideMeta,
        right_src: DiffSideSource,
        right_meta: DiffSideMeta,
        options: DiffOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> u64 {
        self.create_diff_tab_with_restore_meta(
            left_src, left_meta, right_src, right_meta, options, None, window, cx,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn create_diff_tab_with_restore_meta(
        &mut self,
        left_src: DiffSideSource,
        left_meta: DiffSideMeta,
        right_src: DiffSideSource,
        right_meta: DiffSideMeta,
        options: DiffOptions,
        restore_meta: Option<RestoredDiffTabMeta>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> u64 {
        if let Some(ref meta) = restore_meta
            && !self
                .tabs
                .iter()
                .any(|t| t.restore_slot_id == Some(meta.slot_id))
        {
            // Reserved restore slot was already closed by the user; clean up views with 0 leaks.
            self.close_side_source_view_if_any(&left_src, cx);
            self.close_side_source_view_if_any(&right_src, cx);
            return 0;
        }
        let diff_id = self.next_diff_tab_id;
        self.next_diff_tab_id = self.next_diff_tab_id.saturating_add(1);

        let anchor_view = match (&left_src, &right_src) {
            (DiffSideSource::AppView { view, .. }, _) => *view,
            (_, DiffSideSource::AppView { view, .. }) => *view,
            _ => self.editor.read(cx).view,
        };

        let label = SharedString::from(format!(
            "{}: {} ↔ {}",
            self.t("比較", "Diff"),
            left_meta.label,
            right_meta.label
        ));
        let mut session = DiffSession::for_native_shell(left_src, right_src, options);
        let init_err = {
            let app = &self.editor.read(cx).app;
            session.schedule_compare(app).err()
        };
        let mut state = DiffTabState::new(session, left_meta, right_meta);
        if let Some(ref meta) = restore_meta {
            // Restore saved pane/view state WITHOUT re-swapping left/right (prevents double swap!).
            state.swapped = meta.swapped;
            state.active_pane = meta.active_pane;
            state.scroll.sync_scroll = meta.sync_scroll;
            state.split_ratio = meta.split_ratio.clamp(0.2, 0.8);
            state.scroll.visual_top_row = meta.visual_top_row;
        }
        if let Some(err) = init_err {
            state.last_error = Some(SharedString::from(err.to_string()));
        } else {
            state.last_status = Some(SharedString::from(self.t("比較中…", "Comparing…")));
        }

        // Register external-file watchers for editable comparison sides so comparison-only
        // documents retain external change detection even without a normal tab (B-A4-01).
        for side in [DiffPaneSide::Left, DiffPaneSide::Right] {
            if let Some(v) = state.side_view(side)
                && !self.phase7.external_watchers.contains_key(&v)
                && let Ok(Some(p)) = self.editor.read(cx).app.document_path(v)
            {
                self.register_external_watcher(v, p, window, cx);
            }
        }
        self.diff_tabs.insert(diff_id, state);

        if let Some(meta) = restore_meta {
            if let Some(pos) = self
                .tabs
                .iter()
                .position(|t| t.restore_slot_id == Some(meta.slot_id))
            {
                let old_placeholder_view = self.tabs[pos].view;
                self.tabs[pos].view = anchor_view;
                self.tabs[pos].label = label;
                self.tabs[pos].diff_tab = Some(diff_id);
                self.tabs[pos].restore_slot_id = None;
                self.tabs[pos].pending_session_path = None;
                if old_placeholder_view != anchor_view {
                    self.editor
                        .update(cx, |ed, _| ed.close_view(old_placeholder_view));
                }
                if self.phase7.restoring_active_slot == Some(meta.slot_id)
                    && !self.phase7.user_switched_tab_during_restore
                {
                    self.activate_tab_internal(pos, false, window, cx);
                }
            }
        } else {
            let mut tab = Tab::new(anchor_view, label);
            tab.diff_tab = Some(diff_id);
            self.tabs.push(tab);
            self.activate_tab(self.tabs.len() - 1, window, cx);
        }
        self.ensure_diff_polling(window, cx);
        diff_id
    }

    /// Restores a lightweight `SessionDiffTab` into a pre-reserved `slot_id` (B-A4-02).
    /// Respects shared `DocumentId` registry (NEVER merges purely by path string and NEVER
    /// merges read-only disk snapshots into editable Documents), preserves all pane metadata,
    /// and enforces `ComparisonLoadManager` bounds (returns `Err` on resource cap).
    pub(super) fn restore_diff_tab_into_slot(
        &mut self,
        tab: momiji_storage::SessionDiffTab,
        slot_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), LoadScheduleError> {
        if tab.is_large_byte_comparison() {
            let (Some(left), Some(right)) = (tab.left.path, tab.right.path) else {
                return Err(LoadScheduleError::QueueFull);
            };
            return self
                .restore_large_diff_pair(slot_id, [left, right], window, cx)
                .then_some(())
                .ok_or(LoadScheduleError::QueueFull);
        }
        let options = super::phase7_runtime::diff_options_from_bits(tab.options_bits);
        let meta = RestoredDiffTabMeta {
            slot_id,
            left_doc_key: tab.left.doc_id.clone(),
            right_doc_key: tab.right.doc_id.clone(),
            left_read_only: tab.left.read_only,
            right_read_only: tab.right.read_only,
            swapped: tab.swapped,
            active_pane: if tab.active_pane_right {
                DiffPaneSide::Right
            } else {
                DiffPaneSide::Left
            },
            sync_scroll: tab.sync_scroll,
            split_ratio: (tab.split_ratio_pct.clamp(20, 80) as f32) / 100.0,
            visual_top_row: tab.visual_top_row,
        };

        let resolve_existing = |this: &mut Self,
                                side: &momiji_storage::SessionDiffSide,
                                cx: &mut Context<Self>|
         -> Option<(DiffSideSource, DiffSideMeta)> {
            // ONLY share an already-restored Document when `recovery_doc_id` or `doc_id` matches
            // AND the side is NOT a read-only disk snapshot (never merge purely by path string!).
            if side.read_only {
                return None;
            }
            let key = side.recovery_doc_id.as_deref().or(side.doc_id.as_deref())?;
            let live_doc = *this.phase7.restored_doc_map.get(key)?;
            let attached = this.editor.update(cx, |ed, _| {
                let view = ed.app.add_view(live_doc, Mode::Text)?;
                let info = ed.app.file_info(view)?;
                let ro = ed.app.view_state(view)?.read_only;
                Ok::<_, AppError>((view, info, ro))
            });
            let (view, info, ro) = attached.ok()?;
            let label = info
                .path
                .as_deref()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| this.t("無題", "Untitled").to_owned());
            Some((
                DiffSideSource::AppView {
                    view,
                    read_only: ro,
                },
                DiffSideMeta {
                    label: SharedString::from(label),
                    encoding: Some(info.encoding),
                    line_endings: Some(info.original_line_endings),
                },
            ))
        };

        let left_imm = resolve_existing(self, &tab.left, cx);
        let right_imm = resolve_existing(self, &tab.right, cx);

        if let (Some((ls, lm)), Some((rs, rm))) = (left_imm.as_ref(), right_imm.as_ref()) {
            let (ls, lm) = (ls.clone(), lm.clone());
            let (rs, rm) = (rs.clone(), rm.clone());
            self.create_diff_tab_with_restore_meta(ls, lm, rs, rm, options, Some(meta), window, cx);
            return Ok(());
        }

        let pair_id = self.next_diff_pair_id;
        let mut pair = PendingNewDiffPair {
            left: left_imm.map(|(s, m)| PendingPairSide::Immediate(s, m)),
            right: right_imm.map(|(s, m)| PendingPairSide::Immediate(s, m)),
            options,
            left_req: None,
            right_req: None,
            restore_meta: Some(meta),
        };

        if pair.left.is_none() {
            let Some(lp) = tab.left.path.clone() else {
                if let Some(PendingPairSide::Immediate(ref rs, _)) = pair.right {
                    self.close_side_source_view_if_any(rs, cx);
                }
                return Err(LoadScheduleError::QueueFull);
            };
            let mode = if tab.left.read_only {
                ComparisonLoadMode::ReadOnlyDiskSnapshot
            } else {
                ComparisonLoadMode::EditableDocument
            };
            match self
                .diff_loader
                .schedule_load(lp, None, mode, DEFAULT_MAX_COMPARE_LOAD_BYTES)
            {
                Ok(req_id) => {
                    pair.left_req = Some(req_id);
                    self.pending_diff_loads.insert(
                        req_id,
                        PendingDiffLoadTarget::NewTabPair {
                            pair_id,
                            is_left: true,
                        },
                    );
                }
                Err(err) => {
                    if let Some(PendingPairSide::Immediate(ref rs, _)) = pair.right {
                        self.close_side_source_view_if_any(rs, cx);
                    }
                    return Err(err);
                }
            }
        }

        if pair.right.is_none() {
            let Some(rp) = tab.right.path.clone() else {
                if let Some(lreq) = pair.left_req.take() {
                    self.diff_loader.cancel_request(lreq);
                    self.pending_diff_loads.remove(&lreq);
                }
                if let Some(PendingPairSide::Immediate(ref ls, _)) = pair.left {
                    self.close_side_source_view_if_any(ls, cx);
                }
                return Err(LoadScheduleError::QueueFull);
            };
            let mode = if tab.right.read_only {
                ComparisonLoadMode::ReadOnlyDiskSnapshot
            } else {
                ComparisonLoadMode::EditableDocument
            };
            match self
                .diff_loader
                .schedule_load(rp, None, mode, DEFAULT_MAX_COMPARE_LOAD_BYTES)
            {
                Ok(req_id) => {
                    pair.right_req = Some(req_id);
                    self.pending_diff_loads.insert(
                        req_id,
                        PendingDiffLoadTarget::NewTabPair {
                            pair_id,
                            is_left: false,
                        },
                    );
                }
                Err(err) => {
                    if let Some(lreq) = pair.left_req.take() {
                        self.diff_loader.cancel_request(lreq);
                        self.pending_diff_loads.remove(&lreq);
                    }
                    if let Some(PendingPairSide::Immediate(ref ls, _)) = pair.left {
                        self.close_side_source_view_if_any(ls, cx);
                    }
                    return Err(err);
                }
            }
        }

        self.next_diff_pair_id = self.next_diff_pair_id.saturating_add(1);
        self.pending_diff_pairs.insert(pair_id, pair);
        self.ensure_diff_polling(window, cx);
        Ok(())
    }

    fn load_schedule_error_message(&self, err: LoadScheduleError) -> &'static str {
        match err {
            LoadScheduleError::QueueFull => self.t(
                "比較読み込みキューが満杯です。進行中の読み込み完了後に再試行してください",
                "Comparison load queue is full; please retry after current loads finish",
            ),
            LoadScheduleError::MemoryBudgetExceeded => self.t(
                "比較読み込みメモリ予算が不足しています。不要な比較タブを閉じて再試行してください",
                "Comparison load memory budget exceeded; close unused diff tabs and retry",
            ),
            LoadScheduleError::RequestIdExhausted => self.t(
                "比較読み込み要求 ID の上限に達しました。アプリを再起動してください",
                "Comparison load request ID limit reached; please restart the application",
            ),
            LoadScheduleError::Closed => self.t(
                "比較ローダーが終了しているため読み込みを開始できません",
                "Comparison loader is closed and cannot accept new loads",
            ),
        }
    }

    /// Protected side replacement (B-A3-01 / B-A3-04 / B-A3-R1-01 / B-A3-R1-04):
    /// Checks unsaved protection on the replaced side BEFORE starting async load, AND records
    /// a full `ReplaceSideSnapshot` to re-verify immediately before committing on completion.
    pub(super) fn replace_diff_side_with_file_protected(
        &mut self,
        diff_id: u64,
        side: DiffPaneSide,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.prompting {
            return;
        }
        // Phase 8-6-NAS-FREEZE: no I/O on a path under a known network mount.
        if super::network_guard::is_known_network_path(&path) {
            self.refuse_network_location(cx);
            return;
        }
        let closing_views: Vec<(ViewId, SharedString)> = self
            .diff_tabs
            .get(&diff_id)
            .and_then(|dt| {
                let v = dt.side_view(side)?;
                let lbl = match side {
                    DiffPaneSide::Left => dt.left_meta.label.clone(),
                    DiffPaneSide::Right => dt.right_meta.label.clone(),
                };
                Some(vec![(v, lbl)])
            })
            .unwrap_or_default();

        match self.check_views_close_protection(&closing_views, cx) {
            CloseProtectionCheck::SafeToProceed => {
                let _ =
                    self.schedule_diff_side_file_load(diff_id, side, path, None, false, window, cx);
            }
            CloseProtectionCheck::BlockedSaveInProgress => {
                self.report(AppError::SaveInProgress, cx);
            }
            CloseProtectionCheck::BlockedImeComposing => {
                self.notice = Some(
                    self.t(
                        "IME 未確定入力中のため比較対象を置換できません",
                        "Cannot replace comparison target while IME composition is active",
                    )
                    .into(),
                );
                cx.notify();
            }
            CloseProtectionCheck::BlockedInvalidState(msg) => {
                self.notice = Some(SharedString::from(msg));
                cx.notify();
            }
            CloseProtectionCheck::NeedsConfirmation(endangered) => {
                self.prompting = true;
                let answer = window.prompt(
                    PromptLevel::Warning,
                    self.t(
                        "置換対象ペインに未保存の変更があります",
                        "Target pane has unsaved changes",
                    ),
                    Some(self.t(
                        "置換すると現在の未保存変更が失われる可能性があります。",
                        "Replacing may discard current unsaved changes.",
                    )),
                    &[
                        self.t("キャンセル", "Cancel"),
                        self.t("通常タブへ引き継いで置換", "Keep in Editor Tab & Replace"),
                        self.t("破棄して置換", "Discard and Replace"),
                    ],
                    cx,
                );
                cx.spawn_in(window, async move |weak, cx| {
                    let response = answer.await.ok();
                    let _ = weak.update_in(cx, |shell, window, cx| {
                        shell.prompting = false;
                        match response {
                            Some(1) => {
                                if let Err(err) =
                                    shell.handoff_endangered_docs_to_normal_tabs(&endangered, cx)
                                {
                                    shell.report(err, cx);
                                    return;
                                }
                                let _ = shell.schedule_diff_side_file_load(
                                    diff_id, side, path, None, true, window, cx,
                                );
                            }
                            Some(2) => {
                                if let Err(msg) =
                                    shell.reverify_endangered_docs_unchanged(&endangered, cx)
                                {
                                    shell.notice = Some(SharedString::from(msg));
                                    cx.notify();
                                    return;
                                }
                                let approved = endangered.first().map(|d| (d.doc_id, d.revision));
                                let _ = shell.schedule_diff_side_file_load(
                                    diff_id, side, path, approved, false, window, cx,
                                );
                            }
                            _ => {
                                // Cancel: preserve existing target & unsaved edits untouched.
                                cx.notify();
                            }
                        }
                    });
                })
                .detach();
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn schedule_diff_side_file_load(
        &mut self,
        diff_id: u64,
        side: DiffPaneSide,
        path: PathBuf,
        explicit_discard_approved: Option<(DocumentId, Revision)>,
        handoff_completed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<u64, &'static str> {
        let original_view = {
            let Some(dt) = self.diff_tabs.get(&diff_id) else {
                return Err(self.t("比較タブが見つかりません", "Comparison tab not found"));
            };
            dt.side_view(side)
        };

        // Capture full pre-load snapshot (fail closed if view state cannot be read).
        let (original_doc, original_revision, original_dirty) = if let Some(v) = original_view {
            let app = &self.editor.read(cx).app;
            let Ok(entry) = app.view(v) else {
                let msg = self.t(
                    "対象ビューの状態を確認できないため置換を中止しました",
                    "Cannot verify target view state; replacement aborted",
                );
                self.notice = Some(SharedString::from(msg));
                cx.notify();
                return Err(msg);
            };
            let Ok(state) = app.view_state(v) else {
                let msg = self.t(
                    "文書状態を確認できないため置換を中止しました",
                    "Cannot verify document state; replacement aborted",
                );
                self.notice = Some(SharedString::from(msg));
                cx.notify();
                return Err(msg);
            };
            let Ok(snap) = app.snapshot(v) else {
                let msg = self.t(
                    "文書リビジョンを確認できないため置換を中止しました",
                    "Cannot verify document revision; replacement aborted",
                );
                self.notice = Some(SharedString::from(msg));
                cx.notify();
                return Err(msg);
            };
            (Some(entry.document), Some(snap.revision()), state.dirty)
        } else {
            (None, None, false)
        };

        let snapshot = ReplaceSideSnapshot {
            diff_id,
            side,
            original_view,
            original_doc,
            original_revision,
            original_dirty,
            explicit_discard_approved,
            handoff_completed,
        };

        // Schedule with ComparisonLoadManager FIRST before mutating active_load_request if rejected,
        // OR supersede previous active load first to free queue/budget cleanly.
        let prev_req = self
            .diff_tabs
            .get_mut(&diff_id)
            .and_then(|dt| dt.active_load_request.take());
        if let Some(prev) = prev_req {
            self.diff_loader.supersede_request(prev);
            self.pending_diff_loads.remove(&prev);
        }

        match self.diff_loader.schedule_load(
            path,
            None,
            ComparisonLoadMode::EditableDocument,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
        ) {
            Ok(req_id) => {
                if let Some(dt) = self.diff_tabs.get_mut(&diff_id) {
                    dt.active_load_request = Some(req_id);
                    dt.last_status = Some(SharedString::from(match self.language {
                        Language::Japanese => "新しい比較対象を読み込み中…",
                        Language::English => "Loading new comparison target…",
                    }));
                }
                self.pending_diff_loads
                    .insert(req_id, PendingDiffLoadTarget::ReplaceSide(snapshot));
                self.ensure_diff_polling(window, cx);
                cx.notify();
                Ok(req_id)
            }
            Err(err) => {
                let msg = self.load_schedule_error_message(err);
                if let Some(dt) = self.diff_tabs.get_mut(&diff_id) {
                    dt.last_error = Some(SharedString::from(msg));
                    dt.last_status = None;
                }
                self.notice = Some(SharedString::from(msg));
                cx.notify();
                Err(msg)
            }
        }
    }

    /// Re-verifies EVERY safety condition immediately before committing an async side replacement
    /// (B-A3-R1-01). Fails CLOSED on any view/doc/revision/IME/save/ownership drift so edits made
    /// during async loading can NEVER be silently discarded.
    pub(super) fn verify_replace_side_before_commit(
        &self,
        snap: &ReplaceSideSnapshot,
        request_id: u64,
        cx: &gpui::App,
    ) -> Result<(), &'static str> {
        let Some(dt) = self.diff_tabs.get(&snap.diff_id) else {
            return Err(self.t(
                "読み込み中に比較タブが閉じられたため置換を中止しました",
                "Comparison tab closed during load; replacement aborted",
            ));
        };
        if dt.active_load_request != Some(request_id) {
            return Err(self.t(
                "別の読み込み要求に置き換わったため置換を中止しました",
                "Superseded by another load request; replacement aborted",
            ));
        }
        if dt.side_view(snap.side) != snap.original_view {
            return Err(self.t(
                "読み込み中に比較対象ペインが変化したため置換を中止しました",
                "Target pane changed during load; replacement aborted",
            ));
        }

        let Some(orig_view) = snap.original_view else {
            return Ok(());
        };
        let app = &self.editor.read(cx).app;
        let Ok(entry) = app.view(orig_view) else {
            return Err(self.t(
                "対象ビューが存在しないため安全のため置換を中止しました",
                "Target view missing; replacement aborted for safety",
            ));
        };
        if Some(entry.document) != snap.original_doc {
            return Err(self.t(
                "対象文書が入れ替わったため置換を中止しました",
                "Target document changed during load; replacement aborted",
            ));
        }
        let Ok(state) = app.view_state(orig_view) else {
            return Err(self.t(
                "対象文書状態を確認できないため置換を中止しました",
                "Cannot verify target document state; replacement aborted",
            ));
        };
        if state.save == SaveStatus::InProgress {
            return Err(self.t(
                "読み込み中に保存処理が開始されたため置換を中止しました",
                "Save started during load; replacement aborted",
            ));
        }
        let Ok(ime) = app.ime_state(orig_view) else {
            return Err(self.t(
                "IME 状態を確認できないため置換を中止しました",
                "Cannot verify IME state; replacement aborted",
            ));
        };
        if ime.marked.is_some() {
            return Err(self.t(
                "読み込み中に IME 未確定入力が開始されたため置換を中止しました",
                "IME composition active; replacement aborted",
            ));
        }
        let Ok(cur_snap) = app.snapshot(orig_view) else {
            return Err(self.t(
                "対象文書リビジョンを確認できないため置換を中止しました",
                "Cannot verify document revision; replacement aborted",
            ));
        };
        let cur_rev = cur_snap.revision();
        if Some(cur_rev) != snap.original_revision || (!snap.original_dirty && state.dirty) {
            return Err(self.t(
                "読み込み中に文書が編集されたため置換を中止しました（現在の編集を保持しました）",
                "Document was edited during load; replacement aborted to preserve changes",
            ));
        }

        // Re-check live surviving views across ALL tabs (in case another shared tab closed
        // during load, making this view the LAST surviving view of a dirty document!).
        let label = match snap.side {
            DiffPaneSide::Left => dt.left_meta.label.clone(),
            DiffPaneSide::Right => dt.right_meta.label.clone(),
        };
        match self.check_views_close_protection(&[(orig_view, label)], cx) {
            CloseProtectionCheck::SafeToProceed => Ok(()),
            CloseProtectionCheck::BlockedSaveInProgress => Err(self.t(
                "保存処理中のため置換を中止しました",
                "Save in progress; replacement aborted",
            )),
            CloseProtectionCheck::BlockedImeComposing => Err(self.t(
                "IME 未確定入力中のため置換を中止しました",
                "IME composition active; replacement aborted",
            )),
            CloseProtectionCheck::BlockedInvalidState(msg) => Err(msg),
            CloseProtectionCheck::NeedsConfirmation(_) => {
                // Only proceed if the user EXPLICITLY approved discard for THIS exact
                // (DocumentId, Revision) before load started and did not choose handoff.
                if !snap.handoff_completed
                    && snap.explicit_discard_approved == Some((entry.document, cur_rev))
                {
                    Ok(())
                } else {
                    Err(self.t(
                        "未保存変更を保護するため置換を中止しました（再確認してください）",
                        "Replacement aborted to protect unsaved changes",
                    ))
                }
            }
        }
    }

    /// Materializes a `LeasedLoadedTarget` into `App` / `DiffSideSource` while holding its
    /// `LoadMemoryLease` across the ENTIRE `App::attach_opened` (Rope build) or `Arc<str>`
    /// conversion, releasing the lease only after formal registration succeeds or fails (B-A3-R3-01).
    fn materialize_loaded_target(
        &mut self,
        path: &std::path::Path,
        leased: LeasedLoadedTarget,
        cx: &mut Context<Self>,
    ) -> Result<(DiffSideSource, DiffSideMeta), String> {
        let LeasedLoadedTarget {
            target: loaded,
            lease: _attach_lease,
        } = leased;
        let lang = self.language;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file")
            .to_owned();
        match loaded {
            LoadedComparisonTarget::Document(doc) => {
                let attached = self.editor.update(cx, |editor, _| {
                    let doc_id = editor.app.attach_opened(doc)?;
                    let view = editor.app.add_view(doc_id, Mode::Text)?;
                    let info = editor.app.file_info(view)?;
                    let ro = editor.app.view_state(view)?.read_only;
                    Ok::<_, AppError>((view, info, ro))
                });
                let (view, info, ro) = attached.map_err(|e| format!("{e}"))?;
                Ok((
                    DiffSideSource::AppView {
                        view,
                        read_only: ro,
                    },
                    DiffSideMeta {
                        label: SharedString::from(name),
                        encoding: Some(info.encoding),
                        line_endings: Some(info.original_line_endings),
                    },
                ))
            }
            LoadedComparisonTarget::ReadOnlyDecoded(decoded) => {
                let enc = decoded.encoding;
                let eol = decoded.line_endings;
                let suffix = match lang {
                    Language::Japanese => "ディスク保存済み (読取専用)",
                    Language::English => "Saved on Disk (RO)",
                };
                Ok((
                    DiffSideSource::from_decoded(decoded),
                    DiffSideMeta {
                        label: SharedString::from(format!("{name} ({suffix})")),
                        encoding: Some(enc),
                        line_endings: Some(eol),
                    },
                ))
            }
        }
    }

    pub(super) fn update_diff_tab_label(&mut self, diff_id: u64) {
        if let Some(dt) = self.diff_tabs.get(&diff_id) {
            let label = SharedString::from(format!(
                "{}: {} ↔ {}",
                self.t("比較", "Diff"),
                dt.left_meta.label,
                dt.right_meta.label
            ));
            if let Some(tab) = self.tabs.iter_mut().find(|t| t.diff_tab == Some(diff_id)) {
                tab.label = label;
            }
        }
    }

    /// Cleanly tears down a comparison tab non-blockingly (`close_nonblocking()`),
    /// cancelling any pending load, freeing display index budget, and closing ONLY this
    /// comparison tab's own independent `ViewId`s (shared Documents survive if referenced elsewhere).
    pub(super) fn cleanup_diff_tab_on_remove(&mut self, diff_id: u64, cx: &mut Context<Self>) {
        if let Some(mut dt) = self.diff_tabs.remove(&diff_id) {
            if let Some(req_id) = dt.active_load_request.take() {
                self.diff_loader.cancel_request(req_id);
                self.pending_diff_loads.remove(&req_id);
            }
            let owned_views: Vec<ViewId> = dt.owned_views().into_iter().map(|(_, v)| v).collect();
            dt.clear_display_index();
            dt.session.close_nonblocking();
            for view in owned_views {
                self.editor.update(cx, |ed, _| ed.close_view(view));
            }
        }
    }

    pub(super) fn ensure_diff_polling(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.diff_poll_running {
            return;
        }
        let any_needed = self.diff_loader.is_busy()
            || self
                .diff_tabs
                .values()
                .any(|dt| dt.session.needs_background_polling());
        if !any_needed {
            return;
        }
        self.diff_poll_running = true;
        cx.spawn_in(window, async move |weak, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(20))
                    .await;
                let keep_going = weak
                    .update_in(cx, |shell, window, cx| shell.poll_all_diff_tabs(window, cx))
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    pub(super) fn poll_all_diff_tabs(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut any_changed = false;
        let mut recompare_ids = Vec::new();
        let lang = self.language;

        // 0. Poll bounded asynchronous comparison source loads (B-A3-04 / B-A3-R1-01 / B-A3-R1-03 / B-A3-R1-04).
        let completed_loads = self.diff_loader.poll_completed();
        for item in completed_loads {
            any_changed = true;
            let Some(target) = self.pending_diff_loads.remove(&item.request_id) else {
                // Any unreferenced `LeasedLoadedTarget` drops here immediately, freeing its budget.
                continue;
            };
            match target {
                PendingDiffLoadTarget::NewTabPair { pair_id, is_left } => match item.outcome {
                    LoadTerminalOutcome::Completed(leased) => {
                        let ready_pair =
                            if let Some(pair) = self.pending_diff_pairs.get_mut(&pair_id) {
                                let side_val = PendingPairSide::Loaded(item.path, leased);
                                if is_left {
                                    pair.left = Some(side_val);
                                    pair.left_req = None;
                                } else {
                                    pair.right = Some(side_val);
                                    pair.right_req = None;
                                }
                                pair.left.is_some() && pair.right.is_some()
                            } else {
                                // Pair already aborted: `leased` drops here immediately, releasing lease!
                                false
                            };
                        if ready_pair
                            && let Some(pair) = self.pending_diff_pairs.remove(&pair_id)
                            && let (Some(left_side), Some(right_side)) = (pair.left, pair.right)
                        {
                            let left_key = pair
                                .restore_meta
                                .as_ref()
                                .and_then(|m| m.left_doc_key.clone());
                            let right_key = pair
                                .restore_meta
                                .as_ref()
                                .and_then(|m| m.right_doc_key.clone());
                            let left_ro =
                                pair.restore_meta.as_ref().is_some_and(|m| m.left_read_only);
                            let right_ro = pair
                                .restore_meta
                                .as_ref()
                                .is_some_and(|m| m.right_read_only);
                            let restore_slot_on_err = pair.restore_meta.as_ref().map(|m| m.slot_id);
                            match self.materialize_pending_pair_side_for_restore(
                                left_side,
                                left_key.as_deref(),
                                left_ro,
                                cx,
                            ) {
                                Ok((ls, lm)) => {
                                    match self.materialize_pending_pair_side_for_restore(
                                        right_side,
                                        right_key.as_deref(),
                                        right_ro,
                                        cx,
                                    ) {
                                        Ok((rs, rm)) => {
                                            self.notice = None;
                                            self.create_diff_tab_with_restore_meta(
                                                ls,
                                                lm,
                                                rs,
                                                rm,
                                                pair.options,
                                                pair.restore_meta,
                                                window,
                                                cx,
                                            );
                                        }
                                        Err(err) => {
                                            self.close_side_source_view_if_any(&ls, cx);
                                            if let Some(sid) = restore_slot_on_err {
                                                self.remove_reserved_restore_slot(sid, cx);
                                            }
                                            self.notice = Some(SharedString::from(err));
                                        }
                                    }
                                }
                                Err(err) => {
                                    if let PendingPairSide::Immediate(ref rs, _) = right_side {
                                        self.close_side_source_view_if_any(rs, cx);
                                    }
                                    if let Some(sid) = restore_slot_on_err {
                                        self.remove_reserved_restore_slot(sid, cx);
                                    }
                                    self.notice = Some(SharedString::from(err));
                                }
                            }
                        }
                    }
                    LoadTerminalOutcome::Failed(err) => {
                        self.abort_pending_diff_pair(pair_id, Some(err.to_string()), cx);
                    }
                    LoadTerminalOutcome::WorkerPanicked => {
                        let msg = self
                            .t(
                                "比較対象の読み込みワーカーが異常終了しました",
                                "Comparison load worker panicked",
                            )
                            .to_owned();
                        self.abort_pending_diff_pair(pair_id, Some(msg), cx);
                    }
                    LoadTerminalOutcome::Cancelled
                    | LoadTerminalOutcome::Superseded
                    | LoadTerminalOutcome::SessionClosed => {
                        self.abort_pending_diff_pair(pair_id, None, cx);
                    }
                },
                PendingDiffLoadTarget::ConflictDiscardReload(pending) => {
                    self.complete_conflict_discard_reload(pending, item.outcome, window, cx);
                }
                PendingDiffLoadTarget::ReplaceSide(snap) => {
                    let diff_id = snap.diff_id;
                    let side = snap.side;
                    match item.outcome {
                        LoadTerminalOutcome::Completed(leased) => {
                            // B-A3-R1-01: Re-verify EVERY safety condition BEFORE materializing
                            // or closing the old view!
                            if let Err(msg) =
                                self.verify_replace_side_before_commit(&snap, item.request_id, cx)
                            {
                                // `leased` drops here immediately, releasing its LoadMemoryLease,
                                // while the existing comparison side & unsaved edits stay intact!
                                if let Some(dt) = self.diff_tabs.get_mut(&diff_id) {
                                    if dt.active_load_request == Some(item.request_id) {
                                        dt.active_load_request = None;
                                    }
                                    dt.last_error = Some(SharedString::from(msg));
                                    dt.last_status = None;
                                }
                                self.notice = Some(SharedString::from(msg));
                                continue;
                            }
                            if let Some(dt) = self.diff_tabs.get_mut(&diff_id) {
                                dt.active_load_request = None;
                            }
                            match self.materialize_loaded_target(&item.path, leased, cx) {
                                Ok((new_src, new_meta)) => {
                                    let old_view =
                                        if let Some(dt) = self.diff_tabs.get_mut(&diff_id) {
                                            let DiffTopology::TwoWay { left, right } =
                                                dt.session.topology().clone();
                                            let (old_src, next_left, next_right) = match side {
                                                DiffPaneSide::Left => {
                                                    dt.left_meta = new_meta;
                                                    (left, new_src, right)
                                                }
                                                DiffPaneSide::Right => {
                                                    dt.right_meta = new_meta;
                                                    (right, left, new_src)
                                                }
                                            };
                                            dt.clear_display_index();
                                            dt.session.set_sides(next_left, next_right);
                                            dt.nav.invalidate();
                                            dt.confirm_all_merge = None;
                                            dt.last_error = None;
                                            let app = &self.editor.read(cx).app;
                                            let _ = dt.session.schedule_compare(app);
                                            if let DiffSideSource::AppView { view, .. } = old_src {
                                                Some(view)
                                            } else {
                                                None
                                            }
                                        } else {
                                            self.close_side_source_view_if_any(&new_src, cx);
                                            None
                                        };
                                    if let Some(v) = old_view {
                                        self.editor.update(cx, |ed, _| ed.close_view(v));
                                    }
                                    self.update_diff_tab_label(diff_id);
                                    self.sync_diff_direct_edit_target(diff_id, window, cx);
                                }
                                Err(msg) => {
                                    // Keep existing target intact on failure (B-A3-04).
                                    if let Some(dt) = self.diff_tabs.get_mut(&diff_id) {
                                        dt.last_error = Some(SharedString::from(msg));
                                        dt.last_status = None;
                                    }
                                }
                            }
                        }
                        LoadTerminalOutcome::Failed(err) => {
                            if let Some(dt) = self.diff_tabs.get_mut(&diff_id)
                                && dt.active_load_request == Some(item.request_id)
                            {
                                dt.active_load_request = None;
                                dt.last_error = Some(SharedString::from(err.to_string()));
                                dt.last_status = None;
                            }
                        }
                        LoadTerminalOutcome::WorkerPanicked => {
                            if let Some(dt) = self.diff_tabs.get_mut(&diff_id)
                                && dt.active_load_request == Some(item.request_id)
                            {
                                dt.active_load_request = None;
                                dt.last_error = Some(SharedString::from(match lang {
                                    Language::Japanese => {
                                        "比較対象の読み込みワーカーが異常終了しました"
                                    }
                                    Language::English => "Comparison load worker panicked",
                                }));
                                dt.last_status = None;
                            }
                        }
                        LoadTerminalOutcome::Cancelled
                        | LoadTerminalOutcome::Superseded
                        | LoadTerminalOutcome::SessionClosed => {
                            if let Some(dt) = self.diff_tabs.get_mut(&diff_id)
                                && dt.active_load_request == Some(item.request_id)
                            {
                                dt.active_load_request = None;
                                dt.last_status = None;
                            }
                        }
                    }
                }
            }
        }

        let ids: Vec<u64> = self.diff_tabs.keys().copied().collect();
        for id in ids {
            // 1. Poll comparison results.
            let poll_res = {
                let app = &self.editor.read(cx).app;
                self.diff_tabs
                    .get_mut(&id)
                    .map(|dt| dt.session.poll_results(app))
            };
            if let Some(res) = poll_res {
                match res {
                    Ok(true) => {
                        if let Some(dt) = self.diff_tabs.get_mut(&id) {
                            dt.rebuild_visual_rows_from_latest();
                            dt.last_error = None;
                            dt.last_status = None;
                            if let Ok((l, r)) =
                                dt.session.side_identities(&self.editor.read(cx).app)
                            {
                                dt.last_observed_revs = (l.revision, r.revision);
                            }
                        }
                        any_changed = true;
                    }
                    Ok(false) => {}
                    Err(DiffSessionError::WorkerPanicked { generation }) => {
                        if let Some(dt) = self.diff_tabs.get_mut(&id) {
                            dt.last_error = Some(SharedString::from(format!(
                                "{} (gen {generation})",
                                match lang {
                                    Language::Japanese => "比較ワーカーが異常終了しました",
                                    Language::English => "Comparison worker panicked",
                                }
                            )));
                        }
                        any_changed = true;
                    }
                    Err(err) => {
                        if let Some(dt) = self.diff_tabs.get_mut(&id) {
                            dt.last_error = Some(SharedString::from(err.to_string()));
                        }
                        any_changed = true;
                    }
                }
            }

            // 2. Poll asynchronous merge preparation & apply with full 12-point pre-apply check.
            let has_merge = self
                .diff_tabs
                .get(&id)
                .is_some_and(|dt| dt.session.has_pending_merge_prepare());
            if has_merge {
                let merge_outcome = self.editor.update(cx, |ed, _| {
                    self.diff_tabs
                        .get_mut(&id)
                        .and_then(|dt| dt.session.poll_prepared_merge(&mut ed.app))
                });
                if let Some(outcome) = merge_outcome {
                    any_changed = true;
                    match outcome {
                        Ok(()) => {
                            if let Some(dt) = self.diff_tabs.get_mut(&id) {
                                dt.nav.invalidate();
                                dt.last_error = None;
                                dt.last_status = Some(SharedString::from(match lang {
                                    Language::Japanese => {
                                        "マージを反映しました（Undo 可・未保存）。再比較中…"
                                    }
                                    Language::English => {
                                        "Merge applied (undoable, unsaved). Re-comparing…"
                                    }
                                }));
                            }
                            recompare_ids.push(id);
                            // Also notify all other diff tabs sharing the mutated Document (§6.3).
                            self.notify_diff_tabs_on_editor_change(window, cx);
                        }
                        Err(DiffSessionError::UnrepresentableInTarget(err)) => {
                            if let Some(dt) = self.diff_tabs.get_mut(&id) {
                                dt.last_error = Some(SharedString::from(match lang {
                                    Language::Japanese => format!(
                                        "マージ先の文字コードで表現できない文字が含まれるためマージを拒否しました（{err}）。必要に応じて既存の文字コード変更操作を実行してください（マージ自体は文字コードを変更しません）"
                                    ),
                                    Language::English => format!(
                                        "Merge rejected: unrepresentable character for target encoding ({err}). Use the explicit encoding-change action first (merge never silently changes encoding)"
                                    ),
                                }));
                            }
                        }
                        Err(err) => {
                            if let Some(dt) = self.diff_tabs.get_mut(&id) {
                                dt.last_error = Some(SharedString::from(format!(
                                    "{}: {err}",
                                    match lang {
                                        Language::Japanese => "マージを安全に拒否しました",
                                        Language::English => "Merge safely rejected",
                                    }
                                )));
                            }
                        }
                    }
                }
            }
        }

        for id in recompare_ids {
            self.trigger_diff_recompare(id, window, cx);
        }

        let still_needed = self.diff_loader.is_busy()
            || self
                .diff_tabs
                .values()
                .any(|dt| dt.session.needs_background_polling());
        if !still_needed {
            self.diff_poll_running = false;
        }
        if any_changed {
            cx.notify();
        }
        still_needed
    }

    fn materialize_pending_pair_side_for_restore(
        &mut self,
        side: PendingPairSide,
        doc_key: Option<&str>,
        force_read_only: bool,
        cx: &mut Context<Self>,
    ) -> Result<(DiffSideSource, DiffSideMeta), String> {
        match side {
            PendingPairSide::Immediate(src, meta) => Ok((src, meta)),
            PendingPairSide::Loaded(path, leased) => {
                // If another tab already restored the exact same editable Document (`doc_key`),
                // share that Document with an independent ViewId (never merge purely by path,
                // and NEVER merge a read-only disk snapshot into an editable Document — B-A4-02).
                if !force_read_only
                    && let Some(key) = doc_key
                    && let Some(&existing_doc) = self.phase7.restored_doc_map.get(key)
                    && matches!(leased.target, LoadedComparisonTarget::Document(_))
                {
                    let attached = self.editor.update(cx, |editor, _| {
                        let view = editor.app.add_view(existing_doc, Mode::Text)?;
                        let info = editor.app.file_info(view)?;
                        let ro = editor.app.view_state(view)?.read_only;
                        Ok::<_, AppError>((view, info, ro))
                    });
                    if let Ok((view, info, ro)) = attached {
                        drop(leased); // Explicitly release load memory lease immediately.
                        let name = path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("file")
                            .to_owned();
                        return Ok((
                            DiffSideSource::AppView {
                                view,
                                read_only: ro,
                            },
                            DiffSideMeta {
                                label: SharedString::from(name),
                                encoding: Some(info.encoding),
                                line_endings: Some(info.original_line_endings),
                            },
                        ));
                    }
                }
                let (src, meta) = self.materialize_loaded_target(&path, leased, cx)?;
                if !force_read_only
                    && let Some(key) = doc_key
                    && let DiffSideSource::AppView { view, .. } = &src
                    && let Ok(st) = self.editor.read(cx).app.view_state(*view)
                {
                    self.phase7
                        .restored_doc_map
                        .insert(key.to_owned(), st.document);
                    self.phase7.doc_ids.insert(st.document, key.to_owned());
                }
                Ok((src, meta))
            }
        }
    }

    pub(super) fn remove_reserved_restore_slot(&mut self, slot_id: u64, cx: &mut Context<Self>) {
        if let Some(pos) = self
            .tabs
            .iter()
            .position(|t| t.restore_slot_id == Some(slot_id))
        {
            if self.tabs.len() > 1 {
                let removed = self.tabs.remove(pos);
                self.editor.update(cx, |ed, _| ed.close_view(removed.view));
                // Phase 8-8-4 A-1 (8-8-3 IA-03): keep `active` on the same tab when a tab to
                // its left goes, and when the shown tab itself goes, switch the editor to the
                // tab that takes its place on the next render (this path has no `Window`).
                // Previously the editor kept the closed view and showed an empty body until
                // the user clicked a tab.
                if pos < self.active {
                    self.active -= 1;
                } else if pos == self.active {
                    self.active = self.active.min(self.tabs.len() - 1);
                    self.reactivate_after_slot_removal = true;
                }
                cx.notify();
            } else {
                // The last tab stays as an ordinary empty tab: it is no longer a placeholder.
                // Its name goes too: an empty tab with the name of a file looks like that file,
                // emptied (Phase 9-5).
                self.tabs[pos].label = SharedString::from(self.t("無題", "Untitled"));
                self.tabs[pos].restore_slot_id = None;
                self.tabs[pos].pending_session_path = None;
                let view = self.tabs[pos].view;
                self.editor.update(cx, |ed, _| {
                    let _ = ed.app.set_view_read_only(view, false);
                });
            }
        }
    }

    fn abort_pending_diff_pair(
        &mut self,
        pair_id: u64,
        err: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(pair) = self.pending_diff_pairs.remove(&pair_id) {
            if let Some(r) = pair.left_req {
                self.diff_loader.cancel_request(r);
                self.pending_diff_loads.remove(&r);
            }
            if let Some(r) = pair.right_req {
                self.diff_loader.cancel_request(r);
                self.pending_diff_loads.remove(&r);
            }
            if let Some(PendingPairSide::Immediate(ref src, _)) = pair.left {
                self.close_side_source_view_if_any(src, cx);
            }
            if let Some(PendingPairSide::Immediate(ref src, _)) = pair.right {
                self.close_side_source_view_if_any(src, cx);
            }
            if let Some(meta) = pair.restore_meta {
                self.remove_reserved_restore_slot(meta.slot_id, cx);
            }
            // Any `PendingPairSide::Loaded(_, leased)` drops here immediately, releasing its lease!
        }
        if let Some(msg) = err {
            self.notice = Some(SharedString::from(msg));
        }
    }

    /// Called from `Shell`'s `_observe_editor` when any `Document` or IME state changes:
    /// marks ALL affected comparison tabs stale immediately, records `pending_recompare_after_ime`
    /// if IME is currently active, and guarantees re-comparison once IME finishes (A-3-R1 §6.2/6.3).
    pub(super) fn notify_diff_tabs_on_editor_change(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.diff_tabs.is_empty() {
            return;
        }
        self.reveal_comparison_caret(cx);
        let composing = self.any_ime_composing(cx);
        let app = &self.editor.read(cx).app;
        let mut changed_ids = Vec::new();
        let mut immediate_recompare_ids = Vec::new();

        for (&id, dt) in &mut self.diff_tabs {
            let mut rev_changed = false;
            if let Ok((l, r)) = dt.session.side_identities(app) {
                let revs = (l.revision, r.revision);
                if revs != dt.last_observed_revs {
                    dt.last_observed_revs = revs;
                    dt.nav.invalidate();
                    dt.confirm_all_merge = None;
                    rev_changed = true;
                }
            }
            if rev_changed {
                dt.edit_recompare_task = None;
                if composing {
                    dt.pending_recompare_after_ime = true;
                } else {
                    dt.pending_recompare_after_ime = false;
                    dt.edit_recompare_seq = dt.edit_recompare_seq.wrapping_add(1);
                    changed_ids.push((id, dt.edit_recompare_seq));
                }
            } else if !composing && dt.pending_recompare_after_ime {
                // IME just committed/cancelled after a deferred edit -> re-compare immediately!
                dt.pending_recompare_after_ime = false;
                immediate_recompare_ids.push(id);
            }
        }

        for id in immediate_recompare_ids {
            self.trigger_diff_recompare(id, window, cx);
        }

        for (diff_id, seq) in changed_ids {
            let task = cx.spawn_in(window, async move |weak, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                let _ = weak.update_in(cx, |shell, window, cx| {
                    if shell.any_ime_composing(cx) {
                        // IME started during debounce -> defer until IME finishes (§6.2).
                        if let Some(dt) = shell.diff_tabs.get_mut(&diff_id) {
                            dt.pending_recompare_after_ime = true;
                        }
                        return;
                    }
                    let should = shell
                        .diff_tabs
                        .get(&diff_id)
                        .is_some_and(|dt| dt.edit_recompare_seq == seq);
                    if should {
                        shell.trigger_diff_recompare(diff_id, window, cx);
                    }
                });
            });
            if let Some(dt) = self.diff_tabs.get_mut(&diff_id) {
                dt.edit_recompare_task = Some(task);
            }
        }
    }

    fn reveal_comparison_caret(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.active_diff_tab_id() else {
            return;
        };
        let Some(tab) = self.diff_tabs.get_mut(&id) else {
            return;
        };
        if tab.direct_edit_open {
            return;
        }
        let side = tab.active_pane;
        let Some(view) = tab.side_view(side) else {
            return;
        };
        let Some((caret_view, line)) = self
            .editor
            .update(cx, |editor, _| editor.take_caret_reveal())
        else {
            return;
        };
        if view != caret_view {
            return;
        }
        let app = &self.editor.read(cx).app;
        let row = if tab.session.is_result_stale(app) {
            line.0
        } else {
            tab.session
                .latest_result()
                .and_then(|diff| tab.visual_index.doc_line_to_visual_row(diff, side, line))
                .unwrap_or(line.0)
        };
        let top = tab.scroll.top_row_for(side);
        // Preserve the other pane's position with synchronized scrolling off.
        let delta = if row < top {
            -((top - row) as isize)
        } else if row >= top.saturating_add(20) {
            (row - top - 19) as isize
        } else {
            0
        };
        if delta != 0 {
            let total = tab.visual_index.total_rows().max(row.saturating_add(1));
            tab.scroll.scroll_vertical(side, delta, total);
        }
    }

    pub(super) fn trigger_diff_recompare(
        &mut self,
        diff_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.any_ime_composing(cx) {
            if let Some(dt) = self.diff_tabs.get_mut(&diff_id) {
                dt.pending_recompare_after_ime = true;
            }
            self.notice = Some(
                self.t(
                    "IME 変換確定後に自動で再比較を実行します",
                    "Will re-compare automatically once IME composition finishes",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        let res = {
            let app = &self.editor.read(cx).app;
            self.diff_tabs.get_mut(&diff_id).map(|dt| {
                dt.pending_recompare_after_ime = false;
                dt.nav.invalidate();
                dt.confirm_all_merge = None;
                dt.last_error = None;
                dt.last_status = Some(SharedString::from(match self.language {
                    Language::Japanese => "比較中…",
                    Language::English => "Comparing…",
                }));
                dt.session.schedule_compare(app)
            })
        };
        if let Some(Err(err)) = res
            && let Some(dt) = self.diff_tabs.get_mut(&diff_id)
        {
            dt.last_error = Some(SharedString::from(err.to_string()));
        }
        self.ensure_diff_polling(window, cx);
        cx.notify();
    }

    pub(super) fn cancel_active_diff(&mut self, cx: &mut Context<Self>) {
        let cancelled_msg = self.t("比較を中断しました", "Comparison cancelled");
        if let Some(id) = self.active_diff_tab_id()
            && let Some(dt) = self.diff_tabs.get_mut(&id)
        {
            if let Some(req) = dt.active_load_request.take() {
                self.diff_loader.cancel_request(req);
                self.pending_diff_loads.remove(&req);
            }
            if dt.confirm_all_merge.is_some() {
                dt.confirm_all_merge = None;
            } else if dt.show_options_popover {
                dt.show_options_popover = false;
            } else if dt.session.is_running() || dt.session.has_pending_merge_prepare() {
                dt.session.cancel_current();
                dt.last_status = Some(SharedString::from(cancelled_msg));
            }
            cx.notify();
        }
    }

    pub(super) fn swap_active_diff_sides(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.active_diff_tab_id() else {
            return;
        };
        if let Some(dt) = self.diff_tabs.get_mut(&id) {
            if let Some(req) = dt.active_load_request.take() {
                self.diff_loader.supersede_request(req);
                self.pending_diff_loads.remove(&req);
            }
            dt.clear_display_index();
            dt.session.swap_sides();
            std::mem::swap(&mut dt.left_meta, &mut dt.right_meta);
            dt.swapped = !dt.swapped;
            dt.nav.invalidate();
            dt.confirm_all_merge = None;
        }
        self.update_diff_tab_label(id);
        self.sync_diff_direct_edit_target(id, window, cx);
        self.focus_drawn_surface(window, cx);
        self.trigger_diff_recompare(id, window, cx);
    }

    pub(super) fn toggle_active_diff_option(
        &mut self,
        toggle: DiffOptionToggle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.active_diff_tab_id() else {
            return;
        };
        if let Some(dt) = self.diff_tabs.get_mut(&id) {
            let next = apply_option_toggle(dt.session.options(), toggle);
            dt.clear_display_index();
            dt.session.set_options(next);
            dt.nav.invalidate();
            dt.confirm_all_merge = None;
        }
        self.trigger_diff_recompare(id, window, cx);
    }

    pub(super) fn navigate_active_diff(&mut self, action: DiffNavAction, cx: &mut Context<Self>) {
        let Some(id) = self.active_diff_tab_id() else {
            return;
        };
        let stale_msg = self.t(
            "結果が古いため再比較してください",
            "Diff result is stale; please re-compare",
        );
        let app = &self.editor.read(cx).app;
        if let Some(dt) = self.diff_tabs.get_mut(&id) {
            if dt.session.is_result_stale(app) {
                dt.nav.invalidate();
                dt.last_status = Some(SharedString::from(stale_msg));
                cx.notify();
                return;
            }
            let target_hunk_id = if let Some(diff) = dt.session.latest_result().cloned() {
                let idx = match action {
                    DiffNavAction::First => dt.nav.first(&diff),
                    DiffNavAction::Prev => dt.nav.prev(&diff),
                    DiffNavAction::Next => dt.nav.next(&diff),
                    DiffNavAction::Last => dt.nav.last(&diff),
                    DiffNavAction::JumpIndex(i) => dt.nav.jump_to_index(&diff, i),
                };
                idx.and_then(|i| diff.hunks.get(i)).map(|h| h.id)
            } else {
                None
            };
            if let Some(hunk_id) = target_hunk_id
                && let Some(vrow) = dt.hunk_visual_row(hunk_id)
            {
                let top = vrow.saturating_sub(2);
                dt.scroll
                    .jump_to_visual_row(top, dt.visual_index.total_rows());
            }
            cx.notify();
        }
    }

    pub(super) fn request_active_diff_merge(
        &mut self,
        direction: MergeDirection,
        selection: MergeSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.active_diff_tab_id() else {
            return;
        };
        if self.any_ime_composing(cx) {
            self.notice = Some(
                self.t(
                    "IME 未確定入力中はマージできません",
                    "Cannot merge while IME composition is active",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        let lang = self.language;
        let check = {
            let app = &self.editor.read(cx).app;
            self.diff_tabs
                .get(&id)
                .map(|dt| dt.can_gui_merge(direction, app, lang))
        };
        match check {
            Some(Ok(())) => {}
            Some(Err(reason)) => {
                if let Some(dt) = self.diff_tabs.get_mut(&id) {
                    dt.last_error = Some(SharedString::from(reason));
                }
                cx.notify();
                return;
            }
            None => return,
        }

        let sched = {
            let app = &self.editor.read(cx).app;
            self.diff_tabs
                .get_mut(&id)
                .map(|dt| dt.session.schedule_merge_prepare(app, direction, selection))
        };
        let prep_msg = self.t("マージ準備中…", "Preparing merge…");
        if let Some(Err(err)) = sched
            && let Some(dt) = self.diff_tabs.get_mut(&id)
        {
            dt.last_error = Some(SharedString::from(err.to_string()));
        } else if let Some(dt) = self.diff_tabs.get_mut(&id) {
            dt.confirm_all_merge = None;
            dt.last_status = Some(SharedString::from(prep_msg));
        }
        self.ensure_diff_polling(window, cx);
        cx.notify();
    }

    pub(super) fn request_current_hunk_merge(
        &mut self,
        direction: MergeDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.active_diff_tab_id() else {
            return;
        };
        let hunk_id = self.diff_tabs.get(&id).and_then(|dt| {
            let diff = dt.session.latest_result()?;
            dt.nav.current_hunk(diff).map(|h| h.id)
        });
        let Some(hunk_id) = hunk_id else {
            return;
        };
        self.request_active_diff_merge(direction, MergeSelection::SingleHunk(hunk_id), window, cx);
    }

    pub(super) fn request_selected_hunks_merge(
        &mut self,
        direction: MergeDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.active_diff_tab_id() else {
            return;
        };
        let ids: Vec<usize> = self
            .diff_tabs
            .get(&id)
            .map(|dt| dt.nav.selected_hunk_ids.iter().copied().collect())
            .unwrap_or_default();
        if ids.is_empty() {
            return;
        }
        self.request_active_diff_merge(direction, MergeSelection::MultipleHunks(ids), window, cx);
    }

    pub(super) fn input_diff_pane_mouse_down(
        &mut self,
        id: u64,
        side: DiffPaneSide,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.diff_tabs.get(&id) else {
            return;
        };
        let Some(view) = tab.side_view(side) else {
            return;
        };
        if tab.side_read_only(side, &self.editor.read(cx).app) {
            return;
        }
        let did_focus = self.editor.update(cx, |editor, cx| {
            if editor.view != view && editor.switch_view(view, window, cx).is_err() {
                return false;
            }
            editor.take_comparison_frame();
            editor.mouse_down(event, window, cx);
            true
        });
        if did_focus && let Some(tab) = self.diff_tabs.get_mut(&id) {
            tab.active_pane = side;
            tab.direct_edit_open = false;
            cx.notify();
        }
    }

    pub(super) fn select_diff_pane_and_line(
        &mut self,
        diff_id: u64,
        side: DiffPaneSide,
        doc_line: Option<LineIndex>,
        open_editor: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (target_view, ro) = {
            let app = &self.editor.read(cx).app;
            let Some(dt) = self.diff_tabs.get_mut(&diff_id) else {
                return;
            };
            dt.active_pane = side;
            let ro = dt.side_read_only(side, app);
            if ro {
                // Selecting a read-only pane MUST close direct-edit to prevent editing
                // the opposite editable document by mistake (A-3-R1 §6.1).
                dt.direct_edit_open = false;
            } else if open_editor {
                dt.direct_edit_open = true;
            }
            (dt.side_view(side), ro)
        };
        if let Some(view) = target_view
            && !ro
        {
            self.editor.update(cx, |ed, cx| {
                let _ = ed.switch_view(view, window, cx);
                if let Some(line) = doc_line {
                    let _ = ed.app.dispatch(
                        view,
                        crate::CommandId::GotoLine,
                        crate::CommandArgs::Line(line.0 + 1),
                    );
                }
                if open_editor {
                    ed.focus.focus(window);
                }
            });
        }
        if self.active_diff_tab_id() == Some(diff_id) {
            self.focus_drawn_surface(window, cx);
        }
        cx.notify();
    }
}

enum PreparedCompareChoice {
    Immediate(DiffSideSource, DiffSideMeta),
    AsyncLoad(PathBuf, Option<Encoding>, ComparisonLoadMode),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiffNavAction {
    First,
    Prev,
    Next,
    Last,
    JumpIndex(usize),
}

// ---------------------------------------------------------------------------
// GPUI Rendering: Viewport-Focused O(visible_rows) Rendering
// ---------------------------------------------------------------------------

pub(super) struct DiffPalette {
    pub(super) added_bg: Hsla,
    pub(super) removed_bg: Hsla,
    pub(super) modified_bg: Hsla,
    pub(super) padding_bg: Hsla,
    pub(super) intra_added_bg: Hsla,
    pub(super) intra_removed_bg: Hsla,
    pub(super) active_hunk_border: Hsla,
    pub(super) added_fg: Hsla,
    pub(super) removed_fg: Hsla,
    pub(super) modified_fg: Hsla,
    pub(super) warning_bg: Hsla,
    pub(super) error_bg: Hsla,
}

impl DiffPalette {
    pub(super) fn from_tokens(tokens: super::theme::ThemeTokens) -> Self {
        Self {
            added_bg: tokens.diff_added_bg,
            removed_bg: tokens.diff_removed_bg,
            modified_bg: tokens.diff_modified_bg,
            padding_bg: tokens.diff_padding_bg,
            intra_added_bg: tokens.diff_intra_added_bg,
            intra_removed_bg: tokens.diff_intra_removed_bg,
            active_hunk_border: tokens.diff_active_border,
            added_fg: tokens.diff_added_fg,
            removed_fg: tokens.diff_removed_fg,
            modified_fg: tokens.diff_modified_fg,
            warning_bg: tokens.warning_bg,
            error_bg: tokens.error_bg,
        }
    }
}

/// Test hook: the exact palette values consumed by the comparison renderer.
#[cfg(feature = "gui-test")]
pub(super) fn diff_palette_probe(
    tokens: super::theme::ThemeTokens,
) -> (gpui::Hsla, gpui::Hsla, gpui::Hsla, gpui::Hsla, gpui::Hsla) {
    let p = DiffPalette::from_tokens(tokens);
    (
        p.added_bg,
        p.removed_bg,
        p.modified_bg,
        p.active_hunk_border,
        p.warning_bg,
    )
}

impl Shell {
    pub(super) fn render_diff_tab_view(
        &mut self,
        colors: Palette,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Stateful<gpui::Div>> {
        let diff_id = self.active_diff_tab_id()?;
        if self.large_diff_tabs.contains_key(&diff_id) {
            return self.render_large_diff_panel(diff_id, colors, cx);
        }
        let dp = DiffPalette::from_tokens(colors.tokens);
        let lang = self.language;
        let t = |ja: &'static str, en: &'static str| match lang {
            Language::Japanese => ja,
            Language::English => en,
        };

        let app_ref = &self.editor.read(cx).app;
        let dt = self.diff_tabs.get(&diff_id)?;

        let is_running = dt.session.is_running();
        let is_waiting_permit =
            dt.session.is_waiting_for_permit() || dt.session.is_merge_waiting_for_permit();
        let is_stale = dt.session.is_result_stale(app_ref);
        let display_budget_exceeded = dt.display_budget_exceeded;
        let options = dt.session.options();
        let split_ratio = dt.split_ratio.clamp(0.20, 0.80);
        let sync_on = dt.scroll.sync_scroll;
        let active_pane = dt.active_pane;
        let direct_edit_open = dt.direct_edit_open && !dt.side_read_only(active_pane, app_ref);
        let show_options = dt.show_options_popover;
        let confirm_all = dt.confirm_all_merge;
        let selected_count = dt.nav.selected_hunk_ids.len();

        let (hunk_count, cur_hunk_display, active_hunk_id, completeness, equivalence) =
            if let Some(diff) = dt.session.latest_result() {
                let hc = diff.hunks.len();
                let cur = dt.nav.current_index.map_or(0, |i| i + 1);
                let ahid = if !is_stale && !display_budget_exceeded {
                    dt.nav.current_hunk(diff).map(|h| h.id)
                } else {
                    None
                };
                (
                    hc,
                    cur,
                    ahid,
                    Some(diff.meta.completeness.clone()),
                    Some(diff.meta.equivalence),
                )
            } else {
                (0, 0, None, None, None)
            };

        let l2r_ok = dt.can_gui_merge(MergeDirection::LeftToRight, app_ref, lang);
        let r2l_ok = dt.can_gui_merge(MergeDirection::RightToLeft, app_ref, lang);

        let DiffTopology::TwoWay {
            left: left_src,
            right: right_src,
        } = dt.session.topology();
        let left_dirty = match left_src {
            DiffSideSource::AppView { view, .. } => {
                app_ref.view_state(*view).is_ok_and(|s| s.dirty)
            }
            _ => false,
        };
        let right_dirty = match right_src {
            DiffSideSource::AppView { view, .. } => {
                app_ref.view_state(*view).is_ok_and(|s| s.dirty)
            }
            _ => false,
        };
        let left_ro = dt.side_read_only(DiffPaneSide::Left, app_ref);
        let right_ro = dt.side_read_only(DiffPaneSide::Right, app_ref);

        // On-demand O(visible_rows * log(hunks)) rendering from CompressedVisualIndex (B-A3-03).
        let total_rows = dt.visual_index.total_rows();
        let page_rows = 38usize;
        let left_top = dt.scroll.top_row_for(DiffPaneSide::Left);
        let right_top = dt.scroll.top_row_for(DiffPaneSide::Right);
        let left_h_col = dt.scroll.left_h_col;
        let right_h_col = dt.scroll.right_h_col;
        let font_family = self.font_family();
        let font_size = self.font_size;
        let row_h = font_size * 1.65;
        let latest_diff = dt.session.latest_result();

        let build_pane_rows = |side: DiffPaneSide, top: usize, h_col: usize| -> gpui::Div {
            let mut col = div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .overflow_hidden()
                .font_family(font_family)
                .text_size(px(font_size));
            if let Some(view) = dt.side_view(side)
                && !dt.side_read_only(side, app_ref)
                && let Ok(snapshot) = app_ref.visible_snapshot(view)
            {
                let aligned = !is_stale
                    && !display_budget_exceeded
                    && total_rows > 0
                    && app_ref
                        .ime_state(view)
                        .is_ok_and(|ime| ime.marked.is_none());
                let rows = (top..top.saturating_add(page_rows))
                    .map(|index| {
                        let aligned_row = if aligned {
                            latest_diff.and_then(|diff| dt.visual_index.row_at(diff, index))
                        } else {
                            None
                        };
                        let (line, background, intra_background, spans) = match aligned_row {
                            Some(row) => {
                                let (line, spans) = match side {
                                    DiffPaneSide::Left => (row.left_line, row.left_intraline),
                                    DiffPaneSide::Right => (row.right_line, row.right_intraline),
                                };
                                let background = match (line, row.kind) {
                                    (None, _) => dp.padding_bg,
                                    (_, DiffLineKind::Added) => dp.added_bg,
                                    (_, DiffLineKind::Removed) => dp.removed_bg,
                                    (_, DiffLineKind::Modified) => dp.modified_bg,
                                    (_, DiffLineKind::Equal) => colors.paper,
                                };
                                let intra = match side {
                                    DiffPaneSide::Left => dp.intra_removed_bg,
                                    DiffPaneSide::Right => dp.intra_added_bg,
                                };
                                (line, background, intra, spans)
                            }
                            None => (
                                (!aligned && index < snapshot.line_count())
                                    .then_some(LineIndex(index)),
                                colors.paper,
                                colors.paper,
                                &[][..],
                            ),
                        };
                        let intraline = line
                            .and_then(|line| snapshot.line_range(line, false).ok())
                            .map_or_else(Vec::new, |body| {
                                spans
                                    .iter()
                                    .filter_map(|span| {
                                        if span.kind != IntralineKind::Changed {
                                            return None;
                                        }
                                        let start =
                                            BytePos(body.start.0.checked_add(span.range.start)?);
                                        let end =
                                            BytePos(body.start.0.checked_add(span.range.end)?);
                                        (end <= body.end).then_some(start..end)
                                    })
                                    .collect()
                            });
                        ComparisonRow {
                            line,
                            background,
                            intraline_background: intra_background,
                            intraline,
                        }
                    })
                    .collect();
                let active = side == active_pane && !direct_edit_open;
                let mut surface = div()
                    .id(("diff-edit-surface", view.0 as usize))
                    .relative()
                    .size_full()
                    .overflow_hidden()
                    .cursor(gpui::CursorStyle::IBeam)
                    .key_context("MomijiEditor")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |shell, event, w, cx| {
                            shell.input_diff_pane_mouse_down(diff_id, side, event, w, cx);
                        }),
                    )
                    .on_mouse_move(cx.listener(move |shell, event, w, cx| {
                        shell.editor.update(cx, |editor, cx| {
                            if editor.view == view {
                                editor.mouse_drag(event, w, cx);
                            }
                        });
                    }))
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(move |shell, event, w, cx| {
                            shell.editor.update(cx, |editor, cx| {
                                if editor.view == view {
                                    editor.mouse_up(event, w, cx);
                                }
                            });
                        }),
                    )
                    .on_mouse_up_out(
                        MouseButton::Left,
                        cx.listener(move |shell, event, w, cx| {
                            shell.editor.update(cx, |editor, cx| {
                                if editor.view == view {
                                    editor.mouse_up(event, w, cx);
                                }
                            });
                        }),
                    )
                    .child(comparison_element(
                        self.editor.clone(),
                        view,
                        ComparisonViewport {
                            rows,
                            horizontal: h_col,
                        },
                        active,
                    ));
                if active {
                    surface = surface
                        .track_focus(&self.editor.read(cx).focus)
                        .on_key_down(cx.listener(move |shell, event, w, cx| {
                            shell.editor.update(cx, |editor, cx| {
                                if editor.view == view {
                                    editor.key_down(event, w, cx);
                                }
                            });
                        }));
                }
                return col.child(surface);
            }
            let end = (top + page_rows).min(total_rows);
            if let Some(diff) = latest_diff {
                for vrow_idx in top..end {
                    let Some(vr) = dt.visual_index.row_at(diff, vrow_idx) else {
                        continue;
                    };
                    let (doc_line, intraline, src) = match side {
                        DiffPaneSide::Left => (vr.left_line, vr.left_intraline, left_src),
                        DiffPaneSide::Right => (vr.right_line, vr.right_intraline, right_src),
                    };
                    let is_active_hunk = active_hunk_id.is_some() && vr.hunk_id == active_hunk_id;
                    let (bg, marker, marker_fg, intra_bg) = match (vr.kind, doc_line) {
                        (_, None) => (dp.padding_bg, "·", colors.secondary, dp.padding_bg),
                        (DiffLineKind::Added, Some(_)) => {
                            (dp.added_bg, "+", dp.added_fg, dp.intra_added_bg)
                        }
                        (DiffLineKind::Removed, Some(_)) => {
                            (dp.removed_bg, "-", dp.removed_fg, dp.intra_removed_bg)
                        }
                        (DiffLineKind::Modified, Some(_)) => (
                            dp.modified_bg,
                            "~",
                            dp.modified_fg,
                            match side {
                                DiffPaneSide::Left => dp.intra_removed_bg,
                                DiffPaneSide::Right => dp.intra_added_bg,
                            },
                        ),
                        (DiffLineKind::Equal, Some(_)) => {
                            (colors.paper, " ", colors.secondary, colors.paper)
                        }
                    };
                    let line_num_str =
                        doc_line.map_or_else(|| " ".to_owned(), |li| format!("{:>5}", li.0 + 1));
                    let line_text = doc_line
                        .map(|li| read_side_line_text(app_ref, src, li, 2048))
                        .unwrap_or_default();
                    let is_checked = vr
                        .hunk_id
                        .is_some_and(|hid| dt.nav.selected_hunk_ids.contains(&hid));
                    let hunk_id_opt = vr.hunk_id;

                    let mut row_div = div()
                        .flex()
                        .items_center()
                        .h(px(row_h))
                        .w_full()
                        .bg(bg)
                        .border_l_2()
                        .border_color(if is_active_hunk {
                            dp.active_hunk_border
                        } else if vr.kind != DiffLineKind::Equal {
                            marker_fg
                        } else {
                            bg
                        })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |shell, ev: &MouseDownEvent, window, cx| {
                                shell.select_diff_pane_and_line(
                                    diff_id,
                                    side,
                                    doc_line,
                                    ev.click_count >= 2,
                                    window,
                                    cx,
                                );
                            }),
                        )
                        .child(
                            div()
                                .w(px(52.))
                                .flex_shrink_0()
                                .px_1()
                                .text_size(px((font_size - 2.0).max(10.0)))
                                .text_color(colors.secondary)
                                .bg(colors.gutter)
                                .child(line_num_str),
                        )
                        .child(
                            div()
                                .w(px(18.))
                                .flex_shrink_0()
                                .text_center()
                                .text_color(marker_fg)
                                .child(marker),
                        );

                    if let Some(hid) = hunk_id_opt
                        && side == DiffPaneSide::Left
                        && dt.hunk_visual_row(hid) == Some(vr.row_index)
                    {
                        row_div = row_div.child(
                            div()
                                .id(("diff-hunk-chk", hid))
                                .w(px(18.))
                                .flex_shrink_0()
                                .cursor_pointer()
                                .text_size(px(11.))
                                .text_color(if is_checked {
                                    colors.accent
                                } else {
                                    colors.secondary
                                })
                                .on_click(cx.listener(move |shell, _: &ClickEvent, _, cx| {
                                    if let Some(d) = shell.diff_tabs.get_mut(&diff_id)
                                        && let Some(res) = d.session.latest_result().cloned()
                                    {
                                        d.nav.toggle_hunk_selected(&res, hid);
                                    }
                                    cx.notify();
                                }))
                                .child(if is_checked { "☑" } else { "☐" }),
                        );
                    }

                    row_div =
                        row_div.child(div().flex_1().min_w_0().overflow_hidden().px_1().child(
                            if doc_line.is_none() {
                                div()
                                    .text_color(colors.secondary)
                                    .child("····················")
                            } else {
                                render_line_with_intraline(
                                    &line_text,
                                    h_col,
                                    intraline,
                                    colors.text,
                                    intra_bg,
                                )
                            },
                        ));

                    col = col.child(row_div);
                }
            }
            if total_rows == 0 {
                col = col.child(div().p_4().text_color(colors.secondary).child(
                    if display_budget_exceeded {
                        t(
                            "表示メモリ予算超過のため行対応インデックスを構築できませんでした",
                            "Display memory budget exceeded; cannot build visual index",
                        )
                    } else if is_running {
                        t("比較を実行しています…", "Running comparison…")
                    } else {
                        t("表示する行がありません", "No lines to display")
                    },
                ));
            }
            col
        };

        let left_rows_el = build_pane_rows(DiffPaneSide::Left, left_top, left_h_col);
        let right_rows_el = build_pane_rows(DiffPaneSide::Right, right_top, right_h_col);

        let overview_bar = {
            let mut bar = div()
                .id("diff-overview-map")
                .w(px(14.))
                .h_full()
                .flex_shrink_0()
                .bg(colors.gutter)
                .border_x_1()
                .border_color(colors.border)
                .flex()
                .flex_col()
                .justify_start()
                .gap(px(2.))
                .py_1();
            if let Some(diff) = latest_diff {
                for (i, h) in diff.hunks.iter().take(64).enumerate() {
                    let is_cur = dt.nav.current_index == Some(i);
                    let color = if h.left_lines.is_empty() {
                        dp.added_fg
                    } else if h.right_lines.is_empty() {
                        dp.removed_fg
                    } else {
                        dp.modified_fg
                    };
                    bar = bar.child(
                        div()
                            .id(("diff-map-hunk", i))
                            .h(px(6.))
                            .w_full()
                            .cursor_pointer()
                            .bg(color)
                            .border_1()
                            .border_color(if is_cur { dp.active_hunk_border } else { color })
                            .on_click(cx.listener(move |shell, _: &ClickEvent, _, cx| {
                                shell.navigate_active_diff(DiffNavAction::JumpIndex(i), cx);
                            })),
                    );
                }
            }
            bar
        };

        let banner: Option<(Hsla, String)> = if display_budget_exceeded {
            Some((
                dp.error_bg,
                t(
                    "⛔ 表示メモリ予算超過のため完全表示できません（元文書は無改変・マージ無効）",
                    "⛔ Display memory budget exceeded (originals untouched; merge disabled)",
                )
                .to_owned(),
            ))
        } else if let Some(err) = &dt.last_error {
            Some((dp.error_bg, format!("⛔ {err}")))
        } else if is_waiting_permit {
            Some((
                dp.warning_bg,
                t(
                    "⏳ ワーカー空き待ち中…（他タブ完了後に自動開始）",
                    "⏳ Waiting for worker permit… (starts automatically)",
                )
                .to_owned(),
            ))
        } else if is_running {
            Some((
                dp.warning_bg,
                t(
                    "⏳ 比較を実行中… [中断 (Esc)]",
                    "⏳ Comparing… [Cancel (Esc)]",
                )
                .to_owned(),
            ))
        } else if is_stale {
            Some((
                dp.warning_bg,
                t(
                    "⚠ 古い比較結果です（文書・オプション・対象が変更されました。再比較してください）",
                    "⚠ Stale diff result (content/options changed; please re-compare)",
                )
                .to_owned(),
            ))
        } else {
            match completeness {
                Some(DiffCompleteness::PartialLimitReached(reason)) => Some((
                    dp.warning_bg,
                    format!(
                        "⚠ {}: {reason:?}",
                        t(
                            "部分比較結果（完全比較ではありません・自動マージ無効）",
                            "Partial diff result (incomplete; auto-merge disabled)"
                        )
                    ),
                )),
                Some(DiffCompleteness::BudgetExceeded(reason)) => Some((
                    dp.error_bg,
                    format!(
                        "⛔ {}: {reason:?}",
                        t(
                            "資源予算超過のため比較を中断しました",
                            "Comparison stopped: budget exceeded"
                        )
                    ),
                )),
                Some(DiffCompleteness::Cancelled) => Some((
                    dp.warning_bg,
                    t("比較がキャンセルされました", "Comparison cancelled").to_owned(),
                )),
                Some(DiffCompleteness::Error(msg)) => Some((
                    dp.error_bg,
                    format!("⛔ {}: {msg}", t("比較エラー", "Diff error")),
                )),
                Some(DiffCompleteness::Complete) if hunk_count == 0 => {
                    let eq_msg = match equivalence {
                        Some(DiffEquivalence::ExactBytesEqual) => t(
                            "✓ 差分なし（バイト単位で完全一致）",
                            "✓ Identical (exact bytes match)",
                        ),
                        Some(DiffEquivalence::LogicalEqual) => t(
                            "✓ 論理テキスト一致（バイト列または文字コードは異なります）",
                            "✓ Logically identical (bytes/encoding differ)",
                        ),
                        Some(DiffEquivalence::OptionsNormalizedEqual) => t(
                            "✓ 比較オプション適用下で一致（原文は異なります）",
                            "✓ Equal under active comparison options",
                        ),
                        Some(DiffEquivalence::ExactBytesUnverified) => t(
                            "✓ 論理テキスト一致（未保存文書のためバイト一致は未検証）",
                            "✓ Logically identical (exact bytes unverified for unsaved doc)",
                        ),
                        _ => t("✓ 差分なし", "✓ No differences"),
                    };
                    Some((dp.added_bg, eq_msg.to_owned()))
                }
                _ => dt
                    .last_status
                    .as_ref()
                    .map(|s| (colors.chrome, s.to_string())),
            }
        };

        let left_header_text = format!(
            "{}{}  {} · {}{}",
            dt.left_meta.label,
            if left_dirty { " *" } else { "" },
            dt.left_meta.encoding_label(),
            dt.left_meta.eol_label(),
            if left_ro {
                t(" [読取専用]", " [RO]")
            } else {
                ""
            }
        );
        let right_header_text = format!(
            "{}{}  {} · {}{}",
            dt.right_meta.label,
            if right_dirty { " *" } else { "" },
            dt.right_meta.encoding_label(),
            dt.right_meta.eol_label(),
            if right_ro {
                t(" [読取専用]", " [RO]")
            } else {
                ""
            }
        );

        let left_label_for_modal = dt.left_meta.label.clone();
        let right_label_for_modal = dt.right_meta.label.clone();
        let l2r_enabled = l2r_ok.is_ok();
        let r2l_enabled = r2l_ok.is_ok();
        let l2r_disabled_hint = l2r_ok.err();
        let r2l_disabled_hint = r2l_ok.err();

        let mut root = div()
            .id("diff-tab-root")
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .bg(colors.paper);

        // 1. Compact 1-line comparison toolbar.
        root = root.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .px_2()
                .py_1()
                .bg(colors.chrome)
                .border_b_1()
                .border_color(colors.border)
                .text_size(px(11.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(toolbar_button(
                            "|<",
                            colors,
                            cx.listener(|s, _, _, cx| {
                                s.navigate_active_diff(DiffNavAction::First, cx)
                            }),
                        ))
                        .child(toolbar_button(
                            "<",
                            colors,
                            cx.listener(|s, _, _, cx| {
                                s.navigate_active_diff(DiffNavAction::Prev, cx)
                            }),
                        ))
                        .child(toolbar_button(
                            ">",
                            colors,
                            cx.listener(|s, _, _, cx| {
                                s.navigate_active_diff(DiffNavAction::Next, cx)
                            }),
                        ))
                        .child(toolbar_button(
                            ">|",
                            colors,
                            cx.listener(|s, _, _, cx| {
                                s.navigate_active_diff(DiffNavAction::Last, cx)
                            }),
                        ))
                        .child(div().px_2().text_color(colors.text).child(format!(
                            "{} {cur_hunk_display}/{hunk_count}",
                            t("差分", "Diff")
                        )))
                        .child(div().w(px(1.)).h(px(14.)).bg(colors.border))
                        .child(
                            div()
                                .id("diff-merge-l2r")
                                .px_2()
                                .py(px(2.))
                                .rounded_sm()
                                .bg(if l2r_enabled {
                                    colors.selected
                                } else {
                                    colors.chrome
                                })
                                .text_color(if l2r_enabled {
                                    colors.text
                                } else {
                                    colors.secondary
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(|s, _, w, cx| {
                                    s.request_current_hunk_merge(MergeDirection::LeftToRight, w, cx)
                                }))
                                .child(t("→右へ", "→ Right")),
                        )
                        .child(
                            div()
                                .id("diff-merge-r2l")
                                .px_2()
                                .py(px(2.))
                                .rounded_sm()
                                .bg(if r2l_enabled {
                                    colors.selected
                                } else {
                                    colors.chrome
                                })
                                .text_color(if r2l_enabled {
                                    colors.text
                                } else {
                                    colors.secondary
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(|s, _, w, cx| {
                                    s.request_current_hunk_merge(MergeDirection::RightToLeft, w, cx)
                                }))
                                .child(t("←左へ", "← Left")),
                        )
                        .when_some(active_hunk_id, |bar, hunk_id| {
                            bar.child(toolbar_button(
                                t("差分を選択", "Toggle Hunk"),
                                colors,
                                cx.listener(move |s, _, _, cx| {
                                    if let Some(tab) = s.diff_tabs.get_mut(&diff_id)
                                        && let Some(diff) = tab.session.latest_result()
                                    {
                                        tab.nav.toggle_hunk_selected(diff, hunk_id);
                                    }
                                    cx.notify();
                                }),
                            ))
                        })
                        .when(selected_count > 0, |d| {
                            d.child(
                                div()
                                    .id("diff-merge-sel-l2r")
                                    .px_2()
                                    .py(px(2.))
                                    .rounded_sm()
                                    .bg(colors.selected)
                                    .text_color(colors.text)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|s, _, w, cx| {
                                        s.request_selected_hunks_merge(
                                            MergeDirection::LeftToRight,
                                            w,
                                            cx,
                                        )
                                    }))
                                    .child(format!("{}({selected_count})→", t("選択", "Sel"))),
                            )
                            .child(
                                div()
                                    .id("diff-merge-sel-r2l")
                                    .px_2()
                                    .py(px(2.))
                                    .rounded_sm()
                                    .bg(colors.selected)
                                    .text_color(colors.text)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|s, _, w, cx| {
                                        s.request_selected_hunks_merge(
                                            MergeDirection::RightToLeft,
                                            w,
                                            cx,
                                        )
                                    }))
                                    .child(format!("←{}({selected_count})", t("選択", "Sel"))),
                            )
                        })
                        .child(toolbar_button(
                            t("全→", "All→"),
                            colors,
                            cx.listener(move |s, _, _, cx| {
                                if let Some(d) = s.diff_tabs.get_mut(&diff_id) {
                                    d.confirm_all_merge = Some(MergeDirection::LeftToRight);
                                }
                                cx.notify();
                            }),
                        ))
                        .child(toolbar_button(
                            t("←全", "←All"),
                            colors,
                            cx.listener(move |s, _, _, cx| {
                                if let Some(d) = s.diff_tabs.get_mut(&diff_id) {
                                    d.confirm_all_merge = Some(MergeDirection::RightToLeft);
                                }
                                cx.notify();
                            }),
                        )),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(toolbar_button(
                            if sync_on {
                                t("✓同期", "✓Sync")
                            } else {
                                t("同期OFF", "Sync OFF")
                            },
                            colors,
                            cx.listener(move |s, _, _, cx| {
                                if let Some(d) = s.diff_tabs.get_mut(&diff_id) {
                                    d.scroll.toggle_sync();
                                }
                                cx.notify();
                            }),
                        ))
                        .child(toolbar_button(
                            t("保存", "Save"),
                            colors,
                            cx.listener(|s, _, w, cx| s.save_active(false, w, cx)),
                        ))
                        .child(toolbar_button(
                            t("別名保存", "Save As"),
                            colors,
                            cx.listener(|s, _, w, cx| s.save_active(true, w, cx)),
                        ))
                        .child(toolbar_button(
                            t("左右入替", "Swap"),
                            colors,
                            cx.listener(|s, _, w, cx| s.swap_active_diff_sides(w, cx)),
                        ))
                        .child(toolbar_button(
                            t("再比較", "Re-compare"),
                            colors,
                            cx.listener(move |s, _, w, cx| {
                                s.trigger_diff_recompare(diff_id, w, cx)
                            }),
                        ))
                        .when(is_running, |d| {
                            d.child(toolbar_button(
                                t("中断", "Cancel"),
                                colors,
                                cx.listener(|s, _, _, cx| s.cancel_active_diff(cx)),
                            ))
                        })
                        .child(toolbar_button(
                            if direct_edit_open {
                                t("補助エディタを閉じる", "Close Auxiliary Editor")
                            } else {
                                t("補助エディタ", "Auxiliary Editor")
                            },
                            colors,
                            cx.listener(move |s, _, w, cx| {
                                let (side, ro) = {
                                    let app = &s.editor.read(cx).app;
                                    match s.diff_tabs.get_mut(&diff_id) {
                                        Some(d) => {
                                            let ro = d.side_read_only(d.active_pane, app);
                                            if ro {
                                                d.direct_edit_open = false;
                                            } else {
                                                d.direct_edit_open = !d.direct_edit_open;
                                            }
                                            (d.active_pane, ro)
                                        }
                                        None => return,
                                    }
                                };
                                if ro {
                                    s.notice = Some(
                                        s.t(
                                            "選択ペインは読み取り専用のため直接編集できません",
                                            "Active pane is read-only",
                                        )
                                        .into(),
                                    );
                                } else {
                                    s.select_diff_pane_and_line(diff_id, side, None, true, w, cx);
                                }
                                cx.notify();
                            }),
                        ))
                        .child(toolbar_button(
                            t("⚙オプション", "⚙Options"),
                            colors,
                            cx.listener(move |s, _, _, cx| {
                                if let Some(d) = s.diff_tabs.get_mut(&diff_id) {
                                    d.show_options_popover = !d.show_options_popover;
                                }
                                cx.notify();
                            }),
                        )),
                ),
        );

        // 2. Status Banner.
        if let Some((bg, text)) = banner {
            root = root.child(
                div()
                    .px_3()
                    .py_1()
                    .bg(bg)
                    .border_b_1()
                    .border_color(colors.border)
                    .text_size(px(11.))
                    .text_color(colors.text)
                    .child(text),
            );
        } else if let Some(hint) = l2r_disabled_hint.or(r2l_disabled_hint)
            && hint.contains("A-4")
        {
            root = root.child(
                div()
                    .px_3()
                    .py_1()
                    .bg(dp.warning_bg)
                    .border_b_1()
                    .border_color(colors.border)
                    .text_size(px(11.))
                    .text_color(colors.text)
                    .child(format!("ℹ {hint}")),
            );
        }

        // 3. Main side-by-side 2-pane area + split divider + overview minimap.
        root = root.child(
            div()
                .flex()
                .flex_1()
                .min_h_0()
                .overflow_hidden()
                .child(
                    div()
                        .id("diff-left-pane")
                        .flex()
                        .flex_col()
                        .flex_shrink_0()
                        .w(relative(split_ratio))
                        .min_w(px(160.))
                        .min_h_0()
                        .overflow_hidden()
                        .border_t_2()
                        .border_color(if active_pane == DiffPaneSide::Left {
                            colors.accent
                        } else {
                            colors.border
                        })
                        .on_scroll_wheel(cx.listener(move |shell, ev: &ScrollWheelEvent, _, cx| {
                            if let Some(d) = shell.diff_tabs.get_mut(&diff_id) {
                                let (dx, dy) = match ev.delta {
                                    ScrollDelta::Lines(p) => (p.x, p.y),
                                    ScrollDelta::Pixels(p) => {
                                        (f32::from(p.x) / 16.0, f32::from(p.y) / 18.0)
                                    }
                                };
                                if dy.abs() > 0.01 {
                                    let rows = (-dy).round() as isize;
                                    d.scroll.scroll_vertical(
                                        DiffPaneSide::Left,
                                        rows,
                                        d.visual_index.total_rows(),
                                    );
                                }
                                if dx.abs() > 0.01 {
                                    let cols = (-dx).round() as isize;
                                    d.scroll.scroll_horizontal(DiffPaneSide::Left, cols);
                                }
                            }
                            cx.notify();
                        }))
                        .child(
                            div()
                                .px_2()
                                .py_1()
                                .bg(colors.gutter)
                                .border_b_1()
                                .border_color(colors.border)
                                .text_size(px(11.))
                                .text_color(if active_pane == DiffPaneSide::Left {
                                    colors.accent
                                } else {
                                    colors.text
                                })
                                .truncate()
                                .child(left_header_text),
                        )
                        .child(left_rows_el),
                )
                .child(
                    div()
                        .id("diff-split-divider")
                        .w(px(5.))
                        .h_full()
                        .flex_shrink_0()
                        .bg(colors.border)
                        .cursor_col_resize()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |shell, _, _, cx| {
                                if let Some(d) = shell.diff_tabs.get_mut(&diff_id) {
                                    d.dragging_split = true;
                                }
                                cx.notify();
                            }),
                        ),
                )
                .child(overview_bar)
                .child(
                    div()
                        .id("diff-right-pane")
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w(px(160.))
                        .min_h_0()
                        .overflow_hidden()
                        .border_t_2()
                        .border_color(if active_pane == DiffPaneSide::Right {
                            colors.accent
                        } else {
                            colors.border
                        })
                        .on_scroll_wheel(cx.listener(move |shell, ev: &ScrollWheelEvent, _, cx| {
                            if let Some(d) = shell.diff_tabs.get_mut(&diff_id) {
                                let (dx, dy) = match ev.delta {
                                    ScrollDelta::Lines(p) => (p.x, p.y),
                                    ScrollDelta::Pixels(p) => {
                                        (f32::from(p.x) / 16.0, f32::from(p.y) / 18.0)
                                    }
                                };
                                if dy.abs() > 0.01 {
                                    let rows = (-dy).round() as isize;
                                    d.scroll.scroll_vertical(
                                        DiffPaneSide::Right,
                                        rows,
                                        d.visual_index.total_rows(),
                                    );
                                }
                                if dx.abs() > 0.01 {
                                    let cols = (-dx).round() as isize;
                                    d.scroll.scroll_horizontal(DiffPaneSide::Right, cols);
                                }
                            }
                            cx.notify();
                        }))
                        .child(
                            div()
                                .px_2()
                                .py_1()
                                .bg(colors.gutter)
                                .border_b_1()
                                .border_color(colors.border)
                                .text_size(px(11.))
                                .text_color(if active_pane == DiffPaneSide::Right {
                                    colors.accent
                                } else {
                                    colors.text
                                })
                                .truncate()
                                .child(right_header_text),
                        )
                        .child(right_rows_el),
                ),
        );

        // 4. Direct-Edit pane reusing existing `Editor` entity (strictly matching editable active_pane).
        if direct_edit_open {
            let side_name = match active_pane {
                DiffPaneSide::Left => left_label_for_modal.clone(),
                DiffPaneSide::Right => right_label_for_modal.clone(),
            };
            root = root.child(
                div()
                    .flex()
                    .flex_col()
                    .h(px(190.))
                    .flex_shrink_0()
                    .border_t_2()
                    .border_color(colors.accent)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .px_2()
                            .py(px(2.))
                            .bg(colors.chrome)
                            .border_b_1()
                            .border_color(colors.border)
                            .text_size(px(11.))
                            .text_color(colors.text)
                            .child(format!(
                                "{} ({side_name})",
                                t(
                                    "直接編集（共有 Document・IME/Undo 対応）",
                                    "Direct Edit (Shared Document, IME/Undo)"
                                )
                            ))
                            .child(toolbar_button(
                                "×",
                                colors,
                                cx.listener(move |s, _, _, cx| {
                                    if let Some(d) = s.diff_tabs.get_mut(&diff_id) {
                                        d.direct_edit_open = false;
                                    }
                                    cx.notify();
                                }),
                            )),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .overflow_hidden()
                            .child(self.editor.clone()),
                    ),
            );
        }

        // 5. Comparison Options Popover.
        if show_options {
            let opt_row = |id_str: &'static str,
                           checked: bool,
                           label: &'static str,
                           toggle: DiffOptionToggle| {
                div()
                    .id(id_str)
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(|s| s.bg(colors.selected))
                    .on_click(cx.listener(move |shell, _: &ClickEvent, window, cx| {
                        shell.toggle_active_diff_option(toggle, window, cx);
                    }))
                    .child(if checked { "[✓]" } else { "[ ]" })
                    .child(label)
            };
            root = root.child(
                div()
                    .id("diff-options-popover")
                    .absolute()
                    .top(px(34.))
                    .right(px(12.))
                    .w(px(340.))
                    .p_3()
                    .rounded_md()
                    .bg(colors.paper)
                    .border_1()
                    .border_color(colors.border)
                    .shadow_md()
                    .text_size(px(12.))
                    .text_color(colors.text)
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .pb_1()
                            .border_b_1()
                            .border_color(colors.border)
                            .text_color(colors.secondary)
                            .child(t(
                                "比較オプション（表示・比較専用／原文は無改変）",
                                "Compare Options (view/compare only; originals untouched)",
                            )),
                    )
                    .child(opt_row(
                        "opt-ignore-case",
                        options.ignore_case,
                        t("大文字・小文字を無視", "Ignore case"),
                        DiffOptionToggle::IgnoreCase,
                    ))
                    .child(opt_row(
                        "opt-ignore-trailing-ws",
                        options.ignore_trailing_whitespace,
                        t("行末空白を無視", "Ignore trailing whitespace"),
                        DiffOptionToggle::IgnoreTrailingWhitespace,
                    ))
                    .child(opt_row(
                        "opt-ignore-ws-change",
                        options.ignore_whitespace_change,
                        t(
                            "空白の正規化（連続空白／タブ）",
                            "Ignore whitespace changes",
                        ),
                        DiffOptionToggle::IgnoreWhitespaceChange,
                    ))
                    .child(opt_row(
                        "opt-ignore-all-ws",
                        options.ignore_all_whitespace,
                        t("すべての空白を無視", "Ignore all whitespace"),
                        DiffOptionToggle::IgnoreAllWhitespace,
                    ))
                    .child(opt_row(
                        "opt-ignore-blank",
                        options.ignore_blank_lines,
                        t("空行を無視", "Ignore blank lines"),
                        DiffOptionToggle::IgnoreBlankLines,
                    ))
                    .child(opt_row(
                        "opt-ignore-eol",
                        options.ignore_line_endings,
                        t(
                            "改行コードの差を無視（LF / CRLF / CR）",
                            "Ignore line endings",
                        ),
                        DiffOptionToggle::IgnoreLineEndings,
                    ))
                    .child(opt_row(
                        "opt-ignore-bom",
                        options.ignore_bom,
                        t("BOM の差を無視", "Ignore BOM"),
                        DiffOptionToggle::IgnoreBom,
                    ))
                    .child(opt_row(
                        "opt-ignore-enc",
                        options.ignore_encoding_logical,
                        t(
                            "文字コード差を無視した論理比較",
                            "Logical text compare across encodings",
                        ),
                        DiffOptionToggle::IgnoreEncodingLogical,
                    ))
                    .child(opt_row(
                        "opt-exact-bytes",
                        options.require_exact_bytes,
                        t(
                            "バイト単位完全一致を厳格チェック",
                            "Strict exact-byte comparison",
                        ),
                        DiffOptionToggle::RequireExactBytes,
                    ))
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap_2()
                            .pt_2()
                            .child(toolbar_button(
                                t("閉じる", "Close"),
                                colors,
                                cx.listener(move |s, _, _, cx| {
                                    if let Some(d) = s.diff_tabs.get_mut(&diff_id) {
                                        d.show_options_popover = false;
                                    }
                                    cx.notify();
                                }),
                            )),
                    ),
            );
        }

        // 6. All-Hunks Merge Confirmation Modal.
        if let Some(dir) = confirm_all {
            let (src_lbl, dst_lbl) = match dir {
                MergeDirection::LeftToRight => (&left_label_for_modal, &right_label_for_modal),
                MergeDirection::RightToLeft => (&right_label_for_modal, &left_label_for_modal),
            };
            root = root.child(
                div()
                    .id("diff-all-merge-modal")
                    .absolute()
                    .top(px(60.))
                    .left(px(80.))
                    .w(px(440.))
                    .p_4()
                    .rounded_md()
                    .bg(colors.paper)
                    .border_2()
                    .border_color(colors.accent)
                    .shadow_lg()
                    .text_size(px(12.))
                    .text_color(colors.text)
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(t("全差分マージの確認", "Confirm Merge All Differences"))
                    .child(format!(
                        "{}: {src_lbl}  ──►  {dst_lbl} ({hunk_count} {})",
                        t("反映方向", "Direction"),
                        t("ブロック", "hunks")
                    ))
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(colors.secondary)
                            .child(t(
                                "※ 1 回の Undo で戻せます。ディスクへは自動保存されません。",
                                "※ Undoable in 1 step. Never auto-saves to disk.",
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap_2()
                            .pt_2()
                            .child(toolbar_button(
                                t("キャンセル", "Cancel"),
                                colors,
                                cx.listener(move |s, _, _, cx| {
                                    if let Some(d) = s.diff_tabs.get_mut(&diff_id) {
                                        d.confirm_all_merge = None;
                                    }
                                    cx.notify();
                                }),
                            ))
                            .child(toolbar_button(
                                t("全差分を反映", "Apply All"),
                                colors,
                                cx.listener(move |s, _, w, cx| {
                                    s.request_active_diff_merge(
                                        dir,
                                        MergeSelection::AllHunks,
                                        w,
                                        cx,
                                    );
                                }),
                            )),
                    ),
            );
        }

        Some(root)
    }

    pub(super) fn render_compare_dialog_overlay(
        &mut self,
        colors: Palette,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Stateful<gpui::Div>> {
        let dlg = self.compare_dialog.as_ref()?.clone();
        let lang = self.language;
        let t = |ja: &'static str, en: &'static str| match lang {
            Language::Japanese => ja,
            Language::English => en,
        };

        let describe_choice = |c: &CompareSourceChoice| -> String {
            match c {
                CompareSourceChoice::OpenTab(i) => self.tabs.get(*i).map_or_else(
                    || "Tab".to_owned(),
                    |tab| format!("{}: {}", t("タブ", "Tab"), tab.label),
                ),
                CompareSourceChoice::File(Some(p)) => format!(
                    "{}: {}",
                    t("ファイル", "File"),
                    p.file_name().and_then(|n| n.to_str()).unwrap_or("file")
                ),
                CompareSourceChoice::File(None) => {
                    t("ファイル（未選択）", "File (none)").to_owned()
                }
                CompareSourceChoice::SavedOnDisk(i) => format!(
                    "{} ({})",
                    t("ディスク上の保存済み内容 (読取専用)", "Saved on Disk (RO)"),
                    self.tabs.get(*i).map_or("—", |tab| tab.label.as_ref())
                ),
                CompareSourceChoice::Clipboard => t("クリップボード", "Clipboard").to_owned(),
                CompareSourceChoice::EmptyText => {
                    t("任意テキスト（新規）", "Scratch Text").to_owned()
                }
                CompareSourceChoice::DiskFile(p, _) => p.display().to_string(),
                CompareSourceChoice::ReadOnly { label, .. } => label.to_string(),
            }
        };

        let active_idx = self.active;
        let other_tab_idx = self
            .tabs
            .iter()
            .enumerate()
            .find(|(i, tab)| *i != active_idx && tab.diff_tab.is_none())
            .map(|(i, _)| i)
            .unwrap_or(active_idx);

        let build_side_selector = |is_left: bool, current: &CompareSourceChoice| {
            let pick_file_listener = cx.listener(move |shell, _: &ClickEvent, window, cx| {
                let receiver = cx.prompt_for_paths(gpui::PathPromptOptions {
                    files: true,
                    directories: false,
                    multiple: false,
                    prompt: Some(
                        shell
                            .t("比較するファイルを選択", "Select File to Compare")
                            .into(),
                    ),
                });
                cx.spawn_in(window, async move |weak, cx| {
                    if let Ok(Ok(Some(paths))) = receiver.await
                        && let Some(path) = paths.into_iter().next()
                    {
                        let _ = weak.update(cx, |s, cx| {
                            if let Some(d) = s.compare_dialog.as_mut() {
                                if is_left {
                                    d.left = CompareSourceChoice::File(Some(path));
                                } else {
                                    d.right = CompareSourceChoice::File(Some(path));
                                }
                                d.error = None;
                            }
                            cx.notify();
                        });
                    }
                })
                .detach();
            });
            div()
                .flex()
                .flex_col()
                .gap_1()
                .p_2()
                .rounded_sm()
                .bg(colors.gutter)
                .child(format!(
                    "{}: {}",
                    if is_left {
                        t("左ペイン（基準）", "Left Pane (Base)")
                    } else {
                        t("右ペイン（比較）", "Right Pane (Compare)")
                    },
                    describe_choice(current)
                ))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_1()
                        .child(toolbar_button(
                            t("現在タブ", "Current Tab"),
                            colors,
                            cx.listener(move |s, _, _, cx| {
                                if let Some(d) = s.compare_dialog.as_mut() {
                                    let c = CompareSourceChoice::OpenTab(active_idx);
                                    if is_left {
                                        d.left = c;
                                    } else {
                                        d.right = c;
                                    }
                                    d.error = None;
                                }
                                cx.notify();
                            }),
                        ))
                        .child(toolbar_button(
                            t("別タブ", "Other Tab"),
                            colors,
                            cx.listener(move |s, _, _, cx| {
                                if let Some(d) = s.compare_dialog.as_mut() {
                                    let c = CompareSourceChoice::OpenTab(other_tab_idx);
                                    if is_left {
                                        d.left = c;
                                    } else {
                                        d.right = c;
                                    }
                                    d.error = None;
                                }
                                cx.notify();
                            }),
                        ))
                        .child(toolbar_button(
                            t("ファイル参照…", "Browse File…"),
                            colors,
                            pick_file_listener,
                        ))
                        .child(toolbar_button(
                            t("ディスク保存済み", "Saved on Disk"),
                            colors,
                            cx.listener(move |s, _, _, cx| {
                                if let Some(d) = s.compare_dialog.as_mut() {
                                    let c = CompareSourceChoice::SavedOnDisk(active_idx);
                                    if is_left {
                                        d.left = c;
                                    } else {
                                        d.right = c;
                                    }
                                    d.error = None;
                                }
                                cx.notify();
                            }),
                        ))
                        .child(toolbar_button(
                            t("クリップボード", "Clipboard"),
                            colors,
                            cx.listener(move |s, _, _, cx| {
                                if let Some(d) = s.compare_dialog.as_mut() {
                                    let c = CompareSourceChoice::Clipboard;
                                    if is_left {
                                        d.left = c;
                                    } else {
                                        d.right = c;
                                    }
                                    d.error = None;
                                }
                                cx.notify();
                            }),
                        ))
                        .child(toolbar_button(
                            t("任意テキスト", "Scratch Text"),
                            colors,
                            cx.listener(move |s, _, _, cx| {
                                if let Some(d) = s.compare_dialog.as_mut() {
                                    let c = CompareSourceChoice::EmptyText;
                                    if is_left {
                                        d.left = c;
                                    } else {
                                        d.right = c;
                                    }
                                    d.error = None;
                                }
                                cx.notify();
                            }),
                        )),
                )
        };

        Some(
            div()
                .id("compare-dialog-overlay")
                .absolute()
                .top(px(56.))
                .left(px(120.))
                .w(px(560.))
                .p_4()
                .rounded_md()
                .bg(colors.paper)
                .border_2()
                .border_color(colors.accent)
                .shadow_lg()
                .text_size(px(12.))
                .text_color(colors.text)
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(t(
                            "比較対象の選択（ファイル・テキスト比較）",
                            "Select Comparison Targets",
                        ))
                        .child(
                            div()
                                .text_size(px(10.))
                                .text_color(colors.secondary)
                                .child(t(
                                    "※フォルダ比較は A-5 予定",
                                    "※Folder compare planned in A-5",
                                )),
                        ),
                )
                .child(build_side_selector(true, &dlg.left))
                .child(build_side_selector(false, &dlg.right))
                .children(dlg.error.map(|e| {
                    div()
                        .text_size(px(11.))
                        .text_color(colors.tokens.error)
                        .child(e)
                }))
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap_2()
                        .child(toolbar_button(
                            t("キャンセル", "Cancel"),
                            colors,
                            cx.listener(|s, _, _, cx| {
                                s.compare_dialog = None;
                                cx.notify();
                            }),
                        ))
                        .child(toolbar_button(
                            t("比較開始", "Start Compare"),
                            colors,
                            cx.listener(|s, _, w, cx| {
                                if let Some(d) = s.compare_dialog.clone() {
                                    s.open_diff_from_choices(d.left, d.right, d.options, w, cx);
                                }
                            }),
                        )),
                ),
        )
    }

    pub(super) fn render_tab_context_menu_overlay(
        &mut self,
        colors: Palette,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Stateful<gpui::Div>> {
        let menu = self.tab_context_menu?;
        // Phase 8-8-3: the target is the right-clicked tab's stable ID, resolved now; a tab
        // closed or moved while the menu is open is never confused with another tab.
        let Some(idx) = self.tab_index_by_id(menu.tab_id) else {
            self.tab_context_menu = None;
            return None;
        };
        let tab_id = menu.tab_id;
        let lang = self.language;
        let t = |ja: &'static str, en: &'static str| match lang {
            Language::Japanese => ja,
            Language::English => en,
        };
        let has_path = self.tab_has_path(idx, cx);
        let can_save = self.tab_can_save(idx, cx);
        let has_left = idx > 0;
        let has_right = idx + 1 < self.tabs.len();
        let has_others = self.tabs.len() > 1;
        let item = |label: &'static str,
                    enabled: bool,
                    listener: TabMenuAction,
                    cx: &mut Context<Shell>| {
            let base = div()
                .id(label)
                .px_2()
                .py_1()
                .rounded_md()
                .text_size(px(12.))
                .child(label);
            if enabled {
                base.cursor_pointer()
                    .hover(|s| s.bg(colors.selected))
                    .on_click(cx.listener(move |s, _: &ClickEvent, w, cx| {
                        s.tab_context_menu = None;
                        listener(s, w, cx);
                        cx.notify();
                    }))
            } else {
                base.text_color(colors.secondary).opacity(0.5)
            }
        };
        let sep = || div().h(px(1.)).my(px(2.)).bg(colors.border);
        Some(
            div()
                .id("tab-context-menu")
                .absolute()
                .left(px(menu.x))
                .top(px(menu.y))
                .w(px(250.))
                .p_1()
                .rounded_md()
                .bg(colors.paper)
                .border_1()
                .border_color(colors.border)
                .shadow_md()
                .text_size(px(12.))
                .text_color(colors.text)
                .flex()
                .flex_col()
                .gap_1()
                .child(item(
                    t("閉じる", "Close"),
                    true,
                    Box::new(move |s, w, cx| {
                        if let Some(i) = s.tab_index_by_id(tab_id) {
                            s.close_tab(i, w, cx);
                        }
                    }),
                    cx,
                ))
                .child(item(
                    t("他のタブを閉じる", "Close Other Tabs"),
                    has_others,
                    Box::new(move |s, w, cx| {
                        s.close_tab_set(tab_id, super::tab_ops::CloseSet::Others, w, cx)
                    }),
                    cx,
                ))
                .child(item(
                    t("右側のタブを閉じる", "Close Tabs to the Right"),
                    has_right,
                    Box::new(move |s, w, cx| {
                        s.close_tab_set(tab_id, super::tab_ops::CloseSet::Right, w, cx)
                    }),
                    cx,
                ))
                .child(item(
                    t("左側のタブを閉じる", "Close Tabs to the Left"),
                    has_left,
                    Box::new(move |s, w, cx| {
                        s.close_tab_set(tab_id, super::tab_ops::CloseSet::Left, w, cx)
                    }),
                    cx,
                ))
                .child(sep())
                .child(item(
                    t("保存", "Save"),
                    can_save,
                    Box::new(move |s, w, cx| {
                        if let Some(i) = s.tab_index_by_id(tab_id) {
                            if i != s.active {
                                if s.refuse_while_composing(cx) {
                                    return;
                                }
                                s.activate_tab(i, w, cx);
                            }
                            s.save_active(false, w, cx);
                        }
                    }),
                    cx,
                ))
                .child(item(
                    t("フルパスをコピー", "Copy Full Path"),
                    has_path,
                    Box::new(move |s, _, cx| {
                        if let Some(i) = s.tab_index_by_id(tab_id) {
                            s.copy_tab_path(i, false, cx);
                        }
                    }),
                    cx,
                ))
                .child(item(
                    t("ファイル名をコピー", "Copy File Name"),
                    has_path,
                    Box::new(move |s, _, cx| {
                        if let Some(i) = s.tab_index_by_id(tab_id) {
                            s.copy_tab_path(i, true, cx);
                        }
                    }),
                    cx,
                ))
                .child(item(
                    t(
                        concat!(crate::os_words::file_manager!(ja), " で表示"),
                        concat!("Reveal in ", crate::os_words::file_manager!(en)),
                    ),
                    has_path,
                    Box::new(move |s, _, cx| {
                        if let Some(i) = s.tab_index_by_id(tab_id) {
                            s.reveal_tab_in_finder(i, cx);
                        }
                    }),
                    cx,
                ))
                .child(sep())
                .child(item(
                    t("このタブを比較…", "Compare This Tab…"),
                    true,
                    Box::new(move |s, w, cx| {
                        if let Some(i) = s.tab_index_by_id(tab_id) {
                            if i != s.active {
                                if s.refuse_while_composing(cx) {
                                    return;
                                }
                                s.activate_tab(i, w, cx);
                            }
                            s.open_compare_dialog(cx);
                        }
                    }),
                    cx,
                ))
                .child(item(
                    t(
                        "ディスク上の保存済み内容と比較",
                        "Compare with Saved on Disk",
                    ),
                    true,
                    Box::new(move |s, w, cx| {
                        if let Some(i) = s.tab_index_by_id(tab_id) {
                            s.compare_tab_with_saved_original(i, w, cx);
                        }
                    }),
                    cx,
                ))
                .child(item(
                    t("クリップボードと比較", "Compare with Clipboard"),
                    true,
                    Box::new(move |s, w, cx| {
                        if let Some(i) = s.tab_index_by_id(tab_id) {
                            s.compare_tab_with_clipboard(i, w, cx);
                        }
                    }),
                    cx,
                ))
                .child(item(
                    t("メニューを閉じる", "Close Menu"),
                    true,
                    Box::new(|_, _, _| {}),
                    cx,
                )),
        )
    }
}

/// Phase 8-8-3: one tab context-menu command.
type TabMenuAction = Box<dyn Fn(&mut Shell, &mut Window, &mut Context<Shell>)>;

/// Phase 8-8-3: splits dropped paths into folders, regular files and other items
/// (missing, unreadable or special files), following symbolic links. Runs off the GUI thread.
pub(super) fn classify_dropped(paths: Vec<PathBuf>) -> (Vec<PathBuf>, Vec<PathBuf>, usize) {
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    let mut other = 0_usize;
    for p in paths {
        match std::fs::metadata(&p) {
            Ok(m) if m.is_dir() => dirs.push(p),
            Ok(m) if m.is_file() => files.push(p),
            _ => other += 1,
        }
    }
    (dirs, files, other)
}

#[cfg(test)]
mod tests {
    use super::*;
    use momiji_core::diff::{DiffBudget, DiffContext, compute_diff};

    fn run_diff(left: &str, right: &str, opts: DiffOptions, generation: u64) -> DiffResult {
        compute_diff(
            left,
            right,
            opts,
            DiffBudget::default(),
            None,
            DiffContext {
                session_id: None,
                compare_generation: generation,
                left: None,
                right: None,
                exact_bytes_equal: None,
            },
        )
    }

    /// Independent reference implementation (full naive row expansion) to cross-check
    /// `CompressedVisualIndex` row-for-row (B-A3-03).
    fn reference_expand_rows(
        diff: &DiffResult,
    ) -> Vec<(DiffLineKind, Option<LineIndex>, Option<LineIndex>)> {
        let mut out = Vec::new();
        let mut l = 0usize;
        let mut r = 0usize;
        for h in &diff.hunks {
            let shared = h
                .left_lines
                .start
                .saturating_sub(l)
                .min(h.right_lines.start.saturating_sub(r));
            for _ in 0..shared {
                out.push((DiffLineKind::Equal, Some(LineIndex(l)), Some(LineIndex(r))));
                l += 1;
                r += 1;
            }
            while l < h.left_lines.start {
                out.push((DiffLineKind::Equal, Some(LineIndex(l)), None));
                l += 1;
            }
            while r < h.right_lines.start {
                out.push((DiffLineKind::Equal, None, Some(LineIndex(r))));
                r += 1;
            }
            for ar in &h.rows {
                out.push((ar.kind, ar.left_line, ar.right_line));
            }
            l = h.left_lines.end;
            r = h.right_lines.end;
        }
        let shared = diff
            .left_line_count
            .saturating_sub(l)
            .min(diff.right_line_count.saturating_sub(r));
        for _ in 0..shared {
            out.push((DiffLineKind::Equal, Some(LineIndex(l)), Some(LineIndex(r))));
            l += 1;
            r += 1;
        }
        while l < diff.left_line_count {
            out.push((DiffLineKind::Equal, Some(LineIndex(l)), None));
            l += 1;
        }
        while r < diff.right_line_count {
            out.push((DiffLineKind::Equal, None, Some(LineIndex(r))));
            r += 1;
        }
        out
    }

    #[test]
    fn a3_visual_rows_padding_coordinates_and_intraline_japanese_unicode_eol() {
        let left = "1行目\tタブ\r\n日本語e\u{0301}👩‍💻葛\u{E0100}旧\n削除行\r末尾改行なし";
        let right = "1行目\tタブ\n日本語e\u{0301}👩‍💻葛\u{E0100}新\n追加行1\n追加行2\n末尾改行なし";
        let mut app = App::new();
        let d1 = app.create_document(left).unwrap();
        let d2 = app.create_document(right).unwrap();
        let v1 = app.add_view(d1, Mode::Text).unwrap();
        let v2 = app.add_view(d2, Mode::Text).unwrap();
        let rev1_before = app.snapshot(v1).unwrap().revision();
        let rev2_before = app.snapshot(v2).unwrap().revision();

        let mut session = DiffSession::new(
            DiffSideSource::AppView {
                view: v1,
                read_only: false,
            },
            DiffSideSource::AppView {
                view: v2,
                read_only: false,
            },
            DiffOptions::default(),
        );
        session.run_compare_sync(&app).unwrap();
        let mut dt = DiffTabState::new(
            session,
            DiffSideMeta {
                label: "L".into(),
                encoding: Some(Encoding::Utf8),
                line_endings: None,
            },
            DiffSideMeta {
                label: "R".into(),
                encoding: Some(Encoding::Utf8),
                line_endings: None,
            },
        );
        dt.rebuild_visual_rows_from_latest();

        let diff = dt.session.latest_result().unwrap();
        let ref_rows = reference_expand_rows(diff);
        assert_eq!(dt.visual_index.total_rows(), ref_rows.len());
        assert_eq!(app.snapshot(v1).unwrap().revision(), rev1_before);
        assert_eq!(app.snapshot(v2).unwrap().revision(), rev2_before);
        assert!(!app.view_state(v1).unwrap().dirty);
        assert!(!app.view_state(v2).unwrap().dirty);

        let mut saw_padding = false;
        let mut saw_intraline = false;
        for (i, &(ek, el, er)) in ref_rows.iter().enumerate() {
            let row = dt.visual_index.row_at(diff, i).expect("row_at");
            assert_eq!((row.kind, row.left_line, row.right_line), (ek, el, er));
            if el.is_none() || er.is_none() {
                saw_padding = true;
            }
            if let Some(l) = el {
                assert_eq!(
                    dt.visual_index
                        .doc_line_to_visual_row(diff, DiffPaneSide::Left, l),
                    Some(i)
                );
                assert_eq!(
                    dt.visual_index
                        .visual_row_to_doc_line(diff, DiffPaneSide::Left, i),
                    Some(l)
                );
            }
            if row.kind == DiffLineKind::Modified && !row.left_intraline.is_empty() {
                saw_intraline = true;
            }
        }
        assert!(saw_padding);
        assert!(saw_intraline);
        dt.clear_display_index();
        dt.session.close();
        assert_eq!(dt.session.memory_usage().reserved_bytes, 0);
    }

    #[test]
    fn b_a3_03_compressed_index_budget_enforcement_many_lines_and_recovery() {
        // 1. 20,000 identical lines -> compressed to 1 single segment (<= 64 bytes)!
        let big = "共通行データ_日本語_0123456789\n".repeat(20_000);
        let mut app = App::new();
        let d1 = app.create_document(&big).unwrap();
        let d2 = app.create_document(&big).unwrap();
        let v1 = app.add_view(d1, Mode::Text).unwrap();
        let v2 = app.add_view(d2, Mode::Text).unwrap();

        let mut session = DiffSession::new(
            DiffSideSource::AppView {
                view: v1,
                read_only: false,
            },
            DiffSideSource::AppView {
                view: v2,
                read_only: false,
            },
            DiffOptions::default(),
        );
        session.run_compare_sync(&app).unwrap();
        let mut dt = DiffTabState::new(
            session,
            DiffSideMeta {
                label: "L".into(),
                encoding: Some(Encoding::Utf8),
                line_endings: None,
            },
            DiffSideMeta {
                label: "R".into(),
                encoding: Some(Encoding::Utf8),
                line_endings: None,
            },
        );
        dt.rebuild_visual_rows_from_latest();
        assert_eq!(dt.visual_index.total_rows(), 20_000);
        assert_eq!(
            dt.visual_index.segment_count(),
            1,
            "20,000 identical lines must compress to 1 segment"
        );
        assert!(dt.visual_index.reserved_bytes() <= 64);

        // 2. Artificial tight memory budget rejects display index BEFORE allocation,
        //    marks display_budget_exceeded, disables merge, and recovers cleanly once budget rises.
        let left_many: String = (0..400).map(|i| format!("L{i}\n")).collect();
        let right_many: String = (0..400)
            .map(|i| {
                if i % 2 == 0 {
                    format!("L{i}\n")
                } else {
                    format!("R{i}\n")
                }
            })
            .collect();
        let d3 = app.create_document(&left_many).unwrap();
        let d4 = app.create_document(&right_many).unwrap();
        let v3 = app.add_view(d3, Mode::Text).unwrap();
        let v4 = app.add_view(d4, Mode::Text).unwrap();

        let mut s2 = DiffSession::new(
            DiffSideSource::AppView {
                view: v3,
                read_only: false,
            },
            DiffSideSource::AppView {
                view: v4,
                read_only: false,
            },
            DiffOptions::default(),
        );
        s2.run_compare_sync(&app).unwrap();
        let result_reserved = s2.memory_usage().reserved_bytes;
        let (_, needed_display) =
            estimate_compressed_visual_index(s2.latest_result().unwrap()).unwrap();
        assert!(needed_display > 0);

        // Set session budget to `result_reserved + needed_display - 1` -> fail-closed!
        s2.set_session_memory_budget(result_reserved + needed_display - 1);
        let mut dt2 = DiffTabState::new(
            s2,
            DiffSideMeta {
                label: "L".into(),
                encoding: Some(Encoding::Utf8),
                line_endings: None,
            },
            DiffSideMeta {
                label: "R".into(),
                encoding: Some(Encoding::Utf8),
                line_endings: None,
            },
        );
        dt2.rebuild_visual_rows_from_latest();
        assert!(dt2.display_budget_exceeded);
        assert_eq!(dt2.visual_index.total_rows(), 0);
        assert!(
            dt2.can_gui_merge(MergeDirection::LeftToRight, &app, Language::Japanese)
                .is_err()
        );

        // Raise budget by 1 byte -> exact recovery!
        dt2.session
            .set_session_memory_budget(result_reserved + needed_display);
        dt2.rebuild_visual_rows_from_latest();
        assert!(!dt2.display_budget_exceeded);
        assert_eq!(dt2.visual_index.reserved_bytes(), needed_display);
        assert_eq!(
            dt2.session.memory_usage().reserved_bytes,
            result_reserved + needed_display
        );
        // Cross-check every single row against independent reference implementation.
        let diff2 = dt2.session.latest_result().unwrap();
        let ref2 = reference_expand_rows(diff2);
        assert_eq!(dt2.visual_index.total_rows(), ref2.len());
        for (i, &(ek, el, er)) in ref2.iter().enumerate() {
            let row = dt2.visual_index.row_at(diff2, i).unwrap();
            assert_eq!((row.kind, row.left_line, row.right_line), (ek, el, er));
        }

        // Clearing display index & closing session frees 100% of leases.
        dt2.clear_display_index();
        assert_eq!(dt2.session.memory_usage().reserved_bytes, result_reserved);
        dt2.session.close();
        assert_eq!(dt2.session.memory_usage().reserved_bytes, 0);
        assert_eq!(dt2.session.memory_usage().active_leases, 0);

        dt.clear_display_index();
        dt.session.close();
    }

    #[test]
    fn a3_sync_scroll_on_off_loop_guard_horizontal_independent_and_resize_clamp() {
        let mut s = DiffScrollState::default();
        assert!(s.sync_scroll);
        s.scroll_vertical(DiffPaneSide::Left, 10, 50);
        assert_eq!(s.visual_top_row, 10);
        assert_eq!(s.left_top_row, 10);
        assert_eq!(s.right_top_row, 10);
        assert_eq!(s.sync_events_applied, 1);

        s.scroll_horizontal(DiffPaneSide::Left, 12);
        s.scroll_horizontal(DiffPaneSide::Right, 4);
        assert_eq!(s.left_h_col, 12);
        assert_eq!(s.right_h_col, 4);

        s.toggle_sync();
        assert!(!s.sync_scroll);
        s.scroll_vertical(DiffPaneSide::Left, 5, 50);
        assert_eq!(s.left_top_row, 15);
        assert_eq!(s.right_top_row, 10);
        s.scroll_vertical(DiffPaneSide::Right, -4, 50);
        assert_eq!(s.right_top_row, 6);

        s.jump_bottom(50);
        assert_eq!(s.visual_top_row, 49);
        s.clamp_to_rows(20);
        assert_eq!(s.visual_top_row, 19);
        s.jump_top();
        assert_eq!(s.visual_top_row, 0);
    }

    #[test]
    fn a3_hunk_navigation_and_stale_hunk_id_rejection() {
        let diff_g1 = run_diff(
            "a\nb1\nc\nd1\ne\nf1\n",
            "a\nb2\nc\nd2\ne\nf2\n",
            DiffOptions::default(),
            1,
        );
        assert_eq!(diff_g1.hunks.len(), 3);
        let mut nav = DiffNavigationState::default();
        assert_eq!(nav.first(&diff_g1), Some(0));
        assert_eq!(nav.next(&diff_g1), Some(1));
        assert_eq!(nav.last(&diff_g1), Some(2));
        assert_eq!(nav.prev(&diff_g1), Some(1));
        nav.toggle_hunk_selected(&diff_g1, diff_g1.hunks[1].id);
        assert_eq!(nav.selected_hunk_ids.len(), 1);

        let diff_g2 = run_diff("a\nb1\n", "a\nb2\n", DiffOptions::default(), 2);
        assert!(nav.current_hunk(&diff_g2).is_none());
        nav.sync_for_result(&diff_g2);
        assert_eq!(nav.generation, 2);
        assert!(nav.selected_hunk_ids.is_empty());
        assert_eq!(nav.current_index, Some(0));
    }

    #[test]
    fn a3_option_precedence_exclusivity_and_gui_merge_encoding_gate() {
        let mut opts = DiffOptions::default();
        opts = apply_option_toggle(opts, DiffOptionToggle::IgnoreWhitespaceChange);
        assert!(opts.ignore_whitespace_change);
        assert!(!opts.ignore_all_whitespace);

        opts = apply_option_toggle(opts, DiffOptionToggle::IgnoreAllWhitespace);
        assert!(opts.ignore_all_whitespace);
        assert!(!opts.ignore_whitespace_change);
        assert!(!opts.ignore_trailing_whitespace);

        opts = apply_option_toggle(opts, DiffOptionToggle::RequireExactBytes);
        assert!(opts.require_exact_bytes);
        assert!(!opts.ignore_encoding_logical);
        assert!(!opts.ignore_all_whitespace);
        assert!(!opts.ignore_case);
        assert!(!opts.ignore_line_endings);
        assert!(!opts.ignore_bom);

        opts = apply_option_toggle(opts, DiffOptionToggle::IgnoreCase);
        assert!(opts.ignore_case);
        assert!(!opts.require_exact_bytes);

        // A-4 §4: All 9 encodings are safely enabled under streaming representability validation.
        assert!(is_gui_merge_allowed_for_encoding(Encoding::Utf8));
        assert!(is_gui_merge_allowed_for_encoding(Encoding::Utf8Bom));
        assert!(is_gui_merge_allowed_for_encoding(Encoding::ShiftJis));
        assert!(is_gui_merge_allowed_for_encoding(Encoding::Cp932));
        assert!(is_gui_merge_allowed_for_encoding(Encoding::EucJp));
        assert!(is_gui_merge_allowed_for_encoding(Encoding::Iso2022Jp));
        assert!(is_gui_merge_allowed_for_encoding(Encoding::Utf16Le));
        assert!(is_gui_merge_allowed_for_encoding(Encoding::Utf16Be));
        assert!(is_gui_merge_allowed_for_encoding(Encoding::Ascii));
    }

    #[test]
    fn a3_gui_merge_gate_blocks_readonly_stale_partial_and_non_utf8() {
        let mut app = App::new();
        let d1 = app.create_document("a\nLEFT\n").unwrap();
        let d2 = app.create_document("a\nRIGHT\n").unwrap();
        let v1 = app.add_view(d1, Mode::Text).unwrap();
        let v2 = app.add_view(d2, Mode::Text).unwrap();

        let mut session = DiffSession::new(
            DiffSideSource::AppView {
                view: v1,
                read_only: false,
            },
            DiffSideSource::AppView {
                view: v2,
                read_only: true,
            },
            DiffOptions::default(),
        );
        session.run_compare_sync(&app).unwrap();
        let mut dt = DiffTabState::new(
            session,
            DiffSideMeta {
                label: "L".into(),
                encoding: Some(Encoding::Utf8),
                line_endings: None,
            },
            DiffSideMeta {
                label: "R".into(),
                encoding: Some(Encoding::Utf8),
                line_endings: None,
            },
        );
        dt.rebuild_visual_rows_from_latest();

        assert!(
            dt.can_gui_merge(MergeDirection::LeftToRight, &app, Language::Japanese)
                .is_err()
        );
        assert!(
            dt.can_gui_merge(MergeDirection::RightToLeft, &app, Language::Japanese)
                .is_ok()
        );

        app.dispatch(
            v1,
            crate::CommandId::ReplaceSelection,
            crate::CommandArgs::Text("X".into()),
        )
        .unwrap();
        assert!(
            dt.can_gui_merge(MergeDirection::RightToLeft, &app, Language::Japanese)
                .is_err()
        );
        dt.clear_display_index();
        dt.session.close();
    }
}
