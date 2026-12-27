//! Phase 8-8-7: Vi motions on a [`Snapshot`].
//!
//! Every function walks grapheme clusters through the rope (no copy of a line or of the
//! document) and returns grapheme boundaries only, so a caret never lands inside a UTF-8
//! sequence, a CRLF pair or a cluster (combining marks, ZWJ emoji). Word classes are the
//! editor's own ([`crate::ops::word_range_at`]: ASCII word, fullwidth alphanumeric,
//! hiragana, katakana, kanji, punctuation), so `w` stops where a double click selects.
//!
//! A single motion scans at most [`MAX_SCAN_GRAPHEMES`] clusters; past that it stops and
//! reports [`Scanned::truncated`], so a count on a huge one-line document cannot stall the
//! GUI thread for long.

use std::ops::Range;

use ropey::Rope;

use crate::EditError;
use crate::document::Snapshot;
use crate::ops::{WordClass, word_class_of_char};
use crate::position::{BytePos, Column, GraphemeScan, LineIndex, byte_slice};

/// Upper bound of grapheme clusters one motion (with its count) may scan.
pub const MAX_SCAN_GRAPHEMES: usize = 4_000_000;

/// Where a scanning motion ended, and whether it stopped at [`MAX_SCAN_GRAPHEMES`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Scanned {
    pub pos: BytePos,
    pub truncated: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Class {
    Blank,
    Newline,
    Word(WordClassKey),
}

/// `WordClass` without its crate-private type in a public-facing enum.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WordClassKey {
    Big,
    Small(u8),
}

fn class_of(c: char, big: bool) -> Class {
    if c == '\n' || c == '\r' {
        return Class::Newline;
    }
    if c.is_whitespace() {
        return Class::Blank;
    }
    if big {
        return Class::Word(WordClassKey::Big);
    }
    let key = match word_class_of_char(c) {
        WordClass::Space => return Class::Blank,
        WordClass::AsciiWord => 1,
        WordClass::FullwidthAlnum => 2,
        WordClass::Hiragana => 3,
        WordClass::Katakana => 4,
        WordClass::Kanji => 5,
        WordClass::Punct => 6,
    };
    Class::Word(WordClassKey::Small(key))
}

/// Grapheme clusters from a position, forward or backward, with the first scalar of each.
struct Clusters<'a> {
    rope: &'a Rope,
    scan: GraphemeScan<'a>,
    at: BytePos,
    forward: bool,
    steps: usize,
}

impl<'a> Clusters<'a> {
    fn new(snapshot: &'a Snapshot, at: BytePos, forward: bool) -> Result<Self, EditError> {
        snapshot.validate_position(at)?;
        Ok(Self {
            rope: &snapshot.rope,
            scan: GraphemeScan::new(&snapshot.rope, at, forward),
            at,
            forward,
            steps: 0,
        })
    }

    /// The next cluster as `(range, first scalar)`, or `None` at the document edge or once
    /// the scan budget is spent (`exhausted` tells which).
    fn next(&mut self) -> Result<Option<(Range<BytePos>, char)>, EditError> {
        if self.steps >= MAX_SCAN_GRAPHEMES {
            return Ok(None);
        }
        let Some(other) = self.scan.step()? else {
            return Ok(None);
        };
        self.steps += 1;
        let range = if self.forward {
            self.at..other
        } else {
            other..self.at
        };
        self.at = other;
        let first = self.rope.char(self.rope.byte_to_char(range.start.0));
        Ok(Some((range, first)))
    }

    fn exhausted(&self) -> bool {
        self.steps >= MAX_SCAN_GRAPHEMES
    }
}

/// The logical line of `pos`.
pub fn line_of(snapshot: &Snapshot, pos: BytePos) -> Result<LineIndex, EditError> {
    snapshot.byte_to_line(pos)
}

fn is_line_start(snapshot: &Snapshot, pos: BytePos) -> bool {
    let rope = &snapshot.rope;
    rope.line_to_byte(rope.byte_to_line(pos.0)) == pos.0
}

/// `^`: the first non-blank cluster of `line`, or its end when it has none.
pub fn first_non_blank(snapshot: &Snapshot, line: LineIndex) -> Result<BytePos, EditError> {
    let body = snapshot.line_range(line, false)?;
    let mut clusters = Clusters::new(snapshot, body.start, true)?;
    while let Some((range, first)) = clusters.next()? {
        if range.start >= body.end {
            break;
        }
        if !first.is_whitespace() {
            return Ok(range.start);
        }
    }
    Ok(body.end)
}

/// The start of the last cluster of `line` (where `$` puts a NORMAL-mode caret), or the line
/// start when the line is empty.
pub fn last_cluster_start(snapshot: &Snapshot, line: LineIndex) -> Result<BytePos, EditError> {
    let body = snapshot.line_range(line, false)?;
    if body.is_empty() {
        return Ok(body.start);
    }
    Ok(snapshot.previous_grapheme(body.end)?.unwrap_or(body.start))
}

/// A NORMAL-mode caret never sits after the last cluster of a non-empty line.
pub fn clamp_normal(snapshot: &Snapshot, pos: BytePos) -> Result<BytePos, EditError> {
    let line = snapshot.byte_to_line(pos)?;
    let body = snapshot.line_range(line, false)?;
    if pos >= body.end && !body.is_empty() {
        return last_cluster_start(snapshot, line);
    }
    Ok(pos.max(body.start))
}

/// `l` (and `count l`): right within the line. `past_end` allows the position after the last
/// cluster (INSERT `a`, operator targets); otherwise the last cluster is the limit.
pub fn cluster_right(
    snapshot: &Snapshot,
    pos: BytePos,
    count: usize,
    past_end: bool,
) -> Result<BytePos, EditError> {
    let line = snapshot.byte_to_line(pos)?;
    let body = snapshot.line_range(line, false)?;
    let limit = if past_end {
        body.end
    } else {
        last_cluster_start(snapshot, line)?
    };
    let mut at = pos;
    let mut clusters = Clusters::new(snapshot, pos, true)?;
    for _ in 0..count {
        if at >= limit {
            break;
        }
        match clusters.next()? {
            Some((range, _)) if range.end <= limit => at = range.end,
            _ => break,
        }
    }
    Ok(at.min(limit.max(pos)))
}

/// `h` (and `count h`): left within the line, stopping at its start.
pub fn cluster_left(snapshot: &Snapshot, pos: BytePos, count: usize) -> Result<BytePos, EditError> {
    let line = snapshot.byte_to_line(pos)?;
    let start = snapshot.line_range(line, false)?.start;
    let mut at = pos;
    let mut clusters = Clusters::new(snapshot, pos, false)?;
    for _ in 0..count {
        if at <= start {
            break;
        }
        match clusters.next()? {
            Some((range, _)) => at = range.start.max(start),
            None => break,
        }
    }
    Ok(at)
}

/// `count j` / `count k` / `G`: the cluster of `line` at display `column` (wide characters and
/// tabs counted; never inside a cluster).
pub fn at_column(
    snapshot: &Snapshot,
    line: LineIndex,
    column: usize,
    tab_width: usize,
) -> Result<BytePos, EditError> {
    crate::multicursor::byte_at_column(snapshot, line, Column(column), tab_width)
}

/// `w` / `W`: the start of the next word, `count` times. An empty line counts as a word.
/// At the end of the document the result is the document end.
pub fn word_forward(
    snapshot: &Snapshot,
    pos: BytePos,
    count: usize,
    big: bool,
) -> Result<Scanned, EditError> {
    let mut clusters = Clusters::new(snapshot, pos, true)?;
    let mut at = pos;
    for _ in 0..count.max(1) {
        match word_forward_once(&mut clusters, big)? {
            Some(next) => at = next,
            None => {
                let truncated = clusters.exhausted();
                return Ok(Scanned {
                    pos: if truncated {
                        clusters.at
                    } else {
                        BytePos(snapshot.byte_len())
                    },
                    truncated,
                });
            }
        }
        clusters = Clusters {
            steps: clusters.steps,
            ..Clusters::new(snapshot, at, true)?
        };
    }
    Ok(Scanned {
        pos: at,
        truncated: false,
    })
}

fn word_forward_once(clusters: &mut Clusters<'_>, big: bool) -> Result<Option<BytePos>, EditError> {
    let Some((_, first)) = clusters.next()? else {
        return Ok(None);
    };
    let start_class = class_of(first, big);
    // Leave the current word (a run of one class on one line).
    let mut crossed_newline = start_class == Class::Newline;
    let mut pending = None;
    if let Class::Word(_) = start_class {
        loop {
            let Some((range, c)) = clusters.next()? else {
                return Ok(None);
            };
            let class = class_of(c, big);
            if class == start_class {
                continue;
            }
            if let Class::Word(_) = class {
                return Ok(Some(range.start));
            }
            pending = Some((range, class));
            break;
        }
    }
    // Skip blanks and line ends; stop at a word, or at an empty line.
    loop {
        let (range, class) = match pending.take() {
            Some(item) => item,
            None => match clusters.next()? {
                Some((range, c)) => (range, class_of(c, big)),
                None => return Ok(None),
            },
        };
        match class {
            Class::Blank => {}
            Class::Newline => {
                if crossed_newline && is_line_start_rope(clusters.rope, range.start) {
                    return Ok(Some(range.start));
                }
                crossed_newline = true;
            }
            Class::Word(_) => return Ok(Some(range.start)),
        }
    }
}

fn is_line_start_rope(rope: &Rope, pos: BytePos) -> bool {
    rope.line_to_byte(rope.byte_to_line(pos.0)) == pos.0
}

/// `b` / `B`: the start of the previous word, `count` times. An empty line counts as a word.
pub fn word_backward(
    snapshot: &Snapshot,
    pos: BytePos,
    count: usize,
    big: bool,
) -> Result<Scanned, EditError> {
    let mut at = pos;
    let mut steps = 0usize;
    for _ in 0..count.max(1) {
        let mut clusters = Clusters::new(snapshot, at, false)?;
        clusters.steps = steps;
        let mut found = None;
        let mut word: Option<(Class, BytePos)> = None;
        while let Some((range, c)) = clusters.next()? {
            let class = class_of(c, big);
            match (word, class) {
                (None, Class::Blank) => {}
                (None, Class::Newline) => {
                    // An empty line (its line end is also its start) is a word of its own.
                    if is_line_start(snapshot, range.start) {
                        found = Some(range.start);
                        break;
                    }
                }
                (None, Class::Word(_)) => word = Some((class, range.start)),
                (Some((current, _)), next) if next == current => {
                    word = Some((current, range.start));
                }
                (Some((_, start)), _) => {
                    found = Some(start);
                    break;
                }
            }
        }
        steps = clusters.steps;
        let truncated = clusters.exhausted();
        let target = found.or(word.map(|(_, start)| start));
        match target {
            Some(target) if !truncated || found.is_some() => at = target,
            _ if truncated => {
                return Ok(Scanned {
                    pos: clusters.at,
                    truncated: true,
                });
            }
            _ => {
                return Ok(Scanned {
                    pos: BytePos(0),
                    truncated: false,
                });
            }
        }
    }
    Ok(Scanned {
        pos: at,
        truncated: false,
    })
}

/// `e` / `E`: the start of the last cluster of the next word end, `count` times (blank lines
/// are skipped, as in Vi). At the end of the document the last cluster's start.
pub fn word_end(
    snapshot: &Snapshot,
    pos: BytePos,
    count: usize,
    big: bool,
) -> Result<Scanned, EditError> {
    let mut at = pos;
    let mut steps = 0usize;
    for _ in 0..count.max(1) {
        let mut clusters = Clusters::new(snapshot, at, true)?;
        clusters.steps = steps;
        // Move at least one cluster.
        if clusters.next()?.is_none() {
            break;
        }
        let mut current: Option<(Class, BytePos)> = None;
        let mut ended = None;
        while let Some((range, c)) = clusters.next()? {
            let class = class_of(c, big);
            match current {
                None => {
                    if let Class::Word(_) = class {
                        current = Some((class, range.start));
                    }
                }
                Some((word, _)) if class == word => current = Some((word, range.start)),
                Some((_, last)) => {
                    ended = Some(last);
                    break;
                }
            }
        }
        steps = clusters.steps;
        if clusters.exhausted() && ended.is_none() {
            return Ok(Scanned {
                pos: current.map_or(clusters.at, |(_, last)| last),
                truncated: true,
            });
        }
        match ended.or(current.map(|(_, last)| last)) {
            Some(last) => at = last,
            None => break,
        }
    }
    Ok(Scanned {
        pos: at,
        truncated: false,
    })
}

/// `f` `F` `t` `T` (and `;` `,`): the `count`-th cluster equal to `target` on the line of
/// `pos`, after (`forward`) or before it. `till` stops one cluster short. `None` when there
/// are not that many on the line (the caret then does not move, as in Vi).
pub fn find_in_line(
    snapshot: &Snapshot,
    pos: BytePos,
    target: &str,
    forward: bool,
    till: bool,
    count: usize,
) -> Result<Option<BytePos>, EditError> {
    if target.is_empty() {
        return Ok(None);
    }
    let line = snapshot.byte_to_line(pos)?;
    let body = snapshot.line_range(line, false)?;
    let mut clusters = Clusters::new(snapshot, pos, forward)?;
    let mut remaining = count.max(1);
    let mut previous: Option<Range<BytePos>> = None;
    let mut first = true;
    while let Some((range, _)) = clusters.next()? {
        if range.start < body.start || range.end > body.end {
            break;
        }
        let is_current = first && forward;
        first = false;
        // `t` repeated from just before a match must not find the same one again.
        if !is_current && byte_slice(&snapshot.rope, range.clone())? == target {
            remaining -= 1;
            if remaining == 0 {
                if !till {
                    return Ok(Some(range.start));
                }
                return Ok(Some(if forward {
                    previous.map_or(pos, |prev| prev.start)
                } else {
                    range.end
                }));
            }
        }
        previous = Some(range);
    }
    Ok(None)
}

/// The cluster starting at `pos` (empty at a line end), for `r`, `~` and `f`-targets.
pub fn cluster_at(snapshot: &Snapshot, pos: BytePos) -> Result<Range<BytePos>, EditError> {
    let line = snapshot.byte_to_line(pos)?;
    let body = snapshot.line_range(line, false)?;
    if pos >= body.end {
        return Ok(pos..pos);
    }
    let end = snapshot.next_grapheme(pos)?.unwrap_or(pos).min(body.end);
    Ok(pos..end)
}

/// Whether the cluster at `pos` is the last one of its word (the next cluster has another
/// class, or the line ends). False on a blank or at a line end. Used by `cw`, which changes
/// only to the end of the current word.
pub fn is_word_end(snapshot: &Snapshot, pos: BytePos, big: bool) -> Result<bool, EditError> {
    let mut clusters = Clusters::new(snapshot, pos, true)?;
    let Some((_, first)) = clusters.next()? else {
        return Ok(false);
    };
    let class = class_of(first, big);
    if !matches!(class, Class::Word(_)) {
        return Ok(false);
    }
    Ok(match clusters.next()? {
        Some((_, next)) => class_of(next, big) != class,
        None => true,
    })
}

/// Whether the cluster at `pos` is a blank (space or tab), or `pos` is at a line end.
pub fn is_blank_at(snapshot: &Snapshot, pos: BytePos) -> Result<bool, EditError> {
    let mut clusters = Clusters::new(snapshot, pos, true)?;
    Ok(match clusters.next()? {
        Some((_, first)) => !matches!(class_of(first, false), Class::Word(_)),
        None => true,
    })
}
