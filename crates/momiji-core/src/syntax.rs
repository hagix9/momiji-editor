// SPDX-License-Identifier: Apache-2.0

//! Display-only syntax highlighting and file type detection (Phase 4-4).
//!
//! Highlighting never mutates document content or saved bytes.
//! Python source editing & highlighting (S46) is supported without embedding any Python runtime (S58).

use std::ops::Range;
use std::path::Path;

use regex::Regex;

pub const MAX_HIGHLIGHT_BYTES: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FileType {
    #[default]
    PlainText,
    Rust,
    Python,
    Markdown,
    Json,
    Shell,
    CStyle,
}

impl FileType {
    pub const ALL: [Self; 7] = [
        Self::PlainText,
        Self::Rust,
        Self::Python,
        Self::Markdown,
        Self::Json,
        Self::Shell,
        Self::CStyle,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::PlainText => "Plain Text",
            Self::Rust => "Rust",
            Self::Python => "Python",
            Self::Markdown => "Markdown",
            Self::Json => "JSON",
            Self::Shell => "Shell",
            Self::CStyle => "C/C++/ObjC",
        }
    }

    pub fn next(self) -> Self {
        let idx = Self::ALL.iter().position(|&t| t == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }

    pub fn detect(path: Option<&Path>, first_line: Option<&str>) -> Self {
        if let Some(ext) = path
            .and_then(Path::extension)
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
        {
            return match ext.as_str() {
                "rs" => Self::Rust,
                "py" | "pyi" | "pyw" => Self::Python,
                "md" | "markdown" => Self::Markdown,
                "json" | "jsonl" => Self::Json,
                "sh" | "bash" | "zsh" => Self::Shell,
                "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "m" | "mm" | "js" | "ts" => Self::CStyle,
                _ => Self::PlainText,
            };
        }
        if let Some(line) = first_line
            && line.starts_with("#!")
        {
            if line.contains("python") {
                return Self::Python;
            }
            if line.contains("sh") || line.contains("bash") || line.contains("zsh") {
                return Self::Shell;
            }
        }
        Self::PlainText
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TokenKind {
    Plain,
    Keyword,
    Comment,
    String,
    Number,
    Type,
    RegexHighlight,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HighlightSpan {
    pub range: Range<usize>,
    pub kind: TokenKind,
}

/// Computes non-overlapping, sorted highlight spans for a single display line.
/// Truncates scanning at `MAX_HIGHLIGHT_BYTES` to keep long lines responsive.
pub fn highlight_line(
    file_type: FileType,
    line: &str,
    extra_regex: Option<&Regex>,
) -> Vec<HighlightSpan> {
    if line.is_empty() {
        return Vec::new();
    }
    let mut limit = line.len().min(MAX_HIGHLIGHT_BYTES);
    while limit > 0 && !line.is_char_boundary(limit) {
        limit -= 1;
    }
    let slice = &line[..limit];
    let mut spans = match file_type {
        FileType::PlainText => Vec::new(),
        FileType::Markdown => highlight_markdown(slice),
        FileType::Json => highlight_json(slice),
        FileType::Rust => highlight_code(slice, "//", RUST_KEYWORDS, RUST_TYPES),
        FileType::Python => highlight_code(slice, "#", PYTHON_KEYWORDS, PYTHON_TYPES),
        FileType::Shell => highlight_code(slice, "#", SHELL_KEYWORDS, &[]),
        FileType::CStyle => highlight_code(slice, "//", C_KEYWORDS, C_TYPES),
    };

    if let Some(re) = extra_regex {
        let mut regex_spans = Vec::new();
        for m in re.find_iter(slice).take(256) {
            if m.start() < m.end() {
                regex_spans.push(HighlightSpan {
                    range: m.start()..m.end(),
                    kind: TokenKind::RegexHighlight,
                });
            }
        }
        if !regex_spans.is_empty() {
            spans = merge_priority_spans(spans, regex_spans);
        }
    }
    spans
}

fn highlight_markdown(line: &str) -> Vec<HighlightSpan> {
    let trimmed = line.trim_start();
    let indent = line.len() - trimmed.len();
    if trimmed.starts_with('#') {
        return vec![HighlightSpan {
            range: 0..line.len(),
            kind: TokenKind::Keyword,
        }];
    }
    if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
        return vec![HighlightSpan {
            range: 0..line.len(),
            kind: TokenKind::Comment,
        }];
    }
    if trimmed.starts_with('>') {
        return vec![HighlightSpan {
            range: 0..line.len(),
            kind: TokenKind::String,
        }];
    }

    let mut spans = Vec::new();
    let bytes = line.as_bytes();
    let mut i = indent;

    // List markers (`- `, `* `, `+ `, `1. `) and GFM task checkboxes (`[ ]`, `[x]`)
    if trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ ") {
        spans.push(HighlightSpan {
            range: indent..indent + 1,
            kind: TokenKind::Number,
        });
        i = indent + 2;
        if line[i..].starts_with("[ ]")
            || line[i..].starts_with("[x]")
            || line[i..].starts_with("[X]")
        {
            spans.push(HighlightSpan {
                range: i..i + 3,
                kind: TokenKind::Keyword,
            });
            i += 3;
        }
    } else if let Some(dot) = trimmed.find(". ")
        && dot > 0
        && dot <= 6
        && trimmed[..dot].bytes().all(|b| b.is_ascii_digit())
    {
        spans.push(HighlightSpan {
            range: indent..indent + dot + 1,
            kind: TokenKind::Number,
        });
        i = indent + dot + 2;
    }

    let is_table_line = trimmed.starts_with('|') && trimmed.contains('|');

    while i < bytes.len() {
        if is_table_line && bytes[i] == b'|' {
            spans.push(HighlightSpan {
                range: i..i + 1,
                kind: TokenKind::Type,
            });
            i += 1;
        } else if bytes[i] == b'`' {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i] != b'`' {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
            spans.push(HighlightSpan {
                range: start..i,
                kind: TokenKind::String,
            });
        } else if bytes[i] == b'[' {
            // Markdown link `[label](url)` or image `![alt](url)`
            let start = if i > 0 && bytes[i - 1] == b'!' {
                i - 1
            } else {
                i
            };
            if let Some(close_rel) = line[i + 1..].find("](") {
                let url_start = i + 1 + close_rel + 2;
                if let Some(paren_rel) = line[url_start..].find(')') {
                    let end = url_start + paren_rel + 1;
                    spans.push(HighlightSpan {
                        range: start..end,
                        kind: TokenKind::Type,
                    });
                    i = end;
                    continue;
                }
            }
            i += 1;
        } else if i + 1 < bytes.len()
            && ((bytes[i] == b'*' && bytes[i + 1] == b'*')
                || (bytes[i] == b'~' && bytes[i + 1] == b'~'))
        {
            let delim = bytes[i];
            let start = i;
            let mut j = i + 2;
            while j + 1 < bytes.len() {
                if bytes[j] == delim && bytes[j + 1] == delim {
                    let end = j + 2;
                    spans.push(HighlightSpan {
                        range: start..end,
                        kind: TokenKind::Keyword,
                    });
                    i = end;
                    break;
                }
                j += 1;
            }
            if i == start {
                i += 2;
            }
        } else {
            i += 1;
        }
    }
    spans
}

fn highlight_json(line: &str) -> Vec<HighlightSpan> {
    let mut spans = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            let after = line[i..].trim_start();
            let kind = if after.starts_with(':') {
                TokenKind::Type
            } else {
                TokenKind::String
            };
            spans.push(HighlightSpan {
                range: start..i,
                kind,
            });
        } else if bytes[i].is_ascii_digit()
            || (bytes[i] == b'-' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit())
        {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_digit()
                    || matches!(bytes[i], b'.' | b'e' | b'E' | b'+' | b'-'))
            {
                i += 1;
            }
            spans.push(HighlightSpan {
                range: start..i,
                kind: TokenKind::Number,
            });
        } else if bytes[i].is_ascii_alphabetic() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            if matches!(&line[start..i], "true" | "false" | "null") {
                spans.push(HighlightSpan {
                    range: start..i,
                    kind: TokenKind::Keyword,
                });
            }
        } else {
            i += 1;
        }
    }
    spans
}

fn highlight_code(
    line: &str,
    line_comment: &str,
    keywords: &[&str],
    types: &[&str],
) -> Vec<HighlightSpan> {
    let mut spans = Vec::new();
    let bytes = line.as_bytes();
    let comment_bytes = line_comment.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !comment_bytes.is_empty() && bytes[i..].starts_with(comment_bytes) {
            spans.push(HighlightSpan {
                range: i..bytes.len(),
                kind: TokenKind::Comment,
            });
            break;
        }
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            spans.push(HighlightSpan {
                range: start..i,
                kind: TokenKind::String,
            });
        } else if bytes[i].is_ascii_digit() {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'.'))
            {
                i += 1;
            }
            spans.push(HighlightSpan {
                range: start..i,
                kind: TokenKind::Number,
            });
        } else if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &line[start..i];
            if keywords.contains(&word) {
                spans.push(HighlightSpan {
                    range: start..i,
                    kind: TokenKind::Keyword,
                });
            } else if types.contains(&word) {
                spans.push(HighlightSpan {
                    range: start..i,
                    kind: TokenKind::Type,
                });
            }
        } else {
            i += 1;
        }
    }
    spans
}

fn merge_priority_spans(
    base: Vec<HighlightSpan>,
    override_spans: Vec<HighlightSpan>,
) -> Vec<HighlightSpan> {
    let mut result = Vec::new();
    for b in base {
        let mut cur_start = b.range.start;
        for o in &override_spans {
            if o.range.end <= cur_start || o.range.start >= b.range.end {
                continue;
            }
            if o.range.start > cur_start {
                result.push(HighlightSpan {
                    range: cur_start..o.range.start,
                    kind: b.kind,
                });
            }
            cur_start = o.range.end.min(b.range.end);
        }
        if cur_start < b.range.end {
            result.push(HighlightSpan {
                range: cur_start..b.range.end,
                kind: b.kind,
            });
        }
    }
    result.extend(override_spans);
    result.sort_by_key(|s| (s.range.start, s.range.end));
    result
}

const RUST_KEYWORDS: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "crate", "else", "enum", "extern",
    "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub",
    "ref", "return", "self", "Self", "static", "struct", "super", "trait", "true", "type",
    "unsafe", "use", "where", "while",
];
const RUST_TYPES: &[&str] = &[
    "bool", "char", "f32", "f64", "i8", "i16", "i32", "i64", "isize", "str", "u8", "u16", "u32",
    "u64", "usize", "Option", "Result", "String", "Vec", "Box", "Arc",
];

const PYTHON_KEYWORDS: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield",
];
const PYTHON_TYPES: &[&str] = &[
    "int",
    "float",
    "str",
    "bool",
    "list",
    "dict",
    "set",
    "tuple",
    "bytes",
    "object",
    "Exception",
];

const SHELL_KEYWORDS: &[&str] = &[
    "if", "then", "else", "elif", "fi", "for", "in", "do", "done", "while", "case", "esac",
    "function", "local", "export", "return", "exit", "set", "trap",
];

const C_KEYWORDS: &[&str] = &[
    "auto",
    "break",
    "case",
    "const",
    "continue",
    "default",
    "do",
    "else",
    "enum",
    "extern",
    "false",
    "for",
    "goto",
    "if",
    "inline",
    "namespace",
    "nullptr",
    "return",
    "sizeof",
    "static",
    "struct",
    "switch",
    "true",
    "typedef",
    "union",
    "using",
    "virtual",
    "void",
    "volatile",
    "while",
    "class",
    "public",
    "private",
    "protected",
    "template",
    "typename",
    "import",
    "export",
    "let",
    "var",
    "function",
    "async",
    "await",
];
const C_TYPES: &[&str] = &[
    "bool", "char", "double", "float", "int", "long", "short", "signed", "unsigned", "size_t",
    "int32_t", "uint32_t", "int64_t", "uint64_t", "NSString", "BOOL",
];

/// User-defined regex highlight rule (S45).
#[derive(Clone, Debug)]
pub struct CustomHighlightRule {
    pub pattern: regex::Regex,
    pub kind: TokenKind,
}

impl CustomHighlightRule {
    pub fn compile(pattern: &str, kind: TokenKind) -> Result<Self, regex::Error> {
        let compiled = regex::Regex::new(pattern)?;
        Ok(Self {
            pattern: compiled,
            kind,
        })
    }
}

/// Highlights a line using built-in syntax rules plus optional user-defined regex rules (S45).
/// Still respects `MAX_HIGHLIGHT_BYTES` to keep long lines responsive.
pub fn highlight_line_with_rules(
    line: &str,
    file_type: FileType,
    custom_rules: &[CustomHighlightRule],
) -> Vec<HighlightSpan> {
    if line.len() > MAX_HIGHLIGHT_BYTES {
        return Vec::new();
    }
    let mut spans = highlight_line(file_type, line, None);
    if custom_rules.is_empty() {
        return spans;
    }
    for rule in custom_rules {
        for m in rule.pattern.find_iter(line) {
            if m.start() < m.end() {
                spans.push(HighlightSpan {
                    range: m.start()..m.end(),
                    kind: rule.kind,
                });
            }
        }
    }
    spans.sort_by_key(|s| (s.range.start, s.range.end));
    // Resolve overlaps keeping earlier/first span so callers always get non-overlapping sorted spans.
    let mut merged: Vec<HighlightSpan> = Vec::with_capacity(spans.len());
    for span in spans {
        if let Some(last) = merged.last()
            && span.range.start < last.range.end
        {
            continue;
        }
        merged.push(span);
    }
    merged
}
