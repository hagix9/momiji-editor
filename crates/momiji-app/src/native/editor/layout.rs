// SPDX-License-Identifier: Apache-2.0

use std::ops::Range;

use gpui::{
    App, Bounds, ContentMask, Hsla, Pixels, Point, ShapedLine, SharedString, TextRun, Window, fill,
    font, point, px, size,
};
use momiji_core::{
    BytePos, FileType, LineIndex, Rectangle, ScalarPos, Snapshot, TokenKind, syntax::highlight_line,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::{EditorStyle, Viewport};

const MAX_ROW_SCALARS: usize = 1_024;
const MAX_ROW_BYTES: usize = 32 * 1_024;

#[derive(Clone, Copy)]
struct Stop {
    byte: BytePos,
    display: usize,
    column: usize,
    x: Pixels,
}

struct DisplayText {
    text: String,
    stops: Vec<Stop>,
    ws_spans: Vec<Range<usize>>,
}

impl DisplayText {
    fn new(
        raw: &str,
        start: BytePos,
        column: usize,
        tab_width: usize,
        show_spaces: bool,
        show_fullwidth_spaces: bool,
        show_tabs: bool,
    ) -> Self {
        let mut text = String::new();
        let mut ws_spans = Vec::new();
        let mut stops = vec![Stop {
            byte: start,
            display: 0,
            column,
            x: px(0.),
        }];
        let mut column = column;
        for (index, cluster) in raw.grapheme_indices(true) {
            if cluster == "\t" {
                let spaces = tab_width - column % tab_width;
                if show_tabs {
                    let s = text.len();
                    text.push('→');
                    ws_spans.push(s..text.len());
                    text.extend(std::iter::repeat_n(' ', spaces.saturating_sub(1)));
                } else {
                    text.extend(std::iter::repeat_n(' ', spaces));
                }
                column += spaces;
            } else if show_spaces && cluster == " " {
                let s = text.len();
                text.push('·');
                ws_spans.push(s..text.len());
                column += 1;
            } else if show_fullwidth_spaces && cluster == "\u{3000}" {
                let s = text.len();
                text.push('□');
                ws_spans.push(s..text.len());
                column += 2;
            } else {
                text.push_str(cluster);
                column += cluster.width();
            }
            stops.push(Stop {
                byte: BytePos(start.0 + index + cluster.len()),
                display: text.len(),
                column,
                x: px(0.),
            });
        }
        Self {
            text,
            stops,
            ws_spans,
        }
    }

    fn oversized_cluster(start: BytePos, end: BytePos, column: usize) -> Self {
        let text = String::from("…");
        Self {
            stops: vec![
                Stop {
                    byte: start,
                    display: 0,
                    column,
                    x: px(0.),
                },
                Stop {
                    byte: end,
                    display: text.len(),
                    column: column + 1,
                    x: px(0.),
                },
            ],
            text,
            ws_spans: Vec::new(),
        }
    }
}

pub(super) struct Row {
    pub line: LineIndex,
    pub start: BytePos,
    pub end: BytePos,
    pub next: Option<BytePos>,
    pub line_end: BytePos,
    pub origin: Point<Pixels>,
    number: Option<ShapedLine>,
    shaped: ShapedLine,
    eol_marker: Option<ShapedLine>,
    stops: Vec<Stop>,
    number_origin: Point<Pixels>,
}

impl Row {
    fn shape(
        text: String,
        style: &EditorStyle,
        number: bool,
        file_type: FileType,
        ws_spans: &[Range<usize>],
        window: &Window,
    ) -> ShapedLine {
        let foreground = if number {
            style.gutter_foreground
        } else {
            style.foreground
        };
        let runs = if !number && style.syntax_highlight && file_type != FileType::PlainText {
            overlay_whitespace_runs(build_syntax_runs(&text, style, file_type), ws_spans, style)
        } else if !number && !ws_spans.is_empty() {
            overlay_whitespace_runs(
                vec![TextRun {
                    len: text.len(),
                    font: font(style.font_family.clone()),
                    color: foreground,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                }],
                ws_spans,
                style,
            )
        } else {
            vec![TextRun {
                len: text.len(),
                font: font(style.font_family.clone()),
                color: foreground,
                background_color: None,
                underline: None,
                strikethrough: None,
            }]
        };
        window
            .text_system()
            .shape_line(text.into(), style.font_size, &runs, None)
    }

    fn shape_marker(text: &str, color: Hsla, style: &EditorStyle, window: &Window) -> ShapedLine {
        let run = TextRun {
            len: text.len(),
            font: font(style.font_family.clone()),
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        window
            .text_system()
            .shape_line(text.to_owned().into(), style.font_size, &[run], None)
    }

    fn x_for_stop(&self, stop: Stop) -> Pixels {
        self.origin.x + stop.x
    }

    fn stop_near(&self, x: Pixels) -> Stop {
        let mut best = self.stops[0];
        let mut distance = (x - self.x_for_stop(best)).abs();
        for &stop in &self.stops[1..] {
            let next_distance = (x - self.x_for_stop(stop)).abs();
            if next_distance < distance {
                best = stop;
                distance = next_distance;
            }
        }
        best
    }

    pub fn byte_at(&self, x: Pixels) -> BytePos {
        self.stop_near(x).byte
    }

    pub fn column_at(&self, x: Pixels, cell: Pixels) -> usize {
        let last = self.stops[self.stops.len() - 1];
        let last_x = self.x_for_stop(last);
        if self.end == self.line_end && x > last_x {
            return last
                .column
                .saturating_add(((x - last_x) / cell).round() as usize);
        }
        for stops in self.stops.windows(2) {
            let (left, right) = (self.x_for_stop(stops[0]), self.x_for_stop(stops[1]));
            if left < right && left <= x && x <= right {
                let cells = (stops[1].column - stops[0].column) as f32;
                return stops[0].column + (((x - left) / (right - left)) * cells).round() as usize;
            }
        }
        self.stop_near(x).column
    }

    pub fn x_for_byte(&self, byte: BytePos) -> Pixels {
        let at = self.stops.partition_point(|stop| stop.byte < byte);
        self.x_for_stop(self.stops[at.min(self.stops.len() - 1)])
    }

    fn paint(&self, height: Pixels, window: &mut Window, cx: &mut App) {
        if let Some(number) = &self.number {
            let _ = number.paint(self.number_origin, height, window, cx);
        }
        let _ = self.shaped.paint(self.origin, height, window, cx);
        if let Some(marker) = &self.eol_marker {
            let marker_origin = point(self.origin.x + self.shaped.width, self.origin.y);
            let _ = marker.paint(marker_origin, height, window, cx);
        }
    }
}

/// Resolve monotonically increasing byte queries in one pass through the same
/// glyph order used by GPUI's `x_for_index`.
fn position_stops(line: &ShapedLine, stops: &mut [Stop]) {
    let mut glyphs = line.runs.iter().flat_map(|run| &run.glyphs).peekable();
    for stop in stops {
        while glyphs
            .peek()
            .is_some_and(|glyph| glyph.index < stop.display)
        {
            glyphs.next();
        }
        stop.x = glyphs.peek().map_or(line.width, |glyph| glyph.position.x);
    }
}

pub(super) struct Frame {
    pub revision: momiji_core::Revision,
    pub bounds: Bounds<Pixels>,
    pub rows: Vec<Row>,
    pub height: Pixels,
    pub cell: Pixels,
    gutter: Pixels,
    ruler_height: Pixels,
    pub(super) text_left: Pixels,
    horizontal_col: usize,
    comparison_rows: Vec<super::ComparisonRow>,
}

pub(super) struct Decorations<'a> {
    pub selection: &'a [Range<BytePos>],
    pub carets: &'a [BytePos],
    pub caret_column: Option<usize>,
    pub mark: Option<Range<BytePos>>,
    pub rectangle: Option<&'a Rectangle>,
    pub current_line: Option<LineIndex>,
    pub search_matches: &'a [Range<BytePos>],
    pub bracket_pair: Option<(Range<BytePos>, Range<BytePos>)>,
    pub bookmarks: &'a [LineIndex],
    /// Phase 8-8-7: Vi NORMAL / VISUAL draws the single caret as a box over this cluster (an
    /// empty range at a line end: one cell).
    pub block_end: Option<Range<BytePos>>,
}

fn overlay_whitespace_runs(
    base_runs: Vec<TextRun>,
    ws_spans: &[Range<usize>],
    style: &EditorStyle,
) -> Vec<TextRun> {
    if ws_spans.is_empty() {
        return base_runs;
    }
    let mut out = Vec::with_capacity(base_runs.len() + ws_spans.len() * 2);
    let mut offset = 0usize;
    let mut ws_idx = 0usize;
    for run in base_runs {
        let run_end = offset + run.len;
        let mut cursor = offset;
        while ws_idx < ws_spans.len() && ws_spans[ws_idx].end <= offset {
            ws_idx += 1;
        }
        let mut j = ws_idx;
        while j < ws_spans.len() && ws_spans[j].start < run_end {
            let ws_start = ws_spans[j].start.max(cursor);
            let ws_end = ws_spans[j].end.min(run_end);
            if ws_start > cursor {
                let mut prefix = run.clone();
                prefix.len = ws_start - cursor;
                out.push(prefix);
            }
            if ws_end > ws_start {
                let mut ws_run = run.clone();
                ws_run.len = ws_end - ws_start;
                ws_run.color = style.whitespace_color;
                out.push(ws_run);
                cursor = ws_end;
            }
            if ws_spans[j].end <= run_end {
                j += 1;
            } else {
                break;
            }
        }
        if cursor < run_end {
            let mut tail = run;
            tail.len = run_end - cursor;
            out.push(tail);
        }
        offset = run_end;
    }
    out
}

fn token_color(kind: TokenKind, style: &EditorStyle) -> Hsla {
    match kind {
        TokenKind::Plain => style.foreground,
        TokenKind::Keyword => style.syntax_keyword,
        TokenKind::Comment => style.syntax_comment,
        TokenKind::String => style.syntax_string,
        TokenKind::Number => style.syntax_number,
        TokenKind::Type => style.syntax_type,
        TokenKind::RegexHighlight => style.caret,
    }
}

fn build_syntax_runs(text: &str, style: &EditorStyle, file_type: FileType) -> Vec<TextRun> {
    if text.is_empty() {
        return vec![TextRun {
            len: 0,
            font: font(style.font_family.clone()),
            color: style.foreground,
            background_color: None,
            underline: None,
            strikethrough: None,
        }];
    }
    let spans = highlight_line(file_type, text, None);
    let mut runs = Vec::with_capacity(spans.len() * 2 + 1);
    let mut cursor = 0usize;
    for span in spans {
        if span.range.start > cursor {
            runs.push(TextRun {
                len: span.range.start - cursor,
                font: font(style.font_family.clone()),
                color: style.foreground,
                background_color: None,
                underline: None,
                strikethrough: None,
            });
        }
        let end = span.range.end.min(text.len());
        if end > span.range.start {
            runs.push(TextRun {
                len: end - span.range.start,
                font: font(style.font_family.clone()),
                color: token_color(span.kind, style),
                background_color: None,
                underline: None,
                strikethrough: None,
            });
            cursor = end;
        }
    }
    if cursor < text.len() {
        runs.push(TextRun {
            len: text.len() - cursor,
            font: font(style.font_family.clone()),
            color: style.foreground,
            background_color: None,
            underline: None,
            strikethrough: None,
        });
    }
    runs
}

impl Frame {
    /// gui-test only (Phase 8-8-2): the horizontal offset this frame was laid out with.
    #[cfg(feature = "gui-test")]
    pub(super) fn horizontal_col(&self) -> usize {
        self.horizontal_col
    }

    /// Phase 8-8-2: rows that fit completely below the ruler.
    pub(super) fn full_rows(&self) -> usize {
        ((self.bounds.size.height - self.ruler_height).max(px(0.)) / self.height)
            .floor()
            .max(1.) as usize
    }

    /// Phase 8-8-2: whole character cells between the text start and the right edge.
    pub(super) fn visible_columns(&self) -> usize {
        ((self.bounds.right() - self.text_left).max(px(0.)) / self.cell)
            .floor()
            .max(1.) as usize
    }

    pub fn build(
        snapshot: &Snapshot,
        viewport: Viewport,
        bounds: Bounds<Pixels>,
        style: &EditorStyle,
        file_type: FileType,
        focus_range: Option<Range<BytePos>>,
        window: &Window,
    ) -> Self {
        Self::build_rows(
            snapshot,
            viewport,
            bounds,
            style,
            file_type,
            focus_range,
            &[],
            window,
        )
    }

    pub fn build_comparison(
        snapshot: &Snapshot,
        bounds: Bounds<Pixels>,
        style: &EditorStyle,
        horizontal: usize,
        rows: &[super::ComparisonRow],
        window: &Window,
    ) -> Self {
        let viewport = Viewport {
            horizontal,
            ..Viewport::default()
        };
        let mut frame = Self::build_rows(
            snapshot,
            viewport,
            bounds,
            style,
            FileType::PlainText,
            None,
            rows,
            window,
        );
        frame.comparison_rows = rows.to_vec();
        frame
    }

    #[allow(clippy::too_many_arguments)]
    fn build_rows(
        snapshot: &Snapshot,
        viewport: Viewport,
        bounds: Bounds<Pixels>,
        style: &EditorStyle,
        file_type: FileType,
        focus_range: Option<Range<BytePos>>,
        comparison: &[super::ComparisonRow],
        window: &Window,
    ) -> Self {
        let height = style.row_height();
        let cell = Row::shape("0".into(), style, true, FileType::PlainText, &[], window)
            .width
            .max(px(1.));
        let ruler_height = if style.show_ruler {
            (style.font_size * 1.45).max(px(20.))
        } else {
            px(0.)
        };
        let gutter = if style.show_line_numbers {
            cell * snapshot.line_count().to_string().len().max(3) + px(22.)
        } else {
            px(12.)
        };
        let content_top = bounds.top() + ruler_height;
        let text_left = bounds.left() + gutter + px(10.);
        let width = (bounds.right() - text_left - px(8.)).max(px(1.));
        let content_height = (bounds.size.height - ruler_height).max(height);
        let max_rows = (content_height / height).ceil().max(1.) as usize;
        let horizontal_col = if style.wrap { 0 } else { viewport.horizontal };
        let mut frame = Self {
            revision: snapshot.revision(),
            bounds,
            rows: Vec::with_capacity(max_rows),
            height,
            cell,
            gutter,
            ruler_height,
            text_left,
            horizontal_col,
            comparison_rows: Vec::new(),
        };
        let focus_lines = focus_range.as_ref().and_then(|r| {
            let clamped_start = BytePos(r.start.0.min(snapshot.byte_len()));
            let clamped_end = BytePos(r.end.0.min(snapshot.byte_len()).max(clamped_start.0));
            let s_line = snapshot.byte_to_line(clamped_start).ok()?;
            let e_line = snapshot.byte_to_line(clamped_end).ok()?;
            Some((s_line, e_line, clamped_start..clamped_end))
        });
        // Empty focused body node (e.g. a node with no body lines yet, where `start == end`
        // sits at the heading end or right before the next node's heading): render a single
        // clean empty editing row at `clamped.start` so adjacent headings/nodes are NEVER shown.
        if let Some((s_line, _, ref clamped)) = focus_lines
            && clamped.start == clamped.end
        {
            let mut display =
                DisplayText::new("", clamped.start, 0, style.tab_width, false, false, false);
            let shaped = Row::shape(display.text.clone(), style, false, file_type, &[], window);
            position_stops(&shaped, &mut display.stops);
            let number = style.show_line_numbers.then(|| {
                Row::shape(
                    (s_line.0 + 1).to_string(),
                    style,
                    true,
                    FileType::PlainText,
                    &[],
                    window,
                )
            });
            let y = content_top;
            let number_origin = point(
                bounds.left() + gutter - px(9.) - number.as_ref().map_or(px(0.), |n| n.width),
                y,
            );
            frame.rows.push(Row {
                line: s_line,
                start: clamped.start,
                end: clamped.start,
                next: None,
                line_end: clamped.start,
                origin: point(text_left, y),
                number,
                number_origin,
                shaped,
                eol_marker: None,
                stops: display.stops,
            });
            return frame;
        }
        let effective_top = if let Some((_, _, ref clamped)) = focus_lines {
            if viewport.top < clamped.start || viewport.top > clamped.end {
                clamped.start
            } else {
                viewport.top
            }
        } else {
            viewport.top
        };
        let Some(mut line) = snapshot.byte_to_line(effective_top).ok() else {
            return frame;
        };
        if let Some((s_line, e_line, _)) = focus_lines {
            if line < s_line {
                line = s_line;
            }
            if line > e_line {
                return frame;
            }
        }
        let mut start = effective_top;
        let mut continuation_column = None;
        let max_scalars =
            (((width / cell).ceil() as usize).saturating_mul(3) + 16).min(MAX_ROW_SCALARS);
        for row_index in 0..max_rows {
            if !comparison.is_empty() {
                match comparison.get(row_index) {
                    Some(row) => match row.line {
                        Some(doc_line) => line = doc_line,
                        None => continue,
                    },
                    None => break,
                }
            }
            if let Some(&(_, e_line, _)) = focus_lines.as_ref()
                && line > e_line
            {
                break;
            }
            let Ok(mut body) = snapshot.line_range(line, false) else {
                break;
            };
            if let Some((_, _, ref clamped)) = focus_lines {
                if body.end < clamped.start || body.start > clamped.end {
                    break;
                }
                body.start = body.start.max(clamped.start);
                body.end = body.end.min(clamped.end);
            }
            if !style.wrap {
                start = scalar_window_start(snapshot, body.clone(), viewport.horizontal);
            }
            if start < body.start || start > body.end {
                start = body.start;
            }
            let column = if let Some(column) = continuation_column.take() {
                column
            } else if start == body.start {
                0
            } else if scalar_distance(snapshot, body.start, start) <= MAX_ROW_SCALARS {
                snapshot
                    .logical_column(start, style.tab_width)
                    .map_or(0, |column| column.0)
            } else {
                // Derive a bounded virtual offset for deep horizontal views.
                // Rectangle edits still use the core's logical columns.
                scalar_distance(snapshot, body.start, start)
            };
            let end = bounded_end(snapshot, start, body.end, max_scalars);
            let mut display = if end.0 - start.0 > MAX_ROW_BYTES {
                DisplayText::oversized_cluster(start, end, column)
            } else {
                let Ok(raw) = snapshot.text(start..end) else {
                    break;
                };
                DisplayText::new(
                    &raw,
                    start,
                    column,
                    style.tab_width,
                    style.show_spaces,
                    style.show_fullwidth_spaces,
                    style.show_tabs,
                )
            };
            let mut shaped = Row::shape(
                display.text.clone(),
                style,
                false,
                file_type,
                &display.ws_spans,
                window,
            );
            position_stops(&shaped, &mut display.stops);
            let mut end = end;
            if style.wrap && shaped.width > width {
                let last = display
                    .stops
                    .iter()
                    .skip(1)
                    .take_while(|stop| stop.x <= width)
                    .last()
                    .or_else(|| display.stops.get(1));
                if let Some(&last) = last {
                    end = last.byte;
                    display.text.truncate(last.display);
                    display.ws_spans.retain(|r| r.end <= last.display);
                    display.stops.retain(|stop| stop.byte <= end);
                    shaped = Row::shape(
                        display.text,
                        style,
                        false,
                        file_type,
                        &display.ws_spans,
                        window,
                    );
                    position_stops(&shaped, &mut display.stops);
                }
            }
            let number =
                (style.show_line_numbers && (!style.wrap || start == body.start)).then(|| {
                    Row::shape(
                        (line.0 + 1).to_string(),
                        style,
                        true,
                        FileType::PlainText,
                        &[],
                        window,
                    )
                });
            let eol_marker = if end == body.end {
                let mut marker_text: Option<&'static str> = None;
                if style.show_newlines
                    && let Ok(full_line) = snapshot.line_range(line, true)
                    && full_line.end > body.end
                    && let Ok(ending) = snapshot.text(body.end..full_line.end)
                {
                    marker_text = match ending.as_str() {
                        "\r\n" => Some("↵"),
                        "\n" => Some("↓"),
                        "\r" => Some("←"),
                        _ => None,
                    };
                }
                if marker_text.is_none()
                    && style.show_eof
                    && focus_lines.is_none()
                    && line.0 + 1 == snapshot.line_count()
                {
                    marker_text = Some("[EOF]");
                }
                marker_text.map(|m| Row::shape_marker(m, style.eol_color, style, window))
            } else {
                None
            };
            let y = content_top + height * row_index;
            let number_origin = point(
                bounds.left() + gutter - px(9.) - number.as_ref().map_or(px(0.), |n| n.width),
                y,
            );
            let next_line = if focus_lines
                .as_ref()
                .is_some_and(|(_, e_line, _)| line >= *e_line)
            {
                None
            } else {
                snapshot
                    .line_range(LineIndex(line.0 + 1), false)
                    .ok()
                    .map(|r| r.start)
            };
            let next = if style.wrap && end < body.end && end > start {
                continuation_column = display.stops.last().map(|stop| stop.column);
                Some(end)
            } else {
                next_line
            };
            frame.rows.push(Row {
                line,
                start,
                end,
                next,
                line_end: body.end,
                origin: point(text_left, y),
                number,
                number_origin,
                shaped,
                eol_marker,
                stops: display.stops,
            });
            if !comparison.is_empty() {
                continue;
            }
            let Some(next) = next else {
                break;
            };
            if Some(next) == next_line {
                line.0 += 1;
            }
            start = next;
        }
        frame
    }

    pub fn is_comparison(&self) -> bool {
        !self.comparison_rows.is_empty()
    }

    pub fn row_at(&self, y: Pixels) -> Option<&Row> {
        if self.rows.is_empty() {
            return None;
        }
        let index = ((y - (self.bounds.top() + self.ruler_height)) / self.height).max(0.) as usize;
        if self.comparison_rows.is_empty() {
            return self.rows.get(index.min(self.rows.len() - 1));
        }
        let y = self.bounds.top() + self.height * index;
        // A spacer selects the following real row, or the preceding row at EOF.
        self.rows
            .get(self.rows.partition_point(|row| row.origin.y < y))
            .or_else(|| self.rows.last())
    }

    pub fn row_index_for_byte(&self, byte: BytePos) -> Option<usize> {
        self.rows
            .iter()
            .rposition(|row| row.start <= byte && byte <= row.end)
    }

    pub fn rect_for_byte(&self, byte: BytePos) -> Option<Bounds<Pixels>> {
        let row = &self.rows[self.row_index_for_byte(byte)?];
        Some(Bounds::new(
            point(row.x_for_byte(byte).min(self.bounds.right()), row.origin.y),
            size(px(2.), self.height),
        ))
    }

    #[cfg(feature = "gui-test")]
    pub fn glyph_count(&self) -> usize {
        self.rows
            .iter()
            .map(|row| {
                row.shaped
                    .runs
                    .iter()
                    .map(|run| run.glyphs.len())
                    .sum::<usize>()
            })
            .sum()
    }

    #[cfg(feature = "gui-test")]
    pub fn max_row_width(&self) -> Pixels {
        self.rows
            .iter()
            .map(|row| row.shaped.width)
            .fold(px(0.), Pixels::max)
    }

    pub fn paint(
        &self,
        decorations: Decorations<'_>,
        style: &EditorStyle,
        window: &mut Window,
        cx: &mut App,
    ) {
        window.with_content_mask(
            Some(ContentMask {
                bounds: self.bounds,
            }),
            |window| {
                let gutter = Bounds::new(
                    point(self.bounds.left(), self.bounds.top() + self.ruler_height),
                    size(
                        self.gutter,
                        (self.bounds.size.height - self.ruler_height).max(px(0.)),
                    ),
                );
                window.paint_quad(fill(gutter, style.gutter_background));
                for (index, row) in self.comparison_rows.iter().enumerate() {
                    window.paint_quad(fill(
                        Bounds::new(
                            point(
                                self.bounds.left() + self.gutter,
                                self.bounds.top() + self.height * index,
                            ),
                            size(
                                (self.bounds.size.width - self.gutter).max(px(0.)),
                                self.height,
                            ),
                        ),
                        row.background,
                    ));
                }
                for row in &self.rows {
                    let index = ((row.origin.y - self.bounds.top()) / self.height).round() as usize;
                    if let Some(display) = self.comparison_rows.get(index) {
                        for span in &display.intraline {
                            let start = span.start.max(row.start);
                            let end = span.end.min(row.end);
                            if start < end {
                                let left = row.x_for_byte(start);
                                let right = row.x_for_byte(end);
                                window.paint_quad(fill(
                                    Bounds::new(
                                        point(left.min(right), row.origin.y),
                                        size((right - left).abs().max(px(1.)), self.height),
                                    ),
                                    display.intraline_background,
                                ));
                            }
                        }
                    }
                    if style.highlight_current_line && decorations.current_line == Some(row.line) {
                        window.paint_quad(fill(
                            Bounds::new(
                                point(self.bounds.left() + self.gutter, row.origin.y),
                                size(
                                    (self.bounds.size.width - self.gutter).max(px(0.)),
                                    self.height,
                                ),
                            ),
                            style.current_line_bg,
                        ));
                        window.paint_quad(fill(
                            Bounds::new(
                                point(
                                    self.bounds.left() + self.gutter,
                                    row.origin.y + self.height - px(1.),
                                ),
                                size((self.bounds.size.width - self.gutter).max(px(0.)), px(1.)),
                            ),
                            style.current_line_underline,
                        ));
                    }
                    if decorations.bookmarks.contains(&row.line) {
                        window.paint_quad(fill(
                            Bounds::new(
                                point(self.bounds.left() + px(3.), row.origin.y + px(5.)),
                                size(px(5.), (self.height - px(10.)).max(px(4.))),
                            ),
                            style.bookmark_color,
                        ));
                    }
                    for hit in decorations.search_matches {
                        let start = hit.start.max(row.start);
                        let end = hit.end.min(row.end);
                        if start < end {
                            let left = row.x_for_byte(start);
                            let right = row.x_for_byte(end);
                            window.paint_quad(fill(
                                Bounds::new(
                                    point(left.min(right), row.origin.y),
                                    size((right - left).abs().max(px(2.)), self.height),
                                ),
                                style.search_match_bg,
                            ));
                        }
                    }
                    if style.match_brackets
                        && let Some((ref b1, ref b2)) = decorations.bracket_pair
                    {
                        for b in [b1, b2] {
                            let start = b.start.max(row.start);
                            let end = b.end.min(row.end);
                            if start < end {
                                let left = row.x_for_byte(start);
                                let right = row.x_for_byte(end);
                                window.paint_quad(fill(
                                    Bounds::new(
                                        point(left.min(right), row.origin.y),
                                        size((right - left).abs().max(px(2.)), self.height),
                                    ),
                                    style.bracket_match_bg,
                                ));
                            }
                        }
                    }
                    for selected in decorations.selection {
                        let start = selected.start.max(row.start);
                        let end = selected.end.min(row.end);
                        if start < end
                            || (selected.start <= row.end
                                && row.end < selected.end
                                && row.end == row.line_end)
                        {
                            let extra = if row.end == row.line_end && row.end < selected.end {
                                self.cell
                            } else {
                                px(0.)
                            };
                            let left = row.x_for_byte(start.min(row.end));
                            let right = row.x_for_byte(end) + extra;
                            window.paint_quad(fill(
                                Bounds::new(
                                    point(left.min(right), row.origin.y),
                                    size((right - left).abs().max(px(1.)), self.height),
                                ),
                                style.selection,
                            ));
                        }
                    }
                    if let Some(rectangle) = decorations.rectangle
                        && rectangle.rows.contains(&row.line)
                        && row.end == row.line_end
                    {
                        let last = row.stops[row.stops.len() - 1];
                        let start = rectangle.columns.start.0.max(last.column);
                        if start < rectangle.columns.end.0 {
                            let origin = row.x_for_stop(last) + self.cell * (start - last.column);
                            let width = self.cell * (rectangle.columns.end.0 - start);
                            window.paint_quad(fill(
                                Bounds::new(point(origin, row.origin.y), size(width, self.height)),
                                style.selection,
                            ));
                        }
                    }
                    row.paint(self.height, window, cx);
                    if let Some(mark) = &decorations.mark {
                        let start = mark.start.max(row.start);
                        let end = mark.end.min(row.end);
                        if start < end {
                            let left = row.x_for_byte(start);
                            let right = row.x_for_byte(end);
                            window.paint_quad(fill(
                                Bounds::new(
                                    point(left.min(right), row.origin.y + self.height - px(3.)),
                                    size((right - left).abs().max(px(1.)), px(1.5)),
                                ),
                                style.caret,
                            ));
                        }
                    }
                }
                // Phase 8-8-6 (B-5): with several carets the primary (first) one is drawn
                // twice as wide and the others lighter, so it can be told apart.
                let many = decorations.carets.len() > 1;
                if let (false, Some(block), Some(_)) = (
                    many,
                    decorations.block_end.clone(),
                    decorations.carets.first(),
                ) && let Some(mut bounds) = self.rect_for_byte(block.start)
                {
                    let width = self
                        .row_index_for_byte(block.start)
                        .map(|index| {
                            let row = &self.rows[index];
                            row.x_for_byte(block.end) - row.x_for_byte(block.start)
                        })
                        .filter(|width| *width > px(1.))
                        .unwrap_or(self.height * 0.55);
                    bounds.size.width = width;
                    window.paint_quad(fill(bounds, style.caret.opacity(0.4)));
                    let mut edge = bounds;
                    edge.size.height = px(2.);
                    edge.origin.y += self.height - px(2.);
                    window.paint_quad(fill(edge, style.caret));
                } else {
                    for (index, &caret) in decorations.carets.iter().enumerate() {
                        if let Some(mut bounds) = self.rect_for_byte(caret) {
                            let color = if many && index > 0 {
                                style.caret.opacity(0.55)
                            } else {
                                style.caret
                            };
                            if many && index == 0 {
                                bounds.size.width *= 2.0;
                            }
                            window.paint_quad(fill(bounds, color));
                        }
                    }
                }
                if style.show_ruler && self.ruler_height > px(0.) {
                    self.paint_ruler(decorations.caret_column, style, window, cx);
                }
            },
        );
    }

    /// Paints the Sakura-style horizontal column ruler across only the visible columns (O(viewport width)):
    /// - 1-column minor ticks, 5-column medium ticks, 10-column major ticks + numbers
    /// - Caret column highlight marker synchronized with `logical_column` & horizontal scroll
    fn paint_ruler(
        &self,
        caret_column: Option<usize>,
        style: &EditorStyle,
        window: &mut Window,
        cx: &mut App,
    ) {
        let ruler_bounds = Bounds::new(
            self.bounds.origin,
            size(self.bounds.size.width, self.ruler_height),
        );
        window.paint_quad(fill(ruler_bounds, style.ruler_background));
        window.paint_quad(fill(
            Bounds::new(
                point(
                    self.bounds.left(),
                    self.bounds.top() + self.ruler_height - px(1.),
                ),
                size(self.bounds.size.width, px(1.)),
            ),
            style.ruler_border,
        ));
        let usable_w = (self.bounds.right() - self.text_left).max(px(0.));
        let visible_cols = ((usable_w / self.cell).ceil() as usize).min(512);
        let ruler_font_size = (style.font_size * 0.72).clamp(px(9.), px(14.));
        let bottom = self.bounds.top() + self.ruler_height - px(1.);

        // Highlight current caret column on ruler
        if let Some(col) = caret_column
            && col >= self.horizontal_col
            && col <= self.horizontal_col + visible_cols
        {
            let rel = col - self.horizontal_col;
            let cx_left = self.text_left + self.cell * rel;
            window.paint_quad(fill(
                Bounds::new(
                    point(cx_left, self.bounds.top()),
                    size(self.cell.max(px(3.)), self.ruler_height - px(1.)),
                ),
                style.ruler_caret.opacity(0.24),
            ));
            window.paint_quad(fill(
                Bounds::new(
                    point(cx_left, bottom - px(3.)),
                    size(self.cell.max(px(3.)), px(3.)),
                ),
                style.ruler_caret,
            ));
        }

        for i in 0..=visible_cols {
            let col = self.horizontal_col + i;
            let x = self.text_left + self.cell * i;
            if x >= self.bounds.right() {
                break;
            }
            let tick_h = if col.is_multiple_of(10) {
                px(9.)
            } else if col.is_multiple_of(5) {
                px(6.)
            } else {
                px(3.)
            };
            window.paint_quad(fill(
                Bounds::new(point(x, bottom - tick_h), size(px(1.), tick_h)),
                style
                    .ruler_foreground
                    .opacity(if col.is_multiple_of(5) { 0.85 } else { 0.45 }),
            ));
            if col.is_multiple_of(10) && col > 0 {
                let label = col.to_string();
                let run = TextRun {
                    len: label.len(),
                    font: font(style.font_family.clone()),
                    color: style.ruler_foreground,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let shaped =
                    window
                        .text_system()
                        .shape_line(label.into(), ruler_font_size, &[run], None);
                let _ = shaped.paint(
                    point(x + px(2.), self.bounds.top() + px(1.)),
                    ruler_font_size * 1.2,
                    window,
                    cx,
                );
            }
        }
    }
}

pub(super) fn scalar_distance(snapshot: &Snapshot, start: BytePos, end: BytePos) -> usize {
    match (snapshot.byte_to_scalar(start), snapshot.byte_to_scalar(end)) {
        (Ok(start), Ok(end)) => end.0.saturating_sub(start.0),
        _ => 0,
    }
}

pub(super) fn scalar_window_start(
    snapshot: &Snapshot,
    body: Range<BytePos>,
    skip: usize,
) -> BytePos {
    let (Ok(first), Ok(last)) = (
        snapshot.byte_to_scalar(body.start),
        snapshot.byte_to_scalar(body.end),
    ) else {
        return body.start;
    };
    let position = snapshot
        .scalar_to_byte(ScalarPos(first.0.saturating_add(skip).min(last.0)))
        .unwrap_or(body.end);
    // A horizontal window may start at an arbitrary scalar; snap to the preceding
    // cluster boundary without materializing the logical line.
    if position == body.start || position == body.end {
        return position;
    }
    let previous = snapshot
        .previous_grapheme(position)
        .ok()
        .flatten()
        .unwrap_or(body.start);
    if snapshot.next_grapheme(previous).ok().flatten() == Some(position) {
        position
    } else {
        previous
    }
}

fn bounded_end(snapshot: &Snapshot, start: BytePos, end: BytePos, budget: usize) -> BytePos {
    let cut = scalar_window_start(snapshot, start..end, budget);
    if cut == start && start < end {
        snapshot
            .next_grapheme(start)
            .ok()
            .flatten()
            .unwrap_or(end)
            .min(end)
    } else {
        cut
    }
}

pub(super) fn numberless_font() -> SharedString {
    crate::os_words::CODE_FONTS[0].into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use momiji_core::Document;

    #[test]
    fn tab_expansion_tracks_source_clusters_and_logical_columns() {
        let text = DisplayText::new("あ\ta\u{301}😀", BytePos(5), 0, 4, false, false, false);
        assert_eq!(text.text, "あ  a\u{301}😀");
        assert_eq!(
            text.stops
                .iter()
                .map(|s| (s.byte.0, s.column))
                .collect::<Vec<_>>(),
            vec![(5, 0), (8, 2), (9, 4), (12, 5), (16, 7)]
        );
    }

    #[test]
    fn horizontal_windows_snap_before_multi_scalar_clusters() {
        let snapshot = Document::new("あa\u{301}😀").snapshot();
        assert_eq!(
            scalar_window_start(&snapshot, BytePos(0)..BytePos(10), 2),
            BytePos(3)
        );
    }
}
