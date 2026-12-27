// SPDX-License-Identifier: Apache-2.0
//! Phase 8-8-2: scrollbar geometry shared by the text editor and the large-file view.
//!
//! The scrollbar keeps no scroll position of its own. Each paint derives `Metrics` from
//! the view's existing scroll state, and every scrollbar operation is turned back into
//! that state. This module is pure arithmetic so it can be tested without a window.

/// Thickness of a scrollbar track in logical pixels.
pub(crate) const THICKNESS: f32 = 12.0;
/// Smallest thumb length in logical pixels (shorter tracks use the whole track).
pub(crate) const MIN_THUMB: f32 = 24.0;

/// A scroll position in the view's own unit (lines, scalars or bytes).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Metrics {
    /// Current position, `0.0..=max_offset`.
    pub offset: f64,
    /// Largest position; `0.0` means the content cannot be scrolled.
    pub max_offset: f64,
    /// Amount of content one screen shows, in the same unit.
    pub visible: f64,
}

/// Where a press on the track landed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Hit {
    /// On the thumb; `grab` is the distance from the thumb start to the pointer.
    Thumb { grab: f32 },
    /// On the track before the thumb (page up / page left).
    Before,
    /// On the track after the thumb (page down / page right).
    After,
}

impl Metrics {
    pub(crate) fn new(offset: f64, max_offset: f64, visible: f64) -> Self {
        let max_offset = if max_offset.is_finite() {
            max_offset.max(0.0)
        } else {
            0.0
        };
        let offset = if offset.is_finite() {
            offset.clamp(0.0, max_offset)
        } else {
            0.0
        };
        let visible = if visible.is_finite() {
            visible.max(0.0)
        } else {
            0.0
        };
        Self {
            offset,
            max_offset,
            visible,
        }
    }

    pub(crate) fn scrollable(&self) -> bool {
        self.max_offset > 0.0
    }

    /// Thumb `(start, length)` along a track of `track` pixels, or `None` when the content
    /// cannot be scrolled (the track is then drawn without a thumb).
    pub(crate) fn thumb(&self, track: f32) -> Option<(f32, f32)> {
        if !self.scrollable() || track <= 0.0 || !track.is_finite() {
            return None;
        }
        let content = self.max_offset + self.visible.max(1.0);
        let proportional = track * (self.visible.max(1.0) / content) as f32;
        let length = proportional.max(MIN_THUMB.min(track)).min(track);
        let free = track - length;
        let start = free * (self.offset / self.max_offset) as f32;
        Some((start.clamp(0.0, free), length))
    }

    /// Position for a thumb whose start is dragged to `thumb_start` pixels.
    pub(crate) fn offset_for_thumb_start(&self, track: f32, thumb_start: f32) -> f64 {
        let Some((_, length)) = self.thumb(track) else {
            return 0.0;
        };
        let free = track - length;
        if free <= 0.0 || !thumb_start.is_finite() {
            return if thumb_start > 0.0 {
                self.max_offset
            } else {
                0.0
            };
        }
        (f64::from(thumb_start / free)).clamp(0.0, 1.0) * self.max_offset
    }

    /// Classifies a press `along` pixels from the track start.
    pub(crate) fn hit(&self, track: f32, along: f32) -> Option<Hit> {
        let (start, length) = self.thumb(track)?;
        Some(if along < start {
            Hit::Before
        } else if along >= start + length {
            Hit::After
        } else {
            Hit::Thumb {
                grab: along - start,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unscrollable_content_has_no_thumb_and_no_hit() {
        let m = Metrics::new(0.0, 0.0, 40.0);
        assert!(!m.scrollable());
        assert_eq!(m.thumb(500.0), None);
        assert_eq!(m.hit(500.0, 10.0), None);
        assert_eq!(m.offset_for_thumb_start(500.0, 100.0), 0.0);
    }

    #[test]
    fn thumb_spans_the_track_ends_exactly() {
        let m = Metrics::new(0.0, 960.0, 40.0);
        let (start, length) = m.thumb(500.0).unwrap();
        assert_eq!(start, 0.0);
        // Proportional length is 500 * 40 / 1000 = 20 px, below the minimum size.
        assert!((length - MIN_THUMB).abs() < 0.01);
        let wide = Metrics::new(0.0, 600.0, 400.0);
        let (_, wide_length) = wide.thumb(500.0).unwrap();
        assert!((wide_length - 500.0 * 400.0 / 1000.0).abs() < 0.01);
        let end = Metrics::new(960.0, 960.0, 40.0);
        let (s, l) = end.thumb(500.0).unwrap();
        assert!((s + l - 500.0).abs() < 0.01);
        // Dragging the thumb to either end reaches the first and last position.
        assert_eq!(m.offset_for_thumb_start(500.0, -50.0), 0.0);
        assert_eq!(m.offset_for_thumb_start(500.0, 10_000.0), 960.0);
        assert_eq!(m.offset_for_thumb_start(500.0, 500.0 - length), 960.0);
    }

    #[test]
    fn huge_documents_keep_a_usable_minimum_thumb() {
        // 64 MiB of short lines: about 6.7 million lines.
        let m = Metrics::new(3_355_443.0, 6_710_886.0, 45.0);
        let (start, length) = m.thumb(700.0).unwrap();
        assert_eq!(length, MIN_THUMB);
        assert!((start - (700.0 - MIN_THUMB) / 2.0).abs() < 0.01);
        // A round trip through the thumb position lands on the same line (±1 px).
        let back = m.offset_for_thumb_start(700.0, start);
        assert!((back - 3_355_443.0).abs() <= 6_710_886.0 / f64::from(700.0 - MIN_THUMB));
        // A track shorter than the minimum thumb uses the whole track.
        let tiny = m.thumb(10.0).unwrap();
        assert_eq!(tiny, (0.0, 10.0));
    }

    #[test]
    fn presses_are_classified_relative_to_the_thumb() {
        let m = Metrics::new(500.0, 1000.0, 100.0);
        let (start, length) = m.thumb(400.0).unwrap();
        assert_eq!(m.hit(400.0, start - 1.0), Some(Hit::Before));
        assert_eq!(m.hit(400.0, start + length + 1.0), Some(Hit::After));
        assert_eq!(m.hit(400.0, start + 3.0), Some(Hit::Thumb { grab: 3.0 }));
    }

    #[test]
    fn non_finite_and_out_of_range_inputs_are_clamped() {
        let m = Metrics::new(f64::NAN, f64::INFINITY, -3.0);
        assert!(!m.scrollable());
        let m = Metrics::new(2000.0, 1000.0, 10.0);
        assert_eq!(m.offset, 1000.0);
        let m = Metrics::new(-5.0, 1000.0, 10.0);
        assert_eq!(m.offset, 0.0);
        assert_eq!(m.offset_for_thumb_start(300.0, f32::NAN), 0.0);
    }
}
