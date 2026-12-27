// SPDX-License-Identifier: Apache-2.0

//! Safe offline HTML and pure-Rust PDF 1.4 export from the parsed Markdown IR (Phase 6 / B-P6-03 & B-P6-05).
//!
//! Features & safety invariants:
//! - Generates self-contained offline HTML with strict CSP (`default-src 'none'; style-src 'unsafe-inline'; img-src data:;`)
//!   and full HTML escaping; never embeds `<script>` tags, event handlers, or active raw HTML.
//! - Validates local images before embedding: enforces file-size, pixel-dimension, total-pixel,
//!   and decoded-memory limits to prevent decompression bombs, and rejects SVG/unsupported/corrupted images.
//! - Embeds verified local images as real `<img>` (Base64 data URI in HTML) and native PDF `/XObject /Image`
//!   (JPEG `/DCTDecode` and 8-bit RGB/Grayscale PNG `/FlateDecode` with PNG predictor) maintaining aspect ratio.
//! - Renders GFM tables as real gridded tables with wrapped cells, column alignment, and page breaks in PDF.
//! - Renders code blocks with monospace layout, background fill, preserved indentation, and syntax colors.
//! - Reflects Light / Dark themes in both HTML and PDF (with Light white background available for printing).
//! - Refuses silent partial export of truncated documents unless explicitly opted in (`allow_partial_export`).

use std::collections::HashMap;
use std::fmt;
use std::fmt::Write as _;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use image::{AnimationDecoder, ImageDecoder, Limits as ImageCrateLimits};

use crate::markdown::{
    ImageSource, InlineSpan, LinkTarget, MarkdownBlock, MarkdownBlockKind, MarkdownDocument,
    TableAlignment, collect_inlines_plain_text, resolve_safe_local_asset,
};
use crate::mermaid::{MermaidDiagram, MermaidNodeShape, MermaidResult};
use crate::syntax::{HighlightSpan, TokenKind};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ExportTheme {
    #[default]
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ImageSafetyLimits {
    pub max_file_bytes: usize,
    pub max_width: u32,
    pub max_height: u32,
    pub max_total_pixels: u64,
    pub max_decoded_bytes: u64,
    /// Maximum animation frames allowed for GIF / animated WebP (B-P6-R1-02).
    pub max_frames: u32,
}

impl Default for ImageSafetyLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: 10 * 1024 * 1024,
            max_width: 8_192,
            max_height: 8_192,
            max_total_pixels: 25_000_000,
            max_decoded_bytes: 100 * 1024 * 1024,
            max_frames: 16,
        }
    }
}

/// Cumulative resource budget for images per document / export and across the application (B-P6-R1-02).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ImageBudgetLimits {
    pub max_images_per_doc: usize,
    pub max_total_compressed_bytes: u64,
    pub max_total_decoded_bytes: u64,
    pub max_app_decoded_bytes: u64,
}

impl Default for ImageBudgetLimits {
    fn default() -> Self {
        Self {
            max_images_per_doc: 64,
            max_total_compressed_bytes: 32 * 1024 * 1024,
            max_total_decoded_bytes: 128 * 1024 * 1024,
            max_app_decoded_bytes: 256 * 1024 * 1024,
        }
    }
}

/// Tracks cumulative image count, compressed bytes, and decoded memory within a single document/export.
#[derive(Clone, Debug)]
pub struct ImageBudgetTracker {
    limits: ImageBudgetLimits,
    image_count: usize,
    compressed_bytes: u64,
    decoded_bytes: u64,
}

impl ImageBudgetTracker {
    pub fn new(limits: ImageBudgetLimits) -> Self {
        Self {
            limits,
            image_count: 0,
            compressed_bytes: 0,
            decoded_bytes: 0,
        }
    }

    pub fn try_reserve(&mut self, compressed: usize, decoded: u64) -> Result<(), AssetLoadError> {
        let next_count = self.image_count.saturating_add(1);
        if next_count > self.limits.max_images_per_doc {
            return Err(AssetLoadError::BudgetExceeded(format!(
                "文書内の画像総数上限 ({}) を超過しました",
                self.limits.max_images_per_doc
            )));
        }
        let next_comp = self.compressed_bytes.saturating_add(compressed as u64);
        if next_comp > self.limits.max_total_compressed_bytes {
            return Err(AssetLoadError::BudgetExceeded(format!(
                "文書内の画像圧縮総サイズ上限 ({} bytes) を超過しました",
                self.limits.max_total_compressed_bytes
            )));
        }
        let next_dec = self.decoded_bytes.saturating_add(decoded);
        if next_dec > self.limits.max_total_decoded_bytes {
            return Err(AssetLoadError::BudgetExceeded(format!(
                "文書内の画像展開総メモリ上限 ({} bytes) を超過しました",
                self.limits.max_total_decoded_bytes
            )));
        }
        self.image_count = next_count;
        self.compressed_bytes = next_comp;
        self.decoded_bytes = next_dec;
        Ok(())
    }

    pub fn decoded_bytes(&self) -> u64 {
        self.decoded_bytes
    }

    pub fn image_count(&self) -> usize {
        self.image_count
    }
}

#[derive(Debug)]
struct AppImageBudgetInner {
    max_bytes: u64,
    used_bytes: u64,
    peak_bytes: u64,
}

/// Application-wide shared image memory budget across all open tabs, in-flight background
/// validations, cached decoded images, and active HTML/PDF/print exports (B-P6-R2-02).
///
/// Note: Tracks Momiji-managed image decode & cache budgets (distinct from total OS process RSS,
/// which also includes allocator arenas and library internal scratch buffers).
#[derive(Clone, Debug)]
pub struct AppImageBudget {
    inner: Arc<Mutex<AppImageBudgetInner>>,
}

impl Default for AppImageBudget {
    fn default() -> Self {
        Self::new(ImageBudgetLimits::default().max_app_decoded_bytes)
    }
}

impl AppImageBudget {
    pub fn new(max_bytes: u64) -> Self {
        Self {
            inner: Arc::new(Mutex::new(AppImageBudgetInner {
                max_bytes,
                used_bytes: 0,
                peak_bytes: 0,
            })),
        }
    }

    /// Reserves `bytes` from the shared application budget BEFORE decoding or caching.
    /// Returns an RAII [`ImageBudgetLease`] that automatically releases the reservation on drop.
    pub fn try_acquire(&self, bytes: u64) -> Result<ImageBudgetLease, AssetLoadError> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next = guard.used_bytes.saturating_add(bytes);
        if next > guard.max_bytes {
            return Err(AssetLoadError::BudgetExceeded(format!(
                "アプリ全体の画像メモリ予算上限 ({} bytes) を超過します (used={}, req={bytes})",
                guard.max_bytes, guard.used_bytes
            )));
        }
        guard.used_bytes = next;
        if next > guard.peak_bytes {
            guard.peak_bytes = next;
        }
        Ok(ImageBudgetLease {
            inner: self.inner.clone(),
            bytes,
        })
    }

    pub fn used_bytes(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .used_bytes
    }

    pub fn peak_bytes(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .peak_bytes
    }

    pub fn max_bytes(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .max_bytes
    }
}

/// RAII reservation handle returned by [`AppImageBudget::try_acquire`].
/// Automatically returns reserved bytes on drop (tab close, stale result discard, cancel, error, or export end).
#[derive(Debug)]
pub struct ImageBudgetLease {
    inner: Arc<Mutex<AppImageBudgetInner>>,
    bytes: u64,
}

impl ImageBudgetLease {
    pub fn bytes(&self) -> u64 {
        self.bytes
    }
}

impl Drop for ImageBudgetLease {
    fn drop(&mut self) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.used_bytes = guard.used_bytes.saturating_sub(self.bytes);
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AssetLoadError {
    Missing,
    RejectedUnsafe(String),
    TooLarge,
    BudgetExceeded(String),
    UnsupportedFormat(String),
    Corrupted(String),
}

#[derive(Clone, Debug, Default)]
pub struct ExportOptions {
    pub title: String,
    pub theme: ExportTheme,
    pub doc_base_dir: Option<PathBuf>,
    /// Pre-loaded local image bytes (loaded via TOCTOU-safe `SafeDir` in `momiji-storage`).
    pub preloaded_assets: HashMap<String, Result<Vec<u8>, AssetLoadError>>,
    pub image_limits: ImageSafetyLimits,
    pub image_budget: ImageBudgetLimits,
    /// Optional shared application-wide image memory budget (B-P6-R2-02).
    pub app_image_budget: Option<AppImageBudget>,
    /// When `false` (default), exporting a truncated `MarkdownDocument` is refused fail-closed (B-P6-05 / B-P6-R1-03).
    pub allow_partial_export: bool,
    /// Optional cooperative cancellation flag checked during export (B-P6-R1-04).
    pub cancel: Option<Arc<AtomicBool>>,
}

impl ExportOptions {
    pub fn is_cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExportError {
    TruncatedDocument {
        parsed_bytes: usize,
        total_bytes: usize,
        reason: String,
    },
    Cancelled,
}

impl fmt::Display for ExportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TruncatedDocument {
                parsed_bytes,
                total_bytes,
                reason,
            } => write!(
                f,
                "文書が安全上限で途中打ち切りされているため完全出力を中止しました ({parsed_bytes}/{total_bytes} bytes): {reason}"
            ),
            Self::Cancelled => write!(f, "出力処理がキャンセルされました"),
        }
    }
}

impl std::error::Error for ExportError {}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ExportReport {
    pub embedded_images: usize,
    pub missing_assets: Vec<String>,
    pub rejected_assets: Vec<String>,
    pub unsupported_assets: Vec<String>,
    pub blocked_remote_images: usize,
    pub escaped_html_blocks: usize,
    pub mermaid_diagrams: usize,
    pub mermaid_fallbacks: usize,
    pub pdf_pages: usize,
    pub pdf_images: usize,
}

// ---------------------------------------------------------------------------
// Image Header Validation & Bomb Protection (B-P6-03 §5.3)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImageFormat {
    Png,
    Jpeg,
    Gif,
    Webp,
}

impl ImageFormat {
    pub const fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::Webp => "image/webp",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValidatedImage {
    pub format: ImageFormat,
    pub width: u32,
    pub height: u32,
    pub frame_count: u32,
    pub decoded_bytes: u64,
    pub bytes: Vec<u8>,
    /// Optional PNG metadata for direct PDF `/FlateDecode` `/Predictor 15` embedding.
    pub png_pdf: Option<PngPdfStream>,
    /// Optional JPEG component count (1 = Gray, 3 = RGB) for direct PDF `/DCTDecode` embedding.
    pub jpeg_components: Option<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PngPdfStream {
    pub bit_depth: u8,
    pub color_type: u8,
    pub idat_bytes: Vec<u8>,
}

fn make_image_crate_limits(limits: ImageSafetyLimits) -> ImageCrateLimits {
    let mut lim = ImageCrateLimits::default();
    lim.max_image_width = Some(limits.max_width);
    lim.max_image_height = Some(limits.max_height);
    lim.max_alloc = Some(limits.max_decoded_bytes);
    lim
}

fn map_image_decode_err(context: &str, err: image::ImageError) -> AssetLoadError {
    match err {
        image::ImageError::Limits(_) => AssetLoadError::TooLarge,
        image::ImageError::Unsupported(_) => {
            AssetLoadError::UnsupportedFormat(format!("{context}: {err}"))
        }
        other => AssetLoadError::Corrupted(format!("{context}: {other}")),
    }
}

/// Validates image bytes strictly by performing bounded real decoding via the same
/// `image` crate decoders (`png`, `zune-jpeg`, `gif`, `image-webp`) used by GPUI,
/// enforcing dimension, pixel, frame-count, per-frame dimension, and decoded-memory limits.
pub fn validate_image_bytes(
    bytes: &[u8],
    limits: ImageSafetyLimits,
) -> Result<ValidatedImage, AssetLoadError> {
    let (valid, _lease) = validate_and_acquire_image(bytes, limits, None)?;
    Ok(valid)
}

/// Same as [`validate_image_bytes`], additionally reserving the decoded image memory
/// from `app_budget` BEFORE running any real decompression or image decoder, and returning
/// an RAII [`ImageBudgetLease`] that stays active while the caller retains the image
/// (B-P6-R2-02 / B-P6-R3-01).
pub fn validate_and_acquire_image(
    bytes: &[u8],
    limits: ImageSafetyLimits,
    app_budget: Option<&AppImageBudget>,
) -> Result<(ValidatedImage, Option<ImageBudgetLease>), AssetLoadError> {
    validate_and_acquire_image_with_decode_hook(bytes, limits, app_budget, || {})
}

/// Same as [`validate_and_acquire_image`], invoking `on_before_decode` strictly AFTER
/// header inspection and shared `app_budget` reservation succeed, immediately before
/// any real decompression or decoding begins (enables deterministic tests proving that
/// budget exhaustion never reaches decompression/decoding; B-P6-R3-01).
pub fn validate_and_acquire_image_with_decode_hook(
    bytes: &[u8],
    limits: ImageSafetyLimits,
    app_budget: Option<&AppImageBudget>,
    on_before_decode: impl FnOnce(),
) -> Result<(ValidatedImage, Option<ImageBudgetLease>), AssetLoadError> {
    // Stage 1: Low-cost header / chunk-structure pre-inspection (zero decompression, zero large buffers)
    if bytes.is_empty() {
        return Err(AssetLoadError::Corrupted("空の画像ファイルです".to_owned()));
    }
    if bytes.len() > limits.max_file_bytes {
        return Err(AssetLoadError::TooLarge);
    }

    // Explicitly refuse SVG (potential script/external reference vector)
    let head_trim = bytes
        .iter()
        .copied()
        .skip_while(|b| b.is_ascii_whitespace())
        .take(32)
        .collect::<Vec<u8>>();
    if head_trim.starts_with(b"<svg") || head_trim.starts_with(b"<?xml") {
        return Err(AssetLoadError::UnsupportedFormat(
            "SVG 画像は安全のため埋め込み対象外です".to_owned(),
        ));
    }

    let img_limits = make_image_crate_limits(limits);

    enum PreInspect {
        Png(PngPreInspect),
        Jpeg {
            width: u32,
            height: u32,
            components: u8,
        },
        Gif {
            width: u32,
            height: u32,
            frames: u32,
        },
        Webp {
            width: u32,
            height: u32,
            frames: u32,
        },
    }

    let pre = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        PreInspect::Png(inspect_png_header_and_chunks(bytes, limits)?)
    } else if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        let (width, height, components) = parse_and_verify_jpeg(bytes)?;
        PreInspect::Jpeg {
            width,
            height,
            components,
        }
    } else if bytes.len() >= 14 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        let (width, height, frames) = parse_and_verify_gif(bytes, limits.max_frames)?;
        PreInspect::Gif {
            width,
            height,
            frames,
        }
    } else if bytes.len() >= 30 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        let (width, height, frames) = parse_and_verify_webp(bytes, limits.max_frames)?;
        PreInspect::Webp {
            width,
            height,
            frames,
        }
    } else {
        return Err(AssetLoadError::UnsupportedFormat(
            "未対応または破損した画像形式です".to_owned(),
        ));
    };

    // Stage 2 & 3: Safe memory budget calculation & shared AppImageBudget acquisition BEFORE any decode!
    let (width, height, expected_frames, bytes_per_pixel) = match &pre {
        PreInspect::Png(info) => (
            info.width,
            info.height,
            info.apng_frames.unwrap_or(1),
            info.budget_bytes_per_pixel(),
        ),
        PreInspect::Jpeg { width, height, .. } => (*width, *height, 1, 4),
        PreInspect::Gif {
            width,
            height,
            frames,
        }
        | PreInspect::Webp {
            width,
            height,
            frames,
        } => (*width, *height, *frames, 4),
    };
    let (decoded_bytes, lease) = check_dimensions_and_budget(
        width,
        height,
        expected_frames,
        bytes_per_pixel,
        limits,
        app_budget,
    )?;

    // Stage 4 & 5: Real decompression / decoding & post-decode consistency verification
    // Budget is ALREADY reserved in `lease`; any error below drops `lease` and returns the budget.
    on_before_decode();

    let (format, frame_count, png_pdf, jpeg_components) = match pre {
        PreInspect::Png(info) => {
            let (fc, pp) =
                decompress_and_decode_png(bytes, &info, limits, img_limits, decoded_bytes)?;
            (ImageFormat::Png, fc, pp, None)
        }
        PreInspect::Jpeg {
            width,
            height,
            components,
        } => {
            decode_and_verify_jpeg(bytes, width, height, limits, img_limits)?;
            (ImageFormat::Jpeg, 1u32, None, Some(components))
        }
        PreInspect::Gif {
            width,
            height,
            frames,
        } => {
            let fc = decode_and_verify_gif(bytes, width, height, frames, limits, img_limits)?;
            (ImageFormat::Gif, fc, None, None)
        }
        PreInspect::Webp {
            width,
            height,
            frames,
        } => {
            let fc = decode_and_verify_webp(bytes, width, height, frames, limits, img_limits)?;
            (ImageFormat::Webp, fc, None, None)
        }
    };

    // Stage 6: Transfer ownership of ValidatedImage + RAII ImageBudgetLease to caller
    Ok((
        ValidatedImage {
            format,
            width,
            height,
            frame_count,
            decoded_bytes,
            bytes: bytes.to_vec(),
            png_pdf,
            jpeg_components,
        },
        lease,
    ))
}

fn check_dimensions_and_budget(
    width: u32,
    height: u32,
    frame_count: u32,
    bytes_per_pixel: u64,
    limits: ImageSafetyLimits,
    app_budget: Option<&AppImageBudget>,
) -> Result<(u64, Option<ImageBudgetLease>), AssetLoadError> {
    if width == 0 || height == 0 {
        return Err(AssetLoadError::Corrupted("画像サイズが 0 です".to_owned()));
    }
    if width > limits.max_width || height > limits.max_height {
        return Err(AssetLoadError::TooLarge);
    }
    if frame_count == 0 {
        return Err(AssetLoadError::Corrupted(
            "有効な画像フレームがありません".to_owned(),
        ));
    }
    if frame_count > limits.max_frames {
        return Err(AssetLoadError::TooLarge);
    }
    let pixels = u64::from(width).saturating_mul(u64::from(height));
    if pixels > limits.max_total_pixels {
        return Err(AssetLoadError::TooLarge);
    }
    let bpp = bytes_per_pixel.max(4);
    let decoded_bytes = pixels
        .saturating_mul(bpp)
        .saturating_mul(u64::from(frame_count));
    if decoded_bytes > limits.max_decoded_bytes {
        return Err(AssetLoadError::TooLarge);
    }
    let lease = match app_budget {
        Some(budget) => Some(budget.try_acquire(decoded_bytes)?),
        None => None,
    };
    Ok((decoded_bytes, lease))
}

#[derive(Clone, Copy, Debug)]
struct PngPreInspect {
    width: u32,
    height: u32,
    bit_depth: u8,
    color_type: u8,
    interlace: u8,
    channels: u64,
    idat_total_len: usize,
    apng_frames: Option<u32>,
}

impl PngPreInspect {
    /// Accounts for 16-bit PNG decode buffers (e.g. RGBA16 = 8 bytes/pixel) as well as
    /// standard RGBA8 rendering estimates (at least 4 bytes/pixel).
    fn budget_bytes_per_pixel(&self) -> u64 {
        let sample_bytes = if self.bit_depth == 16 { 2u64 } else { 1u64 };
        self.channels.saturating_mul(sample_bytes).max(4)
    }
}

/// Stage 1 for PNG/APNG: Low-cost header & chunk-structure inspection with ZERO
/// zlib decompression and ZERO IDAT copying (B-P6-R3-01).
fn inspect_png_header_and_chunks(
    bytes: &[u8],
    limits: ImageSafetyLimits,
) -> Result<PngPreInspect, AssetLoadError> {
    if bytes.len() < 33 || &bytes[12..16] != b"IHDR" {
        return Err(AssetLoadError::Corrupted(
            "PNG IHDR チャンクが不正です".to_owned(),
        ));
    }
    let ihdr_len = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    if ihdr_len != 13 {
        return Err(AssetLoadError::Corrupted(
            "PNG IHDR 長が不正です".to_owned(),
        ));
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    let bit_depth = bytes[24];
    let color_type = bytes[25];
    let compression = bytes[26];
    let filter = bytes[27];
    let interlace = bytes[28];
    if compression != 0 || filter != 0 || interlace > 1 {
        return Err(AssetLoadError::Corrupted(
            "PNG 圧縮・フィルタ・インターレース形式が不正です".to_owned(),
        ));
    }
    let channels: u64 = match (color_type, bit_depth) {
        (0, 1 | 2 | 4 | 8 | 16) => 1,
        (2, 8 | 16) => 3,
        (3, 1 | 2 | 4 | 8) => 1,
        (4, 8 | 16) => 2,
        (6, 8 | 16) => 4,
        _ => {
            return Err(AssetLoadError::Corrupted(
                "PNG カラー形式またはビット深度が不正です".to_owned(),
            ));
        }
    };
    if width == 0 || height == 0 {
        return Err(AssetLoadError::Corrupted("PNG サイズが 0 です".to_owned()));
    }
    if width > limits.max_width || height > limits.max_height {
        return Err(AssetLoadError::TooLarge);
    }

    // Walk chunk headers only (no IDAT buffer copy, no zlib inflation)
    let mut pos = 8usize;
    let mut idat_total_len = 0usize;
    let mut seen_iend = false;
    let mut actl_num_frames: Option<u32> = None;
    let mut fctl_count = 0u32;

    while pos + 12 <= bytes.len() {
        let len = u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
            as usize;
        let ctype = &bytes[pos + 4..pos + 8];
        let data_start = pos + 8;
        let data_end = data_start.saturating_add(len);
        if data_end + 4 > bytes.len() {
            return Err(AssetLoadError::Corrupted(
                "PNG チャンクが途中で途切れています".to_owned(),
            ));
        }
        if ctype == b"IDAT" {
            idat_total_len = idat_total_len.saturating_add(len);
            if idat_total_len > limits.max_file_bytes {
                return Err(AssetLoadError::TooLarge);
            }
        } else if ctype == b"acTL" {
            if len != 8 || actl_num_frames.is_some() {
                return Err(AssetLoadError::Corrupted(
                    "APNG acTL チャンクが不正です".to_owned(),
                ));
            }
            let nf = u32::from_be_bytes([
                bytes[data_start],
                bytes[data_start + 1],
                bytes[data_start + 2],
                bytes[data_start + 3],
            ]);
            if nf == 0 {
                return Err(AssetLoadError::Corrupted(
                    "APNG acTL のフレーム数が 0 です".to_owned(),
                ));
            }
            if nf > limits.max_frames {
                return Err(AssetLoadError::TooLarge);
            }
            actl_num_frames = Some(nf);
        } else if ctype == b"fcTL" {
            if len != 26 {
                return Err(AssetLoadError::Corrupted(
                    "APNG fcTL チャンク長が不正です".to_owned(),
                ));
            }
            let fw = u32::from_be_bytes([
                bytes[data_start + 4],
                bytes[data_start + 5],
                bytes[data_start + 6],
                bytes[data_start + 7],
            ]);
            let fh = u32::from_be_bytes([
                bytes[data_start + 8],
                bytes[data_start + 9],
                bytes[data_start + 10],
                bytes[data_start + 11],
            ]);
            let fx = u32::from_be_bytes([
                bytes[data_start + 12],
                bytes[data_start + 13],
                bytes[data_start + 14],
                bytes[data_start + 15],
            ]);
            let fy = u32::from_be_bytes([
                bytes[data_start + 16],
                bytes[data_start + 17],
                bytes[data_start + 18],
                bytes[data_start + 19],
            ]);
            if fw == 0 || fh == 0 || fx.saturating_add(fw) > width || fy.saturating_add(fh) > height
            {
                return Err(AssetLoadError::Corrupted(
                    "APNG fcTL フレーム寸法がキャンバスと不整合です".to_owned(),
                ));
            }
            fctl_count = fctl_count.saturating_add(1);
            if fctl_count > limits.max_frames {
                return Err(AssetLoadError::TooLarge);
            }
        } else if ctype == b"IEND" {
            seen_iend = true;
            break;
        }
        pos = data_end + 4;
    }

    if !seen_iend || idat_total_len == 0 {
        return Err(AssetLoadError::Corrupted(
            "PNG に有効な IDAT/IEND チャンクがありません".to_owned(),
        ));
    }

    if let Some(nf) = actl_num_frames {
        if fctl_count != nf {
            return Err(AssetLoadError::Corrupted(format!(
                "APNG acTL フレーム数 ({nf}) と fcTL 数 ({fctl_count}) が一致しません"
            )));
        }
    } else if fctl_count > 0 {
        return Err(AssetLoadError::Corrupted(
            "APNG acTL なしで fcTL チャンクが存在します".to_owned(),
        ));
    }

    Ok(PngPreInspect {
        width,
        height,
        bit_depth,
        color_type,
        interlace,
        channels,
        idat_total_len,
        apng_frames: actl_num_frames,
    })
}

/// Stage 4 & 5 for PNG/APNG: Executed strictly AFTER shared `AppImageBudget` has been acquired.
fn decompress_and_decode_png(
    bytes: &[u8],
    info: &PngPreInspect,
    limits: ImageSafetyLimits,
    img_limits: ImageCrateLimits,
    reserved_budget: u64,
) -> Result<(u32, Option<PngPdfStream>), AssetLoadError> {
    // Collect IDAT chunks now that budget is reserved
    let mut idat = Vec::with_capacity(info.idat_total_len);
    let mut pos = 8usize;
    while pos + 12 <= bytes.len() {
        let len = u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
            as usize;
        let ctype = &bytes[pos + 4..pos + 8];
        let data_start = pos + 8;
        let data_end = data_start.saturating_add(len);
        if ctype == b"IDAT" {
            idat.extend_from_slice(&bytes[data_start..data_end]);
        } else if ctype == b"IEND" {
            break;
        }
        pos = data_end + 4;
    }

    // Bounded real zlib decompression of IDAT to detect decompression bombs & corrupted payloads
    let bits_per_row = u64::from(info.width)
        .saturating_mul(info.channels)
        .saturating_mul(u64::from(info.bit_depth));
    let scanline_bytes = bits_per_row.div_ceil(8).saturating_add(1);
    let expected_raw = scanline_bytes.saturating_mul(u64::from(info.height));
    let max_inflate_u64 = if info.interlace == 0 {
        expected_raw.min(limits.max_decoded_bytes)
    } else {
        expected_raw
            .saturating_add(u64::from(info.height).saturating_mul(7))
            .min(limits.max_decoded_bytes)
    };
    let max_inflate = usize::try_from(max_inflate_u64).unwrap_or(usize::MAX);
    match miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&idat, max_inflate) {
        Ok(decompressed) => {
            if info.interlace == 0 && (decompressed.len() as u64) != expected_raw {
                return Err(AssetLoadError::Corrupted(format!(
                    "PNG 展開サイズが IHDR と一致しません (actual={}, expected={expected_raw})",
                    decompressed.len()
                )));
            }
            if info.interlace == 1 && decompressed.is_empty() {
                return Err(AssetLoadError::Corrupted(
                    "PNG インターレース展開データが空です".to_owned(),
                ));
            }
        }
        Err(err) => {
            if matches!(err.status, miniz_oxide::inflate::TINFLStatus::HasMoreOutput) {
                return Err(AssetLoadError::TooLarge);
            }
            return Err(AssetLoadError::Corrupted(format!(
                "PNG IDAT の解凍に失敗しました ({:?})",
                err.status
            )));
        }
    }

    let mut decoder = image::codecs::png::PngDecoder::new(Cursor::new(bytes))
        .map_err(|e| map_image_decode_err("PNG デコーダ初期化失敗", e))?;
    decoder
        .set_limits(img_limits)
        .map_err(|e| map_image_decode_err("PNG 上限適用失敗", e))?;
    let (w, h) = decoder.dimensions();
    if w != info.width || h != info.height {
        return Err(AssetLoadError::Corrupted(
            "PNG ヘッダとデコーダ寸法が一致しません".to_owned(),
        ));
    }

    let is_apng = decoder.is_apng().unwrap_or(false);
    if is_apng != info.apng_frames.is_some() {
        return Err(AssetLoadError::Corrupted(
            "APNG ヘッダ (acTL) とデコーダ判定が一致しません".to_owned(),
        ));
    }

    if let Some(expected_frames) = info.apng_frames {
        let apng = decoder
            .apng()
            .map_err(|e| map_image_decode_err("APNG デコーダ取得失敗", e))?;
        let mut actual_frames = 0u32;
        let frames = apng.into_frames();
        for frame_res in frames {
            actual_frames = actual_frames.saturating_add(1);
            if actual_frames > expected_frames || actual_frames > limits.max_frames {
                return Err(AssetLoadError::TooLarge);
            }
            let frame =
                frame_res.map_err(|e| map_image_decode_err("APNG フレームデコード失敗", e))?;
            let (fw, fh) = frame.buffer().dimensions();
            if fw == 0 || fh == 0 || fw > w || fh > h {
                return Err(AssetLoadError::Corrupted(
                    "APNG フレーム寸法が不正です".to_owned(),
                ));
            }
        }
        if actual_frames != expected_frames {
            return Err(AssetLoadError::Corrupted(format!(
                "APNG 実フレーム数 ({actual_frames}) が acTL ({expected_frames}) と一致しません"
            )));
        }
        return Ok((actual_frames, None));
    }

    let total = decoder.total_bytes();
    if total > limits.max_decoded_bytes || total > reserved_budget {
        return Err(AssetLoadError::TooLarge);
    }
    let buf_len = usize::try_from(total).map_err(|_| AssetLoadError::TooLarge)?;
    let mut buf = vec![0u8; buf_len];
    decoder
        .read_image(&mut buf)
        .map_err(|e| map_image_decode_err("PNG 実デコード失敗", e))?;

    // Direct PDF `/FlateDecode` with `/Predictor 15` supports 8-bit non-interlaced Grayscale (0) & RGB (2)
    let png_pdf = if info.interlace == 0 && info.bit_depth == 8 && matches!(info.color_type, 0 | 2)
    {
        Some(PngPdfStream {
            bit_depth: info.bit_depth,
            color_type: info.color_type,
            idat_bytes: idat,
        })
    } else {
        None
    };
    Ok((1, png_pdf))
}

fn decode_and_verify_jpeg(
    bytes: &[u8],
    expected_w: u32,
    expected_h: u32,
    limits: ImageSafetyLimits,
    img_limits: ImageCrateLimits,
) -> Result<(), AssetLoadError> {
    let mut decoder = image::codecs::jpeg::JpegDecoder::new(Cursor::new(bytes))
        .map_err(|e| map_image_decode_err("JPEG デコーダ初期化失敗", e))?;
    decoder
        .set_limits(img_limits)
        .map_err(|e| map_image_decode_err("JPEG 上限適用失敗", e))?;
    let (w, h) = decoder.dimensions();
    if w != expected_w || h != expected_h {
        return Err(AssetLoadError::Corrupted(
            "JPEG ヘッダとデコーダ寸法が一致しません".to_owned(),
        ));
    }
    let total = decoder.total_bytes();
    if total > limits.max_decoded_bytes {
        return Err(AssetLoadError::TooLarge);
    }
    let buf_len = usize::try_from(total).map_err(|_| AssetLoadError::TooLarge)?;
    let mut buf = vec![0u8; buf_len];
    decoder
        .read_image(&mut buf)
        .map_err(|e| map_image_decode_err("JPEG 実デコード失敗", e))?;
    Ok(())
}

fn decode_and_verify_gif(
    bytes: &[u8],
    expected_w: u32,
    expected_h: u32,
    expected_frames: u32,
    limits: ImageSafetyLimits,
    img_limits: ImageCrateLimits,
) -> Result<u32, AssetLoadError> {
    let mut decoder = image::codecs::gif::GifDecoder::new(Cursor::new(bytes))
        .map_err(|e| map_image_decode_err("GIF デコーダ初期化失敗", e))?;
    decoder
        .set_limits(img_limits)
        .map_err(|e| map_image_decode_err("GIF 上限適用失敗", e))?;
    let (w, h) = decoder.dimensions();
    if w != expected_w || h != expected_h {
        return Err(AssetLoadError::Corrupted(
            "GIF ヘッダとデコーダ寸法が一致しません".to_owned(),
        ));
    }

    let mut actual_frames = 0u32;
    let frames = decoder.into_frames();
    for frame_res in frames {
        actual_frames = actual_frames.saturating_add(1);
        if actual_frames > expected_frames || actual_frames > limits.max_frames {
            return Err(AssetLoadError::TooLarge);
        }
        let frame = frame_res.map_err(|e| map_image_decode_err("GIF フレームデコード失敗", e))?;
        let (fw, fh) = frame.buffer().dimensions();
        if fw == 0 || fh == 0 || fw > w || fh > h {
            return Err(AssetLoadError::Corrupted(
                "GIF フレーム寸法がキャンバスと不整合です".to_owned(),
            ));
        }
    }
    if actual_frames == 0 {
        return Err(AssetLoadError::Corrupted(
            "GIF に有効なデコード可能フレームがありません".to_owned(),
        ));
    }
    Ok(actual_frames)
}

fn decode_and_verify_webp(
    bytes: &[u8],
    expected_w: u32,
    expected_h: u32,
    expected_frames: u32,
    limits: ImageSafetyLimits,
    img_limits: ImageCrateLimits,
) -> Result<u32, AssetLoadError> {
    let mut decoder = image::codecs::webp::WebPDecoder::new(Cursor::new(bytes))
        .map_err(|e| map_image_decode_err("WebP デコーダ初期化失敗", e))?;
    decoder
        .set_limits(img_limits)
        .map_err(|e| map_image_decode_err("WebP 上限適用失敗", e))?;
    let (w, h) = decoder.dimensions();
    if w != expected_w || h != expected_h {
        return Err(AssetLoadError::Corrupted(
            "WebP ヘッダとデコーダ寸法が一致しません".to_owned(),
        ));
    }

    if decoder.has_animation() {
        let mut actual_frames = 0u32;
        let frames = decoder.into_frames();
        for frame_res in frames {
            actual_frames = actual_frames.saturating_add(1);
            if actual_frames > expected_frames || actual_frames > limits.max_frames {
                return Err(AssetLoadError::TooLarge);
            }
            let frame =
                frame_res.map_err(|e| map_image_decode_err("WebP フレームデコード失敗", e))?;
            let (fw, fh) = frame.buffer().dimensions();
            if fw == 0 || fh == 0 || fw > w || fh > h {
                return Err(AssetLoadError::Corrupted(
                    "WebP フレーム寸法がキャンバスと不整合です".to_owned(),
                ));
            }
        }
        if actual_frames == 0 {
            return Err(AssetLoadError::Corrupted(
                "WebP アニメーションに有効なフレームがありません".to_owned(),
            ));
        }
        return Ok(actual_frames);
    }

    let total = decoder.total_bytes();
    if total > limits.max_decoded_bytes {
        return Err(AssetLoadError::TooLarge);
    }
    let buf_len = usize::try_from(total).map_err(|_| AssetLoadError::TooLarge)?;
    let mut buf = vec![0u8; buf_len];
    decoder
        .read_image(&mut buf)
        .map_err(|e| map_image_decode_err("WebP 実デコード失敗", e))?;
    Ok(1)
}

fn parse_and_verify_jpeg(bytes: &[u8]) -> Result<(u32, u32, u8), AssetLoadError> {
    let mut i = 2usize;
    let mut dims: Option<(u32, u32, u8)> = None;
    let mut seen_sos = false;
    while i + 2 <= bytes.len() {
        if bytes[i] != 0xFF {
            return Err(AssetLoadError::Corrupted(
                "JPEG マーカーが不正です".to_owned(),
            ));
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let marker = bytes[i];
        i += 1;
        if marker == 0xD9 {
            // EOI reached before SOS
            return Err(AssetLoadError::Corrupted(
                "JPEG に画像スキャンデータ (SOS) がありません".to_owned(),
            ));
        }
        if marker == 0xDA {
            // Start of Scan: verify scan header length and confirm EOI (0xFF 0xD9) exists in entropy stream
            if i + 2 > bytes.len() {
                return Err(AssetLoadError::Corrupted(
                    "JPEG SOS ヘッダが途中で途切れています".to_owned(),
                ));
            }
            let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
            if seg_len < 2 || i + seg_len > bytes.len() {
                return Err(AssetLoadError::Corrupted(
                    "JPEG SOS セグメント長が不正です".to_owned(),
                ));
            }
            seen_sos = true;
            i += seg_len;
            break;
        }
        if (0xD0..=0xD8).contains(&marker) || marker == 0x01 {
            continue;
        }
        if i + 2 > bytes.len() {
            return Err(AssetLoadError::Corrupted(
                "JPEG セグメントが途中で途切れています".to_owned(),
            ));
        }
        let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > bytes.len() {
            return Err(AssetLoadError::Corrupted(
                "JPEG セグメント長が不正です".to_owned(),
            ));
        }
        if matches!(marker, 0xC0..=0xC3) && seg_len >= 9 && dims.is_none() {
            let h = u32::from(u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]));
            let w = u32::from(u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]));
            let comp = bytes[i + 7];
            if !matches!(comp, 1 | 3 | 4) {
                return Err(AssetLoadError::Corrupted(
                    "JPEG コンポーネント数が不正です".to_owned(),
                ));
            }
            dims = Some((w, h, comp));
        }
        i += seg_len;
    }

    let Some((w, h, comp)) = dims else {
        return Err(AssetLoadError::Corrupted(
            "JPEG SOF ヘッダが見つかりません".to_owned(),
        ));
    };
    if !seen_sos {
        return Err(AssetLoadError::Corrupted(
            "JPEG SOS スキャンヘッダが見つかりません".to_owned(),
        ));
    }
    // Verify EOI marker (0xFF 0xD9) exists after SOS (reject truncated JPEGs)
    let mut found_eoi = false;
    let mut j = i;
    while j + 1 < bytes.len() {
        if bytes[j] == 0xFF {
            let next = bytes[j + 1];
            if next == 0xD9 {
                found_eoi = true;
                break;
            }
            if next == 0x00 || (0xD0..=0xD7).contains(&next) {
                j += 2;
                continue;
            }
        }
        j += 1;
    }
    if !found_eoi {
        return Err(AssetLoadError::Corrupted(
            "JPEG 終端マーカー (EOI) が欠落しています".to_owned(),
        ));
    }
    Ok((w, h, comp))
}

fn parse_and_verify_gif(bytes: &[u8], max_frames: u32) -> Result<(u32, u32, u32), AssetLoadError> {
    let w = u32::from(u16::from_le_bytes([bytes[6], bytes[7]]));
    let h = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
    let packed = bytes[10];
    let mut pos = 13usize;
    if (packed & 0x80) != 0 {
        let gct_entries = 1usize << ((packed & 0x07) + 1);
        pos = pos.saturating_add(gct_entries * 3);
    }
    if pos > bytes.len() {
        return Err(AssetLoadError::Corrupted(
            "GIF カラーテーブルが途中で途切れています".to_owned(),
        ));
    }

    let mut frames = 0u32;
    let mut seen_trailer = false;
    while pos < bytes.len() {
        match bytes[pos] {
            0x3B => {
                seen_trailer = true;
                break;
            }
            0x2C => {
                // Image Descriptor: verify per-frame dimensions stay within logical screen bounds (B-P6-R2-02)
                if pos + 10 > bytes.len() {
                    return Err(AssetLoadError::Corrupted(
                        "GIF 画像記述子が途中で途切れています".to_owned(),
                    ));
                }
                let f_left = u32::from(u16::from_le_bytes([bytes[pos + 1], bytes[pos + 2]]));
                let f_top = u32::from(u16::from_le_bytes([bytes[pos + 3], bytes[pos + 4]]));
                let f_w = u32::from(u16::from_le_bytes([bytes[pos + 5], bytes[pos + 6]]));
                let f_h = u32::from(u16::from_le_bytes([bytes[pos + 7], bytes[pos + 8]]));
                if f_w == 0
                    || f_h == 0
                    || f_left.saturating_add(f_w) > w
                    || f_top.saturating_add(f_h) > h
                {
                    return Err(AssetLoadError::Corrupted(
                        "GIF 個別フレーム寸法が論理画面サイズと不整合です".to_owned(),
                    ));
                }
                frames = frames.saturating_add(1);
                if frames > max_frames {
                    return Err(AssetLoadError::TooLarge);
                }
                let img_packed = bytes[pos + 9];
                pos += 10;
                if (img_packed & 0x80) != 0 {
                    let lct_entries = 1usize << ((img_packed & 0x07) + 1);
                    pos = pos.saturating_add(lct_entries * 3);
                }
                // LZW minimum code size + sub-blocks
                if pos >= bytes.len() {
                    return Err(AssetLoadError::Corrupted(
                        "GIF LZW データが途中で途切れています".to_owned(),
                    ));
                }
                pos += 1;
                pos = skip_gif_sub_blocks(bytes, pos)?;
            }
            0x21 => {
                // Extension block
                if pos + 2 > bytes.len() {
                    return Err(AssetLoadError::Corrupted(
                        "GIF 拡張ブロックが途中で途切れています".to_owned(),
                    ));
                }
                pos += 2;
                pos = skip_gif_sub_blocks(bytes, pos)?;
            }
            0x00 => {
                pos += 1;
            }
            _ => {
                return Err(AssetLoadError::Corrupted(
                    "GIF ストリームに不正なブロック識別子があります".to_owned(),
                ));
            }
        }
    }
    if !seen_trailer || frames == 0 {
        return Err(AssetLoadError::Corrupted(
            "GIF 終端トレーラまたは画像フレームが欠落しています".to_owned(),
        ));
    }
    Ok((w, h, frames))
}

fn skip_gif_sub_blocks(bytes: &[u8], mut pos: usize) -> Result<usize, AssetLoadError> {
    loop {
        if pos >= bytes.len() {
            return Err(AssetLoadError::Corrupted(
                "GIF サブブロックが途中で途切れています".to_owned(),
            ));
        }
        let sub_len = bytes[pos] as usize;
        pos += 1;
        if sub_len == 0 {
            return Ok(pos);
        }
        if pos + sub_len > bytes.len() {
            return Err(AssetLoadError::Corrupted(
                "GIF サブブロック長がファイル末尾を超えています".to_owned(),
            ));
        }
        pos += sub_len;
    }
}

fn parse_and_verify_webp(bytes: &[u8], max_frames: u32) -> Result<(u32, u32, u32), AssetLoadError> {
    let riff_size = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    let total_expected = riff_size.saturating_add(8);
    if total_expected > bytes.len() || total_expected < 20 {
        return Err(AssetLoadError::Corrupted(
            "WebP RIFF サイズが不正または途中切断されています".to_owned(),
        ));
    }
    let chunk = &bytes[12..16];
    if chunk == b"VP8X" && bytes.len() >= 30 {
        let flags = bytes[20];
        let w = 1 + u32::from_le_bytes([bytes[24], bytes[25], bytes[26], 0]);
        let h = 1 + u32::from_le_bytes([bytes[27], bytes[28], bytes[29], 0]);
        let mut frames = 0u32;
        let mut pos = 12usize;
        while pos + 8 <= total_expected {
            let cid = &bytes[pos..pos + 4];
            let clen = u32::from_le_bytes([
                bytes[pos + 4],
                bytes[pos + 5],
                bytes[pos + 6],
                bytes[pos + 7],
            ]) as usize;
            let padded = clen.saturating_add(clen & 1);
            let next = pos.saturating_add(8).saturating_add(padded);
            if pos.saturating_add(8).saturating_add(clen) > total_expected {
                return Err(AssetLoadError::Corrupted(
                    "WebP チャンクが途中で途切れています".to_owned(),
                ));
            }
            if cid == b"ANMF" {
                if clen < 16 {
                    return Err(AssetLoadError::Corrupted(
                        "WebP ANMF フレームヘッダが短すぎます".to_owned(),
                    ));
                }
                let p = pos + 8;
                let fx =
                    u32::from_le_bytes([bytes[p], bytes[p + 1], bytes[p + 2], 0]).saturating_mul(2);
                let fy = u32::from_le_bytes([bytes[p + 3], bytes[p + 4], bytes[p + 5], 0])
                    .saturating_mul(2);
                let fw = 1 + u32::from_le_bytes([bytes[p + 6], bytes[p + 7], bytes[p + 8], 0]);
                let fh = 1 + u32::from_le_bytes([bytes[p + 9], bytes[p + 10], bytes[p + 11], 0]);
                if fx.saturating_add(fw) > w || fy.saturating_add(fh) > h {
                    return Err(AssetLoadError::Corrupted(
                        "WebP ANMF フレーム寸法が VP8X キャンバスと不整合です".to_owned(),
                    ));
                }
                frames = frames.saturating_add(1);
                if frames > max_frames {
                    return Err(AssetLoadError::TooLarge);
                }
            }
            pos = next;
        }
        let frame_count = if (flags & 0x02) != 0 {
            frames.max(1)
        } else {
            1
        };
        return Ok((w, h, frame_count));
    }
    if chunk == b"VP8 " && bytes.len() >= 30 && &bytes[23..26] == b"\x9d\x01\x2a" {
        let clen = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]) as usize;
        if 20usize.saturating_add(clen) > total_expected {
            return Err(AssetLoadError::Corrupted(
                "WebP VP8 チャンクが途中で途切れています".to_owned(),
            ));
        }
        let w = u32::from(u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3FFF);
        let h = u32::from(u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3FFF);
        return Ok((w, h, 1));
    }
    if chunk == b"VP8L" && bytes.len() >= 25 && bytes[20] == 0x2F {
        let clen = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]) as usize;
        if 20usize.saturating_add(clen) > total_expected {
            return Err(AssetLoadError::Corrupted(
                "WebP VP8L チャンクが途中で途切れています".to_owned(),
            ));
        }
        let b0 = u32::from(bytes[21]);
        let b1 = u32::from(bytes[22]);
        let b2 = u32::from(bytes[23]);
        let b3 = u32::from(bytes[24]);
        let w = 1 + (((b1 & 0x3F) << 8) | b0);
        let h = 1 + (((b3 & 0x0F) << 10) | (b2 << 2) | ((b1 & 0xC0) >> 6));
        return Ok((w, h, 1));
    }
    Err(AssetLoadError::Corrupted(
        "WebP ヘッダを解析できません".to_owned(),
    ))
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0;
    while i + 3 <= input.len() {
        let n =
            (u32::from(input[i]) << 16) | (u32::from(input[i + 1]) << 8) | u32::from(input[i + 2]);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push(TABLE[(n & 63) as usize] as char);
        i += 3;
    }
    let rem = input.len() - i;
    if rem == 1 {
        let n = u32::from(input[i]) << 16;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push('=');
        out.push('=');
    } else if rem == 2 {
        let n = (u32::from(input[i]) << 16) | (u32::from(input[i + 1]) << 8);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push('=');
    }
    out
}

struct ExportAssetCache {
    tracker: ImageBudgetTracker,
    resolved: HashMap<String, Result<ValidatedImage, AssetLoadError>>,
    leases: Vec<ImageBudgetLease>,
}

impl ExportAssetCache {
    fn new(budget: ImageBudgetLimits) -> Self {
        Self {
            tracker: ImageBudgetTracker::new(budget),
            resolved: HashMap::new(),
            leases: Vec::new(),
        }
    }

    fn get_or_load(
        &mut self,
        rel: &str,
        opts: &ExportOptions,
    ) -> Result<ValidatedImage, AssetLoadError> {
        if let Some(cached) = self.resolved.get(rel) {
            return cached.clone();
        }
        let loaded = match load_and_validate_local_image(rel, opts) {
            Ok((valid, lease)) => match self
                .tracker
                .try_reserve(valid.bytes.len(), valid.decoded_bytes)
            {
                Ok(()) => {
                    if let Some(l) = lease {
                        self.leases.push(l);
                    }
                    Ok(valid)
                }
                Err(e) => Err(e),
            },
            Err(e) => Err(e),
        };
        self.resolved.insert(rel.to_owned(), loaded.clone());
        loaded
    }
}

fn load_and_validate_local_image(
    rel: &str,
    opts: &ExportOptions,
) -> Result<(ValidatedImage, Option<ImageBudgetLease>), AssetLoadError> {
    let app_budget = opts.app_image_budget.as_ref();
    if let Some(pre) = opts.preloaded_assets.get(rel) {
        return match pre {
            Ok(bytes) => validate_and_acquire_image(bytes, opts.image_limits, app_budget),
            Err(e) => Err(e.clone()),
        };
    }
    let Some(base_dir) = opts.doc_base_dir.as_deref() else {
        return Err(AssetLoadError::Missing);
    };
    let resolved = resolve_safe_local_asset(base_dir, rel).map_err(|reason| {
        if reason.contains("見つかりません") {
            AssetLoadError::Missing
        } else {
            AssetLoadError::RejectedUnsafe(reason)
        }
    })?;
    let meta = std::fs::metadata(&resolved).map_err(|_| AssetLoadError::Missing)?;
    if meta.len() > opts.image_limits.max_file_bytes as u64 {
        return Err(AssetLoadError::TooLarge);
    }
    let bytes = std::fs::read(&resolved).map_err(|_| AssetLoadError::Missing)?;
    validate_and_acquire_image(&bytes, opts.image_limits, app_budget)
}

/// Collects all unique `ImageSource::LocalRelative` paths referenced in `doc`
/// so callers can pre-load them via `momiji_storage::read_safe_relative_asset` on a worker thread.
pub fn collect_local_image_paths(doc: &MarkdownDocument) -> Vec<String> {
    let mut out = Vec::new();
    for b in &doc.blocks {
        collect_block_images(b, &mut out);
    }
    out.sort();
    out.dedup();
    out
}

fn collect_block_images(block: &MarkdownBlock, out: &mut Vec<String>) {
    match &block.kind {
        MarkdownBlockKind::Heading { inlines, .. } | MarkdownBlockKind::Paragraph { inlines } => {
            collect_inline_images(inlines, out);
        }
        MarkdownBlockKind::BlockQuote { blocks }
        | MarkdownBlockKind::FootnoteDefinition { blocks, .. } => {
            for b in blocks {
                collect_block_images(b, out);
            }
        }
        MarkdownBlockKind::List { items, .. } => {
            for item in items {
                collect_inline_images(&item.inlines, out);
                for sb in &item.sub_blocks {
                    collect_block_images(sb, out);
                }
            }
        }
        MarkdownBlockKind::Table { headers, rows, .. } => {
            for c in headers {
                collect_inline_images(c, out);
            }
            for r in rows {
                for c in r {
                    collect_inline_images(c, out);
                }
            }
        }
        _ => {}
    }
}

fn collect_inline_images(inlines: &[InlineSpan], out: &mut Vec<String>) {
    for span in inlines {
        match span {
            InlineSpan::Image {
                source: ImageSource::LocalRelative(rel),
                ..
            } => out.push(rel.clone()),
            InlineSpan::Strong(c)
            | InlineSpan::Emphasis(c)
            | InlineSpan::Strikethrough(c)
            | InlineSpan::Link { children: c, .. } => collect_inline_images(c, out),
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// HTML Export
// ---------------------------------------------------------------------------

pub fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Checked HTML export that refuses any truncated document (including individual
/// code block, table, nested block, or nesting-depth truncation) unless `opts.allow_partial_export`
/// is true (B-P6-05 / B-P6-R1-03), and supports cooperative cancellation (B-P6-R1-04).
pub fn export_markdown_to_html_checked(
    doc: &MarkdownDocument,
    opts: &ExportOptions,
) -> Result<(String, ExportReport), ExportError> {
    if opts.is_cancelled() {
        return Err(ExportError::Cancelled);
    }
    if !opts.allow_partial_export
        && let Some(reason) = doc.has_any_truncation()
    {
        return Err(ExportError::TruncatedDocument {
            parsed_bytes: doc.parsed_bytes,
            total_bytes: doc.total_bytes,
            reason,
        });
    }
    export_markdown_to_html_inner(doc, opts)
}

pub fn export_markdown_to_html(
    doc: &MarkdownDocument,
    opts: &ExportOptions,
) -> (String, ExportReport) {
    export_markdown_to_html_inner(doc, opts).unwrap_or_default()
}

fn export_markdown_to_html_inner(
    doc: &MarkdownDocument,
    opts: &ExportOptions,
) -> Result<(String, ExportReport), ExportError> {
    let mut report = ExportReport::default();
    let mut asset_cache = ExportAssetCache::new(opts.image_budget);
    let title = if opts.title.trim().is_empty() {
        "Momiji Editor Markdown Export"
    } else {
        opts.title.trim()
    };
    let (bg, fg, muted, border, code_bg, accent) = match opts.theme {
        ExportTheme::Light => (
            "#ffffff", "#1f2328", "#57606a", "#d0d7de", "#f6f8fa", "#0969da",
        ),
        ExportTheme::Dark => (
            "#1c2128", "#e6edf3", "#8b949e", "#30363d", "#262c36", "#58a6ff",
        ),
    };

    let mut html = String::with_capacity(4096);
    let _ = write!(
        html,
        "<!DOCTYPE html>\n<html lang=\"ja\">\n<head>\n<meta charset=\"UTF-8\">\n\
         <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; img-src data:;\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1.0\">\n\
         <title>{}</title>\n<style>\n\
         :root {{ color-scheme: {}; }}\n\
         body {{ margin: 0 auto; max-width: 860px; padding: 32px 28px; background: {bg}; color: {fg}; \
         font-family: \"Hiragino Sans\", \"Hiragino Kaku Gothic ProN\", \"Yu Gothic\", \"Noto Sans CJK JP\", system-ui, sans-serif; \
         line-height: 1.7; word-break: break-word; }}\n\
         h1, h2, h3, h4, h5, h6 {{ line-height: 1.3; margin: 1.4em 0 0.6em; page-break-after: avoid; }}\n\
         h1, h2 {{ border-bottom: 1px solid {border}; padding-bottom: 0.25em; }}\n\
         p {{ margin: 0.8em 0; }}\n\
         a {{ color: {accent}; text-decoration: underline; }}\n\
         img {{ max-width: 100%; height: auto; border-radius: 4px; margin: 0.5em 0; display: block; }}\n\
         blockquote {{ margin: 1em 0; padding: 0.4em 1em; border-left: 4px solid {border}; color: {muted}; }}\n\
         pre {{ background: {code_bg}; border: 1px solid {border}; border-radius: 6px; padding: 12px 14px; overflow-x: auto; page-break-inside: avoid; }}\n\
         code {{ font-family: \"SF Mono\", \"Menlo\", \"Osaka-Mono\", monospace; font-size: 0.92em; background: {code_bg}; padding: 0.15em 0.35em; border-radius: 4px; }}\n\
         pre code {{ background: none; padding: 0; }}\n\
         table {{ border-collapse: collapse; width: 100%; margin: 1em 0; page-break-inside: avoid; }}\n\
         th, td {{ border: 1px solid {border}; padding: 6px 10px; }}\n\
         th {{ background: {code_bg}; font-weight: 600; }}\n\
         hr {{ border: 0; border-top: 1px solid {border}; margin: 1.5em 0; }}\n\
         .raw-html, .asset-placeholder, .mermaid-fallback {{ background: {code_bg}; border: 1px dashed {border}; padding: 8px 10px; border-radius: 6px; color: {muted}; font-size: 0.9em; }}\n\
         .mermaid-box {{ margin: 1em 0; padding: 12px; border: 1px solid {border}; border-radius: 6px; background: {code_bg}; overflow-x: auto; page-break-inside: avoid; }}\n\
         @media print {{ body {{ max-width: none; padding: 12mm; }} }}\n\
         </style>\n</head>\n<body>\n<main>\n",
        escape_html(title),
        match opts.theme {
            ExportTheme::Light => "light",
            ExportTheme::Dark => "dark",
        }
    );

    for block in &doc.blocks {
        if opts.is_cancelled() {
            return Err(ExportError::Cancelled);
        }
        render_block_html(block, opts, &mut asset_cache, &mut html, &mut report)?;
    }

    html.push_str("</main>\n</body>\n</html>\n");
    Ok((html, report))
}

fn render_block_html(
    block: &MarkdownBlock,
    opts: &ExportOptions,
    asset_cache: &mut ExportAssetCache,
    out: &mut String,
    report: &mut ExportReport,
) -> Result<(), ExportError> {
    if opts.is_cancelled() {
        return Err(ExportError::Cancelled);
    }
    match &block.kind {
        MarkdownBlockKind::Heading {
            level,
            slug,
            inlines,
            ..
        } => {
            let lvl = (*level).clamp(1, 6);
            let _ = write!(out, "<h{lvl} id=\"{}\">", escape_html(slug));
            render_inlines_html(inlines, opts, asset_cache, out, report)?;
            let _ = writeln!(out, "</h{lvl}>");
        }
        MarkdownBlockKind::Paragraph { inlines } => {
            out.push_str("<p>");
            render_inlines_html(inlines, opts, asset_cache, out, report)?;
            out.push_str("</p>\n");
        }
        MarkdownBlockKind::BlockQuote { blocks } => {
            out.push_str("<blockquote>\n");
            for b in blocks {
                render_block_html(b, opts, asset_cache, out, report)?;
            }
            out.push_str("</blockquote>\n");
        }
        MarkdownBlockKind::List {
            ordered,
            start,
            items,
        } => {
            if *ordered {
                if *start != 1 {
                    let _ = writeln!(out, "<ol start=\"{start}\">");
                } else {
                    out.push_str("<ol>\n");
                }
            } else {
                out.push_str("<ul>\n");
            }
            for item in items {
                out.push_str("<li>");
                if let Some(checked) = item.task {
                    out.push_str(if checked { "&#9745; " } else { "&#9744; " });
                }
                render_inlines_html(&item.inlines, opts, asset_cache, out, report)?;
                for sb in &item.sub_blocks {
                    render_block_html(sb, opts, asset_cache, out, report)?;
                }
                out.push_str("</li>\n");
            }
            out.push_str(if *ordered { "</ol>\n" } else { "</ul>\n" });
        }
        MarkdownBlockKind::CodeBlock {
            language,
            code,
            mermaid,
            ..
        } => {
            if let Some(m) = mermaid {
                match m {
                    MermaidResult::Rendered(diag) => {
                        report.mermaid_diagrams += 1;
                        out.push_str("<div class=\"mermaid-box\">");
                        render_mermaid_svg(diag, opts.theme, out);
                        out.push_str("</div>\n");
                        return Ok(());
                    }
                    MermaidResult::Fallback { reason } => {
                        report.mermaid_fallbacks += 1;
                        let _ = writeln!(
                            out,
                            "<div class=\"mermaid-fallback\"><div>Mermaid フォールバック: {}</div><pre><code>{}</code></pre></div>",
                            escape_html(reason),
                            escape_html(code)
                        );
                        return Ok(());
                    }
                }
            }
            if let Some(lang) = language {
                let _ = writeln!(
                    out,
                    "<pre><code class=\"language-{}\">{}</code></pre>",
                    escape_html(lang),
                    escape_html(code)
                );
            } else {
                let _ = writeln!(out, "<pre><code>{}</code></pre>", escape_html(code));
            }
        }
        MarkdownBlockKind::Table {
            alignments,
            headers,
            rows,
            ..
        } => {
            out.push_str("<table>\n<thead><tr>");
            for (idx, cell) in headers.iter().enumerate() {
                let align = table_align_style(alignments.get(idx).copied());
                let _ = write!(out, "<th{align}>");
                render_inlines_html(cell, opts, asset_cache, out, report)?;
                out.push_str("</th>");
            }
            out.push_str("</tr></thead>\n<tbody>\n");
            for row in rows {
                out.push_str("<tr>");
                for (idx, cell) in row.iter().enumerate() {
                    let align = table_align_style(alignments.get(idx).copied());
                    let _ = write!(out, "<td{align}>");
                    render_inlines_html(cell, opts, asset_cache, out, report)?;
                    out.push_str("</td>");
                }
                out.push_str("</tr>\n");
            }
            out.push_str("</tbody>\n</table>\n");
        }
        MarkdownBlockKind::ThematicBreak => {
            out.push_str("<hr>\n");
        }
        MarkdownBlockKind::RawHtmlEscaped { raw } => {
            report.escaped_html_blocks += 1;
            let _ = writeln!(
                out,
                "<pre class=\"raw-html\"><code>{}</code></pre>",
                escape_html(raw)
            );
        }
        MarkdownBlockKind::FootnoteDefinition { label, blocks } => {
            let _ = write!(
                out,
                "<section class=\"footnote\" id=\"fn-{}\"><p><strong>[^{}]</strong></p>",
                escape_html(label),
                escape_html(label)
            );
            for b in blocks {
                render_block_html(b, opts, asset_cache, out, report)?;
            }
            out.push_str("</section>\n");
        }
    }
    Ok(())
}

fn table_align_style(align: Option<TableAlignment>) -> &'static str {
    match align {
        Some(TableAlignment::Left) => " style=\"text-align:left\"",
        Some(TableAlignment::Center) => " style=\"text-align:center\"",
        Some(TableAlignment::Right) => " style=\"text-align:right\"",
        _ => "",
    }
}

fn render_inlines_html(
    inlines: &[InlineSpan],
    opts: &ExportOptions,
    asset_cache: &mut ExportAssetCache,
    out: &mut String,
    report: &mut ExportReport,
) -> Result<(), ExportError> {
    for span in inlines {
        if opts.is_cancelled() {
            return Err(ExportError::Cancelled);
        }
        match span {
            InlineSpan::Text(t) => out.push_str(&escape_html(t)),
            InlineSpan::Strong(c) => {
                out.push_str("<strong>");
                render_inlines_html(c, opts, asset_cache, out, report)?;
                out.push_str("</strong>");
            }
            InlineSpan::Emphasis(c) => {
                out.push_str("<em>");
                render_inlines_html(c, opts, asset_cache, out, report)?;
                out.push_str("</em>");
            }
            InlineSpan::Strikethrough(c) => {
                out.push_str("<del>");
                render_inlines_html(c, opts, asset_cache, out, report)?;
                out.push_str("</del>");
            }
            InlineSpan::Code(c) => {
                let _ = write!(out, "<code>{}</code>", escape_html(c));
            }
            InlineSpan::Link {
                target, children, ..
            } => match target {
                LinkTarget::ExternalUrl(u) => {
                    let _ = write!(
                        out,
                        "<a href=\"{}\" rel=\"noopener noreferrer\">",
                        escape_html(u)
                    );
                    render_inlines_html(children, opts, asset_cache, out, report)?;
                    out.push_str("</a>");
                }
                LinkTarget::DocumentAnchor(a) => {
                    let _ = write!(out, "<a href=\"#{}\">", escape_html(a));
                    render_inlines_html(children, opts, asset_cache, out, report)?;
                    out.push_str("</a>");
                }
                LinkTarget::LocalDocument(p) => {
                    let _ = write!(
                        out,
                        "<span class=\"local-link\" data-path=\"{}\">",
                        escape_html(p)
                    );
                    render_inlines_html(children, opts, asset_cache, out, report)?;
                    out.push_str("</span>");
                }
                LinkTarget::MomijiNodeLink(n) => {
                    let _ = write!(
                        out,
                        "<span class=\"node-link\" title=\"{}\">",
                        escape_html(n)
                    );
                    render_inlines_html(children, opts, asset_cache, out, report)?;
                    out.push_str("</span>");
                }
                LinkTarget::RejectedUnsafe { .. } => {
                    out.push_str("<span class=\"unsafe-link\">");
                    render_inlines_html(children, opts, asset_cache, out, report)?;
                    out.push_str(" [安全のため無効化]</span>");
                }
            },
            InlineSpan::Image { source, alt, .. } => match source {
                ImageSource::LocalRelative(rel) => match asset_cache.get_or_load(rel, opts) {
                    Ok(valid) => {
                        report.embedded_images += 1;
                        let b64 = base64_encode(&valid.bytes);
                        let _ = write!(
                            out,
                            "<img src=\"data:{};base64,{b64}\" alt=\"{}\" width=\"{}\" height=\"{}\">",
                            valid.format.mime(),
                            escape_html(alt),
                            valid.width,
                            valid.height
                        );
                    }
                    Err(AssetLoadError::Missing) => {
                        report.missing_assets.push(rel.clone());
                        let _ = write!(
                            out,
                            "<span class=\"asset-placeholder\">[画像欠落: {} ({})]</span>",
                            escape_html(if alt.is_empty() { rel } else { alt }),
                            escape_html(rel)
                        );
                    }
                    Err(AssetLoadError::RejectedUnsafe(reason))
                    | Err(AssetLoadError::BudgetExceeded(reason)) => {
                        report.rejected_assets.push(rel.clone());
                        let _ = write!(
                            out,
                            "<span class=\"asset-placeholder\">[画像拒否: {} ({})]</span>",
                            escape_html(alt),
                            escape_html(&reason)
                        );
                    }
                    Err(AssetLoadError::TooLarge) => {
                        report.rejected_assets.push(rel.clone());
                        let _ = write!(
                            out,
                            "<span class=\"asset-placeholder\">[画像サイズ上限超過: {}]</span>",
                            escape_html(rel)
                        );
                    }
                    Err(AssetLoadError::UnsupportedFormat(reason))
                    | Err(AssetLoadError::Corrupted(reason)) => {
                        report.unsupported_assets.push(rel.clone());
                        let _ = write!(
                            out,
                            "<span class=\"asset-placeholder\">[画像未対応/破損: {} ({})]</span>",
                            escape_html(rel),
                            escape_html(&reason)
                        );
                    }
                },
                ImageSource::RemoteBlocked { url } => {
                    report.blocked_remote_images += 1;
                    let _ = write!(
                        out,
                        "<span class=\"asset-placeholder\">[外部画像ブロック: {} ({})]</span>",
                        escape_html(alt),
                        escape_html(url)
                    );
                }
                ImageSource::RejectedUnsafe { raw, .. } => {
                    report.rejected_assets.push(raw.clone());
                    let _ = write!(
                        out,
                        "<span class=\"asset-placeholder\">[不正画像を拒否: {}]</span>",
                        escape_html(alt)
                    );
                }
            },
            InlineSpan::FootnoteReference(label) => {
                let _ = write!(
                    out,
                    "<sup><a href=\"#fn-{}\">[^{}]</a></sup>",
                    escape_html(label),
                    escape_html(label)
                );
            }
            InlineSpan::SoftBreak => out.push('\n'),
            InlineSpan::HardBreak => out.push_str("<br>\n"),
            InlineSpan::InlineHtmlEscaped(raw) => {
                let _ = write!(out, "<code>{}</code>", escape_html(raw));
            }
        }
    }
    Ok(())
}

fn render_mermaid_svg(diag: &MermaidDiagram, theme: ExportTheme, out: &mut String) {
    let (stroke, fill, text_color) = match theme {
        ExportTheme::Light => ("#2d5a47", "#f2f7f4", "#1f2328"),
        ExportTheme::Dark => ("#6fb392", "#23302a", "#e6edf3"),
    };
    let _ = writeln!(
        out,
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{:.0}\" height=\"{:.0}\" viewBox=\"0 0 {:.0} {:.0}\">",
        diag.width, diag.height, diag.width, diag.height
    );
    for &(x, y1, y2) in &diag.lifelines {
        let _ = writeln!(
            out,
            "<line x1=\"{x:.1}\" y1=\"{y1:.1}\" x2=\"{x:.1}\" y2=\"{y2:.1}\" stroke=\"{stroke}\" stroke-dasharray=\"4 4\" stroke-width=\"1.2\"/>"
        );
    }
    for e in &diag.edges {
        let dash = if e.dashed {
            " stroke-dasharray=\"5 4\""
        } else {
            ""
        };
        let _ = writeln!(
            out,
            "<line x1=\"{:.1}\" y1=\"{:.1}\" x2=\"{:.1}\" y2=\"{:.1}\" stroke=\"{stroke}\" stroke-width=\"1.6\"{dash}/>",
            e.from_x, e.from_y, e.to_x, e.to_y
        );
        if let Some(lbl) = &e.label {
            let mx = (e.from_x + e.to_x) * 0.5;
            let my = (e.from_y + e.to_y) * 0.5 - 4.0;
            let _ = writeln!(
                out,
                "<text x=\"{mx:.1}\" y=\"{my:.1}\" text-anchor=\"middle\" font-size=\"11\" fill=\"{text_color}\">{}</text>",
                escape_html(lbl)
            );
        }
    }
    for n in &diag.nodes {
        let rx = match n.shape {
            MermaidNodeShape::Rounded | MermaidNodeShape::Stadium => "10",
            MermaidNodeShape::Circle | MermaidNodeShape::StateTerminal => "18",
            _ => "3",
        };
        let _ = writeln!(
            out,
            "<rect x=\"{:.1}\" y=\"{:.1}\" width=\"{:.1}\" height=\"{:.1}\" rx=\"{rx}\" fill=\"{fill}\" stroke=\"{stroke}\" stroke-width=\"1.5\"/>",
            n.x, n.y, n.w, n.h
        );
        let cx = n.x + n.w * 0.5;
        let cy = n.y + n.h * 0.5 + 4.0;
        let _ = writeln!(
            out,
            "<text x=\"{cx:.1}\" y=\"{cy:.1}\" text-anchor=\"middle\" font-size=\"12\" fill=\"{text_color}\">{}</text>",
            escape_html(&n.label)
        );
    }
    out.push_str("</svg>");
}

// ---------------------------------------------------------------------------
// Pure-Rust PDF 1.4 Export with CJK, Real Images, Tables, Code, and Themes (B-P6-03)
// ---------------------------------------------------------------------------

const PAGE_W: f32 = 595.0; // A4 width in pt
const PAGE_H: f32 = 842.0; // A4 height in pt
const MARGIN_X: f32 = 48.0;
const MARGIN_TOP: f32 = 52.0;
const MARGIN_BOTTOM: f32 = 52.0;

#[derive(Clone, Copy)]
struct PdfColors {
    page_bg: (f32, f32, f32),
    text: (f32, f32, f32),
    muted: (f32, f32, f32),
    border: (f32, f32, f32),
    surface: (f32, f32, f32),
    code_bg: (f32, f32, f32),
    quote_bar: (f32, f32, f32),
    diagram_bg: (f32, f32, f32),
    diagram_node: (f32, f32, f32),
    diagram_stroke: (f32, f32, f32),
}

fn pdf_colors(theme: ExportTheme) -> PdfColors {
    match theme {
        ExportTheme::Light => PdfColors {
            page_bg: (1.0, 1.0, 1.0),
            text: (0.12, 0.14, 0.16),
            muted: (0.38, 0.42, 0.46),
            border: (0.80, 0.83, 0.86),
            surface: (0.95, 0.96, 0.97),
            code_bg: (0.96, 0.97, 0.98),
            quote_bar: (0.65, 0.70, 0.75),
            diagram_bg: (0.96, 0.98, 0.97),
            diagram_node: (0.92, 0.96, 0.94),
            diagram_stroke: (0.18, 0.35, 0.28),
        },
        ExportTheme::Dark => PdfColors {
            page_bg: (0.11, 0.13, 0.16),
            text: (0.90, 0.93, 0.95),
            muted: (0.58, 0.63, 0.68),
            border: (0.24, 0.28, 0.33),
            surface: (0.15, 0.18, 0.22),
            code_bg: (0.15, 0.17, 0.21),
            quote_bar: (0.38, 0.44, 0.50),
            diagram_bg: (0.14, 0.17, 0.20),
            diagram_node: (0.17, 0.24, 0.20),
            diagram_stroke: (0.44, 0.70, 0.57),
        },
    }
}

fn pdf_token_rgb(kind: TokenKind, theme: ExportTheme) -> (f32, f32, f32) {
    match theme {
        ExportTheme::Light => match kind {
            TokenKind::Keyword => (0.81, 0.13, 0.18),
            TokenKind::Comment => (0.43, 0.47, 0.51),
            TokenKind::String => (0.04, 0.19, 0.41),
            TokenKind::Number => (0.02, 0.31, 0.68),
            TokenKind::Type => (0.51, 0.31, 0.87),
            TokenKind::RegexHighlight => (0.60, 0.40, 0.0),
            TokenKind::Plain => (0.12, 0.14, 0.16),
        },
        ExportTheme::Dark => match kind {
            TokenKind::Keyword => (1.0, 0.48, 0.45),
            TokenKind::Comment => (0.55, 0.58, 0.62),
            TokenKind::String => (0.65, 0.84, 1.0),
            TokenKind::Number => (0.47, 0.75, 1.0),
            TokenKind::Type => (0.82, 0.66, 1.0),
            TokenKind::RegexHighlight => (0.95, 0.80, 0.38),
            TokenKind::Plain => (0.90, 0.93, 0.95),
        },
    }
}

enum PdfImagePayload {
    Jpeg {
        width: u32,
        height: u32,
        components: u8,
        bytes: Vec<u8>,
    },
    PngIdat {
        width: u32,
        height: u32,
        color_type: u8,
        idat: Vec<u8>,
    },
}

struct PdfBuilder {
    theme: ExportTheme,
    colors: PdfColors,
    pages: Vec<String>,
    cur: String,
    y: f32,
    images: Vec<PdfImagePayload>,
}

impl PdfBuilder {
    fn new(theme: ExportTheme) -> Self {
        let colors = pdf_colors(theme);
        let mut b = Self {
            theme,
            colors,
            pages: Vec::new(),
            cur: String::with_capacity(4096),
            y: PAGE_H - MARGIN_TOP,
            images: Vec::new(),
        };
        b.paint_page_background();
        b
    }

    fn paint_page_background(&mut self) {
        if self.theme == ExportTheme::Dark {
            let (r, g, b) = self.colors.page_bg;
            let _ = writeln!(
                self.cur,
                "q {r:.3} {g:.3} {b:.3} rg 0 0 {PAGE_W:.1} {PAGE_H:.1} re f Q"
            );
        }
    }

    fn ensure_space(&mut self, needed: f32) {
        if self.y - needed < MARGIN_BOTTOM {
            self.new_page();
        }
    }

    fn new_page(&mut self) {
        let finished = std::mem::take(&mut self.cur);
        self.pages.push(finished);
        self.y = PAGE_H - MARGIN_TOP;
        self.paint_page_background();
    }

    fn wrap_lines(text: &str, max_w: f32, font_size: f32) -> Vec<String> {
        let mut out = Vec::new();
        for raw_line in text.split('\n') {
            if raw_line.is_empty() {
                out.push(String::new());
                continue;
            }
            let mut cur_line = String::new();
            let mut cur_w = 0.0f32;
            for ch in raw_line.chars() {
                let cw = char_width_pt(ch, font_size);
                if cur_w + cw > max_w && !cur_line.is_empty() {
                    out.push(std::mem::take(&mut cur_line));
                    cur_w = 0.0;
                }
                cur_line.push(ch);
                cur_w += cw;
            }
            if !cur_line.is_empty() {
                out.push(cur_line);
            }
        }
        if out.is_empty() {
            out.push(String::new());
        }
        out
    }

    fn draw_text_at(
        &mut self,
        x: f32,
        y_baseline: f32,
        font_size: f32,
        text: &str,
        rgb: (f32, f32, f32),
    ) {
        if text.is_empty() {
            return;
        }
        let hex = encode_pdf_utf16be_hex(text);
        let _ = writeln!(
            self.cur,
            "BT {:.3} {:.3} {:.3} rg /F1 {font_size:.1} Tf {x:.1} {y_baseline:.1} Td <{hex}> Tj ET",
            rgb.0, rgb.1, rgb.2
        );
    }

    fn draw_text_line(&mut self, x: f32, font_size: f32, text: &str, rgb: (f32, f32, f32)) {
        let line_h = font_size * 1.48;
        self.ensure_space(line_h);
        self.draw_text_at(x, self.y - font_size, font_size, text, rgb);
        self.y -= line_h;
    }

    fn draw_wrapped_text(
        &mut self,
        x: f32,
        max_w: f32,
        font_size: f32,
        text: &str,
        rgb: (f32, f32, f32),
    ) {
        for line in Self::wrap_lines(text, max_w, font_size) {
            if line.is_empty() {
                self.y -= font_size * 0.7;
            } else {
                self.draw_text_line(x, font_size, &line, rgb);
            }
        }
    }

    fn draw_hrule(&mut self, x1: f32, x2: f32) {
        self.ensure_space(12.0);
        let y = self.y - 4.0;
        let (r, g, b) = self.colors.border;
        let _ = writeln!(
            self.cur,
            "q {r:.3} {g:.3} {b:.3} RG 0.8 w {x1:.1} {y:.1} m {x2:.1} {y:.1} l S Q"
        );
        self.y -= 12.0;
    }

    fn draw_code_block(
        &mut self,
        x: f32,
        max_w: f32,
        language: Option<&str>,
        code: &str,
        highlighted_lines: &[Vec<HighlightSpan>],
    ) {
        let fs = 8.8f32;
        let line_h = fs * 1.42;
        let pad = 8.0f32;
        let inner_w = (max_w - pad * 2.0).max(80.0);

        if let Some(lang) = language {
            self.draw_text_line(x, 8.0, lang, self.colors.muted);
        }

        let lines: Vec<&str> = code.split('\n').collect();
        for (li, raw_line) in lines.iter().enumerate() {
            // Preserve leading indentation and wrap long code lines safely
            let wrapped = Self::wrap_lines(raw_line, inner_w, fs);
            for (wi, seg) in wrapped.iter().enumerate() {
                self.ensure_space(line_h + 2.0);
                let row_bottom = self.y - line_h;
                let (br, bg, bb) = self.colors.code_bg;
                let (sr, sg, sb) = self.colors.border;
                let _ = writeln!(
                    self.cur,
                    "q {br:.3} {bg:.3} {bb:.3} rg {sr:.3} {sg:.3} {sb:.3} RG 0.4 w {x:.1} {row_bottom:.1} {max_w:.1} {line_h:.1} re f Q"
                );
                let spans = if wi == 0 {
                    highlighted_lines.get(li).map(Vec::as_slice).unwrap_or(&[])
                } else {
                    &[]
                };
                if spans.is_empty() {
                    self.draw_text_at(x + pad, row_bottom + 2.8, fs, seg, self.colors.text);
                } else {
                    let mut cx = x + pad;
                    let mut cursor = 0usize;
                    for sp in spans {
                        if sp.range.start > cursor && sp.range.start <= seg.len() {
                            let plain = &seg[cursor..sp.range.start];
                            self.draw_text_at(cx, row_bottom + 2.8, fs, plain, self.colors.text);
                            cx += text_width_pt(plain, fs);
                        }
                        if sp.range.end <= seg.len() && sp.range.start < sp.range.end {
                            let tok = &seg[sp.range.start..sp.range.end];
                            let col = pdf_token_rgb(sp.kind, self.theme);
                            self.draw_text_at(cx, row_bottom + 2.8, fs, tok, col);
                            cx += text_width_pt(tok, fs);
                            cursor = sp.range.end;
                        }
                    }
                    if cursor < seg.len() {
                        self.draw_text_at(
                            cx,
                            row_bottom + 2.8,
                            fs,
                            &seg[cursor..],
                            self.colors.text,
                        );
                    }
                }
                self.y -= line_h;
            }
        }
        self.y -= 6.0;
    }

    fn draw_table(
        &mut self,
        x: f32,
        max_w: f32,
        alignments: &[TableAlignment],
        headers: &[Vec<InlineSpan>],
        rows: &[Vec<Vec<InlineSpan>>],
    ) {
        let col_count = headers
            .len()
            .max(rows.iter().map(Vec::len).max().unwrap_or(0));
        if col_count == 0 {
            return;
        }
        let fs = 9.2f32;
        let line_h = fs * 1.42;
        let pad_x = 5.0f32;
        let pad_y = 4.0f32;
        let col_w = (max_w / col_count as f32).max(36.0);

        let extract_row = |cells: &[Vec<InlineSpan>]| -> Vec<Vec<String>> {
            (0..col_count)
                .map(|ci| {
                    let mut s = String::new();
                    if let Some(cell) = cells.get(ci) {
                        collect_inlines_plain_text(cell, &mut s);
                    }
                    Self::wrap_lines(&s, (col_w - pad_x * 2.0).max(20.0), fs)
                })
                .collect()
        };

        let draw_grid_row = |pdf: &mut Self, cells: &[Vec<String>], is_header: bool| {
            let max_lines = cells.iter().map(Vec::len).max().unwrap_or(1).max(1);
            let row_h = max_lines as f32 * line_h + pad_y * 2.0;
            pdf.ensure_space(row_h);
            let top_y = pdf.y;
            let bottom_y = top_y - row_h;
            let (sr, sg, sb) = pdf.colors.border;
            for (ci, lines) in cells.iter().enumerate() {
                let cell_x = x + ci as f32 * col_w;
                if is_header {
                    let (fr, fg, fb) = pdf.colors.surface;
                    let _ = writeln!(
                        pdf.cur,
                        "q {fr:.3} {fg:.3} {fb:.3} rg {sr:.3} {sg:.3} {sb:.3} RG 0.6 w {cell_x:.1} {bottom_y:.1} {col_w:.1} {row_h:.1} re B Q"
                    );
                } else {
                    let _ = writeln!(
                        pdf.cur,
                        "q {sr:.3} {sg:.3} {sb:.3} RG 0.5 w {cell_x:.1} {bottom_y:.1} {col_w:.1} {row_h:.1} re S Q"
                    );
                }
                let align = alignments.get(ci).copied().unwrap_or(TableAlignment::None);
                for (li, line) in lines.iter().enumerate() {
                    let tw = text_width_pt(line, fs);
                    let tx = match align {
                        TableAlignment::Right => (cell_x + col_w - pad_x - tw).max(cell_x + pad_x),
                        TableAlignment::Center => (cell_x + (col_w - tw) * 0.5).max(cell_x + pad_x),
                        _ => cell_x + pad_x,
                    };
                    let ty = top_y - pad_y - (li as f32 + 1.0) * line_h + 2.5;
                    pdf.draw_text_at(tx, ty, fs, line, pdf.colors.text);
                }
            }
            pdf.y = bottom_y;
        };

        let header_cells = extract_row(headers);
        draw_grid_row(self, &header_cells, true);
        for row in rows {
            let row_cells = extract_row(row);
            draw_grid_row(self, &row_cells, false);
        }
        self.y -= 8.0;
    }

    /// Embeds a validated JPEG or 8-bit RGB/Grayscale PNG as a native PDF `/XObject /Image`.
    fn draw_validated_image(&mut self, x: f32, max_w: f32, valid: &ValidatedImage) -> bool {
        let payload = match valid.format {
            ImageFormat::Jpeg => Some(PdfImagePayload::Jpeg {
                width: valid.width,
                height: valid.height,
                components: valid.jpeg_components.unwrap_or(3),
                bytes: valid.bytes.clone(),
            }),
            ImageFormat::Png => valid.png_pdf.as_ref().map(|p| PdfImagePayload::PngIdat {
                width: valid.width,
                height: valid.height,
                color_type: p.color_type,
                idat: p.idat_bytes.clone(),
            }),
            _ => None,
        };
        let Some(payload) = payload else {
            return false;
        };
        let img_idx = self.images.len();
        self.images.push(payload);

        let nat_w = valid.width as f32;
        let nat_h = valid.height as f32;
        let max_h = (PAGE_H - MARGIN_TOP - MARGIN_BOTTOM - 24.0).min(380.0);
        let scale = (max_w / nat_w.max(1.0))
            .min(max_h / nat_h.max(1.0))
            .min(1.0);
        let draw_w = nat_w * scale;
        let draw_h = nat_h * scale;
        self.ensure_space(draw_h + 10.0);
        let bottom_y = self.y - draw_h;
        let _ = writeln!(
            self.cur,
            "q {draw_w:.1} 0 0 {draw_h:.1} {x:.1} {bottom_y:.1} cm /Im{} Do Q",
            img_idx + 1
        );
        self.y = bottom_y - 10.0;
        true
    }

    fn draw_mermaid(&mut self, diag: &MermaidDiagram) {
        let usable_w = PAGE_W - MARGIN_X * 2.0;
        let scale = (usable_w / diag.width.max(1.0)).min(1.0);
        let h = (diag.height * scale).min(360.0);
        self.ensure_space(h + 18.0);
        let top_y = self.y;
        let ox = MARGIN_X;
        let (bgr, bgg, bgb) = self.colors.diagram_bg;
        let (sr, sg, sb) = self.colors.border;
        let _ = writeln!(
            self.cur,
            "q {bgr:.3} {bgg:.3} {bgb:.3} rg {sr:.3} {sg:.3} {sb:.3} RG 0.6 w {ox:.1} {:.1} {:.1} {h:.1} re B Q",
            top_y - h,
            diag.width * scale
        );
        let (dr, dg, db) = self.colors.diagram_stroke;
        for e in &diag.edges {
            let fx = ox + e.from_x * scale;
            let fy = top_y - e.from_y * scale;
            let tx = ox + e.to_x * scale;
            let ty = top_y - e.to_y * scale;
            let _ = writeln!(
                self.cur,
                "q {dr:.3} {dg:.3} {db:.3} RG 1.0 w {fx:.1} {fy:.1} m {tx:.1} {ty:.1} l S Q"
            );
        }
        let (nr, ng, nb) = self.colors.diagram_node;
        for n in &diag.nodes {
            let nx = ox + n.x * scale;
            let ny = top_y - (n.y + n.h) * scale;
            let nw = n.w * scale;
            let nh = n.h * scale;
            let _ = writeln!(
                self.cur,
                "q {nr:.3} {ng:.3} {nb:.3} rg {dr:.3} {dg:.3} {db:.3} RG 0.9 w {nx:.1} {ny:.1} {nw:.1} {nh:.1} re B Q"
            );
            let fs = (9.5 * scale).max(7.5);
            self.draw_text_at(nx + 4.0, ny + nh * 0.35, fs, &n.label, self.colors.text);
        }
        self.y -= h + 14.0;
    }

    fn finish(mut self) -> (Vec<u8>, usize, usize) {
        if !self.cur.is_empty() || self.pages.is_empty() {
            let last = std::mem::take(&mut self.cur);
            self.pages.push(last);
        }
        let page_count = self.pages.len();
        let image_count = self.images.len();

        for (i, stream) in self.pages.iter_mut().enumerate() {
            let footer = format!("{} / {}", i + 1, page_count);
            let hex = encode_pdf_utf16be_hex(&footer);
            let (mr, mg, mb) = self.colors.muted;
            let _ = writeln!(
                stream,
                "BT {mr:.3} {mg:.3} {mb:.3} rg /F1 9.0 Tf {:.1} 24.0 Td <{hex}> Tj ET",
                PAGE_W * 0.5 - 14.0
            );
        }

        // PDF Object numbering:
        // 1: Catalog, 2: Pages, 3: Type0 Font, 4: CIDFont, 5: FontDescriptor
        // 6..6+image_count: Image XObjects
        // 6+image_count..: Page + Content pairs
        let mut objects: Vec<Vec<u8>> = Vec::new();
        let first_image_obj = 6usize;
        let first_page_obj = first_image_obj + image_count;

        let mut xobject_dict = String::new();
        for idx in 0..image_count {
            let obj_id = first_image_obj + idx;
            let _ = write!(xobject_dict, "/Im{} {obj_id} 0 R ", idx + 1);
        }
        let xobj_resource = if image_count > 0 {
            format!(" /XObject << {xobject_dict}>>")
        } else {
            String::new()
        };

        let mut kids = String::new();
        for i in 0..page_count {
            let page_id = first_page_obj + i * 2;
            let _ = write!(kids, "{page_id} 0 R ");
        }

        objects.push(b"<< /Type /Catalog /Pages 2 0 R >>".to_vec());
        objects.push(
            format!(
                "<< /Type /Pages /Kids [ {kids}] /Count {page_count} /MediaBox [0 0 {PAGE_W:.0} {PAGE_H:.0}] >>"
            )
            .into_bytes(),
        );
        objects.push(
            b"<< /Type /Font /Subtype /Type0 /BaseFont /HeiseiKakuGo-W5-UniJIS-UTF16-H /Encoding /UniJIS-UTF16-H /DescendantFonts [4 0 R] >>"
                .to_vec(),
        );
        objects.push(
            b"<< /Type /Font /Subtype /CIDFontType0 /BaseFont /HeiseiKakuGo-W5 /CIDSystemInfo << /Registry (Adobe) /Ordering (Japan1) /Supplement 6 >> /FontDescriptor 5 0 R /DW 1000 /W [ 1 95 600 ] >>"
                .to_vec(),
        );
        objects.push(
            b"<< /Type /FontDescriptor /FontName /HeiseiKakuGo-W5 /Flags 4 /FontBBox [-92 -250 1010 922] /ItalicAngle 0 /Ascent 880 /Descent -120 /CapHeight 737 /StemV 92 >>"
                .to_vec(),
        );

        for img in &self.images {
            match img {
                PdfImagePayload::Jpeg {
                    width,
                    height,
                    components,
                    bytes,
                } => {
                    let cs = if *components == 1 {
                        "/DeviceGray"
                    } else {
                        "/DeviceRGB"
                    };
                    let mut obj = Vec::with_capacity(bytes.len() + 160);
                    obj.extend_from_slice(
                        format!(
                            "<< /Type /XObject /Subtype /Image /Width {width} /Height {height} /ColorSpace {cs} /BitsPerComponent 8 /Filter /DCTDecode /Length {} >>\nstream\n",
                            bytes.len()
                        )
                        .as_bytes(),
                    );
                    obj.extend_from_slice(bytes);
                    obj.extend_from_slice(b"\nendstream");
                    objects.push(obj);
                }
                PdfImagePayload::PngIdat {
                    width,
                    height,
                    color_type,
                    idat,
                } => {
                    let (cs, colors) = if *color_type == 0 {
                        ("/DeviceGray", 1)
                    } else {
                        ("/DeviceRGB", 3)
                    };
                    let mut obj = Vec::with_capacity(idat.len() + 220);
                    obj.extend_from_slice(
                        format!(
                            "<< /Type /XObject /Subtype /Image /Width {width} /Height {height} /ColorSpace {cs} /BitsPerComponent 8 /Filter /FlateDecode /DecodeParms << /Predictor 15 /Colors {colors} /BitsPerComponent 8 /Columns {width} >> /Length {} >>\nstream\n",
                            idat.len()
                        )
                        .as_bytes(),
                    );
                    obj.extend_from_slice(idat);
                    obj.extend_from_slice(b"\nendstream");
                    objects.push(obj);
                }
            }
        }

        for (i, stream) in self.pages.iter().enumerate() {
            let content_id = first_page_obj + i * 2 + 1;
            let page_dict = format!(
                "<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 3 0 R >>{xobj_resource} >> /Contents {content_id} 0 R >>"
            );
            let content_bytes = stream.as_bytes();
            let mut content_obj = Vec::with_capacity(content_bytes.len() + 64);
            content_obj.extend_from_slice(
                format!("<< /Length {} >>\nstream\n", content_bytes.len()).as_bytes(),
            );
            content_obj.extend_from_slice(content_bytes);
            content_obj.extend_from_slice(b"\nendstream");
            objects.push(page_dict.into_bytes());
            objects.push(content_obj);
        }

        let mut pdf = Vec::with_capacity(8192);
        pdf.extend_from_slice(b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n");
        let mut offsets = vec![0usize];
        for (idx, body) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            let obj_num = idx + 1;
            pdf.extend_from_slice(format!("{obj_num} 0 obj\n").as_bytes());
            pdf.extend_from_slice(body);
            pdf.extend_from_slice(b"\nendobj\n");
        }
        let xref_offset = pdf.len();
        pdf.extend_from_slice(format!("xref\n0 {}\n", offsets.len()).as_bytes());
        pdf.extend_from_slice(b"0000000000 65535 f \n");
        for &off in &offsets[1..] {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
                offsets.len()
            )
            .as_bytes(),
        );

        (pdf, page_count, image_count)
    }
}

fn char_width_pt(ch: char, font_size: f32) -> f32 {
    if ch.is_ascii() {
        font_size * 0.60
    } else {
        font_size * 1.02
    }
}

fn text_width_pt(text: &str, font_size: f32) -> f32 {
    text.chars().map(|c| char_width_pt(c, font_size)).sum()
}

fn encode_pdf_utf16be_hex(text: &str) -> String {
    let mut hex = String::with_capacity(text.len() * 4);
    for unit in text.encode_utf16() {
        let _ = write!(hex, "{unit:04X}");
    }
    hex
}

/// Checked PDF export that refuses any truncated document (including individual
/// code block, table, nested block, or nesting-depth truncation) unless `opts.allow_partial_export`
/// is true (B-P6-05 / B-P6-R1-03), and supports cooperative cancellation (B-P6-R1-04).
pub fn export_markdown_to_pdf_checked(
    doc: &MarkdownDocument,
    opts: &ExportOptions,
) -> Result<(Vec<u8>, ExportReport), ExportError> {
    if opts.is_cancelled() {
        return Err(ExportError::Cancelled);
    }
    if !opts.allow_partial_export
        && let Some(reason) = doc.has_any_truncation()
    {
        return Err(ExportError::TruncatedDocument {
            parsed_bytes: doc.parsed_bytes,
            total_bytes: doc.total_bytes,
            reason,
        });
    }
    export_markdown_to_pdf_inner(doc, opts)
}

pub fn export_markdown_to_pdf(
    doc: &MarkdownDocument,
    opts: &ExportOptions,
) -> (Vec<u8>, ExportReport) {
    export_markdown_to_pdf_inner(doc, opts).unwrap_or_default()
}

fn export_markdown_to_pdf_inner(
    doc: &MarkdownDocument,
    opts: &ExportOptions,
) -> Result<(Vec<u8>, ExportReport), ExportError> {
    let mut report = ExportReport::default();
    let mut asset_cache = ExportAssetCache::new(opts.image_budget);
    let mut pdf = PdfBuilder::new(opts.theme);
    let usable_w = PAGE_W - MARGIN_X * 2.0;

    for block in &doc.blocks {
        if opts.is_cancelled() {
            return Err(ExportError::Cancelled);
        }
        render_block_pdf(
            block,
            opts,
            &mut asset_cache,
            0,
            usable_w,
            &mut pdf,
            &mut report,
        )?;
    }

    if opts.is_cancelled() {
        return Err(ExportError::Cancelled);
    }

    let (bytes, pages, images) = pdf.finish();
    report.pdf_pages = pages;
    report.pdf_images = images;
    Ok((bytes, report))
}

fn render_block_pdf(
    block: &MarkdownBlock,
    opts: &ExportOptions,
    asset_cache: &mut ExportAssetCache,
    indent: usize,
    usable_w: f32,
    pdf: &mut PdfBuilder,
    report: &mut ExportReport,
) -> Result<(), ExportError> {
    if opts.is_cancelled() {
        return Err(ExportError::Cancelled);
    }
    let x = MARGIN_X + (indent as f32) * 16.0;
    let w = (usable_w - (indent as f32) * 16.0).max(120.0);

    match &block.kind {
        MarkdownBlockKind::Heading {
            level, plain_text, ..
        } => {
            let fs = match level {
                1 => 20.0,
                2 => 16.5,
                3 => 14.0,
                4 => 12.5,
                _ => 11.5,
            };
            pdf.y -= 6.0;
            pdf.draw_wrapped_text(x, w, fs, plain_text, pdf.colors.text);
            if *level <= 2 {
                pdf.draw_hrule(x, MARGIN_X + usable_w);
            } else {
                pdf.y -= 4.0;
            }
        }
        MarkdownBlockKind::Paragraph { inlines } => {
            let mut text = String::new();
            collect_inlines_plain_text(inlines, &mut text);
            if !text.trim().is_empty() {
                pdf.draw_wrapped_text(x, w, 10.5, &text, pdf.colors.text);
            }
            render_inline_images_pdf(inlines, x, w, opts, asset_cache, pdf, report)?;
            pdf.y -= 6.0;
        }
        MarkdownBlockKind::BlockQuote { blocks } => {
            let start_y = pdf.y;
            for b in blocks {
                render_block_pdf(b, opts, asset_cache, indent + 1, usable_w, pdf, report)?;
            }
            let end_y = pdf.y;
            if start_y > end_y {
                let (qr, qg, qb) = pdf.colors.quote_bar;
                let bar_x = x + 5.0;
                let _ = writeln!(
                    pdf.cur,
                    "q {qr:.3} {qg:.3} {qb:.3} RG 2.5 w {bar_x:.1} {start_y:.1} m {bar_x:.1} {end_y:.1} l S Q"
                );
            }
        }
        MarkdownBlockKind::List {
            ordered,
            start,
            items,
        } => {
            for (idx, item) in items.iter().enumerate() {
                let prefix = if let Some(checked) = item.task {
                    if checked { "[x] " } else { "[ ] " }.to_owned()
                } else if *ordered {
                    format!("{}. ", start + idx as u64)
                } else {
                    "・ ".to_owned()
                };
                let mut text = prefix;
                collect_inlines_plain_text(&item.inlines, &mut text);
                pdf.draw_wrapped_text(x + 8.0, (w - 8.0).max(120.0), 10.5, &text, pdf.colors.text);
                render_inline_images_pdf(
                    &item.inlines,
                    x + 8.0,
                    (w - 8.0).max(120.0),
                    opts,
                    asset_cache,
                    pdf,
                    report,
                )?;
                for sb in &item.sub_blocks {
                    render_block_pdf(sb, opts, asset_cache, indent + 1, usable_w, pdf, report)?;
                }
            }
            pdf.y -= 4.0;
        }
        MarkdownBlockKind::CodeBlock {
            language,
            code,
            highlighted_lines,
            mermaid,
            ..
        } => {
            if let Some(m) = mermaid {
                match m {
                    MermaidResult::Rendered(diag) => {
                        report.mermaid_diagrams += 1;
                        pdf.draw_mermaid(diag);
                        return Ok(());
                    }
                    MermaidResult::Fallback { .. } => {
                        report.mermaid_fallbacks += 1;
                    }
                }
            }
            pdf.draw_code_block(x, w, language.as_deref(), code, highlighted_lines);
        }
        MarkdownBlockKind::Table {
            alignments,
            headers,
            rows,
            ..
        } => {
            pdf.draw_table(x, w, alignments, headers, rows);
        }
        MarkdownBlockKind::ThematicBreak => {
            pdf.draw_hrule(x, MARGIN_X + usable_w);
        }
        MarkdownBlockKind::RawHtmlEscaped { raw } => {
            report.escaped_html_blocks += 1;
            pdf.draw_wrapped_text(x + 6.0, (w - 12.0).max(120.0), 9.0, raw, pdf.colors.muted);
            pdf.y -= 4.0;
        }
        MarkdownBlockKind::FootnoteDefinition { label, blocks } => {
            pdf.draw_wrapped_text(x, w, 9.5, &format!("[^{label}]"), pdf.colors.muted);
            for b in blocks {
                render_block_pdf(b, opts, asset_cache, indent + 1, usable_w, pdf, report)?;
            }
        }
    }
    Ok(())
}

fn render_inline_images_pdf(
    inlines: &[InlineSpan],
    x: f32,
    max_w: f32,
    opts: &ExportOptions,
    asset_cache: &mut ExportAssetCache,
    pdf: &mut PdfBuilder,
    report: &mut ExportReport,
) -> Result<(), ExportError> {
    for span in inlines {
        if opts.is_cancelled() {
            return Err(ExportError::Cancelled);
        }
        match span {
            InlineSpan::Image { source, alt, .. } => match source {
                ImageSource::LocalRelative(rel) => match asset_cache.get_or_load(rel, opts) {
                    Ok(valid) => {
                        if pdf.draw_validated_image(x, max_w, &valid) {
                            report.embedded_images += 1;
                        } else {
                            report.unsupported_assets.push(rel.clone());
                            pdf.draw_wrapped_text(
                                x,
                                max_w,
                                9.0,
                                &format!("[PDF 画像形式未対応: {rel} ({alt})]"),
                                pdf.colors.muted,
                            );
                        }
                    }
                    Err(AssetLoadError::Missing) => {
                        report.missing_assets.push(rel.clone());
                        pdf.draw_wrapped_text(
                            x,
                            max_w,
                            9.0,
                            &format!("[画像欠落: {rel}]"),
                            pdf.colors.muted,
                        );
                    }
                    Err(AssetLoadError::RejectedUnsafe(_))
                    | Err(AssetLoadError::TooLarge)
                    | Err(AssetLoadError::BudgetExceeded(_)) => {
                        report.rejected_assets.push(rel.clone());
                        pdf.draw_wrapped_text(
                            x,
                            max_w,
                            9.0,
                            &format!("[画像拒否: {rel}]"),
                            pdf.colors.muted,
                        );
                    }
                    Err(AssetLoadError::UnsupportedFormat(_))
                    | Err(AssetLoadError::Corrupted(_)) => {
                        report.unsupported_assets.push(rel.clone());
                        pdf.draw_wrapped_text(
                            x,
                            max_w,
                            9.0,
                            &format!("[画像未対応/破損: {rel}]"),
                            pdf.colors.muted,
                        );
                    }
                },
                ImageSource::RemoteBlocked { url } => {
                    report.blocked_remote_images += 1;
                    pdf.draw_wrapped_text(
                        x,
                        max_w,
                        9.0,
                        &format!("[外部画像ブロック: {url}]"),
                        pdf.colors.muted,
                    );
                }
                ImageSource::RejectedUnsafe { raw, .. } => {
                    report.rejected_assets.push(raw.clone());
                    pdf.draw_wrapped_text(
                        x,
                        max_w,
                        9.0,
                        &format!("[不正画像拒否: {raw}]"),
                        pdf.colors.muted,
                    );
                }
            },
            InlineSpan::Strong(c)
            | InlineSpan::Emphasis(c)
            | InlineSpan::Strikethrough(c)
            | InlineSpan::Link { children: c, .. } => {
                render_inline_images_pdf(c, x, max_w, opts, asset_cache, pdf, report)?;
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Document;
    use crate::markdown::{MarkdownLimits, parse_markdown_with_control};

    #[test]
    fn html_and_pdf_export_escape_xss_and_render_japanese_mermaid() {
        let md = "# 日本語タイトル\n\n<script>alert(1)</script>\n\n[bad](javascript:alert(1))\n\n```mermaid\nflowchart TD\n  A[入力] --> B[出力]\n```\n";
        let doc = Document::new(md);
        let parsed = parse_markdown_with_control(&doc.snapshot(), MarkdownLimits::default(), None);
        let opts = ExportOptions {
            title: "テスト".to_owned(),
            theme: ExportTheme::Light,
            ..Default::default()
        };
        let (html, hrep) = export_markdown_to_html_checked(&parsed, &opts).unwrap();
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(!html.contains("<script>"));
        assert!(!html.contains("javascript:alert"));
        assert!(html.contains("<svg "));
        assert_eq!(hrep.escaped_html_blocks, 1);
        assert_eq!(hrep.mermaid_diagrams, 1);

        let (pdf, prep) = export_markdown_to_pdf_checked(&parsed, &opts).unwrap();
        assert!(pdf.starts_with(b"%PDF-1.4\n"));
        assert!(pdf.ends_with(b"%%EOF\n"));
        assert_eq!(prep.pdf_pages, 1);
        assert_eq!(prep.mermaid_diagrams, 1);
    }

    #[test]
    fn truncated_document_export_refused_unless_explicitly_allowed() {
        let mut doc = Document::new("# A\n").snapshot();
        let mut parsed = parse_markdown_with_control(&doc, MarkdownLimits::default(), None);
        parsed.truncated = true;
        parsed.warnings.push("limit reached".to_owned());
        let opts = ExportOptions::default();
        assert!(matches!(
            export_markdown_to_html_checked(&parsed, &opts),
            Err(ExportError::TruncatedDocument { .. })
        ));
        assert!(matches!(
            export_markdown_to_pdf_checked(&parsed, &opts),
            Err(ExportError::TruncatedDocument { .. })
        ));
        let _ = &mut doc;
    }
}
