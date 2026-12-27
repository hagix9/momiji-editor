// SPDX-License-Identifier: Apache-2.0

//! Native Markdown parsing, source-range mapping, safety classification, and IR (Phase 6).
//!
//! Uses `pulldown-cmark = "=0.13.6"` (MIT) with `ENABLE_WIKILINKS` explicitly disabled
//! (Phase 0 advisories RUSTSEC-2026-0414 / RUSTSEC-2026-0433).
//!
//! Safety invariants:
//! - Parsing never mutates the underlying [`Snapshot`] / [`Document`].
//! - Raw HTML blocks and inline HTML are never executed or interpreted as active markup;
//!   they are preserved as escaped display text.
//! - Dangerous URL schemes (`javascript:`, `vbscript:`, `data:`, `file:`, `blob:`, etc.)
//!   are rejected fail-closed.
//! - Remote image URLs are blocked from automatic fetching; local images must resolve
//!   strictly within the allowed base directory without path traversal.
//! - `momiji-node://` links remain strictly distinct from Markdown links.
//! - Strict source-size, block-count, nesting, table, and code-block limits protect
//!   responsiveness on huge or adversarial inputs.

use std::ops::Range;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use crate::mermaid::{MermaidLimits, MermaidResult, parse_and_layout_mermaid};
use crate::syntax::{FileType, HighlightSpan, highlight_line};
use crate::{BytePos, Edit, Revision, Snapshot, Transaction};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MarkdownLimits {
    pub max_source_bytes: usize,
    pub max_blocks: usize,
    pub max_nesting_depth: usize,
    pub max_table_rows: usize,
    pub max_table_cols: usize,
    pub max_code_block_bytes: usize,
    pub mermaid: MermaidLimits,
}

impl Default for MarkdownLimits {
    fn default() -> Self {
        Self {
            max_source_bytes: 2 * 1024 * 1024,
            max_blocks: 4_000,
            max_nesting_depth: 32,
            max_table_rows: 500,
            max_table_cols: 64,
            max_code_block_bytes: 128 * 1024,
            mermaid: MermaidLimits::default(),
        }
    }
}

impl MarkdownLimits {
    /// Dedicated export limits (B-P6-05 §7.3), distinct from interactive preview limits.
    pub fn for_export() -> Self {
        Self {
            max_source_bytes: 8 * 1024 * 1024,
            max_blocks: 16_000,
            max_nesting_depth: 32,
            max_table_rows: 2_000,
            max_table_cols: 64,
            max_code_block_bytes: 512 * 1024,
            mermaid: MermaidLimits::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TableAlignment {
    None,
    Left,
    Center,
    Right,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LinkTarget {
    /// Phase 5 Momiji outline node link (`momiji-node://...`), kept distinct from Markdown links.
    MomijiNodeLink(String),
    /// In-document heading/footnote anchor (`#slug`).
    DocumentAnchor(String),
    /// External URL (`http://`, `https://`, `mailto:`); only opened on explicit user action.
    ExternalUrl(String),
    /// Local relative document path (must be validated against allowed root before open).
    LocalDocument(String),
    /// Unsafe or disallowed scheme rejected fail-closed.
    RejectedUnsafe { raw: String, reason: String },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ImageSource {
    /// Relative local path (resolved relative to document parent, traversal-checked).
    LocalRelative(String),
    /// Remote HTTP/HTTPS image blocked from silent auto-fetch.
    RemoteBlocked { url: String },
    /// Disallowed scheme (`data:`, `javascript:`, `file:`, etc.) or traversal.
    RejectedUnsafe { raw: String, reason: String },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InlineSpan {
    Text(String),
    Strong(Vec<InlineSpan>),
    Emphasis(Vec<InlineSpan>),
    Strikethrough(Vec<InlineSpan>),
    Code(String),
    Link {
        target: LinkTarget,
        title: String,
        children: Vec<InlineSpan>,
    },
    Image {
        source: ImageSource,
        alt: String,
        title: String,
    },
    FootnoteReference(String),
    SoftBreak,
    HardBreak,
    InlineHtmlEscaped(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct MarkdownListItem {
    pub task: Option<bool>,
    pub task_source_range: Option<Range<usize>>,
    pub inlines: Vec<InlineSpan>,
    pub sub_blocks: Vec<MarkdownBlock>,
    pub source_range: Range<usize>,
    pub start_line: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub enum MarkdownBlockKind {
    Heading {
        level: u8,
        slug: String,
        inlines: Vec<InlineSpan>,
        plain_text: String,
    },
    Paragraph {
        inlines: Vec<InlineSpan>,
    },
    BlockQuote {
        blocks: Vec<MarkdownBlock>,
    },
    List {
        ordered: bool,
        start: u64,
        items: Vec<MarkdownListItem>,
    },
    CodeBlock {
        language: Option<String>,
        code: String,
        highlighted_lines: Vec<Vec<HighlightSpan>>,
        truncated: bool,
        mermaid: Option<MermaidResult>,
    },
    Table {
        alignments: Vec<TableAlignment>,
        headers: Vec<Vec<InlineSpan>>,
        rows: Vec<Vec<Vec<InlineSpan>>>,
        truncated: bool,
    },
    ThematicBreak,
    RawHtmlEscaped {
        raw: String,
    },
    FootnoteDefinition {
        label: String,
        blocks: Vec<MarkdownBlock>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct MarkdownBlock {
    pub id: usize,
    pub source_range: Range<usize>,
    pub start_line: usize,
    pub end_line: usize,
    pub kind: MarkdownBlockKind,
    /// Phase 8-9-2 (R1-IA-01): a hash of the block's source bytes, taken while parsing (off the
    /// GUI thread), so that blocks of the same kind and length can be told apart when a new
    /// parse result is matched against the previous one. Not stable across builds: compare
    /// only within one run.
    pub source_hash: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MarkdownHeading {
    pub block_index: usize,
    pub level: u8,
    pub slug: String,
    pub title: String,
    pub source_range: Range<usize>,
    pub start_line: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MarkdownDocument {
    pub revision: Revision,
    pub blocks: Vec<MarkdownBlock>,
    pub headings: Vec<MarkdownHeading>,
    pub truncated: bool,
    pub cancelled: bool,
    pub warnings: Vec<String>,
    pub parsed_bytes: usize,
    pub total_bytes: usize,
}

impl MarkdownDocument {
    pub fn empty(revision: Revision) -> Self {
        Self {
            revision,
            blocks: Vec::new(),
            headings: Vec::new(),
            truncated: false,
            cancelled: false,
            warnings: Vec::new(),
            parsed_bytes: 0,
            total_bytes: 0,
        }
    }

    /// Maps a source byte offset to the nearest rendered top-level block index.
    pub fn block_index_for_byte(&self, byte_offset: usize) -> Option<usize> {
        if self.blocks.is_empty() {
            return None;
        }
        // Binary search by block source_range.start
        let pos = self
            .blocks
            .partition_point(|b| b.source_range.start <= byte_offset);
        if pos == 0 { Some(0) } else { Some(pos - 1) }
    }

    /// Maps a 0-based source line index to the nearest rendered top-level block index.
    pub fn block_index_for_line(&self, line: usize) -> Option<usize> {
        if self.blocks.is_empty() {
            return None;
        }
        let pos = self.blocks.partition_point(|b| b.start_line <= line);
        if pos == 0 { Some(0) } else { Some(pos - 1) }
    }

    /// Maps a rendered block index back to its original source byte range.
    pub fn source_range_for_block(&self, block_idx: usize) -> Option<Range<usize>> {
        self.blocks.get(block_idx).map(|b| b.source_range.clone())
    }

    /// Finds a heading matching an in-document `#anchor` (case-insensitive / slugified).
    pub fn heading_for_anchor(&self, anchor: &str) -> Option<&MarkdownHeading> {
        let norm = anchor.trim().trim_start_matches('#').to_lowercase();
        if norm.is_empty() {
            return None;
        }
        let slug = slugify_heading(&norm);
        self.headings
            .iter()
            .find(|h| h.slug.to_lowercase() == norm || h.slug == slug)
    }

    /// Extracts plain searchable text from all top-level blocks (for preview find).
    pub fn find_blocks_matching(&self, query: &str) -> Vec<usize> {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for (idx, block) in self.blocks.iter().enumerate() {
            let mut text = String::new();
            collect_block_plain_text(block, &mut text);
            if text.to_lowercase().contains(&q) {
                out.push(idx);
            }
        }
        out
    }

    /// Unified completeness check across the whole document AND every nested block
    /// (code blocks, tables, blockquotes, lists, footnotes) (B-P6-R1-03).
    /// Returns `Some(reason)` if ANY content was truncated by parse limits.
    pub fn has_any_truncation(&self) -> Option<String> {
        if self.truncated {
            return Some(
                self.warnings
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "文書全体の解析が安全上限に達しました".to_owned()),
            );
        }
        for block in &self.blocks {
            if let Some(reason) = block_truncation_reason(block) {
                return Some(reason);
            }
        }
        None
    }
}

fn block_truncation_reason(block: &MarkdownBlock) -> Option<String> {
    match &block.kind {
        MarkdownBlockKind::CodeBlock {
            truncated: true, ..
        } => Some("コードブロックが安全上限を超過し一部省略されています".to_owned()),
        MarkdownBlockKind::Table {
            truncated: true, ..
        } => Some("表の行数または列数が安全上限を超過し一部省略されています".to_owned()),
        MarkdownBlockKind::BlockQuote { blocks }
        | MarkdownBlockKind::FootnoteDefinition { blocks, .. } => {
            blocks.iter().find_map(block_truncation_reason)
        }
        MarkdownBlockKind::List { items, .. } => items
            .iter()
            .find_map(|item| item.sub_blocks.iter().find_map(block_truncation_reason)),
        _ => None,
    }
}

/// Parses Markdown from a [`Snapshot`] with cooperative cancellation and safety limits.
pub fn parse_markdown_with_control(
    snapshot: &Snapshot,
    limits: MarkdownLimits,
    cancelled: Option<&AtomicBool>,
) -> MarkdownDocument {
    let revision = snapshot.revision();
    let total_bytes = snapshot.byte_len();
    if cancelled.is_some_and(|c| c.load(Ordering::Relaxed)) {
        let mut doc = MarkdownDocument::empty(revision);
        doc.cancelled = true;
        return doc;
    }
    if total_bytes == 0 {
        return MarkdownDocument::empty(revision);
    }

    let mut limit_bytes = total_bytes.min(limits.max_source_bytes);
    let truncated_source = total_bytes > limits.max_source_bytes;

    // Clamp `limit_bytes` to a valid UTF-8 scalar boundary in O(1), then copy chunks
    // cooperatively checking `cancelled` so a 64 MiB export stops immediately on cancel.
    while limit_bytes > 0 && snapshot.byte_to_scalar(BytePos(limit_bytes)).is_err() {
        limit_bytes -= 1;
    }
    let mut raw_full = String::with_capacity(limit_bytes);
    let mut copied = 0usize;
    for chunk in snapshot.chunks() {
        if cancelled.is_some_and(|c| c.load(Ordering::Relaxed)) {
            let mut doc = MarkdownDocument::empty(revision);
            doc.cancelled = true;
            return doc;
        }
        let remaining = limit_bytes.saturating_sub(copied);
        if remaining == 0 {
            break;
        }
        if chunk.len() <= remaining {
            raw_full.push_str(chunk);
            copied += chunk.len();
        } else {
            let mut take = remaining;
            while take > 0 && !chunk.is_char_boundary(take) {
                take -= 1;
            }
            raw_full.push_str(&chunk[..take]);
            copied += take;
            break;
        }
    }

    parse_markdown_str(
        revision,
        &raw_full,
        total_bytes,
        truncated_source || copied < total_bytes,
        limits,
        cancelled,
    )
}

/// Parses Markdown directly from a string slice (associated with `revision`).
pub fn parse_markdown_str(
    revision: Revision,
    source: &str,
    total_bytes: usize,
    mut truncated: bool,
    limits: MarkdownLimits,
    cancelled: Option<&AtomicBool>,
) -> MarkdownDocument {
    if cancelled.is_some_and(|c| c.load(Ordering::Relaxed)) {
        let mut doc = MarkdownDocument::empty(revision);
        doc.cancelled = true;
        return doc;
    }
    // Strip optional UTF-8 BOM from parsing view without losing byte offset alignment
    let (parse_src, base_offset) = if let Some(stripped) = source.strip_prefix('\u{feff}') {
        (stripped, 3usize)
    } else {
        (source, 0usize)
    };

    let line_starts = build_line_starts(source);
    let byte_to_line = |byte: usize| -> usize {
        let p = line_starts.partition_point(|&s| s <= byte);
        p.saturating_sub(1)
    };

    // Explicitly enable CommonMark + approved GFM extensions.
    // ENABLE_WIKILINKS is intentionally NOT set (RUSTSEC-2026-0414 / RUSTSEC-2026-0433).
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_FOOTNOTES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);
    opts.insert(Options::ENABLE_SMART_PUNCTUATION);

    let mut builder = IrBuilder {
        source,
        base_offset,
        limits,
        byte_to_line: &byte_to_line,
        blocks: Vec::new(),
        headings: Vec::new(),
        warnings: Vec::new(),
        next_block_id: 0,
        truncated,
        stack: Vec::new(),
        inline_stack: Vec::new(),
        in_html_block: false,
        html_buf: String::new(),
        html_range: 0..0,
    };

    if truncated {
        builder.warnings.push(format!(
            "大容量文書のため先頭 {} bytes までをプレビュー描画しています（元文書は変更されません）",
            limits.max_source_bytes
        ));
    }

    let parser = Parser::new_ext(parse_src, opts).into_offset_iter();
    for (idx, (event, rel_range)) in parser.enumerate() {
        if idx % 256 == 0
            && let Some(flag) = cancelled
            && flag.load(Ordering::Relaxed)
        {
            return MarkdownDocument {
                revision,
                blocks: Vec::new(),
                headings: Vec::new(),
                truncated: false,
                cancelled: true,
                warnings: Vec::new(),
                parsed_bytes: 0,
                total_bytes,
            };
        }
        if builder.blocks.len() >= limits.max_blocks {
            if !builder.truncated {
                builder.truncated = true;
                builder.warnings.push(format!(
                    "ブロック数が上限 ({}) に達したため以降のプレビュー描画を省略しました",
                    limits.max_blocks
                ));
            }
            break;
        }
        let range = (rel_range.start + base_offset)..(rel_range.end + base_offset);
        builder.handle_event(event, range);
    }

    truncated = builder.truncated;
    MarkdownDocument {
        revision,
        blocks: builder.blocks,
        headings: builder.headings,
        truncated,
        cancelled: false,
        warnings: builder.warnings,
        parsed_bytes: source.len(),
        total_bytes,
    }
}

fn slugify_heading(title: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in title.trim().chars() {
        if ch.is_alphanumeric() || (!ch.is_ascii() && !ch.is_whitespace() && !ch.is_control()) {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            last_dash = false;
        } else if (ch.is_whitespace() || ch == '-' || ch == '_') && !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "section".to_owned()
    } else {
        out
    }
}

fn build_line_starts(s: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            starts.push(i + 1);
            i += 1;
        } else if bytes[i] == b'\r' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                starts.push(i + 2);
                i += 2;
            } else {
                starts.push(i + 1);
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    starts
}

// ---------------------------------------------------------------------------
// Link & Image Safety Classification (§9)
// ---------------------------------------------------------------------------

/// Classifies a Markdown link destination fail-closed.
pub fn classify_link_url(raw: &str) -> LinkTarget {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return LinkTarget::RejectedUnsafe {
            raw: raw.to_owned(),
            reason: "空のリンク先です".to_owned(),
        };
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return LinkTarget::RejectedUnsafe {
            raw: raw.to_owned(),
            reason: "制御文字を含むリンク先を拒否しました".to_owned(),
        };
    }
    if trimmed.starts_with("momiji-node://") {
        return LinkTarget::MomijiNodeLink(trimmed.to_owned());
    }
    if let Some(anchor) = trimmed.strip_prefix('#') {
        return LinkTarget::DocumentAnchor(anchor.to_owned());
    }
    if let Some(scheme) = extract_url_scheme(trimmed) {
        let lower = scheme.to_ascii_lowercase();
        match lower.as_str() {
            "http" | "https" | "mailto" => LinkTarget::ExternalUrl(trimmed.to_owned()),
            _ => LinkTarget::RejectedUnsafe {
                raw: raw.to_owned(),
                reason: format!("危険または未許可の URL スキーム ({lower}:) を拒否しました"),
            },
        }
    } else if trimmed.starts_with("//") {
        LinkTarget::RejectedUnsafe {
            raw: raw.to_owned(),
            reason: "プロトコル相対 URL (//...) は安全のため拒否しました".to_owned(),
        }
    } else {
        LinkTarget::LocalDocument(trimmed.to_owned())
    }
}

/// Classifies a Markdown image source fail-closed.
pub fn classify_image_url(raw: &str) -> ImageSource {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control()) {
        return ImageSource::RejectedUnsafe {
            raw: raw.to_owned(),
            reason: "不正な画像パスです".to_owned(),
        };
    }
    if let Some(scheme) = extract_url_scheme(trimmed) {
        let lower = scheme.to_ascii_lowercase();
        if lower == "http" || lower == "https" {
            return ImageSource::RemoteBlocked {
                url: trimmed.to_owned(),
            };
        }
        return ImageSource::RejectedUnsafe {
            raw: raw.to_owned(),
            reason: format!("未許可の画像スキーム ({lower}:) を拒否しました"),
        };
    }
    if trimmed.starts_with("//") || trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return ImageSource::RejectedUnsafe {
            raw: raw.to_owned(),
            reason: "絶対パスまたはネットワークパスからの画像参照を拒否しました".to_owned(),
        };
    }
    ImageSource::LocalRelative(trimmed.to_owned())
}

fn extract_url_scheme(s: &str) -> Option<&str> {
    let colon = s.find(':')?;
    if colon == 0 {
        return None;
    }
    let candidate = &s[..colon];
    let mut chars = candidate.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    if chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
        Some(candidate)
    } else {
        None
    }
}

/// Resolves a relative local path (image or linked document) strictly within `allowed_root`
/// (typically the document's parent directory). Rejects `..` traversal, absolute paths,
/// symlinks escaping `allowed_root`, and non-existent targets.
pub fn resolve_safe_local_asset(
    allowed_root: &Path,
    relative_path: &str,
) -> Result<PathBuf, String> {
    let trimmed = relative_path.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err("不正な相対パスです".to_owned());
    }
    // Strip optional query / fragment for local file lookup
    let clean = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    let rel = Path::new(clean);
    if rel.is_absolute() {
        return Err("絶対パス参照は許可されていません".to_owned());
    }
    for comp in rel.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err("親ディレクトリへのパストラバーサルを拒否しました".to_owned());
            }
        }
    }
    let canon_root = std::fs::canonicalize(allowed_root)
        .map_err(|_| "基準ディレクトリを解決できません".to_owned())?;
    let joined = canon_root.join(rel);
    let canon_target = std::fs::canonicalize(&joined)
        .map_err(|_| format!("参照先ファイルが見つかりません: {clean}"))?;
    if !canon_target.starts_with(&canon_root) {
        return Err("許可ディレクトリ外へのシンボリックリンク参照を拒否しました".to_owned());
    }
    if !canon_target.is_file() {
        return Err("参照先が通常ファイルではありません".to_owned());
    }
    Ok(ordinary_path(canon_target))
}

/// `canonicalize` gives `\\?\C:\…` on Windows. The same file is meant by `C:\…`, the form that
/// recent files, folder comparisons and the system's own windows use.
fn ordinary_path(path: PathBuf) -> PathBuf {
    if !cfg!(windows) {
        return path;
    }
    let plain = path
        .to_str()
        .and_then(|p| p.strip_prefix(r"\\?\"))
        .filter(|p| p.as_bytes().get(1) == Some(&b':'))
        .map(PathBuf::from);
    match plain {
        Some(plain) if std::fs::canonicalize(&plain).is_ok_and(|p| p == path) => plain,
        _ => path,
    }
}

// ---------------------------------------------------------------------------
// Task Checkbox Toggle Transaction (§12)
// ---------------------------------------------------------------------------

/// Plans a single-transaction edit to toggle a GFM task list checkbox (`[ ]` <-> `[x]`).
/// Callers apply this through [`crate::Document::apply`], preserving Undo/Redo and read-only checks.
pub fn plan_toggle_task_checkbox(
    snapshot: &Snapshot,
    task_range: Range<usize>,
) -> Option<Transaction> {
    if task_range.start >= task_range.end || task_range.end > snapshot.byte_len() {
        return None;
    }
    let text = snapshot
        .text(BytePos(task_range.start)..BytePos(task_range.end))
        .ok()?;
    let replacement = match text.as_str() {
        "[ ]" => "[x]",
        "[x]" | "[X]" => "[ ]",
        _ => return None,
    };
    Some(Transaction {
        edits: vec![Edit {
            range: BytePos(task_range.start)..BytePos(task_range.end),
            replacement: replacement.to_owned(),
        }],
        selections: None,
    })
}

/// Maps a fenced code block language info string to an existing [`FileType`] for syntax highlighting.
pub fn language_to_file_type(lang: &str) -> FileType {
    let token = lang
        .split(|c: char| c.is_whitespace() || c == ',' || c == '{')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match token.as_str() {
        "rs" | "rust" => FileType::Rust,
        "py" | "python" | "py3" => FileType::Python,
        "md" | "markdown" | "gfm" => FileType::Markdown,
        "json" | "jsonc" | "jsonl" => FileType::Json,
        "sh" | "bash" | "zsh" | "shell" => FileType::Shell,
        "c" | "h" | "cpp" | "cxx" | "cc" | "hpp" | "objc" | "m" | "mm" | "js" | "jsx" | "ts"
        | "tsx" | "java" | "go" | "swift" => FileType::CStyle,
        _ => FileType::PlainText,
    }
}

pub fn collect_inlines_plain_text(inlines: &[InlineSpan], out: &mut String) {
    for span in inlines {
        match span {
            InlineSpan::Text(t) | InlineSpan::Code(t) | InlineSpan::InlineHtmlEscaped(t) => {
                out.push_str(t);
            }
            InlineSpan::Strong(c)
            | InlineSpan::Emphasis(c)
            | InlineSpan::Strikethrough(c)
            | InlineSpan::Link { children: c, .. } => {
                collect_inlines_plain_text(c, out);
            }
            InlineSpan::Image { alt, .. } => out.push_str(alt),
            InlineSpan::FootnoteReference(r) => {
                out.push('[');
                out.push('^');
                out.push_str(r);
                out.push(']');
            }
            InlineSpan::SoftBreak => out.push(' '),
            InlineSpan::HardBreak => out.push('\n'),
        }
    }
}

pub fn collect_block_plain_text(block: &MarkdownBlock, out: &mut String) {
    match &block.kind {
        MarkdownBlockKind::Heading { plain_text, .. } => {
            out.push_str(plain_text);
            out.push('\n');
        }
        MarkdownBlockKind::Paragraph { inlines } => {
            collect_inlines_plain_text(inlines, out);
            out.push('\n');
        }
        MarkdownBlockKind::BlockQuote { blocks }
        | MarkdownBlockKind::FootnoteDefinition { blocks, .. } => {
            for b in blocks {
                collect_block_plain_text(b, out);
            }
        }
        MarkdownBlockKind::List { items, .. } => {
            for item in items {
                collect_inlines_plain_text(&item.inlines, out);
                out.push('\n');
                for sb in &item.sub_blocks {
                    collect_block_plain_text(sb, out);
                }
            }
        }
        MarkdownBlockKind::CodeBlock { code, .. } => {
            out.push_str(code);
            out.push('\n');
        }
        MarkdownBlockKind::Table { headers, rows, .. } => {
            for h in headers {
                collect_inlines_plain_text(h, out);
                out.push(' ');
            }
            out.push('\n');
            for r in rows {
                for c in r {
                    collect_inlines_plain_text(c, out);
                    out.push(' ');
                }
                out.push('\n');
            }
        }
        MarkdownBlockKind::RawHtmlEscaped { raw } => {
            out.push_str(raw);
            out.push('\n');
        }
        MarkdownBlockKind::ThematicBreak => {}
    }
}

// ---------------------------------------------------------------------------
// Streaming pulldown-cmark -> IR Builder
// ---------------------------------------------------------------------------

enum BlockFrame {
    Heading {
        level: u8,
        range: Range<usize>,
        inlines: Vec<InlineSpan>,
    },
    Paragraph {
        range: Range<usize>,
        inlines: Vec<InlineSpan>,
    },
    BlockQuote {
        range: Range<usize>,
        blocks: Vec<MarkdownBlock>,
    },
    List {
        ordered: bool,
        start: u64,
        range: Range<usize>,
        items: Vec<MarkdownListItem>,
    },
    ListItem {
        range: Range<usize>,
        task: Option<bool>,
        task_source_range: Option<Range<usize>>,
        inlines: Vec<InlineSpan>,
        sub_blocks: Vec<MarkdownBlock>,
    },
    CodeBlock {
        language: Option<String>,
        range: Range<usize>,
        code: String,
        truncated: bool,
    },
    Table {
        alignments: Vec<TableAlignment>,
        range: Range<usize>,
        headers: Vec<Vec<InlineSpan>>,
        rows: Vec<Vec<Vec<InlineSpan>>>,
        in_head: bool,
        current_row: Vec<Vec<InlineSpan>>,
        current_cell: Vec<InlineSpan>,
        in_cell: bool,
        truncated: bool,
    },
    FootnoteDefinition {
        label: String,
        range: Range<usize>,
        blocks: Vec<MarkdownBlock>,
    },
}

enum InlineFrame {
    Strong(Vec<InlineSpan>),
    Emphasis(Vec<InlineSpan>),
    Strikethrough(Vec<InlineSpan>),
    Link {
        target: LinkTarget,
        title: String,
        children: Vec<InlineSpan>,
    },
    Image {
        source: ImageSource,
        title: String,
        alt: String,
    },
}

struct IrBuilder<'a, F: Fn(usize) -> usize> {
    source: &'a str,
    base_offset: usize,
    limits: MarkdownLimits,
    byte_to_line: &'a F,
    blocks: Vec<MarkdownBlock>,
    headings: Vec<MarkdownHeading>,
    warnings: Vec<String>,
    next_block_id: usize,
    truncated: bool,
    stack: Vec<BlockFrame>,
    inline_stack: Vec<InlineFrame>,
    in_html_block: bool,
    html_buf: String,
    html_range: Range<usize>,
}

impl<'a, F: Fn(usize) -> usize> IrBuilder<'a, F> {
    fn alloc_block(&mut self, range: Range<usize>, kind: MarkdownBlockKind) -> MarkdownBlock {
        let id = self.next_block_id;
        self.next_block_id += 1;
        let start_line = (self.byte_to_line)(range.start);
        let end_byte = range.end.saturating_sub(1).max(range.start);
        let end_line = (self.byte_to_line)(end_byte);
        let source_hash = {
            use std::hash::{Hash, Hasher};
            let mut h = std::hash::DefaultHasher::new();
            self.source
                .as_bytes()
                .get(range.clone())
                .unwrap_or(&[])
                .hash(&mut h);
            h.finish()
        };
        MarkdownBlock {
            id,
            source_range: range,
            start_line,
            end_line,
            kind,
            source_hash,
        }
    }

    fn push_completed_block(&mut self, block: MarkdownBlock) {
        if let Some(parent) = self.stack.last_mut() {
            match parent {
                BlockFrame::BlockQuote { blocks, .. }
                | BlockFrame::FootnoteDefinition { blocks, .. } => {
                    blocks.push(block);
                    return;
                }
                BlockFrame::ListItem {
                    inlines,
                    sub_blocks,
                    ..
                } => {
                    if inlines.is_empty()
                        && sub_blocks.is_empty()
                        && matches!(block.kind, MarkdownBlockKind::Paragraph { .. })
                    {
                        if let MarkdownBlockKind::Paragraph { inlines: p_inlines } = block.kind {
                            *inlines = p_inlines;
                        }
                        return;
                    }
                    sub_blocks.push(block);
                    return;
                }
                _ => {}
            }
        }
        if let MarkdownBlockKind::Heading {
            level,
            ref slug,
            ref plain_text,
            ..
        } = block.kind
        {
            self.headings.push(MarkdownHeading {
                block_index: self.blocks.len(),
                level,
                slug: slug.clone(),
                title: plain_text.clone(),
                source_range: block.source_range.clone(),
                start_line: block.start_line,
            });
        }
        self.blocks.push(block);
    }

    fn push_inline(&mut self, span: InlineSpan) {
        if let Some(top) = self.inline_stack.last_mut() {
            match top {
                InlineFrame::Strong(v)
                | InlineFrame::Emphasis(v)
                | InlineFrame::Strikethrough(v)
                | InlineFrame::Link { children: v, .. } => {
                    v.push(span);
                }
                InlineFrame::Image { alt, .. } => {
                    collect_inlines_plain_text(&[span], alt);
                }
            }
            return;
        }
        if let Some(frame) = self.stack.last_mut() {
            match frame {
                BlockFrame::Heading { inlines, .. }
                | BlockFrame::Paragraph { inlines, .. }
                | BlockFrame::ListItem { inlines, .. } => {
                    inlines.push(span);
                }
                BlockFrame::Table {
                    current_cell,
                    in_cell,
                    ..
                } if *in_cell => {
                    current_cell.push(span);
                }
                _ => {}
            }
        }
    }

    fn handle_event(&mut self, event: Event<'_>, range: Range<usize>) {
        let _ = self.base_offset;
        match event {
            Event::Start(tag) => self.handle_start(tag, range),
            Event::End(tag_end) => self.handle_end(tag_end),
            Event::Text(text) => {
                if self.in_html_block {
                    self.html_buf.push_str(&text);
                    return;
                }
                if let Some(BlockFrame::CodeBlock {
                    code, truncated, ..
                }) = self.stack.last_mut()
                {
                    if code.len() + text.len() <= self.limits.max_code_block_bytes {
                        code.push_str(&text);
                    } else if !*truncated {
                        let rem = self.limits.max_code_block_bytes.saturating_sub(code.len());
                        let mut cut = rem.min(text.len());
                        while cut > 0 && !text.is_char_boundary(cut) {
                            cut -= 1;
                        }
                        code.push_str(&text[..cut]);
                        *truncated = true;
                    }
                } else {
                    self.push_inline(InlineSpan::Text(text.into_string()));
                }
            }
            Event::Code(code) => {
                self.push_inline(InlineSpan::Code(code.into_string()));
            }
            Event::Html(html) => {
                if self.in_html_block {
                    self.html_buf.push_str(&html);
                } else {
                    let b = self.alloc_block(
                        range,
                        MarkdownBlockKind::RawHtmlEscaped {
                            raw: html.into_string(),
                        },
                    );
                    self.push_completed_block(b);
                }
            }
            Event::InlineHtml(html) => {
                self.push_inline(InlineSpan::InlineHtmlEscaped(html.into_string()));
            }
            Event::SoftBreak => self.push_inline(InlineSpan::SoftBreak),
            Event::HardBreak => self.push_inline(InlineSpan::HardBreak),
            Event::Rule => {
                let b = self.alloc_block(range, MarkdownBlockKind::ThematicBreak);
                self.push_completed_block(b);
            }
            Event::TaskListMarker(checked) => {
                for frame in self.stack.iter_mut().rev() {
                    if let BlockFrame::ListItem {
                        task,
                        task_source_range,
                        ..
                    } = frame
                    {
                        *task = Some(checked);
                        // Verify exact `[ ]` / `[x]` / `[X]` byte range in source
                        if range.end <= self.source.len()
                            && matches!(&self.source[range.clone()], "[ ]" | "[x]" | "[X]")
                        {
                            *task_source_range = Some(range);
                        }
                        break;
                    }
                }
            }
            Event::FootnoteReference(label) => {
                self.push_inline(InlineSpan::FootnoteReference(label.into_string()));
            }
            Event::InlineMath(m) | Event::DisplayMath(m) => {
                self.push_inline(InlineSpan::Code(m.into_string()));
            }
        }
    }

    fn handle_start(&mut self, tag: Tag<'_>, range: Range<usize>) {
        if self.stack.len() >= self.limits.max_nesting_depth {
            if !self.truncated {
                self.truncated = true;
                self.warnings.push(format!(
                    "ネスト深度が安全上限 ({}) を超過したため一部要素を省略しました",
                    self.limits.max_nesting_depth
                ));
            }
            return;
        }
        match tag {
            Tag::Heading { level, .. } => {
                let lvl = match level {
                    HeadingLevel::H1 => 1,
                    HeadingLevel::H2 => 2,
                    HeadingLevel::H3 => 3,
                    HeadingLevel::H4 => 4,
                    HeadingLevel::H5 => 5,
                    HeadingLevel::H6 => 6,
                };
                self.stack.push(BlockFrame::Heading {
                    level: lvl,
                    range,
                    inlines: Vec::new(),
                });
            }
            Tag::Paragraph => {
                self.stack.push(BlockFrame::Paragraph {
                    range,
                    inlines: Vec::new(),
                });
            }
            Tag::BlockQuote(_) => {
                self.stack.push(BlockFrame::BlockQuote {
                    range,
                    blocks: Vec::new(),
                });
            }
            Tag::CodeBlock(kind) => {
                let language = match kind {
                    CodeBlockKind::Fenced(info) => {
                        let t = info.trim();
                        if t.is_empty() {
                            None
                        } else {
                            Some(t.to_owned())
                        }
                    }
                    CodeBlockKind::Indented => None,
                };
                self.stack.push(BlockFrame::CodeBlock {
                    language,
                    range,
                    code: String::new(),
                    truncated: false,
                });
            }
            Tag::HtmlBlock => {
                self.in_html_block = true;
                self.html_buf.clear();
                self.html_range = range;
            }
            Tag::List(start_opt) => {
                self.stack.push(BlockFrame::List {
                    ordered: start_opt.is_some(),
                    start: start_opt.unwrap_or(1),
                    range,
                    items: Vec::new(),
                });
            }
            Tag::Item => {
                self.stack.push(BlockFrame::ListItem {
                    range,
                    task: None,
                    task_source_range: None,
                    inlines: Vec::new(),
                    sub_blocks: Vec::new(),
                });
            }
            Tag::Table(aligns) => {
                let alignments = aligns
                    .into_iter()
                    .take(self.limits.max_table_cols)
                    .map(|a| match a {
                        Alignment::None => TableAlignment::None,
                        Alignment::Left => TableAlignment::Left,
                        Alignment::Center => TableAlignment::Center,
                        Alignment::Right => TableAlignment::Right,
                    })
                    .collect();
                self.stack.push(BlockFrame::Table {
                    alignments,
                    range,
                    headers: Vec::new(),
                    rows: Vec::new(),
                    in_head: false,
                    current_row: Vec::new(),
                    current_cell: Vec::new(),
                    in_cell: false,
                    truncated: false,
                });
            }
            Tag::TableHead => {
                if let Some(BlockFrame::Table {
                    in_head,
                    current_row,
                    ..
                }) = self.stack.last_mut()
                {
                    *in_head = true;
                    current_row.clear();
                }
            }
            Tag::TableRow => {
                if let Some(BlockFrame::Table { current_row, .. }) = self.stack.last_mut() {
                    current_row.clear();
                }
            }
            Tag::TableCell => {
                if let Some(BlockFrame::Table {
                    current_cell,
                    in_cell,
                    ..
                }) = self.stack.last_mut()
                {
                    current_cell.clear();
                    *in_cell = true;
                }
            }
            Tag::FootnoteDefinition(label) => {
                self.stack.push(BlockFrame::FootnoteDefinition {
                    label: label.into_string(),
                    range,
                    blocks: Vec::new(),
                });
            }
            Tag::Emphasis => self.inline_stack.push(InlineFrame::Emphasis(Vec::new())),
            Tag::Strong => self.inline_stack.push(InlineFrame::Strong(Vec::new())),
            Tag::Strikethrough => self
                .inline_stack
                .push(InlineFrame::Strikethrough(Vec::new())),
            Tag::Link {
                dest_url, title, ..
            } => {
                self.inline_stack.push(InlineFrame::Link {
                    target: classify_link_url(&dest_url),
                    title: title.into_string(),
                    children: Vec::new(),
                });
            }
            Tag::Image {
                dest_url, title, ..
            } => {
                self.inline_stack.push(InlineFrame::Image {
                    source: classify_image_url(&dest_url),
                    title: title.into_string(),
                    alt: String::new(),
                });
            }
            _ => {}
        }
    }

    fn handle_end(&mut self, tag_end: TagEnd) {
        match tag_end {
            TagEnd::HtmlBlock => {
                if self.in_html_block {
                    self.in_html_block = false;
                    let raw = std::mem::take(&mut self.html_buf);
                    let range = self.html_range.clone();
                    let b = self.alloc_block(range, MarkdownBlockKind::RawHtmlEscaped { raw });
                    self.push_completed_block(b);
                }
            }
            TagEnd::Emphasis => {
                if let Some(InlineFrame::Emphasis(v)) = self.inline_stack.pop() {
                    self.push_inline(InlineSpan::Emphasis(v));
                }
            }
            TagEnd::Strong => {
                if let Some(InlineFrame::Strong(v)) = self.inline_stack.pop() {
                    self.push_inline(InlineSpan::Strong(v));
                }
            }
            TagEnd::Strikethrough => {
                if let Some(InlineFrame::Strikethrough(v)) = self.inline_stack.pop() {
                    self.push_inline(InlineSpan::Strikethrough(v));
                }
            }
            TagEnd::Link => {
                if let Some(InlineFrame::Link {
                    target,
                    title,
                    children,
                }) = self.inline_stack.pop()
                {
                    self.push_inline(InlineSpan::Link {
                        target,
                        title,
                        children,
                    });
                }
            }
            TagEnd::Image => {
                if let Some(InlineFrame::Image { source, title, alt }) = self.inline_stack.pop() {
                    self.push_inline(InlineSpan::Image { source, alt, title });
                }
            }
            TagEnd::TableCell => {
                if let Some(BlockFrame::Table {
                    current_row,
                    current_cell,
                    in_cell,
                    truncated,
                    ..
                }) = self.stack.last_mut()
                {
                    *in_cell = false;
                    if current_row.len() < self.limits.max_table_cols {
                        current_row.push(std::mem::take(current_cell));
                    } else {
                        *truncated = true;
                        current_cell.clear();
                    }
                }
            }
            TagEnd::TableHead => {
                if let Some(BlockFrame::Table {
                    headers,
                    in_head,
                    current_row,
                    ..
                }) = self.stack.last_mut()
                {
                    *in_head = false;
                    *headers = std::mem::take(current_row);
                }
            }
            TagEnd::TableRow => {
                if let Some(BlockFrame::Table {
                    rows,
                    in_head,
                    current_row,
                    truncated,
                    ..
                }) = self.stack.last_mut()
                {
                    let row = std::mem::take(current_row);
                    if !*in_head {
                        if rows.len() < self.limits.max_table_rows {
                            rows.push(row);
                        } else {
                            *truncated = true;
                        }
                    }
                }
            }
            TagEnd::Heading(_) => {
                if let Some(BlockFrame::Heading {
                    level,
                    range,
                    inlines,
                }) = self.stack.pop()
                {
                    let mut plain_text = String::new();
                    collect_inlines_plain_text(&inlines, &mut plain_text);
                    let slug = slugify_heading(&plain_text);
                    let b = self.alloc_block(
                        range,
                        MarkdownBlockKind::Heading {
                            level,
                            slug,
                            inlines,
                            plain_text,
                        },
                    );
                    self.push_completed_block(b);
                }
            }
            TagEnd::Paragraph => {
                if let Some(BlockFrame::Paragraph { range, inlines }) = self.stack.pop() {
                    let b = self.alloc_block(range, MarkdownBlockKind::Paragraph { inlines });
                    self.push_completed_block(b);
                }
            }
            TagEnd::BlockQuote(_) => {
                if let Some(BlockFrame::BlockQuote { range, blocks }) = self.stack.pop() {
                    let b = self.alloc_block(range, MarkdownBlockKind::BlockQuote { blocks });
                    self.push_completed_block(b);
                }
            }
            TagEnd::CodeBlock => {
                if let Some(BlockFrame::CodeBlock {
                    language,
                    range,
                    code,
                    truncated,
                }) = self.stack.pop()
                {
                    let is_mermaid = language
                        .as_deref()
                        .and_then(|l| l.split_whitespace().next())
                        .is_some_and(|t| t.eq_ignore_ascii_case("mermaid"));
                    let mermaid = if is_mermaid {
                        Some(parse_and_layout_mermaid(&code, self.limits.mermaid))
                    } else {
                        None
                    };
                    let ft = language
                        .as_deref()
                        .map(language_to_file_type)
                        .unwrap_or(FileType::PlainText);
                    let highlighted_lines = if ft == FileType::PlainText {
                        Vec::new()
                    } else {
                        code.lines()
                            .take(2_000)
                            .map(|line| highlight_line(ft, line, None))
                            .collect()
                    };
                    let b = self.alloc_block(
                        range,
                        MarkdownBlockKind::CodeBlock {
                            language,
                            code,
                            highlighted_lines,
                            truncated,
                            mermaid,
                        },
                    );
                    self.push_completed_block(b);
                }
            }
            TagEnd::Item => {
                if let Some(BlockFrame::ListItem {
                    range,
                    task,
                    task_source_range,
                    inlines,
                    sub_blocks,
                }) = self.stack.pop()
                {
                    let start_line = (self.byte_to_line)(range.start);
                    if let Some(BlockFrame::List { items, .. }) = self.stack.last_mut() {
                        items.push(MarkdownListItem {
                            task,
                            task_source_range,
                            inlines,
                            sub_blocks,
                            source_range: range,
                            start_line,
                        });
                    }
                }
            }
            TagEnd::List(_) => {
                if let Some(BlockFrame::List {
                    ordered,
                    start,
                    range,
                    items,
                }) = self.stack.pop()
                {
                    let b = self.alloc_block(
                        range,
                        MarkdownBlockKind::List {
                            ordered,
                            start,
                            items,
                        },
                    );
                    self.push_completed_block(b);
                }
            }
            TagEnd::Table => {
                if let Some(BlockFrame::Table {
                    alignments,
                    range,
                    headers,
                    rows,
                    truncated,
                    ..
                }) = self.stack.pop()
                {
                    let b = self.alloc_block(
                        range,
                        MarkdownBlockKind::Table {
                            alignments,
                            headers,
                            rows,
                            truncated,
                        },
                    );
                    self.push_completed_block(b);
                }
            }
            TagEnd::FootnoteDefinition => {
                if let Some(BlockFrame::FootnoteDefinition {
                    label,
                    range,
                    blocks,
                }) = self.stack.pop()
                {
                    let b = self.alloc_block(
                        range,
                        MarkdownBlockKind::FootnoteDefinition { label, blocks },
                    );
                    self.push_completed_block(b);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Document;

    #[test]
    fn parses_commonmark_gfm_and_safety_boundaries() {
        let md = "\
# 日本語見出し 🍁

**太字** *斜体* ~~打消~~ `code` [^fn1]

- [ ] 未完了タスク
- [x] 完了タスク

| 列A | 列B |
| :--- | ---: |
| 1 | 2 |

```rust
fn main() { println!(\"ok\"); }
```

```mermaid
flowchart TD
  A[開始] --> B[終了]
```

[危険](javascript:alert(1)) [外部](https://example.com) [ノード](momiji-node://a.md#x@0123456789abcdef) ![リモート](https://example.com/a.png) ![ローカル](images/pic.png)

<script>alert('xss')</script>

[^fn1]: 脚注本文
";
        let doc = Document::new(md);
        let snap = doc.snapshot();
        let parsed = parse_markdown_with_control(&snap, MarkdownLimits::default(), None);
        assert!(!parsed.cancelled);
        assert!(!parsed.truncated);
        assert_eq!(parsed.headings.len(), 1);
        assert_eq!(parsed.headings[0].title, "日本語見出し 🍁");
        assert!(parsed.blocks.iter().any(|b| matches!(
            b.kind,
            MarkdownBlockKind::RawHtmlEscaped { ref raw } if raw.contains("<script>")
        )));
        assert!(parsed.blocks.iter().any(|b| matches!(
            b.kind,
            MarkdownBlockKind::CodeBlock {
                mermaid: Some(MermaidResult::Rendered(_)),
                ..
            }
        )));
        // Verify task checkbox toggle transaction
        let task_range = parsed
            .blocks
            .iter()
            .find_map(|b| match &b.kind {
                MarkdownBlockKind::List { items, .. } => items[0].task_source_range.clone(),
                _ => None,
            })
            .expect("task checkbox range");
        let tx = plan_toggle_task_checkbox(&snap, task_range).expect("toggle tx");
        let mut doc2 = doc;
        doc2.apply(tx, snap.revision()).expect("apply toggle");
        assert!(
            doc2.snapshot()
                .text(BytePos(0)..BytePos(doc2.snapshot().byte_len()))
                .unwrap()
                .contains("- [x] 未完了タスク")
        );
    }

    #[test]
    fn a_linked_document_has_the_path_an_open_dialog_gives() {
        let dir = std::env::temp_dir().join(format!("momiji-link-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("other.md"), "x").unwrap();
        let found = resolve_safe_local_asset(&dir, "other.md");
        std::fs::remove_dir_all(&dir).unwrap();
        let found = found.unwrap();
        assert!(!found.to_str().unwrap().starts_with(r"\\?\"), "{found:?}");
        assert!(found.ends_with("other.md"));
    }

    #[test]
    fn url_and_image_safety_classifiers_fail_closed() {
        assert!(matches!(
            classify_link_url("javascript:alert(1)"),
            LinkTarget::RejectedUnsafe { .. }
        ));
        assert!(matches!(
            classify_link_url("data:text/html,<script>"),
            LinkTarget::RejectedUnsafe { .. }
        ));
        assert!(matches!(
            classify_link_url("file:///etc/passwd"),
            LinkTarget::RejectedUnsafe { .. }
        ));
        assert!(matches!(
            classify_link_url("momiji-node://a.md#h@0000000000000001"),
            LinkTarget::MomijiNodeLink(_)
        ));
        assert!(matches!(
            classify_link_url("#heading-1"),
            LinkTarget::DocumentAnchor(_)
        ));
        assert!(matches!(
            classify_image_url("https://example.com/a.png"),
            ImageSource::RemoteBlocked { .. }
        ));
        assert!(matches!(
            classify_image_url("data:image/png;base64,AAA"),
            ImageSource::RejectedUnsafe { .. }
        ));
        assert!(matches!(
            classify_image_url("/etc/passwd"),
            ImageSource::RejectedUnsafe { .. }
        ));
        assert!(matches!(
            classify_image_url("img/diagram.png"),
            ImageSource::LocalRelative(_)
        ));
    }
}
