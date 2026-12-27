// SPDX-License-Identifier: Apache-2.0
#![forbid(unsafe_code)]

//! Platform-independent document storage and edit transactions.

pub mod diff;
mod document;
pub mod markdown;
pub mod markdown_edit;
pub mod markdown_export;
pub mod mermaid;
pub mod multicursor;
pub mod ops;
pub mod outline;
pub mod phase4_extras;
mod position;
mod rectangle;
pub mod search;
pub mod syntax;
pub mod vi;
pub mod vi_parse;
pub mod vi_plan;

pub use document::{
    Anchor, AnchorAffinity, Applied, Change, Document, DocumentId, Edit, HistoryLimits,
    HistoryUsage, PreparedEdit, PreparedReplay, ReplayInput, Revision, Selection, Snapshot,
    Transaction, UndoBudget,
};
pub use ops::{LineOp, TextTransform};
pub use position::{BytePos, Column, LineIndex, ScalarPos, Utf16Pos};
pub use rectangle::Rectangle;
pub use search::{
    ExtractMode, ExtractedLine, LineExtractResult, SearchError, SearchMatch, SearchOptions,
    SearchQuery, SearchScanResult,
};
pub use syntax::{CustomHighlightRule, FileType, HighlightSpan, TokenKind};

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditError {
    OutOfBounds,
    InvalidRange,
    NotScalarBoundary,
    SplitCrLf,
    NotGraphemeBoundary,
    ConflictingEdits,
    StaleRevision,
    ReadOnly,
    RevisionLimit,
    InvalidRectangle,
    InvalidTabWidth,
    SizeLimit,
    /// Phase 8-8-6: a background preparation was cancelled before it finished.
    Cancelled,
}

impl fmt::Display for EditError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str(match self {
            Self::OutOfBounds => "document position is out of bounds",
            Self::InvalidRange => "range starts after its end",
            Self::NotScalarBoundary => "position splits a Unicode scalar",
            Self::SplitCrLf => "position splits a CRLF line ending",
            Self::NotGraphemeBoundary => "position splits a grapheme cluster",
            Self::ConflictingEdits => "edits must describe distinct ranges",
            Self::StaleRevision => "revision does not identify the expected document state",
            Self::ReadOnly => "document is read-only",
            Self::RevisionLimit => "document revision limit reached",
            Self::InvalidRectangle => "rectangle rows, columns, or replacement rows are invalid",
            Self::InvalidTabWidth => "tab width must be nonzero",
            Self::SizeLimit => "operation exceeds the supported size",
            Self::Cancelled => "operation was cancelled",
        })
    }
}

impl std::error::Error for EditError {}
