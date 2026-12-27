//! Phase 7 large-file sparse-indexed viewport reader, streaming cancellable search, and log tail follower.
//!
//! Design contract (`ENG-02` / `S63` / `IO-01`):
//! - Never loads 1 GiB+ files into a single `String` or `Vec<u8>`.
//! - Uses positioned reads (`FileExt::read_at` on Unix, seek+read fallback) with a bounded LRU window cache.
//! - Slices giant single lines (e.g., 256 MiB) into bounded `LineSegment`s so layout, highlight, and copy
//!   never materialize the full line implicitly.
//! - Carries multibyte / UTF-16 surrogate / ISO-2022-JP escape state / CRLF cleanly across chunk boundaries.
//! - Preserves invalid/truncated byte sequences without silent destruction.

use crate::codec::{DecodedText, Encoding, detect};
use crate::os_meta::{self, OsMetadata as Metadata};
use encoding_rs::{EUC_JP, ISO_2022_JP, SHIFT_JIS, UTF_16BE, UTF_16LE};
use std::collections::VecDeque;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

#[cfg(unix)]
use std::os::unix::fs::{FileExt, MetadataExt};

pub const DEFAULT_MAX_EDITABLE_BYTES: u64 = 64 * 1024 * 1024; // 64 MiB
pub const DEFAULT_VIEWPORT_WINDOW_BYTES: usize = 128 * 1024; // 128 KiB
pub const DEFAULT_MAX_LINE_SEGMENT_BYTES: usize = 8 * 1024; // 8 KiB per rendered line segment
pub const DEFAULT_INDEX_STRIDE_BYTES: u64 = 1024 * 1024; // 1 MiB sparse checkpoint stride
pub const DEFAULT_MAX_CACHED_WINDOWS: usize = 16; // 2 MiB max window cache
pub const DEFAULT_MAX_SEARCH_MATCHES: usize = 10_000;
pub const DEFAULT_MAX_SEARCH_MEMORY_BYTES: usize = 16 * 1024 * 1024; // 16 MiB cap for search results

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LargeFileLimits {
    pub max_editable_bytes: u64,
    pub viewport_window_bytes: usize,
    pub max_line_segment_bytes: usize,
    pub index_stride_bytes: u64,
    pub max_cached_windows: usize,
}

impl Default for LargeFileLimits {
    fn default() -> Self {
        Self {
            max_editable_bytes: DEFAULT_MAX_EDITABLE_BYTES,
            viewport_window_bytes: DEFAULT_VIEWPORT_WINDOW_BYTES,
            max_line_segment_bytes: DEFAULT_MAX_LINE_SEGMENT_BYTES,
            index_stride_bytes: DEFAULT_INDEX_STRIDE_BYTES,
            max_cached_windows: DEFAULT_MAX_CACHED_WINDOWS,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LargeFileOpenMode {
    /// File size is within `max_editable_bytes` and safe for Rope editing.
    Editable,
    /// File exceeds `max_editable_bytes` or was explicitly opened read-only.
    ReadOnlyLargeView,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileIdentity {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub modified: Option<SystemTime>,
}

impl FileIdentity {
    pub fn from_metadata(meta: &Metadata) -> Self {
        let (dev, ino) = (meta.dev(), meta.ino());
        Self {
            dev,
            ino,
            size: meta.len(),
            modified: meta.modified().ok(),
        }
    }
}

#[derive(Debug)]
pub enum LargeFileError {
    Io(io::Error),
    NotRegularFile,
    ExceedsEditBudget { size: u64, limit: u64 },
    InvalidBytesForSafeEdit { encoding: Encoding },
    Cancelled,
}

impl fmt::Display for LargeFileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::NotRegularFile => write!(f, "target is not a regular file"),
            Self::ExceedsEditBudget { size, limit } => {
                write!(
                    f,
                    "file size {size} bytes exceeds editable budget {limit} bytes"
                )
            }
            Self::InvalidBytesForSafeEdit { encoding } => {
                write!(
                    f,
                    "file contains invalid or truncated {encoding:?} byte sequences; kept read-only to prevent silent corruption"
                )
            }
            Self::Cancelled => write!(f, "operation cancelled"),
        }
    }
}

impl std::error::Error for LargeFileError {}

impl From<io::Error> for LargeFileError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IndexCheckpoint {
    pub byte_offset: u64,
    pub line_index: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IndexProgress {
    pub indexed_bytes: u64,
    pub total_bytes: u64,
    pub total_lines: u64,
    pub complete: bool,
    pub cancelled: bool,
}

#[derive(Clone, Debug)]
pub struct SparseLineIndex {
    pub checkpoints: Vec<IndexCheckpoint>,
    pub indexed_bytes: u64,
    pub total_bytes: u64,
    pub total_lines: u64,
    pub complete: bool,
    pub cancelled: bool,
}

impl SparseLineIndex {
    pub fn empty(total_bytes: u64) -> Self {
        Self {
            checkpoints: vec![IndexCheckpoint {
                byte_offset: 0,
                line_index: 0,
            }],
            indexed_bytes: 0,
            total_bytes,
            total_lines: 0,
            complete: total_bytes == 0,
            cancelled: false,
        }
    }

    /// Returns the nearest checkpoint at or before `target_line`.
    pub fn checkpoint_for_line(&self, target_line: u64) -> IndexCheckpoint {
        let idx = self
            .checkpoints
            .partition_point(|cp| cp.line_index <= target_line);
        self.checkpoints[idx.saturating_sub(1)]
    }

    /// Returns the nearest checkpoint at or before `target_byte`.
    pub fn checkpoint_for_byte(&self, target_byte: u64) -> IndexCheckpoint {
        let idx = self
            .checkpoints
            .partition_point(|cp| cp.byte_offset <= target_byte);
        self.checkpoints[idx.saturating_sub(1)]
    }
}

/// A bounded slice of a single logical line (safe even for 256 MiB single-line files).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LineSegment {
    pub line_index: u64,
    pub byte_start: u64,
    pub byte_end: u64,
    pub text: String,
    pub has_invalid_bytes: bool,
    pub truncated_prefix: bool,
    pub truncated_suffix: bool,
}

/// Viewport snapshot returned by [`LargeFileView::read_viewport`].
#[derive(Clone, Debug)]
pub struct ViewportSlice {
    pub start_byte: u64,
    pub end_byte: u64,
    pub lines: Vec<LineSegment>,
    pub has_more_below: bool,
}

/// Sparse-indexed, bounded-memory viewer for 1 GiB+ files and 256 MiB+ single lines.
pub struct LargeFileView {
    path: PathBuf,
    file: File,
    comparison_baseline: Option<Metadata>,
    comparison_observation: Option<crate::large_compare::FileObservation>,
    identity: FileIdentity,
    encoding: Encoding,
    open_mode: LargeFileOpenMode,
    limits: LargeFileLimits,
    index: SparseLineIndex,
    window_cache: VecDeque<(u64, Arc<[u8]>)>,
    bom_bytes: usize,
}

impl LargeFileView {
    /// Opens `path` using only a bounded initial 64 KiB header sample (never reads the full file).
    pub fn open(
        path: impl AsRef<Path>,
        explicit_encoding: Option<Encoding>,
        force_read_only: bool,
        limits: LargeFileLimits,
    ) -> Result<Self, LargeFileError> {
        let path = path.as_ref().to_path_buf();
        // Phase 8-6-NAS-FREEZE: no I/O on a path under a known network mount.
        crate::mount::refuse_known_network(&path)?;
        let file = File::open(&path)?;
        Self::from_file(
            path,
            file,
            explicit_encoding,
            force_read_only,
            limits,
            false,
        )
    }

    pub fn open_comparison(
        path: &Path,
        limits: LargeFileLimits,
    ) -> Result<Self, crate::large_compare::LargeCompareError> {
        let file = crate::large_compare::open_comparison_file(path)?;
        let view =
            Self::from_file(path.to_path_buf(), file, None, true, limits, true).map_err(|err| {
                match err {
                    LargeFileError::Io(err) => err.into(),
                    _ => crate::large_compare::LargeCompareError::Changed,
                }
            })?;
        view.check_comparison_file()?;
        Ok(view)
    }

    fn from_file(
        path: PathBuf,
        file: File,
        explicit_encoding: Option<Encoding>,
        force_read_only: bool,
        limits: LargeFileLimits,
        comparison: bool,
    ) -> Result<Self, LargeFileError> {
        let meta = os_meta::file_metadata(&file)?;
        if !meta.is_file() {
            return Err(LargeFileError::NotRegularFile);
        }
        let identity = FileIdentity::from_metadata(&meta);

        // Read bounded 64 KiB sample for encoding detection.
        let sample_len = (identity.size as usize).min(64 * 1024);
        let mut sample = vec![0u8; sample_len];
        let mut read_total = 0usize;
        while read_total < sample_len {
            let n = read_at_portable(&file, read_total as u64, &mut sample[read_total..])?;
            if n == 0 {
                break;
            }
            read_total += n;
        }
        sample.truncate(read_total);

        let encoding = match explicit_encoding {
            Some(enc) => enc,
            None => detect(&sample).suggested,
        };
        let bom_bytes = bom_length(encoding, &sample);

        let open_mode = if force_read_only || identity.size > limits.max_editable_bytes {
            LargeFileOpenMode::ReadOnlyLargeView
        } else {
            LargeFileOpenMode::Editable
        };

        let index = SparseLineIndex::empty(identity.size);
        let comparison_observation =
            comparison.then(|| crate::large_compare::FileObservation::from_metadata(&meta));
        Ok(Self {
            path,
            file,
            comparison_baseline: comparison.then_some(meta),
            comparison_observation,
            identity,
            encoding,
            open_mode,
            limits,
            index,
            window_cache: VecDeque::with_capacity(limits.max_cached_windows),
            bom_bytes,
        })
    }

    fn check_comparison_file(&self) -> Result<(), crate::large_compare::LargeCompareError> {
        use crate::large_compare::{LargeCompareError, same_observation};
        let baseline = self
            .comparison_baseline
            .as_ref()
            .ok_or(LargeCompareError::Changed)?;
        let current = os_meta::symlink_metadata(&self.path).map_err(|err| match err.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => LargeCompareError::Changed,
            _ => err.into(),
        })?;
        if same_observation(baseline, &current)
            && same_observation(baseline, &os_meta::file_metadata(&self.file)?)
        {
            Ok(())
        } else {
            Err(LargeCompareError::Changed)
        }
    }

    pub fn read_comparison_viewport(
        &mut self,
        start_byte: u64,
        max_lines: usize,
    ) -> Result<ViewportSlice, crate::large_compare::LargeCompareError> {
        self.check_comparison_file()?;
        let slice = self
            .read_viewport(start_byte, max_lines)
            .map_err(|err| match err {
                LargeFileError::Io(err) => err.into(),
                _ => crate::large_compare::LargeCompareError::Changed,
            })?;
        self.check_comparison_file()?;
        Ok(slice)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn identity(&self) -> FileIdentity {
        self.identity
    }

    /// Observation captured when this comparison view was opened. Preview and
    /// compare workers share it so their generation checks describe one object.
    pub fn comparison_observation(&self) -> Option<crate::large_compare::FileObservation> {
        self.comparison_observation
    }

    pub fn file_size(&self) -> u64 {
        self.identity.size
    }

    pub fn encoding(&self) -> Encoding {
        self.encoding
    }

    pub fn open_mode(&self) -> LargeFileOpenMode {
        self.open_mode
    }

    pub fn limits(&self) -> LargeFileLimits {
        self.limits
    }

    pub fn index(&self) -> &SparseLineIndex {
        &self.index
    }

    pub fn cached_window_bytes(&self) -> usize {
        self.window_cache.iter().map(|(_, buf)| buf.len()).sum()
    }

    /// Releases cached windows (e.g., on tab close or memory pressure).
    pub fn clear_cache(&mut self) {
        self.window_cache.clear();
    }

    /// Builds the sparse line-offset index streaming in a fixed 256 KiB buffer.
    /// Respects `cancel` cooperatively on every chunk and never allocates proportional to file size.
    pub fn build_sparse_index<F>(
        &mut self,
        cancel: &AtomicBool,
        mut on_progress: F,
    ) -> Result<IndexProgress, LargeFileError>
    where
        F: FnMut(IndexProgress),
    {
        let total_bytes = self.identity.size;
        let stride = self.limits.index_stride_bytes.max(4096);
        let mut checkpoints = vec![IndexCheckpoint {
            byte_offset: self.bom_bytes as u64,
            line_index: 0,
        }];
        if total_bytes <= self.bom_bytes as u64 {
            self.index = SparseLineIndex {
                checkpoints,
                indexed_bytes: total_bytes,
                total_bytes,
                total_lines: 0,
                complete: true,
                cancelled: false,
            };
            let prog = IndexProgress {
                indexed_bytes: total_bytes,
                total_bytes,
                total_lines: 0,
                complete: true,
                cancelled: false,
            };
            on_progress(prog);
            return Ok(prog);
        }

        let is_utf16 = matches!(self.encoding, Encoding::Utf16Le | Encoding::Utf16Be);
        let utf16_be = self.encoding == Encoding::Utf16Be;
        let mut buf = vec![0u8; 256 * 1024];
        let mut offset = self.bom_bytes as u64;
        let mut line_index: u64 = 0;
        let mut next_checkpoint_byte = offset.saturating_add(stride);
        let mut pending_cr = false;
        let mut leftover_utf16_byte: Option<u8> = None;

        while offset < total_bytes {
            if cancel.load(Ordering::Relaxed) {
                self.index = SparseLineIndex {
                    checkpoints,
                    indexed_bytes: offset,
                    total_bytes,
                    total_lines: line_index,
                    complete: false,
                    cancelled: true,
                };
                let prog = IndexProgress {
                    indexed_bytes: offset,
                    total_bytes,
                    total_lines: line_index,
                    complete: false,
                    cancelled: true,
                };
                on_progress(prog);
                return Ok(prog);
            }

            let to_read = ((total_bytes - offset) as usize).min(buf.len());
            let n = read_at_portable(&self.file, offset, &mut buf[..to_read])?;
            if n == 0 {
                break;
            }
            let chunk = &buf[..n];

            if is_utf16 {
                let mut i = 0usize;
                if let Some(prev) = leftover_utf16_byte.take()
                    && !chunk.is_empty()
                {
                    let unit = if utf16_be {
                        u16::from_be_bytes([prev, chunk[0]])
                    } else {
                        u16::from_le_bytes([prev, chunk[0]])
                    };
                    i = 1;
                    let after_unit = offset + 1;
                    process_code_unit(
                        unit,
                        after_unit,
                        &mut pending_cr,
                        &mut line_index,
                        &mut next_checkpoint_byte,
                        stride,
                        &mut checkpoints,
                    );
                }
                while i + 1 < chunk.len() {
                    let unit = if utf16_be {
                        u16::from_be_bytes([chunk[i], chunk[i + 1]])
                    } else {
                        u16::from_le_bytes([chunk[i], chunk[i + 1]])
                    };
                    let after_unit = offset + (i as u64) + 2;
                    process_code_unit(
                        unit,
                        after_unit,
                        &mut pending_cr,
                        &mut line_index,
                        &mut next_checkpoint_byte,
                        stride,
                        &mut checkpoints,
                    );
                    i += 2;
                }
                if i < chunk.len() {
                    leftover_utf16_byte = Some(chunk[i]);
                }
            } else {
                for (i, &b) in chunk.iter().enumerate() {
                    let after_byte = offset + (i as u64) + 1;
                    process_code_unit(
                        u16::from(b),
                        after_byte,
                        &mut pending_cr,
                        &mut line_index,
                        &mut next_checkpoint_byte,
                        stride,
                        &mut checkpoints,
                    );
                }
            }

            offset += n as u64;
            on_progress(IndexProgress {
                indexed_bytes: offset,
                total_bytes,
                total_lines: line_index,
                complete: false,
                cancelled: false,
            });
        }

        if pending_cr {
            line_index += 1;
        }
        // If file ends with non-empty content after last newline, total_lines is line_index + 1.
        let final_lines = if total_bytes > self.bom_bytes as u64 {
            line_index + 1
        } else {
            0
        };

        self.index = SparseLineIndex {
            checkpoints,
            indexed_bytes: offset,
            total_bytes,
            total_lines: final_lines,
            complete: true,
            cancelled: false,
        };
        let prog = IndexProgress {
            indexed_bytes: offset,
            total_bytes,
            total_lines: final_lines,
            complete: true,
            cancelled: false,
        };
        on_progress(prog);
        Ok(prog)
    }

    /// Reads a bounded viewport starting near `start_byte` (clamped and aligned for UTF-16).
    /// Each returned `LineSegment` is capped at `limits.max_line_segment_bytes`, guaranteeing
    /// safe bounded memory even on a 256 MiB single-line file.
    pub fn read_viewport(
        &mut self,
        start_byte: u64,
        max_lines: usize,
    ) -> Result<ViewportSlice, LargeFileError> {
        let start_byte = self.align_offset(start_byte.max(self.bom_bytes as u64));
        if start_byte >= self.identity.size || max_lines == 0 {
            return Ok(ViewportSlice {
                start_byte,
                end_byte: start_byte,
                lines: Vec::new(),
                has_more_below: false,
            });
        }

        let window = self.read_cached_window(start_byte)?;
        let rel_start = (start_byte - self.window_base(start_byte)) as usize;
        let slice = &window[rel_start.min(window.len())..];

        let max_seg = self.limits.max_line_segment_bytes.max(64);
        let cp = self.index.checkpoint_for_byte(start_byte);
        let mut current_line = cp.line_index;

        let mut lines = Vec::with_capacity(max_lines.min(128));
        let mut pos = 0usize;
        let is_utf16 = matches!(self.encoding, Encoding::Utf16Le | Encoding::Utf16Be);
        let step = if is_utf16 { 2 } else { 1 };
        let utf16_be = self.encoding == Encoding::Utf16Be;

        while pos < slice.len() && lines.len() < max_lines {
            let line_rel_start = pos;
            let mut found_eol = false;
            let mut eol_bytes = 0usize;
            let scan_limit = (line_rel_start + max_seg).min(slice.len());

            while pos + step <= scan_limit {
                let unit = if is_utf16 {
                    if utf16_be {
                        u16::from_be_bytes([slice[pos], slice[pos + 1]])
                    } else {
                        u16::from_le_bytes([slice[pos], slice[pos + 1]])
                    }
                } else {
                    u16::from(slice[pos])
                };
                if unit == u16::from(b'\n') {
                    found_eol = true;
                    eol_bytes = step;
                    break;
                } else if unit == u16::from(b'\r') {
                    found_eol = true;
                    if pos + 2 * step <= slice.len() {
                        let next_unit = if is_utf16 {
                            if utf16_be {
                                u16::from_be_bytes([slice[pos + 2], slice[pos + 3]])
                            } else {
                                u16::from_le_bytes([slice[pos + 2], slice[pos + 3]])
                            }
                        } else {
                            u16::from(slice[pos + 1])
                        };
                        eol_bytes = if next_unit == u16::from(b'\n') {
                            2 * step
                        } else {
                            step
                        };
                    } else {
                        eol_bytes = step;
                    }
                    break;
                }
                pos += step;
            }

            let raw_end = if found_eol { pos } else { scan_limit };
            // Avoid splitting a UTF-8 multibyte sequence at the segment boundary.
            let safe_end =
                if !found_eol && matches!(self.encoding, Encoding::Utf8 | Encoding::Utf8Bom) {
                    trim_incomplete_utf8_tail(&slice[line_rel_start..raw_end]) + line_rel_start
                } else {
                    raw_end
                };
            let raw_segment = &slice[line_rel_start..safe_end];
            let (decoded, has_invalid) = decode_chunk_lossless_flag(self.encoding, raw_segment);
            let abs_start = start_byte + line_rel_start as u64;
            let abs_end = start_byte + safe_end as u64;
            let truncated_suffix = !found_eol && abs_end < self.identity.size;

            lines.push(LineSegment {
                line_index: current_line,
                byte_start: abs_start,
                byte_end: abs_end,
                text: decoded,
                has_invalid_bytes: has_invalid,
                truncated_prefix: false,
                truncated_suffix,
            });

            if found_eol {
                pos += eol_bytes;
                current_line += 1;
            } else {
                // Giant single line exceeded `max_line_segment_bytes`: stop after returning the bounded segment.
                pos = safe_end;
                break;
            }
        }

        let end_byte = start_byte + pos as u64;
        Ok(ViewportSlice {
            start_byte,
            end_byte,
            lines,
            has_more_below: end_byte < self.identity.size,
        })
    }

    /// Reads a horizontal segment of a giant single line starting at `byte_offset`,
    /// bounded strictly to `max_bytes.min(limits.max_line_segment_bytes)`.
    pub fn read_line_segment(
        &mut self,
        line_index: u64,
        line_byte_start: u64,
        segment_offset: u64,
        max_bytes: usize,
    ) -> Result<LineSegment, LargeFileError> {
        let cap = max_bytes.min(self.limits.max_line_segment_bytes).max(64);
        let abs_start = self.align_offset(line_byte_start.saturating_add(segment_offset));
        if abs_start >= self.identity.size {
            return Ok(LineSegment {
                line_index,
                byte_start: abs_start,
                byte_end: abs_start,
                text: String::new(),
                has_invalid_bytes: false,
                truncated_prefix: segment_offset > 0,
                truncated_suffix: false,
            });
        }
        let mut raw = vec![0u8; cap.min((self.identity.size - abs_start) as usize)];
        let n = read_at_portable(&self.file, abs_start, &mut raw)?;
        raw.truncate(n);

        // Stop at first newline if present inside this segment.
        let mut end = raw.len();
        let mut hit_eol = false;
        if matches!(self.encoding, Encoding::Utf16Le | Encoding::Utf16Be) {
            let be = self.encoding == Encoding::Utf16Be;
            let mut i = 0;
            while i + 1 < raw.len() {
                let u = if be {
                    u16::from_be_bytes([raw[i], raw[i + 1]])
                } else {
                    u16::from_le_bytes([raw[i], raw[i + 1]])
                };
                if u == u16::from(b'\n') || u == u16::from(b'\r') {
                    end = i;
                    hit_eol = true;
                    break;
                }
                i += 2;
            }
        } else if let Some(pos) = raw.iter().position(|&b| b == b'\n' || b == b'\r') {
            end = pos;
            hit_eol = true;
        }
        let safe_end = if !hit_eol && matches!(self.encoding, Encoding::Utf8 | Encoding::Utf8Bom) {
            trim_incomplete_utf8_tail(&raw[..end])
        } else {
            end
        };
        let (text, has_invalid) = decode_chunk_lossless_flag(self.encoding, &raw[..safe_end]);
        let abs_end = abs_start + safe_end as u64;
        Ok(LineSegment {
            line_index,
            byte_start: abs_start,
            byte_end: abs_end,
            text,
            has_invalid_bytes: has_invalid,
            truncated_prefix: segment_offset > 0,
            truncated_suffix: !hit_eol && abs_end < self.identity.size,
        })
    }

    /// Promotes a file within `max_editable_bytes` to a full decoded `DecodedText` for Rope editing.
    /// Rejects files exceeding `max_editable_bytes` or containing invalid byte sequences so editing
    /// never silently corrupts bytes or blows up memory.
    pub fn try_promote_to_editable(&self) -> Result<DecodedText, LargeFileError> {
        if self.identity.size > self.limits.max_editable_bytes {
            return Err(LargeFileError::ExceedsEditBudget {
                size: self.identity.size,
                limit: self.limits.max_editable_bytes,
            });
        }
        let mut bytes = Vec::with_capacity(self.identity.size as usize);
        let mut f = File::open(&self.path)?;
        f.read_to_end(&mut bytes)?;
        let decoded = DecodedText::decode(bytes, Some(self.encoding));
        if decoded.first_invalid_byte().is_some() {
            return Err(LargeFileError::InvalidBytesForSafeEdit {
                encoding: self.encoding,
            });
        }
        Ok(decoded)
    }

    fn window_base(&self, offset: u64) -> u64 {
        let win = self.limits.viewport_window_bytes.max(4096) as u64;
        (offset / win) * win
    }

    fn align_offset(&self, offset: u64) -> u64 {
        if matches!(self.encoding, Encoding::Utf16Le | Encoding::Utf16Be) {
            let bom = self.bom_bytes as u64;
            if offset <= bom {
                bom
            } else {
                bom + ((offset - bom) & !1u64)
            }
        } else {
            offset
        }
    }

    fn read_cached_window(&mut self, offset: u64) -> Result<Arc<[u8]>, LargeFileError> {
        let base = self.window_base(offset);
        if let Some(pos) = self.window_cache.iter().position(|(b, _)| *b == base) {
            let entry = self.window_cache.remove(pos).expect("valid cache index");
            let data = Arc::clone(&entry.1);
            self.window_cache.push_back(entry);
            return Ok(data);
        }
        let win_size = self.limits.viewport_window_bytes.max(4096);
        let to_read = ((self.identity.size.saturating_sub(base)) as usize).min(win_size);
        let mut buf = vec![0u8; to_read];
        let mut total = 0usize;
        while total < to_read {
            let n = read_at_portable(&self.file, base + total as u64, &mut buf[total..])?;
            if n == 0 {
                break;
            }
            total += n;
        }
        buf.truncate(total);
        let arc: Arc<[u8]> = Arc::from(buf);
        if self.window_cache.len() >= self.limits.max_cached_windows.max(1) {
            self.window_cache.pop_front();
        }
        self.window_cache.push_back((base, Arc::clone(&arc)));
        Ok(arc)
    }
}

/// Decodes a file completely by streaming chunks of `chunk_bytes` and carrying encoding/CRLF state
/// across chunk boundaries, returning `(decoded_text, had_invalid_bytes)`.
/// Used to verify exact parity between streaming chunked decode and full-file decode across all encodings.
pub fn decode_file_streaming(
    path: &Path,
    encoding: Encoding,
    chunk_bytes: usize,
) -> io::Result<(String, bool)> {
    let mut file = File::open(path)?;
    let chunk_size = chunk_bytes.max(16);
    let mut buf = vec![0u8; chunk_size];
    let mut out = String::new();
    let mut had_errors = false;
    let mut first_chunk = true;

    match encoding {
        Encoding::Ascii | Encoding::Utf8 | Encoding::Utf8Bom => {
            let mut carry: Vec<u8> = Vec::new();
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                let mut slice = &buf[..n];
                if first_chunk {
                    first_chunk = false;
                    if encoding == Encoding::Utf8Bom && slice.starts_with(&[0xEF, 0xBB, 0xBF]) {
                        slice = &slice[3..];
                    }
                }
                carry.extend_from_slice(slice);
                let valid_end = trim_incomplete_utf8_tail(&carry);
                let (decoded, inv) =
                    decode_utf8_or_ascii(&carry[..valid_end], encoding == Encoding::Ascii);
                out.push_str(&decoded);
                had_errors |= inv;
                carry.drain(..valid_end);
            }
            if !carry.is_empty() {
                let (decoded, inv) = decode_utf8_or_ascii(&carry, encoding == Encoding::Ascii);
                out.push_str(&decoded);
                had_errors |= inv;
            }
        }
        Encoding::Utf16Le | Encoding::Utf16Be => {
            let enc = if encoding == Encoding::Utf16Le {
                UTF_16LE
            } else {
                UTF_16BE
            };
            let mut decoder = enc.new_decoder_without_bom_handling();
            let mut tmp = String::new();
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                let mut slice = &buf[..n];
                if first_chunk {
                    first_chunk = false;
                    let bom = if encoding == Encoding::Utf16Le {
                        [0xFF, 0xFE]
                    } else {
                        [0xFE, 0xFF]
                    };
                    if slice.starts_with(&bom) {
                        slice = &slice[2..];
                    }
                }
                stream_decode_into(
                    &mut decoder,
                    slice,
                    false,
                    &mut tmp,
                    &mut out,
                    &mut had_errors,
                );
            }
            stream_decode_into(&mut decoder, &[], true, &mut tmp, &mut out, &mut had_errors);
        }
        Encoding::ShiftJis | Encoding::Cp932 | Encoding::EucJp | Encoding::Iso2022Jp => {
            let enc = match encoding {
                Encoding::ShiftJis | Encoding::Cp932 => SHIFT_JIS,
                Encoding::EucJp => EUC_JP,
                Encoding::Iso2022Jp => ISO_2022_JP,
                _ => unreachable!(),
            };
            let mut decoder = enc.new_decoder_without_bom_handling();
            let mut tmp = String::new();
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                stream_decode_into(
                    &mut decoder,
                    &buf[..n],
                    false,
                    &mut tmp,
                    &mut out,
                    &mut had_errors,
                );
            }
            stream_decode_into(&mut decoder, &[], true, &mut tmp, &mut out, &mut had_errors);
        }
    }

    Ok((out, had_errors))
}

fn stream_decode_into(
    decoder: &mut encoding_rs::Decoder,
    input: &[u8],
    last: bool,
    tmp: &mut String,
    out: &mut String,
    had_errors: &mut bool,
) {
    let mut offset = 0usize;
    loop {
        tmp.clear();
        let needed = decoder
            .max_utf8_buffer_length(input.len() - offset)
            .unwrap_or(4096)
            .max(256);
        if tmp.capacity() < needed {
            tmp.reserve(needed - tmp.capacity());
        }
        let (res, read, had_rep) = decoder.decode_to_string(&input[offset..], tmp, last);
        out.push_str(tmp);
        *had_errors |= had_rep;
        offset += read;
        match res {
            encoding_rs::CoderResult::InputEmpty => break,
            encoding_rs::CoderResult::OutputFull => continue,
        }
    }
}

fn decode_utf8_or_ascii(bytes: &[u8], ascii_only: bool) -> (String, bool) {
    if ascii_only {
        let mut inv = false;
        let mut out = String::with_capacity(bytes.len());
        for &b in bytes {
            if b <= 0x7F {
                out.push(b as char);
            } else {
                inv = true;
                out.push('\u{FFFD}');
            }
        }
        (out, inv)
    } else {
        match std::str::from_utf8(bytes) {
            Ok(s) => (s.to_owned(), false),
            Err(_) => (String::from_utf8_lossy(bytes).into_owned(), true),
        }
    }
}

fn decode_chunk_lossless_flag(encoding: Encoding, bytes: &[u8]) -> (String, bool) {
    match encoding {
        Encoding::Ascii => decode_utf8_or_ascii(bytes, true),
        Encoding::Utf8 | Encoding::Utf8Bom => decode_utf8_or_ascii(bytes, false),
        Encoding::Utf16Le => {
            let (s, had_err) = UTF_16LE.decode_without_bom_handling(bytes);
            (s.into_owned(), had_err)
        }
        Encoding::Utf16Be => {
            let (s, had_err) = UTF_16BE.decode_without_bom_handling(bytes);
            (s.into_owned(), had_err)
        }
        Encoding::ShiftJis | Encoding::Cp932 => {
            let (s, had_err) = SHIFT_JIS.decode_without_bom_handling(bytes);
            (s.into_owned(), had_err)
        }
        Encoding::EucJp => {
            let (s, had_err) = EUC_JP.decode_without_bom_handling(bytes);
            (s.into_owned(), had_err)
        }
        Encoding::Iso2022Jp => {
            let (s, had_err) = ISO_2022_JP.decode_without_bom_handling(bytes);
            (s.into_owned(), had_err)
        }
    }
}

fn bom_length(encoding: Encoding, sample: &[u8]) -> usize {
    match encoding {
        Encoding::Utf8Bom if sample.starts_with(&[0xEF, 0xBB, 0xBF]) => 3,
        Encoding::Utf16Le if sample.starts_with(&[0xFF, 0xFE]) => 2,
        Encoding::Utf16Be if sample.starts_with(&[0xFE, 0xFF]) => 2,
        _ => 0,
    }
}

fn trim_incomplete_utf8_tail(bytes: &[u8]) -> usize {
    let len = bytes.len();
    if len == 0 {
        return 0;
    }
    // Walk back up to 3 bytes to check if the tail is an incomplete UTF-8 lead sequence.
    let start = len.saturating_sub(4);
    for i in (start..len).rev() {
        let b = bytes[i];
        if b < 0x80 {
            return len;
        }
        if (b & 0xC0) == 0xC0 {
            let expected = if b & 0xF8 == 0xF0 {
                4
            } else if b & 0xF0 == 0xE0 {
                3
            } else if b & 0xE0 == 0xC0 {
                2
            } else {
                1
            };
            if len - i < expected {
                return i;
            }
            return len;
        }
    }
    len
}

fn process_code_unit(
    unit: u16,
    after_offset: u64,
    pending_cr: &mut bool,
    line_index: &mut u64,
    next_checkpoint_byte: &mut u64,
    stride: u64,
    checkpoints: &mut Vec<IndexCheckpoint>,
) {
    if *pending_cr {
        if unit == u16::from(b'\n') {
            *pending_cr = false;
            *line_index += 1;
            if after_offset >= *next_checkpoint_byte {
                checkpoints.push(IndexCheckpoint {
                    byte_offset: after_offset,
                    line_index: *line_index,
                });
                *next_checkpoint_byte = after_offset.saturating_add(stride);
            }
            return;
        } else {
            *pending_cr = false;
            *line_index += 1;
        }
    }
    if unit == u16::from(b'\n') {
        *line_index += 1;
        if after_offset >= *next_checkpoint_byte {
            checkpoints.push(IndexCheckpoint {
                byte_offset: after_offset,
                line_index: *line_index,
            });
            *next_checkpoint_byte = after_offset.saturating_add(stride);
        }
    } else if unit == u16::from(b'\r') {
        *pending_cr = true;
    }
}

fn read_at_portable(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    #[cfg(unix)]
    {
        file.read_at(buf, offset)
    }
    #[cfg(windows)]
    {
        // Positioned as well: no other reader of the same handle can move it in between.
        std::os::windows::fs::FileExt::seek_read(file, buf, offset)
    }
}

// ============================================================================
// Streaming Cancellable Large-File Search / Grep (§7)
// ============================================================================

pub const DEFAULT_MAX_LINE_SCAN_BYTES: usize = 4 * 1024 * 1024; // 4 MiB per line scan cap
pub const DEFAULT_MULTILINE_EXACT_LIMIT_BYTES: u64 = 16 * 1024 * 1024; // 16 MiB exact multiline cap

#[derive(Clone, Debug)]
pub struct LargeSearchOptions {
    pub is_regex: bool,
    pub case_insensitive: bool,
    pub max_matches: usize,
    pub max_memory_bytes: usize,
    pub chunk_bytes: usize,
    /// Maximum overlap bytes retained across chunk boundaries for multiline literal matches.
    pub overlap_bytes: usize,
    /// Maximum single-line byte length scanned in line-by-line streaming mode.
    pub max_line_scan_bytes: usize,
    /// Maximum file size eligible for exact full-file multiline regex evaluation.
    pub multiline_exact_limit_bytes: u64,
}

impl Default for LargeSearchOptions {
    fn default() -> Self {
        Self {
            is_regex: false,
            case_insensitive: false,
            max_matches: DEFAULT_MAX_SEARCH_MATCHES,
            max_memory_bytes: DEFAULT_MAX_SEARCH_MEMORY_BYTES,
            chunk_bytes: 256 * 1024,
            overlap_bytes: 64 * 1024,
            max_line_scan_bytes: DEFAULT_MAX_LINE_SCAN_BYTES,
            multiline_exact_limit_bytes: DEFAULT_MULTILINE_EXACT_LIMIT_BYTES,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LargeSearchMatch {
    /// Exact start byte offset in the original encoded file.
    pub byte_offset: u64,
    /// Exact byte length in the original encoded file.
    pub byte_len: usize,
    /// 0-based logical line index (LF, CRLF, and CR aware).
    pub line_index: u64,
    pub preview: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SearchCompleteness {
    /// Entire file scanned accurately without hitting caps, cancellation, or concurrent modification.
    Complete,
    /// Cancelled before scanning the full file — unscanned region MUST NOT be reported as "no match".
    Cancelled {
        scanned_bytes: u64,
        total_bytes: u64,
    },
    /// Match count or memory limit reached — unscanned region MUST NOT be reported as "no match".
    LimitReached {
        scanned_bytes: u64,
        total_bytes: u64,
    },
    /// File was modified, truncated, or replaced while scanning.
    FileChangedDuringScan {
        scanned_bytes: u64,
        total_bytes: u64,
    },
    /// A single line exceeded `max_line_scan_bytes`; tail of that line was not scanned.
    PartialLineTooLong {
        scanned_bytes: u64,
        total_bytes: u64,
        line_index: u64,
    },
    /// Multiline regex on a file exceeding `multiline_exact_limit_bytes` cannot be guaranteed complete.
    UnsupportedUnboundedMultilineRegex { reason: String },
}

#[derive(Clone, Debug)]
pub struct LargeSearchResult {
    pub matches: Vec<LargeSearchMatch>,
    pub scanned_bytes: u64,
    pub total_bytes: u64,
    pub completeness: SearchCompleteness,
}

#[derive(Clone, Copy, Debug, Default)]
struct RegexHirProfile {
    can_match_newline: bool,
    has_full_text_anchor: bool,
}

fn inspect_hir(hir: &regex_syntax::hir::Hir, out: &mut RegexHirProfile) {
    use regex_syntax::hir::{Class, HirKind, Look};
    match hir.kind() {
        HirKind::Empty => {}
        HirKind::Literal(lit) => {
            if lit.0.iter().any(|&b| b == b'\n' || b == b'\r') {
                out.can_match_newline = true;
            }
        }
        HirKind::Class(Class::Unicode(u)) => {
            for r in u.ranges() {
                if (r.start() <= '\n' && '\n' <= r.end()) || (r.start() <= '\r' && '\r' <= r.end())
                {
                    out.can_match_newline = true;
                    break;
                }
            }
        }
        HirKind::Class(Class::Bytes(b)) => {
            for r in b.ranges() {
                if (r.start() <= b'\n' && b'\n' <= r.end())
                    || (r.start() <= b'\r' && b'\r' <= r.end())
                {
                    out.can_match_newline = true;
                    break;
                }
            }
        }
        HirKind::Look(look) => {
            if matches!(look, Look::Start | Look::End) {
                out.has_full_text_anchor = true;
            }
        }
        HirKind::Repetition(rep) => inspect_hir(&rep.sub, out),
        HirKind::Capture(cap) => inspect_hir(&cap.sub, out),
        HirKind::Concat(subs) | HirKind::Alternation(subs) => {
            for s in subs {
                inspect_hir(s, out);
            }
        }
    }
}

/// Parses the compiled regex pattern using `regex-syntax` HIR to accurately detect:
/// - Any construct that can match `\n` or `\r` (including `\x0A`, `\u{000A}`, `\u{000D}`,
///   character classes, negated classes, Unicode properties, dotall & scoped flags).
/// - Full-text anchors (`\A`, `\z`) that require whole-file context.
fn analyze_regex_hir(pattern: &str) -> Result<RegexHirProfile, String> {
    let hir = regex_syntax::Parser::new()
        .parse(pattern)
        .map_err(|e| format!("invalid regex: {e}"))?;
    let mut profile = RegexHirProfile::default();
    inspect_hir(&hir, &mut profile);
    Ok(profile)
}

/// Exact mapping from decoded UTF-8 byte offsets within a single decoded buffer to
/// absolute byte offsets in the original encoded file.
#[derive(Clone, Debug)]
struct DecodedMappedBuffer {
    text: String,
    /// Strictly non-decreasing `(decoded_utf8_byte_offset, raw_file_abs_byte_offset)` pairs,
    /// always ending with `(text.len(), raw_end_abs_byte_offset)`.
    /// When `direct_raw_base` is `Some(base)`, `raw = base + decoded` in O(1) without allocating `map`.
    direct_raw_base: Option<u64>,
    map: Vec<(usize, u64)>,
}

impl DecodedMappedBuffer {
    fn raw_offset_for(&self, decoded_pos: usize) -> u64 {
        if let Some(base) = self.direct_raw_base {
            return base + decoded_pos as u64;
        }
        if self.map.is_empty() {
            return 0;
        }
        let idx = self.map.partition_point(|&(d, _)| d < decoded_pos);
        if idx < self.map.len() {
            self.map[idx].1
        } else {
            self.map.last().map(|&(_, r)| r).unwrap_or(0)
        }
    }

    fn raw_range(&self, start: usize, end: usize) -> (u64, usize) {
        let raw_start = self.raw_offset_for(start);
        let raw_end = self.raw_offset_for(end);
        (raw_start, raw_end.saturating_sub(raw_start) as usize)
    }
}

/// Streaming stateful decoder that emits exact `(decoded_char, raw_start_abs, raw_end_abs)`
/// across chunk boundaries for all 9 supported encodings.
struct ExactStreamingDecoder {
    encoding: Encoding,
    ers_decoder: Option<encoding_rs::Decoder>,
    utf8_carry: Vec<u8>,
    utf8_carry_start: u64,
    pending_raw_start: Option<u64>,
}

impl ExactStreamingDecoder {
    fn new(encoding: Encoding) -> Self {
        let ers_decoder = match encoding {
            Encoding::Utf16Le => Some(UTF_16LE.new_decoder_without_bom_handling()),
            Encoding::Utf16Be => Some(UTF_16BE.new_decoder_without_bom_handling()),
            Encoding::ShiftJis | Encoding::Cp932 => {
                Some(SHIFT_JIS.new_decoder_without_bom_handling())
            }
            Encoding::EucJp => Some(EUC_JP.new_decoder_without_bom_handling()),
            Encoding::Iso2022Jp => Some(ISO_2022_JP.new_decoder_without_bom_handling()),
            Encoding::Ascii | Encoding::Utf8 | Encoding::Utf8Bom => None,
        };
        Self {
            encoding,
            ers_decoder,
            utf8_carry: Vec::new(),
            utf8_carry_start: 0,
            pending_raw_start: None,
        }
    }

    /// Feeds raw bytes starting at `chunk_abs_start` and invokes `on_piece(decoded_str, raw_start, raw_end)`.
    fn feed<F>(&mut self, chunk: &[u8], chunk_abs_start: u64, last: bool, mut on_piece: F)
    where
        F: FnMut(&str, u64, u64),
    {
        match self.encoding {
            Encoding::Ascii => {
                if chunk.is_ascii() {
                    if let Ok(s) = std::str::from_utf8(chunk)
                        && !s.is_empty()
                    {
                        on_piece(s, chunk_abs_start, chunk_abs_start + chunk.len() as u64);
                    }
                } else {
                    for (i, &b) in chunk.iter().enumerate() {
                        let pos = chunk_abs_start + i as u64;
                        if b <= 0x7F {
                            let buf = [b];
                            if let Ok(s) = std::str::from_utf8(&buf) {
                                on_piece(s, pos, pos + 1);
                            }
                        } else {
                            on_piece("\u{FFFD}", pos, pos + 1);
                        }
                    }
                }
            }
            Encoding::Utf8 | Encoding::Utf8Bom => {
                // Fast path: no carry and entire chunk is valid UTF-8.
                if self.utf8_carry.is_empty()
                    && (last || trim_incomplete_utf8_tail(chunk) == chunk.len())
                    && let Ok(s) = std::str::from_utf8(chunk)
                {
                    if !s.is_empty() {
                        on_piece(s, chunk_abs_start, chunk_abs_start + chunk.len() as u64);
                    }
                    return;
                }
                if self.utf8_carry.is_empty() {
                    self.utf8_carry_start = chunk_abs_start;
                }
                self.utf8_carry.extend_from_slice(chunk);
                let process_len = if last {
                    self.utf8_carry.len()
                } else {
                    trim_incomplete_utf8_tail(&self.utf8_carry)
                };
                let mut idx = 0usize;
                let base = self.utf8_carry_start;
                while idx < process_len {
                    match std::str::from_utf8(&self.utf8_carry[idx..process_len]) {
                        Ok(valid) => {
                            if !valid.is_empty() {
                                on_piece(valid, base + idx as u64, base + process_len as u64);
                            }
                            idx = process_len;
                        }
                        Err(e) => {
                            let good = e.valid_up_to();
                            if good > 0 {
                                let valid = std::str::from_utf8(&self.utf8_carry[idx..idx + good])
                                    .expect("valid_up_to");
                                on_piece(valid, base + idx as u64, base + (idx + good) as u64);
                                idx += good;
                            }
                            let bad_len = e.error_len().unwrap_or(process_len - idx).max(1);
                            on_piece("\u{FFFD}", base + idx as u64, base + (idx + bad_len) as u64);
                            idx += bad_len;
                        }
                    }
                }
                self.utf8_carry.drain(..process_len);
                self.utf8_carry_start = base + process_len as u64;
            }
            Encoding::Utf16Le
            | Encoding::Utf16Be
            | Encoding::ShiftJis
            | Encoding::Cp932
            | Encoding::EucJp
            | Encoding::Iso2022Jp => {
                let decoder = self.ers_decoder.as_mut().expect("ers decoder");
                let mut tmp = String::with_capacity(16);
                for (i, &byte) in chunk.iter().enumerate() {
                    let abs_pos = chunk_abs_start + i as u64;
                    if self.pending_raw_start.is_none() {
                        self.pending_raw_start = Some(abs_pos);
                    }
                    let single = [byte];
                    let mut consumed = 0usize;
                    while consumed < 1 {
                        tmp.clear();
                        let (res, read, _) =
                            decoder.decode_to_string(&single[consumed..], &mut tmp, false);
                        consumed += read;
                        if !tmp.is_empty() {
                            let start = self.pending_raw_start.take().unwrap_or(abs_pos);
                            on_piece(&tmp, start, abs_pos + 1);
                        }
                        if matches!(res, encoding_rs::CoderResult::InputEmpty) {
                            break;
                        }
                    }
                }
                if last {
                    let end_pos = chunk_abs_start + chunk.len() as u64;
                    loop {
                        tmp.clear();
                        let (res, _, _) = decoder.decode_to_string(&[], &mut tmp, true);
                        if !tmp.is_empty() {
                            let start = self.pending_raw_start.take().unwrap_or(end_pos);
                            on_piece(&tmp, start, end_pos);
                        }
                        if matches!(res, encoding_rs::CoderResult::InputEmpty) {
                            break;
                        }
                    }
                }
            }
        }
    }
}

/// Performs an accurate, bounded-memory, cancellable streaming search across a large file.
///
/// Guarantees (B-P7-02):
/// - Exact original-file `byte_offset` and `byte_len` for ALL 9 encodings (no proportional estimation).
/// - Exact line-by-line regex/literal evaluation for single-line patterns (handles `^`, `$`, `\b`,
///   Unicode, zero-width matches, CRLF/CR/LF, and chunk boundaries without duplicates).
/// - Detects concurrent file modification/truncation/replacement (`FileChangedDuringScan`).
/// - Never falsely returns `Complete` for cancelled, capped, truncated-line, or unbounded multiline scans.
pub fn search_large_file<F>(
    path: &Path,
    encoding: Encoding,
    query: &str,
    options: &LargeSearchOptions,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<LargeSearchResult, String>
where
    F: FnMut(u64, u64, usize),
{
    if query.is_empty() {
        return Ok(LargeSearchResult {
            matches: Vec::new(),
            scanned_bytes: 0,
            total_bytes: 0,
            completeness: SearchCompleteness::Complete,
        });
    }

    let file = File::open(path).map_err(|e| format!("open failed: {e}"))?;
    let initial_meta = os_meta::file_metadata(&file).map_err(|e| format!("stat failed: {e}"))?;
    let initial_id = FileIdentity::from_metadata(&initial_meta);
    let total_bytes = initial_id.size;

    // Compile with `(?m)` so `^`/`$` match line boundaries (matching editor search semantics),
    // while `\A`/`\z` remain full-text anchors (`Look::Start`/`Look::End`) in the HIR.
    let regex_pattern = if options.is_regex {
        if options.case_insensitive {
            format!("(?mi){query}")
        } else {
            format!("(?m){query}")
        }
    } else if options.case_insensitive {
        format!("(?i){}", regex::escape(query))
    } else {
        regex::escape(query)
    };
    let hir_profile = analyze_regex_hir(&regex_pattern)?;
    let needs_whole_text = hir_profile.can_match_newline || hir_profile.has_full_text_anchor;
    let is_unbounded_dotall = options.is_regex
        && ((query.contains("(?s)") && (query.contains(".*") || query.contains(".+")))
            || query.contains("[\\s\\S]*")
            || query.contains("[\\s\\S]+"));

    // Enforce strict size/memory caps on ALL whole-text modes (both multiline regex AND multiline literal!).
    let whole_text_cap = options
        .multiline_exact_limit_bytes
        .min(options.max_memory_bytes as u64);
    if is_unbounded_dotall || (needs_whole_text && total_bytes > whole_text_cap) {
        let completeness = if options.is_regex {
            SearchCompleteness::UnsupportedUnboundedMultilineRegex {
                reason: format!(
                    "multiline or full-text-anchored regex on file ({total_bytes} B) exceeds exact memory cap ({whole_text_cap} B)"
                ),
            }
        } else {
            SearchCompleteness::LimitReached {
                scanned_bytes: 0,
                total_bytes,
            }
        };
        return Ok(LargeSearchResult {
            matches: Vec::new(),
            scanned_bytes: 0,
            total_bytes,
            completeness,
        });
    }

    let re = regex::Regex::new(&regex_pattern).map_err(|e| format!("invalid regex: {e}"))?;

    // Check BOM at start of file.
    let mut header = [0u8; 4];
    let hdr_n = read_at_portable(&file, 0, &mut header).map_err(|e| format!("read failed: {e}"))?;
    let bom = bom_length(encoding, &header[..hdr_n]) as u64;

    if needs_whole_text {
        return search_multiline_exact(
            path,
            &file,
            initial_id,
            bom,
            encoding,
            &re,
            options,
            cancel,
            &mut on_progress,
        );
    }

    // Line-by-line exact streaming search for single-line literal & regex patterns.
    let chunk_size = options.chunk_bytes.max(4096);
    let max_line_bytes = options.max_line_scan_bytes.max(1024);
    let mut raw_buf = vec![0u8; chunk_size];
    let mut decoder = ExactStreamingDecoder::new(encoding);

    let mut matches: Vec<LargeSearchMatch> = Vec::new();
    let mut used_memory = 0usize;
    let mut offset = bom;
    let mut line_index: u64 = 0;

    // Current line accumulator (bounded by `max_line_bytes`).
    let mut line_text = String::new();
    let mut line_map: Vec<(usize, u64)> = Vec::new();
    let mut line_direct_base: Option<u64> = None;
    let mut line_raw_end: u64 = bom;
    let mut line_truncated = false;
    let mut first_truncated_line: Option<u64> = None;
    let mut pending_cr = false;
    let mut limit_reached = false;

    let flush_line = |line_text: &mut String,
                      line_map: &mut Vec<(usize, u64)>,
                      line_direct_base: &mut Option<u64>,
                      line_raw_end: u64,
                      cur_line: u64,
                      matches: &mut Vec<LargeSearchMatch>,
                      used_memory: &mut usize|
     -> bool {
        if !line_text.is_empty() || re.is_match("") {
            let direct = if line_map.is_empty() {
                *line_direct_base
            } else {
                None
            };
            if direct.is_none() {
                line_map.push((line_text.len(), line_raw_end));
            }
            let buf = DecodedMappedBuffer {
                text: std::mem::take(line_text),
                direct_raw_base: direct,
                map: std::mem::take(line_map),
            };
            let mut preview = buf.text.clone();
            if preview.len() > 240 {
                let mut cut = 240;
                while cut > 0 && !preview.is_char_boundary(cut) {
                    cut -= 1;
                }
                preview.truncate(cut);
                preview.push('…');
            }
            for m in re.find_iter(&buf.text) {
                let (raw_start, raw_len) = buf.raw_range(m.start(), m.end());
                *used_memory += std::mem::size_of::<LargeSearchMatch>() + preview.len();
                matches.push(LargeSearchMatch {
                    byte_offset: raw_start,
                    byte_len: raw_len,
                    line_index: cur_line,
                    preview: preview.clone(),
                });
                if matches.len() >= options.max_matches || *used_memory >= options.max_memory_bytes
                {
                    *line_direct_base = None;
                    return true;
                }
            }
        }
        line_text.clear();
        line_map.clear();
        *line_direct_base = None;
        false
    };

    while offset < total_bytes {
        if cancel.load(Ordering::Relaxed) {
            return Ok(LargeSearchResult {
                matches,
                scanned_bytes: offset,
                total_bytes,
                completeness: SearchCompleteness::Cancelled {
                    scanned_bytes: offset,
                    total_bytes,
                },
            });
        }

        // Verify file identity has not changed mid-scan.
        if let Ok(cur_meta) = os_meta::metadata(path) {
            let cur_id = FileIdentity::from_metadata(&cur_meta);
            if cur_id.dev != initial_id.dev
                || cur_id.ino != initial_id.ino
                || cur_id.size != initial_id.size
                || cur_id.modified != initial_id.modified
            {
                return Ok(LargeSearchResult {
                    matches,
                    scanned_bytes: offset,
                    total_bytes,
                    completeness: SearchCompleteness::FileChangedDuringScan {
                        scanned_bytes: offset,
                        total_bytes,
                    },
                });
            }
        } else {
            return Ok(LargeSearchResult {
                matches,
                scanned_bytes: offset,
                total_bytes,
                completeness: SearchCompleteness::FileChangedDuringScan {
                    scanned_bytes: offset,
                    total_bytes,
                },
            });
        }

        let to_read = ((total_bytes - offset) as usize).min(chunk_size);
        let n = read_at_portable(&file, offset, &mut raw_buf[..to_read])
            .map_err(|e| format!("read failed: {e}"))?;
        if n == 0 {
            break;
        }
        let chunk_start = offset;
        offset += n as u64;
        let is_last = offset >= total_bytes;

        decoder.feed(
            &raw_buf[..n],
            chunk_start,
            is_last,
            |piece, raw_start, raw_end| {
                if limit_reached {
                    return;
                }
                let one_to_one = (raw_end - raw_start) as usize == piece.len();
                let mut piece_pos = 0usize;

                for ch in piece.chars() {
                    let ch_len = ch.len_utf8();
                    let ch_raw_start = if one_to_one {
                        raw_start + piece_pos as u64
                    } else {
                        raw_start
                    };
                    let ch_raw_end = if one_to_one {
                        ch_raw_start + ch_len as u64
                    } else {
                        raw_end
                    };
                    piece_pos += ch_len;

                    if pending_cr {
                        pending_cr = false;
                        if ch == '\n' {
                            // Complete CRLF: line was already flushed on `\r`.
                            line_raw_end = ch_raw_end;
                            continue;
                        }
                    }

                    if ch == '\n' || ch == '\r' {
                        if ch == '\r' {
                            pending_cr = true;
                        }
                        if flush_line(
                            &mut line_text,
                            &mut line_map,
                            &mut line_direct_base,
                            line_raw_end,
                            line_index,
                            &mut matches,
                            &mut used_memory,
                        ) {
                            limit_reached = true;
                            return;
                        }
                        line_index += 1;
                        line_truncated = false;
                        line_raw_end = ch_raw_end;
                    } else if !line_truncated {
                        if line_text.len() + ch_len > max_line_bytes {
                            line_truncated = true;
                            if first_truncated_line.is_none() {
                                first_truncated_line = Some(line_index);
                            }
                        } else {
                            if line_text.is_empty() {
                                line_direct_base =
                                    if one_to_one { Some(ch_raw_start) } else { None };
                            } else if line_direct_base.is_some()
                                && (!one_to_one
                                    || line_direct_base.unwrap() + line_text.len() as u64
                                        != ch_raw_start)
                            {
                                // Upgrade from direct mode to explicit map.
                                let base = line_direct_base.take().unwrap();
                                for (off, _) in line_text.char_indices() {
                                    line_map.push((off, base + off as u64));
                                }
                            }
                            if line_direct_base.is_none() {
                                line_map.push((line_text.len(), ch_raw_start));
                            }
                            line_text.push(ch);
                            line_raw_end = ch_raw_end;
                        }
                    }
                }
            },
        );

        on_progress(offset, total_bytes, matches.len());
        if limit_reached {
            return Ok(LargeSearchResult {
                matches,
                scanned_bytes: offset,
                total_bytes,
                completeness: SearchCompleteness::LimitReached {
                    scanned_bytes: offset,
                    total_bytes,
                },
            });
        }
    }

    // Flush final line (if non-empty or empty file with zero-width match).
    if !line_text.is_empty()
        && flush_line(
            &mut line_text,
            &mut line_map,
            &mut line_direct_base,
            line_raw_end,
            line_index,
            &mut matches,
            &mut used_memory,
        )
    {
        return Ok(LargeSearchResult {
            matches,
            scanned_bytes: offset,
            total_bytes,
            completeness: SearchCompleteness::LimitReached {
                scanned_bytes: offset,
                total_bytes,
            },
        });
    }

    // Final file-change verification.
    if let Ok(cur_meta) = os_meta::metadata(path) {
        let cur_id = FileIdentity::from_metadata(&cur_meta);
        if cur_id.dev != initial_id.dev
            || cur_id.ino != initial_id.ino
            || cur_id.size != initial_id.size
            || cur_id.modified != initial_id.modified
        {
            return Ok(LargeSearchResult {
                matches,
                scanned_bytes: offset,
                total_bytes,
                completeness: SearchCompleteness::FileChangedDuringScan {
                    scanned_bytes: offset,
                    total_bytes,
                },
            });
        }
    }

    let completeness = if let Some(trunc_line) = first_truncated_line {
        SearchCompleteness::PartialLineTooLong {
            scanned_bytes: offset,
            total_bytes,
            line_index: trunc_line,
        }
    } else {
        SearchCompleteness::Complete
    };

    Ok(LargeSearchResult {
        matches,
        scanned_bytes: total_bytes,
        total_bytes,
        completeness,
    })
}

#[allow(clippy::too_many_arguments)]
fn search_multiline_exact<F>(
    path: &Path,
    file: &File,
    initial_id: FileIdentity,
    bom: u64,
    encoding: Encoding,
    re: &regex::Regex,
    options: &LargeSearchOptions,
    cancel: &AtomicBool,
    on_progress: &mut F,
) -> Result<LargeSearchResult, String>
where
    F: FnMut(u64, u64, usize),
{
    let total_bytes = initial_id.size;
    let chunk_size = options.chunk_bytes.max(4096);
    let mut raw_buf = vec![0u8; chunk_size];
    let mut decoder = ExactStreamingDecoder::new(encoding);

    let mut text = String::new();
    let mut map: Vec<(usize, u64)> = Vec::new();
    let mut direct_base: Option<u64> = Some(bom);
    let mut offset = bom;

    while offset < total_bytes {
        if cancel.load(Ordering::Relaxed) {
            return Ok(LargeSearchResult {
                matches: Vec::new(),
                scanned_bytes: offset,
                total_bytes,
                completeness: SearchCompleteness::Cancelled {
                    scanned_bytes: offset,
                    total_bytes,
                },
            });
        }
        let to_read = ((total_bytes - offset) as usize).min(chunk_size);
        let n = read_at_portable(file, offset, &mut raw_buf[..to_read])
            .map_err(|e| format!("read failed: {e}"))?;
        if n == 0 {
            break;
        }
        let chunk_start = offset;
        offset += n as u64;
        let is_last = offset >= total_bytes;
        decoder.feed(
            &raw_buf[..n],
            chunk_start,
            is_last,
            |piece, raw_start, raw_end| {
                let one_to_one = (raw_end - raw_start) as usize == piece.len();
                if direct_base.is_some()
                    && (!one_to_one || direct_base.unwrap() + text.len() as u64 != raw_start)
                {
                    let base = direct_base.take().unwrap();
                    for (off, _) in text.char_indices() {
                        map.push((off, base + off as u64));
                    }
                }
                if direct_base.is_none() {
                    if one_to_one {
                        for (off, _) in piece.char_indices() {
                            map.push((text.len() + off, raw_start + off as u64));
                        }
                    } else {
                        map.push((text.len(), raw_start));
                    }
                }
                text.push_str(piece);
            },
        );
        let mem_used = text.len() + map.len() * std::mem::size_of::<(usize, u64)>() + raw_buf.len();
        if mem_used > options.max_memory_bytes {
            return Ok(LargeSearchResult {
                matches: Vec::new(),
                scanned_bytes: offset,
                total_bytes,
                completeness: SearchCompleteness::LimitReached {
                    scanned_bytes: offset,
                    total_bytes,
                },
            });
        }
    }
    if direct_base.is_none() {
        map.push((text.len(), total_bytes));
    }
    let buf = DecodedMappedBuffer {
        text,
        direct_raw_base: direct_base,
        map,
    };

    let mut matches = Vec::new();
    let mut used_memory = 0usize;
    let mut cur_line = 0u64;
    let mut counted_up_to = 0usize;

    for m in re.find_iter(&buf.text) {
        if cancel.load(Ordering::Relaxed) {
            return Ok(LargeSearchResult {
                matches,
                scanned_bytes: offset,
                total_bytes,
                completeness: SearchCompleteness::Cancelled {
                    scanned_bytes: offset,
                    total_bytes,
                },
            });
        }
        // Count logical lines (LF / CRLF / CR) up to m.start().
        let seg = &buf.text.as_bytes()[counted_up_to..m.start()];
        let mut i = 0;
        while i < seg.len() {
            if seg[i] == b'\r' {
                cur_line += 1;
                if i + 1 < seg.len() && seg[i + 1] == b'\n' {
                    i += 2;
                    continue;
                }
            } else if seg[i] == b'\n' {
                cur_line += 1;
            }
            i += 1;
        }
        counted_up_to = m.start();

        let (raw_start, raw_len) = buf.raw_range(m.start(), m.end());
        let p_start = buf.text[..m.start()]
            .rfind('\n')
            .map(|x| x + 1)
            .unwrap_or(0);
        let p_end = buf.text[m.end()..]
            .find('\n')
            .map(|x| m.end() + x)
            .unwrap_or(buf.text.len());
        let mut preview = buf.text[p_start..p_end].to_owned();
        if preview.len() > 240 {
            let mut cut = 240;
            while cut > 0 && !preview.is_char_boundary(cut) {
                cut -= 1;
            }
            preview.truncate(cut);
            preview.push('…');
        }
        used_memory += std::mem::size_of::<LargeSearchMatch>() + preview.len();
        matches.push(LargeSearchMatch {
            byte_offset: raw_start,
            byte_len: raw_len,
            line_index: cur_line,
            preview,
        });
        if matches.len() >= options.max_matches || used_memory >= options.max_memory_bytes {
            on_progress(offset, total_bytes, matches.len());
            return Ok(LargeSearchResult {
                matches,
                scanned_bytes: offset,
                total_bytes,
                completeness: SearchCompleteness::LimitReached {
                    scanned_bytes: offset,
                    total_bytes,
                },
            });
        }
    }

    if let Ok(cur_meta) = os_meta::metadata(path) {
        let cur_id = FileIdentity::from_metadata(&cur_meta);
        if cur_id.dev != initial_id.dev
            || cur_id.ino != initial_id.ino
            || cur_id.size != initial_id.size
            || cur_id.modified != initial_id.modified
        {
            return Ok(LargeSearchResult {
                matches,
                scanned_bytes: offset,
                total_bytes,
                completeness: SearchCompleteness::FileChangedDuringScan {
                    scanned_bytes: offset,
                    total_bytes,
                },
            });
        }
    }

    on_progress(total_bytes, total_bytes, matches.len());
    Ok(LargeSearchResult {
        matches,
        scanned_bytes: total_bytes,
        total_bytes,
        completeness: SearchCompleteness::Complete,
    })
}

// ============================================================================
// Log Tail Follower (§7 / IO-01)
// ============================================================================

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TailEvent {
    NoChange,
    Appended {
        series_id: u64,
        text: String,
        byte_start: u64,
        byte_end: u64,
        should_auto_scroll: bool,
    },
    Truncated {
        series_id: u64,
        new_size: u64,
    },
    Rotated {
        series_id: u64,
        new_size: u64,
    },
    Deleted,
}

/// Safe log tail follower supporting append, high-frequency append, rotation, truncate,
/// rename, delete+recreate, mid-multibyte splits, pause/resume, and historical-view scroll guard.
pub struct LogTailFollower {
    path: PathBuf,
    encoding: Encoding,
    identity: Option<FileIdentity>,
    offset: u64,
    pending_bytes: Vec<u8>,
    paused: bool,
    user_viewing_history: bool,
    series_id: u64,
    max_poll_bytes: usize,
}

impl LogTailFollower {
    pub fn open(path: impl AsRef<Path>, encoding: Encoding) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        // Phase 8-6-NAS-FREEZE: no I/O on a path under a known network mount.
        crate::mount::refuse_known_network(&path)?;
        let meta = os_meta::metadata(&path)?;
        let identity = FileIdentity::from_metadata(&meta);
        Ok(Self {
            path,
            encoding,
            identity: Some(identity),
            offset: identity.size,
            pending_bytes: Vec::new(),
            paused: false,
            user_viewing_history: false,
            series_id: 1,
            max_poll_bytes: 512 * 1024,
        })
    }

    pub fn series_id(&self) -> u64 {
        self.series_id
    }

    pub fn offset(&self) -> u64 {
        self.offset
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub fn pause(&mut self) {
        self.paused = true;
    }

    pub fn resume(&mut self) {
        self.paused = false;
    }

    /// When true (user scrolled up to read historical lines), appended events set
    /// `should_auto_scroll = false` to prevent unintended forced scrolling.
    pub fn set_user_viewing_history(&mut self, viewing_history: bool) {
        self.user_viewing_history = viewing_history;
    }

    pub fn poll_next(&mut self) -> io::Result<TailEvent> {
        if self.paused {
            return Ok(TailEvent::NoChange);
        }

        let meta = match os_meta::metadata(&self.path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.identity = None;
                self.pending_bytes.clear();
                return Ok(TailEvent::Deleted);
            }
            Err(e) => return Err(e),
        };
        let current = FileIdentity::from_metadata(&meta);

        // Detect rotation / rename / delete + recreate (inode or device changed, or recreated after Deleted).
        let rotated = match self.identity {
            None => true,
            Some(prev) => prev.dev != current.dev || prev.ino != current.ino,
        };
        if rotated {
            // Never concatenate leftover multibyte fragments across log series!
            self.pending_bytes.clear();
            self.identity = Some(current);
            self.offset = 0;
            self.series_id += 1;
            return Ok(TailEvent::Rotated {
                series_id: self.series_id,
                new_size: current.size,
            });
        }

        // Detect truncate on the same inode.
        if current.size < self.offset {
            self.pending_bytes.clear();
            self.identity = Some(current);
            self.offset = 0;
            self.series_id += 1;
            return Ok(TailEvent::Truncated {
                series_id: self.series_id,
                new_size: current.size,
            });
        }

        if current.size == self.offset {
            return Ok(TailEvent::NoChange);
        }

        let to_read = ((current.size - self.offset) as usize).min(self.max_poll_bytes);
        let mut f = File::open(&self.path)?;
        f.seek(SeekFrom::Start(self.offset))?;
        let mut chunk = vec![0u8; to_read];
        let n = f.read(&mut chunk)?;
        if n == 0 {
            return Ok(TailEvent::NoChange);
        }
        chunk.truncate(n);

        let byte_start = self.offset;
        self.offset += n as u64;
        self.identity = Some(current);

        // Combine with any pending incomplete multibyte tail from previous append in the SAME series.
        self.pending_bytes.extend_from_slice(&chunk);
        let valid_end = match self.encoding {
            Encoding::Utf8 | Encoding::Utf8Bom => trim_incomplete_utf8_tail(&self.pending_bytes),
            Encoding::Utf16Le | Encoding::Utf16Be => self.pending_bytes.len() & !1usize,
            _ => self.pending_bytes.len(),
        };

        let (text, _) = decode_chunk_lossless_flag(self.encoding, &self.pending_bytes[..valid_end]);
        self.pending_bytes.drain(..valid_end);

        Ok(TailEvent::Appended {
            series_id: self.series_id,
            text,
            byte_start,
            byte_end: self.offset,
            should_auto_scroll: !self.user_viewing_history,
        })
    }
}
