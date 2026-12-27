// SPDX-License-Identifier: Apache-2.0

//! Phase 4-R1 supplementary Sakura-compatible core features (B-06):
//! - S15: Auto-indent newline by file type
//! - S22: Copy with line numbers, quoted copy, escaped colored HTML copy
//! - S38: Line diff computation (Phase 4 subset)
//! - S39 / S46: Read-only outline / function / heading list extraction (Phase 4 subset; editing is Phase 5)
//! - S47: Local word completion & keyword help
//! - S64: Safe URL / relative file reference validation

use std::collections::BTreeSet;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};

use crate::syntax::{FileType, TokenKind, highlight_line};
use crate::{BytePos, Edit, EditError, LineIndex, Selection, Snapshot, Transaction};

// ---------------------------------------------------------------------------
// S15: Auto-indent newline (type-aware)
// ---------------------------------------------------------------------------

/// Builds a transaction that inserts a newline at each caret and preserves the
/// current line's leading indentation, optionally adding one indent level after
/// language-specific block openers (`{`, `:` for Python).
pub fn auto_indent_newline_transaction(
    snapshot: &Snapshot,
    selections: &[Selection],
    newline: &str,
    tab_width: usize,
    insert_spaces: bool,
    file_type: FileType,
) -> Result<Transaction, EditError> {
    if selections.is_empty() {
        return Ok(Transaction {
            edits: Vec::new(),
            selections: None,
        });
    }
    let indent_unit = if insert_spaces {
        " ".repeat(tab_width.max(1))
    } else {
        "\t".to_owned()
    };

    let mut edits = Vec::with_capacity(selections.len());
    let mut new_selections = Vec::with_capacity(selections.len());
    let mut delta: isize = 0;

    for sel in selections {
        let range = sel.range();
        let line = snapshot.byte_to_line(range.start)?;
        let line_range = snapshot.line_range(line, false)?;
        let before_caret = snapshot.text(line_range.start..range.start)?;
        let leading: String = before_caret
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        let trimmed = before_caret.trim_end();
        let extra = match file_type {
            FileType::Python => trimmed.ends_with(':'),
            FileType::Rust | FileType::CStyle | FileType::Json => {
                trimmed.ends_with('{') || trimmed.ends_with('[')
            }
            FileType::Shell => trimmed.ends_with("then") || trimmed.ends_with("do"),
            FileType::PlainText | FileType::Markdown => false,
        };
        let mut replacement =
            String::with_capacity(newline.len() + leading.len() + indent_unit.len());
        replacement.push_str(newline);
        replacement.push_str(&leading);
        if extra {
            replacement.push_str(&indent_unit);
        }
        let new_pos = (range.start.0 as isize + delta + replacement.len() as isize) as usize;
        delta += replacement.len() as isize - (range.end.0 - range.start.0) as isize;
        edits.push(Edit { range, replacement });
        new_selections.push(Selection::caret(BytePos(new_pos)));
    }
    Ok(Transaction {
        edits,
        selections: Some(new_selections),
    })
}

// ---------------------------------------------------------------------------
// S22: Copy with line numbers, quoted copy, and escaped colored HTML copy
// ---------------------------------------------------------------------------

fn line_span_for_range(
    snapshot: &Snapshot,
    range: Option<Range<BytePos>>,
) -> Result<(usize, usize), EditError> {
    let total = snapshot.line_count();
    if let Some(r) = range
        && r.start < r.end
    {
        let start = snapshot.byte_to_line(r.start)?.0;
        let end = snapshot.byte_to_line(r.end)?.0;
        let end_start = snapshot.line_range(LineIndex(end), false)?.start;
        let excl = if r.end == end_start && end > start {
            end
        } else {
            (end + 1).min(total)
        };
        Ok((start, excl))
    } else {
        Ok((0, total))
    }
}

/// Formats lines with 1-based line numbers (`"   1: text\n"`).
pub fn format_copy_with_line_numbers(
    snapshot: &Snapshot,
    range: Option<Range<BytePos>>,
) -> Result<String, EditError> {
    let (start, excl) = line_span_for_range(snapshot, range)?;
    let width = excl.max(1).to_string().len().max(4);
    let mut out = String::new();
    for idx in start..excl {
        let lr = snapshot.line_range(LineIndex(idx), false)?;
        let fr = snapshot.line_range(LineIndex(idx), true)?;
        let text = snapshot.text(lr.clone())?;
        let eol = snapshot.text(lr.end..fr.end)?;
        out.push_str(&format!("{:>width$}: {text}{eol}", idx + 1));
    }
    Ok(out)
}

/// Formats lines prefixed with a quote marker (default `"> "`).
pub fn format_copy_quoted(
    snapshot: &Snapshot,
    range: Option<Range<BytePos>>,
    quote_prefix: &str,
) -> Result<String, EditError> {
    let (start, excl) = line_span_for_range(snapshot, range)?;
    let mut out = String::new();
    for idx in start..excl {
        let lr = snapshot.line_range(LineIndex(idx), false)?;
        let fr = snapshot.line_range(LineIndex(idx), true)?;
        let text = snapshot.text(lr.clone())?;
        let eol = snapshot.text(lr.end..fr.end)?;
        out.push_str(quote_prefix);
        out.push_str(&text);
        out.push_str(&eol);
    }
    Ok(out)
}

fn escape_html(text: &str, out: &mut String) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
}

fn token_html_color(kind: TokenKind) -> Option<&'static str> {
    match kind {
        TokenKind::Plain => None,
        TokenKind::Keyword => Some("#9b2c2c"),
        TokenKind::Type => Some("#2b6cb0"),
        TokenKind::String => Some("#2f855a"),
        TokenKind::Comment => Some("#718096"),
        TokenKind::Number => Some("#b7791f"),
        TokenKind::RegexHighlight => Some("#6b46c1"),
    }
}

/// Formats lines as safe, HTML-escaped syntax-colored `<pre><code>...</code></pre>`.
pub fn format_copy_colored_html(
    snapshot: &Snapshot,
    range: Option<Range<BytePos>>,
    file_type: FileType,
) -> Result<String, EditError> {
    let (start, excl) = line_span_for_range(snapshot, range)?;
    let mut out = String::from("<pre class=\"momiji-code\"><code>");
    for idx in start..excl {
        let lr = snapshot.line_range(LineIndex(idx), false)?;
        let text = snapshot.text(lr)?;
        let spans = highlight_line(file_type, &text, None);
        let mut cursor = 0usize;
        for span in spans {
            if span.range.start > cursor {
                escape_html(&text[cursor..span.range.start], &mut out);
            }
            if let Some(color) = token_html_color(span.kind) {
                out.push_str("<span style=\"color:");
                out.push_str(color);
                out.push_str("\">");
                escape_html(&text[span.range.clone()], &mut out);
                out.push_str("</span>");
            } else {
                escape_html(&text[span.range.clone()], &mut out);
            }
            cursor = span.range.end;
        }
        if cursor < text.len() {
            escape_html(&text[cursor..], &mut out);
        }
        if idx + 1 < excl {
            out.push('\n');
        }
    }
    out.push_str("</code></pre>");
    Ok(out)
}

// ---------------------------------------------------------------------------
// S38: Simple line diff (Phase 4 subset)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiffLineKind {
    Equal,
    Added,
    Removed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiffEntry {
    pub kind: DiffLineKind,
    pub left_line: Option<LineIndex>,
    pub right_line: Option<LineIndex>,
    pub text: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DiffSummary {
    pub entries: Vec<DiffEntry>,
    pub added: usize,
    pub removed: usize,
    pub truncated: bool,
}

/// Computes a bounded line-level diff between two snapshots (Phase 4 subset of S38).
/// Uses O(N*M) LCS for moderate inputs and gracefully truncates beyond `max_lines`
/// so huge files cannot freeze or exhaust memory.
pub fn compute_line_diff(left: &Snapshot, right: &Snapshot, max_lines: usize) -> DiffSummary {
    let cap = max_lines.min(2_000);
    let left_total = left.line_count();
    let right_total = right.line_count();
    let truncated = left_total > cap || right_total > cap;
    let n = left_total.min(cap);
    let m = right_total.min(cap);

    let left_lines: Vec<String> = (0..n)
        .map(|i| {
            left.line_range(LineIndex(i), false)
                .and_then(|r| left.text(r))
                .unwrap_or_default()
        })
        .collect();
    let right_lines: Vec<String> = (0..m)
        .map(|i| {
            right
                .line_range(LineIndex(i), false)
                .and_then(|r| right.text(r))
                .unwrap_or_default()
        })
        .collect();

    // Trim common prefix and suffix to keep DP table small.
    let mut prefix = 0usize;
    while prefix < n && prefix < m && left_lines[prefix] == right_lines[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix + prefix < n
        && suffix + prefix < m
        && left_lines[n - 1 - suffix] == right_lines[m - 1 - suffix]
    {
        suffix += 1;
    }

    let ln = n - prefix - suffix;
    let rm = m - prefix - suffix;
    let mut entries = Vec::new();
    let mut added = 0usize;
    let mut removed = 0usize;

    for (i, text) in left_lines.iter().enumerate().take(prefix) {
        entries.push(DiffEntry {
            kind: DiffLineKind::Equal,
            left_line: Some(LineIndex(i)),
            right_line: Some(LineIndex(i)),
            text: text.clone(),
        });
    }

    if ln > 0 || rm > 0 {
        let mut dp = vec![vec![0u32; rm + 1]; ln + 1];
        for i in (0..ln).rev() {
            for j in (0..rm).rev() {
                if left_lines[prefix + i] == right_lines[prefix + j] {
                    dp[i][j] = dp[i + 1][j + 1] + 1;
                } else {
                    dp[i][j] = dp[i + 1][j].max(dp[i][j + 1]);
                }
            }
        }
        let (mut i, mut j) = (0usize, 0usize);
        while i < ln && j < rm {
            if left_lines[prefix + i] == right_lines[prefix + j] {
                entries.push(DiffEntry {
                    kind: DiffLineKind::Equal,
                    left_line: Some(LineIndex(prefix + i)),
                    right_line: Some(LineIndex(prefix + j)),
                    text: left_lines[prefix + i].clone(),
                });
                i += 1;
                j += 1;
            } else if dp[i + 1][j] >= dp[i][j + 1] {
                removed += 1;
                entries.push(DiffEntry {
                    kind: DiffLineKind::Removed,
                    left_line: Some(LineIndex(prefix + i)),
                    right_line: None,
                    text: left_lines[prefix + i].clone(),
                });
                i += 1;
            } else {
                added += 1;
                entries.push(DiffEntry {
                    kind: DiffLineKind::Added,
                    left_line: None,
                    right_line: Some(LineIndex(prefix + j)),
                    text: right_lines[prefix + j].clone(),
                });
                j += 1;
            }
        }
        while i < ln {
            removed += 1;
            entries.push(DiffEntry {
                kind: DiffLineKind::Removed,
                left_line: Some(LineIndex(prefix + i)),
                right_line: None,
                text: left_lines[prefix + i].clone(),
            });
            i += 1;
        }
        while j < rm {
            added += 1;
            entries.push(DiffEntry {
                kind: DiffLineKind::Added,
                left_line: None,
                right_line: Some(LineIndex(prefix + j)),
                text: right_lines[prefix + j].clone(),
            });
            j += 1;
        }
    }

    for k in 0..suffix {
        let li = n - suffix + k;
        let ri = m - suffix + k;
        entries.push(DiffEntry {
            kind: DiffLineKind::Equal,
            left_line: Some(LineIndex(li)),
            right_line: Some(LineIndex(ri)),
            text: left_lines[li].clone(),
        });
    }

    DiffSummary {
        entries,
        added,
        removed,
        truncated,
    }
}

// ---------------------------------------------------------------------------
// S39 & S46: Read-only outline / function / heading list (Phase 4 subset)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OutlineItem {
    pub line: LineIndex,
    pub level: usize,
    pub kind: &'static str,
    pub title: String,
}

/// Extracts a read-only structural outline (functions, types, headings) for quick navigation.
/// Hierarchical outline editing is deferred to Phase 5 (`OUT-01`).
pub fn extract_outline(snapshot: &Snapshot, file_type: FileType) -> Vec<OutlineItem> {
    let mut items = Vec::new();
    let max_scan = snapshot.line_count().min(20_000);
    for idx in 0..max_scan {
        let Ok(lr) = snapshot.line_range(LineIndex(idx), false) else {
            continue;
        };
        if lr.end.0.saturating_sub(lr.start.0) > 1024 {
            continue;
        }
        let Ok(line) = snapshot.text(lr) else {
            continue;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = line.chars().take_while(|c| *c == ' ' || *c == '\t').count();
        match file_type {
            FileType::Markdown => {
                let hashes = trimmed.chars().take_while(|c| *c == '#').count();
                if (1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' ') {
                    items.push(OutlineItem {
                        line: LineIndex(idx),
                        level: hashes,
                        kind: "heading",
                        title: trimmed[hashes..].trim().to_owned(),
                    });
                }
            }
            FileType::Rust => {
                let s = trimmed
                    .strip_prefix("pub(crate) ")
                    .or_else(|| trimmed.strip_prefix("pub(super) "))
                    .or_else(|| trimmed.strip_prefix("pub "))
                    .unwrap_or(trimmed);
                let s = s.strip_prefix("async ").unwrap_or(s);
                for (kw, kind) in [
                    ("fn ", "fn"),
                    ("struct ", "struct"),
                    ("enum ", "enum"),
                    ("trait ", "trait"),
                    ("impl ", "impl"),
                    ("mod ", "mod"),
                ] {
                    if let Some(rest) = s.strip_prefix(kw) {
                        let title = rest
                            .split(['(', '{', ';', '<'])
                            .next()
                            .unwrap_or(rest)
                            .trim()
                            .to_owned();
                        items.push(OutlineItem {
                            line: LineIndex(idx),
                            level: 1 + indent / 4,
                            kind,
                            title,
                        });
                        break;
                    }
                }
            }
            FileType::Python => {
                let s = trimmed.strip_prefix("async ").unwrap_or(trimmed);
                if let Some(rest) = s.strip_prefix("def ") {
                    let title = rest.split('(').next().unwrap_or(rest).trim().to_owned();
                    items.push(OutlineItem {
                        line: LineIndex(idx),
                        level: 1 + indent / 4,
                        kind: "def",
                        title,
                    });
                } else if let Some(rest) = s.strip_prefix("class ") {
                    let title = rest
                        .split(['(', ':'])
                        .next()
                        .unwrap_or(rest)
                        .trim()
                        .to_owned();
                    items.push(OutlineItem {
                        line: LineIndex(idx),
                        level: 1 + indent / 4,
                        kind: "class",
                        title,
                    });
                }
            }
            FileType::CStyle => {
                for (kw, kind) in [
                    ("class ", "class"),
                    ("struct ", "struct"),
                    ("enum ", "enum"),
                    ("namespace ", "namespace"),
                ] {
                    if let Some(rest) = trimmed.strip_prefix(kw) {
                        let title = rest
                            .split(['{', ':', ';'])
                            .next()
                            .unwrap_or(rest)
                            .trim()
                            .to_owned();
                        items.push(OutlineItem {
                            line: LineIndex(idx),
                            level: 1 + indent / 4,
                            kind,
                            title,
                        });
                        break;
                    }
                }
            }
            FileType::Shell => {
                if let Some(rest) = trimmed.strip_prefix("function ") {
                    let title = rest
                        .split(['(', '{', ' '])
                        .next()
                        .unwrap_or(rest)
                        .trim()
                        .to_owned();
                    items.push(OutlineItem {
                        line: LineIndex(idx),
                        level: 1,
                        kind: "function",
                        title,
                    });
                } else if let Some(before) = trimmed.strip_suffix("() {") {
                    items.push(OutlineItem {
                        line: LineIndex(idx),
                        level: 1,
                        kind: "function",
                        title: before.trim().to_owned(),
                    });
                }
            }
            FileType::Json | FileType::PlainText => {
                if trimmed.starts_with('■')
                    || trimmed.starts_with('●')
                    || trimmed.starts_with("第")
                    || (trimmed.starts_with("##") && trimmed.len() > 2)
                {
                    items.push(OutlineItem {
                        line: LineIndex(idx),
                        level: 1,
                        kind: "section",
                        title: trimmed.to_owned(),
                    });
                }
            }
        }
    }
    items
}

// ---------------------------------------------------------------------------
// S47: Local input completion & keyword help
// ---------------------------------------------------------------------------

fn is_ident_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch >= '\u{00A0}'
}

fn builtin_keywords(file_type: FileType) -> &'static [&'static str] {
    match file_type {
        FileType::Rust => &[
            "fn", "let", "mut", "pub", "struct", "enum", "impl", "trait", "match", "async",
            "await", "return", "Result", "Option", "String", "Vec",
        ],
        FileType::Python => &[
            "def", "class", "import", "from", "return", "async", "await", "yield", "with", "try",
            "except", "finally", "None", "True", "False",
        ],
        FileType::CStyle => &[
            "int",
            "void",
            "const",
            "struct",
            "class",
            "return",
            "namespace",
            "template",
            "nullptr",
            "include",
        ],
        FileType::Shell => &[
            "if", "then", "else", "fi", "for", "do", "done", "while", "case", "esac", "function",
            "export", "local",
        ],
        FileType::Markdown | FileType::Json | FileType::PlainText => &[],
    }
}

/// Returns sorted completion candidates starting with the identifier prefix immediately
/// before `caret`, combining document vocabulary, language keywords, and `extra_dict`.
pub fn complete_prefix(
    snapshot: &Snapshot,
    caret: BytePos,
    file_type: FileType,
    extra_dict: &[String],
    max_candidates: usize,
) -> Result<(String, Vec<String>), EditError> {
    snapshot.validate_position(caret)?;
    let line = snapshot.byte_to_line(caret)?;
    let lr = snapshot.line_range(line, false)?;
    let before = snapshot.text(lr.start..caret)?;
    let prefix_start = before
        .char_indices()
        .rev()
        .take_while(|(_, c)| is_ident_char(*c))
        .last()
        .map_or(before.len(), |(i, _)| i);
    let prefix = before[prefix_start..].to_owned();
    if prefix.is_empty() {
        return Ok((prefix, Vec::new()));
    }

    let mut set = BTreeSet::new();
    for &kw in builtin_keywords(file_type) {
        if kw.starts_with(&prefix) && kw != prefix {
            set.insert(kw.to_owned());
        }
    }
    for word in extra_dict {
        if word.starts_with(&prefix) && word != &prefix {
            set.insert(word.clone());
        }
    }

    // Scan up to 1 MiB of document text for local vocabulary.
    let scan_end = BytePos(snapshot.byte_len().min(1024 * 1024));
    let mut end = scan_end.0;
    while end > 0 && snapshot.validate_position(BytePos(end)).is_err() {
        end -= 1;
    }
    if let Ok(text) = snapshot.text(BytePos(0)..BytePos(end)) {
        for token in text.split(|c: char| !is_ident_char(c)) {
            if token.len() > prefix.len() && token.starts_with(&prefix) {
                set.insert(token.to_owned());
                if set.len() >= max_candidates * 4 {
                    break;
                }
            }
        }
    }

    let candidates = set.into_iter().take(max_candidates).collect();
    Ok((prefix, candidates))
}

/// Offline keyword help lookup for S47 (zero network traffic, zero code execution).
pub fn keyword_help(word: &str, file_type: FileType) -> Option<&'static str> {
    match (file_type, word) {
        (FileType::Rust, "fn") => Some("Rust: 関数定義 / Function definition"),
        (FileType::Rust, "let") => Some("Rust: 変数束縛 / Variable binding"),
        (FileType::Rust, "mut") => Some("Rust: 可変束縛・可変参照 / Mutable binding or reference"),
        (FileType::Rust, "pub") => Some("Rust: 公開可視性指定 / Public visibility modifier"),
        (FileType::Rust, "struct") => Some("Rust: 構造体定義 / Struct type definition"),
        (FileType::Rust, "enum") => Some("Rust: 列挙型定義 / Enum type definition"),
        (FileType::Rust, "impl") => Some("Rust: メソッド・トレイト実装 / Implementation block"),
        (FileType::Rust, "trait") => Some("Rust: トレイト定義 / Trait interface definition"),
        (FileType::Rust, "match") => Some("Rust: パターンマッチ分岐 / Exhaustive pattern match"),
        (FileType::Rust, "Result") => {
            Some("Rust: 成功(Ok)または失敗(Err)を表す型 / Fallible result type")
        }
        (FileType::Rust, "Option") => {
            Some("Rust: 値の有無(Some/None)を表す型 / Optional value type")
        }
        (FileType::Python, "def") => Some("Python: 関数定義 / Function definition"),
        (FileType::Python, "class") => Some("Python: クラス定義 / Class definition"),
        (FileType::Python, "import") => Some("Python: モジュール読込 / Module import"),
        (FileType::Python, "with") => {
            Some("Python: コンテキストマネージャ / Context manager block")
        }
        (FileType::Python, "yield") => Some("Python: ジェネレータ値送出 / Generator yield"),
        (FileType::CStyle, "const") => Some("C/C++: 不変修飾子 / Constant qualifier"),
        (FileType::CStyle, "struct") => Some("C/C++: 構造体定義 / Struct definition"),
        (FileType::CStyle, "nullptr") => Some("C++: ヌルポインタリテラル / Null pointer literal"),
        (FileType::Shell, "export") => {
            Some("Shell: 環境変数のエクスポート / Export environment variable")
        }
        (FileType::Shell, "local") => Some("Shell: 関数ローカル変数 / Function-local variable"),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// S64: Safe URL and relative file reference extraction
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReferenceTarget {
    Url(String),
    RelativeFile(PathBuf),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReferenceError {
    DisallowedScheme(String),
    PathTraversal,
    Edit(EditError),
}

/// Extracts and validates a URL or relative file reference at `caret`.
///
/// Security rules:
/// - Only `https://` and `http://` URLs are permitted (`javascript:`, `file:`, `data:`,
///   `vbscript:`, etc. are rejected with `ReferenceError::DisallowedScheme`).
/// - Relative file paths must not escape `base_dir` via `..` (`ReferenceError::PathTraversal`).
pub fn extract_safe_reference(
    snapshot: &Snapshot,
    caret: BytePos,
    base_dir: Option<&Path>,
) -> Result<Option<ReferenceTarget>, ReferenceError> {
    snapshot
        .validate_position(caret)
        .map_err(ReferenceError::Edit)?;
    let line = snapshot.byte_to_line(caret).map_err(ReferenceError::Edit)?;
    let lr = snapshot
        .line_range(line, false)
        .map_err(ReferenceError::Edit)?;
    let text = snapshot.text(lr.clone()).map_err(ReferenceError::Edit)?;
    let rel = caret.0.saturating_sub(lr.start.0).min(text.len());

    let is_delim = |c: char| {
        c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '(' | ')' | '[' | ']' | '`')
    };
    let start = text[..rel]
        .char_indices()
        .rev()
        .take_while(|(_, c)| !is_delim(*c))
        .last()
        .map_or(rel, |(i, _)| i);
    let end = text[rel..]
        .char_indices()
        .take_while(|(_, c)| !is_delim(*c))
        .last()
        .map_or(rel, |(i, c)| rel + i + c.len_utf8());
    let token = text[start..end].trim_end_matches(['.', ',', ';']);
    if token.is_empty() {
        return Ok(None);
    }

    if let Some(colon) = token.find(':') {
        let scheme = &token[..colon];
        if !scheme.is_empty()
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        {
            let lower = scheme.to_ascii_lowercase();
            if (lower == "https" || lower == "http") && token[colon + 1..].starts_with("//") {
                return Ok(Some(ReferenceTarget::Url(token.to_owned())));
            }
            return Err(ReferenceError::DisallowedScheme(lower));
        }
    }

    let candidate = Path::new(token);
    if candidate.is_absolute() {
        return Err(ReferenceError::PathTraversal);
    }
    let mut depth: isize = 0;
    for comp in candidate.components() {
        match comp {
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return Err(ReferenceError::PathTraversal);
                }
            }
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) => return Err(ReferenceError::PathTraversal),
        }
    }
    if let Some(base) = base_dir {
        let resolved = base.join(candidate);
        return Ok(Some(ReferenceTarget::RelativeFile(resolved)));
    }
    Ok(Some(ReferenceTarget::RelativeFile(candidate.to_path_buf())))
}
