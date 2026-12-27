//! Phase 8-8-7: what a Vi command does to a document, computed without changing it.
//!
//! [`plan`] turns a parsed [`ViCommand`] and the current state into a [`Plan`]: text edits
//! (original coordinates, sorted, non-overlapping; the GUI applies them as one undo step with
//! a revision check), the cursor afterwards, the mode, the internal register and any work for
//! the GUI that reuses an existing editor feature ([`Effect`]: undo/redo, indentation, search,
//! a new line with auto-indent, a caret on every rectangle row). The register is the Vi
//! register only: nothing here reads or writes the system clipboard.
//!
//! Size limits: a register (and so a delete, change or yank) holds at most
//! [`MAX_REGISTER_BYTES`]; a put repeats at most up to that size; word scans stop at
//! [`crate::vi::MAX_SCAN_GRAPHEMES`]. A refused command returns no edit and a [`Notice`].

use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;

use crate::multicursor::MAX_SELECTIONS;
use crate::vi::{
    at_column, clamp_normal, cluster_at, cluster_left, cluster_right, find_in_line,
    first_non_blank, is_blank_at, is_word_end, last_cluster_start, word_backward, word_end,
    word_forward,
};
use crate::vi_parse::{InsertAt, Motion, Operator, ViCommand, ViMode, VisualOp};
use crate::{BytePos, Column, Edit, EditError, LineIndex, Rectangle, Selection, Snapshot};

/// Largest text the Vi register holds (and so the largest delete, change, yank or put).
pub const MAX_REGISTER_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RegisterKind {
    Chars,
    /// Whole lines; the text ends with a line ending.
    Lines,
    /// Rectangle rows joined with `\n` (no line ending at the end).
    Block,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Register {
    pub text: String,
    pub kind: RegisterKind,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FindSpec {
    pub target: String,
    pub forward: bool,
    pub till: bool,
}

pub struct Context<'a> {
    pub snapshot: &'a Snapshot,
    /// The Vi cursor (in NORMAL: the caret; in VISUAL: the moving end).
    pub cursor: BytePos,
    /// The other end of a VISUAL selection (equal to `cursor` otherwise).
    pub anchor: BytePos,
    pub mode: ViMode,
    pub tab_width: usize,
    /// Text rows on screen (for `Ctrl+f` and the like); at least 1.
    pub page_rows: usize,
    /// The display column `j` / `k` keep (`usize::MAX` after `$`).
    pub want_column: Option<usize>,
    pub last_find: Option<&'a FindSpec>,
    pub register: Option<&'a Register>,
    /// The document's line ending, for a linewise register taken from a last line that has
    /// none.
    pub line_ending: &'a str,
}

/// Where the cursor goes, resolved on the document after the edits ([`resolve_cursor`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CursorTarget {
    /// A byte position after the edits.
    At(BytePos),
    /// A byte position after the edits, moved onto the last cluster of its line if it is past
    /// it (NORMAL rule).
    Clamped(BytePos),
    /// The first non-blank of a line after the edits (clamped to the last line).
    FirstNonBlank(LineIndex),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Notice {
    /// `:` (Ex commands are not implemented).
    Ex,
    Unsupported(String),
    /// A word motion stopped at the scan limit.
    ScanLimit,
    /// The text is larger than [`MAX_REGISTER_BYTES`]; nothing was changed.
    TooLarge,
    /// `p` with an empty register.
    RegisterEmpty,
    /// A rectangle put would need lines past the end of the document.
    PutPastEnd,
    /// `*` / `#` without a word under the cursor.
    NoWord,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Effect {
    None,
    Undo(usize),
    Redo(usize),
    /// Indent (or unindent) the lines with the editor's own command, then put the cursor on
    /// the first non-blank of `lines.start`.
    Indent {
        lines: Range<LineIndex>,
        unindent: bool,
    },
    /// A new line below or above the cursor's line with the editor's own newline (auto
    /// indentation), then INSERT.
    OpenLine {
        below: bool,
    },
    Search {
        backward: bool,
    },
    SearchNext {
        reverse: bool,
    },
    SearchWord {
        word: String,
        backward: bool,
    },
    /// After the edits, a caret on each line of `rows` at display `column` (the editor's
    /// multi-caret typing), then INSERT.
    BlockInsert {
        rows: Range<LineIndex>,
        column: usize,
    },
    Notice(Notice),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Plan {
    pub edits: Vec<(Range<BytePos>, String)>,
    pub cursor: CursorTarget,
    /// The VISUAL anchor afterwards (only meaningful while staying in a VISUAL mode).
    pub anchor: BytePos,
    pub mode: ViMode,
    /// A new register content (`None`: unchanged).
    pub register: Option<Register>,
    pub want_column: Option<usize>,
    pub last_find: Option<FindSpec>,
    pub effect: Effect,
}

impl Plan {
    fn stay(ctx: &Context<'_>) -> Self {
        Self {
            edits: Vec::new(),
            cursor: CursorTarget::At(ctx.cursor),
            anchor: ctx.anchor,
            mode: ctx.mode,
            register: None,
            want_column: ctx.want_column,
            last_find: ctx.last_find.cloned(),
            effect: Effect::None,
        }
    }

    fn notice(ctx: &Context<'_>, notice: Notice) -> Self {
        Self {
            effect: Effect::Notice(notice),
            ..Self::stay(ctx)
        }
    }
}

/// Phase 8-8-7-R2 (R1-IA-01): the carets a VISUAL BLOCK insert (`I`), append (`A`) or change
/// (`c`) enters INSERT with: one per row of `rows`, at display `column`, on the text after
/// `edits` (the deletion of `c`; none for `I` and `A`), planned on `snapshot` before anything
/// is committed. All or nothing: the rows must be within the text and at most
/// [`MAX_SELECTIONS`], and every row must have its caret; otherwise the whole command is
/// refused. The edits are applied only to a copy of the text (`Snapshot::with_edits`).
pub fn block_carets(
    snapshot: &Snapshot,
    edits: &[(Range<BytePos>, String)],
    rows: &Range<LineIndex>,
    column: usize,
    tab_width: usize,
) -> Result<Vec<Selection>, EditError> {
    let count = rows
        .end
        .0
        .checked_sub(rows.start.0)
        .ok_or(EditError::InvalidRange)?;
    if count == 0 {
        return Err(EditError::InvalidRange);
    }
    if count > MAX_SELECTIONS {
        return Err(EditError::SizeLimit);
    }
    let edited;
    let text = if edits.is_empty() {
        snapshot
    } else {
        edited = snapshot.with_edits(
            edits
                .iter()
                .map(|(range, replacement)| Edit {
                    range: range.clone(),
                    replacement: replacement.clone(),
                })
                .collect(),
        )?;
        &edited
    };
    if rows.end.0 > text.line_count() {
        return Err(EditError::OutOfBounds);
    }
    let mut carets = Vec::with_capacity(count);
    for line in rows.start.0..rows.end.0 {
        carets.push(Selection::caret(at_column(
            text,
            LineIndex(line),
            column,
            tab_width,
        )?));
    }
    Ok(carets)
}

/// The cursor position on the document after the edits.
pub fn resolve_cursor(
    after: &Snapshot,
    target: CursorTarget,
    mode: ViMode,
) -> Result<BytePos, EditError> {
    let len = BytePos(after.byte_len());
    match target {
        CursorTarget::At(pos) => {
            let pos = pos.min(len);
            if mode == ViMode::Normal {
                clamp_normal(after, pos)
            } else {
                Ok(pos)
            }
        }
        CursorTarget::Clamped(pos) => clamp_normal(after, pos.min(len)),
        CursorTarget::FirstNonBlank(line) => {
            let line = LineIndex(line.0.min(after.line_count().saturating_sub(1)));
            let pos = first_non_blank(after, line)?;
            if mode == ViMode::Normal {
                clamp_normal(after, pos)
            } else {
                Ok(pos)
            }
        }
    }
}

/// A position after `edits` (sorted, non-overlapping) for `pre`, which is not inside an
/// edit: shifted by the size change of the edits that end at or before it.
pub fn shift(edits: &[(Range<BytePos>, String)], pre: BytePos) -> BytePos {
    let mut pos = pre.0 as isize;
    for (range, text) in edits {
        if range.end <= pre {
            pos += text.len() as isize - (range.end.0 - range.start.0) as isize;
        }
    }
    BytePos(pos.max(0) as usize)
}

struct MotionResult {
    pos: BytePos,
    linewise: bool,
    inclusive: bool,
    want: Option<usize>,
    /// `f` and the like found nothing, or `j` at the last line: no move, no operation.
    failed: bool,
    truncated: bool,
    find: Option<FindSpec>,
}

fn column_of(snapshot: &Snapshot, pos: BytePos, tab_width: usize) -> Result<usize, EditError> {
    Ok(snapshot.logical_column(pos, tab_width)?.0)
}

fn line_of(snapshot: &Snapshot, pos: BytePos) -> Result<usize, EditError> {
    Ok(snapshot.byte_to_line(pos)?.0)
}

fn last_line(snapshot: &Snapshot) -> usize {
    snapshot.line_count().saturating_sub(1)
}

/// The last line Vi counts: the empty line after a final line ending is not one (it exists
/// in the editor, so a caret already there stays usable, but counts and `G` stop before it).
fn last_vi_line(snapshot: &Snapshot) -> usize {
    let last = last_line(snapshot);
    if last > 0
        && snapshot
            .line_range(LineIndex(last), false)
            .is_ok_and(|body| body.is_empty())
    {
        last - 1
    } else {
        last
    }
}

fn count_or(count: Option<usize>, default: usize) -> usize {
    count.unwrap_or(default).max(1)
}

fn vertical(
    ctx: &Context<'_>,
    delta: isize,
    for_operator: bool,
) -> Result<MotionResult, EditError> {
    let s = ctx.snapshot;
    let line = line_of(s, ctx.cursor)?;
    let target = if delta < 0 {
        line.saturating_sub(delta.unsigned_abs())
    } else {
        line.saturating_add(delta as usize)
            .min(last_vi_line(s).max(line))
    };
    let want = match ctx.want_column {
        Some(want) => want,
        None => column_of(s, ctx.cursor, ctx.tab_width)?,
    };
    let mut pos = at_column(s, LineIndex(target), want, ctx.tab_width)?;
    if !for_operator && ctx.mode != ViMode::Insert {
        pos = clamp_normal(s, pos)?;
    }
    Ok(MotionResult {
        pos,
        linewise: true,
        inclusive: false,
        want: Some(want),
        failed: target == line && delta != 0 && for_operator,
        truncated: false,
        find: None,
    })
}

fn to_line(ctx: &Context<'_>, line: usize) -> Result<MotionResult, EditError> {
    let s = ctx.snapshot;
    let line = line.min(last_vi_line(s));
    Ok(MotionResult {
        pos: first_non_blank(s, LineIndex(line))?,
        linewise: true,
        inclusive: false,
        want: None,
        failed: false,
        truncated: false,
        find: None,
    })
}

fn charwise(pos: BytePos, inclusive: bool) -> MotionResult {
    MotionResult {
        pos,
        linewise: false,
        inclusive,
        want: None,
        failed: false,
        truncated: false,
        find: None,
    }
}

fn motion_target(
    ctx: &Context<'_>,
    motion: &Motion,
    count: Option<usize>,
    op: Option<Operator>,
) -> Result<MotionResult, EditError> {
    let s = ctx.snapshot;
    let n = count_or(count, 1);
    let for_operator = op.is_some();
    let visual = ctx.mode.is_visual();
    let cursor = ctx.cursor;
    let page = ctx.page_rows.max(1);
    Ok(match motion {
        Motion::Left => charwise(cluster_left(s, cursor, n)?, false),
        Motion::Right => charwise(cluster_right(s, cursor, n, for_operator)?, false),
        Motion::Up => vertical(ctx, -(n as isize), for_operator)?,
        Motion::Down => vertical(ctx, n as isize, for_operator)?,
        Motion::PageDown => vertical(ctx, (page * n) as isize, for_operator)?,
        Motion::PageUp => vertical(ctx, -((page * n) as isize), for_operator)?,
        Motion::HalfPageDown => vertical(ctx, ((page / 2).max(1) * n) as isize, for_operator)?,
        Motion::HalfPageUp => vertical(ctx, -(((page / 2).max(1) * n) as isize), for_operator)?,
        Motion::WordForward(big) => {
            // `cw` on a word changes to its end (like `ce`), not up to the next word.
            if op == Some(Operator::Change) && !is_blank_at(s, cursor)? {
                let scanned = if is_word_end(s, cursor, *big)? {
                    if n == 1 {
                        crate::vi::Scanned {
                            pos: cursor,
                            truncated: false,
                        }
                    } else {
                        word_end(s, cursor, n - 1, *big)?
                    }
                } else {
                    word_end(s, cursor, n, *big)?
                };
                let mut result = charwise(scanned.pos, true);
                result.truncated = scanned.truncated;
                return Ok(result);
            }
            let scanned = word_forward(s, cursor, n, *big)?;
            let mut pos = scanned.pos;
            // With an operator, a word motion that ends on a later line stops at the end of
            // the previous line (the line ending is not taken), as in Vi.
            if for_operator {
                let start_line = line_of(s, cursor)?;
                let target_line = line_of(s, pos)?;
                if target_line > start_line && pos <= first_non_blank(s, LineIndex(target_line))? {
                    pos = s.line_range(LineIndex(target_line - 1), false)?.end;
                }
            }
            let mut result = charwise(pos, false);
            result.truncated = scanned.truncated;
            result
        }
        Motion::WordBackward(big) => {
            let scanned = word_backward(s, cursor, n, *big)?;
            let mut result = charwise(scanned.pos, false);
            result.truncated = scanned.truncated;
            result
        }
        Motion::WordEnd(big) => {
            let scanned = word_end(s, cursor, n, *big)?;
            let mut result = charwise(scanned.pos, true);
            result.truncated = scanned.truncated;
            result
        }
        Motion::LineStart => charwise(s.line_range(s.byte_to_line(cursor)?, false)?.start, false),
        Motion::FirstNonBlank => charwise(first_non_blank(s, s.byte_to_line(cursor)?)?, false),
        Motion::LineEnd => {
            let line = LineIndex((line_of(s, cursor)? + n - 1).min(last_line(s)));
            let mut result = if for_operator {
                charwise(s.line_range(line, false)?.end, false)
            } else {
                charwise(last_cluster_start(s, line)?, visual)
            };
            result.want = Some(usize::MAX);
            result
        }
        Motion::FirstLine => to_line(ctx, count.map_or(0, |c| c - 1))?,
        Motion::LastLine => to_line(ctx, count.map_or(last_vi_line(s), |c| c - 1))?,
        Motion::NextLineStart => {
            let line = line_of(s, cursor)?;
            let mut result = to_line(ctx, line.saturating_add(n))?;
            result.failed = for_operator && line >= last_vi_line(s);
            result
        }
        Motion::PrevLineStart => {
            let line = line_of(s, cursor)?;
            let mut result = to_line(ctx, line.saturating_sub(n))?;
            result.failed = for_operator && line == 0;
            result
        }
        Motion::Find {
            target,
            forward,
            till,
        } => find_motion(
            ctx,
            FindSpec {
                target: target.clone(),
                forward: *forward,
                till: *till,
            },
            n,
            false,
        )?,
        Motion::RepeatFind { reverse } => {
            let Some(last) = ctx.last_find else {
                let mut result = charwise(cursor, false);
                result.failed = true;
                return Ok(result);
            };
            let spec = FindSpec {
                forward: last.forward != *reverse,
                ..last.clone()
            };
            let mut result = find_motion(ctx, spec, n, true)?;
            result.find = Some(last.clone());
            result
        }
        Motion::MatchingBracket => match crate::ops::matching_bracket(s, cursor)? {
            Some((_, partner)) => charwise(partner.start, true),
            None => {
                let mut result = charwise(cursor, true);
                result.failed = true;
                result
            }
        },
    })
}

fn find_motion(
    ctx: &Context<'_>,
    spec: FindSpec,
    count: usize,
    repeat: bool,
) -> Result<MotionResult, EditError> {
    let s = ctx.snapshot;
    // A repeated `t` / `T` starts one cluster further, or it would stay where it is.
    let mut from = ctx.cursor;
    if repeat && spec.till {
        let line = s.byte_to_line(from)?;
        let body = s.line_range(line, false)?;
        if spec.forward {
            if let Some(next) = s.next_grapheme(from)?
                && next <= body.end
            {
                from = next;
            }
        } else if from > body.start
            && let Some(previous) = s.previous_grapheme(from)?
        {
            from = previous;
        }
    }
    let found = find_in_line(s, from, &spec.target, spec.forward, spec.till, count)?;
    let mut result = charwise(found.unwrap_or(ctx.cursor), spec.forward);
    result.failed = found.is_none();
    result.find = Some(spec);
    Ok(result)
}

/// The byte range a charwise or linewise motion covers from the cursor, and whether it is
/// linewise.
fn motion_range(
    ctx: &Context<'_>,
    target: &MotionResult,
) -> Result<(Range<BytePos>, bool), EditError> {
    let s = ctx.snapshot;
    if target.linewise {
        let a = line_of(s, ctx.cursor)?;
        let b = line_of(s, target.pos)?;
        return Ok((line_span(s, a.min(b), a.max(b))?, true));
    }
    let (start, end) = if target.pos >= ctx.cursor {
        (ctx.cursor, target.pos)
    } else {
        (target.pos, ctx.cursor)
    };
    let end = if target.inclusive && target.pos >= ctx.cursor {
        cluster_at(s, end)?.end.max(end)
    } else {
        end
    };
    Ok((start..end, false))
}

/// Whole lines `first..=last` with their line endings. When `last` is the last line and has
/// no line ending, the line ending before `first` is taken instead (so no empty line stays).
fn line_span(s: &Snapshot, first: usize, last: usize) -> Result<Range<BytePos>, EditError> {
    let start = s.line_range(LineIndex(first), true)?.start;
    let end = s.line_range(LineIndex(last), true)?.end;
    let body_end = s.line_range(LineIndex(last), false)?.end;
    if end == body_end && first > 0 {
        let before = s.line_range(LineIndex(first - 1), false)?.end;
        return Ok(before..end);
    }
    Ok(start..end)
}

/// The register text of whole lines `first..=last` (always ending with a line ending).
fn lines_text(ctx: &Context<'_>, first: usize, last: usize) -> Result<Option<String>, EditError> {
    let s = ctx.snapshot;
    let start = s.line_range(LineIndex(first), true)?.start;
    let end = s.line_range(LineIndex(last), true)?.end;
    if end.0 - start.0 > MAX_REGISTER_BYTES {
        return Ok(None);
    }
    let mut text = s.text(start..end)?;
    if end == s.line_range(LineIndex(last), false)?.end {
        text.push_str(ctx.line_ending);
    }
    Ok(Some(text))
}

fn range_text(ctx: &Context<'_>, range: &Range<BytePos>) -> Result<Option<String>, EditError> {
    if range.end.0 - range.start.0 > MAX_REGISTER_BYTES {
        return Ok(None);
    }
    Ok(Some(ctx.snapshot.text(range.clone())?))
}

/// Runs `op` on whole lines `first..=last`.
fn operate_lines(
    ctx: &Context<'_>,
    op: Operator,
    first: usize,
    last: usize,
) -> Result<Plan, EditError> {
    let s = ctx.snapshot;
    if matches!(op, Operator::Indent | Operator::Unindent) {
        return Ok(Plan {
            mode: ViMode::Normal,
            want_column: None,
            effect: Effect::Indent {
                lines: LineIndex(first)..LineIndex(last + 1),
                unindent: op == Operator::Unindent,
            },
            ..Plan::stay(ctx)
        });
    }
    let Some(text) = lines_text(ctx, first, last)? else {
        return Ok(Plan::notice(ctx, Notice::TooLarge));
    };
    let register = Some(Register {
        text,
        kind: RegisterKind::Lines,
    });
    match op {
        Operator::Yank => Ok(Plan {
            register,
            mode: ViMode::Normal,
            cursor: CursorTarget::At(if ctx.mode.is_visual() {
                s.line_range(LineIndex(first), false)?.start
            } else {
                ctx.cursor
            }),
            ..Plan::stay(ctx)
        }),
        Operator::Delete => {
            let range = line_span(s, first, last)?;
            let after_line = if range.end.0 == s.byte_len()
                && first > 0
                && range.start < s.line_range(LineIndex(first), true)?.start
            {
                first - 1
            } else {
                first
            };
            Ok(Plan {
                edits: vec![(range, String::new())],
                register,
                mode: ViMode::Normal,
                cursor: CursorTarget::FirstNonBlank(LineIndex(after_line)),
                want_column: None,
                ..Plan::stay(ctx)
            })
        }
        Operator::Change => {
            // `cc` keeps the indentation of the first line and the last line ending.
            let start = first_non_blank(s, LineIndex(first))?;
            let end = s.line_range(LineIndex(last), false)?.end;
            Ok(Plan {
                edits: vec![(start..end, String::new())],
                register,
                mode: ViMode::Insert,
                cursor: CursorTarget::At(start),
                want_column: None,
                ..Plan::stay(ctx)
            })
        }
        Operator::Indent | Operator::Unindent => unreachable!("handled above"),
    }
}

fn operate_range(
    ctx: &Context<'_>,
    op: Operator,
    range: Range<BytePos>,
) -> Result<Plan, EditError> {
    if matches!(op, Operator::Indent | Operator::Unindent) {
        let s = ctx.snapshot;
        let first = line_of(s, range.start)?;
        let last = line_of(s, range.end)?;
        return operate_lines(ctx, op, first, last);
    }
    let Some(text) = range_text(ctx, &range)? else {
        return Ok(Plan::notice(ctx, Notice::TooLarge));
    };
    let register = Some(Register {
        text,
        kind: RegisterKind::Chars,
    });
    Ok(match op {
        Operator::Yank => Plan {
            register,
            mode: ViMode::Normal,
            cursor: CursorTarget::Clamped(range.start),
            ..Plan::stay(ctx)
        },
        Operator::Delete => Plan {
            edits: vec![(range.clone(), String::new())],
            register,
            mode: ViMode::Normal,
            cursor: CursorTarget::Clamped(range.start),
            want_column: None,
            ..Plan::stay(ctx)
        },
        Operator::Change => Plan {
            edits: vec![(range.clone(), String::new())],
            register,
            mode: ViMode::Insert,
            cursor: CursorTarget::At(range.start),
            want_column: None,
            ..Plan::stay(ctx)
        },
        Operator::Indent | Operator::Unindent => unreachable!("handled above"),
    })
}

/// The rectangle of a VISUAL BLOCK selection (both ends' clusters included).
pub fn block_rectangle(
    snapshot: &Snapshot,
    anchor: BytePos,
    cursor: BytePos,
    tab_width: usize,
) -> Result<Rectangle, EditError> {
    let ends = [anchor, cursor];
    let mut left = usize::MAX;
    let mut right = 0usize;
    let mut top = usize::MAX;
    let mut bottom = 0usize;
    for pos in ends {
        let line = line_of(snapshot, pos)?;
        top = top.min(line);
        bottom = bottom.max(line);
        let start = column_of(snapshot, pos, tab_width)?;
        let cluster = cluster_at(snapshot, pos)?;
        let end = if cluster.is_empty() {
            start + 1
        } else {
            column_of(snapshot, cluster.end, tab_width)?.max(start + 1)
        };
        left = left.min(start);
        right = right.max(end);
    }
    Ok(Rectangle {
        rows: LineIndex(top)..LineIndex(bottom + 1),
        columns: Column(left)..Column(right),
    })
}

fn rectangle_edits(
    snapshot: &Snapshot,
    rect: &Rectangle,
    tab_width: usize,
    rows: &[String],
) -> Result<Vec<(Range<BytePos>, String)>, EditError> {
    let transaction = rect.replacement_transaction(snapshot, tab_width, |row| {
        rows.get(row).map_or("", String::as_str)
    })?;
    Ok(transaction
        .edits
        .into_iter()
        .map(|edit| (edit.range, edit.replacement))
        .collect())
}

/// The VISUAL (charwise) selection: both ends' clusters included; at a line end the line
/// ending is included.
fn visual_range(ctx: &Context<'_>) -> Result<Range<BytePos>, EditError> {
    let s = ctx.snapshot;
    let start = ctx.anchor.min(ctx.cursor);
    let last = ctx.anchor.max(ctx.cursor);
    let cluster = cluster_at(s, last)?;
    let end = if cluster.is_empty() {
        s.line_range(s.byte_to_line(last)?, true)?.end
    } else {
        cluster.end
    };
    Ok(start..end)
}

/// The editor selection that shows the VISUAL selection (`anchor`, `head`).
pub fn visual_selection(
    snapshot: &Snapshot,
    mode: ViMode,
    anchor: BytePos,
    cursor: BytePos,
) -> Result<(BytePos, BytePos), EditError> {
    match mode {
        ViMode::VisualLine => {
            let a = line_of(snapshot, anchor)?;
            let c = line_of(snapshot, cursor)?;
            let (first, last) = (a.min(c), a.max(c));
            let start = snapshot.line_range(LineIndex(first), true)?.start;
            let end = snapshot.line_range(LineIndex(last), true)?.end;
            Ok(if c >= a { (start, end) } else { (end, start) })
        }
        _ => {
            let start = anchor.min(cursor);
            let last = anchor.max(cursor);
            let cluster = cluster_at(snapshot, last)?;
            let end = if cluster.is_empty() {
                snapshot.line_range(snapshot.byte_to_line(last)?, true)?.end
            } else {
                cluster.end
            };
            Ok(if cursor >= anchor {
                (start, end)
            } else {
                (end, start)
            })
        }
    }
}

fn toggle_case(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_lowercase() {
            out.extend(c.to_uppercase());
        } else if c.is_uppercase() {
            out.extend(c.to_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

fn transform(text: &str, op: &VisualOp) -> String {
    match op {
        VisualOp::Upper => text.to_uppercase(),
        VisualOp::Lower => text.to_lowercase(),
        _ => toggle_case(text),
    }
}

/// `J`: joins lines `first..=last` (at least two), as in Vi: the line ending and the next
/// line's leading blanks become one space (none before an empty line or a `)`, or after a
/// line that already ends with a blank).
fn join_lines(ctx: &Context<'_>, first: usize, last: usize) -> Result<Plan, EditError> {
    let s = ctx.snapshot;
    let last = last.min(last_line(s));
    if last <= first {
        return Ok(Plan::stay(ctx));
    }
    let mut edits = Vec::with_capacity(last - first);
    let mut joint = ctx.cursor;
    for line in first..last {
        let body = s.line_range(LineIndex(line), false)?;
        let next = first_non_blank(s, LineIndex(line + 1))?;
        let next_body = s.line_range(LineIndex(line + 1), false)?;
        let next_cluster = cluster_at(s, next)?;
        let next_empty = next >= next_body.end;
        let before_close = s.text(next_cluster)? == ")";
        let ends_blank = body.end > body.start
            && is_blank_at(s, s.previous_grapheme(body.end)?.unwrap_or(body.start))?;
        let space = if next_empty || before_close || ends_blank {
            ""
        } else {
            " "
        };
        joint = body.end;
        edits.push((body.end..next, space.to_owned()));
    }
    let cursor = shift(&edits, joint);
    Ok(Plan {
        edits,
        cursor: CursorTarget::Clamped(cursor),
        mode: ViMode::Normal,
        want_column: None,
        ..Plan::stay(ctx)
    })
}

fn repeat_text(text: &str, count: usize) -> Option<String> {
    let total = text.len().checked_mul(count)?;
    if total > MAX_REGISTER_BYTES {
        return None;
    }
    Some(text.repeat(count))
}

fn put(ctx: &Context<'_>, before: bool, count: usize) -> Result<Plan, EditError> {
    let s = ctx.snapshot;
    let Some(register) = ctx.register else {
        return Ok(Plan::notice(ctx, Notice::RegisterEmpty));
    };
    let line = line_of(s, ctx.cursor)?;
    match register.kind {
        RegisterKind::Chars => {
            let Some(text) = repeat_text(&register.text, count) else {
                return Ok(Plan::notice(ctx, Notice::TooLarge));
            };
            let at = if before {
                ctx.cursor
            } else {
                cluster_at(s, ctx.cursor)?.end.max(ctx.cursor)
            };
            let last = text
                .grapheme_indices(true)
                .next_back()
                .map_or(0, |(index, _)| index);
            Ok(Plan {
                cursor: CursorTarget::Clamped(BytePos(at.0 + last)),
                edits: vec![(at..at, text)],
                mode: ViMode::Normal,
                want_column: None,
                ..Plan::stay(ctx)
            })
        }
        RegisterKind::Lines => {
            let Some(text) = repeat_text(&register.text, count) else {
                return Ok(Plan::notice(ctx, Notice::TooLarge));
            };
            let target_line = if before { line } else { line + 1 };
            if before
                || line < last_line(s)
                || s.line_range(LineIndex(line), true)?.end
                    != s.line_range(LineIndex(line), false)?.end
            {
                let at = if before {
                    s.line_range(LineIndex(line), true)?.start
                } else {
                    s.line_range(LineIndex(line), true)?.end
                };
                return Ok(Plan {
                    edits: vec![(at..at, text)],
                    cursor: CursorTarget::FirstNonBlank(LineIndex(target_line)),
                    mode: ViMode::Normal,
                    want_column: None,
                    ..Plan::stay(ctx)
                });
            }
            // After a last line without a line ending: the ending goes first.
            let end = BytePos(s.byte_len());
            let body = text
                .strip_suffix(ctx.line_ending)
                .or_else(|| text.strip_suffix('\n'))
                .unwrap_or(&text);
            let mut inserted = String::with_capacity(text.len());
            inserted.push_str(ctx.line_ending);
            inserted.push_str(body);
            Ok(Plan {
                edits: vec![(end..end, inserted)],
                cursor: CursorTarget::FirstNonBlank(LineIndex(target_line)),
                mode: ViMode::Normal,
                want_column: None,
                ..Plan::stay(ctx)
            })
        }
        RegisterKind::Block => {
            let rows: Vec<&str> = register.text.split('\n').collect();
            let mut repeated = Vec::with_capacity(rows.len());
            for row in &rows {
                let Some(row) = repeat_text(row, count) else {
                    return Ok(Plan::notice(ctx, Notice::TooLarge));
                };
                repeated.push(row);
            }
            if line + rows.len() > s.line_count() {
                return Ok(Plan::notice(ctx, Notice::PutPastEnd));
            }
            let at = if before {
                ctx.cursor
            } else {
                cluster_at(s, ctx.cursor)?.end.max(ctx.cursor)
            };
            let column = column_of(s, at, ctx.tab_width)?;
            let rect = Rectangle {
                rows: LineIndex(line)..LineIndex(line + rows.len()),
                columns: Column(column)..Column(column),
            };
            let edits = rectangle_edits(s, &rect, ctx.tab_width, &repeated)?;
            let cursor = edits.first().map_or(at, |(range, _)| range.start);
            Ok(Plan {
                edits,
                cursor: CursorTarget::Clamped(cursor),
                mode: ViMode::Normal,
                want_column: None,
                ..Plan::stay(ctx)
            })
        }
    }
}

fn visual_op(ctx: &Context<'_>, op: &VisualOp) -> Result<Plan, EditError> {
    let s = ctx.snapshot;
    let first = line_of(s, ctx.anchor.min(ctx.cursor))?;
    let last = line_of(s, ctx.anchor.max(ctx.cursor))?;
    if let VisualOp::SwapEnds = op {
        return Ok(Plan {
            cursor: CursorTarget::At(ctx.anchor),
            anchor: ctx.cursor,
            want_column: None,
            ..Plan::stay(ctx)
        });
    }
    if let VisualOp::Join = op {
        return join_lines(ctx, first, last.max(first + 1));
    }
    if let VisualOp::Indent | VisualOp::Unindent = op {
        return operate_lines(
            ctx,
            if *op == VisualOp::Indent {
                Operator::Indent
            } else {
                Operator::Unindent
            },
            first,
            last,
        );
    }
    let as_operator = |op: &VisualOp| match op {
        VisualOp::Delete => Some(Operator::Delete),
        VisualOp::Change => Some(Operator::Change),
        VisualOp::Yank => Some(Operator::Yank),
        _ => None,
    };
    match ctx.mode {
        ViMode::VisualLine => {
            if let Some(operator) = as_operator(op) {
                return operate_lines(ctx, operator, first, last);
            }
            let start = s.line_range(LineIndex(first), false)?.start;
            let end = s.line_range(LineIndex(last), false)?.end;
            transform_ranges(ctx, vec![start..end], op)
        }
        ViMode::VisualBlock => block_op(ctx, op),
        _ => {
            let range = visual_range(ctx)?;
            if let Some(operator) = as_operator(op) {
                return operate_range(ctx, operator, range);
            }
            transform_ranges(ctx, vec![range], op)
        }
    }
}

fn block_op(ctx: &Context<'_>, op: &VisualOp) -> Result<Plan, EditError> {
    let s = ctx.snapshot;
    let rect = block_rectangle(s, ctx.anchor, ctx.cursor, ctx.tab_width)?;
    let top_left = |s: &Snapshot| -> Result<BytePos, EditError> {
        at_column(s, rect.rows.start, rect.columns.start.0, ctx.tab_width)
    };
    match op {
        VisualOp::Yank | VisualOp::Delete | VisualOp::Change => {
            // Phase 8-8-7-R1 (IA-05): a row of the copy takes at least one byte per
            // `max(tab_width, 2)` cells of its width (a tab is one byte over up to `tab_width`
            // cells, a wide character three bytes over two, anything else at least one byte a
            // cell, padding one) plus its line break: a block surely over the register limit is
            // refused before anything is copied.
            let row_count = rect.rows.end.0.saturating_sub(rect.rows.start.0);
            let width = rect.columns.end.0.saturating_sub(rect.columns.start.0);
            let per_row = width / ctx.tab_width.max(2) + 1;
            if row_count.saturating_mul(per_row) > MAX_REGISTER_BYTES + 1 {
                return Ok(Plan::notice(ctx, Notice::TooLarge));
            }
            let rows = rect.copy(s, ctx.tab_width)?;
            let size: usize = rows.iter().map(|row| row.len() + 1).sum();
            if size > MAX_REGISTER_BYTES {
                return Ok(Plan::notice(ctx, Notice::TooLarge));
            }
            let register = Some(Register {
                text: rows.join("\n"),
                kind: RegisterKind::Block,
            });
            let start = top_left(s)?;
            if *op == VisualOp::Yank {
                return Ok(Plan {
                    register,
                    mode: ViMode::Normal,
                    cursor: CursorTarget::Clamped(start),
                    ..Plan::stay(ctx)
                });
            }
            let edits = rectangle_edits(s, &rect, ctx.tab_width, &[])?;
            let cursor = shift(&edits, start);
            if *op == VisualOp::Delete {
                return Ok(Plan {
                    edits,
                    register,
                    mode: ViMode::Normal,
                    cursor: CursorTarget::Clamped(cursor),
                    want_column: None,
                    ..Plan::stay(ctx)
                });
            }
            Ok(Plan {
                edits,
                register,
                mode: ViMode::Insert,
                cursor: CursorTarget::At(cursor),
                want_column: None,
                effect: Effect::BlockInsert {
                    rows: rect.rows.clone(),
                    column: rect.columns.start.0,
                },
                ..Plan::stay(ctx)
            })
        }
        VisualOp::BlockInsert(append) => {
            let column = if *append {
                rect.columns.end.0
            } else {
                rect.columns.start.0
            };
            Ok(Plan {
                mode: ViMode::Insert,
                cursor: CursorTarget::At(top_left(s)?),
                want_column: None,
                effect: Effect::BlockInsert {
                    rows: rect.rows.clone(),
                    column,
                },
                ..Plan::stay(ctx)
            })
        }
        VisualOp::Upper | VisualOp::Lower | VisualOp::ToggleCase => {
            let mut ranges = Vec::new();
            for line in rect.rows.start.0..rect.rows.end.0 {
                ranges.push(rect.row_byte_range(s, LineIndex(line), ctx.tab_width)?);
            }
            transform_ranges(ctx, ranges, op)
        }
        _ => Ok(Plan::stay(ctx)),
    }
}

fn transform_ranges(
    ctx: &Context<'_>,
    ranges: Vec<Range<BytePos>>,
    op: &VisualOp,
) -> Result<Plan, EditError> {
    let total: usize = ranges.iter().map(|r| r.end.0 - r.start.0).sum();
    if total > MAX_REGISTER_BYTES {
        return Ok(Plan::notice(ctx, Notice::TooLarge));
    }
    let start = ranges.first().map_or(ctx.cursor, |r| r.start);
    let mut edits = Vec::with_capacity(ranges.len());
    for range in ranges {
        if range.is_empty() {
            continue;
        }
        let text = ctx.snapshot.text(range.clone())?;
        let new = transform(&text, op);
        if new != text {
            edits.push((range, new));
        }
    }
    Ok(Plan {
        edits,
        mode: ViMode::Normal,
        cursor: CursorTarget::Clamped(start),
        want_column: None,
        ..Plan::stay(ctx)
    })
}

/// What `command` does now. Commands that change the text must be checked against
/// read-only views and IME composition by the caller *before* this runs
/// ([`ViCommand::modifies`]).
pub fn plan(ctx: &Context<'_>, command: &ViCommand) -> Result<Plan, EditError> {
    let s = ctx.snapshot;
    let cursor = ctx.cursor;
    match command {
        ViCommand::Move { motion, count } => {
            let target = motion_target(ctx, motion, *count, None)?;
            if target.failed {
                return Ok(Plan {
                    last_find: target.find.or(ctx.last_find.cloned()),
                    ..Plan::stay(ctx)
                });
            }
            Ok(Plan {
                cursor: if ctx.mode.is_visual() {
                    CursorTarget::At(target.pos)
                } else {
                    CursorTarget::Clamped(target.pos)
                },
                want_column: target.want,
                last_find: target.find.or(ctx.last_find.cloned()),
                effect: if target.truncated {
                    Effect::Notice(Notice::ScanLimit)
                } else {
                    Effect::None
                },
                ..Plan::stay(ctx)
            })
        }
        ViCommand::Operate { op, motion, count } => {
            let target = motion_target(ctx, motion, *count, Some(*op))?;
            if target.truncated {
                return Ok(Plan::notice(ctx, Notice::ScanLimit));
            }
            if target.failed {
                return Ok(Plan {
                    last_find: target.find.or(ctx.last_find.cloned()),
                    ..Plan::stay(ctx)
                });
            }
            let (range, linewise) = motion_range(ctx, &target)?;
            let mut plan = if linewise {
                let a = line_of(s, cursor)?;
                let b = line_of(s, target.pos)?;
                operate_lines(ctx, *op, a.min(b), a.max(b))?
            } else {
                if range.is_empty() && *op != Operator::Change {
                    return Ok(Plan::stay(ctx));
                }
                operate_range(ctx, *op, range)?
            };
            if target.find.is_some() {
                plan.last_find = target.find;
            }
            Ok(plan)
        }
        ViCommand::OperateLines { op, count } => {
            let first = line_of(s, cursor)?;
            let last = (first + count_or(*count, 1) - 1).min(last_vi_line(s).max(first));
            operate_lines(ctx, *op, first, last)
        }
        ViCommand::Insert(at) => {
            let line = s.byte_to_line(cursor)?;
            let pos = match at {
                InsertAt::Before => cursor,
                InsertAt::After => cluster_at(s, cursor)?.end.max(cursor),
                InsertAt::LineStart => first_non_blank(s, line)?,
                InsertAt::LineEnd => s.line_range(line, false)?.end,
                InsertAt::LineBelow | InsertAt::LineAbove => {
                    return Ok(Plan {
                        mode: ViMode::Insert,
                        want_column: None,
                        effect: Effect::OpenLine {
                            below: *at == InsertAt::LineBelow,
                        },
                        ..Plan::stay(ctx)
                    });
                }
            };
            Ok(Plan {
                cursor: CursorTarget::At(pos),
                mode: ViMode::Insert,
                want_column: None,
                ..Plan::stay(ctx)
            })
        }
        ViCommand::DeleteChars { count, before } => {
            let n = count_or(*count, 1);
            let range = if *before {
                cluster_left(s, cursor, n)?..cursor
            } else {
                cursor..cluster_right(s, cursor, n, true)?
            };
            if range.is_empty() {
                return Ok(Plan::stay(ctx));
            }
            operate_range(ctx, Operator::Delete, range)
        }
        ViCommand::Substitute { count } => {
            let range = cursor..cluster_right(s, cursor, count_or(*count, 1), true)?;
            operate_range(ctx, Operator::Change, range)
        }
        ViCommand::Put { before, count } => put(ctx, *before, count_or(*count, 1)),
        ViCommand::Replace { with, count } => {
            let n = count_or(*count, 1);
            let end = cluster_right(s, cursor, n, true)?;
            // Not enough characters on the line: nothing happens, as in Vi.
            let mut clusters = 0usize;
            let mut at = cursor;
            while at < end {
                at = s.next_grapheme(at)?.unwrap_or(end);
                clusters += 1;
            }
            if clusters < n || with.contains(['\r', '\n']) {
                return Ok(Plan::stay(ctx));
            }
            let Some(text) = repeat_text(with, n) else {
                return Ok(Plan::notice(ctx, Notice::TooLarge));
            };
            Ok(Plan {
                cursor: CursorTarget::Clamped(BytePos(cursor.0 + with.len() * (n - 1))),
                edits: vec![(cursor..end, text)],
                mode: ViMode::Normal,
                want_column: None,
                ..Plan::stay(ctx)
            })
        }
        ViCommand::Join { count } => {
            let first = line_of(s, cursor)?;
            let n = count_or(*count, 2).max(2);
            join_lines(ctx, first, first + n - 1)
        }
        ViCommand::ToggleCase { count } => {
            let end = cluster_right(s, cursor, count_or(*count, 1), true)?;
            if end == cursor {
                return Ok(Plan::stay(ctx));
            }
            let text = s.text(cursor..end)?;
            let new = toggle_case(&text);
            let after = BytePos(cursor.0 + new.len());
            Ok(Plan {
                edits: if new == text {
                    Vec::new()
                } else {
                    vec![(cursor..end, new)]
                },
                cursor: CursorTarget::Clamped(after),
                mode: ViMode::Normal,
                want_column: None,
                ..Plan::stay(ctx)
            })
        }
        ViCommand::Undo { count } => Ok(Plan {
            mode: ViMode::Normal,
            effect: Effect::Undo(count_or(*count, 1)),
            ..Plan::stay(ctx)
        }),
        ViCommand::Redo { count } => Ok(Plan {
            mode: ViMode::Normal,
            effect: Effect::Redo(count_or(*count, 1)),
            ..Plan::stay(ctx)
        }),
        ViCommand::Search { backward } => Ok(Plan {
            mode: ViMode::Normal,
            effect: Effect::Search {
                backward: *backward,
            },
            ..Plan::stay(ctx)
        }),
        ViCommand::SearchNext { reverse } => Ok(Plan {
            mode: ViMode::Normal,
            effect: Effect::SearchNext { reverse: *reverse },
            ..Plan::stay(ctx)
        }),
        ViCommand::SearchWord { backward } => {
            let range = crate::ops::word_range_at(s, cursor)?;
            let word = if range.is_empty() || range.end.0 - range.start.0 > 4096 {
                String::new()
            } else {
                s.text(range)?
            };
            if word.trim().is_empty() {
                return Ok(Plan::notice(ctx, Notice::NoWord));
            }
            Ok(Plan {
                mode: ViMode::Normal,
                effect: Effect::SearchWord {
                    word,
                    backward: *backward,
                },
                ..Plan::stay(ctx)
            })
        }
        ViCommand::Visual(kind) => {
            if ctx.mode == *kind {
                return Ok(Plan {
                    mode: ViMode::Normal,
                    cursor: CursorTarget::Clamped(cursor),
                    ..Plan::stay(ctx)
                });
            }
            Ok(Plan {
                mode: *kind,
                anchor: if ctx.mode.is_visual() {
                    ctx.anchor
                } else {
                    cursor
                },
                ..Plan::stay(ctx)
            })
        }
        ViCommand::VisualOp(op) => {
            if !ctx.mode.is_visual() {
                return Ok(Plan::stay(ctx));
            }
            visual_op(ctx, op)
        }
        ViCommand::Escape => Ok(Plan {
            mode: ViMode::Normal,
            cursor: CursorTarget::Clamped(cursor),
            ..Plan::stay(ctx)
        }),
        ViCommand::Ex => Ok(Plan::notice(ctx, Notice::Ex)),
        ViCommand::Unsupported(key) => Ok(Plan::notice(ctx, Notice::Unsupported(key.clone()))),
    }
}
