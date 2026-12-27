//! Phase 8-9-1-R1 (P891-IA-01): the layout of the virtualized Markdown preview.
//!
//! The preview builds GUI elements only for the blocks around its visible part (the viewport
//! and one viewport above and below it); spacers stand in for the blocks before and after.
//! This module keeps, per tab, the height of every block: measured once the block was drawn,
//! estimated before. The positions of the blocks, the spacer heights, the block at a scroll
//! position and the scroll range follow from these heights.
//!
//! When heights change (a block drawn for the first time, a new parse result, another width or
//! font size, an image that finished loading), the content in view stays where it is: the
//! block at the top of the view and the distance into it are kept (the anchor), and a view at
//! the end of the document stays at the end.
//!
//! No GPUI types here, so the arithmetic is tested on its own.

use std::ops::Range;

use momiji_core::markdown::{InlineSpan, MarkdownBlock, MarkdownBlockKind, MarkdownDocument};

/// The padding above and below the blocks (the content's `p_5`).
pub(super) const PAD_TOP: f32 = 20.0;
pub(super) const PAD_BOTTOM: f32 = 20.0;
/// At most this many blocks are built in one frame (estimates far below the real heights
/// would otherwise ask for very many; the next frame, with measured heights, asks for fewer).
/// A move of the view smaller than this is not made (a sub-pixel difference would otherwise
/// leave the view on the end of the block above the one it is anchored to).
const MOVE_EPS: f32 = 0.01;
pub(super) const MAX_DRAWN_BLOCKS: usize = 400;
/// The viewport height assumed before the preview was laid out once.
pub(super) const FALLBACK_VIEWPORT: f32 = 1200.0;
/// Height differences below this are layout rounding, not a change.
const TOLERANCE: f32 = 0.5;

/// What identifies a block across parse results, to keep its measured height and the view on
/// it: its kind, source length and a hash of its source text (Phase 8-9-2, R1-IA-01: with the
/// kind and length alone, a block added or removed in a run of blocks of the same kind and
/// length moved the view by one block's content).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Shape {
    kind: u8,
    len: usize,
    image: bool,
    hash: u64,
}

fn kind_tag(kind: &MarkdownBlockKind) -> u8 {
    match kind {
        MarkdownBlockKind::Heading { level, .. } => 10 + *level,
        MarkdownBlockKind::Paragraph { .. } => 1,
        MarkdownBlockKind::BlockQuote { .. } => 2,
        MarkdownBlockKind::List { .. } => 3,
        MarkdownBlockKind::CodeBlock { .. } => 4,
        MarkdownBlockKind::Table { .. } => 5,
        MarkdownBlockKind::ThematicBreak => 6,
        MarkdownBlockKind::RawHtmlEscaped { .. } => 7,
        MarkdownBlockKind::FootnoteDefinition { .. } => 8,
    }
}

fn inlines_have_image(inlines: &[InlineSpan]) -> bool {
    inlines.iter().any(|s| match s {
        InlineSpan::Image { .. } => true,
        InlineSpan::Strong(c)
        | InlineSpan::Emphasis(c)
        | InlineSpan::Strikethrough(c)
        | InlineSpan::Link { children: c, .. } => inlines_have_image(c),
        _ => false,
    })
}

/// Whether a block shows an image (its height may change once the image is checked).
pub(super) fn block_has_image(block: &MarkdownBlock) -> bool {
    match &block.kind {
        MarkdownBlockKind::Heading { inlines, .. } | MarkdownBlockKind::Paragraph { inlines } => {
            inlines_have_image(inlines)
        }
        MarkdownBlockKind::BlockQuote { blocks }
        | MarkdownBlockKind::FootnoteDefinition { blocks, .. } => {
            blocks.iter().any(block_has_image)
        }
        MarkdownBlockKind::List { items, .. } => items
            .iter()
            .any(|it| inlines_have_image(&it.inlines) || it.sub_blocks.iter().any(block_has_image)),
        MarkdownBlockKind::Table { headers, rows, .. } => {
            headers.iter().any(|c| inlines_have_image(c))
                || rows.iter().flatten().any(|c| inlines_have_image(c))
        }
        MarkdownBlockKind::CodeBlock { .. }
        | MarkdownBlockKind::ThematicBreak
        | MarkdownBlockKind::RawHtmlEscaped { .. } => false,
    }
}

fn shape_of(block: &MarkdownBlock) -> Shape {
    Shape {
        kind: kind_tag(&block.kind),
        len: block.source_range.len(),
        image: block_has_image(block),
        hash: block.source_hash,
    }
}

/// The heights a frame measured: the header (notices above the blocks) and the blocks
/// `start..start + heights.len()`, at content `width`, for the content and font they were
/// drawn with.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Measurement {
    pub(super) content_gen: u64,
    pub(super) font_bits: u32,
    pub(super) width: f32,
    pub(super) start: usize,
    pub(super) heights: Vec<f32>,
    pub(super) header: f32,
}

/// What the last render drew, with the heights it assumed (to tell whether a measurement
/// changes anything and the preview must draw again).
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Drawn {
    pub(super) content_gen: u64,
    pub(super) font_bits: u32,
    pub(super) width: f32,
    pub(super) start: usize,
    pub(super) used: Vec<f32>,
    pub(super) header: f32,
}

/// Where the view is, in terms of the content (kept across height changes).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Anchor {
    /// Above the first block (in the padding or the header): this many pixels from the top.
    Top(f32),
    /// In block `.0`, this many pixels below its top.
    Block(usize, f32),
    /// At the end of the content.
    End,
}

/// Per-tab block heights of the virtualized preview.
#[derive(Clone, Debug, Default)]
pub(super) struct PreviewLayout {
    built: bool,
    content_gen: u64,
    font_bits: u32,
    /// The content width the measured heights belong to (0 before the first measurement).
    width: f32,
    shapes: Vec<Shape>,
    est: Vec<f32>,
    /// NaN: not measured yet.
    measured: Vec<f32>,
    header: f32,
    pending: Option<Measurement>,
    drawn: Option<Drawn>,
    /// How the last `sync` matched the old blocks to the new ones: (blocks equal at the start,
    /// blocks equal at the end, old count, new count). None when nothing was matched.
    shift: Option<(usize, usize, usize, usize)>,
    /// Where the text was edited (a byte of the new parse result), for the next `sync` only:
    /// it decides where blocks were added or removed in a run of identical blocks.
    edit_hint: Option<usize>,
}

impl PreviewLayout {
    /// Phase 8-9-2 (R1-IA-01): the byte where the text changed (the caret after the edit), for
    /// the next `sync`. Used only when the blocks alone cannot tell where blocks were added or
    /// removed (identical blocks next to each other); every choice it can make agrees with the
    /// blocks, so a wrong hint cannot show other content than the blocks allow.
    pub(super) fn set_edit_hint(&mut self, byte: Option<usize>) {
        self.edit_hint = byte;
    }

    pub(super) fn len(&self) -> usize {
        self.est.len()
    }

    /// Whether the layout belongs to this content and font.
    pub(super) fn matches(&self, content_gen: u64, font_size: f32) -> bool {
        self.built && self.content_gen == content_gen && self.font_bits == font_size.to_bits()
    }

    #[cfg_attr(not(feature = "gui-test"), allow(dead_code))]
    pub(super) fn measured_count(&self) -> usize {
        self.measured.iter().filter(|h| !h.is_nan()).count()
    }

    pub(super) fn height(&self, i: usize) -> f32 {
        match self.measured.get(i) {
            Some(h) if !h.is_nan() => *h,
            _ => self.est.get(i).copied().unwrap_or(0.0),
        }
    }

    #[cfg_attr(not(feature = "gui-test"), allow(dead_code))]
    pub(super) fn header(&self) -> f32 {
        self.header
    }

    /// The top of block `i` (or the end of the blocks for `i >= len`) from the top of the
    /// content, padding included.
    pub(super) fn y_of(&self, i: usize) -> f32 {
        PAD_TOP + self.header + (0..i.min(self.len())).map(|j| self.height(j)).sum::<f32>()
    }

    pub(super) fn blocks_height(&self) -> f32 {
        (0..self.len()).map(|j| self.height(j)).sum()
    }

    /// The height of the whole content (what the scroll range is computed from).
    pub(super) fn content_height(&self) -> f32 {
        PAD_TOP + self.header + self.blocks_height() + PAD_BOTTOM
    }

    /// The largest scroll position for a viewport of height `viewport`.
    pub(super) fn max_scroll(&self, viewport: f32) -> f32 {
        (self.content_height() - viewport).max(0.0)
    }

    /// The block shown at `scroll_y`: the first whose top plus `fraction` of its height lies
    /// below `scroll_y` (the last block when none does).
    pub(super) fn block_at(&self, scroll_y: f32, fraction: f32) -> Option<usize> {
        if self.len() == 0 {
            return None;
        }
        let mut y = PAD_TOP + self.header;
        for i in 0..self.len() {
            let h = self.height(i);
            if scroll_y < y + h * fraction {
                return Some(i);
            }
            y += h;
        }
        Some(self.len() - 1)
    }

    pub(super) fn anchor(&self, scroll_y: f32, at_end: bool) -> Anchor {
        if at_end && scroll_y > 0.0 {
            return Anchor::End;
        }
        let top = PAD_TOP + self.header;
        if scroll_y < top || self.len() == 0 {
            return Anchor::Top(scroll_y.max(0.0));
        }
        let mut y = top;
        for i in 0..self.len() {
            let h = self.height(i);
            if scroll_y < y + h {
                return Anchor::Block(i, scroll_y - y);
            }
            y += h;
        }
        Anchor::End
    }

    /// The scroll position of `anchor` with the current heights (`f32::INFINITY` for the end:
    /// the caller sets a position past the end, which the layout clamps to the end).
    pub(super) fn offset_for(&self, anchor: Anchor) -> f32 {
        match anchor {
            Anchor::Top(y) => y,
            Anchor::Block(i, off) if i < self.len() => self.y_of(i) + off.min(self.height(i)),
            Anchor::Block(..) | Anchor::End => f32::INFINITY,
        }
    }

    /// Makes the layout describe `doc` (parse result `content_gen`) at `font_size`. Measured
    /// heights are kept for blocks of the same shape at the start and at the end of the
    /// document (an edit changes the blocks between); blocks with images are measured again;
    /// another font size measures everything again. Returns whether anything changed.
    pub(super) fn sync(
        &mut self,
        doc: &MarkdownDocument,
        content_gen: u64,
        font_size: f32,
        estimate: impl Fn(&MarkdownBlock) -> f32,
    ) -> bool {
        if self.matches(content_gen, font_size) && self.len() == doc.blocks.len() {
            return false;
        }
        let font_bits = font_size.to_bits();
        let edit_hint = self.edit_hint.take();
        let shapes: Vec<Shape> = doc.blocks.iter().map(shape_of).collect();
        let est: Vec<f32> = doc.blocks.iter().map(&estimate).collect();
        let mut measured = vec![f32::NAN; shapes.len()];
        let mut shift = None;
        if self.built && self.font_bits == font_bits {
            let (old, new) = (&self.shapes, &shapes);
            let min_len = old.len().min(new.len());
            let mut p_max = 0;
            while p_max < min_len && old[p_max] == new[p_max] {
                p_max += 1;
            }
            let mut s_max = 0;
            while s_max < min_len && old[old.len() - 1 - s_max] == new[new.len() - 1 - s_max] {
                s_max += 1;
            }
            // Every split with `prefix` in lo..=p_max agrees with the blocks. More than one
            // exists only when the equal start and end overlap (a run of identical blocks):
            // the edit position picks one; without it, the longest start (as before).
            let lo = min_len.saturating_sub(s_max).min(p_max);
            let prefix = match edit_hint {
                Some(byte) if lo < p_max => doc
                    .blocks
                    .partition_point(|b| b.source_range.end <= byte)
                    .clamp(lo, p_max),
                _ => p_max,
            };
            let suffix = s_max.min(min_len - prefix);
            for (i, shape) in new.iter().enumerate().take(prefix) {
                if !shape.image {
                    measured[i] = self.measured[i];
                }
            }
            for k in 1..=suffix {
                if !new[new.len() - k].image {
                    measured[new.len() - k] = self.measured[old.len() - k];
                }
            }
            shift = Some((prefix, suffix, old.len(), new.len()));
        } else {
            // Another font size: the width-dependent measurements are kept no longer either.
            self.width = 0.0;
        }
        self.built = true;
        self.content_gen = content_gen;
        self.font_bits = font_bits;
        self.shapes = shapes;
        self.est = est;
        self.measured = measured;
        self.pending = None;
        self.drawn = None;
        self.shift = shift;
        true
    }

    /// An anchor taken before the last `sync`, in the new block numbers: a block in the
    /// unchanged end part moves with the blocks added or removed before it.
    fn remap(&self, anchor: Anchor) -> Anchor {
        match (anchor, self.shift) {
            (Anchor::Block(i, off), Some((prefix, suffix, old_len, new_len))) if i >= prefix => {
                if i >= old_len - suffix {
                    Anchor::Block(i + new_len - old_len, off)
                } else {
                    Anchor::Block(i.min(new_len.saturating_sub(1)), off)
                }
            }
            _ => anchor,
        }
    }

    /// `sync` keeping the view on the same content; returns the new scroll position when it
    /// changed.
    pub(super) fn sync_keeping(
        &mut self,
        doc: &MarkdownDocument,
        content_gen: u64,
        font_size: f32,
        estimate: impl Fn(&MarkdownBlock) -> f32,
        scroll_y: f32,
        at_end: bool,
    ) -> Option<f32> {
        if !self.built {
            self.sync(doc, content_gen, font_size, estimate);
            return None;
        }
        let anchor = self.anchor(scroll_y, at_end);
        let before = self.offset_for(anchor);
        if !self.sync(doc, content_gen, font_size, estimate) {
            return None;
        }
        let after = self.offset_for(self.remap(anchor));
        ((after - before).abs() > MOVE_EPS || after.is_infinite()).then_some(after)
    }

    /// Stores what a frame measured (called while the frame is drawn). Returns whether it
    /// differs from what the frame was drawn with: then the preview must draw again.
    pub(super) fn record(&mut self, m: Measurement) -> bool {
        let changed = match &self.drawn {
            Some(d)
                if d.content_gen == m.content_gen
                    && d.font_bits == m.font_bits
                    && d.start == m.start
                    && d.used.len() == m.heights.len() =>
            {
                (d.width - m.width).abs() > TOLERANCE
                    || (d.header - m.header).abs() > TOLERANCE
                    || d.used
                        .iter()
                        .zip(&m.heights)
                        .any(|(a, b)| (a - b).abs() > TOLERANCE)
            }
            _ => false,
        };
        if self.content_gen == m.content_gen && self.font_bits == m.font_bits {
            self.pending = Some(m);
        }
        changed
    }

    /// Applies the last measurement, keeping the view on the same content; returns the new
    /// scroll position when it changed. A measurement at another width first forgets all
    /// measured heights (they were for the old width).
    pub(super) fn apply_pending(&mut self, scroll_y: f32, at_end: bool) -> Option<f32> {
        let m = self.pending.take()?;
        if m.content_gen != self.content_gen || m.font_bits != self.font_bits {
            return None;
        }
        let anchor = self.anchor(scroll_y, at_end);
        let before = self.offset_for(anchor);
        if (m.width - self.width).abs() > TOLERANCE {
            self.measured.iter_mut().for_each(|h| *h = f32::NAN);
            self.width = m.width;
        }
        self.header = m.header;
        for (k, h) in m.heights.iter().enumerate() {
            if let Some(slot) = self.measured.get_mut(m.start + k) {
                *slot = *h;
            }
        }
        let after = self.offset_for(anchor);
        ((after - before).abs() > MOVE_EPS || after.is_infinite()).then_some(after)
    }

    /// The blocks to draw for scroll position `scroll_y` and a viewport of height
    /// `viewport`: the visible ones and one viewport above and below (at most
    /// `MAX_DRAWN_BLOCKS`, at least one when there are blocks).
    pub(super) fn visible(&self, scroll_y: f32, viewport: f32) -> Range<usize> {
        let n = self.len();
        if n == 0 {
            return 0..0;
        }
        let viewport = if viewport > 1.0 {
            viewport
        } else {
            FALLBACK_VIEWPORT
        };
        let sy = scroll_y.clamp(0.0, self.max_scroll(viewport));
        let lo = sy - viewport;
        let hi = sy + viewport * 2.0;
        let mut y = PAD_TOP + self.header;
        let mut start = n;
        for i in 0..n {
            let h = self.height(i);
            if y + h > lo {
                start = i;
                break;
            }
            y += h;
        }
        if start == n {
            start = n - 1;
            y = self.y_of(start);
        }
        let mut end = start;
        while end < n && end - start < MAX_DRAWN_BLOCKS && (end == start || y < hi) {
            y += self.height(end);
            end += 1;
        }
        start..end
    }

    /// The heights of the spacers before and after `range`.
    pub(super) fn spacers(&self, range: &Range<usize>) -> (f32, f32) {
        let before = (0..range.start).map(|j| self.height(j)).sum();
        let after = (range.end..self.len()).map(|j| self.height(j)).sum();
        (before, after)
    }

    /// Notes what a render draws (`range` with the current heights).
    pub(super) fn set_drawn(&mut self, range: &Range<usize>) {
        self.drawn = Some(Drawn {
            content_gen: self.content_gen,
            font_bits: self.font_bits,
            width: self.width,
            start: range.start,
            used: range.clone().map(|i| self.height(i)).collect(),
            header: self.header,
        });
    }

    #[cfg_attr(not(feature = "gui-test"), allow(dead_code))]
    pub(super) fn drawn(&self) -> Option<&Drawn> {
        self.drawn.as_ref()
    }

    /// Bytes this layout holds (for the memory record).
    #[cfg_attr(not(feature = "gui-test"), allow(dead_code))]
    pub(super) fn heap_bytes(&self) -> usize {
        self.shapes.capacity() * std::mem::size_of::<Shape>()
            + (self.est.capacity() + self.measured.capacity()) * std::mem::size_of::<f32>()
            + self
                .drawn
                .as_ref()
                .map_or(0, |d| d.used.capacity() * std::mem::size_of::<f32>())
            + self
                .pending
                .as_ref()
                .map_or(0, |m| m.heights.capacity() * std::mem::size_of::<f32>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use momiji_core::markdown::{MarkdownLimits, parse_markdown_with_control};

    fn doc(text: &str) -> MarkdownDocument {
        let d = momiji_core::Document::new(text);
        parse_markdown_with_control(&d.snapshot(), MarkdownLimits::default(), None)
    }

    fn est(_: &MarkdownBlock) -> f32 {
        50.0
    }

    fn paragraphs(n: usize) -> String {
        (0..n).map(|i| format!("paragraph {i}\n\n")).collect()
    }

    /// Paragraphs of different lengths (so that blocks can be told apart by their shape).
    fn distinct(range: std::ops::Range<usize>) -> String {
        range
            .map(|i| format!("p{}\n\n", "x".repeat(i + 1)))
            .collect()
    }

    #[test]
    fn blocks_added_or_removed_above_keep_the_view_on_its_block() {
        let mut l = PreviewLayout::default();
        let d = doc(&distinct(0..10));
        l.sync(&d, 1, 14.0, est);
        let y6 = l.y_of(6);
        // Two blocks inserted at the start: the old block 6 is now block 8.
        let more = doc(&format!(
            "{}\n\n{}\n\n{}",
            "a".repeat(30),
            "a".repeat(31),
            distinct(0..10)
        ));
        let y = l.sync_keeping(&more, 2, 14.0, est, y6, false);
        assert_eq!(y, Some(l.y_of(8)));
        // One block removed at the start again: back to block 7 of this result.
        let fewer = doc(&format!("{}\n\n{}", "a".repeat(31), distinct(0..10)));
        let y = l.sync_keeping(&fewer, 3, 14.0, est, l.y_of(8), false);
        assert_eq!(y, Some(l.y_of(7)));
    }

    #[test]
    fn positions_follow_estimates_then_measurements() {
        let d = doc(&paragraphs(10));
        let mut l = PreviewLayout::default();
        l.sync(&d, 1, 14.0, est);
        assert_eq!(l.len(), 10);
        assert_eq!(l.y_of(0), PAD_TOP);
        assert_eq!(l.y_of(3), PAD_TOP + 150.0);
        assert_eq!(l.content_height(), PAD_TOP + 500.0 + PAD_BOTTOM);
        l.set_drawn(&(0..3));
        let changed = l.record(Measurement {
            content_gen: 1,
            font_bits: 14f32.to_bits(),
            width: 400.0,
            start: 0,
            heights: vec![30.0, 30.0, 30.0],
            header: 0.0,
        });
        assert!(changed);
        l.apply_pending(0.0, false);
        assert_eq!(l.y_of(3), PAD_TOP + 90.0);
        assert_eq!(l.measured_count(), 3);
        assert_eq!(l.block_at(PAD_TOP + 95.0, 1.0), Some(3));
    }

    #[test]
    fn measurement_equal_to_drawn_needs_no_redraw() {
        let d = doc(&paragraphs(5));
        let mut l = PreviewLayout::default();
        l.sync(&d, 1, 14.0, est);
        l.set_drawn(&(0..2));
        let same = l.record(Measurement {
            content_gen: 1,
            font_bits: 14f32.to_bits(),
            width: 0.0,
            start: 0,
            heights: vec![50.2, 49.8],
            header: 0.0,
        });
        assert!(!same);
    }

    #[test]
    fn a_height_change_above_the_view_keeps_the_view_on_its_block() {
        let d = doc(&paragraphs(100));
        let mut l = PreviewLayout::default();
        l.sync(&d, 1, 14.0, est);
        // View at block 40, 10 px into it.
        let y = l.y_of(40) + 10.0;
        l.set_drawn(&(30..50));
        l.record(Measurement {
            content_gen: 1,
            font_bits: 14f32.to_bits(),
            width: 500.0,
            start: 30,
            heights: vec![20.0; 20],
            header: 0.0,
        });
        let new = l.apply_pending(y, false).expect("moved");
        assert_eq!(l.anchor(new, false), Anchor::Block(40, 10.0));
        assert_eq!(new, PAD_TOP + 30.0 * 50.0 + 10.0 * 20.0 + 10.0);
    }

    #[test]
    fn the_end_stays_the_end() {
        let d = doc(&paragraphs(20));
        let mut l = PreviewLayout::default();
        l.sync(&d, 1, 14.0, est);
        let max = l.max_scroll(300.0);
        l.set_drawn(&(14..20));
        l.record(Measurement {
            content_gen: 1,
            font_bits: 14f32.to_bits(),
            width: 500.0,
            start: 14,
            heights: vec![80.0; 6],
            header: 0.0,
        });
        assert_eq!(l.apply_pending(max, true), Some(f32::INFINITY));
    }

    #[test]
    fn another_width_forgets_measurements() {
        let d = doc(&paragraphs(10));
        let mut l = PreviewLayout::default();
        l.sync(&d, 1, 14.0, est);
        let m = |w: f32, start: usize, h: f32| Measurement {
            content_gen: 1,
            font_bits: 14f32.to_bits(),
            width: w,
            start,
            heights: vec![h; 2],
            header: 0.0,
        };
        l.record(m(500.0, 0, 30.0));
        l.apply_pending(0.0, false);
        l.record(m(500.0, 5, 30.0));
        l.apply_pending(0.0, false);
        assert_eq!(l.measured_count(), 4);
        l.record(m(300.0, 0, 70.0));
        l.apply_pending(0.0, false);
        assert_eq!(l.measured_count(), 2);
        assert_eq!(l.height(5), 50.0);
        assert_eq!(l.height(0), 70.0);
    }

    #[test]
    fn a_new_parse_keeps_unchanged_blocks_and_measures_the_edited_one_again() {
        let mut l = PreviewLayout::default();
        let d1 = doc(&paragraphs(10));
        l.sync(&d1, 1, 14.0, est);
        l.record(Measurement {
            content_gen: 1,
            font_bits: 14f32.to_bits(),
            width: 500.0,
            start: 0,
            heights: vec![33.0; 10],
            header: 0.0,
        });
        l.apply_pending(0.0, false);
        // Block 4 grows by some characters.
        let text = paragraphs(10).replace("paragraph 4\n", "paragraph 4 with more text\n");
        let d2 = doc(&text);
        assert!(l.sync(&d2, 2, 14.0, est));
        assert_eq!(l.measured_count(), 9);
        assert!(l.height(4) == 50.0);
        // A block inserted near the top shifts the rest; the tail keeps its heights.
        let text3 = format!("new block\n\n{}", paragraphs(10));
        let d3 = doc(&text3);
        l.sync(&d3, 3, 14.0, est);
        assert_eq!(l.len(), 11);
        assert_eq!(l.height(10), 33.0);
        // Another font size measures everything again.
        l.sync(&d3, 3, 16.0, est);
        assert_eq!(l.measured_count(), 0);
    }

    #[test]
    fn a_stale_measurement_is_not_applied() {
        let mut l = PreviewLayout::default();
        let d = doc(&paragraphs(10));
        l.sync(&d, 2, 14.0, est);
        l.record(Measurement {
            content_gen: 1,
            font_bits: 14f32.to_bits(),
            width: 500.0,
            start: 0,
            heights: vec![10.0; 5],
            header: 0.0,
        });
        assert_eq!(l.apply_pending(0.0, false), None);
        assert_eq!(l.measured_count(), 0);
    }

    #[test]
    fn images_are_measured_again_after_a_new_result() {
        let mut l = PreviewLayout::default();
        let text = "a\n\n![x](x.png)\n\nb\n";
        let d = doc(text);
        l.sync(&d, 1, 14.0, est);
        l.record(Measurement {
            content_gen: 1,
            font_bits: 14f32.to_bits(),
            width: 500.0,
            start: 0,
            heights: vec![30.0, 200.0, 30.0],
            header: 0.0,
        });
        l.apply_pending(0.0, false);
        assert_eq!(l.measured_count(), 3);
        l.sync(&d, 2, 14.0, est);
        assert_eq!(l.measured_count(), 2);
        assert_eq!(l.height(1), 50.0);
    }

    #[test]
    fn the_drawn_range_covers_the_view_and_a_margin_only() {
        let d = doc(&paragraphs(4000));
        let mut l = PreviewLayout::default();
        l.sync(&d, 1, 14.0, est);
        let r = l.visible(0.0, 600.0);
        assert_eq!(r.start, 0);
        assert!(r.end <= 40, "{r:?}");
        let mid = l.y_of(2000);
        let r = l.visible(mid, 600.0);
        assert!(
            r.contains(&2000) && r.start >= 1985 && r.end <= 2040,
            "{r:?}"
        );
        let r = l.visible(f32::INFINITY, 600.0);
        assert_eq!(r.end, 4000);
        assert!(r.start >= 3960, "{r:?}");
        // Tiny estimates never draw more than the limit.
        let mut tiny = PreviewLayout::default();
        tiny.sync(&d, 1, 14.0, |_| 0.1);
        assert!(tiny.visible(0.0, 600.0).len() <= MAX_DRAWN_BLOCKS);
        let (a, b) = l.spacers(&(10..20));
        assert_eq!((a, b), (500.0, 3980.0 * 50.0));
    }

    #[test]
    fn an_empty_document_draws_nothing() {
        let d = doc("");
        let mut l = PreviewLayout::default();
        l.sync(&d, 1, 14.0, est);
        assert_eq!(l.visible(0.0, 600.0), 0..0);
        assert_eq!(l.block_at(0.0, 0.75), None);
    }

    /// Phase 8-9-2 (R1-IA-01): paragraphs of the same kind and length but other text.
    fn same_length(range: std::ops::Range<usize>) -> String {
        range.map(|i| format!("para {i:03}\n\n")).collect()
    }

    #[test]
    fn same_length_blocks_added_removed_or_replaced_above_keep_the_view_on_its_block() {
        let mut l = PreviewLayout::default();
        l.sync(&doc(&same_length(0..10)), 1, 14.0, est);
        // Inserted at the start: the old block 6 is block 7 now.
        let y = l.sync_keeping(
            &doc(&format!("para 999\n\n{}", same_length(0..10))),
            2,
            14.0,
            est,
            l.y_of(6),
            false,
        );
        assert_eq!(y, Some(l.y_of(7)));
        // Removed at the start again, and one more: the old block 7 is block 5 now.
        let y = l.sync_keeping(&doc(&same_length(1..10)), 3, 14.0, est, l.y_of(7), false);
        assert_eq!(y, Some(l.y_of(5)));
        // Replaced by other text of the same length: the view does not move.
        let y = l.sync_keeping(
            &doc(&format!("para 777\n\n{}", same_length(2..10))),
            4,
            14.0,
            est,
            l.y_of(5),
            false,
        );
        assert_eq!(y, None);
        assert_eq!(l.block_at(l.y_of(5), 1.0), Some(5));
    }

    fn run(n: usize) -> String {
        format!("{}end\n\n", "same\n\n".repeat(n))
    }

    #[test]
    fn identical_blocks_follow_the_edit_position() {
        // Inserted at the start of a run of identical blocks (the caret after it, byte 6):
        // the view keeps the same blocks below it (the old block 3 is block 4).
        let mut l = PreviewLayout::default();
        l.sync(&doc(&run(5)), 1, 14.0, est);
        l.set_edit_hint(Some(6));
        let y = l.sync_keeping(&doc(&run(6)), 2, 14.0, est, l.y_of(3), false);
        assert_eq!(y, Some(l.y_of(4)));
        // Removed at the start (the caret at byte 0): the old block 4 is block 3 again.
        l.set_edit_hint(Some(0));
        let y = l.sync_keeping(&doc(&run(5)), 3, 14.0, est, l.y_of(4), false);
        assert_eq!(y, Some(l.y_of(3)));
        // The hint is used once: without one, the longest equal start is kept (as before),
        // which shows the same text at the anchor.
        let y = l.sync_keeping(&doc(&run(6)), 4, 14.0, est, l.y_of(3), false);
        assert_eq!(y, None);
        // A hint past the text cannot pick a split the blocks do not allow.
        l.set_edit_hint(Some(usize::MAX));
        let y = l.sync_keeping(&doc(&run(5)), 5, 14.0, est, l.y_of(3), false);
        assert_eq!(y, None);
        assert_eq!(l.len(), 6);
    }

    #[test]
    fn a_block_replaced_inside_a_run_of_identical_blocks_does_not_move_the_view() {
        let mut l = PreviewLayout::default();
        l.sync(&doc(&run(5)), 1, 14.0, est);
        l.set_edit_hint(Some(7));
        let changed = format!("same\n\nSAME\n\n{}", run(3));
        let y = l.sync_keeping(&doc(&changed), 2, 14.0, est, l.y_of(3), false);
        assert_eq!(y, None);
        assert_eq!(l.block_at(l.y_of(3), 1.0), Some(3));
    }
}
