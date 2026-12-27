// SPDX-License-Identifier: Apache-2.0

//! Nami2000-style hierarchical outline parser, node model, and atomic edit planner (Phase 5 / OUT-01).
//!
//! All structural edits compile down to standard [`Transaction`] values against the single shared
//! [`Document`], preserving existing Undo/Redo history, dirty tracking, and byte-exact storage.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::syntax::FileType;
use crate::{BytePos, Edit, LineIndex, Revision, Selection, Snapshot, Transaction};

/// Maximum supported heading depth (matches Markdown ATX `#`..`######`).
pub const MAX_OUTLINE_LEVEL: u8 = 6;

/// Stable node identifier derived from parent path, normalized title, and sibling occurrence.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct OutlineNodeId(pub u64);

impl fmt::Display for OutlineNodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:016x}", self.0)
    }
}

/// User-selectable outline parsing strategy for a tab.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OutlineParseMode {
    #[default]
    Auto,
    MarkdownHeadings,
    PlainTextHierarchy,
    Disabled,
}

/// Detected or chosen outline syntax family.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OutlineFormat {
    #[default]
    None,
    Markdown,
    PlainTextDot,
    PlainTextSymbol,
    PlainTextNumbered,
}

/// Confidence of automatic outline detection.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OutlineConfidence {
    #[default]
    None,
    High,
    Manual,
    Disabled,
}

/// Single node in an [`OutlineTree`], anchored to exact byte ranges in a [`Snapshot`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OutlineNode {
    pub id: OutlineNodeId,
    pub index: usize,
    pub parent: Option<usize>,
    pub children: Vec<usize>,
    pub level: u8,
    pub title: String,
    pub marker: String,
    pub line: LineIndex,
    /// Full heading line excluding trailing line ending.
    pub heading_range: Range<BytePos>,
    /// Title slice inside the heading line (excluding leading marker).
    pub title_range: Range<BytePos>,
    /// Own body slice immediately after the heading line up to the first child or next sibling.
    pub body_range: Range<BytePos>,
    /// Full subtree span from heading start through all descendants and their bodies.
    pub subtree_range: Range<BytePos>,
    /// Normalized anchor slug for indirect links.
    pub slug: String,
    /// True if another node in the same document shared the base slug.
    pub slug_collided: bool,
}

/// Parsed hierarchical outline anchored to a specific [`Revision`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OutlineTree {
    pub revision: Revision,
    pub format: OutlineFormat,
    pub confidence: OutlineConfidence,
    pub nodes: Vec<OutlineNode>,
    pub roots: Vec<usize>,
    pub cancelled: bool,
}

impl OutlineTree {
    pub fn empty(revision: Revision, confidence: OutlineConfidence) -> Self {
        Self {
            revision,
            format: OutlineFormat::None,
            confidence,
            nodes: Vec::new(),
            roots: Vec::new(),
            cancelled: false,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Nami2000-style fallback for plain/empty documents in Outline mode:
    /// when no structural headings exist (and parsing was not cancelled/disabled),
    /// treats the entire document as a single virtual root item whose title is line 0
    /// and whose body is line 1..end, without modifying the document, revision, dirty
    /// flag, or Undo/Redo history.
    pub fn with_implicit_root(self, snapshot: &Snapshot) -> Self {
        if !self.nodes.is_empty()
            || self.cancelled
            || self.confidence == OutlineConfidence::Disabled
        {
            return self;
        }
        let total_bytes = snapshot.byte_len();
        let (title, first_end, first_eol_end) = if total_bytes == 0 {
            (String::new(), BytePos(0), BytePos(0))
        } else {
            let line0_no_eol = snapshot
                .line_range(LineIndex(0), false)
                .unwrap_or(BytePos(0)..BytePos(total_bytes));
            let line0_with_eol = snapshot
                .line_range(LineIndex(0), true)
                .unwrap_or(BytePos(0)..BytePos(total_bytes));
            let text = snapshot
                .text(line0_no_eol.clone())
                .unwrap_or_default()
                .trim()
                .to_owned();
            (text, line0_no_eol.end, line0_with_eol.end)
        };
        let norm_title = title.to_lowercase();
        let id = compute_stable_node_id(0, &norm_title, 0);
        let slug = slugify(&title);
        let node = OutlineNode {
            id,
            index: 0,
            parent: None,
            children: Vec::new(),
            level: 1,
            title,
            marker: String::new(),
            line: LineIndex(0),
            heading_range: BytePos(0)..first_end,
            title_range: BytePos(0)..first_end,
            body_range: first_eol_end..BytePos(total_bytes),
            subtree_range: BytePos(0)..BytePos(total_bytes),
            slug,
            slug_collided: false,
        };
        Self {
            revision: self.revision,
            format: OutlineFormat::None,
            confidence: self.confidence,
            nodes: vec![node],
            roots: vec![0],
            cancelled: false,
        }
    }

    pub fn find_by_id(&self, id: OutlineNodeId) -> Option<usize> {
        self.nodes.iter().position(|n| n.id == id)
    }

    /// Returns true if `candidate` is `ancestor` or a descendant of `ancestor`.
    pub fn is_same_or_descendant(&self, ancestor: usize, candidate: usize) -> bool {
        if ancestor == candidate {
            return true;
        }
        let mut cur = self.nodes.get(candidate).and_then(|n| n.parent);
        while let Some(p) = cur {
            if p == ancestor {
                return true;
            }
            cur = self.nodes.get(p).and_then(|n| n.parent);
        }
        false
    }

    /// Counts all strict descendants of `node_idx`.
    pub fn descendant_count(&self, node_idx: usize) -> usize {
        let Some(node) = self.nodes.get(node_idx) else {
            return 0;
        };
        let mut count = 0usize;
        let mut stack = node.children.clone();
        while let Some(c) = stack.pop() {
            count += 1;
            if let Some(child) = self.nodes.get(c) {
                stack.extend_from_slice(&child.children);
            }
        }
        count
    }

    /// Returns flattened visible node indices respecting `collapsed` node IDs.
    pub fn visible_indices(&self, collapsed: &HashSet<OutlineNodeId>) -> Vec<usize> {
        let mut out = Vec::with_capacity(self.nodes.len());
        fn walk(
            tree: &OutlineTree,
            idx: usize,
            collapsed: &HashSet<OutlineNodeId>,
            out: &mut Vec<usize>,
        ) {
            out.push(idx);
            let node = &tree.nodes[idx];
            if !collapsed.contains(&node.id) {
                for &child in &node.children {
                    walk(tree, child, collapsed, out);
                }
            }
        }
        for &r in &self.roots {
            walk(self, r, collapsed, &mut out);
        }
        out
    }

    /// Finds the deepest node whose subtree contains `pos`.
    pub fn node_at_byte(&self, pos: BytePos) -> Option<usize> {
        if self.nodes.is_empty() {
            return None;
        }
        // Nodes are ordered by heading_range.start; find last node with heading_range.start <= pos.
        let idx = self
            .nodes
            .partition_point(|n| n.heading_range.start <= pos)
            .checked_sub(1)?;
        let node = &self.nodes[idx];
        if pos <= node.subtree_range.end {
            Some(idx)
        } else {
            None
        }
    }

    /// Returns `(min_level, max_level)` across `node_idx` and all of its descendants.
    pub fn subtree_level_bounds(&self, node_idx: usize) -> Option<(u8, u8)> {
        let root = self.nodes.get(node_idx)?;
        let mut min_lvl = root.level;
        let mut max_lvl = root.level;
        let mut stack = root.children.clone();
        while let Some(c) = stack.pop() {
            if let Some(child) = self.nodes.get(c) {
                min_lvl = min_lvl.min(child.level);
                max_lvl = max_lvl.max(child.level);
                stack.extend_from_slice(&child.children);
            }
        }
        Some((min_lvl, max_lvl))
    }

    /// Validates whether moving `src_idx` to `target` is structurally legal (neither cyclic
    /// nor overflowing/underflowing `1..=MAX_OUTLINE_LEVEL` for any node in the subtree).
    /// Returns `(target_root_level, delta)` on success.
    pub fn validate_move_target(
        &self,
        src_idx: usize,
        target: OutlineDropTarget,
    ) -> Result<(u8, i16), OutlineError> {
        let src = self.nodes.get(src_idx).ok_or(OutlineError::InvalidNode)?;
        let (min_sub, max_sub) = self
            .subtree_level_bounds(src_idx)
            .ok_or(OutlineError::InvalidNode)?;

        let target_level = match target {
            OutlineDropTarget::Before(dst_idx) | OutlineDropTarget::After(dst_idx) => {
                if self.is_same_or_descendant(src_idx, dst_idx) {
                    return Err(OutlineError::CyclicMove);
                }
                self.nodes
                    .get(dst_idx)
                    .ok_or(OutlineError::InvalidNode)?
                    .level
            }
            OutlineDropTarget::IntoChild(dst_idx) => {
                if self.is_same_or_descendant(src_idx, dst_idx) {
                    return Err(OutlineError::CyclicMove);
                }
                let dst = self.nodes.get(dst_idx).ok_or(OutlineError::InvalidNode)?;
                if dst.level >= MAX_OUTLINE_LEVEL {
                    return Err(OutlineError::LevelOverflow);
                }
                dst.level + 1
            }
            OutlineDropTarget::ToRootEnd => 1,
        };

        let delta = i16::from(target_level) - i16::from(src.level);
        if i16::from(max_sub) + delta > i16::from(MAX_OUTLINE_LEVEL) {
            return Err(OutlineError::LevelOverflow);
        }
        if i16::from(min_sub) + delta < 1 {
            return Err(OutlineError::CannotPromote);
        }
        Ok((target_level, delta))
    }

    /// Returns the search scope (`Range<BytePos>`) for a node or its subtree.
    /// Returns `None` if `node_id` is not present (fail-closed; never expands to whole document).
    pub fn search_scope_for_node(
        &self,
        node_id: OutlineNodeId,
        include_subtree: bool,
    ) -> Option<Range<BytePos>> {
        let idx = self.find_by_id(node_id)?;
        let node = &self.nodes[idx];
        if include_subtree {
            Some(node.subtree_range.clone())
        } else {
            Some(node.heading_range.start..node.body_range.end)
        }
    }
}

/// Drop target for drag-and-drop or programmatic node movement.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutlineDropTarget {
    Before(usize),
    After(usize),
    IntoChild(usize),
    ToRootEnd,
}

/// Export format for outline trees or subtrees.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutlineExportFormat {
    Markdown,
    PlainText,
    IndentedTitles,
}

/// Result of resolving an indirect outline node link across one or more open documents.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LinkResolution {
    Resolved {
        doc_key: String,
        node_id: OutlineNodeId,
        line: LineIndex,
        byte_pos: BytePos,
    },
    Ambiguous {
        candidates: Vec<(String, OutlineNodeId, String)>,
    },
    Broken {
        reason: String,
    },
}

/// Errors produced by outline edit planning.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OutlineError {
    StaleRevision,
    InvalidNode,
    CyclicMove,
    CannotPromote,
    CannotDemote,
    LevelOverflow,
    IncompatibleFormat,
    NoAdjacentSibling,
    EmptyTitle,
    Internal(String),
}

impl fmt::Display for OutlineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StaleRevision => f.write_str("outline tree is stale for current revision"),
            Self::InvalidNode => f.write_str("outline node index is invalid"),
            Self::CyclicMove => f.write_str("refused to move a node into itself or its descendant"),
            Self::CannotPromote => f.write_str("node is already at top level"),
            Self::CannotDemote => f.write_str("node is already at maximum depth"),
            Self::LevelOverflow => f.write_str(
                "operation refused: subtree would exceed maximum outline depth (level 6)",
            ),
            Self::IncompatibleFormat => {
                f.write_str("operation refused: incompatible outline heading format")
            }
            Self::NoAdjacentSibling => f.write_str("no adjacent sibling in requested direction"),
            Self::EmptyTitle => f.write_str("node title cannot be empty"),
            Self::Internal(msg) => write!(f, "outline internal error: {msg}"),
        }
    }
}

impl std::error::Error for OutlineError {}

/// Outcome metadata alongside a planned [`Transaction`].
#[derive(Clone, Debug)]
pub struct PlannedOutlineEdit {
    pub transaction: Transaction,
    pub affected_nodes: usize,
    pub target_line_hint: Option<usize>,
    /// Post-edit byte offset of the operated node's heading start for reliable selection tracking.
    pub target_byte_hint: Option<BytePos>,
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct RawHeading {
    level: u8,
    title: String,
    marker: String,
    line: LineIndex,
    heading_range: Range<BytePos>,
    title_range: Range<BytePos>,
    line_end_with_eol: BytePos,
}

/// Parses an [`OutlineTree`] from `snapshot` with cooperative cancellation support.
pub fn parse_outline_with_control(
    snapshot: &Snapshot,
    file_type: FileType,
    mode: OutlineParseMode,
    cancelled: Option<&AtomicBool>,
) -> OutlineTree {
    let rev = snapshot.revision();
    if mode == OutlineParseMode::Disabled {
        return OutlineTree::empty(rev, OutlineConfidence::Disabled);
    }
    let total_bytes = snapshot.byte_len();
    if total_bytes == 0 {
        return OutlineTree::empty(
            rev,
            if mode == OutlineParseMode::Auto {
                OutlineConfidence::None
            } else {
                OutlineConfidence::Manual
            },
        );
    }

    // Materialize once for linear O(N) scanning without per-line Rope lookups.
    let Ok(full_text) = snapshot.text(BytePos(0)..BytePos(total_bytes)) else {
        return OutlineTree::empty(rev, OutlineConfidence::None);
    };

    match mode {
        OutlineParseMode::MarkdownHeadings => {
            let (raws, was_cancelled) = scan_markdown_headings(&full_text, cancelled);
            if was_cancelled {
                let mut t = OutlineTree::empty(rev, OutlineConfidence::Manual);
                t.cancelled = true;
                return t;
            }
            build_tree(
                rev,
                OutlineFormat::Markdown,
                OutlineConfidence::Manual,
                raws,
                total_bytes,
            )
        }
        OutlineParseMode::PlainTextHierarchy => {
            let (fmt, raws, was_cancelled) = scan_plaintext_headings(&full_text, true, cancelled);
            if was_cancelled {
                let mut t = OutlineTree::empty(rev, OutlineConfidence::Manual);
                t.cancelled = true;
                return t;
            }
            build_tree(rev, fmt, OutlineConfidence::Manual, raws, total_bytes)
        }
        OutlineParseMode::Auto => {
            // Never auto-treat source code, config files, or logs as hierarchical outlines.
            if matches!(
                file_type,
                FileType::Rust
                    | FileType::Python
                    | FileType::Json
                    | FileType::Shell
                    | FileType::CStyle
            ) {
                return OutlineTree::empty(rev, OutlineConfidence::None);
            }
            if file_type == FileType::Markdown {
                let (raws, was_cancelled) = scan_markdown_headings(&full_text, cancelled);
                if was_cancelled {
                    let mut t = OutlineTree::empty(rev, OutlineConfidence::None);
                    t.cancelled = true;
                    return t;
                }
                if raws.is_empty() {
                    return OutlineTree::empty(rev, OutlineConfidence::None);
                }
                return build_tree(
                    rev,
                    OutlineFormat::Markdown,
                    OutlineConfidence::High,
                    raws,
                    total_bytes,
                );
            }

            // PlainText / unknown extension: conservative content-based detection.
            // 1. Check if content clearly looks like source code / config / logs -> reject.
            if looks_like_code_or_log(&full_text) {
                return OutlineTree::empty(rev, OutlineConfidence::None);
            }
            // 2. Try Markdown headings if at least 2 headings exist (or 1 heading with non-empty text & Markdown feel).
            let (md_raws, md_cancelled) = scan_markdown_headings(&full_text, cancelled);
            if md_cancelled {
                let mut t = OutlineTree::empty(rev, OutlineConfidence::None);
                t.cancelled = true;
                return t;
            }
            if is_confident_structure(&md_raws) {
                return build_tree(
                    rev,
                    OutlineFormat::Markdown,
                    OutlineConfidence::High,
                    md_raws,
                    total_bytes,
                );
            }
            // 3. Try conservative plain-text hierarchy (dot / symbol / numbered).
            let (pt_fmt, pt_raws, pt_cancelled) =
                scan_plaintext_headings(&full_text, false, cancelled);
            if pt_cancelled {
                let mut t = OutlineTree::empty(rev, OutlineConfidence::None);
                t.cancelled = true;
                return t;
            }
            if is_confident_structure(&pt_raws) {
                return build_tree(rev, pt_fmt, OutlineConfidence::High, pt_raws, total_bytes);
            }
            OutlineTree::empty(rev, OutlineConfidence::None)
        }
        OutlineParseMode::Disabled => OutlineTree::empty(rev, OutlineConfidence::Disabled),
    }
}

/// Convenience wrapper without cancellation.
pub fn parse_outline(
    snapshot: &Snapshot,
    file_type: FileType,
    mode: OutlineParseMode,
) -> OutlineTree {
    parse_outline_with_control(snapshot, file_type, mode, None)
}

fn is_cancelled(flag: Option<&AtomicBool>) -> bool {
    flag.is_some_and(|f| f.load(Ordering::Acquire))
}

fn is_confident_structure(raws: &[RawHeading]) -> bool {
    if raws.len() < 2 {
        return false;
    }
    let has_multi_level = raws.iter().any(|h| h.level != raws[0].level);
    // Either 2+ distinct hierarchy levels or 2+ consistent repeated headings.
    has_multi_level || raws.len() >= 2
}

/// Conservative heuristic to avoid misclassifying source code, INI/TOML configs, or timestamped logs.
fn looks_like_code_or_log(text: &str) -> bool {
    let mut non_empty = 0usize;
    let mut code_or_log_lines = 0usize;
    for line in text.lines().take(64) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        non_empty += 1;
        if trimmed.starts_with("#!")
            || trimmed.starts_with("#include")
            || trimmed.starts_with("#define")
            || trimmed.starts_with("#pragma")
            || trimmed.starts_with("fn ")
            || trimmed.starts_with("pub fn ")
            || trimmed.starts_with("def ")
            || trimmed.starts_with("class ")
            || trimmed.starts_with("import ")
            || trimmed.starts_with("use ")
            || trimmed.starts_with("const ")
            || trimmed.starts_with("let ")
            || trimmed.starts_with("function ")
            || trimmed.starts_with('{')
            || trimmed.starts_with('[') && trimmed.ends_with(']') && !trimmed.contains(' ')
            || is_log_timestamp_prefix(trimmed)
        {
            code_or_log_lines += 1;
        }
    }
    non_empty >= 3 && code_or_log_lines * 3 >= non_empty
}

fn is_log_timestamp_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    // Matches `2026-11-29` or `[2026-`
    (b.len() >= 10
        && b[0..4].iter().all(|c| c.is_ascii_digit())
        && b[4] == b'-'
        && b[5..7].iter().all(|c| c.is_ascii_digit())
        && b[7] == b'-')
        || (b.len() >= 11
            && b[0] == b'['
            && b[1..5].iter().all(|c| c.is_ascii_digit())
            && b[5] == b'-')
}

struct LineIter<'a> {
    text: &'a str,
    pos: usize,
    line_idx: usize,
}

impl<'a> LineIter<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            pos: 0,
            line_idx: 0,
        }
    }
}

struct LineSlice<'a> {
    line_idx: usize,
    content_start: usize,
    content_end: usize,
    eol_end: usize,
    content: &'a str,
}

impl<'a> Iterator for LineIter<'a> {
    type Item = LineSlice<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let bytes = self.text.as_bytes();
        if self.pos >= bytes.len() {
            return None;
        }
        let start = self.pos;
        while self.pos < bytes.len() && bytes[self.pos] != b'\n' && bytes[self.pos] != b'\r' {
            self.pos += 1;
        }
        let content_end = self.pos;
        if self.pos < bytes.len() {
            if bytes[self.pos] == b'\r' {
                if self.pos + 1 < bytes.len() && bytes[self.pos + 1] == b'\n' {
                    self.pos += 2;
                } else {
                    self.pos += 1;
                }
            } else {
                self.pos += 1;
            }
        }
        let eol_end = self.pos;
        let idx = self.line_idx;
        self.line_idx += 1;
        Some(LineSlice {
            line_idx: idx,
            content_start: start,
            content_end,
            eol_end,
            content: &self.text[start..content_end],
        })
    }
}

fn scan_markdown_headings(text: &str, cancelled: Option<&AtomicBool>) -> (Vec<RawHeading>, bool) {
    let mut raws = Vec::new();
    let mut in_fence: Option<(u8, usize)> = None;
    let mut in_frontmatter = false;

    for slice in LineIter::new(text) {
        if slice.line_idx & 0xFF == 0 && is_cancelled(cancelled) {
            return (Vec::new(), true);
        }
        let line = slice.content;

        // YAML frontmatter only at line 0
        if slice.line_idx == 0 && line.trim() == "---" {
            in_frontmatter = true;
            continue;
        }
        if in_frontmatter {
            if line.trim() == "---" || line.trim() == "..." {
                in_frontmatter = false;
            }
            continue;
        }

        // Fenced code blocks (``` or ~~~)
        let trimmed_start = line.trim_start();
        if let Some((fence_ch, fence_len)) = in_fence {
            let count = trimmed_start.bytes().take_while(|&b| b == fence_ch).count();
            if count >= fence_len && trimmed_start[count..].trim().is_empty() {
                in_fence = None;
            }
            continue;
        } else if trimmed_start.starts_with("```") || trimmed_start.starts_with("~~~") {
            let fence_ch = trimmed_start.as_bytes()[0];
            let fence_len = trimmed_start.bytes().take_while(|&b| b == fence_ch).count();
            in_fence = Some((fence_ch, fence_len));
            continue;
        }

        // Ignore blockquotes and indented code blocks (>= 4 spaces or leading tab)
        if line.starts_with('\t') || line.starts_with("    ") || trimmed_start.starts_with('>') {
            continue;
        }

        // ATX headings: 0..3 leading spaces, 1..6 '#', then space/tab (or end of line)
        let leading_spaces = line.bytes().take_while(|&b| b == b' ').count();
        if leading_spaces > 3 {
            continue;
        }
        let after_spaces = &line[leading_spaces..];
        let hashes = after_spaces.bytes().take_while(|&b| b == b'#').count();
        if hashes == 0 || hashes > MAX_OUTLINE_LEVEL as usize {
            continue;
        }
        let after_hashes = &after_spaces[hashes..];
        let sep_len = if after_hashes.starts_with(' ') || after_hashes.starts_with('\t') {
            1
        } else {
            continue;
        };
        let raw_title = &after_hashes[sep_len..];
        // Trim optional closing `#` sequence if preceded by space.
        // Allow empty titles (e.g. `# `) so newly added blank items and cleared titles
        // retain their node identity, hierarchy, and children (Nami2000-style editing).
        let trimmed_title = strip_closing_atx_hashes(raw_title);
        let title_start = slice.content_start + leading_spaces + hashes + sep_len;
        let title_end = title_start + trimmed_title.len();
        let marker = line[..leading_spaces + hashes + sep_len].to_owned();
        raws.push(RawHeading {
            level: hashes as u8,
            title: trimmed_title.to_owned(),
            marker,
            line: LineIndex(slice.line_idx),
            heading_range: BytePos(slice.content_start)..BytePos(slice.content_end),
            title_range: BytePos(title_start)..BytePos(title_end),
            line_end_with_eol: BytePos(slice.eol_end),
        });
    }

    (raws, false)
}

fn strip_closing_atx_hashes(s: &str) -> &str {
    let t = s.trim_end_matches([' ', '\t']);
    let without_hashes = t.trim_end_matches('#');
    if without_hashes.len() < t.len()
        && (without_hashes.is_empty()
            || without_hashes.ends_with(' ')
            || without_hashes.ends_with('\t'))
    {
        without_hashes.trim_end_matches([' ', '\t'])
    } else {
        t
    }
}

/// Scans conservative plain-text outline patterns:
/// 1. Leading dot notation (`. Title`, `.. Sub`, `... Leaf` — Nami/VZ style)
/// 2. Explicit Japanese/Unicode outline symbols (`■ `, `◆ `, `● `, `▼ `, `○ `, `◇ `)
/// 3. Hierarchical dotted numbering (`1. Title`, `1.1. Sub`, `1.1.1. Leaf`)
fn scan_plaintext_headings(
    text: &str,
    manual: bool,
    cancelled: Option<&AtomicBool>,
) -> (OutlineFormat, Vec<RawHeading>, bool) {
    let mut dot_raws = Vec::new();
    let mut sym_raws = Vec::new();
    let mut num_raws = Vec::new();

    for slice in LineIter::new(text) {
        if slice.line_idx & 0xFF == 0 && is_cancelled(cancelled) {
            return (OutlineFormat::None, Vec::new(), true);
        }
        let line = slice.content;
        if line.is_empty() || line.starts_with(' ') || line.starts_with('\t') {
            continue;
        }

        // 1. Dot hierarchy: `. Title`, `.. Sub` (never `...` ellipsis without space)
        let dots = line.bytes().take_while(|&b| b == b'.').count();
        if (1..=MAX_OUTLINE_LEVEL as usize).contains(&dots) {
            let rest = &line[dots..];
            if rest.starts_with(' ') || rest.starts_with('\t') {
                let title = rest[1..].trim_end();
                if !title.is_empty() {
                    let t_start = slice.content_start + dots + 1;
                    dot_raws.push(RawHeading {
                        level: dots as u8,
                        title: title.to_owned(),
                        marker: line[..dots + 1].to_owned(),
                        line: LineIndex(slice.line_idx),
                        heading_range: BytePos(slice.content_start)..BytePos(slice.content_end),
                        title_range: BytePos(t_start)..BytePos(t_start + title.len()),
                        line_end_with_eol: BytePos(slice.eol_end),
                    });
                }
            }
        }

        // 2. Symbol hierarchy: ■(1), ◆(2), ●(3), ○(4), ◇(5), □(6)
        if let Some((lvl, marker_len)) = parse_symbol_heading_prefix(line) {
            let rest = &line[marker_len..];
            let title = rest.trim_end();
            if !title.is_empty() {
                let t_start = slice.content_start + marker_len;
                sym_raws.push(RawHeading {
                    level: lvl,
                    title: title.to_owned(),
                    marker: line[..marker_len].to_owned(),
                    line: LineIndex(slice.line_idx),
                    heading_range: BytePos(slice.content_start)..BytePos(slice.content_end),
                    title_range: BytePos(t_start)..BytePos(t_start + title.len()),
                    line_end_with_eol: BytePos(slice.eol_end),
                });
            }
        }

        // 3. Numbered hierarchy: `1. Title`, `1.2. Sub`, `1.2.3 Leaf` (require trailing space)
        if let Some((lvl, marker_len)) = parse_numbered_heading_prefix(line) {
            let rest = &line[marker_len..];
            let title = rest.trim_end();
            if !title.is_empty() {
                let t_start = slice.content_start + marker_len;
                num_raws.push(RawHeading {
                    level: lvl,
                    title: title.to_owned(),
                    marker: line[..marker_len].to_owned(),
                    line: LineIndex(slice.line_idx),
                    heading_range: BytePos(slice.content_start)..BytePos(slice.content_end),
                    title_range: BytePos(t_start)..BytePos(t_start + title.len()),
                    line_end_with_eol: BytePos(slice.eol_end),
                });
            }
        }
    }

    // Pick the strongest matching family. In Auto mode, numbered lists without multi-level
    // (e.g. plain `1. a\n2. b`) are rejected so ordinary numbered lists are not misclassified.
    let dot_ok = if manual {
        !dot_raws.is_empty()
    } else {
        dot_raws.len() >= 2
    };
    if dot_ok {
        return (OutlineFormat::PlainTextDot, dot_raws, false);
    }
    let sym_ok = if manual {
        !sym_raws.is_empty()
    } else {
        sym_raws.len() >= 2
    };
    if sym_ok {
        return (OutlineFormat::PlainTextSymbol, sym_raws, false);
    }
    let num_has_multi_level = num_raws.iter().any(|h| h.level >= 2);
    let num_ok = if manual {
        !num_raws.is_empty()
    } else {
        num_raws.len() >= 2 && num_has_multi_level
    };
    if num_ok {
        return (OutlineFormat::PlainTextNumbered, num_raws, false);
    }

    (OutlineFormat::None, Vec::new(), false)
}

fn parse_symbol_heading_prefix(line: &str) -> Option<(u8, usize)> {
    let ch = line.chars().next()?;
    let level = match ch {
        '■' => 1,
        '◆' => 2,
        '●' => 3,
        '○' => 4,
        '◇' => 5,
        '□' => 6,
        _ => return None,
    };
    let ch_len = ch.len_utf8();
    let rest = &line[ch_len..];
    if rest.starts_with(' ') || rest.starts_with('\t') {
        Some((level, ch_len + 1))
    } else if rest.starts_with('　') {
        Some((level, ch_len + '　'.len_utf8()))
    } else {
        Some((level, ch_len))
    }
}

fn parse_numbered_heading_prefix(line: &str) -> Option<(u8, usize)> {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut segments = 0u8;
    while i < bytes.len() && segments < MAX_OUTLINE_LEVEL {
        let d_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == d_start || i - d_start > 3 {
            return None;
        }
        segments += 1;
        if i < bytes.len() && bytes[i] == b'.' {
            i += 1;
            if i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
                return Some((segments, i + 1));
            }
            // Continue for `1.2`
        } else if segments >= 2 && i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
            return Some((segments, i + 1));
        } else {
            return None;
        }
    }
    None
}

fn build_tree(
    revision: Revision,
    format: OutlineFormat,
    confidence: OutlineConfidence,
    raws: Vec<RawHeading>,
    total_bytes: usize,
) -> OutlineTree {
    if raws.is_empty() {
        return OutlineTree::empty(revision, confidence);
    }

    let n = raws.len();
    let mut nodes: Vec<OutlineNode> = Vec::with_capacity(n);
    let mut roots: Vec<usize> = Vec::new();
    // Stack of ancestor indices strictly ascending by level.
    let mut stack: Vec<usize> = Vec::new();
    // Track (parent_id, normalized_title) -> occurrence count for stable OutlineNodeId.
    let mut sibling_counts: HashMap<(u64, String), usize> = HashMap::new();
    // Track slug uniqueness.
    let mut slug_counts: HashMap<String, usize> = HashMap::new();

    for (idx, raw) in raws.iter().enumerate() {
        while let Some(&top) = stack.last() {
            if nodes[top].level >= raw.level {
                stack.pop();
            } else {
                break;
            }
        }
        let parent = stack.last().copied();
        let parent_id_val = parent.map_or(0u64, |p| nodes[p].id.0);
        let norm_title = raw.title.trim().to_lowercase();
        let occ_entry = sibling_counts
            .entry((parent_id_val, norm_title.clone()))
            .or_insert(0);
        let occ = *occ_entry;
        *occ_entry += 1;

        let id = compute_stable_node_id(parent_id_val, &norm_title, occ);
        let base_slug = slugify(&raw.title);
        let slug_occ = slug_counts.entry(base_slug.clone()).or_insert(0);
        *slug_occ += 1;
        let (slug, slug_collided) = if *slug_occ == 1 {
            (base_slug, false)
        } else {
            (format!("{base_slug}-{}", *slug_occ), true)
        };

        let next_heading_start = raws
            .get(idx + 1)
            .map_or(BytePos(total_bytes), |r| r.heading_range.start);
        let body_start = raw.line_end_with_eol.min(next_heading_start);

        let node = OutlineNode {
            id,
            index: idx,
            parent,
            children: Vec::new(),
            level: raw.level,
            title: raw.title.clone(),
            marker: raw.marker.clone(),
            line: raw.line,
            heading_range: raw.heading_range.clone(),
            title_range: raw.title_range.clone(),
            body_range: body_start..next_heading_start,
            subtree_range: raw.heading_range.start..BytePos(total_bytes),
            slug,
            slug_collided,
        };
        nodes.push(node);
        if let Some(p) = parent {
            nodes[p].children.push(idx);
        } else {
            roots.push(idx);
        }
        stack.push(idx);
    }

    // Compute exact subtree_range.end for each node (start of next node with level <= node.level, or EOF).
    let mut mono: Vec<usize> = Vec::new();
    for idx in 0..n {
        let cur_level = nodes[idx].level;
        let cur_start = nodes[idx].heading_range.start;
        while let Some(&prev) = mono.last() {
            if nodes[prev].level >= cur_level {
                nodes[prev].subtree_range.end = cur_start;
                mono.pop();
            } else {
                break;
            }
        }
        mono.push(idx);
    }

    // Also mark the first node of a collided slug as collided.
    for node in &mut nodes {
        if !node.slug_collided && slug_counts.get(&node.slug).copied().unwrap_or(0) > 1 {
            node.slug_collided = true;
        }
    }

    OutlineTree {
        revision,
        format,
        confidence,
        nodes,
        roots,
        cancelled: false,
    }
}

fn compute_stable_node_id(parent_id: u64, norm_title: &str, occ: usize) -> OutlineNodeId {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in parent_id.to_le_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x00000100000001b3);
    }
    for &b in norm_title.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x00000100000001b3);
    }
    for b in (occ as u64).to_le_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x00000100000001b3);
    }
    OutlineNodeId(if h == 0 { 1 } else { h })
}

fn slugify(title: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in title.trim().chars() {
        if ch.is_alphanumeric() || !ch.is_ascii() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_dash = false;
        } else if (ch.is_whitespace() || ch == '-' || ch == '_') && !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_end_matches('-');
    if trimmed.is_empty() {
        "section".to_owned()
    } else {
        trimmed.to_owned()
    }
}

// ---------------------------------------------------------------------------
// Heading formatting & level shifting
// ---------------------------------------------------------------------------

fn detect_preferred_eol(snapshot: &Snapshot) -> &'static str {
    let probe_len = snapshot.byte_len().min(4096);
    if probe_len == 0 {
        return "\n";
    }
    let Ok(sample) = snapshot.text(BytePos(0)..BytePos(probe_len)) else {
        return "\n";
    };
    if sample.contains("\r\n") {
        "\r\n"
    } else if sample.contains('\r') {
        "\r"
    } else {
        "\n"
    }
}

fn format_heading_line(format: OutlineFormat, level: u8, title: &str) -> String {
    let lvl = level.clamp(1, MAX_OUTLINE_LEVEL);
    match format {
        OutlineFormat::Markdown | OutlineFormat::None => {
            format!("{} {}", "#".repeat(lvl as usize), title)
        }
        OutlineFormat::PlainTextDot => {
            format!("{} {}", ".".repeat(lvl as usize), title)
        }
        OutlineFormat::PlainTextSymbol => {
            let sym = match lvl {
                1 => '■',
                2 => '◆',
                3 => '●',
                4 => '○',
                5 => '◇',
                _ => '□',
            };
            format!("{sym} {title}")
        }
        OutlineFormat::PlainTextNumbered => {
            let mut prefix = String::from("1");
            for _ in 1..lvl {
                prefix.push_str(".1");
            }
            format!("{prefix}. {title}")
        }
    }
}

/// Strictly shifts heading levels within a raw subtree text by `delta` without clamping.
/// Returns `Err(OutlineError::LevelOverflow)` or `Err(OutlineError::CannotPromote)` if any
/// heading in the subtree would move outside `1..=MAX_OUTLINE_LEVEL`.
fn shift_subtree_levels_strict(
    text: &str,
    format: OutlineFormat,
    delta: i16,
) -> Result<String, OutlineError> {
    if delta == 0 {
        return Ok(text.to_owned());
    }
    let mut out = String::with_capacity(text.len() + 32);
    let mut in_fence: Option<(u8, usize)> = None;

    for slice in LineIter::new(text) {
        let line = slice.content;
        let eol = &text[slice.content_end..slice.eol_end];

        if format == OutlineFormat::Markdown || format == OutlineFormat::None {
            let trimmed_start = line.trim_start();
            if let Some((fc, fl)) = in_fence {
                let c = trimmed_start.bytes().take_while(|&b| b == fc).count();
                if c >= fl && trimmed_start[c..].trim().is_empty() {
                    in_fence = None;
                }
                out.push_str(line);
                out.push_str(eol);
                continue;
            } else if trimmed_start.starts_with("```") || trimmed_start.starts_with("~~~") {
                let fc = trimmed_start.as_bytes()[0];
                let fl = trimmed_start.bytes().take_while(|&b| b == fc).count();
                in_fence = Some((fc, fl));
                out.push_str(line);
                out.push_str(eol);
                continue;
            }
            let leading = line.bytes().take_while(|&b| b == b' ').count();
            if leading <= 3 {
                let rest = &line[leading..];
                let hashes = rest.bytes().take_while(|&b| b == b'#').count();
                if (1..=MAX_OUTLINE_LEVEL as usize).contains(&hashes)
                    && (rest[hashes..].starts_with(' ') || rest[hashes..].starts_with('\t'))
                {
                    let shifted = hashes as i16 + delta;
                    if shifted < 1 {
                        return Err(OutlineError::CannotPromote);
                    }
                    if shifted > i16::from(MAX_OUTLINE_LEVEL) {
                        return Err(OutlineError::LevelOverflow);
                    }
                    let new_lvl = shifted as usize;
                    out.push_str(&line[..leading]);
                    for _ in 0..new_lvl {
                        out.push('#');
                    }
                    out.push_str(&rest[hashes..]);
                    out.push_str(eol);
                    continue;
                }
            }
        } else if format == OutlineFormat::PlainTextDot {
            let dots = line.bytes().take_while(|&b| b == b'.').count();
            if (1..=MAX_OUTLINE_LEVEL as usize).contains(&dots)
                && (line[dots..].starts_with(' ') || line[dots..].starts_with('\t'))
            {
                let shifted = dots as i16 + delta;
                if shifted < 1 {
                    return Err(OutlineError::CannotPromote);
                }
                if shifted > i16::from(MAX_OUTLINE_LEVEL) {
                    return Err(OutlineError::LevelOverflow);
                }
                for _ in 0..(shifted as usize) {
                    out.push('.');
                }
                out.push_str(&line[dots..]);
                out.push_str(eol);
                continue;
            }
        } else if format == OutlineFormat::PlainTextSymbol {
            if let Some((lvl, marker_len)) = parse_symbol_heading_prefix(line) {
                let shifted = i16::from(lvl) + delta;
                if shifted < 1 {
                    return Err(OutlineError::CannotPromote);
                }
                if shifted > i16::from(MAX_OUTLINE_LEVEL) {
                    return Err(OutlineError::LevelOverflow);
                }
                let title = &line[marker_len..];
                out.push_str(&format_heading_line(format, shifted as u8, title));
                out.push_str(eol);
                continue;
            }
        } else if format == OutlineFormat::PlainTextNumbered
            && let Some((lvl, marker_len)) = parse_numbered_heading_prefix(line)
        {
            let shifted = i16::from(lvl) + delta;
            if shifted < 1 {
                return Err(OutlineError::CannotPromote);
            }
            if shifted > i16::from(MAX_OUTLINE_LEVEL) {
                return Err(OutlineError::LevelOverflow);
            }
            let title = &line[marker_len..];
            out.push_str(&format_heading_line(format, shifted as u8, title));
            out.push_str(eol);
            continue;
        }

        out.push_str(line);
        out.push_str(eol);
    }
    Ok(out)
}

fn ensure_trailing_eol(text: &str, eol: &str) -> String {
    if text.ends_with('\n') || text.ends_with('\r') {
        text.to_owned()
    } else {
        format!("{text}{eol}")
    }
}

fn verify_revision(snapshot: &Snapshot, tree: &OutlineTree) -> Result<(), OutlineError> {
    if snapshot.revision() != tree.revision {
        return Err(OutlineError::StaleRevision);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Atomic edit planners (all return a single Transaction on the shared Document)
// ---------------------------------------------------------------------------

/// Adds a sibling node immediately after `target_idx`'s subtree (or a top-level node if `target_idx` is `None`).
pub fn plan_add_sibling(
    snapshot: &Snapshot,
    tree: &OutlineTree,
    target_idx: Option<usize>,
    title: &str,
) -> Result<PlannedOutlineEdit, OutlineError> {
    verify_revision(snapshot, tree)?;
    let clean_title = title.replace(['\r', '\n'], "").trim().to_owned();
    if clean_title.is_empty() {
        return Err(OutlineError::EmptyTitle);
    }
    let eol = detect_preferred_eol(snapshot);
    let fmt = if tree.format == OutlineFormat::None {
        OutlineFormat::Markdown
    } else {
        tree.format
    };

    let (insert_pos, level) = if let Some(idx) = target_idx {
        let node = tree.nodes.get(idx).ok_or(OutlineError::InvalidNode)?;
        (node.subtree_range.end, node.level)
    } else {
        (BytePos(snapshot.byte_len()), 1)
    };

    let needs_leading_eol = if insert_pos.0 > 0 {
        let prev = snapshot
            .text(BytePos(insert_pos.0.saturating_sub(1))..insert_pos)
            .unwrap_or_default();
        !prev.ends_with('\n') && !prev.ends_with('\r')
    } else {
        false
    };
    let heading = format_heading_line(fmt, level, &clean_title);
    let mut payload = String::new();
    if needs_leading_eol {
        payload.push_str(eol);
    }
    payload.push_str(&heading);
    payload.push_str(eol);

    let heading_byte = BytePos(insert_pos.0 + if needs_leading_eol { eol.len() } else { 0 });
    let caret = BytePos(insert_pos.0 + payload.len() - eol.len());
    Ok(PlannedOutlineEdit {
        transaction: Transaction {
            edits: vec![Edit {
                range: insert_pos..insert_pos,
                replacement: payload,
            }],
            selections: Some(vec![Selection::caret(caret)]),
        },
        affected_nodes: 1,
        target_line_hint: None,
        target_byte_hint: Some(heading_byte),
    })
}

/// Adds a child node at the end of `parent_idx`'s subtree.
/// Refuses with `OutlineError::LevelOverflow` if `parent` is already at `MAX_OUTLINE_LEVEL`.
pub fn plan_add_child(
    snapshot: &Snapshot,
    tree: &OutlineTree,
    parent_idx: usize,
    title: &str,
) -> Result<PlannedOutlineEdit, OutlineError> {
    verify_revision(snapshot, tree)?;
    let clean_title = title.replace(['\r', '\n'], "").trim().to_owned();
    if clean_title.is_empty() {
        return Err(OutlineError::EmptyTitle);
    }
    let parent = tree
        .nodes
        .get(parent_idx)
        .ok_or(OutlineError::InvalidNode)?;
    if parent.level >= MAX_OUTLINE_LEVEL {
        return Err(OutlineError::LevelOverflow);
    }
    let child_level = parent.level + 1;
    let eol = detect_preferred_eol(snapshot);
    let fmt = if tree.format == OutlineFormat::None {
        OutlineFormat::Markdown
    } else {
        tree.format
    };

    let insert_pos = parent.subtree_range.end;
    let needs_leading_eol = if insert_pos.0 > 0 {
        let prev = snapshot
            .text(BytePos(insert_pos.0.saturating_sub(1))..insert_pos)
            .unwrap_or_default();
        !prev.ends_with('\n') && !prev.ends_with('\r')
    } else {
        false
    };
    let heading = format_heading_line(fmt, child_level, &clean_title);
    let mut payload = String::new();
    if needs_leading_eol {
        payload.push_str(eol);
    }
    payload.push_str(&heading);
    payload.push_str(eol);

    let heading_byte = BytePos(insert_pos.0 + if needs_leading_eol { eol.len() } else { 0 });
    let caret = BytePos(insert_pos.0 + payload.len() - eol.len());
    Ok(PlannedOutlineEdit {
        transaction: Transaction {
            edits: vec![Edit {
                range: insert_pos..insert_pos,
                replacement: payload,
            }],
            selections: Some(vec![Selection::caret(caret)]),
        },
        affected_nodes: 1,
        target_line_hint: None,
        target_byte_hint: Some(heading_byte),
    })
}

/// Nami2000-style blank sibling insertion: inserts a new empty-title node at the same level
/// and places the caret right after its structural marker on line 0 so the user can type the
/// title directly and press Enter to begin the body.
///
/// If the document currently has only an implicit (marker-less) root node, promotes that root
/// to `# ` in the same atomic transaction so existing text is preserved and single-Undo works.
pub fn plan_add_blank_sibling(
    snapshot: &Snapshot,
    tree: &OutlineTree,
    target_idx: Option<usize>,
) -> Result<PlannedOutlineEdit, OutlineError> {
    verify_revision(snapshot, tree)?;
    let eol = detect_preferred_eol(snapshot);
    let is_implicit_root = tree.format == OutlineFormat::None
        && tree.nodes.len() == 1
        && tree.nodes[0].marker.is_empty();

    if is_implicit_root {
        if snapshot.byte_len() == 0 {
            let payload = format!("# {eol}");
            return Ok(PlannedOutlineEdit {
                transaction: Transaction {
                    edits: vec![Edit {
                        range: BytePos(0)..BytePos(0),
                        replacement: payload,
                    }],
                    selections: Some(vec![Selection::caret(BytePos(2))]),
                },
                affected_nodes: 1,
                target_line_hint: None,
                target_byte_hint: Some(BytePos(0)),
            });
        }
        let end = BytePos(snapshot.byte_len());
        let needs_leading_eol = !snapshot
            .text(BytePos(end.0.saturating_sub(1))..end)
            .unwrap_or_default()
            .ends_with(['\n', '\r']);
        let mut tail = String::new();
        if needs_leading_eol {
            tail.push_str(eol);
        }
        let heading_offset_in_tail = tail.len();
        tail.push_str("# ");
        tail.push_str(eol);
        // Edits in reverse document order or ascending non-overlapping order
        let new_heading_byte = BytePos(2 + end.0 + heading_offset_in_tail);
        let caret = BytePos(new_heading_byte.0 + 2);
        return Ok(PlannedOutlineEdit {
            transaction: Transaction {
                edits: vec![
                    Edit {
                        range: BytePos(0)..BytePos(0),
                        replacement: "# ".to_owned(),
                    },
                    Edit {
                        range: end..end,
                        replacement: tail,
                    },
                ],
                selections: Some(vec![Selection::caret(caret)]),
            },
            affected_nodes: 1,
            target_line_hint: None,
            target_byte_hint: Some(new_heading_byte),
        });
    }

    let fmt = if tree.format == OutlineFormat::None {
        OutlineFormat::Markdown
    } else {
        tree.format
    };
    let (insert_pos, level) = if let Some(idx) = target_idx {
        let node = tree.nodes.get(idx).ok_or(OutlineError::InvalidNode)?;
        (node.subtree_range.end, node.level)
    } else {
        (BytePos(snapshot.byte_len()), 1)
    };
    let needs_leading_eol = if insert_pos.0 > 0 {
        let prev = snapshot
            .text(BytePos(insert_pos.0.saturating_sub(1))..insert_pos)
            .unwrap_or_default();
        !prev.ends_with('\n') && !prev.ends_with('\r')
    } else {
        false
    };
    let heading = format_heading_line(fmt, level, "");
    let mut payload = String::new();
    if needs_leading_eol {
        payload.push_str(eol);
    }
    let heading_byte = BytePos(insert_pos.0 + payload.len());
    payload.push_str(&heading);
    let caret = BytePos(insert_pos.0 + payload.len());
    payload.push_str(eol);
    Ok(PlannedOutlineEdit {
        transaction: Transaction {
            edits: vec![Edit {
                range: insert_pos..insert_pos,
                replacement: payload,
            }],
            selections: Some(vec![Selection::caret(caret)]),
        },
        affected_nodes: 1,
        target_line_hint: None,
        target_byte_hint: Some(heading_byte),
    })
}

/// Nami2000-style blank child insertion: inserts a new empty-title child node under `parent_idx`
/// and places the caret right after its structural marker on line 0.
pub fn plan_add_blank_child(
    snapshot: &Snapshot,
    tree: &OutlineTree,
    parent_idx: usize,
) -> Result<PlannedOutlineEdit, OutlineError> {
    verify_revision(snapshot, tree)?;
    let parent = tree
        .nodes
        .get(parent_idx)
        .ok_or(OutlineError::InvalidNode)?;
    if parent.level >= MAX_OUTLINE_LEVEL {
        return Err(OutlineError::LevelOverflow);
    }
    let child_level = parent.level + 1;
    let eol = detect_preferred_eol(snapshot);
    let is_implicit_root = tree.format == OutlineFormat::None
        && tree.nodes.len() == 1
        && tree.nodes[0].marker.is_empty();

    if is_implicit_root {
        let end = BytePos(snapshot.byte_len());
        let needs_leading_eol = end.0 == 0
            || !snapshot
                .text(BytePos(end.0.saturating_sub(1))..end)
                .unwrap_or_default()
                .ends_with(['\n', '\r']);
        let mut tail = String::new();
        if needs_leading_eol {
            tail.push_str(eol);
        }
        let heading_offset_in_tail = tail.len();
        tail.push_str("## ");
        tail.push_str(eol);
        let new_heading_byte = BytePos(2 + end.0 + heading_offset_in_tail);
        let caret = BytePos(new_heading_byte.0 + 3);
        return Ok(PlannedOutlineEdit {
            transaction: Transaction {
                edits: vec![
                    Edit {
                        range: BytePos(0)..BytePos(0),
                        replacement: "# ".to_owned(),
                    },
                    Edit {
                        range: end..end,
                        replacement: tail,
                    },
                ],
                selections: Some(vec![Selection::caret(caret)]),
            },
            affected_nodes: 1,
            target_line_hint: None,
            target_byte_hint: Some(new_heading_byte),
        });
    }

    let fmt = if tree.format == OutlineFormat::None {
        OutlineFormat::Markdown
    } else {
        tree.format
    };
    let insert_pos = parent.subtree_range.end;
    let needs_leading_eol = if insert_pos.0 > 0 {
        let prev = snapshot
            .text(BytePos(insert_pos.0.saturating_sub(1))..insert_pos)
            .unwrap_or_default();
        !prev.ends_with('\n') && !prev.ends_with('\r')
    } else {
        false
    };
    let heading = format_heading_line(fmt, child_level, "");
    let mut payload = String::new();
    if needs_leading_eol {
        payload.push_str(eol);
    }
    let heading_byte = BytePos(insert_pos.0 + payload.len());
    payload.push_str(&heading);
    let caret = BytePos(insert_pos.0 + payload.len());
    payload.push_str(eol);
    Ok(PlannedOutlineEdit {
        transaction: Transaction {
            edits: vec![Edit {
                range: insert_pos..insert_pos,
                replacement: payload,
            }],
            selections: Some(vec![Selection::caret(caret)]),
        },
        affected_nodes: 1,
        target_line_hint: None,
        target_byte_hint: Some(heading_byte),
    })
}

/// Renames a node's title in-place without disturbing its leading marker, body, or children.
pub fn plan_rename_node(
    snapshot: &Snapshot,
    tree: &OutlineTree,
    node_idx: usize,
    new_title: &str,
) -> Result<PlannedOutlineEdit, OutlineError> {
    verify_revision(snapshot, tree)?;
    let clean = new_title.replace(['\r', '\n'], "").trim().to_owned();
    if clean.is_empty() {
        return Err(OutlineError::EmptyTitle);
    }
    let node = tree.nodes.get(node_idx).ok_or(OutlineError::InvalidNode)?;
    let caret = BytePos(node.title_range.start.0 + clean.len());
    Ok(PlannedOutlineEdit {
        transaction: Transaction {
            edits: vec![Edit {
                range: node.title_range.clone(),
                replacement: clean,
            }],
            selections: Some(vec![Selection::caret(caret)]),
        },
        affected_nodes: 1,
        target_line_hint: Some(node.line.0),
        target_byte_hint: Some(node.heading_range.start),
    })
}

/// Deletes a node and its entire subtree (descendants and bodies) in a single atomic transaction.
pub fn plan_delete_node(
    snapshot: &Snapshot,
    tree: &OutlineTree,
    node_idx: usize,
) -> Result<PlannedOutlineEdit, OutlineError> {
    verify_revision(snapshot, tree)?;
    let node = tree.nodes.get(node_idx).ok_or(OutlineError::InvalidNode)?;
    let affected = 1 + tree.descendant_count(node_idx);
    let caret = node.subtree_range.start;
    Ok(PlannedOutlineEdit {
        transaction: Transaction {
            edits: vec![Edit {
                range: node.subtree_range.clone(),
                replacement: String::new(),
            }],
            selections: Some(vec![Selection::caret(caret)]),
        },
        affected_nodes: affected,
        target_line_hint: Some(node.line.0),
        target_byte_hint: Some(caret),
    })
}

/// Duplicates a node and its subtree immediately after the original, leaving the original untouched.
pub fn plan_duplicate_node(
    snapshot: &Snapshot,
    tree: &OutlineTree,
    node_idx: usize,
) -> Result<PlannedOutlineEdit, OutlineError> {
    verify_revision(snapshot, tree)?;
    let node = tree.nodes.get(node_idx).ok_or(OutlineError::InvalidNode)?;
    let eol = detect_preferred_eol(snapshot);
    let raw = snapshot
        .text(node.subtree_range.clone())
        .map_err(|e| OutlineError::Internal(e.to_string()))?;
    let insert_pos = node.subtree_range.end;
    let needs_leading_eol = !raw.ends_with('\n') && !raw.ends_with('\r');
    let mut payload = String::new();
    if needs_leading_eol {
        payload.push_str(eol);
    }
    payload.push_str(&raw);
    let dup_start = BytePos(insert_pos.0 + if needs_leading_eol { eol.len() } else { 0 });
    let affected = 1 + tree.descendant_count(node_idx);
    Ok(PlannedOutlineEdit {
        transaction: Transaction {
            edits: vec![Edit {
                range: insert_pos..insert_pos,
                replacement: payload,
            }],
            selections: Some(vec![Selection::caret(dup_start)]),
        },
        affected_nodes: affected,
        target_line_hint: None,
        target_byte_hint: Some(dup_start),
    })
}

/// Extracts the exact raw subtree text for copy/cut operations.
pub fn extract_subtree_text(
    snapshot: &Snapshot,
    tree: &OutlineTree,
    node_idx: usize,
) -> Result<(String, u8), OutlineError> {
    verify_revision(snapshot, tree)?;
    let node = tree.nodes.get(node_idx).ok_or(OutlineError::InvalidNode)?;
    let raw = snapshot
        .text(node.subtree_range.clone())
        .map_err(|e| OutlineError::Internal(e.to_string()))?;
    Ok((raw, node.level))
}

/// Pastes a previously copied/cut subtree relative to `target_idx`, strictly verifying heading levels.
pub fn plan_paste_subtree(
    snapshot: &Snapshot,
    tree: &OutlineTree,
    target_idx: Option<usize>,
    as_child: bool,
    subtree_text: &str,
    source_root_level: u8,
) -> Result<PlannedOutlineEdit, OutlineError> {
    verify_revision(snapshot, tree)?;
    let eol = detect_preferred_eol(snapshot);
    let fmt = if tree.format == OutlineFormat::None {
        OutlineFormat::Markdown
    } else {
        tree.format
    };
    let (insert_pos, target_level) = if let Some(idx) = target_idx {
        let node = tree.nodes.get(idx).ok_or(OutlineError::InvalidNode)?;
        let lvl = if as_child {
            if node.level >= MAX_OUTLINE_LEVEL {
                return Err(OutlineError::LevelOverflow);
            }
            node.level + 1
        } else {
            node.level
        };
        (node.subtree_range.end, lvl)
    } else {
        (BytePos(snapshot.byte_len()), 1)
    };

    if !(1..=MAX_OUTLINE_LEVEL).contains(&source_root_level) {
        return Err(OutlineError::LevelOverflow);
    }
    let delta = i16::from(target_level) - i16::from(source_root_level);
    let shifted = shift_subtree_levels_strict(subtree_text, fmt, delta)?;
    let needs_leading_eol = if insert_pos.0 > 0 {
        let prev = snapshot
            .text(BytePos(insert_pos.0.saturating_sub(1))..insert_pos)
            .unwrap_or_default();
        !prev.ends_with('\n') && !prev.ends_with('\r')
    } else {
        false
    };
    let inserting_at_eof = insert_pos.0 == snapshot.byte_len();
    let mut payload = String::new();
    if needs_leading_eol {
        payload.push_str(eol);
    }
    if inserting_at_eof {
        payload.push_str(&shifted);
    } else {
        payload.push_str(&ensure_trailing_eol(&shifted, eol));
    }
    let paste_start = BytePos(insert_pos.0 + if needs_leading_eol { eol.len() } else { 0 });

    Ok(PlannedOutlineEdit {
        transaction: Transaction {
            edits: vec![Edit {
                range: insert_pos..insert_pos,
                replacement: payload,
            }],
            selections: Some(vec![Selection::caret(paste_start)]),
        },
        affected_nodes: 1,
        target_line_hint: None,
        target_byte_hint: Some(paste_start),
    })
}

/// Promotes a node and its entire subtree by decreasing heading levels by 1.
pub fn plan_promote_node(
    snapshot: &Snapshot,
    tree: &OutlineTree,
    node_idx: usize,
) -> Result<PlannedOutlineEdit, OutlineError> {
    verify_revision(snapshot, tree)?;
    let node = tree.nodes.get(node_idx).ok_or(OutlineError::InvalidNode)?;
    let (min_lvl, _) = tree
        .subtree_level_bounds(node_idx)
        .ok_or(OutlineError::InvalidNode)?;
    if min_lvl <= 1 {
        return Err(OutlineError::CannotPromote);
    }
    let raw = snapshot
        .text(node.subtree_range.clone())
        .map_err(|e| OutlineError::Internal(e.to_string()))?;
    let shifted = shift_subtree_levels_strict(&raw, tree.format, -1)?;
    let affected = 1 + tree.descendant_count(node_idx);
    Ok(PlannedOutlineEdit {
        transaction: Transaction {
            edits: vec![Edit {
                range: node.subtree_range.clone(),
                replacement: shifted,
            }],
            selections: Some(vec![Selection::caret(node.subtree_range.start)]),
        },
        affected_nodes: affected,
        target_line_hint: Some(node.line.0),
        target_byte_hint: Some(node.subtree_range.start),
    })
}

/// Demotes a node and its entire subtree by increasing heading levels by 1.
/// Refuses with `OutlineError::LevelOverflow` if any descendant would exceed `MAX_OUTLINE_LEVEL`.
pub fn plan_demote_node(
    snapshot: &Snapshot,
    tree: &OutlineTree,
    node_idx: usize,
) -> Result<PlannedOutlineEdit, OutlineError> {
    verify_revision(snapshot, tree)?;
    let node = tree.nodes.get(node_idx).ok_or(OutlineError::InvalidNode)?;
    let (_, max_lvl) = tree
        .subtree_level_bounds(node_idx)
        .ok_or(OutlineError::InvalidNode)?;
    if max_lvl >= MAX_OUTLINE_LEVEL {
        return Err(OutlineError::LevelOverflow);
    }
    let raw = snapshot
        .text(node.subtree_range.clone())
        .map_err(|e| OutlineError::Internal(e.to_string()))?;
    let shifted = shift_subtree_levels_strict(&raw, tree.format, 1)?;
    let affected = 1 + tree.descendant_count(node_idx);
    Ok(PlannedOutlineEdit {
        transaction: Transaction {
            edits: vec![Edit {
                range: node.subtree_range.clone(),
                replacement: shifted,
            }],
            selections: Some(vec![Selection::caret(node.subtree_range.start)]),
        },
        affected_nodes: affected,
        target_line_hint: Some(node.line.0),
        target_byte_hint: Some(node.subtree_range.start),
    })
}

/// Moves `src_idx` (and its entire subtree + bodies) to `target` in one atomic transaction.
/// Refuses cyclic moves and any move that would exceed `MAX_OUTLINE_LEVEL` for any descendant.
pub fn plan_move_node(
    snapshot: &Snapshot,
    tree: &OutlineTree,
    src_idx: usize,
    target: OutlineDropTarget,
) -> Result<PlannedOutlineEdit, OutlineError> {
    verify_revision(snapshot, tree)?;
    let src = tree.nodes.get(src_idx).ok_or(OutlineError::InvalidNode)?;
    let (_, delta) = tree.validate_move_target(src_idx, target)?;
    let eol = detect_preferred_eol(snapshot);

    let insert_pos = match target {
        OutlineDropTarget::Before(dst_idx) => tree.nodes[dst_idx].subtree_range.start,
        OutlineDropTarget::After(dst_idx) | OutlineDropTarget::IntoChild(dst_idx) => {
            tree.nodes[dst_idx].subtree_range.end
        }
        OutlineDropTarget::ToRootEnd => BytePos(snapshot.byte_len()),
    };

    let src_range = src.subtree_range.clone();
    let raw = snapshot
        .text(src_range.clone())
        .map_err(|e| OutlineError::Internal(e.to_string()))?;
    let shifted = shift_subtree_levels_strict(&raw, tree.format, delta)?;

    // Preserve original trailing newline semantics (NB-P5-02): only add a separator newline
    // when inserting into the middle of the document or after a line that lacks a newline.
    let (edits, target_byte) = if insert_pos == src_range.start || insert_pos == src_range.end {
        (
            vec![Edit {
                range: src_range.clone(),
                replacement: shifted,
            }],
            src_range.start,
        )
    } else if insert_pos < src_range.start {
        let moved_text = ensure_trailing_eol(&shifted, eol);
        (
            vec![
                Edit {
                    range: insert_pos..insert_pos,
                    replacement: moved_text,
                },
                Edit {
                    range: src_range,
                    replacement: String::new(),
                },
            ],
            insert_pos,
        )
    } else {
        let needs_leading_eol = if insert_pos.0 > 0 {
            let prev = snapshot
                .text(BytePos(insert_pos.0.saturating_sub(1))..insert_pos)
                .unwrap_or_default();
            !prev.ends_with('\n') && !prev.ends_with('\r')
        } else {
            false
        };
        let inserting_at_eof = insert_pos.0 == snapshot.byte_len();
        let body_part = if inserting_at_eof {
            shifted
        } else {
            ensure_trailing_eol(&shifted, eol)
        };
        let payload = if needs_leading_eol {
            format!("{eol}{body_part}")
        } else {
            body_part
        };
        let removed_len = src_range.end.0 - src_range.start.0;
        let new_start =
            BytePos(insert_pos.0 - removed_len + if needs_leading_eol { eol.len() } else { 0 });
        (
            vec![
                Edit {
                    range: src_range,
                    replacement: String::new(),
                },
                Edit {
                    range: insert_pos..insert_pos,
                    replacement: payload,
                },
            ],
            new_start,
        )
    };

    let affected = 1 + tree.descendant_count(src_idx);
    Ok(PlannedOutlineEdit {
        transaction: Transaction {
            edits,
            selections: Some(vec![Selection::caret(target_byte)]),
        },
        affected_nodes: affected,
        target_line_hint: None,
        target_byte_hint: Some(target_byte),
    })
}

/// Moves `node_idx` up before its previous sibling (within the same parent).
pub fn plan_move_up(
    snapshot: &Snapshot,
    tree: &OutlineTree,
    node_idx: usize,
) -> Result<PlannedOutlineEdit, OutlineError> {
    verify_revision(snapshot, tree)?;
    let node = tree.nodes.get(node_idx).ok_or(OutlineError::InvalidNode)?;
    let siblings = match node.parent {
        Some(p) => &tree.nodes[p].children,
        None => &tree.roots,
    };
    let pos = siblings
        .iter()
        .position(|&i| i == node_idx)
        .ok_or(OutlineError::InvalidNode)?;
    if pos == 0 {
        return Err(OutlineError::NoAdjacentSibling);
    }
    let prev_sibling = siblings[pos - 1];
    plan_move_node(
        snapshot,
        tree,
        node_idx,
        OutlineDropTarget::Before(prev_sibling),
    )
}

/// Moves `node_idx` down after its next sibling (within the same parent).
pub fn plan_move_down(
    snapshot: &Snapshot,
    tree: &OutlineTree,
    node_idx: usize,
) -> Result<PlannedOutlineEdit, OutlineError> {
    verify_revision(snapshot, tree)?;
    let node = tree.nodes.get(node_idx).ok_or(OutlineError::InvalidNode)?;
    let siblings = match node.parent {
        Some(p) => &tree.nodes[p].children,
        None => &tree.roots,
    };
    let pos = siblings
        .iter()
        .position(|&i| i == node_idx)
        .ok_or(OutlineError::InvalidNode)?;
    if pos + 1 >= siblings.len() {
        return Err(OutlineError::NoAdjacentSibling);
    }
    let next_sibling = siblings[pos + 1];
    plan_move_node(
        snapshot,
        tree,
        node_idx,
        OutlineDropTarget::After(next_sibling),
    )
}

// ---------------------------------------------------------------------------
// Search, Links, and Export
// ---------------------------------------------------------------------------

/// Searches outline node titles (case-insensitive or case-sensitive).
pub fn search_outline_titles(tree: &OutlineTree, query: &str, case_sensitive: bool) -> Vec<usize> {
    if query.is_empty() {
        return Vec::new();
    }
    if case_sensitive {
        tree.nodes
            .iter()
            .filter(|n| n.title.contains(query))
            .map(|n| n.index)
            .collect()
    } else {
        let q = query.to_lowercase();
        tree.nodes
            .iter()
            .filter(|n| n.title.to_lowercase().contains(&q))
            .map(|n| n.index)
            .collect()
    }
}

/// Builds a portable indirect link (`momiji-node://<doc_key>#<slug>@<id>`).
pub fn make_node_link(doc_key: &str, node: &OutlineNode) -> String {
    format!("momiji-node://{doc_key}#{}@{}", node.slug, node.id)
}

/// Resolves an indirect node link against one or more open document outline trees.
/// Reports anchor collisions (`Ambiguous`) or missing targets (`Broken`) explicitly.
pub fn resolve_node_link(documents: &[(String, &OutlineTree)], link: &str) -> LinkResolution {
    let trimmed = link.trim();
    let Some(rest) = trimmed.strip_prefix("momiji-node://") else {
        return LinkResolution::Broken {
            reason: "invalid link scheme (expected momiji-node://)".to_owned(),
        };
    };
    let (doc_part, anchor_part) = match rest.split_once('#') {
        Some((d, a)) => (d, a),
        None => {
            return LinkResolution::Broken {
                reason: "missing #anchor in node link".to_owned(),
            };
        }
    };
    let (slug_part, id_part) = match anchor_part.split_once('@') {
        Some((s, id)) => (s, u64::from_str_radix(id, 16).ok().map(OutlineNodeId)),
        None => (anchor_part, None),
    };

    // 1. Exact ID match inside target document (or across all documents if doc_part is empty).
    //    If multiple documents match when doc_part is empty, reject as Ambiguous rather than
    //    arbitrarily jumping to the first one (Phase 5-R2 §5.2).
    if let Some(target_id) = id_part {
        let mut id_matches = Vec::new();
        for (doc_key, tree) in documents {
            if !doc_part.is_empty() && doc_key != doc_part {
                continue;
            }
            if let Some(idx) = tree.find_by_id(target_id) {
                let node = &tree.nodes[idx];
                id_matches.push((doc_key.clone(), node));
            }
        }
        match id_matches.len() {
            1 => {
                let (doc_key, node) = id_matches.remove(0);
                return LinkResolution::Resolved {
                    doc_key,
                    node_id: node.id,
                    line: node.line,
                    byte_pos: node.heading_range.start,
                };
            }
            n if n > 1 => {
                return LinkResolution::Ambiguous {
                    candidates: id_matches
                        .into_iter()
                        .map(|(doc_key, node)| (doc_key, node.id, node.title.clone()))
                        .collect(),
                };
            }
            _ => {}
        }
    }

    // 2. Fallback to slug match; detect ambiguity if multiple nodes share the slug.
    let mut matches = Vec::new();
    for (doc_key, tree) in documents {
        if !doc_part.is_empty() && doc_key != doc_part {
            continue;
        }
        for node in &tree.nodes {
            if node.slug == slug_part {
                matches.push((doc_key.clone(), node));
            }
        }
    }
    match matches.len() {
        0 => LinkResolution::Broken {
            reason: format!("target anchor #{slug_part} not found"),
        },
        1 => {
            let (doc_key, node) = &matches[0];
            LinkResolution::Resolved {
                doc_key: doc_key.clone(),
                node_id: node.id,
                line: node.line,
                byte_pos: node.heading_range.start,
            }
        }
        _ => LinkResolution::Ambiguous {
            candidates: matches
                .into_iter()
                .map(|(k, n)| (k, n.id, n.title.clone()))
                .collect(),
        },
    }
}

/// Exports either the full outline or a selected subtree in the requested format.
pub fn export_outline(
    snapshot: &Snapshot,
    tree: &OutlineTree,
    root_idx: Option<usize>,
    format: OutlineExportFormat,
) -> Result<String, OutlineError> {
    verify_revision(snapshot, tree)?;
    match format {
        OutlineExportFormat::Markdown | OutlineExportFormat::PlainText => {
            let range = if let Some(idx) = root_idx {
                let node = tree.nodes.get(idx).ok_or(OutlineError::InvalidNode)?;
                node.subtree_range.clone()
            } else {
                BytePos(0)..BytePos(snapshot.byte_len())
            };
            let raw = snapshot
                .text(range)
                .map_err(|e| OutlineError::Internal(e.to_string()))?;
            if format == OutlineExportFormat::Markdown && tree.format != OutlineFormat::Markdown {
                // Convert headings to Markdown ATX headings while preserving bodies.
                let mut out = String::with_capacity(raw.len() + 64);
                for slice in LineIter::new(&raw) {
                    let line = slice.content;
                    let eol = &raw[slice.content_end..slice.eol_end];
                    if let Some(md) = convert_plaintext_heading_to_markdown(line, tree.format) {
                        out.push_str(&md);
                    } else {
                        out.push_str(line);
                    }
                    out.push_str(eol);
                }
                Ok(out)
            } else {
                Ok(raw)
            }
        }
        OutlineExportFormat::IndentedTitles => {
            let mut out = String::new();
            let indices: Vec<usize> = if let Some(idx) = root_idx {
                let _ = tree.nodes.get(idx).ok_or(OutlineError::InvalidNode)?;
                let mut v = Vec::new();
                collect_subtree_indices(tree, idx, &mut v);
                v
            } else {
                (0..tree.nodes.len()).collect()
            };
            let base_level = indices.first().map_or(1, |&i| tree.nodes[i].level);
            for idx in indices {
                let node = &tree.nodes[idx];
                let indent = node.level.saturating_sub(base_level) as usize;
                for _ in 0..indent {
                    out.push_str("  ");
                }
                out.push_str("- ");
                out.push_str(&node.title);
                out.push('\n');
            }
            Ok(out)
        }
    }
}

fn collect_subtree_indices(tree: &OutlineTree, idx: usize, out: &mut Vec<usize>) {
    out.push(idx);
    for &c in &tree.nodes[idx].children {
        collect_subtree_indices(tree, c, out);
    }
}

fn convert_plaintext_heading_to_markdown(line: &str, fmt: OutlineFormat) -> Option<String> {
    match fmt {
        OutlineFormat::PlainTextDot => {
            let dots = line.bytes().take_while(|&b| b == b'.').count();
            if (1..=MAX_OUTLINE_LEVEL as usize).contains(&dots)
                && (line[dots..].starts_with(' ') || line[dots..].starts_with('\t'))
            {
                return Some(format!(
                    "{} {}",
                    "#".repeat(dots),
                    line[dots + 1..].trim_end()
                ));
            }
            None
        }
        OutlineFormat::PlainTextSymbol => {
            let (lvl, mlen) = parse_symbol_heading_prefix(line)?;
            Some(format!(
                "{} {}",
                "#".repeat(lvl as usize),
                line[mlen..].trim_end()
            ))
        }
        OutlineFormat::PlainTextNumbered => {
            let (lvl, mlen) = parse_numbered_heading_prefix(line)?;
            Some(format!(
                "{} {}",
                "#".repeat(lvl as usize),
                line[mlen..].trim_end()
            ))
        }
        OutlineFormat::Markdown | OutlineFormat::None => None,
    }
}

// ---------------------------------------------------------------------------
// Verified node-link aliasing, tombstone tracking, and fail-closed resolution (B-R2-01)
// ---------------------------------------------------------------------------

const MAX_LINK_TRACKER_HISTORY: usize = 64;

/// Tracks verified title-rename ID aliases and deleted-node tombstones for a single document.
///
/// Safety invariants (B-R2-01):
/// - Aliases are ONLY recorded when `old_tree -> new_tree` is provably a single-node title edit
///   with identical node count and identical parent/child/level hierarchy (never from caret or
///   first-node fallback).
/// - Parent renames propagate exact 1-to-1 aliases for all affected descendants whose IDs depend
///   on their parent's ID.
/// - Deleted nodes invalidate any aliases pointing to them and enter `deleted_ids` so adding a
///   new node with the same title later can NEVER hijack an old link.
/// - Bounded per-revision snapshots ensure Undo/Redo restores exact alias and tombstone state.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct OutlineLinkTracker {
    pub aliases: HashMap<OutlineNodeId, OutlineNodeId>,
    pub deleted_ids: HashSet<OutlineNodeId>,
    history: BTreeMap<
        u64,
        (
            HashMap<OutlineNodeId, OutlineNodeId>,
            HashSet<OutlineNodeId>,
        ),
    >,
}

impl OutlineLinkTracker {
    pub fn record_verified_alias(&mut self, old_id: OutlineNodeId, new_id: OutlineNodeId) {
        if old_id == new_id {
            return;
        }
        // Prevent cycles: if `new_id` already resolves back to `old_id`, reject.
        if self.aliases.get(&new_id) == Some(&old_id) {
            return;
        }
        // Compress chains: any prior alias pointing to `old_id` now points directly to `new_id`.
        for target in self.aliases.values_mut() {
            if *target == old_id {
                *target = new_id;
            }
        }
        self.aliases.insert(old_id, new_id);
        // Remove self-entry if `new_id` happened to be a key (e.g. rename A -> B -> A).
        self.aliases.remove(&new_id);
        // Clean up any accidental self-mappings after chain compression.
        self.aliases.retain(|k, v| k != v);
        // If `new_id` is now a verified live rename destination, it is not deleted.
        self.deleted_ids.remove(&new_id);
    }

    /// Reconciles `old_tree -> new_tree` strictly:
    /// - Restores exact snapshot on Undo/Redo to a previously observed `Revision`.
    /// - Records verified aliases ONLY for provable 1-node title renames (+ their descendants).
    /// - Tombstones disappeared non-renamed nodes so deletions never alias to neighbors or
    ///   get hijacked by later nodes reusing the same title.
    pub fn reconcile_trees(&mut self, old_tree: &OutlineTree, new_tree: &OutlineTree) {
        if old_tree.revision == new_tree.revision {
            return;
        }
        if let Some((saved_aliases, saved_deleted)) = self
            .history
            .get(&new_tree.revision.content_state())
            .cloned()
        {
            self.aliases = saved_aliases;
            self.deleted_ids = saved_deleted;
            return;
        }
        self.save_history_snapshot(old_tree.revision);

        let verified_renames = detect_verified_title_rename(old_tree, new_tree);
        if !verified_renames.is_empty() {
            for (old_id, new_id) in verified_renames {
                self.record_verified_alias(old_id, new_id);
            }
        } else {
            // Not a verified single-node title rename (e.g. deletion, insertion, move, or
            // ambiguous multi-node edit): NEVER guess an alias. Tombstone any node IDs that
            // vanished so old links fail closed as Broken.
            let new_ids: HashSet<OutlineNodeId> = new_tree.nodes.iter().map(|n| n.id).collect();
            let mut vanished: HashSet<OutlineNodeId> = HashSet::new();
            for node in &old_tree.nodes {
                if !new_ids.contains(&node.id) {
                    vanished.insert(node.id);
                }
            }
            if !vanished.is_empty() {
                let mut invalidated_sources = Vec::new();
                for (&src, &dst) in &self.aliases {
                    if vanished.contains(&dst) {
                        invalidated_sources.push(src);
                    }
                }
                for src in invalidated_sources {
                    self.aliases.remove(&src);
                    self.deleted_ids.insert(src);
                }
                for v in vanished {
                    self.aliases.remove(&v);
                    self.deleted_ids.insert(v);
                }
            }
        }
        self.save_history_snapshot(new_tree.revision);
    }

    fn save_history_snapshot(&mut self, rev: Revision) {
        self.history.insert(
            rev.content_state(),
            (self.aliases.clone(), self.deleted_ids.clone()),
        );
        while self.history.len() > MAX_LINK_TRACKER_HISTORY {
            if let Some(oldest) = self.history.keys().next().copied() {
                self.history.remove(&oldest);
            } else {
                break;
            }
        }
    }

    pub fn to_meta_pairs(&self) -> (Vec<(String, String)>, Vec<String>) {
        let mut aliases: Vec<(String, String)> = self
            .aliases
            .iter()
            .filter(|(k, v)| k != v)
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        aliases.sort();
        let mut deleted: Vec<String> = self.deleted_ids.iter().map(ToString::to_string).collect();
        deleted.sort();
        (aliases, deleted)
    }

    /// Reconstructs a validated [`OutlineLinkTracker`] from persisted `.outline.toml` metadata,
    /// rejecting invalid hex IDs, self-loops, duplicates, or cycles (fail-closed).
    pub fn from_meta_pairs(
        raw_aliases: &[(String, String)],
        raw_deleted: &[String],
    ) -> Result<Self, OutlineError> {
        let mut aliases = HashMap::with_capacity(raw_aliases.len());
        for (old_s, new_s) in raw_aliases {
            let old_id = parse_hex_node_id(old_s)?;
            let new_id = parse_hex_node_id(new_s)?;
            if old_id == new_id {
                return Err(OutlineError::Internal("self-referential alias".into()));
            }
            if aliases.insert(old_id, new_id).is_some() {
                return Err(OutlineError::Internal("duplicate alias key".into()));
            }
        }
        // Reject cycles
        for &start in aliases.keys() {
            let mut seen = HashSet::new();
            let mut cur = start;
            while let Some(&next) = aliases.get(&cur) {
                if !seen.insert(cur) {
                    return Err(OutlineError::Internal("cyclic alias chain".into()));
                }
                cur = next;
            }
        }
        let mut deleted_ids = HashSet::with_capacity(raw_deleted.len());
        for s in raw_deleted {
            deleted_ids.insert(parse_hex_node_id(s)?);
        }
        Ok(Self {
            aliases,
            deleted_ids,
            history: BTreeMap::new(),
        })
    }
}

fn parse_hex_node_id(s: &str) -> Result<OutlineNodeId, OutlineError> {
    if s.len() != 16 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(OutlineError::Internal(format!("invalid node id hex: {s}")));
    }
    u64::from_str_radix(s, 16)
        .map(OutlineNodeId)
        .map_err(|_| OutlineError::Internal(format!("invalid node id hex: {s}")))
}

/// Strictly detects whether `old_tree -> new_tree` is a verified single-node title rename
/// (preserving node count and exact parent/child/level hierarchy across the entire tree).
/// Returns `(old_id, new_id)` pairs for the renamed node and all of its descendants whose
/// parent-dependent IDs changed. Returns an empty `Vec` for any deletion, insertion, move,
/// or ambiguous multi-node change (fail-closed).
pub fn detect_verified_title_rename(
    old_tree: &OutlineTree,
    new_tree: &OutlineTree,
) -> Vec<(OutlineNodeId, OutlineNodeId)> {
    if old_tree.nodes.is_empty() || old_tree.nodes.len() != new_tree.nodes.len() {
        return Vec::new();
    }
    if old_tree.roots != new_tree.roots {
        return Vec::new();
    }
    let mut changed_title_idx: Option<usize> = None;
    for i in 0..old_tree.nodes.len() {
        let a = &old_tree.nodes[i];
        let b = &new_tree.nodes[i];
        if a.level != b.level || a.parent != b.parent || a.children != b.children {
            return Vec::new();
        }
        if a.title != b.title {
            if changed_title_idx.is_some() {
                // More than one node changed title simultaneously -> ambiguous, fail closed.
                return Vec::new();
            }
            changed_title_idx = Some(i);
        }
    }
    let Some(root_changed) = changed_title_idx else {
        return Vec::new();
    };
    let mut pairs = Vec::new();
    let mut stack = vec![root_changed];
    while let Some(idx) = stack.pop() {
        let old_id = old_tree.nodes[idx].id;
        let new_id = new_tree.nodes[idx].id;
        if old_id != new_id {
            pairs.push((old_id, new_id));
        }
        stack.extend_from_slice(&old_tree.nodes[idx].children);
    }
    pairs
}

/// Resolves a `momiji-node://` link against open documents using verified [`OutlineLinkTracker`]s.
///
/// Priority & fail-closed rules (B-R2-01):
/// 1. When `@<id>` is present:
///    - If `tracker.aliases` maps `raw_id -> aliased_id`, resolve ONLY `aliased_id` (prevents
///      a new node reusing the old title from hijacking the link).
///    - Else if `tracker.deleted_ids` contains `raw_id`, refuse to match (prevents a new node
///      created after deletion with the same title/hash from hijacking the old link).
///    - Else match `raw_id` directly in `tree`.
///    - Never fall back to slug matching when `@<id>` was specified and failed (prevents wrong-node jumps).
/// 2. When `@<id>` is absent (legacy slug-only link), delegate to `resolve_node_link`.
pub fn resolve_node_link_with_trackers(
    documents: &[(String, &OutlineTree, &OutlineLinkTracker)],
    link: &str,
) -> LinkResolution {
    let trimmed = link.trim();
    let Some(rest) = trimmed.strip_prefix("momiji-node://") else {
        return LinkResolution::Broken {
            reason: "invalid link scheme (expected momiji-node://)".to_owned(),
        };
    };
    let Some((doc_part, anchor_part)) = rest.split_once('#') else {
        return LinkResolution::Broken {
            reason: "missing #anchor in node link".to_owned(),
        };
    };
    if let Some((_, id_hex)) = anchor_part.split_once('@') {
        let Some(raw_id) = u64::from_str_radix(id_hex, 16).ok().map(OutlineNodeId) else {
            return LinkResolution::Broken {
                reason: "invalid node id in link".to_owned(),
            };
        };
        let mut matches = Vec::new();
        for (doc_key, tree, tracker) in documents {
            if !doc_part.is_empty() && doc_key != doc_part {
                continue;
            }
            let target_id = if let Some(&aliased) = tracker.aliases.get(&raw_id) {
                Some(aliased)
            } else if tracker.deleted_ids.contains(&raw_id) {
                None
            } else {
                Some(raw_id)
            };
            if let Some(tid) = target_id
                && let Some(idx) = tree.find_by_id(tid)
            {
                let node = &tree.nodes[idx];
                matches.push((
                    doc_key.clone(),
                    node.id,
                    node.line,
                    node.heading_range.start,
                    node.title.clone(),
                ));
            }
        }
        return match matches.len() {
            1 => {
                let (doc_key, node_id, line, byte_pos, _) = matches.remove(0);
                LinkResolution::Resolved {
                    doc_key,
                    node_id,
                    line,
                    byte_pos,
                }
            }
            0 => LinkResolution::Broken {
                reason: "target node not found or was deleted".to_owned(),
            },
            _ => LinkResolution::Ambiguous {
                candidates: matches
                    .into_iter()
                    .map(|(dk, id, _, _, title)| (dk, id, title))
                    .collect(),
            },
        };
    }

    let plain_docs: Vec<(String, &OutlineTree)> =
        documents.iter().map(|(k, t, _)| (k.clone(), *t)).collect();
    resolve_node_link(&plain_docs, link)
}
