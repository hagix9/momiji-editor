// SPDX-License-Identifier: Apache-2.0

//! Phase 8-5-2-R3: Fixed-capacity JSON pre-validator (`FixedJsonKeyArena`, R3-H01),
//! bounded custom `serde::de::Visitor` extractors (`FirstOnlySeq`, `BoundedModelsSeq`),
//! secret-safe fixed error classification (B-08), and zero-heap-carry bounded SSE parser.
//!
//! Capacity guarantee (R3-H01):
//! - `FixedJsonKeyArena` eliminates ALL dynamic `HashSet<String>` and per-key `String`
//!   reallocations during JSON pre-validation.
//! - Total owned footprint of `FixedJsonKeyArena` is bounded BEFORE any allocation or write
//!   to strictly `<= work_budget_bytes` (default `AI_JSON_PARSE_WORK_BUDGET_BYTES = 131,072 B`).
//! - Duplicate key detection compares exact decoded UTF-8 byte slices within each object frame
//!   (<= 64 keys/object), guaranteeing zero hash-collision false positives and full Unicode
//!   escape equivalence detection (`"\u0061"` == `"a"`).

use std::fmt;

use serde::Deserialize;
use serde::de::{self, Deserializer, IgnoredAny, SeqAccess, Visitor};

use crate::ai_settings::{AI_MAX_MODEL_NAME_BYTES, AI_MAX_OUTPUT_BYTES};

pub const AI_NON_STREAM_MAX_BODY_BYTES: usize = 256 * 1024;
pub const AI_MODELS_MAX_BODY_BYTES: usize = 256 * 1024;
pub const AI_JSON_MAX_DEPTH: usize = 32;
pub const AI_JSON_MAX_OBJECT_KEYS: usize = 64;
pub const AI_JSON_MAX_ARRAY_ELEMENTS: usize = 256;
pub const AI_JSON_MAX_STRING_BYTES: usize = 128 * 1024;
/// Strictly bounded pre-allocated JSON parse-work budget across all active nesting levels (128 KiB).
pub const AI_JSON_PARSE_WORK_BUDGET_BYTES: usize = 128 * 1024;

/// Maximum simultaneous key spans across all 32 active nesting levels (32 * 64 = 2,048).
pub const AI_JSON_ARENA_MAX_SPANS: usize = AI_JSON_MAX_DEPTH * AI_JSON_MAX_OBJECT_KEYS;
/// Fixed byte footprint of the 2,048-slot `KeySpan` index table (`2,048 * 8 B = 16,384 B`).
pub const AI_JSON_ARENA_SPAN_TABLE_BYTES: usize =
    AI_JSON_ARENA_MAX_SPANS * std::mem::size_of::<KeySpan>();
/// Fixed metadata overhead reserved inside the 128 KiB budget for `FixedJsonKeyArena` struct & stack.
pub const AI_JSON_ARENA_META_BYTES: usize = 512;
/// Exact fixed decoded-key byte arena capacity within the 128 KiB budget:
/// `131,072 - 16,384 - 512 = 114,176 B`.
pub const AI_JSON_ARENA_KEY_BYTES_CAP: usize =
    AI_JSON_PARSE_WORK_BUDGET_BYTES - AI_JSON_ARENA_SPAN_TABLE_BYTES - AI_JSON_ARENA_META_BYTES;

pub const AI_SSE_RECV_CHUNK_BYTES: usize = 32 * 1024;
pub const AI_SSE_UTF8_CARRY_RESERVE_BYTES: usize = 4;
pub const AI_SSE_MAX_LINE_BYTES: usize = 64 * 1024;
pub const AI_SSE_MAX_EVENT_BYTES: usize = 64 * 1024;
pub const AI_SSE_MAX_TOTAL_RECV_BYTES: usize = 512 * 1024;
pub const AI_SSE_MAX_EVENTS: usize = 8_192;
pub const AI_SSE_MAX_CONSECUTIVE_COMMENTS: usize = 256;
pub const AI_SSE_MAX_TOTAL_COMMENTS: usize = 1_024;

/// Exact byte sum of all 7 SSE regions (`phase-8-5-runtime.md` §2.2 #11):
/// recv 32 KiB + utf8 carry 4 B + line 64 KiB + event 64 KiB + json 128 KiB + output 128 KiB + notify 4 KiB
/// = 430,084 B (420 KiB + 4 B).
pub const AI_SSE_SEVEN_REGIONS_EXACT_BYTES: usize = AI_SSE_RECV_CHUNK_BYTES
    + AI_SSE_UTF8_CARRY_RESERVE_BYTES
    + AI_SSE_MAX_LINE_BYTES
    + AI_SSE_MAX_EVENT_BYTES
    + AI_JSON_MAX_STRING_BYTES
    + AI_MAX_OUTPUT_BYTES
    + 4 * 1024;

pub const AI_MODELS_MAX_COUNT: usize = 256;
pub const AI_MODELS_MAX_TOTAL_STRING_BYTES: usize = 64 * 1024;
pub const AI_MODELS_MAX_OWNED_BYTES: usize = 148 * 1024;
pub const AI_ERROR_BODY_MAX_READ_BYTES: usize = 8 * 1024;
pub const AI_ERROR_SUMMARY_MAX_BYTES: usize = 512;

/// Fixed, secret-safe classification of non-`"stop"` finish reasons (B-08).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AiFinishReasonKind {
    Length,
    ContentFilter,
    ToolCalls,
    Other,
}

impl AiFinishReasonKind {
    pub fn classify(raw: &str) -> Self {
        match raw {
            "length" => Self::Length,
            "content_filter" => Self::ContentFilter,
            "tool_calls" | "function_call" => Self::ToolCalls,
            _ => Self::Other,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Length => "length",
            Self::ContentFilter => "content_filter",
            Self::ToolCalls => "tool_calls",
            Self::Other => "other",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AiProtocolError {
    InvalidUtf8,
    BodyTooLarge { actual: usize, max: usize },
    JsonSyntax(&'static str),
    JsonDepthExceeded { max: usize },
    JsonObjectKeysExceeded { max: usize },
    JsonDuplicateKey,
    JsonArrayElementsExceeded { max: usize },
    JsonStringTooLong { max: usize },
    JsonParseBudgetExceeded { max: usize },
    TypeMismatch(&'static str),
    ToolCallsDisallowed,
    OutputTooLarge { max: usize },
    IncompleteFinishReason(AiFinishReasonKind),
    MissingFinishReason,
    IncompleteStreamEof,
    ConflictingPostStopChunk,
    SseLineTooLarge { max: usize },
    SseEventTooLarge { max: usize },
    SseTotalRecvExceeded { max: usize },
    SseEventsExceeded { max: usize },
    SseCommentFlood,
    ModelsLimitExceeded,
}

impl fmt::Display for AiProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUtf8 => write!(f, "response contains invalid UTF-8"),
            Self::BodyTooLarge { actual, max } => {
                write!(
                    f,
                    "response body {actual} bytes exceeds maximum {max} bytes"
                )
            }
            Self::JsonSyntax(msg) => write!(f, "invalid JSON syntax: {msg}"),
            Self::JsonDepthExceeded { max } => write!(f, "JSON nesting depth exceeds {max}"),
            Self::JsonObjectKeysExceeded { max } => {
                write!(f, "JSON object key count exceeds {max}")
            }
            Self::JsonDuplicateKey => write!(f, "JSON object contains duplicate key"),
            Self::JsonArrayElementsExceeded { max } => {
                write!(f, "JSON array element count exceeds {max}")
            }
            Self::JsonStringTooLong { max } => {
                write!(f, "JSON string length exceeds {max} bytes")
            }
            Self::JsonParseBudgetExceeded { max } => {
                write!(f, "JSON parse work memory exceeds {max} bytes")
            }
            Self::TypeMismatch(msg) => write!(f, "AI response schema mismatch: {msg}"),
            Self::ToolCallsDisallowed => {
                write!(
                    f,
                    "AI response contains disallowed tool_calls / function_call"
                )
            }
            Self::OutputTooLarge { max } => write!(f, "AI output exceeds maximum {max} bytes"),
            Self::IncompleteFinishReason(r) => {
                write!(
                    f,
                    "AI response did not finish with 'stop' (finish_reason='{}')",
                    r.as_str()
                )
            }
            Self::MissingFinishReason => write!(f, "AI response missing finish_reason"),
            Self::IncompleteStreamEof => {
                write!(
                    f,
                    "SSE stream ended before finish_reason=='stop' and [DONE]"
                )
            }
            Self::ConflictingPostStopChunk => {
                write!(
                    f,
                    "SSE stream emitted content or conflicting finish_reason after 'stop'"
                )
            }
            Self::SseLineTooLarge { max } => write!(f, "SSE line exceeds {max} bytes"),
            Self::SseEventTooLarge { max } => write!(f, "SSE event data exceeds {max} bytes"),
            Self::SseTotalRecvExceeded { max } => {
                write!(f, "SSE cumulative received bytes exceed {max}")
            }
            Self::SseEventsExceeded { max } => write!(f, "SSE event count exceeds {max}"),
            Self::SseCommentFlood => write!(f, "SSE comment/empty event flood limit exceeded"),
            Self::ModelsLimitExceeded => write!(f, "/v1/models response exceeds bounded limits"),
        }
    }
}

impl std::error::Error for AiProtocolError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct KeySpan {
    start: u32,
    len: u32,
}

/// Statistics returned by [`validate_bounded_json_with_stats`] so tests can directly assert
/// pre-allocated capacity, zero reallocation, peak usage, and complete frame reclamation (R3-H01).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct JsonValidationStats {
    pub allocated_capacity_bytes: usize,
    pub peak_used_bytes: usize,
    pub final_used_bytes: usize,
    pub reallocations: usize,
}

/// Fixed-capacity stack-scoped arena holding decoded object keys across all active JSON nesting
/// levels with ZERO dynamic `HashSet` allocations and ZERO reallocations (R3-H01).
struct FixedJsonKeyArena {
    work_budget_bytes: usize,
    max_spans: usize,
    max_key_bytes: usize,
    spans: Vec<KeySpan>,
    key_bytes: Vec<u8>,
    peak_spans: usize,
    peak_key_bytes: usize,
    initial_spans_cap: usize,
    initial_key_bytes_cap: usize,
    reallocations: usize,
}

impl FixedJsonKeyArena {
    fn new(work_budget_bytes: usize) -> Self {
        let overhead = AI_JSON_ARENA_META_BYTES;
        let usable = work_budget_bytes.saturating_sub(overhead);
        let span_size = std::mem::size_of::<KeySpan>();
        let (max_spans, max_key_bytes) = if usable >= AI_JSON_ARENA_SPAN_TABLE_BYTES {
            (
                AI_JSON_ARENA_MAX_SPANS,
                usable - AI_JSON_ARENA_SPAN_TABLE_BYTES,
            )
        } else {
            // For small custom test budgets, reserve 1/4 for spans and 3/4 for key bytes.
            let span_budget = usable / 4;
            let max_s = (span_budget / span_size).min(AI_JSON_ARENA_MAX_SPANS);
            let used_s = max_s * span_size;
            (max_s, usable.saturating_sub(used_s))
        };

        let mut spans = Vec::new();
        spans.reserve_exact(max_spans);
        let mut key_bytes = Vec::new();
        key_bytes.reserve_exact(max_key_bytes);

        let initial_spans_cap = spans.capacity();
        let initial_key_bytes_cap = key_bytes.capacity();

        Self {
            work_budget_bytes,
            max_spans,
            max_key_bytes,
            spans,
            key_bytes,
            peak_spans: 0,
            peak_key_bytes: 0,
            initial_spans_cap,
            initial_key_bytes_cap,
            reallocations: 0,
        }
    }

    fn mark(&self) -> (usize, usize) {
        (self.spans.len(), self.key_bytes.len())
    }

    fn rewind(&mut self, (span_mark, byte_mark): (usize, usize)) {
        self.spans.truncate(span_mark);
        self.key_bytes.truncate(byte_mark);
    }

    fn push_key_byte(&mut self, b: u8) -> Result<(), AiProtocolError> {
        if self.key_bytes.len() >= self.max_key_bytes {
            return Err(AiProtocolError::JsonParseBudgetExceeded {
                max: self.work_budget_bytes,
            });
        }
        self.key_bytes.push(b);
        if self.key_bytes.capacity() != self.initial_key_bytes_cap {
            self.reallocations += 1;
        }
        if self.key_bytes.len() > self.peak_key_bytes {
            self.peak_key_bytes = self.key_bytes.len();
        }
        Ok(())
    }

    fn push_key_char(&mut self, ch: char) -> Result<(), AiProtocolError> {
        let mut tmp = [0u8; 4];
        let s = ch.encode_utf8(&mut tmp);
        let bytes = s.as_bytes();
        // Pre-check BEFORE writing ANY byte of this UTF-8 scalar.
        if self
            .key_bytes
            .len()
            .checked_add(bytes.len())
            .is_none_or(|n| n > self.max_key_bytes)
        {
            return Err(AiProtocolError::JsonParseBudgetExceeded {
                max: self.work_budget_bytes,
            });
        }
        for &b in bytes {
            self.push_key_byte(b)?;
        }
        Ok(())
    }

    /// Commits a decoded key at `key_start..self.key_bytes.len()` into the active object frame
    /// (`frame_span_mark..`), rejecting duplicates by exact byte-slice comparison (zero hash
    /// collisions) and enforcing the span limit BEFORE pushing.
    fn commit_key(
        &mut self,
        frame_span_mark: usize,
        key_start: usize,
    ) -> Result<(), AiProtocolError> {
        let key_end = self.key_bytes.len();
        let new_key = &self.key_bytes[key_start..key_end];
        for existing in &self.spans[frame_span_mark..] {
            let s = existing.start as usize;
            let e = s + existing.len as usize;
            if &self.key_bytes[s..e] == new_key {
                return Err(AiProtocolError::JsonDuplicateKey);
            }
        }
        if self.spans.len() >= self.max_spans {
            return Err(AiProtocolError::JsonParseBudgetExceeded {
                max: self.work_budget_bytes,
            });
        }
        self.spans.push(KeySpan {
            start: key_start as u32,
            len: (key_end - key_start) as u32,
        });
        if self.spans.capacity() != self.initial_spans_cap {
            self.reallocations += 1;
        }
        if self.spans.len() > self.peak_spans {
            self.peak_spans = self.spans.len();
        }
        Ok(())
    }

    fn stats(&self) -> JsonValidationStats {
        let span_size = std::mem::size_of::<KeySpan>();
        let allocated_capacity_bytes = AI_JSON_ARENA_META_BYTES
            + self.spans.capacity() * span_size
            + self.key_bytes.capacity();
        let peak_used_bytes =
            AI_JSON_ARENA_META_BYTES + self.peak_spans * span_size + self.peak_key_bytes;
        let final_used_bytes = self.spans.len() * span_size + self.key_bytes.len();
        JsonValidationStats {
            allocated_capacity_bytes,
            peak_used_bytes,
            final_used_bytes,
            reallocations: self.reallocations,
        }
    }
}

/// Single-pass bounded RFC 8259 JSON validator covering ALL fields (including unknown fields).
/// Enforces: UTF-8, depth <= 32, object keys <= 64, no duplicate keys (exact post-unescape),
/// array elements <= 256, decoded string length <= 128 KiB, pre-allocated fixed-capacity key
/// arena strictly <= 128 KiB with ZERO dynamic reallocations (R3-H01), and no trailing tokens.
pub fn validate_bounded_json(input: &[u8]) -> Result<(), AiProtocolError> {
    validate_bounded_json_with_stats(input, AI_JSON_PARSE_WORK_BUDGET_BYTES).map(|_| ())
}

/// Validates JSON with an explicit parse-work budget and returns peak used bytes.
pub fn validate_bounded_json_with_budget(
    input: &[u8],
    work_budget_bytes: usize,
) -> Result<usize, AiProtocolError> {
    validate_bounded_json_with_stats(input, work_budget_bytes).map(|s| s.peak_used_bytes)
}

/// Validates JSON and returns full fixed-arena capacity, peak usage, final usage, and reallocation stats.
pub fn validate_bounded_json_with_stats(
    input: &[u8],
    work_budget_bytes: usize,
) -> Result<JsonValidationStats, AiProtocolError> {
    let s = std::str::from_utf8(input).map_err(|_| AiProtocolError::InvalidUtf8)?;
    let mut scanner = JsonScanner {
        bytes: s.as_bytes(),
        pos: 0,
        arena: FixedJsonKeyArena::new(work_budget_bytes),
    };
    scanner.skip_ws();
    scanner.parse_value(0)?;
    scanner.skip_ws();
    if scanner.pos != scanner.bytes.len() {
        return Err(AiProtocolError::JsonSyntax(
            "trailing bytes after JSON value",
        ));
    }
    Ok(scanner.arena.stats())
}

struct JsonScanner<'a> {
    bytes: &'a [u8],
    pos: usize,
    arena: FixedJsonKeyArena,
}

impl<'a> JsonScanner<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<(), AiProtocolError> {
        let Some(b) = self.peek() else {
            return Err(AiProtocolError::JsonSyntax("unexpected EOF"));
        };
        match b {
            b'{' => self.parse_object(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b'"' => self.parse_string(false),
            b't' => self.expect_literal(b"true"),
            b'f' => self.expect_literal(b"false"),
            b'n' => self.expect_literal(b"null"),
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => Err(AiProtocolError::JsonSyntax("unexpected token")),
        }
    }

    fn parse_object(&mut self, next_depth: usize) -> Result<(), AiProtocolError> {
        if next_depth > AI_JSON_MAX_DEPTH {
            return Err(AiProtocolError::JsonDepthExceeded {
                max: AI_JSON_MAX_DEPTH,
            });
        }
        self.pos += 1; // '{'
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(());
        }

        let frame_mark = self.arena.mark();
        let result = (|| -> Result<(), AiProtocolError> {
            let mut count = 0usize;
            loop {
                self.skip_ws();
                if self.peek() != Some(b'"') {
                    return Err(AiProtocolError::JsonSyntax("expected string key"));
                }
                count += 1;
                if count > AI_JSON_MAX_OBJECT_KEYS {
                    return Err(AiProtocolError::JsonObjectKeysExceeded {
                        max: AI_JSON_MAX_OBJECT_KEYS,
                    });
                }
                let key_start = self.arena.key_bytes.len();
                self.parse_string(true)?;
                self.arena.commit_key(frame_mark.0, key_start)?;

                self.skip_ws();
                if self.peek() != Some(b':') {
                    return Err(AiProtocolError::JsonSyntax("expected ':' after key"));
                }
                self.pos += 1;
                self.skip_ws();
                self.parse_value(next_depth)?;
                self.skip_ws();
                match self.peek() {
                    Some(b',') => {
                        self.pos += 1;
                    }
                    Some(b'}') => {
                        self.pos += 1;
                        return Ok(());
                    }
                    _ => {
                        return Err(AiProtocolError::JsonSyntax("expected ',' or '}'"));
                    }
                }
            }
        })();

        // Reclaim all key bytes and spans for this nesting level on both Ok and Err (R3-H01).
        self.arena.rewind(frame_mark);
        result
    }

    fn parse_array(&mut self, next_depth: usize) -> Result<(), AiProtocolError> {
        if next_depth > AI_JSON_MAX_DEPTH {
            return Err(AiProtocolError::JsonDepthExceeded {
                max: AI_JSON_MAX_DEPTH,
            });
        }
        self.pos += 1; // '['
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(());
        }
        let mut count = 0usize;
        loop {
            self.skip_ws();
            count += 1;
            if count > AI_JSON_MAX_ARRAY_ELEMENTS {
                return Err(AiProtocolError::JsonArrayElementsExceeded {
                    max: AI_JSON_MAX_ARRAY_ELEMENTS,
                });
            }
            self.parse_value(next_depth)?;
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(());
                }
                _ => {
                    return Err(AiProtocolError::JsonSyntax("expected ',' or ']'"));
                }
            }
        }
    }

    /// Parses a JSON string, enforcing decoded UTF-8 byte length <= `AI_JSON_MAX_STRING_BYTES`.
    /// When `capture_into_arena` is true (object keys), writes decoded bytes directly into the
    /// pre-allocated fixed-capacity `FixedJsonKeyArena` with pre-write budget checks (zero heap
    /// reallocations, R3-H01). When false, validates in-place with ZERO allocation.
    fn parse_string(&mut self, capture_into_arena: bool) -> Result<(), AiProtocolError> {
        if self.peek() != Some(b'"') {
            return Err(AiProtocolError::JsonSyntax("expected '\"'"));
        }
        self.pos += 1;
        let mut decoded_len = 0usize;

        while let Some(b) = self.peek() {
            match b {
                b'"' => {
                    self.pos += 1;
                    return Ok(());
                }
                0x00..=0x1F => {
                    return Err(AiProtocolError::JsonSyntax(
                        "unescaped control character in string",
                    ));
                }
                b'\\' => {
                    self.pos += 1;
                    let Some(esc) = self.peek() else {
                        return Err(AiProtocolError::JsonSyntax("unterminated string escape"));
                    };
                    self.pos += 1;
                    match esc {
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {
                            decoded_len += 1;
                            if decoded_len > AI_JSON_MAX_STRING_BYTES {
                                return Err(AiProtocolError::JsonStringTooLong {
                                    max: AI_JSON_MAX_STRING_BYTES,
                                });
                            }
                            if capture_into_arena {
                                let out_b = match esc {
                                    b'"' => b'"',
                                    b'\\' => b'\\',
                                    b'/' => b'/',
                                    b'b' => 0x08,
                                    b'f' => 0x0C,
                                    b'n' => b'\n',
                                    b'r' => b'\r',
                                    b't' => b'\t',
                                    _ => unreachable!(),
                                };
                                self.arena.push_key_byte(out_b)?;
                            }
                        }
                        b'u' => {
                            let code1 = self.parse_hex4()?;
                            let ch = if (0xD800..=0xDBFF).contains(&code1) {
                                if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                    return Err(AiProtocolError::JsonSyntax(
                                        "unpaired high surrogate",
                                    ));
                                }
                                self.pos += 2;
                                let code2 = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&code2) {
                                    return Err(AiProtocolError::JsonSyntax(
                                        "invalid low surrogate",
                                    ));
                                }
                                let cp = 0x10000
                                    + (((u32::from(code1) - 0xD800) << 10)
                                        | (u32::from(code2) - 0xDC00));
                                char::from_u32(cp)
                                    .ok_or(AiProtocolError::JsonSyntax("invalid unicode scalar"))?
                            } else if (0xDC00..=0xDFFF).contains(&code1) {
                                return Err(AiProtocolError::JsonSyntax(
                                    "unexpected low surrogate",
                                ));
                            } else {
                                char::from_u32(u32::from(code1))
                                    .ok_or(AiProtocolError::JsonSyntax("invalid unicode scalar"))?
                            };
                            let clen = ch.len_utf8();
                            decoded_len += clen;
                            if decoded_len > AI_JSON_MAX_STRING_BYTES {
                                return Err(AiProtocolError::JsonStringTooLong {
                                    max: AI_JSON_MAX_STRING_BYTES,
                                });
                            }
                            if capture_into_arena {
                                self.arena.push_key_char(ch)?;
                            }
                        }
                        _ => {
                            return Err(AiProtocolError::JsonSyntax(
                                "invalid string escape sequence",
                            ));
                        }
                    }
                }
                _ => {
                    let rest = std::str::from_utf8(&self.bytes[self.pos..])
                        .map_err(|_| AiProtocolError::InvalidUtf8)?;
                    let Some(ch) = rest.chars().next() else {
                        return Err(AiProtocolError::JsonSyntax("unterminated string"));
                    };
                    let clen = ch.len_utf8();
                    self.pos += clen;
                    decoded_len += clen;
                    if decoded_len > AI_JSON_MAX_STRING_BYTES {
                        return Err(AiProtocolError::JsonStringTooLong {
                            max: AI_JSON_MAX_STRING_BYTES,
                        });
                    }
                    if capture_into_arena {
                        self.arena.push_key_char(ch)?;
                    }
                }
            }
        }
        Err(AiProtocolError::JsonSyntax("unterminated string"))
    }

    fn parse_hex4(&mut self) -> Result<u16, AiProtocolError> {
        let Some(slice) = self.bytes.get(self.pos..self.pos + 4) else {
            return Err(AiProtocolError::JsonSyntax("short \\u escape"));
        };
        let mut val = 0u16;
        for &b in slice {
            let d = match b {
                b'0'..=b'9' => u16::from(b - b'0'),
                b'a'..=b'f' => u16::from(b - b'a' + 10),
                b'A'..=b'F' => u16::from(b - b'A' + 10),
                _ => {
                    return Err(AiProtocolError::JsonSyntax(
                        "invalid hex digit in \\u escape",
                    ));
                }
            };
            val = (val << 4) | d;
        }
        self.pos += 4;
        Ok(val)
    }

    fn expect_literal(&mut self, lit: &[u8]) -> Result<(), AiProtocolError> {
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(AiProtocolError::JsonSyntax("invalid JSON literal"))
        }
    }

    fn parse_number(&mut self) -> Result<(), AiProtocolError> {
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
            }
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(AiProtocolError::JsonSyntax("invalid number")),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(AiProtocolError::JsonSyntax("invalid fractional number"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(AiProtocolError::JsonSyntax("invalid exponent"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
struct PresentNonNull;

impl<'de> Deserialize<'de> for PresentNonNull {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let _ = IgnoredAny::deserialize(deserializer)?;
        Ok(Self)
    }
}

/// Custom sequence wrapper that deserializes ONLY `choices[0]` and skips `choices[1..]` via `IgnoredAny`.
#[derive(Debug)]
struct FirstOnlySeq<T>(Option<T>);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for FirstOnlySeq<T> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct FirstVisitor<T>(std::marker::PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for FirstVisitor<T> {
            type Value = FirstOnlySeq<T>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON array")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let first = seq.next_element::<T>()?;
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(FirstOnlySeq(first))
            }
        }
        deserializer.deserialize_seq(FirstVisitor(std::marker::PhantomData))
    }
}

#[derive(Debug, Deserialize)]
struct NonStreamResponseWire {
    choices: FirstOnlySeq<NonStreamChoiceWire>,
}

#[derive(Debug, Deserialize)]
struct NonStreamChoiceWire {
    message: NonStreamMessageWire,
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct NonStreamMessageWire {
    content: Option<String>,
    #[serde(default)]
    tool_calls: Option<PresentNonNull>,
    #[serde(default)]
    function_call: Option<PresentNonNull>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParsedCompletion {
    pub content: String,
    pub finish_reason: String,
}

pub fn parse_chat_completion_non_stream(
    body: &[u8],
    max_output_bytes: usize,
) -> Result<ParsedCompletion, AiProtocolError> {
    if body.len() > AI_NON_STREAM_MAX_BODY_BYTES {
        return Err(AiProtocolError::BodyTooLarge {
            actual: body.len(),
            max: AI_NON_STREAM_MAX_BODY_BYTES,
        });
    }
    let output_cap = max_output_bytes.min(AI_MAX_OUTPUT_BYTES);
    validate_bounded_json(body)?;
    let parsed: NonStreamResponseWire = serde_json::from_slice(body)
        .map_err(|_| AiProtocolError::TypeMismatch("unexpected non-stream completion schema"))?;
    let Some(first) = parsed.choices.0 else {
        return Err(AiProtocolError::TypeMismatch("choices array is empty"));
    };
    if first.message.tool_calls.is_some() || first.message.function_call.is_some() {
        return Err(AiProtocolError::ToolCallsDisallowed);
    }
    let Some(finish_reason) = first.finish_reason else {
        return Err(AiProtocolError::MissingFinishReason);
    };
    if finish_reason != "stop" {
        return Err(AiProtocolError::IncompleteFinishReason(
            AiFinishReasonKind::classify(&finish_reason),
        ));
    }
    let Some(mut content) = first.message.content else {
        return Err(AiProtocolError::TypeMismatch(
            "choices[0].message.content must be a string",
        ));
    };
    if content.len() > output_cap {
        return Err(AiProtocolError::OutputTooLarge { max: output_cap });
    }
    content.shrink_to_fit();
    Ok(ParsedCompletion {
        content,
        finish_reason,
    })
}

#[derive(Debug, Deserialize)]
struct SseChunkWire {
    choices: FirstOnlySeq<SseChoiceWire>,
}

#[derive(Debug, Deserialize)]
struct SseChoiceWire {
    delta: SseDeltaWire,
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SseDeltaWire {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    tool_calls: Option<PresentNonNull>,
    #[serde(default)]
    function_call: Option<PresentNonNull>,
}

/// Custom bounded `/v1/models` `data` array deserializer enforcing 256-item, 256 B/name,
/// and 64 KiB total string caps IN REAL TIME with bounded Vec capacity (never exceeds 256 slots).
#[derive(Debug)]
struct BoundedModelsSeq(Vec<String>);

#[derive(Debug, Deserialize)]
struct ModelEntryWire {
    id: String,
}

impl<'de> Deserialize<'de> for BoundedModelsSeq {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ModelsSeqVisitor;
        impl<'de> Visitor<'de> for ModelsSeqVisitor {
            type Value = BoundedModelsSeq;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("bounded /v1/models data array")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut models: Vec<String> = Vec::new();
                let mut total_str_bytes = 0usize;
                while let Some(mut entry) = seq.next_element::<ModelEntryWire>()? {
                    if models.len() >= AI_MODELS_MAX_COUNT
                        || entry.id.is_empty()
                        || entry.id.len() > AI_MAX_MODEL_NAME_BYTES
                        || entry.id.bytes().any(|b| b < 0x20 || b == 0x7F)
                    {
                        return Err(de::Error::custom("models_limit_exceeded"));
                    }
                    total_str_bytes = total_str_bytes
                        .checked_add(entry.id.len())
                        .ok_or_else(|| de::Error::custom("models_limit_exceeded"))?;
                    if total_str_bytes > AI_MODELS_MAX_TOTAL_STRING_BYTES {
                        return Err(de::Error::custom("models_limit_exceeded"));
                    }
                    entry.id.shrink_to_fit();
                    // Bounded growth: never double past AI_MODELS_MAX_COUNT (256 slots, R3-H01 §3.3).
                    if models.len() == models.capacity() {
                        let next_cap = (models.capacity().max(8) * 2).min(AI_MODELS_MAX_COUNT);
                        models.reserve_exact(next_cap.saturating_sub(models.len()));
                    }
                    models.push(entry.id);
                }
                models.shrink_to_fit();
                Ok(BoundedModelsSeq(models))
            }
        }
        deserializer.deserialize_seq(ModelsSeqVisitor)
    }
}

#[derive(Debug, Deserialize)]
struct ModelsResponseWire {
    data: BoundedModelsSeq,
}

pub fn parse_models_response(body: &[u8]) -> Result<Vec<String>, AiProtocolError> {
    if body.len() > AI_MODELS_MAX_BODY_BYTES {
        return Err(AiProtocolError::BodyTooLarge {
            actual: body.len(),
            max: AI_MODELS_MAX_BODY_BYTES,
        });
    }
    validate_bounded_json(body)?;
    let parsed: ModelsResponseWire = serde_json::from_slice(body).map_err(|e| {
        if e.to_string().contains("models_limit_exceeded") {
            AiProtocolError::ModelsLimitExceeded
        } else {
            AiProtocolError::TypeMismatch("unexpected /v1/models schema")
        }
    })?;
    Ok(parsed.data.0)
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SseFeedProgress {
    pub substantial_progress: bool,
    pub saw_done: bool,
    pub appended_bytes: usize,
}

fn push_str_bounded_cap(buf: &mut String, seg: &str, max_bytes: usize) -> bool {
    let Some(new_len) = buf.len().checked_add(seg.len()) else {
        return false;
    };
    if new_len > max_bytes {
        return false;
    }
    if new_len > buf.capacity() {
        let target_cap = new_len.max(buf.capacity().saturating_mul(2)).min(max_bytes);
        buf.reserve_exact(target_cap.saturating_sub(buf.len()));
    }
    buf.push_str(seg);
    true
}

/// Self-contained bounded SSE state machine with zero-heap UTF-8 boundary carry assembly (R3-H01 §3.3).
pub struct BoundedSseParser {
    max_output_bytes: usize,
    utf8_carry: [u8; 4],
    utf8_carry_len: usize,
    line_buf: String,
    event_data_buf: String,
    has_event_data: bool,
    output: String,
    total_recv_bytes: usize,
    event_count: usize,
    consecutive_comments_or_empty: usize,
    total_comments_or_empty: usize,
    finish_reason: Option<String>,
    saw_done: bool,
}

impl BoundedSseParser {
    pub fn new(max_output_bytes: usize) -> Self {
        Self {
            max_output_bytes: max_output_bytes.min(AI_MAX_OUTPUT_BYTES),
            utf8_carry: [0; 4],
            utf8_carry_len: 0,
            line_buf: String::new(),
            event_data_buf: String::new(),
            has_event_data: false,
            output: String::new(),
            total_recv_bytes: 0,
            event_count: 0,
            consecutive_comments_or_empty: 0,
            total_comments_or_empty: 0,
            finish_reason: None,
            saw_done: false,
        }
    }

    pub fn output(&self) -> &str {
        &self.output
    }

    pub fn finish_reason(&self) -> Option<&str> {
        self.finish_reason.as_deref()
    }

    pub fn saw_done(&self) -> bool {
        self.saw_done
    }

    pub fn total_recv_bytes(&self) -> usize {
        self.total_recv_bytes
    }

    pub fn owned_buffer_capacity_bytes(&self) -> usize {
        self.line_buf
            .capacity()
            .saturating_add(self.event_data_buf.capacity())
            .saturating_add(self.output.capacity())
    }

    /// Feeds raw bytes from an HTTP/TCP chunk. Completes any split multi-byte UTF-8 character
    /// using a fixed 4-byte stack buffer (zero temporary heap `Vec`, R3-H01 §3.3).
    pub fn feed_chunk(&mut self, chunk: &[u8]) -> Result<SseFeedProgress, AiProtocolError> {
        if chunk.is_empty() {
            return Ok(SseFeedProgress::default());
        }
        self.total_recv_bytes = self.total_recv_bytes.checked_add(chunk.len()).ok_or(
            AiProtocolError::SseTotalRecvExceeded {
                max: AI_SSE_MAX_TOTAL_RECV_BYTES,
            },
        )?;
        if self.total_recv_bytes > AI_SSE_MAX_TOTAL_RECV_BYTES {
            return Err(AiProtocolError::SseTotalRecvExceeded {
                max: AI_SSE_MAX_TOTAL_RECV_BYTES,
            });
        }

        let mut progress = SseFeedProgress::default();
        let mut offset = 0usize;

        // Complete any pending multi-byte UTF-8 sequence in-place on the stack (<= 4 B, zero heap).
        while self.utf8_carry_len > 0 && offset < chunk.len() {
            if self.utf8_carry_len >= 4 {
                return Err(AiProtocolError::InvalidUtf8);
            }
            self.utf8_carry[self.utf8_carry_len] = chunk[offset];
            self.utf8_carry_len += 1;
            offset += 1;
            match std::str::from_utf8(&self.utf8_carry[..self.utf8_carry_len]) {
                Ok(valid_char) => {
                    let mut assembled = [0u8; 4];
                    let len = valid_char.len();
                    assembled[..len].copy_from_slice(valid_char.as_bytes());
                    self.utf8_carry_len = 0;
                    let s = std::str::from_utf8(&assembled[..len])
                        .map_err(|_| AiProtocolError::InvalidUtf8)?;
                    self.feed_utf8_str(s, &mut progress)?;
                }
                Err(err) => {
                    if err.error_len().is_some() {
                        return Err(AiProtocolError::InvalidUtf8);
                    }
                    // Still incomplete; loop to pull the next byte from `chunk`.
                }
            }
        }

        while offset < chunk.len() {
            match std::str::from_utf8(&chunk[offset..]) {
                Ok(valid) => {
                    self.feed_utf8_str(valid, &mut progress)?;
                    offset = chunk.len();
                }
                Err(err) => {
                    let valid_len = err.valid_up_to();
                    if valid_len > 0 {
                        let valid = std::str::from_utf8(&chunk[offset..offset + valid_len])
                            .map_err(|_| AiProtocolError::InvalidUtf8)?;
                        self.feed_utf8_str(valid, &mut progress)?;
                        offset += valid_len;
                    }
                    if err.error_len().is_some() {
                        return Err(AiProtocolError::InvalidUtf8);
                    }
                    let rem = &chunk[offset..];
                    if rem.len() > 3 {
                        return Err(AiProtocolError::InvalidUtf8);
                    }
                    self.utf8_carry[..rem.len()].copy_from_slice(rem);
                    self.utf8_carry_len = rem.len();
                    offset = chunk.len();
                }
            }
        }
        Ok(progress)
    }

    fn feed_utf8_str(
        &mut self,
        text: &str,
        progress: &mut SseFeedProgress,
    ) -> Result<(), AiProtocolError> {
        let mut start = 0usize;
        let bytes = text.as_bytes();
        for (idx, &b) in bytes.iter().enumerate() {
            if b == b'\n' {
                let seg = &text[start..idx];
                self.append_line_fragment(seg)?;
                if self.line_buf.ends_with('\r') {
                    self.line_buf.pop();
                }
                let line = std::mem::take(&mut self.line_buf);
                self.process_line(&line, progress)?;
                start = idx + 1;
            }
        }
        if start < text.len() {
            self.append_line_fragment(&text[start..])?;
        }
        Ok(())
    }

    fn append_line_fragment(&mut self, seg: &str) -> Result<(), AiProtocolError> {
        if !push_str_bounded_cap(&mut self.line_buf, seg, AI_SSE_MAX_LINE_BYTES) {
            return Err(AiProtocolError::SseLineTooLarge {
                max: AI_SSE_MAX_LINE_BYTES,
            });
        }
        Ok(())
    }

    fn record_comment_or_empty(&mut self) -> Result<(), AiProtocolError> {
        self.consecutive_comments_or_empty += 1;
        self.total_comments_or_empty += 1;
        if self.consecutive_comments_or_empty > AI_SSE_MAX_CONSECUTIVE_COMMENTS
            || self.total_comments_or_empty > AI_SSE_MAX_TOTAL_COMMENTS
        {
            return Err(AiProtocolError::SseCommentFlood);
        }
        Ok(())
    }

    fn process_line(
        &mut self,
        line: &str,
        progress: &mut SseFeedProgress,
    ) -> Result<(), AiProtocolError> {
        if line.is_empty() {
            if !self.has_event_data {
                self.record_comment_or_empty()?;
                return Ok(());
            }
            let payload = std::mem::take(&mut self.event_data_buf);
            self.has_event_data = false;
            self.dispatch_event(&payload, progress)?;
            return Ok(());
        }

        if line.starts_with(':') {
            self.record_comment_or_empty()?;
            return Ok(());
        }

        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };

        if field == "data" {
            let add_sep = usize::from(self.has_event_data);
            let new_len = self
                .event_data_buf
                .len()
                .checked_add(add_sep)
                .and_then(|v| v.checked_add(value.len()))
                .ok_or(AiProtocolError::SseEventTooLarge {
                    max: AI_SSE_MAX_EVENT_BYTES,
                })?;
            if new_len > AI_SSE_MAX_EVENT_BYTES {
                return Err(AiProtocolError::SseEventTooLarge {
                    max: AI_SSE_MAX_EVENT_BYTES,
                });
            }
            if self.has_event_data {
                let _ =
                    push_str_bounded_cap(&mut self.event_data_buf, "\n", AI_SSE_MAX_EVENT_BYTES);
            }
            if !push_str_bounded_cap(&mut self.event_data_buf, value, AI_SSE_MAX_EVENT_BYTES) {
                return Err(AiProtocolError::SseEventTooLarge {
                    max: AI_SSE_MAX_EVENT_BYTES,
                });
            }
            self.has_event_data = true;
        }
        Ok(())
    }

    fn dispatch_event(
        &mut self,
        payload: &str,
        progress: &mut SseFeedProgress,
    ) -> Result<(), AiProtocolError> {
        self.event_count += 1;
        if self.event_count > AI_SSE_MAX_EVENTS {
            return Err(AiProtocolError::SseEventsExceeded {
                max: AI_SSE_MAX_EVENTS,
            });
        }

        if payload == "[DONE]" {
            self.saw_done = true;
            progress.saw_done = true;
            progress.substantial_progress = true;
            self.consecutive_comments_or_empty = 0;
            return Ok(());
        }

        if self.saw_done {
            return Err(AiProtocolError::ConflictingPostStopChunk);
        }

        validate_bounded_json(payload.as_bytes())?;
        let chunk: SseChunkWire = serde_json::from_str(payload)
            .map_err(|_| AiProtocolError::TypeMismatch("unexpected SSE chunk schema"))?;

        let Some(first) = chunk.choices.0 else {
            return Ok(());
        };
        if first.delta.tool_calls.is_some() || first.delta.function_call.is_some() {
            return Err(AiProtocolError::ToolCallsDisallowed);
        }

        if let Some(content) = first.delta.content
            && !content.is_empty()
        {
            if self.finish_reason.as_deref() == Some("stop") {
                return Err(AiProtocolError::ConflictingPostStopChunk);
            }
            if !push_str_bounded_cap(&mut self.output, &content, self.max_output_bytes) {
                return Err(AiProtocolError::OutputTooLarge {
                    max: self.max_output_bytes,
                });
            }
            progress.appended_bytes += content.len();
            progress.substantial_progress = true;
            self.consecutive_comments_or_empty = 0;
        }

        if let Some(reason) = first.finish_reason {
            if let Some(ref existing) = self.finish_reason {
                if existing != &reason {
                    return Err(AiProtocolError::ConflictingPostStopChunk);
                }
            } else {
                self.finish_reason = Some(reason);
                progress.substantial_progress = true;
                self.consecutive_comments_or_empty = 0;
            }
        }

        Ok(())
    }

    pub fn finish_eof(mut self) -> Result<ParsedCompletion, AiProtocolError> {
        if self.utf8_carry_len > 0 {
            return Err(AiProtocolError::InvalidUtf8);
        }
        if !self.line_buf.is_empty() {
            if self.line_buf.ends_with('\r') {
                self.line_buf.pop();
            }
            let line = std::mem::take(&mut self.line_buf);
            let mut progress = SseFeedProgress::default();
            self.process_line(&line, &mut progress)?;
        }
        if self.has_event_data {
            let payload = std::mem::take(&mut self.event_data_buf);
            self.has_event_data = false;
            let mut progress = SseFeedProgress::default();
            self.dispatch_event(&payload, &mut progress)?;
        }

        match self.finish_reason {
            Some(ref r) if r == "stop" && self.saw_done => {
                self.output.shrink_to_fit();
                Ok(ParsedCompletion {
                    content: self.output,
                    finish_reason: "stop".to_owned(),
                })
            }
            Some(ref r) if r != "stop" => Err(AiProtocolError::IncompleteFinishReason(
                AiFinishReasonKind::classify(r),
            )),
            _ => Err(AiProtocolError::IncompleteStreamEof),
        }
    }
}
