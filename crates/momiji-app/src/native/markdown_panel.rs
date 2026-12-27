// SPDX-License-Identifier: Apache-2.0

//! GPUI native Markdown preview, split view, async parser & image cache, Mermaid renderer,
//! strict Revision/DocumentId-checked interactions (B-P6-02), bidirectional scroll sync,
//! preview find & text selection copy (B-P6-04), async HTML/PDF export (B-P6-03/05),
//! and secure print spooling (B-P6-01).

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, AppContext, ClipboardItem, Context, Entity, FocusHandle, Focusable, FontWeight,
    Hsla, InteractiveElement, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, ScrollHandle, ScrollWheelEvent, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, div, img, point, px,
};
use momiji_core::markdown::{
    ImageSource, InlineSpan, LinkTarget, MarkdownBlock, MarkdownBlockKind, MarkdownDocument,
    MarkdownLimits, TableAlignment, collect_block_plain_text, collect_inlines_plain_text,
    parse_markdown_with_control, plan_toggle_task_checkbox, resolve_safe_local_asset,
};
use momiji_core::markdown_export::{
    AppImageBudget, AssetLoadError, ExportOptions, ExportTheme, ImageBudgetLease,
    ImageBudgetLimits, ImageBudgetTracker, ImageFormat as CoreImageFormat, ImageSafetyLimits,
    collect_local_image_paths, export_markdown_to_html_checked, export_markdown_to_pdf_checked,
    validate_and_acquire_image,
};
use momiji_core::mermaid::{MermaidDiagram, MermaidNodeShape, MermaidResult};
use momiji_core::{BytePos, DocumentId, LineIndex, Revision, Selection, TokenKind};
use momiji_storage::{
    SafeReadError, cleanup_stale_print_pdfs, prepare_secure_print_dir, read_safe_relative_asset,
    save_as_new, write_secure_print_pdf,
};

use super::Shell;
use super::markdown_virtual::{Measurement, PreviewLayout};
use super::outline_panel::TabViewMode;

/// Phase 8-9-1: the preview is drawn by its own view, which GPUI caches between frames. The
/// shell redraws on every key (caret, status bar); without the cache, each redraw also rebuilt
/// every preview block (hundreds of milliseconds for a few thousand blocks). The shell
/// compares a key of everything the preview shows on each redraw and asks the preview to draw
/// again only when the key changed (`Shell::markdown_preview_element`). The preview's own
/// events (wheel scrolling, hover, its input field) redraw it directly.
pub(super) struct MarkdownPreviewView {
    pub(super) shell: gpui::WeakEntity<Shell>,
}

impl gpui::Render for MarkdownPreviewView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        match self.shell.upgrade() {
            Some(shell) => shell.update(cx, |s, cx| s.render_markdown_preview_pane(window, cx)),
            None => div().into_any_element(),
        }
    }
}

/// Everything `render_markdown_preview_pane` reads from the shell and the window, except the
/// pane's size (GPUI draws a cached view again when its bounds change).
#[derive(Clone, Debug, PartialEq)]
pub(super) struct PreviewKey {
    view: Option<super::ViewId>,
    mode: TabViewMode,
    language: String,
    theme: (bool, bool, String),
    font_size: u32,
    sync: bool,
    grab: bool,
    export: String,
    content: (u64, Option<Revision>),
    deferred: bool,
    highlighted: Option<usize>,
    selected: Option<(usize, usize)>,
    selecting: bool,
    search: (bool, String, Vec<usize>, usize),
}

/// Phase 8-9-1: how long the preview waits after the last edit before it is parsed and drawn
/// again. Drawing the preview costs about 0.06 ms per block on the development Mac (measured,
/// see the performance record), and a new parse result draws every block. Small previews
/// follow the text at once (40 ms, as before); larger ones wait until typing pauses, so the
/// keys themselves stay responsive (each new key restarts the wait).
pub(super) fn preview_refresh_delay(blocks: usize) -> Duration {
    match blocks {
        0..=300 => Duration::from_millis(40),
        301..=1_000 => Duration::from_millis(300),
        _ => Duration::from_millis(700),
    }
}

/// Receives the bounds of the preview's children after layout (the measured heights).
type PrepaintListener = Box<dyn Fn(Vec<gpui::Bounds<gpui::Pixels>>, &mut Window, &mut gpui::App)>;

/// gui-test (Phase 8-9-1-R1): the blocks the last laid-out preview frame held (start,
/// count) and the most it ever held.
#[cfg(feature = "gui-test")]
pub(super) static PREVIEW_DRAWN: std::sync::Mutex<(usize, usize, usize)> =
    std::sync::Mutex::new((0, 0, 0));

#[cfg(feature = "gui-test")]
fn note_drawn_blocks(start: usize, count: usize) {
    if let Ok(mut d) = PREVIEW_DRAWN.lock() {
        *d = (start, count, d.2.max(count));
    }
}

/// gui-test: which key fields changed at each preview redraw request (most recent last).
#[cfg(feature = "gui-test")]
pub(super) static PREVIEW_KEY_CHANGES: std::sync::Mutex<Vec<String>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(feature = "gui-test")]
impl PreviewKey {
    fn changed_fields(&self, old: Option<&PreviewKey>) -> String {
        let Some(o) = old else {
            return "initial".to_owned();
        };
        let mut f = Vec::new();
        macro_rules! cmp { ($($n:ident),*) => { $( if self.$n != o.$n { f.push(format!("{}:{:?}->{:?}", stringify!($n), o.$n, self.$n)); } )* } }
        cmp!(
            view,
            mode,
            language,
            theme,
            font_size,
            sync,
            grab,
            export,
            content,
            deferred,
            highlighted,
            selected,
            selecting
        );
        if self.search != o.search {
            f.push("search".to_owned());
        }
        f.join(" ")
    }
}
use super::text_input::{PanelInputEvent, PanelTextInput};
use crate::export_job::{CancelJobOutcome, ExportJobManager, ExportJobPhase, ExportJobRunGuard};
use crate::settings::{
    DEFAULT_FONT_SIZE, MAX_FONT_SIZE, MIN_FONT_SIZE, MarkdownInitialMode, MarkdownPreviewTheme,
};
use crate::{CommandArgs, CommandId, ViewId};

const MAX_LOCAL_IMAGE_BYTES: u64 = 10 * 1024 * 1024; // 10 MiB hard ceiling (§5.3)
/// Phase 8-9-1-R1 (P891-IA-04): hidden previews that keep their parse result and images.
pub(super) const KEPT_HIDDEN_PREVIEWS: usize = 2;
const SYNC_COOLDOWN_MS: u64 = 180;
/// Print spool PDFs are retained for 24 hours so Preview can finish opening/printing even after
/// Momiji exits; expired spool files are cleaned up safely on subsequent print preparations (B-P6-R1-01).
const STALE_PRINT_MAX_AGE: Duration = Duration::from_secs(24 * 3600);

fn to_gpui_image_format(fmt: CoreImageFormat) -> gpui::ImageFormat {
    match fmt {
        CoreImageFormat::Png => gpui::ImageFormat::Png,
        CoreImageFormat::Jpeg => gpui::ImageFormat::Jpeg,
        CoreImageFormat::Gif => gpui::ImageFormat::Gif,
        CoreImageFormat::Webp => gpui::ImageFormat::Webp,
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum SyncOrigin {
    #[default]
    None,
    Editor,
    Preview,
}

/// Strictly bound target identity for preview checkbox mutations (B-P6-02).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct CheckboxTarget {
    pub(super) view: ViewId,
    pub(super) doc_id: DocumentId,
    pub(super) revision: Revision,
    pub(super) task_range: Range<usize>,
    pub(super) expected_checked: bool,
}

/// Strictly bound target identity for preview block / link jumps (B-P6-02).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct PreviewAnchorTarget {
    pub(super) view: ViewId,
    pub(super) doc_id: DocumentId,
    pub(super) revision: Revision,
    pub(super) block_idx: usize,
}

/// Cached local image validation result populated on background thread (B-P6-R2-02).
/// Stores the verified in-memory `Arc<gpui::Image>` constructed directly from the exact
/// bytes read via `SafeDir` and real-decoded by `validate_and_acquire_image` (zero TOCTOU re-open),
/// along with its RAII `ImageBudgetLease` so budget is returned automatically on drop.
#[derive(Clone, Debug)]
pub(super) enum CachedImageStatus {
    Ready {
        image: Arc<gpui::Image>,
        decoded_bytes: u64,
        _lease: Arc<ImageBudgetLease>,
    },
    Rejected(String),
}

/// Per-tab Markdown preview state (kept independent across tabs).
#[derive(Clone)]
pub(super) struct TabMarkdownState {
    pub(super) doc: Option<Arc<MarkdownDocument>>,
    pub(super) validated_images: Arc<HashMap<String, CachedImageStatus>>,
    pub(super) parse_seq: u64,
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) scroll_handle: ScrollHandle,
    pub(super) highlighted_block: Option<usize>,
    pub(super) last_sync_origin: SyncOrigin,
    pub(super) last_sync_at: Option<Instant>,
    pub(super) last_non_preview_mode: TabViewMode,
    /// True once the user explicitly selected a mode for this tab so auto-detect never overwrites it (§5).
    pub(super) mode_explicitly_set: bool,
    // B-P6-04: Preview search state (per-tab)
    pub(super) search_open: bool,
    pub(super) search_query: String,
    pub(super) search_matches: Vec<usize>,
    pub(super) search_index: usize,
    // B-P6-04: Preview block-range text selection (per-tab)
    pub(super) select_anchor_block: Option<usize>,
    pub(super) select_head_block: Option<usize>,
    pub(super) selecting_drag: bool,
    /// Phase 8-9-1 D5: the images of the current preview are not checked yet (no free image
    /// slot); a retry is pending and the preview says so.
    pub(super) images_deferred: bool,
    /// Phase 8-9-1: increases each time the parse result or the image set is replaced (what
    /// the cached preview compares, instead of addresses that a new value may reuse).
    pub(super) content_gen: u64,
    /// Phase 8-9-1: the revision a parse request is waiting or running for (cleared when its
    /// result arrives). A request for the same revision does not restart the wait.
    pub(super) pending_rev: Option<Revision>,
    /// Phase 8-9-1-R1 (P891-IA-01): the block heights of the virtualized preview (kept while
    /// the parse result is released, so a new result of the same text lays out as before).
    pub(super) layout: Rc<RefCell<PreviewLayout>>,
    /// Phase 8-9-1-R1 (P891-IA-04): when the preview of this tab was last hidden (another tab
    /// shown, or a view without the preview); `None` while it is shown. Orders the hidden
    /// previews whose parse results are kept.
    pub(super) hidden_since: Option<u64>,
    /// Phase 8-9-1-R1 (P891-IA-02): no parse result was shown yet; the first one is scrolled
    /// to the editor's position (a document opened at a line in the preview-only view).
    pub(super) first_result_pending: bool,
}

impl Default for TabMarkdownState {
    fn default() -> Self {
        Self {
            doc: None,
            validated_images: Arc::new(HashMap::new()),
            parse_seq: 0,
            cancel: Arc::new(AtomicBool::new(false)),
            scroll_handle: ScrollHandle::new(),
            highlighted_block: None,
            last_sync_origin: SyncOrigin::None,
            last_sync_at: None,
            last_non_preview_mode: TabViewMode::MarkdownEdit,
            mode_explicitly_set: false,
            search_open: false,
            search_query: String::new(),
            search_matches: Vec::new(),
            search_index: 0,
            select_anchor_block: None,
            select_head_block: None,
            selecting_drag: false,
            images_deferred: false,
            content_gen: 0,
            pending_rev: None,
            layout: Rc::new(RefCell::new(PreviewLayout::default())),
            hidden_since: None,
            first_result_pending: true,
        }
    }
}

impl TabMarkdownState {
    pub(super) fn selected_block_range(&self) -> Option<(usize, usize)> {
        let a = self.select_anchor_block?;
        let b = self.select_head_block.unwrap_or(a);
        Some((a.min(b), a.max(b)))
    }

    pub(super) fn clear_selection(&mut self) {
        self.select_anchor_block = None;
        self.select_head_block = None;
        self.selecting_drag = false;
    }

    pub(super) fn selected_plain_text(&self) -> Option<String> {
        let (lo, hi) = self.selected_block_range()?;
        let doc = self.doc.as_ref()?;
        if lo >= doc.blocks.len() {
            return None;
        }
        let end = hi.min(doc.blocks.len() - 1);
        let mut out = String::new();
        for blk in &doc.blocks[lo..=end] {
            collect_block_plain_text(blk, &mut out);
        }
        let trimmed = out.trim_end_matches('\n').to_owned();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    }
    pub(super) fn decoded_image_bytes(&self) -> u64 {
        self.validated_images
            .values()
            .map(|status| match status {
                CachedImageStatus::Ready { decoded_bytes, .. } => *decoded_bytes,
                CachedImageStatus::Rejected(_) => 0,
            })
            .fold(0u64, u64::saturating_add)
    }

    pub(super) fn release_cached_images(&mut self, cx: &mut gpui::App) {
        for status in self.validated_images.values() {
            if let CachedImageStatus::Ready { image, .. } = status {
                image.clone().remove_asset(cx);
            }
        }
        self.validated_images = Arc::new(HashMap::new());
        self.content_gen = self.content_gen.wrapping_add(1);
    }
}

/// Shell-wide Markdown preview preferences & shared search input.
pub(super) struct MarkdownPaneConfig {
    pub(super) initial_mode: MarkdownInitialMode,
    pub(super) preview_theme: MarkdownPreviewTheme,
    pub(super) preview_font_size: f32,
    pub(super) split_ratio: f32,
    pub(super) dragging_split: bool,
    /// Phase 8-9-1 D4: the preview scrollbar thumb is being dragged; the distance from the
    /// thumb start to the pointer.
    pub(super) scrollbar_grab: Option<f32>,
    pub(super) sync_scroll: bool,
    pub(super) allow_local_images: bool,
    pub(super) export_theme: MarkdownPreviewTheme,
    pub(super) export_jobs: ExportJobManager,
    pub(super) app_image_budget: AppImageBudget,
    pub(super) preview_focus: FocusHandle,
    pub(super) search_input: Entity<PanelTextInput>,
    pub(super) _search_sub: Subscription,
    /// Phase 8-9-1-R1 (P891-IA-04): counts preview hides (orders `hidden_since`).
    pub(super) hidden_clock: u64,
}

impl MarkdownPaneConfig {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        initial_mode: MarkdownInitialMode,
        preview_theme: MarkdownPreviewTheme,
        preview_font_size: f32,
        split_ratio: f32,
        sync_scroll: bool,
        allow_local_images: bool,
        export_theme: MarkdownPreviewTheme,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) -> Self {
        let search_input =
            cx.new(|cx| PanelTextInput::new("プレビュー内を検索… / Find in preview…", cx));
        let _search_sub = cx.subscribe_in(
            &search_input,
            window,
            |shell, input, ev: &PanelInputEvent, window, cx| match ev {
                PanelInputEvent::Changed => {
                    let q = input.read(cx).text().to_owned();
                    shell.update_preview_search_query(q, cx);
                }
                PanelInputEvent::Submit => {
                    shell.preview_search_step(1, cx);
                }
                PanelInputEvent::Cancel => {
                    shell.close_preview_search(window, cx);
                }
                PanelInputEvent::Tab { .. } => {}
            },
        );
        Self {
            initial_mode,
            preview_theme,
            preview_font_size,
            split_ratio,
            dragging_split: false,
            scrollbar_grab: None,
            sync_scroll,
            allow_local_images,
            export_theme,
            export_jobs: ExportJobManager::new(),
            app_image_budget: AppImageBudget::default(),
            preview_focus: cx.focus_handle(),
            search_input,
            _search_sub,
            hidden_clock: 0,
        }
    }
}

#[derive(Clone, Copy)]
struct PreviewPalette {
    bg: Hsla,
    surface: Hsla,
    border: Hsla,
    text: Hsla,
    muted: Hsla,
    accent: Hsla,
    code_bg: Hsla,
    quote_bar: Hsla,
    highlight_bg: Hsla,
    select_bg: Hsla,
    search_bg: Hsla,
    warn_bg: Hsla,
    warn_text: Hsla,
    diagram_bg: Hsla,
    diagram_node_bg: Hsla,
    diagram_stroke: Hsla,
}

impl PreviewPalette {
    /// Everything that has a shared meaning comes from `ThemeTokens`. Only
    /// Markdown-specific surfaces keep dedicated tokens, defined once in
    /// `theme.rs`; the preview never owns a second colour table.
    fn from_tokens(tokens: &super::theme::ThemeTokens) -> Self {
        Self {
            bg: tokens.paper,
            surface: tokens.preview_surface,
            border: tokens.border,
            text: tokens.text,
            muted: tokens.secondary,
            accent: tokens.accent,
            code_bg: tokens.preview_code_bg,
            quote_bar: tokens.preview_quote_bar,
            highlight_bg: tokens.preview_highlight_bg,
            select_bg: tokens.preview_select_bg,
            search_bg: tokens.preview_search_bg,
            warn_bg: tokens.warning_bg,
            warn_text: tokens.warning,
            diagram_bg: tokens.preview_diagram_bg,
            diagram_node_bg: tokens.preview_diagram_node_bg,
            diagram_stroke: tokens.preview_diagram_stroke,
        }
    }
}

/// Resolves the effective preview theme.
///
/// `System` follows the application's effective theme (including the
/// Sakura/Classic light distinction). An explicit Light/Dark preview override
/// is preserved; an explicit Light override inside a dark workspace uses the
/// default light (Sakura) tokens.
fn preview_tokens(
    theme: MarkdownPreviewTheme,
    app_tokens: super::theme::ThemeTokens,
) -> super::theme::ThemeTokens {
    match theme {
        MarkdownPreviewTheme::Dark => super::theme::ThemeTokens::new(true, false),
        MarkdownPreviewTheme::Light => {
            if app_tokens.dark {
                super::theme::ThemeTokens::new(false, true)
            } else {
                app_tokens
            }
        }
        MarkdownPreviewTheme::System => app_tokens,
    }
}

/// Test hook: returns the effective preview background/text/border/accent used
/// by the real render path for the given application theme.
#[cfg(feature = "gui-test")]
pub(super) fn preview_colors(
    theme: MarkdownPreviewTheme,
    app_dark: bool,
    app_sakura: bool,
) -> (Hsla, Hsla, Hsla, Hsla) {
    let tokens = preview_tokens(theme, super::theme::ThemeTokens::new(app_dark, app_sakura));
    (tokens.paper, tokens.text, tokens.border, tokens.accent)
}

fn token_color(kind: TokenKind, tokens: &super::theme::ThemeTokens) -> Hsla {
    match kind {
        TokenKind::Keyword => tokens.syntax_keyword,
        TokenKind::Comment => tokens.syntax_comment,
        TokenKind::String => tokens.syntax_string,
        TokenKind::Number => tokens.syntax_number,
        TokenKind::Type => tokens.syntax_type,
        TokenKind::RegexHighlight => tokens.warning,
        TokenKind::Plain => tokens.text,
    }
}

/// Estimates vertical layout heights per block for source-mapped bidirectional scroll sync (B-P6-04).
fn estimate_block_height_px(block: &MarkdownBlock, font_size: f32) -> f32 {
    let line_h = font_size * 1.65;
    let base = match &block.kind {
        MarkdownBlockKind::Heading { level, .. } => {
            let scale = match level {
                1 => 1.75,
                2 => 1.45,
                3 => 1.25,
                _ => 1.1,
            };
            font_size * scale * 1.45 + 16.0
        }
        MarkdownBlockKind::Paragraph { inlines } => {
            let mut s = String::new();
            collect_inlines_plain_text(inlines, &mut s);
            let lines = (s.chars().count() / 42).max(1) as f32;
            lines * line_h + 8.0
        }
        MarkdownBlockKind::BlockQuote { blocks }
        | MarkdownBlockKind::FootnoteDefinition { blocks, .. } => {
            blocks
                .iter()
                .map(|b| estimate_block_height_px(b, font_size))
                .sum::<f32>()
                + 16.0
        }
        MarkdownBlockKind::List { items, .. } => items.len().max(1) as f32 * (line_h + 6.0) + 8.0,
        MarkdownBlockKind::CodeBlock { code, mermaid, .. } => {
            if let Some(MermaidResult::Rendered(d)) = mermaid {
                d.height + 24.0
            } else {
                let lines = code.lines().count().clamp(1, 40) as f32;
                lines * (font_size * 1.45) + 46.0
            }
        }
        MarkdownBlockKind::Table { rows, .. } => (rows.len() + 1) as f32 * (line_h + 10.0) + 12.0,
        MarkdownBlockKind::ThematicBreak => 22.0,
        MarkdownBlockKind::RawHtmlEscaped { raw } => {
            (raw.lines().count().clamp(1, 8) as f32) * line_h + 24.0
        }
    };
    base + 12.0 // gap_3
}

/// Phase 8-9-1-R1: brings the layout of `md` up to `doc` (a new parse result can reach these
/// helpers before the preview is drawn again), keeping the view on its content: the scroll
/// position is moved as the render would move it. Returns the scroll position to use.
fn sync_preview_layout(md: &TabMarkdownState, doc: &MarkdownDocument, font_size: f32) -> f32 {
    let handle = &md.scroll_handle;
    let scroll_y = -f32::from(handle.offset().y);
    let max_off = f32::from(handle.max_offset().height);
    let at_end = max_off > 0.0 && scroll_y >= max_off - 1.0;
    let moved = md.layout.borrow_mut().sync_keeping(
        doc,
        md.content_gen,
        font_size,
        |b| estimate_block_height_px(b, font_size),
        scroll_y,
        at_end,
    );
    match moved {
        Some(y) => {
            let y = if y.is_finite() {
                y
            } else {
                md.layout
                    .borrow()
                    .max_scroll(f32::from(handle.bounds().size.height))
            };
            handle.set_offset(point(handle.offset().x, px(-y)));
            y
        }
        None => scroll_y,
    }
}

/// Phase 8-9-1-R1: the top of block `block_idx` in the preview of `md` (showing `doc`), from
/// the heights measured when blocks were drawn and estimated before.
pub(super) fn preview_block_y(
    md: &TabMarkdownState,
    doc: &MarkdownDocument,
    block_idx: usize,
    font_size: f32,
) -> f32 {
    sync_preview_layout(md, doc, font_size);
    md.layout.borrow().y_of(block_idx)
}

/// Phase 8-9-1-R1: the block shown at the current scroll position of the preview of `md`.
fn preview_block_at(
    md: &TabMarkdownState,
    doc: &MarkdownDocument,
    font_size: f32,
) -> Option<usize> {
    let scroll_y = sync_preview_layout(md, doc, font_size);
    md.layout.borrow().block_at(scroll_y, 0.75)
}

/// Validates local images referenced in `doc` on a background thread via `SafeDir` (B-P6-R2-02).
/// Reserves budget from the shared `app_budget` BEFORE running real decoders, constructs
/// `Arc<gpui::Image>` directly from the exact validated in-memory bytes (zero TOCTOU re-open),
/// and attaches the RAII `ImageBudgetLease` so memory budget is returned automatically on drop.
/// Phase 8-9-1 D4: the preview's vertical scroll position in pixels, from its scroll handle
/// (as of the last layout).
fn preview_scroll_metrics(handle: &ScrollHandle) -> super::editor::scrollbar::Metrics {
    super::editor::scrollbar::Metrics::new(
        f64::from(-f32::from(handle.offset().y)),
        f64::from(f32::from(handle.max_offset().height)),
        f64::from(f32::from(handle.bounds().size.height)),
    )
}

/// Phase 8-9-1 D5: the image check of a parsed preview within the process-wide image limit.
/// `None`: the document has local images and no image slot is free (checked later); a
/// document without local images needs no slot.
fn check_doc_images_limited(
    doc: &MarkdownDocument,
    base_dir: Option<&Path>,
    allow_local_images: bool,
    app_budget: &AppImageBudget,
    cancel: &AtomicBool,
) -> Option<HashMap<String, CachedImageStatus>> {
    if collect_local_image_paths(doc).is_empty() {
        return Some(HashMap::new());
    }
    let _slot = super::markdown_jobs::try_image_slot()?;
    Some(validate_doc_images_bg(
        doc,
        base_dir,
        allow_local_images,
        ImageBudgetLimits::default(),
        app_budget,
        Some(cancel),
    ))
}

fn validate_doc_images_bg(
    doc: &MarkdownDocument,
    base_dir: Option<&Path>,
    allow_local_images: bool,
    budget: ImageBudgetLimits,
    app_budget: &AppImageBudget,
    cancel: Option<&AtomicBool>,
) -> HashMap<String, CachedImageStatus> {
    let mut cache = HashMap::new();
    let rels = collect_local_image_paths(doc);
    if rels.is_empty() {
        return cache;
    }
    let mut tracker = ImageBudgetTracker::new(budget);
    for rel in rels {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            break;
        }
        if !allow_local_images {
            cache.insert(
                rel.clone(),
                CachedImageStatus::Rejected(format!("ローカル画像表示無効: {rel}")),
            );
            continue;
        }
        let Some(dir) = base_dir else {
            cache.insert(
                rel.clone(),
                CachedImageStatus::Rejected(format!("未保存文書のため画像解決不可: {rel}")),
            );
            continue;
        };
        // Phase 8-9-1 D6: no file access at all under a known network mount (lexical check,
        // no I/O); the storage layer refuses it too, but would report it as "not found".
        if super::network_guard::is_known_network_path(dir)
            || super::network_guard::is_known_network_path(&dir.join(&rel))
        {
            cache.insert(
                rel.clone(),
                CachedImageStatus::Rejected(format!(
                    "ネットワーク上の画像は表示しません（ローカルディスクのみ対応）: {rel}"
                )),
            );
            continue;
        }
        #[cfg(feature = "gui-test")]
        crate::mount_runtime::io_stall_gates::wait_md_image_if_held(&dir.join(&rel));
        match read_safe_relative_asset(dir, &rel, MAX_LOCAL_IMAGE_BYTES) {
            Ok(bytes) => {
                match validate_and_acquire_image(
                    &bytes,
                    ImageSafetyLimits::default(),
                    Some(app_budget),
                ) {
                    Ok((valid, Some(lease))) => {
                        match tracker.try_reserve(valid.bytes.len(), valid.decoded_bytes) {
                            Ok(()) => {
                                let gpui_fmt = to_gpui_image_format(valid.format);
                                let image =
                                    Arc::new(gpui::Image::from_bytes(gpui_fmt, valid.bytes));
                                cache.insert(
                                    rel,
                                    CachedImageStatus::Ready {
                                        image,
                                        decoded_bytes: valid.decoded_bytes,
                                        _lease: Arc::new(lease),
                                    },
                                );
                            }
                            Err(AssetLoadError::BudgetExceeded(reason)) => {
                                // `lease` drops here, immediately returning app budget!
                                cache.insert(rel, CachedImageStatus::Rejected(reason));
                            }
                            Err(_) => {
                                cache.insert(
                                    rel.clone(),
                                    CachedImageStatus::Rejected(format!(
                                        "画像リソース上限超過: {rel}"
                                    )),
                                );
                            }
                        }
                    }
                    Ok((_, None)) => {
                        cache.insert(
                            rel.clone(),
                            CachedImageStatus::Rejected(format!("画像予算確保に失敗: {rel}")),
                        );
                    }
                    Err(AssetLoadError::TooLarge) => {
                        cache.insert(
                            rel.clone(),
                            CachedImageStatus::Rejected(format!("画像サイズ/画素上限超過: {rel}")),
                        );
                    }
                    Err(AssetLoadError::UnsupportedFormat(reason))
                    | Err(AssetLoadError::Corrupted(reason))
                    | Err(AssetLoadError::RejectedUnsafe(reason))
                    | Err(AssetLoadError::BudgetExceeded(reason)) => {
                        cache.insert(rel, CachedImageStatus::Rejected(reason));
                    }
                    Err(AssetLoadError::Missing) => {
                        cache.insert(
                            rel.clone(),
                            CachedImageStatus::Rejected(format!("画像が見つかりません: {rel}")),
                        );
                    }
                }
            }
            Err(SafeReadError::Symlink | SafeReadError::PermissionDenied) => {
                cache.insert(
                    rel.clone(),
                    CachedImageStatus::Rejected(format!("安全ポリシーにより画像を拒否: {rel}")),
                );
            }
            Err(SafeReadError::TooLarge) => {
                cache.insert(
                    rel.clone(),
                    CachedImageStatus::Rejected(format!("画像ファイルサイズ上限超過: {rel}")),
                );
            }
            Err(SafeReadError::SpecialFile | SafeReadError::Io(_)) => {
                cache.insert(
                    rel.clone(),
                    CachedImageStatus::Rejected(format!("画像が見つかりません: {rel}")),
                );
            }
        }
    }
    cache
}

/// Preloads local image bytes for HTML/PDF export on a background thread via TOCTOU-safe `SafeDir`,
/// respecting cooperative cancellation and per-document compressed-byte/count budgets (B-P6-R1-02 / B-P6-R1-04).
fn preload_export_assets_bg(
    doc: &MarkdownDocument,
    base_dir: Option<&Path>,
    budget: ImageBudgetLimits,
    cancel: Option<&AtomicBool>,
) -> HashMap<String, Result<Vec<u8>, AssetLoadError>> {
    let mut map = HashMap::new();
    let Some(dir) = base_dir else {
        return map;
    };
    let mut total_bytes = 0u64;
    for (idx, rel) in collect_local_image_paths(doc).into_iter().enumerate() {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            break;
        }
        if idx >= budget.max_images_per_doc {
            map.insert(
                rel,
                Err(AssetLoadError::BudgetExceeded(format!(
                    "文書内の画像総数上限 ({}) を超過しました",
                    budget.max_images_per_doc
                ))),
            );
            continue;
        }
        #[cfg(feature = "gui-test")]
        crate::mount_runtime::io_stall_gates::wait_md_image_if_held(&dir.join(&rel));
        let res = match read_safe_relative_asset(dir, &rel, MAX_LOCAL_IMAGE_BYTES) {
            Ok(bytes) => {
                let next_total = total_bytes.saturating_add(bytes.len() as u64);
                if next_total > budget.max_total_compressed_bytes {
                    Err(AssetLoadError::BudgetExceeded(format!(
                        "文書内の画像圧縮総サイズ上限 ({} bytes) を超過しました",
                        budget.max_total_compressed_bytes
                    )))
                } else {
                    total_bytes = next_total;
                    Ok(bytes)
                }
            }
            Err(SafeReadError::TooLarge) => Err(AssetLoadError::TooLarge),
            Err(SafeReadError::Symlink) => Err(AssetLoadError::RejectedUnsafe(
                "シンボリックリンク画像を拒否しました".to_owned(),
            )),
            Err(SafeReadError::PermissionDenied) => Err(AssetLoadError::RejectedUnsafe(
                "許可ディレクトリ外またはアクセス拒否".to_owned(),
            )),
            Err(SafeReadError::SpecialFile) => Err(AssetLoadError::RejectedUnsafe(
                "通常ファイル以外の参照を拒否しました".to_owned(),
            )),
            Err(SafeReadError::Io(_)) => Err(AssetLoadError::Missing),
        };
        map.insert(rel, res);
    }
    map
}

impl Shell {
    pub(super) fn is_markdown_preview_visible(&self) -> bool {
        matches!(
            self.active_view_mode(),
            TabViewMode::MarkdownSplit | TabViewMode::MarkdownPreview
        )
    }

    /// Phase 8-9-1-R1 (P891-IA-04): after the shown tab or view changed. A hidden preview
    /// (another tab, or a view without the preview) keeps its parse result and images only
    /// while it is one of the `KEPT_HIDDEN_PREVIEWS` most recently hidden; older ones release
    /// them (the text, undo history, view, scroll position and block heights stay; the next
    /// time the preview is shown it is parsed again). The shown preview is parsed when it has
    /// no result.
    pub(super) fn update_hidden_previews(&mut self, cx: &mut Context<Self>) {
        let shown = self.is_markdown_preview_visible().then_some(self.active);
        let mut held: Vec<(u64, usize)> = Vec::new();
        for i in 0..self.tabs.len() {
            if Some(i) == shown {
                self.tabs[i].markdown.hidden_since = None;
                continue;
            }
            if self.tabs[i].markdown.hidden_since.is_none() {
                self.markdown_cfg.hidden_clock += 1;
                self.tabs[i].markdown.hidden_since = Some(self.markdown_cfg.hidden_clock);
            }
            let md = &self.tabs[i].markdown;
            if md.doc.is_some() || !md.validated_images.is_empty() {
                held.push((md.hidden_since.unwrap_or(0), i));
            }
        }
        held.sort_by_key(|h| std::cmp::Reverse(h.0));
        for &(_, i) in held.iter().skip(KEPT_HIDDEN_PREVIEWS) {
            let md = &mut self.tabs[i].markdown;
            md.cancel.store(true, Ordering::Relaxed);
            md.pending_rev = None;
            md.release_cached_images(cx);
            md.doc = None;
            md.images_deferred = false;
            md.search_matches.clear();
            md.clear_selection();
        }
        if let Some(i) = shown
            && self.tabs[i].markdown.doc.is_none()
        {
            self.schedule_markdown_parse_immediate(cx);
        }
    }

    /// Phase 8-9-1 D8: Markdown bold / italic / inline code on every selection (one undo step).
    /// Only in the Markdown views with an editor; refused like any edit command otherwise.
    pub(super) fn markdown_toggle_inline(
        &mut self,
        marker: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_chord_cmd_k();
        if !matches!(
            self.active_view_mode(),
            TabViewMode::MarkdownEdit | TabViewMode::MarkdownSplit
        ) {
            self.notice = Some(
                self.t(
                    "Markdown の編集表示（編集のみ・左右分割）でのみ使えます",
                    "Available only in the Markdown editing views (Edit or Split)",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        if self.edit_blocked(window, cx) {
            return;
        }
        if self.editor.read(cx).has_rectangle() {
            self.notice = Some(
                self.t(
                    "矩形選択では使えません（カーソルに変換してから実行してください）",
                    "Not available with a rectangle selection (convert it to cursors first)",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        let res = self
            .editor
            .update(cx, |editor, cx| editor.markdown_toggle_inline(marker, cx));
        match res {
            Err(err) => self.report(err, cx),
            Ok(()) => {
                self.panels.replace_coord.invalidate();
                self.panels.completion = None;
                if self.panels.show_find {
                    self.schedule_search_highlights(window, cx);
                }
            }
        }
        cx.notify();
    }

    /// Phase 8-9-1 D7: a Markdown preview message in the UI language.
    pub(super) fn md_message(&self, message: &str) -> String {
        if self.language == super::Language::Japanese {
            message.to_owned()
        } else {
            super::markdown_jobs::english(message)
        }
    }

    #[allow(dead_code)]
    pub(super) fn is_markdown_any_mode(&self) -> bool {
        matches!(
            self.active_view_mode(),
            TabViewMode::MarkdownEdit | TabViewMode::MarkdownSplit | TabViewMode::MarkdownPreview
        )
    }

    /// Returns true if the active tab's editor currently has an active IME preedit composition.
    pub(super) fn is_editor_ime_composing(&self, view: ViewId, cx: &Context<Self>) -> bool {
        self.editor
            .read(cx)
            .app
            .ime_state(view)
            .ok()
            .and_then(|ime| ime.marked)
            .is_some()
    }

    /// Cancels any in-flight Markdown parse and releases cached GPUI image assets for `tab_idx` (B-P6-R1-02).
    pub(super) fn cancel_markdown_parse_for_tab(&mut self, tab_idx: usize, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.get_mut(tab_idx) {
            tab.markdown.cancel.store(true, Ordering::Relaxed);
            tab.markdown.release_cached_images(cx);
        }
    }

    /// Requests cooperative cancellation of any active export/print job and releases in-memory
    /// Markdown caches on application exit (B-P6-R2-01 / B-P6-R2-03).
    /// Intentionally does NOT delete print PDFs already handed off to Preview; expired spool
    /// files are cleaned up safely by age (`STALE_PRINT_MAX_AGE`) on subsequent print prep.
    pub(super) fn prepare_markdown_for_app_exit(&mut self, cx: &mut Context<Self>) {
        let _ = self.markdown_cfg.export_jobs.request_cancel();
        for tab in &mut self.tabs {
            tab.markdown.cancel.store(true, Ordering::Relaxed);
            tab.markdown.release_cached_images(cx);
        }
    }

    /// Enforces the application-wide decoded image cache ceiling (`max_app_decoded_bytes`, 256 MiB)
    /// across all open tabs by evicting inactive tabs' image caches first (B-P6-R1-02).
    fn enforce_app_image_cache_budget(&mut self, keep_view: ViewId, cx: &mut Context<Self>) {
        let limit = ImageBudgetLimits::default().max_app_decoded_bytes;
        let mut total: u64 = self
            .tabs
            .iter()
            .map(|t| t.markdown.decoded_image_bytes())
            .fold(0u64, u64::saturating_add);
        if total <= limit {
            return;
        }
        for tab in &mut self.tabs {
            if tab.view == keep_view || total <= limit {
                continue;
            }
            let bytes = tab.markdown.decoded_image_bytes();
            if bytes > 0 {
                tab.markdown.release_cached_images(cx);
                total = total.saturating_sub(bytes);
            }
        }
    }

    /// Schedules an asynchronous, debounced, cancellable Markdown parse + image cache validation
    /// for the active tab (B-P6-05 / B-P6-R1-02). Never blocks editor typing or IME composition; preserves
    /// scroll offset and discards stale revisions / closed tabs / reordered tabs.
    pub(super) fn schedule_markdown_parse(&mut self, cx: &mut Context<Self>) {
        let blocks = self
            .tabs
            .get(self.active)
            .and_then(|t| t.markdown.doc.as_ref())
            .map_or(0, |d| d.blocks.len());
        self.schedule_markdown_parse_with_delay(preview_refresh_delay(blocks), cx);
    }

    pub(super) fn schedule_markdown_parse_immediate(&mut self, cx: &mut Context<Self>) {
        self.schedule_markdown_parse_with_delay(Duration::ZERO, cx);
    }

    fn schedule_markdown_parse_with_delay(&mut self, delay: Duration, cx: &mut Context<Self>) {
        if !self.is_markdown_preview_visible() {
            return;
        }
        let base_dir = self.active_doc_base_dir(cx);
        let allow_local_images = self.markdown_cfg.allow_local_images;
        let app_budget = self.markdown_cfg.app_image_budget.clone();
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        let view = tab.view;
        let Ok(snapshot) = self.editor.read(cx).app.visible_snapshot(view) else {
            return;
        };
        if let Some(existing) = &tab.markdown.doc
            && existing.revision == snapshot.revision()
            && !existing.cancelled
            && !tab.markdown.images_deferred
        {
            return;
        }
        // A request for this revision is already waiting or running (a caret move or a scroll
        // notifies the editor too): keep it rather than restart its wait.
        if tab.markdown.pending_rev == Some(snapshot.revision())
            && !tab.markdown.cancel.load(Ordering::Relaxed)
        {
            return;
        }

        tab.markdown.cancel.store(true, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        tab.markdown.cancel = cancel.clone();
        tab.markdown.parse_seq = tab.markdown.parse_seq.wrapping_add(1);
        let seq = tab.markdown.parse_seq;
        let expected_rev = snapshot.revision();
        tab.markdown.pending_rev = Some(expected_rev);

        cx.spawn(async move |this, cx| {
            if !delay.is_zero() {
                cx.background_executor().timer(delay).await;
            }
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            // Phase 8-9-1 D5: the request's place in the process-wide queue, taken after the
            // debounce (a request superseded while typing never queues), left on drop.
            let mut ticket = super::markdown_jobs::Ticket::new();
            let slot = loop {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                if let Some(slot) = ticket.try_start() {
                    break slot;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(20))
                    .await;
            };
            drop(ticket);
            let cancel_bg = cancel.clone();
            let bg_base_dir = base_dir.clone();
            let (parsed, img_cache) = cx
                .background_executor()
                .spawn(async move {
                    let parsed = {
                        let _slot = slot;
                        parse_markdown_with_control(
                            &snapshot,
                            MarkdownLimits::default(),
                            Some(&cancel_bg),
                        )
                    };
                    if parsed.cancelled || cancel_bg.load(Ordering::Relaxed) {
                        return (parsed, Some(HashMap::new()));
                    }
                    let imgs = check_doc_images_limited(
                        &parsed,
                        bg_base_dir.as_deref(),
                        allow_local_images,
                        &app_budget,
                        &cancel_bg,
                    );
                    (parsed, imgs)
                })
                .await;
            if parsed.cancelled || cancel.load(Ordering::Relaxed) {
                return;
            }
            let parsed = Arc::new(parsed);
            let _ = this.update(cx, |shell, cx| {
                // Match strictly by ViewId (immune to tab reordering / closing)
                let Some(tab_idx) = shell.tabs.iter().position(|t| t.view == view) else {
                    return;
                };
                if shell.tabs[tab_idx].markdown.parse_seq != seq {
                    return;
                }
                // This is the tab's current request: it is no longer pending, whatever follows.
                shell.tabs[tab_idx].markdown.pending_rev = None;
                let current_rev = shell
                    .editor
                    .read(cx)
                    .app
                    .visible_snapshot(view)
                    .ok()
                    .map(|s| s.revision());
                if current_rev != Some(expected_rev) {
                    return;
                }
                let current_base_dir = shell
                    .editor
                    .read(cx)
                    .app
                    .document_path(view)
                    .ok()
                    .flatten()
                    .and_then(|p| p.parent().map(Path::to_path_buf));
                if current_base_dir != base_dir {
                    return;
                }
                let deferred = img_cache.is_none();
                if let Some(img_cache) = img_cache {
                    // Release previous GPU/asset cache entries before installing updated images (B-P6-R1-02)
                    shell.tabs[tab_idx].markdown.release_cached_images(cx);
                    shell.tabs[tab_idx].markdown.validated_images = Arc::new(img_cache);
                }
                // Phase 8-9-2 (R1-IA-01): the caret of this revision (checked above), where the
                // text was edited, for matching this result's blocks to the previous ones.
                let edit_hint = shell
                    .editor
                    .read(cx)
                    .app
                    .view_state(view)
                    .ok()
                    .and_then(|st| st.selections.first().map(|sel| sel.head.0));
                let tab = &mut shell.tabs[tab_idx];
                tab.markdown.layout.borrow_mut().set_edit_hint(edit_hint);
                // Preserve scroll offset across async refresh; invalidate stale selection
                tab.markdown.doc = Some(parsed);
                tab.markdown.content_gen = tab.markdown.content_gen.wrapping_add(1);
                tab.markdown.images_deferred = deferred;
                let first = std::mem::replace(&mut tab.markdown.first_result_pending, false);
                tab.markdown.clear_selection();
                if !tab.markdown.search_query.is_empty() {
                    let q = tab.markdown.search_query.clone();
                    if let Some(doc) = &tab.markdown.doc {
                        tab.markdown.search_matches = doc.find_blocks_matching(&q);
                        tab.markdown.search_index = 0;
                    }
                }
                shell.enforce_app_image_cache_budget(view, cx);
                if deferred {
                    shell.schedule_markdown_image_retry(view, seq, cx);
                }
                // Phase 8-9-1-R1 (P891-IA-02): the first result shows where the editor is (a
                // document opened at a line, e.g. from Grep, in the preview-only view).
                if first && tab_idx == shell.active {
                    shell.align_preview_to_editor(cx);
                }
                // Phase 8-9-1-R1 (P891-IA-04): a result for a tab hidden meanwhile counts.
                shell.update_hidden_previews(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Phase 8-9-1 D5: checks the images of the preview of `view` again once an image slot is
    /// free. Stops when the tab was re-parsed (`seq` changed), closed, or its preview is no
    /// longer shown (the flag stays set, so the next parse request checks them).
    fn schedule_markdown_image_retry(&mut self, view: ViewId, seq: u64, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.iter().find(|t| t.view == view) else {
            return;
        };
        let Some(doc) = tab.markdown.doc.clone() else {
            return;
        };
        let cancel = tab.markdown.cancel.clone();
        let base_dir = self
            .editor
            .read(cx)
            .app
            .document_path(view)
            .ok()
            .flatten()
            .and_then(|p| p.parent().map(Path::to_path_buf));
        let allow_local_images = self.markdown_cfg.allow_local_images;
        let app_budget = self.markdown_cfg.app_image_budget.clone();
        let base_dir_check = base_dir.clone();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(250))
                .await;
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let still_wanted = this
                .update(cx, |shell, _| {
                    shell.tabs.get(shell.active).is_some_and(|t| {
                        t.view == view && t.markdown.parse_seq == seq && t.markdown.images_deferred
                    }) && shell.is_markdown_preview_visible()
                })
                .unwrap_or(false);
            if !still_wanted {
                return;
            }
            let cancel_bg = cancel.clone();
            let imgs = cx
                .background_executor()
                .spawn(async move {
                    check_doc_images_limited(
                        &doc,
                        base_dir.as_deref(),
                        allow_local_images,
                        &app_budget,
                        &cancel_bg,
                    )
                })
                .await;
            let _ = this.update(cx, |shell, cx| {
                let Some(tab_idx) = shell.tabs.iter().position(|t| t.view == view) else {
                    return;
                };
                if shell.tabs[tab_idx].markdown.parse_seq != seq || cancel.load(Ordering::Relaxed) {
                    return;
                }
                // The images were checked against the folder the document was in; it may have
                // been saved elsewhere meanwhile.
                let current_base_dir = shell
                    .editor
                    .read(cx)
                    .app
                    .document_path(view)
                    .ok()
                    .flatten()
                    .and_then(|p| p.parent().map(Path::to_path_buf));
                if current_base_dir != base_dir_check {
                    return;
                }
                match imgs {
                    Some(imgs) => {
                        shell.tabs[tab_idx].markdown.release_cached_images(cx);
                        let tab = &mut shell.tabs[tab_idx];
                        tab.markdown.validated_images = Arc::new(imgs);
                        tab.markdown.content_gen = tab.markdown.content_gen.wrapping_add(1);
                        tab.markdown.images_deferred = false;
                        shell.enforce_app_image_cache_budget(view, cx);
                        cx.notify();
                    }
                    None => shell.schedule_markdown_image_retry(view, seq, cx),
                }
            });
        })
        .detach();
    }

    /// Synchronously parses only when explicitly invoked by deterministic GUI test harness.
    #[cfg(feature = "gui-test")]
    pub(super) fn refresh_markdown_sync_now(&mut self, cx: &mut Context<Self>) {
        let base_dir = self.active_doc_base_dir(cx);
        let allow_local_images = self.markdown_cfg.allow_local_images;
        let app_budget = self.markdown_cfg.app_image_budget.clone();
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        let view = tab.view;
        let Ok(snapshot) = self.editor.read(cx).app.visible_snapshot(view) else {
            return;
        };
        if let Some(existing) = &tab.markdown.doc
            && existing.revision == snapshot.revision()
            && !existing.cancelled
        {
            return;
        }
        tab.markdown.cancel.store(true, Ordering::Relaxed);
        tab.markdown.cancel = Arc::new(AtomicBool::new(false));
        tab.markdown.parse_seq = tab.markdown.parse_seq.wrapping_add(1);
        let parsed = parse_markdown_with_control(&snapshot, MarkdownLimits::default(), None);
        let imgs = validate_doc_images_bg(
            &parsed,
            base_dir.as_deref(),
            allow_local_images,
            ImageBudgetLimits::default(),
            &app_budget,
            None,
        );
        self.tabs[self.active].markdown.release_cached_images(cx);
        self.tabs[self.active].markdown.doc = Some(Arc::new(parsed));
        self.tabs[self.active].markdown.validated_images = Arc::new(imgs);
        self.tabs[self.active].markdown.content_gen =
            self.tabs[self.active].markdown.content_gen.wrapping_add(1);
        self.enforce_app_image_cache_budget(view, cx);
    }

    /// Syncs preview highlight and scroll position from the editor viewport/caret (B-P6-04).
    /// Skips during active IME composition or Preview-origin cooldown to prevent loops/jitter.
    pub(super) fn sync_preview_from_editor(&mut self, cx: &mut Context<Self>) {
        if !self.markdown_cfg.sync_scroll {
            return;
        }
        self.align_preview_to_editor(cx);
    }

    /// Shows the block of the editor's top line at the top of the preview. Used by the
    /// scroll sync and, whatever the sync setting, once for a file's first parse result (so
    /// a file opened at a line, e.g. from Grep, shows that line in the preview too).
    pub(super) fn align_preview_to_editor(&mut self, cx: &mut Context<Self>) {
        if !self.is_markdown_preview_visible() {
            return;
        }
        let Some(view) = self.tabs.get(self.active).map(|t| t.view) else {
            return;
        };
        if self.is_editor_ime_composing(view, cx) {
            return;
        }
        let font_size = self.markdown_cfg.preview_font_size;
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        if tab.markdown.last_sync_origin == SyncOrigin::Preview
            && tab
                .markdown
                .last_sync_at
                .is_some_and(|t| t.elapsed() < Duration::from_millis(SYNC_COOLDOWN_MS))
        {
            return;
        }
        let Some(doc) = tab.markdown.doc.clone() else {
            return;
        };
        let editor = self.editor.read(cx);
        let Ok(snapshot) = editor.app.visible_snapshot(view) else {
            return;
        };
        if snapshot.revision() != doc.revision {
            return;
        }
        let Ok(state) = editor.app.view_state(view) else {
            return;
        };
        // Prefer viewport top byte when scrolled, falling back to caret position
        let anchor_byte = if state.viewport.0 > 0 {
            state.viewport.0
        } else {
            state.selections.first().map_or(0, |sel| sel.head.0)
        };
        if let Some(block_idx) = doc.block_index_for_byte(anchor_byte) {
            let changed = tab.markdown.highlighted_block != Some(block_idx);
            tab.markdown.highlighted_block = Some(block_idx);
            tab.markdown.last_sync_origin = SyncOrigin::Editor;
            tab.markdown.last_sync_at = Some(Instant::now());
            if changed {
                let target_y = preview_block_y(&tab.markdown, &doc, block_idx, font_size);
                tab.markdown
                    .scroll_handle
                    .set_offset(point(px(0.0), px(-target_y)));
                self.notify_markdown_preview(cx);
            }
        }
    }

    /// Phase 8-9-1: the cached preview draws again (its scroll position changed, which
    /// `PreviewKey` does not compare). Called from event handlers, not while drawing.
    pub(super) fn notify_markdown_preview(&self, cx: &mut gpui::App) {
        self.md_preview.update(cx, |_, cx| cx.notify());
    }

    /// Syncs editor viewport from preview scroll wheel position (B-P6-04).
    /// Disabled when `sync_scroll` is OFF, during IME composition, or during Editor-origin cooldown.
    pub(super) fn sync_editor_from_preview_scroll(&mut self, cx: &mut Context<Self>) {
        if !self.markdown_cfg.sync_scroll || self.active_view_mode() != TabViewMode::MarkdownSplit {
            return;
        }
        let Some(view) = self.tabs.get(self.active).map(|t| t.view) else {
            return;
        };
        if self.is_editor_ime_composing(view, cx) {
            return;
        }
        let font_size = self.markdown_cfg.preview_font_size;
        let (doc, block_at_top) = {
            let Some(tab) = self.tabs.get_mut(self.active) else {
                return;
            };
            if tab.markdown.last_sync_origin == SyncOrigin::Editor
                && tab
                    .markdown
                    .last_sync_at
                    .is_some_and(|t| t.elapsed() < Duration::from_millis(SYNC_COOLDOWN_MS))
            {
                return;
            }
            let Some(doc) = tab.markdown.doc.clone() else {
                return;
            };
            tab.markdown.last_sync_origin = SyncOrigin::Preview;
            tab.markdown.last_sync_at = Some(Instant::now());
            let block = preview_block_at(&tab.markdown, &doc, font_size);
            (doc, block)
        };
        let current_rev = self
            .editor
            .read(cx)
            .app
            .visible_snapshot(view)
            .ok()
            .map(|s| s.revision());
        if current_rev != Some(doc.revision) {
            return;
        }
        if let Some(block_idx) = block_at_top
            && let Some(range) = doc.source_range_for_block(block_idx)
        {
            if let Some(tab) = self.tabs.get_mut(self.active) {
                tab.markdown.highlighted_block = Some(block_idx);
            }
            self.editor.update(cx, |ed, cx| {
                let _ = ed.app.set_viewport(view, BytePos(range.start));
                cx.notify();
            });
        }
    }

    /// Jumps editor caret and viewport to a strictly Revision/DocumentId-verified preview block (B-P6-02 / B-P6-04).
    pub(super) fn jump_editor_to_markdown_block(
        &mut self,
        target: PreviewAnchorTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(active_view) = self.tabs.get(self.active).map(|t| t.view) else {
            return;
        };
        if active_view != target.view {
            return;
        }
        if self.is_editor_ime_composing(active_view, cx) {
            return;
        }
        let Some(doc) = self
            .tabs
            .get(self.active)
            .and_then(|t| t.markdown.doc.clone())
        else {
            return;
        };
        let current_rev = self
            .editor
            .read(cx)
            .app
            .visible_snapshot(active_view)
            .ok()
            .map(|s| s.revision());
        if current_rev != Some(target.revision)
            || current_rev.map(Revision::document_id) != Some(target.doc_id)
            || doc.revision != target.revision
        {
            self.notice = Some(
                self.t(
                    "プレビュー更新中のため位置移動を保留しました",
                    "Preview is refreshing; jump deferred",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        let Some(range) = doc.source_range_for_block(target.block_idx) else {
            return;
        };
        if let Some(tab) = self.tabs.get_mut(self.active) {
            tab.markdown.highlighted_block = Some(target.block_idx);
            tab.markdown.last_sync_origin = SyncOrigin::Preview;
            tab.markdown.last_sync_at = Some(Instant::now());
        }
        let target_byte = BytePos(range.start);
        self.editor.update(cx, |ed, cx| {
            let _ = ed.app.dispatch(
                active_view,
                CommandId::SetSelection,
                CommandArgs::Selections(vec![Selection::caret(target_byte)]),
            );
            let _ = ed.app.set_viewport(active_view, target_byte);
            cx.notify();
        });
        let _ = window;
        cx.notify();
    }

    // -----------------------------------------------------------------------
    // Preview Search & Text Selection Copy (B-P6-04)
    // -----------------------------------------------------------------------

    pub(super) fn open_preview_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.get_mut(self.active) {
            tab.markdown.search_open = true;
            let existing = tab.markdown.search_query.clone();
            self.markdown_cfg
                .search_input
                .update(cx, |inp, cx| inp.set_text(&existing, cx));
        }
        let handle = self.markdown_cfg.search_input.read(cx).focus_handle(cx);
        handle.focus(window);
        cx.notify();
    }

    pub(super) fn close_preview_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.get_mut(self.active) {
            tab.markdown.search_open = false;
            tab.markdown.search_matches.clear();
            tab.markdown.search_index = 0;
        }
        // The field is no longer drawn: the focus goes back to the editor or the preview.
        self.focus_editor(window, cx);
        cx.notify();
    }

    pub(super) fn update_preview_search_query(&mut self, query: String, cx: &mut Context<Self>) {
        let font_size = self.markdown_cfg.preview_font_size;
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        tab.markdown.search_query = query.clone();
        if let Some(doc) = tab.markdown.doc.clone() {
            tab.markdown.search_matches = doc.find_blocks_matching(&query);
            tab.markdown.search_index = 0;
            if let Some(&first_blk) = tab.markdown.search_matches.first() {
                let y = preview_block_y(&tab.markdown, &doc, first_blk, font_size);
                tab.markdown
                    .scroll_handle
                    .set_offset(point(px(0.0), px(-y)));
                tab.markdown.highlighted_block = Some(first_blk);
            }
        } else {
            tab.markdown.search_matches.clear();
            tab.markdown.search_index = 0;
        }
        self.notify_markdown_preview(cx);
        cx.notify();
    }

    pub(super) fn preview_search_step(&mut self, delta: isize, cx: &mut Context<Self>) {
        let font_size = self.markdown_cfg.preview_font_size;
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        let total = tab.markdown.search_matches.len();
        if total == 0 {
            return;
        }
        let next =
            ((tab.markdown.search_index as isize + delta).rem_euclid(total as isize)) as usize;
        tab.markdown.search_index = next;
        let blk = tab.markdown.search_matches[next];
        if let Some(doc) = tab.markdown.doc.clone() {
            let y = preview_block_y(&tab.markdown, &doc, blk, font_size);
            tab.markdown
                .scroll_handle
                .set_offset(point(px(0.0), px(-y)));
            tab.markdown.highlighted_block = Some(blk);
        }
        self.notify_markdown_preview(cx);
        cx.notify();
    }

    /// Returns true if pinch zoom / `Cmd+0` should target the Markdown preview pane
    /// instead of the editor pane (Phase 6-R2 §6.6).
    /// Text / Outline / MarkdownEdit modes ALWAYS return false (unchanged existing path).
    pub(super) fn is_markdown_preview_zoom_target(&self, window: &Window) -> bool {
        match self.active_view_mode() {
            TabViewMode::MarkdownPreview => true,
            TabViewMode::MarkdownSplit => self.markdown_cfg.preview_focus.is_focused(window),
            _ => false,
        }
    }

    /// Copies selected preview text when the preview pane is the active copy target:
    /// - In Preview-only mode: always copies preview selection (or full preview text if none),
    ///   never leaking hidden editor selection (B-P6-04 §6.3).
    /// - In Split mode: ONLY handles `Cmd+C` when `preview_focus` is focused; when the editor
    ///   pane has focus, returns `false` so stale preview selections never hijack editor copy (§6.5).
    pub(super) fn copy_markdown_preview_selection_if_active(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let mode = self.active_view_mode();
        match mode {
            TabViewMode::MarkdownPreview => {
                self.copy_markdown_preview_explicit(cx);
                true
            }
            TabViewMode::MarkdownSplit => {
                if !self.markdown_cfg.preview_focus.is_focused(window) {
                    return false;
                }
                let Some(selected) = self
                    .tabs
                    .get(self.active)
                    .and_then(|t| t.markdown.selected_plain_text())
                else {
                    return false;
                };
                crate::native::clipboard::write(cx, ClipboardItem::new_string(selected));
                self.notice = Some(
                    self.t(
                        "プレビューの選択テキストをコピーしました",
                        "Copied selected preview text",
                    )
                    .into(),
                );
                cx.notify();
                true
            }
            _ => false,
        }
    }

    /// Explicitly copies preview selection (or full preview text) from the preview toolbar Copy button.
    pub(super) fn copy_markdown_preview_explicit(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        if let Some(selected) = tab.markdown.selected_plain_text() {
            crate::native::clipboard::write(cx, ClipboardItem::new_string(selected));
            self.notice = Some(
                self.t(
                    "プレビューの選択テキストをコピーしました",
                    "Copied selected preview text",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        if let Some(doc) = &tab.markdown.doc {
            let mut out = String::new();
            for b in &doc.blocks {
                collect_block_plain_text(b, &mut out);
            }
            crate::native::clipboard::write(cx, ClipboardItem::new_string(out));
            self.notice = Some(
                self.t("プレビュー本文をコピーしました", "Copied preview text")
                    .into(),
            );
            cx.notify();
        }
    }

    // -----------------------------------------------------------------------
    // Mode toggles & settings
    // -----------------------------------------------------------------------

    /// Toggles Markdown Preview mode (`Cmd+Shift+V`), returning to the previous non-preview mode.
    pub(super) fn toggle_markdown_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.active_view_mode();
        let next = if current == TabViewMode::MarkdownPreview {
            self.tabs
                .get(self.active)
                .map(|t| t.markdown.last_non_preview_mode)
                .filter(|&m| m != TabViewMode::MarkdownPreview)
                .unwrap_or(TabViewMode::MarkdownEdit)
        } else {
            // Phase 8-9-1 D3: refuse before anything (the remembered mode) changes.
            if self.view_switch_refused(TabViewMode::MarkdownPreview, cx) {
                return;
            }
            if let Some(tab) = self.tabs.get_mut(self.active) {
                tab.markdown.last_non_preview_mode = current;
            }
            TabViewMode::MarkdownPreview
        };
        self.set_tab_view_mode(next, window, cx);
    }

    /// Toggles Markdown Split mode (`Cmd+K V`), returning to Markdown Edit when already split.
    pub(super) fn toggle_markdown_split(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = if self.active_view_mode() == TabViewMode::MarkdownSplit {
            TabViewMode::MarkdownEdit
        } else {
            TabViewMode::MarkdownSplit
        };
        self.set_tab_view_mode(next, window, cx);
    }

    pub(super) fn toggle_markdown_sync(&mut self, cx: &mut Context<Self>) {
        self.markdown_cfg.sync_scroll = !self.markdown_cfg.sync_scroll;
        self.save_user_settings_to_disk();
        self.notice = Some(
            if self.markdown_cfg.sync_scroll {
                self.t("編集・プレビュー同期: ON", "Editor/Preview Sync: ON")
            } else {
                self.t("編集・プレビュー同期: OFF", "Editor/Preview Sync: OFF")
            }
            .into(),
        );
        cx.notify();
    }

    pub(super) fn cycle_markdown_preview_theme(&mut self, cx: &mut Context<Self>) {
        self.markdown_cfg.preview_theme = match self.markdown_cfg.preview_theme {
            MarkdownPreviewTheme::Light => MarkdownPreviewTheme::Dark,
            MarkdownPreviewTheme::Dark => MarkdownPreviewTheme::System,
            MarkdownPreviewTheme::System => MarkdownPreviewTheme::Light,
        };
        self.save_user_settings_to_disk();
        self.notice = Some(
            format!(
                "{}: {}",
                self.t("Markdown プレビューテーマ", "Markdown Preview Theme"),
                self.markdown_cfg.preview_theme.as_str()
            )
            .into(),
        );
        cx.notify();
    }

    pub(super) fn adjust_markdown_preview_font_size(&mut self, delta: f32, cx: &mut Context<Self>) {
        if self.step_markdown_preview_font_size(delta, cx) {
            self.save_user_settings_to_disk();
        }
    }

    /// The new size without writing the settings; `false` at a limit, where nothing changes.
    pub(super) fn step_markdown_preview_font_size(
        &mut self,
        delta: f32,
        cx: &mut Context<Self>,
    ) -> bool {
        let next = (self.markdown_cfg.preview_font_size + delta)
            .clamp(f32::from(MIN_FONT_SIZE), f32::from(MAX_FONT_SIZE));
        if next == self.markdown_cfg.preview_font_size {
            return false;
        }
        self.markdown_cfg.preview_font_size = next;
        self.sync_preview_from_editor(cx);
        cx.notify();
        true
    }

    pub(super) fn reset_markdown_preview_font_size(&mut self, cx: &mut Context<Self>) {
        self.markdown_cfg.preview_font_size = f32::from(DEFAULT_FONT_SIZE);
        self.save_user_settings_to_disk();
        self.sync_preview_from_editor(cx);
        cx.notify();
    }

    pub(super) fn set_markdown_split_ratio(&mut self, ratio: f32, persist: bool) {
        let clamped = ratio.clamp(0.20, 0.80);
        self.markdown_cfg.split_ratio = clamped;
        if let Some(tab) = self.tabs.get_mut(self.active) {
            tab.markdown_split_ratio = Some(clamped);
        }
        if persist {
            self.save_user_settings_to_disk();
        }
    }

    fn active_doc_base_dir(&self, cx: &Context<Self>) -> Option<PathBuf> {
        let view = self.tabs.get(self.active).map(|t| t.view)?;
        self.editor
            .read(cx)
            .app
            .file_info(view)
            .ok()
            .and_then(|info| info.path?.parent().map(Path::to_path_buf))
    }

    /// Handles explicit clicks on a Markdown link in preview with Revision verification (B-P6-02).
    /// gui-test: a click on a preview link with `target`.
    #[cfg(feature = "gui-test")]
    pub(super) fn handle_markdown_link_click_for_test(
        &mut self,
        target: LinkTarget,
        view: ViewId,
        revision: Revision,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.handle_markdown_link_click(target, view, revision.document_id(), revision, window, cx);
    }

    fn handle_markdown_link_click(
        &mut self,
        target: LinkTarget,
        source_view: ViewId,
        source_doc_id: DocumentId,
        source_rev: Revision,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match target {
            LinkTarget::DocumentAnchor(anchor) => {
                let heading_target = self
                    .tabs
                    .get(self.active)
                    .filter(|t| t.view == source_view)
                    .and_then(|t| t.markdown.doc.as_ref())
                    .filter(|d| d.revision == source_rev)
                    .and_then(|d| d.heading_for_anchor(&anchor))
                    .map(|h| (h.block_index, h.title.clone()));
                if let Some((block_idx, title)) = heading_target {
                    let anchor_target = PreviewAnchorTarget {
                        view: source_view,
                        doc_id: source_doc_id,
                        revision: source_rev,
                        block_idx,
                    };
                    self.jump_editor_to_markdown_block(anchor_target, window, cx);
                    if let Some(tab) = self.tabs.get_mut(self.active)
                        && let Some(doc) = tab.markdown.doc.clone()
                    {
                        let y = preview_block_y(
                            &tab.markdown,
                            &doc,
                            block_idx,
                            self.markdown_cfg.preview_font_size,
                        );
                        tab.markdown
                            .scroll_handle
                            .set_offset(point(px(0.0), px(-y)));
                    }
                    self.notify_markdown_preview(cx);
                    self.notice = Some(
                        format!(
                            "{}: {title}",
                            self.t("見出しへ移動しました", "Jumped to heading")
                        )
                        .into(),
                    );
                } else {
                    self.notice = Some(
                        format!(
                            "{}: #{anchor}",
                            self.t("文書内アンカーが見つかりません", "Anchor not found")
                        )
                        .into(),
                    );
                }
            }
            LinkTarget::MomijiNodeLink(link) => {
                self.outline_resolve_and_jump_link(&link, window, cx);
            }
            LinkTarget::ExternalUrl(url) => {
                // Phase 8-11-1: a launch that fails is reported, never as opened. The child is
                // waited for on a thread of its own so it does not stay as a zombie (if that
                // thread cannot start, the child is dropped unwaited: rare, recorded).
                #[cfg(windows)]
                let opened = {
                    cx.open_url(&url);
                    true
                };
                #[cfg(not(windows))]
                let opened = std::process::Command::new("/usr/bin/open")
                    .arg(&url)
                    .spawn()
                    .map(|mut child| {
                        let _ = std::thread::Builder::new()
                            .name("momiji-open-url".into())
                            .spawn(move || {
                                let _ = child.wait();
                            });
                    })
                    .is_ok();
                self.notice = Some(
                    format!(
                        "{}: {url}",
                        if opened {
                            // Review N6: only the hand-over to the system is known here,
                            // not whether a program opened the URL.
                            self.t(
                                "外部リンクを開くよう依頼しました",
                                "Asked the system to open the external URL",
                            )
                        } else {
                            self.t(
                                "外部リンクを開けませんでした",
                                "Could not open the external URL",
                            )
                        }
                    )
                    .into(),
                );
            }
            LinkTarget::LocalDocument(rel) => {
                let Some(base_dir) = self.active_doc_base_dir(cx) else {
                    self.notice = Some(
                        self.t(
                            "未保存文書のため相対リンク先を解決できません",
                            "Save document first to resolve relative links",
                        )
                        .into(),
                    );
                    cx.notify();
                    return;
                };
                // Phase 8-9-1 D6: refuse a known network location before any file access
                // (lexical, no I/O), then resolve the link (canonicalize, which follows symbolic
                // links and may block on a stalled disk) off the GUI thread. Opening checks the
                // resolved path again (`open_path_dedup`).
                if super::network_guard::is_known_network_path(&base_dir)
                    || super::network_guard::is_known_network_path(&base_dir.join(&rel))
                {
                    self.notice = Some(
                        self.t(
                            "ネットワーク上のファイルは開けません（ローカルディスクのみ対応）",
                            "Files on network volumes cannot be opened (local disks only)",
                        )
                        .into(),
                    );
                    cx.notify();
                    return;
                }
                // One resolution at a time: a link on a stalled disk must not take every
                // background thread (the parses and image checks run there too).
                let Some(busy) = super::markdown_jobs::LinkResolution::try_start() else {
                    self.notice = Some(
                        self.t(
                            "前のリンクを開いています。しばらく待ってからもう一度押してください",
                            "Still opening the previous link; try again in a moment",
                        )
                        .into(),
                    );
                    cx.notify();
                    return;
                };
                let resolve = cx.background_executor().spawn(async move {
                    let _busy = busy;
                    resolve_safe_local_asset(&base_dir, &rel)
                });
                cx.spawn_in(window, async move |this, cx| {
                    let resolved = resolve.await;
                    let _ = this.update_in(cx, |shell, window, cx| {
                        match resolved {
                            Ok(path) => shell.open_path_dedup(path, window, cx),
                            Err(reason) => {
                                shell.notice = Some(shell.md_message(&reason).into());
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
            LinkTarget::RejectedUnsafe { reason, .. } => {
                self.notice = Some(self.md_message(&reason).into());
            }
        }
        cx.notify();
    }

    /// Toggles a GFM task checkbox ONLY if ViewId, DocumentId, Revision, IME state,
    /// read-only flag, and exact source token match the rendered preview state (B-P6-02).
    pub(super) fn handle_markdown_checkbox_click(
        &mut self,
        target: CheckboxTarget,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(active_view) = self.tabs.get(self.active).map(|t| t.view) else {
            return false;
        };
        if active_view != target.view {
            self.notice = Some(
                self.t(
                    "別タブの古いプレビューからのチェック操作を拒否しました",
                    "Rejected stale checkbox click from inactive tab",
                )
                .into(),
            );
            cx.notify();
            return false;
        }
        if self.is_editor_ime_composing(active_view, cx) {
            self.notice = Some(
                self.t(
                    "日本語 IME 変換中のためチェックボックス変更を保留しました",
                    "Checkbox toggle deferred during IME composition",
                )
                .into(),
            );
            cx.notify();
            return false;
        }
        let (is_ro, snapshot) = {
            let ed = self.editor.read(cx);
            let ro = ed
                .app
                .view_state(active_view)
                .ok()
                .is_some_and(|s| s.read_only);
            let snap = ed.app.visible_snapshot(active_view).ok();
            (ro, snap)
        };
        if is_ro {
            self.notice = Some(
                self.t(
                    "読み取り専用文書のためチェックボックスを変更できません",
                    "Cannot toggle checkbox in read-only document",
                )
                .into(),
            );
            cx.notify();
            return false;
        }
        let Some(snap) = snapshot else {
            return false;
        };
        // B-P6-02: Strict DocumentId & Revision match against rendered preview!
        if snap.revision().document_id() != target.doc_id || snap.revision() != target.revision {
            self.notice = Some(
                self.t(
                    "文書が更新されたため古いプレビューからのチェック操作を中止しました",
                    "Refused checkbox edit from stale preview revision",
                )
                .into(),
            );
            self.schedule_markdown_parse_immediate(cx);
            cx.notify();
            return false;
        }
        // Verify exact checkbox token matches what was rendered
        let actual_token = snap
            .text(BytePos(target.task_range.start)..BytePos(target.task_range.end))
            .ok();
        let token_matches = matches!(
            (target.expected_checked, actual_token.as_deref()),
            (false, Some("[ ]")) | (true, Some("[x]" | "[X]"))
        );
        if !token_matches {
            self.notice = Some(
                self.t(
                    "チェックボックス位置が一致しないため操作を中止しました",
                    "Checkbox target mismatch; edit aborted",
                )
                .into(),
            );
            cx.notify();
            return false;
        }
        let Some(tx) = plan_toggle_task_checkbox(&snap, target.task_range) else {
            return false;
        };
        let applied = self.editor.update(cx, |ed, cx| {
            let res = ed
                .app
                .apply_checked_transaction(active_view, target.revision, tx);
            cx.notify();
            res
        });
        if applied.is_ok() {
            // Async reparse keeps GUI responsive (B-P6-05)
            self.schedule_markdown_parse_immediate(cx);
            cx.notify();
            true
        } else {
            self.notice = Some(
                self.t(
                    "文書が更新されたためチェック変更を適用しませんでした",
                    "Checkbox edit rejected due to revision conflict",
                )
                .into(),
            );
            cx.notify();
            false
        }
    }

    // -----------------------------------------------------------------------
    // Async HTML / PDF Export & Secure Print with Job Control (B-P6-R2-01, 02, 03)
    // -----------------------------------------------------------------------

    /// Acquires the single application-wide export/print job slot (B-P6-R2-03).
    /// Refuses concurrent requests while another job is `Running`, `Cancelling` (stopping),
    /// or `Finalizing`.
    pub(super) fn begin_export_job(
        &mut self,
        kind: &'static str,
        cx: &mut Context<Self>,
    ) -> Option<ExportJobRunGuard> {
        match self.markdown_cfg.export_jobs.begin(kind) {
            Ok(guard) => Some(guard),
            Err(busy) => {
                let msg = match busy.phase {
                    ExportJobPhase::Cancelling => format!(
                        "{} ({})",
                        self.t(
                            "前回の出力処理を停止しています。完了するまで新規出力・印刷は開始できません",
                            "Stopping previous export job; wait until it finishes before starting a new one",
                        ),
                        busy.active_kind
                    ),
                    ExportJobPhase::Finalizing => format!(
                        "{} ({})",
                        self.t(
                            "出力の確定処理中です。完了までお待ちください",
                            "Finalizing export output; please wait until completion",
                        ),
                        busy.active_kind
                    ),
                    _ => format!(
                        "{} ({})",
                        self.t(
                            "別の出力または印刷処理を実行中です。完了または中止してから再実行してください",
                            "Another export/print job is already running; wait or cancel first",
                        ),
                        busy.active_kind
                    ),
                };
                self.notice = Some(msg.into());
                cx.notify();
                None
            }
        }
    }

    /// Requests cooperative cancellation of the currently active export/print job (B-P6-R2-03).
    /// Keeps the exclusive slot locked in `Cancelling` until the background job actually finishes.
    pub(super) fn cancel_active_export_job(&mut self, cx: &mut Context<Self>) -> bool {
        match self.markdown_cfg.export_jobs.request_cancel() {
            CancelJobOutcome::Requested { kind, .. }
            | CancelJobOutcome::AlreadyCancelling { kind, .. } => {
                self.notice = Some(
                    format!(
                        "{} ({kind})",
                        self.t("出力処理を停止しています…", "Stopping export job…")
                    )
                    .into(),
                );
                cx.notify();
                true
            }
            CancelJobOutcome::AlreadyFinalizing { kind, .. } => {
                self.notice = Some(
                    format!(
                        "{} ({kind})",
                        self.t(
                            "出力の確定処理中のため中止できません",
                            "Export is already finalizing and cannot be cancelled",
                        )
                    )
                    .into(),
                );
                cx.notify();
                false
            }
            CancelJobOutcome::NoActiveJob => false,
        }
    }

    /// Exports the active document to safe offline HTML fully asynchronously (B-P6-R1-03 / B-P6-R1-04).
    pub(super) fn export_markdown_html_action(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        let view = tab.view;
        let Ok(snapshot) = self.editor.read(cx).app.visible_snapshot(view) else {
            return;
        };
        let base_dir = self.active_doc_base_dir(cx);
        let title = tab.label.to_string();
        let theme = match self.markdown_cfg.export_theme {
            MarkdownPreviewTheme::Dark => ExportTheme::Dark,
            _ => ExportTheme::Light,
        };
        let app_budget = self.markdown_cfg.app_image_budget.clone();
        let Some(guard) = self.begin_export_job("HTML", cx) else {
            return;
        };
        let cancel = guard.cancel_flag();

        let prompt = cx.prompt_for_new_path(
            base_dir.as_deref().unwrap_or_else(|| Path::new(".")),
            Some(&format!("{title}.html")),
        );
        self.notice = Some(
            self.t(
                "HTML 出力先を選択してください…",
                "Choose HTML export destination…",
            )
            .into(),
        );
        cx.notify();

        cx.spawn(async move |this, cx| {
            let mut guard = guard;
            let chosen = prompt.await;
            if guard.is_cancelled() {
                guard.release();
                let _ = this.update(cx, |shell, cx| {
                    shell.notice = Some(
                        shell
                            .t("HTML 出力を中止しました", "HTML export cancelled")
                            .into(),
                    );
                    cx.notify();
                });
                return;
            }
            let Ok(Ok(Some(path))) = chosen else {
                guard.release();
                let _ = this.update(cx, |shell, cx| {
                    shell.notice = Some(
                        shell
                            .t("HTML 出力をキャンセルしました", "HTML export cancelled")
                            .into(),
                    );
                    cx.notify();
                });
                return;
            };

            let (outcome, mut guard) = cx
                .background_executor()
                .spawn(async move {
                    if guard.is_cancelled() {
                        return (Err(None), guard);
                    }
                    let parsed = parse_markdown_with_control(
                        &snapshot,
                        MarkdownLimits::for_export(),
                        Some(&cancel),
                    );
                    if parsed.cancelled || guard.is_cancelled() {
                        return (Err(None), guard);
                    }
                    let budget = ImageBudgetLimits::default();
                    let preloaded = preload_export_assets_bg(
                        &parsed,
                        base_dir.as_deref(),
                        budget,
                        Some(&cancel),
                    );
                    if guard.is_cancelled() {
                        return (Err(None), guard);
                    }
                    let opts = ExportOptions {
                        title,
                        theme,
                        doc_base_dir: base_dir,
                        preloaded_assets: preloaded,
                        image_limits: ImageSafetyLimits::default(),
                        image_budget: budget,
                        app_image_budget: Some(app_budget),
                        allow_partial_export: false,
                        cancel: Some(cancel.clone()),
                    };
                    let (html, report) = match export_markdown_to_html_checked(&parsed, &opts) {
                        Ok(res) => res,
                        Err(momiji_core::markdown_export::ExportError::Cancelled) => {
                            return (Err(None), guard);
                        }
                        Err(e) => return (Err(Some(e.to_string())), guard),
                    };
                    if !guard.try_enter_finalizing() {
                        return (Err(None), guard);
                    }
                    let res = save_as_new(&path, html.as_bytes())
                        .map(|_| (path, report))
                        .map_err(|e| Some(format!("既存ファイル保護または保存失敗: {e}")));
                    (res, guard)
                })
                .await;

            guard.release();

            let _ = this.update(cx, |shell, cx| {
                match outcome {
                    Ok((path, report)) => {
                        let summary = format_export_asset_summary(&report);
                        shell.notice = Some(
                            format!(
                                "{}: {}{summary}",
                                shell.t("HTML を書き出しました", "Exported HTML"),
                                path.display(),
                            )
                            .into(),
                        );
                    }
                    Err(Some(msg)) => {
                        shell.notice = Some(
                            format!(
                                "{}: {msg}",
                                shell.t("HTML 出力を中止しました", "HTML export refused")
                            )
                            .into(),
                        );
                    }
                    Err(None) => {
                        shell.notice = Some(
                            shell
                                .t("HTML 出力を中止しました", "HTML export cancelled")
                                .into(),
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Exports the active document to pure-Rust PDF 1.4 fully asynchronously (B-P6-R1-03 / B-P6-R1-04).
    pub(super) fn export_markdown_pdf_action(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        let view = tab.view;
        let Ok(snapshot) = self.editor.read(cx).app.visible_snapshot(view) else {
            return;
        };
        let base_dir = self.active_doc_base_dir(cx);
        let title = tab.label.to_string();
        let theme = match self.markdown_cfg.export_theme {
            MarkdownPreviewTheme::Dark => ExportTheme::Dark,
            _ => ExportTheme::Light,
        };
        let app_budget = self.markdown_cfg.app_image_budget.clone();
        let Some(guard) = self.begin_export_job("PDF", cx) else {
            return;
        };
        let cancel = guard.cancel_flag();

        let prompt = cx.prompt_for_new_path(
            base_dir.as_deref().unwrap_or_else(|| Path::new(".")),
            Some(&format!("{title}.pdf")),
        );
        self.notice = Some(
            self.t(
                "PDF 出力先を選択してください…",
                "Choose PDF export destination…",
            )
            .into(),
        );
        cx.notify();

        cx.spawn(async move |this, cx| {
            let mut guard = guard;
            let chosen = prompt.await;
            if guard.is_cancelled() {
                guard.release();
                let _ = this.update(cx, |shell, cx| {
                    shell.notice = Some(
                        shell
                            .t("PDF 出力を中止しました", "PDF export cancelled")
                            .into(),
                    );
                    cx.notify();
                });
                return;
            }
            let Ok(Ok(Some(path))) = chosen else {
                guard.release();
                let _ = this.update(cx, |shell, cx| {
                    shell.notice = Some(
                        shell
                            .t("PDF 出力をキャンセルしました", "PDF export cancelled")
                            .into(),
                    );
                    cx.notify();
                });
                return;
            };

            let (outcome, mut guard) = cx
                .background_executor()
                .spawn(async move {
                    if guard.is_cancelled() {
                        return (Err(None), guard);
                    }
                    let parsed = parse_markdown_with_control(
                        &snapshot,
                        MarkdownLimits::for_export(),
                        Some(&cancel),
                    );
                    if parsed.cancelled || guard.is_cancelled() {
                        return (Err(None), guard);
                    }
                    let budget = ImageBudgetLimits::default();
                    let preloaded = preload_export_assets_bg(
                        &parsed,
                        base_dir.as_deref(),
                        budget,
                        Some(&cancel),
                    );
                    if guard.is_cancelled() {
                        return (Err(None), guard);
                    }
                    let opts = ExportOptions {
                        title,
                        theme,
                        doc_base_dir: base_dir,
                        preloaded_assets: preloaded,
                        image_limits: ImageSafetyLimits::default(),
                        image_budget: budget,
                        app_image_budget: Some(app_budget),
                        allow_partial_export: false,
                        cancel: Some(cancel.clone()),
                    };
                    let (pdf_bytes, report) = match export_markdown_to_pdf_checked(&parsed, &opts) {
                        Ok(res) => res,
                        Err(momiji_core::markdown_export::ExportError::Cancelled) => {
                            return (Err(None), guard);
                        }
                        Err(e) => return (Err(Some(e.to_string())), guard),
                    };
                    if !guard.try_enter_finalizing() {
                        return (Err(None), guard);
                    }
                    let res = save_as_new(&path, &pdf_bytes)
                        .map(|_| (path, report))
                        .map_err(|e| Some(format!("既存ファイル保護または保存失敗: {e}")));
                    (res, guard)
                })
                .await;

            guard.release();

            let _ = this.update(cx, |shell, cx| {
                match outcome {
                    Ok((path, report)) => {
                        let summary = format_export_asset_summary(&report);
                        shell.notice = Some(
                            format!(
                                "{}: {} ({} pages){summary}",
                                shell.t("PDF を書き出しました", "Exported PDF"),
                                path.display(),
                                report.pdf_pages
                            )
                            .into(),
                        );
                    }
                    Err(Some(msg)) => {
                        shell.notice = Some(
                            format!(
                                "{}: {msg}",
                                shell.t("PDF 出力を中止しました", "PDF export refused")
                            )
                            .into(),
                        );
                    }
                    Err(None) => {
                        shell.notice = Some(
                            shell
                                .t("PDF 出力を中止しました", "PDF export cancelled")
                                .into(),
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Securely generates a print PDF (white background) in a private `0o700` spool directory
    /// with `0o600` exclusive creation (`OwnedPrintPdf`) and launches macOS Preview asynchronously
    /// (B-P6-R1-01 / B-P6-R1-03 / B-P6-R1-04).
    /// - Never deletes a competing file on exclusive-creation failure.
    /// - Removes only the owned file (verified by `(dev, ino)`) if Preview launch fails or is cancelled.
    /// - Retains successfully handed-off PDFs across Momiji exit so Preview can finish printing;
    ///   expired files older than `STALE_PRINT_MAX_AGE` (24h) are safely swept on subsequent prints.
    pub(super) fn print_markdown_action(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if cfg!(windows) {
            self.notice = Some(
                self.t(
                    "Windows 版は印刷にまだ対応していません。PDF に書き出してから印刷してください",
                    "Printing is not supported on Windows yet. Export to PDF and print that file",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        let view = tab.view;
        let Ok(snapshot) = self.editor.read(cx).app.visible_snapshot(view) else {
            return;
        };
        let base_dir = self.active_doc_base_dir(cx);
        let title = tab.label.to_string();
        let app_budget = self.markdown_cfg.app_image_budget.clone();
        let Some(guard) = self.begin_export_job("Print", cx) else {
            return;
        };
        let cancel = guard.cancel_flag();
        let japanese = self.language == crate::settings::Language::Japanese;

        self.notice = Some(
            self.t("印刷用 PDF を生成しています…", "Generating print PDF…")
                .into(),
        );
        cx.notify();

        cx.spawn(async move |this, cx| {
            let (outcome, mut guard) = cx
                .background_executor()
                .spawn(async move {
                    if guard.is_cancelled() {
                        return (Err(None), guard);
                    }
                    let parsed = parse_markdown_with_control(
                        &snapshot,
                        MarkdownLimits::for_export(),
                        Some(&cancel),
                    );
                    if parsed.cancelled || guard.is_cancelled() {
                        return (Err(None), guard);
                    }
                    let budget = ImageBudgetLimits::default();
                    let preloaded = preload_export_assets_bg(
                        &parsed,
                        base_dir.as_deref(),
                        budget,
                        Some(&cancel),
                    );
                    if guard.is_cancelled() {
                        return (Err(None), guard);
                    }
                    // Printing always uses Light white background for ink/paper readability (§5.2)
                    let opts = ExportOptions {
                        title,
                        theme: ExportTheme::Light,
                        doc_base_dir: base_dir,
                        preloaded_assets: preloaded,
                        image_limits: ImageSafetyLimits::default(),
                        image_budget: budget,
                        app_image_budget: Some(app_budget),
                        allow_partial_export: false,
                        cancel: Some(cancel.clone()),
                    };
                    let (pdf_bytes, report) = match export_markdown_to_pdf_checked(&parsed, &opts) {
                        Ok(res) => res,
                        Err(momiji_core::markdown_export::ExportError::Cancelled) => {
                            return (Err(None), guard);
                        }
                        Err(e) => return (Err(Some(e.to_string())), guard),
                    };
                    if guard.is_cancelled() {
                        return (Err(None), guard);
                    }
                    let spool = match prepare_secure_print_dir(&std::env::temp_dir()) {
                        Ok(s) => s,
                        Err(e) => return (Err(Some(e.to_string())), guard),
                    };
                    let _ = cleanup_stale_print_pdfs(&spool, STALE_PRINT_MAX_AGE);
                    if guard.is_cancelled() {
                        return (Err(None), guard);
                    }
                    let owned_pdf = match write_secure_print_pdf(&spool, &pdf_bytes) {
                        Ok(p) => p,
                        Err(e) => return (Err(Some(e.to_string())), guard),
                    };
                    if !guard.try_enter_finalizing() {
                        let _ = owned_pdf.remove_if_owned();
                        return (Err(None), guard);
                    }

                    let status = std::process::Command::new("/usr/bin/open")
                        .arg("-a")
                        .arg("Preview")
                        .arg(owned_pdf.path())
                        .status();
                    match status {
                        Ok(st) if st.success() => (Ok(report), guard),
                        Ok(st) => {
                            let _ = owned_pdf.remove_if_owned();
                            (
                                Err(Some(if japanese {
                                    format!(
                                        "Preview の起動要求に失敗しました (exit={:?})",
                                        st.code()
                                    )
                                } else {
                                    format!(
                                        "Failed to open Preview (exit={:?})",
                                        st.code()
                                    )
                                })),
                                guard,
                            )
                        }
                        Err(err) => {
                            let _ = owned_pdf.remove_if_owned();
                            (
                                Err(Some(if japanese {
                                    format!("Preview の起動に失敗しました: {err}")
                                } else {
                                    format!("Failed to open Preview: {err}")
                                })),
                                guard,
                            )
                        }
                    }
                })
                .await;

            guard.release();

            let _ = this.update(cx, |shell, cx| {
                match outcome {
                    Ok(report) => {
                        let summary = format_export_asset_summary(&report);
                        shell.notice = Some(
                            format!(
                                "{} ({} pages){summary}",
                                shell.t(
                                    "印刷用 PDF を Preview へ送信しました（Preview 上で印刷してください）",
                                    "Sent print PDF to Preview (print from Preview)"
                                ),
                                report.pdf_pages
                            )
                            .into(),
                        );
                    }
                    Err(Some(msg)) => {
                        shell.notice = Some(
                            format!(
                                "{}: {msg}",
                                shell.t("印刷準備に失敗しました", "Print preparation failed")
                            )
                            .into(),
                        );
                    }
                    Err(None) => {
                        shell.notice = Some(
                            shell
                                .t("印刷処理を中止しました", "Print job cancelled")
                                .into(),
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    // -----------------------------------------------------------------------
    // GPUI Native Preview Pane Render
    // -----------------------------------------------------------------------

    fn markdown_preview_key(&self, window: &Window) -> PreviewKey {
        let tab = self.tabs.get(self.active);
        let md = tab.map(|t| &t.markdown);
        PreviewKey {
            view: tab.map(|t| t.view),
            mode: self.active_view_mode(),
            language: format!("{:?}", self.language),
            theme: (
                self.use_dark(window),
                self.use_sakura_light(window),
                format!("{:?}", self.markdown_cfg.preview_theme),
            ),
            font_size: self.markdown_cfg.preview_font_size.to_bits(),
            sync: self.markdown_cfg.sync_scroll,
            grab: self.markdown_cfg.scrollbar_grab.is_some(),
            export: format!("{:?}", self.markdown_cfg.export_jobs.phase()),
            content: md.map_or((0, None), |m| {
                (m.content_gen, m.doc.as_ref().map(|d| d.revision))
            }),
            deferred: md.is_some_and(|m| m.images_deferred),
            highlighted: md.and_then(|m| m.highlighted_block),
            selected: md.and_then(TabMarkdownState::selected_block_range),
            selecting: md.is_some_and(|m| m.selecting_drag),
            search: md.map_or((false, String::new(), Vec::new(), 0), |m| {
                (
                    m.search_open,
                    m.search_query.clone(),
                    m.search_matches.clone(),
                    m.search_index,
                )
            }),
        }
    }

    /// The preview as a cached view (see `MarkdownPreviewView`); asks it to draw again when
    /// anything it shows has changed since the last shell redraw.
    pub(super) fn markdown_preview_element(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = self.markdown_preview_key(window);
        let changed = self.md_preview_key.borrow().as_ref() != Some(&key);
        if changed {
            #[cfg(feature = "gui-test")]
            if let Ok(mut log) = PREVIEW_KEY_CHANGES.lock() {
                let entry = key.changed_fields(self.md_preview_key.borrow().as_ref());
                log.push(entry);
                let n = log.len();
                if n > 200 {
                    log.drain(..n - 200);
                }
            }
            *self.md_preview_key.borrow_mut() = Some(key);
            // Not during this draw: GPUI 0.2.2 keeps a view notified while a frame is being
            // drawn for the next frame without scheduling one (`WindowInvalidator::
            // invalidate_view`), so the preview would stay stale until some other redraw. The
            // notification is sent right after this frame instead, which draws the next one.
            let preview = self.md_preview.downgrade();
            cx.spawn(async move |_, cx| {
                let _ = preview.update(cx, |_, cx| cx.notify());
            })
            .detach();
        }
        // The scrollbar thumb is drawn here, outside the cached view: it follows the content's
        // layout (the scroll range is known only after the preview was laid out), which must
        // not make the whole preview draw again. The track (with its press handler) stays in
        // the preview; the thumb lies over it, aligned to the bottom and right of the pane
        // (the content area is the last, full-width row of the pane).
        let tab = self.tabs.get(self.active);
        let thumb = tab.and_then(|t| {
            let handle = &t.markdown.scroll_handle;
            let track = f32::from(handle.bounds().size.height);
            let metrics = preview_scroll_metrics(handle);
            metrics
                .thumb(track)
                .map(|(start, length)| (track, start, length))
        });
        let layout = tab.map_or((0, 0), |t| {
            let h = &t.markdown.scroll_handle;
            (
                f32::from(h.max_offset().height).to_bits(),
                f32::from(h.bounds().size.height).to_bits(),
            )
        });
        if self.md_preview_layout.replace(layout) != layout {
            // Draw the shell (not the preview) once more with the new scroll range.
            cx.spawn(async move |this, cx| {
                let _ = this.update(cx, |_, cx| cx.notify());
            })
            .detach();
        }
        let app_tokens =
            super::theme::ThemeTokens::new(self.use_dark(window), self.use_sakura_light(window));
        let pal = PreviewPalette::from_tokens(&preview_tokens(
            self.markdown_cfg.preview_theme,
            app_tokens,
        ));
        let thickness = super::editor::scrollbar::THICKNESS;
        div()
            .relative()
            .size_full()
            .child(
                gpui::AnyView::from(self.md_preview.clone())
                    .cached(gpui::StyleRefinement::default().size_full()),
            )
            .children(thumb.map(|(track, start, length)| {
                div()
                    .id("md-preview-scrollbar-thumb")
                    .absolute()
                    .right(px(2.0))
                    .w(px(thickness - 4.0))
                    .bottom(px((track - start - length).max(0.0)))
                    .h(px(length))
                    .rounded(px(4.0))
                    .bg(pal.muted)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|s, ev: &gpui::MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            s.preview_scrollbar_press(f32::from(ev.position.y), cx);
                        }),
                    )
            }))
            .into_any_element()
    }

    pub(super) fn render_markdown_preview_pane(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // "System" preview follows the application theme so a theme switch
        // never leaves a light preview inside a dark workspace (or vice versa).
        let app_tokens =
            super::theme::ThemeTokens::new(self.use_dark(window), self.use_sakura_light(window));
        let preview = preview_tokens(self.markdown_cfg.preview_theme, app_tokens);
        let pal = PreviewPalette::from_tokens(&preview);
        let font_size = self.markdown_cfg.preview_font_size;
        let is_preview_only = self.active_view_mode() == TabViewMode::MarkdownPreview;

        let active_tab = self.tabs.get(self.active);
        let active_view = active_tab.map(|t| t.view);
        let tab_md = active_tab.map(|t| &t.markdown);
        let doc = tab_md.and_then(|m| m.doc.clone());
        let img_cache = tab_md
            .map(|m| m.validated_images.clone())
            .unwrap_or_default();
        let highlighted_block = tab_md.and_then(|m| m.highlighted_block);
        let selected_range = tab_md.and_then(TabMarkdownState::selected_block_range);
        let search_open = tab_md.is_some_and(|m| m.search_open);
        let search_matches = tab_md.map(|m| m.search_matches.clone()).unwrap_or_default();
        let search_index = tab_md.map_or(0, |m| m.search_index);
        let scroll_handle = tab_md.map(|m| m.scroll_handle.clone()).unwrap_or_default();

        // Compact preview utility bar (wraps cleanly on narrow splits)
        let bar = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_y_1()
            .px_3()
            .py_1()
            .bg(pal.surface)
            .border_b_1()
            .border_color(pal.border)
            .text_size(px(11.0))
            .text_color(pal.muted)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.text)
                            .child(self.t("Markdown プレビュー", "Markdown Preview")),
                    )
                    .when(is_preview_only, |d| {
                        d.child(
                            div()
                                .id("md-return-edit")
                                .px_2()
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(pal.highlight_bg)
                                .text_color(pal.accent)
                                .cursor_pointer()
                                .on_click(cx.listener(|s, _, w, cx| {
                                    s.set_tab_view_mode(TabViewMode::MarkdownEdit, w, cx)
                                }))
                                .child(self.t("編集に戻る", "Back to Edit")),
                        )
                    })
                    .child(
                        div()
                            .id("md-toggle-sync")
                            .px(px(6.0))
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .on_click(cx.listener(|s, _, _, cx| s.toggle_markdown_sync(cx)))
                            .child(if self.markdown_cfg.sync_scroll {
                                self.t("同期:ON", "Sync:ON")
                            } else {
                                self.t("同期:OFF", "Sync:OFF")
                            }),
                    )
                    .child(
                        div()
                            .id("md-open-find")
                            .px(px(6.0))
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .on_click(cx.listener(|s, _, w, cx| s.open_preview_search(w, cx)))
                            .child(self.t("検索", "Find")),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .id("md-font-dec")
                            .px(px(5.0))
                            .cursor_pointer()
                            .on_click(cx.listener(|s, _, _, cx| {
                                s.adjust_markdown_preview_font_size(-1.0, cx)
                            }))
                            .child("A-"),
                    )
                    .child(
                        div()
                            .id("md-font-reset")
                            .px(px(4.0))
                            .cursor_pointer()
                            .on_click(
                                cx.listener(|s, _, _, cx| s.reset_markdown_preview_font_size(cx)),
                            )
                            .child(format!("{}pt", font_size.round() as u8)),
                    )
                    .child(
                        div()
                            .id("md-font-inc")
                            .px(px(5.0))
                            .cursor_pointer()
                            .on_click(cx.listener(|s, _, _, cx| {
                                s.adjust_markdown_preview_font_size(1.0, cx)
                            }))
                            .child("A+"),
                    )
                    .child(
                        div()
                            .id("md-theme-cycle")
                            .px(px(6.0))
                            .cursor_pointer()
                            .on_click(cx.listener(|s, _, _, cx| s.cycle_markdown_preview_theme(cx)))
                            .child(match self.markdown_cfg.preview_theme {
                                MarkdownPreviewTheme::Light => self.t("ライト", "Light"),
                                MarkdownPreviewTheme::Dark => self.t("ダーク", "Dark"),
                                MarkdownPreviewTheme::System => self.t("システム", "System"),
                            }),
                    )
                    .child(
                        div()
                            .id("md-copy-all")
                            .px(px(6.0))
                            .cursor_pointer()
                            .on_click(cx.listener(|s, _, _, cx| {
                                s.copy_markdown_preview_explicit(cx);
                            }))
                            .child(self.t("コピー", "Copy")),
                    )
                    .child(
                        div()
                            .id("md-export-html")
                            .px(px(6.0))
                            .cursor_pointer()
                            .on_click(
                                cx.listener(|s, _, w, cx| s.export_markdown_html_action(w, cx)),
                            )
                            .child("HTML"),
                    )
                    .child(
                        div()
                            .id("md-export-pdf")
                            .px(px(6.0))
                            .cursor_pointer()
                            .on_click(
                                cx.listener(|s, _, w, cx| s.export_markdown_pdf_action(w, cx)),
                            )
                            .child("PDF"),
                    )
                    .child(
                        div()
                            .id("md-print")
                            .px(px(6.0))
                            .cursor_pointer()
                            .on_click(cx.listener(|s, _, w, cx| s.print_markdown_action(w, cx)))
                            .child(self.t("印刷", "Print")),
                    )
                    .when(
                        self.markdown_cfg.export_jobs.phase() == ExportJobPhase::Running,
                        |d| {
                            d.child(
                                div()
                                    .id("md-cancel-export")
                                    .px(px(6.0))
                                    .py(px(1.0))
                                    .rounded(px(4.0))
                                    .bg(pal.warn_bg)
                                    .text_color(pal.warn_text)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|s, _, _, cx| {
                                        let _ = s.cancel_active_export_job(cx);
                                    }))
                                    .child(self.t("中止", "Cancel")),
                            )
                        },
                    )
                    .when(
                        self.markdown_cfg.export_jobs.phase() == ExportJobPhase::Cancelling,
                        |d| {
                            d.child(
                                div()
                                    .id("md-stopping-export")
                                    .px(px(6.0))
                                    .py(px(1.0))
                                    .rounded(px(4.0))
                                    .bg(pal.warn_bg)
                                    .text_color(pal.warn_text)
                                    .child(self.t("停止中…", "Stopping…")),
                            )
                        },
                    )
                    .when(
                        self.markdown_cfg.export_jobs.phase() == ExportJobPhase::Finalizing,
                        |d| {
                            d.child(
                                div()
                                    .id("md-finalizing-export")
                                    .px(px(6.0))
                                    .py(px(1.0))
                                    .rounded(px(4.0))
                                    .bg(pal.surface)
                                    .text_color(pal.muted)
                                    .child(self.t("確定中…", "Finalizing…")),
                            )
                        },
                    ),
            );

        // Optional preview search bar (IME-capable via shared PanelTextInput)
        let search_bar = search_open.then(|| {
            let count_label = if search_matches.is_empty() {
                "0 / 0".to_owned()
            } else {
                format!("{} / {}", search_index + 1, search_matches.len())
            };
            div()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .py_1()
                .bg(pal.surface)
                .border_b_1()
                .border_color(pal.border)
                .text_size(px(11.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(self.markdown_cfg.search_input.clone()),
                )
                .child(div().text_color(pal.muted).child(count_label))
                .child(
                    div()
                        .id("md-find-prev")
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(3.0))
                        .cursor_pointer()
                        .on_click(cx.listener(|s, _, _, cx| s.preview_search_step(-1, cx)))
                        .child("▲"),
                )
                .child(
                    div()
                        .id("md-find-next")
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(3.0))
                        .cursor_pointer()
                        .on_click(cx.listener(|s, _, _, cx| s.preview_search_step(1, cx)))
                        .child("▼"),
                )
                .child(
                    div()
                        .id("md-find-close")
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(3.0))
                        .cursor_pointer()
                        .on_click(cx.listener(|s, _, w, cx| s.close_preview_search(w, cx)))
                        .child("×"),
                )
        });

        // Phase 8-9-1-R1 (P891-IA-01): the content is virtualized. Only the blocks around the
        // visible part are built (`PreviewLayout::visible`); two spacers stand for the blocks
        // before and after them, with the heights measured when those blocks were drawn
        // (estimated before). The children of the scroll area are: the header (notices), the
        // top spacer, the drawn blocks (each with the 12 px gap below it), the bottom spacer.
        // After each layout the drawn heights are recorded; if they differ from what this
        // render assumed, the preview draws again with them, keeping the view on its content.
        let mut header = div().flex().flex_col().flex_shrink_0();
        let mut body: Vec<AnyElement> = Vec::new();
        let mut listener: Option<PrepaintListener> = None;
        if let (Some(doc), Some(view), Some(md)) = (doc, active_view, tab_md) {
            let doc_id = doc.revision.document_id();
            let doc_rev = doc.revision;
            for warn in &doc.warnings {
                header = header.child(
                    div()
                        .mb_3()
                        .px_3()
                        .py_2()
                        .rounded(px(6.0))
                        .bg(pal.warn_bg)
                        .text_color(pal.warn_text)
                        .text_size(px((font_size - 2.0).max(11.0)))
                        .child(self.md_message(warn)),
                );
            }
            if md.images_deferred {
                header = header.child(
                    div()
                        .id("md-images-deferred")
                        .mb_3()
                        .px_3()
                        .py_2()
                        .rounded(px(6.0))
                        .bg(pal.warn_bg)
                        .text_color(pal.warn_text)
                        .text_size(px((font_size - 2.0).max(11.0)))
                        .child(self.t(
                            "他の画像の読み込みが終わっていないため、画像の確認を待っています",
                            "Waiting for other image loads to finish before checking images",
                        )),
                );
            }
            if doc.blocks.is_empty() {
                header = header.child(
                    div()
                        .text_color(pal.muted)
                        .child(self.t("（空の文書）", "(Empty document)")),
                );
            } else {
                let content_gen = md.content_gen;
                let font_bits = font_size.to_bits();
                let range = {
                    let mut layout = md.layout.borrow_mut();
                    let scroll_y = -f32::from(scroll_handle.offset().y);
                    let max_off = f32::from(scroll_handle.max_offset().height);
                    let at_end = max_off > 0.0 && scroll_y >= max_off - 1.0;
                    let viewport = f32::from(scroll_handle.bounds().size.height);
                    let mut moved = layout.sync_keeping(
                        &doc,
                        content_gen,
                        font_size,
                        |b| estimate_block_height_px(b, font_size),
                        scroll_y,
                        at_end,
                    );
                    if let Some(y) = layout.apply_pending(moved.unwrap_or(scroll_y), at_end) {
                        moved = Some(y);
                    }
                    let y = match moved {
                        Some(y) => {
                            // Past the end: the layout clamps it to the end of the content.
                            let set = if y.is_finite() { y } else { 1.0e7 };
                            scroll_handle.set_offset(point(scroll_handle.offset().x, px(-set)));
                            set
                        }
                        None => scroll_y,
                    };
                    let range = layout.visible(y, viewport);
                    layout.set_drawn(&range);
                    range
                };
                let (top, bottom) = md.layout.borrow().spacers(&range);
                body.push(div().flex_shrink_0().h(px(top)).into_any_element());
                for block_idx in range.clone() {
                    let block = &doc.blocks[block_idx];
                    let is_selected =
                        selected_range.is_some_and(|(lo, hi)| block_idx >= lo && block_idx <= hi);
                    let is_search_hit = search_matches.contains(&block_idx);
                    let is_hi = highlighted_block == Some(block_idx);
                    body.push(
                        div()
                            .flex_shrink_0()
                            .pb_3()
                            .child(self.render_markdown_block(
                                block,
                                block_idx,
                                view,
                                doc_id,
                                doc_rev,
                                is_selected,
                                is_search_hit,
                                is_hi,
                                pal,
                                preview,
                                font_size,
                                &img_cache,
                                cx,
                            ))
                            .into_any_element(),
                    );
                }
                body.push(div().flex_shrink_0().h(px(bottom)).into_any_element());
                let layout = md.layout.clone();
                let weak_preview = self.md_preview.downgrade();
                let start = range.start;
                let count = range.len();
                let handle = scroll_handle.clone();
                listener = Some(Box::new(move |_, _window, cx| {
                    // A div that tracks a scroll handle keeps its children's bounds in the
                    // handle (GPUI 0.2.2 `Div::prepaint`), not in the listener's argument.
                    let bounds: Vec<gpui::Bounds<gpui::Pixels>> = (0..handle.children_count())
                        .filter_map(|i| handle.bounds_for_item(i))
                        .collect();
                    if bounds.len() != count + 3 {
                        return;
                    }
                    let measurement = Measurement {
                        content_gen,
                        font_bits,
                        width: f32::from(bounds[1].size.width),
                        start,
                        heights: bounds[2..2 + count]
                            .iter()
                            .map(|b| f32::from(b.size.height))
                            .collect(),
                        header: f32::from(bounds[0].size.height),
                    };
                    #[cfg(feature = "gui-test")]
                    note_drawn_blocks(start, count);
                    if layout.borrow_mut().record(measurement) {
                        // Not during this draw (see `markdown_preview_element`).
                        let weak = weak_preview.clone();
                        cx.spawn(async move |cx| {
                            let _ = weak.update(cx, |_, cx| cx.notify());
                        })
                        .detach();
                    }
                }));
            }
        } else {
            header = header.child(
                div()
                    .text_color(pal.muted)
                    .child(self.t("Markdown を解析中…", "Parsing Markdown…")),
            );
            // A preview whose parse result was released (a hidden tab, see
            // `update_hidden_previews`) keeps its scroll range while it is parsed again, so
            // the scroll position is not clamped away before the result arrives.
            if let Some(md) = tab_md {
                let l = md.layout.borrow();
                if l.len() > 0 {
                    body.push(
                        div()
                            .flex_shrink_0()
                            .h(px(l.blocks_height()))
                            .into_any_element(),
                    );
                }
            }
        }
        let base = match listener {
            Some(l) => div().on_children_prepainted(l),
            None => div(),
        };
        let content = base
            .id("markdown-preview-scroll")
            .track_scroll(&scroll_handle)
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .bg(pal.bg)
            .text_color(pal.text)
            .text_size(px(font_size))
            .line_height(px(font_size * 1.65))
            .p_5()
            .flex()
            .flex_col()
            .on_scroll_wheel(cx.listener(|s, _ev: &ScrollWheelEvent, _, cx| {
                s.sync_editor_from_preview_scroll(cx);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|s, _: &MouseUpEvent, _, _| {
                    if let Some(tab) = s.tabs.get_mut(s.active) {
                        tab.markdown.selecting_drag = false;
                    }
                }),
            )
            .child(header)
            .children(body);

        // Phase 8-9-1 D4: a vertical scrollbar track beside the content (no scroll state of its
        // own; the thumb is drawn over it by `markdown_preview_element`). A press never moves
        // the keyboard focus.
        let scrollbar = div()
            .id("md-preview-scrollbar")
            .relative()
            .flex_shrink_0()
            .w(px(super::editor::scrollbar::THICKNESS))
            .h_full()
            .bg(pal.surface)
            .border_l_1()
            .border_color(pal.border)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|s, ev: &gpui::MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    s.preview_scrollbar_press(f32::from(ev.position.y), cx);
                }),
            );

        div()
            .track_focus(&self.markdown_cfg.preview_focus)
            .flex()
            .flex_col()
            .size_full()
            .min_w_0()
            .min_h_0()
            .bg(pal.bg)
            .on_key_down(cx.listener(|s, ev: &gpui::KeyDownEvent, w, cx| {
                // Only when the preview itself has the focus (not its search field).
                if s.markdown_cfg.preview_focus.is_focused(w)
                    && s.preview_scroll_key(ev.keystroke.key.as_str(), &ev.keystroke.modifiers, cx)
                {
                    cx.stop_propagation();
                }
            }))
            .child(bar)
            .children(search_bar)
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .child(content)
                    .child(scrollbar),
            )
            .into_any_element()
    }

    /// Phase 8-9-1 D4: a press on the preview scrollbar at window `y`: on the thumb it starts a
    /// drag, on the track before / after it it scrolls one page.
    pub(super) fn preview_scrollbar_press(&mut self, y: f32, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        let handle = tab.markdown.scroll_handle.clone();
        let bounds = handle.bounds();
        let track = f32::from(bounds.size.height);
        let metrics = preview_scroll_metrics(&handle);
        match metrics.hit(track, y - f32::from(bounds.origin.y)) {
            Some(super::editor::scrollbar::Hit::Thumb { grab }) => {
                self.markdown_cfg.scrollbar_grab = Some(grab);
            }
            Some(super::editor::scrollbar::Hit::Before) => {
                self.scroll_preview_to(metrics.offset - metrics.visible * 0.9, cx);
            }
            Some(super::editor::scrollbar::Hit::After) => {
                self.scroll_preview_to(metrics.offset + metrics.visible * 0.9, cx);
            }
            None => {}
        }
        cx.notify();
    }

    /// Phase 8-9-1 D4: the pointer moved to window `y` while the thumb is dragged.
    pub(super) fn preview_scrollbar_drag(&mut self, y: f32, cx: &mut Context<Self>) {
        let Some(grab) = self.markdown_cfg.scrollbar_grab else {
            return;
        };
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        let handle = tab.markdown.scroll_handle.clone();
        let bounds = handle.bounds();
        let track = f32::from(bounds.size.height);
        let metrics = preview_scroll_metrics(&handle);
        let start = y - f32::from(bounds.origin.y) - grab;
        self.scroll_preview_to(metrics.offset_for_thumb_start(track, start), cx);
    }

    /// Phase 8-9-1 D4: keyboard scrolling of the focused preview. Returns whether `key` was
    /// handled.
    pub(super) fn preview_scroll_key(
        &mut self,
        key: &str,
        modifiers: &gpui::Modifiers,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(tab) = self.tabs.get(self.active) else {
            return false;
        };
        let metrics = preview_scroll_metrics(&tab.markdown.scroll_handle);
        let line = f64::from(self.markdown_cfg.preview_font_size * 1.65 * 2.0);
        let page = (metrics.visible * 0.9).max(line);
        let plain = !modifiers.control && !modifiers.alt && !modifiers.shift;
        // Windows: Ctrl+Home/End is the document edge, as in the editor.
        let edge = cfg!(windows) && modifiers.control && !modifiers.alt && !modifiers.shift;
        let target = match key {
            "up" if plain && !modifiers.platform => metrics.offset - line,
            "down" if plain && !modifiers.platform => metrics.offset + line,
            "pageup" if plain => metrics.offset - page,
            "pagedown" if plain => metrics.offset + page,
            "space" if !modifiers.control && !modifiers.alt && !modifiers.platform => {
                if modifiers.shift {
                    metrics.offset - page
                } else {
                    metrics.offset + page
                }
            }
            "home" if plain || edge => 0.0,
            "end" if plain || edge => metrics.max_offset,
            "up" if plain && modifiers.platform => 0.0,
            "down" if plain && modifiers.platform => metrics.max_offset,
            _ => return false,
        };
        self.scroll_preview_to(target, cx);
        true
    }

    /// Phase 8-9-1 D4: scrolls the active preview to `offset` pixels from the top (clamped) and
    /// lets the editor follow, as a wheel scroll does.
    pub(super) fn scroll_preview_to(&mut self, offset: f64, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        let handle = tab.markdown.scroll_handle.clone();
        let metrics = preview_scroll_metrics(&handle);
        let y = offset.clamp(0.0, metrics.max_offset) as f32;
        let x = handle.offset().x;
        handle.set_offset(point(x, px(-y)));
        self.notify_markdown_preview(cx);
        self.sync_editor_from_preview_scroll(cx);
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    fn render_markdown_block(
        &self,
        block: &MarkdownBlock,
        block_idx: usize,
        view: ViewId,
        doc_id: DocumentId,
        doc_rev: Revision,
        selected: bool,
        search_hit: bool,
        highlighted: bool,
        pal: PreviewPalette,
        tokens: super::theme::ThemeTokens,
        font_size: f32,
        img_cache: &HashMap<String, CachedImageStatus>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let wrapper_id = SharedString::from(format!("md-blk-{}", block.id));
        let anchor_target = PreviewAnchorTarget {
            view,
            doc_id,
            revision: doc_rev,
            block_idx,
        };
        let mut wrap = div()
            .id(wrapper_id)
            .w_full()
            .rounded(px(4.0))
            .px_1()
            .when(selected, |d| d.bg(pal.select_bg))
            .when(!selected && search_hit, |d| d.bg(pal.search_bg))
            .when(!selected && !search_hit && highlighted, |d| {
                d.bg(pal.highlight_bg)
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |s, ev: &MouseDownEvent, w, cx| {
                    s.markdown_cfg.preview_focus.focus(w);
                    if let Some(tab) = s.tabs.get_mut(s.active) {
                        if ev.modifiers.shift && tab.markdown.select_anchor_block.is_some() {
                            tab.markdown.select_head_block = Some(block_idx);
                        } else {
                            tab.markdown.select_anchor_block = Some(block_idx);
                            tab.markdown.select_head_block = Some(block_idx);
                            tab.markdown.selecting_drag = true;
                        }
                    }
                    s.jump_editor_to_markdown_block(anchor_target, w, cx);
                }),
            )
            .on_mouse_move(cx.listener(move |s, _: &MouseMoveEvent, _, cx| {
                if let Some(tab) = s.tabs.get_mut(s.active)
                    && tab.markdown.selecting_drag
                    && tab.markdown.select_head_block != Some(block_idx)
                {
                    tab.markdown.select_head_block = Some(block_idx);
                    cx.notify();
                }
            }));

        match &block.kind {
            MarkdownBlockKind::Heading { level, inlines, .. } => {
                let scale = match level {
                    1 => 1.75,
                    2 => 1.45,
                    3 => 1.25,
                    4 => 1.12,
                    _ => 1.0,
                };
                let hs = (font_size * scale).round();
                let mut h = div()
                    .text_size(px(hs))
                    .line_height(px(hs * 1.32))
                    .font_weight(FontWeight::BOLD)
                    .pt_2()
                    .pb_1()
                    .child(self.render_inlines(
                        inlines,
                        view,
                        doc_id,
                        doc_rev,
                        pal,
                        font_size * scale,
                        img_cache,
                        cx,
                    ));
                if *level <= 2 {
                    h = h.border_b_1().border_color(pal.border);
                }
                wrap = wrap.child(h);
            }
            MarkdownBlockKind::Paragraph { inlines } => {
                wrap = wrap.child(self.render_inlines(
                    inlines, view, doc_id, doc_rev, pal, font_size, img_cache, cx,
                ));
            }
            MarkdownBlockKind::BlockQuote { blocks } => {
                let mut q = div()
                    .pl_3()
                    .py_1()
                    .border_l_4()
                    .border_color(pal.quote_bar)
                    .text_color(pal.muted)
                    .flex()
                    .flex_col()
                    .gap_2();
                for sub in blocks {
                    q = q.child(self.render_markdown_block(
                        sub, block_idx, view, doc_id, doc_rev, false, false, false, pal, tokens,
                        font_size, img_cache, cx,
                    ));
                }
                wrap = wrap.child(q);
            }
            MarkdownBlockKind::List {
                ordered,
                start,
                items,
            } => {
                let mut list_el = div().pl_4().flex().flex_col().gap_1();
                for (i, item) in items.iter().enumerate() {
                    let marker_el: AnyElement = if let Some(checked) = item.task {
                        let cb_target = item.task_source_range.clone().map(|r| CheckboxTarget {
                            view,
                            doc_id,
                            revision: doc_rev,
                            task_range: r,
                            expected_checked: checked,
                        });
                        let cb_id = SharedString::from(format!("md-cb-{}-{}", block.id, i));
                        div()
                            .id(cb_id)
                            .px(px(4.0))
                            .rounded(px(3.0))
                            .border_1()
                            .border_color(pal.border)
                            .bg(pal.surface)
                            .text_color(pal.accent)
                            .cursor_pointer()
                            .on_click(cx.listener(move |s, _, _, cx| {
                                cx.stop_propagation();
                                if let Some(t) = cb_target.clone() {
                                    let _ = s.handle_markdown_checkbox_click(t, cx);
                                }
                            }))
                            .child(if checked { "☑" } else { "☐" })
                            .into_any_element()
                    } else if *ordered {
                        div()
                            .text_color(pal.muted)
                            .child(format!("{}.", start + i as u64))
                            .into_any_element()
                    } else {
                        div().text_color(pal.muted).child("•").into_any_element()
                    };

                    let mut body = div().flex_1().min_w_0().flex().flex_col().gap_1();
                    if !item.inlines.is_empty() {
                        body = body.child(self.render_inlines(
                            &item.inlines,
                            view,
                            doc_id,
                            doc_rev,
                            pal,
                            font_size,
                            img_cache,
                            cx,
                        ));
                    }
                    for sub in &item.sub_blocks {
                        body = body.child(self.render_markdown_block(
                            sub, block_idx, view, doc_id, doc_rev, false, false, false, pal,
                            tokens, font_size, img_cache, cx,
                        ));
                    }
                    list_el = list_el.child(
                        div()
                            .flex()
                            .items_start()
                            .gap_2()
                            .child(marker_el)
                            .child(body),
                    );
                }
                wrap = wrap.child(list_el);
            }
            MarkdownBlockKind::CodeBlock {
                language,
                code,
                highlighted_lines,
                truncated,
                mermaid,
            } => {
                if let Some(m) = mermaid {
                    match m {
                        MermaidResult::Rendered(diag) => {
                            wrap = wrap.child(self.render_mermaid_diagram(diag, pal, font_size));
                            return wrap.into_any_element();
                        }
                        MermaidResult::Fallback { reason } => {
                            let fb = div()
                                .p_3()
                                .rounded(px(6.0))
                                .bg(pal.warn_bg)
                                .border_1()
                                .border_color(pal.border)
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(pal.warn_text)
                                        .child(format!("Mermaid フォールバック: {reason}")),
                                )
                                .child(
                                    div()
                                        .p_2()
                                        .rounded(px(4.0))
                                        .bg(pal.code_bg)
                                        .text_size(px((font_size - 1.5).max(11.0)))
                                        .child(code.clone()),
                                );
                            wrap = wrap.child(fb);
                            return wrap.into_any_element();
                        }
                    }
                }

                let code_copy = code.clone();
                let copy_id = SharedString::from(format!("md-code-copy-{}", block.id));
                let header = div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px_2()
                    .py_1()
                    .border_b_1()
                    .border_color(pal.border)
                    .text_size(px(11.0))
                    .text_color(pal.muted)
                    .child(language.clone().unwrap_or_else(|| "code".to_owned()))
                    .child(
                        div()
                            .id(copy_id)
                            .px(px(6.0))
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .bg(pal.surface)
                            .cursor_pointer()
                            .on_click(cx.listener(move |s, _, _, cx| {
                                cx.stop_propagation();
                                crate::native::clipboard::write(
                                    cx,
                                    ClipboardItem::new_string(code_copy.clone()),
                                );
                                s.notice =
                                    Some(s.t("コードをコピーしました", "Copied code block").into());
                                cx.notify();
                            }))
                            .child(self.t("コピー", "Copy")),
                    );

                let code_fs = (font_size - 1.5).max(11.0);
                let mut code_body = div()
                    .p_3()
                    .text_size(px(code_fs))
                    .line_height(px(code_fs * 1.45))
                    .flex()
                    .flex_col();

                if highlighted_lines.is_empty() {
                    for line in code.lines() {
                        code_body = code_body.child(div().child(if line.is_empty() {
                            " ".to_owned()
                        } else {
                            line.to_owned()
                        }));
                    }
                } else {
                    for (li, line) in code.lines().enumerate() {
                        if let Some(spans) = highlighted_lines.get(li)
                            && !spans.is_empty()
                        {
                            let mut row = div().flex().flex_wrap();
                            let mut cursor = 0usize;
                            for sp in spans {
                                if sp.range.start > cursor && sp.range.start <= line.len() {
                                    row = row.child(line[cursor..sp.range.start].to_owned());
                                }
                                if sp.range.end <= line.len() && sp.range.start < sp.range.end {
                                    row = row.child(
                                        div()
                                            .text_color(token_color(sp.kind, &tokens))
                                            .child(line[sp.range.start..sp.range.end].to_owned()),
                                    );
                                    cursor = sp.range.end;
                                }
                            }
                            if cursor < line.len() {
                                row = row.child(line[cursor..].to_owned());
                            }
                            code_body = code_body.child(row);
                        } else {
                            code_body = code_body.child(div().child(if line.is_empty() {
                                " ".to_owned()
                            } else {
                                line.to_owned()
                            }));
                        }
                    }
                }
                if *truncated {
                    code_body =
                        code_body.child(div().text_color(pal.warn_text).text_size(px(11.0)).child(
                            self.t(
                                "（長大なコードブロックのため表示を省略しました）",
                                "(Code block display truncated for safety)",
                            ),
                        ));
                }

                wrap = wrap.child(
                    div()
                        .rounded(px(6.0))
                        .bg(pal.code_bg)
                        .border_1()
                        .border_color(pal.border)
                        .overflow_hidden()
                        .child(header)
                        .child(code_body),
                );
            }
            MarkdownBlockKind::Table {
                alignments,
                headers,
                rows,
                truncated,
            } => {
                let mut tbl = div()
                    .w_full()
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(pal.border)
                    .overflow_hidden()
                    .flex()
                    .flex_col();

                let mut head_row = div()
                    .flex()
                    .w_full()
                    .bg(pal.surface)
                    .border_b_1()
                    .border_color(pal.border)
                    .font_weight(FontWeight::SEMIBOLD);
                for (ci, cell) in headers.iter().enumerate() {
                    let align = alignments.get(ci).copied().unwrap_or(TableAlignment::None);
                    let mut c = div()
                        .flex_1()
                        .min_w_0()
                        .px_2()
                        .py_1()
                        .border_r_1()
                        .border_color(pal.border)
                        .child(self.render_inlines(
                            cell, view, doc_id, doc_rev, pal, font_size, img_cache, cx,
                        ));
                    if align == TableAlignment::Right {
                        c = c.flex().justify_end();
                    } else if align == TableAlignment::Center {
                        c = c.flex().justify_center();
                    }
                    head_row = head_row.child(c);
                }
                tbl = tbl.child(head_row);

                for row in rows {
                    let mut r_el = div().flex().w_full().border_b_1().border_color(pal.border);
                    for (ci, cell) in row.iter().enumerate() {
                        let align = alignments.get(ci).copied().unwrap_or(TableAlignment::None);
                        let mut c = div()
                            .flex_1()
                            .min_w_0()
                            .px_2()
                            .py_1()
                            .border_r_1()
                            .border_color(pal.border)
                            .child(self.render_inlines(
                                cell, view, doc_id, doc_rev, pal, font_size, img_cache, cx,
                            ));
                        if align == TableAlignment::Right {
                            c = c.flex().justify_end();
                        } else if align == TableAlignment::Center {
                            c = c.flex().justify_center();
                        }
                        r_el = r_el.child(c);
                    }
                    tbl = tbl.child(r_el);
                }
                if *truncated {
                    tbl = tbl.child(
                        div()
                            .px_2()
                            .py_1()
                            .text_size(px(11.0))
                            .text_color(pal.warn_text)
                            .child(self.t(
                                "（表の行数が上限に達したため以降を省略しました）",
                                "(Table rows truncated at safety limit)",
                            )),
                    );
                }
                wrap = wrap.child(tbl);
            }
            MarkdownBlockKind::ThematicBreak => {
                wrap = wrap.child(div().w_full().h(px(1.0)).my_2().bg(pal.border));
            }
            MarkdownBlockKind::RawHtmlEscaped { raw } => {
                wrap = wrap.child(
                    div()
                        .p_2()
                        .rounded(px(4.0))
                        .bg(pal.surface)
                        .border_1()
                        .border_color(pal.border)
                        .text_size(px((font_size - 2.0).max(11.0)))
                        .text_color(pal.muted)
                        .child(format!("[HTML 原文（実行無効）]\n{raw}")),
                );
            }
            MarkdownBlockKind::FootnoteDefinition { label, blocks } => {
                let mut fn_el = div()
                    .pt_2()
                    .border_t_1()
                    .border_color(pal.border)
                    .text_size(px((font_size - 1.5).max(11.0)))
                    .text_color(pal.muted)
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(format!("[^{label}]")),
                    );
                for sub in blocks {
                    fn_el = fn_el.child(self.render_markdown_block(
                        sub,
                        block_idx,
                        view,
                        doc_id,
                        doc_rev,
                        false,
                        false,
                        false,
                        pal,
                        tokens,
                        (font_size - 1.5).max(11.0),
                        img_cache,
                        cx,
                    ));
                }
                wrap = wrap.child(fn_el);
            }
        }

        wrap.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_inlines(
        &self,
        inlines: &[InlineSpan],
        view: ViewId,
        doc_id: DocumentId,
        doc_rev: Revision,
        pal: PreviewPalette,
        font_size: f32,
        img_cache: &HashMap<String, CachedImageStatus>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut container = div().flex().flex_wrap().items_baseline().gap_x(px(2.0));
        for (idx, span) in inlines.iter().enumerate() {
            container = container.child(self.render_inline_span(
                span, idx, view, doc_id, doc_rev, pal, font_size, img_cache, cx,
            ));
        }
        container.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_inline_span(
        &self,
        span: &InlineSpan,
        idx: usize,
        view: ViewId,
        doc_id: DocumentId,
        doc_rev: Revision,
        pal: PreviewPalette,
        font_size: f32,
        img_cache: &HashMap<String, CachedImageStatus>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match span {
            InlineSpan::Text(t) => div().child(t.clone()).into_any_element(),
            InlineSpan::Strong(children) => div()
                .font_weight(FontWeight::BOLD)
                .child(self.render_inlines(
                    children, view, doc_id, doc_rev, pal, font_size, img_cache, cx,
                ))
                .into_any_element(),
            InlineSpan::Emphasis(children) => div()
                .italic()
                .child(self.render_inlines(
                    children, view, doc_id, doc_rev, pal, font_size, img_cache, cx,
                ))
                .into_any_element(),
            InlineSpan::Strikethrough(children) => div()
                .line_through()
                .text_color(pal.muted)
                .child(self.render_inlines(
                    children, view, doc_id, doc_rev, pal, font_size, img_cache, cx,
                ))
                .into_any_element(),
            InlineSpan::Code(code) => div()
                .px(px(4.0))
                .rounded(px(4.0))
                .bg(pal.code_bg)
                .text_size(px((font_size - 1.0).max(11.0)))
                .child(code.clone())
                .into_any_element(),
            InlineSpan::Link {
                target, children, ..
            } => {
                let mut label = String::new();
                collect_inlines_plain_text(children, &mut label);
                let target_clone = target.clone();
                let is_unsafe = matches!(target, LinkTarget::RejectedUnsafe { .. });
                let link_id = SharedString::from(format!("md-lnk-{idx}-{}", label.len()));
                div()
                    .id(link_id)
                    .underline()
                    .cursor_pointer()
                    .text_color(if is_unsafe { pal.warn_text } else { pal.accent })
                    .on_click(cx.listener(move |s, _, w, cx| {
                        cx.stop_propagation();
                        s.handle_markdown_link_click(
                            target_clone.clone(),
                            view,
                            doc_id,
                            doc_rev,
                            w,
                            cx,
                        );
                    }))
                    .child(if label.is_empty() {
                        "(link)".to_owned()
                    } else {
                        label
                    })
                    .into_any_element()
            }
            InlineSpan::Image { source, alt, .. } => match source {
                // Zero sync file I/O & zero TOCTOU re-open during render: draw directly from
                // the background-validated in-memory `Arc<gpui::Image>` (B-P6-R1-02).
                ImageSource::LocalRelative(rel) => match img_cache.get(rel) {
                    Some(CachedImageStatus::Ready { image, .. }) => div()
                        .my_1()
                        .rounded(px(4.0))
                        .border_1()
                        .border_color(pal.border)
                        .overflow_hidden()
                        .child(img(image.clone()).max_w(px(640.0)).max_h(px(420.0)))
                        .into_any_element(),
                    Some(CachedImageStatus::Rejected(reason)) => div()
                        .px_2()
                        .py_1()
                        .rounded(px(4.0))
                        .bg(pal.surface)
                        .border_1()
                        .border_color(pal.border)
                        .text_size(px(12.0))
                        .text_color(pal.muted)
                        .child(format!("[{}]", self.md_message(reason)))
                        .into_any_element(),
                    None => div()
                        .px_2()
                        .py_1()
                        .rounded(px(4.0))
                        .bg(pal.surface)
                        .text_size(px(12.0))
                        .text_color(pal.muted)
                        .child(format!(
                            "[{}: {} ({})]",
                            self.t("画像検証中", "Checking image"),
                            if alt.is_empty() { "image" } else { alt },
                            rel
                        ))
                        .into_any_element(),
                },
                ImageSource::RemoteBlocked { url } => div()
                    .px_2()
                    .py_1()
                    .rounded(px(4.0))
                    .bg(pal.warn_bg)
                    .text_size(px(12.0))
                    .text_color(pal.warn_text)
                    .child(format!(
                        "[{}: {} ({})]",
                        self.t(
                            "外部画像ブロック（無断取得禁止）",
                            "Remote image blocked (never fetched)"
                        ),
                        if alt.is_empty() { "remote" } else { alt },
                        url
                    ))
                    .into_any_element(),
                ImageSource::RejectedUnsafe { reason, .. } => div()
                    .px_2()
                    .py_1()
                    .rounded(px(4.0))
                    .bg(pal.warn_bg)
                    .text_size(px(12.0))
                    .text_color(pal.warn_text)
                    .child(format!(
                        "[{}: {}]",
                        self.t("不正画像を拒否", "Image refused"),
                        self.md_message(reason)
                    ))
                    .into_any_element(),
            },
            InlineSpan::FootnoteReference(label) => div()
                .text_size(px((font_size - 3.0).max(10.0)))
                .text_color(pal.accent)
                .child(format!("[^{label}]"))
                .into_any_element(),
            InlineSpan::SoftBreak => div().child(" ").into_any_element(),
            InlineSpan::HardBreak => div().w_full().h(px(0.0)).into_any_element(),
            InlineSpan::InlineHtmlEscaped(raw) => div()
                .px(px(3.0))
                .rounded(px(3.0))
                .bg(pal.surface)
                .text_color(pal.muted)
                .text_size(px((font_size - 1.5).max(11.0)))
                .child(raw.clone())
                .into_any_element(),
        }
    }

    fn render_mermaid_diagram(
        &self,
        diag: &MermaidDiagram,
        pal: PreviewPalette,
        font_size: f32,
    ) -> AnyElement {
        let mut board = div()
            .relative()
            .w(px(diag.width))
            .h(px(diag.height))
            .rounded(px(6.0))
            .bg(pal.diagram_bg)
            .border_1()
            .border_color(pal.border);

        for &(x, y1, y2) in &diag.lifelines {
            board = board.child(
                div()
                    .absolute()
                    .left(px(x))
                    .top(px(y1))
                    .w(px(1.5))
                    .h(px((y2 - y1).max(1.0)))
                    .bg(pal.border),
            );
        }

        for edge in &diag.edges {
            let x1 = edge.from_x;
            let y1 = edge.from_y;
            let x2 = edge.to_x;
            let y2 = edge.to_y;
            let mid_y = (y1 + y2) * 0.5;

            let v1_top = y1.min(mid_y);
            let v1_h = (mid_y - y1).abs().max(1.5);
            board = board.child(
                div()
                    .absolute()
                    .left(px(x1))
                    .top(px(v1_top))
                    .w(px(1.5))
                    .h(px(v1_h))
                    .bg(pal.diagram_stroke),
            );
            let h_left = x1.min(x2);
            let h_w = (x2 - x1).abs().max(1.5);
            board = board.child(
                div()
                    .absolute()
                    .left(px(h_left))
                    .top(px(mid_y))
                    .w(px(h_w))
                    .h(px(1.5))
                    .bg(pal.diagram_stroke),
            );
            let v2_top = mid_y.min(y2);
            let v2_h = (y2 - mid_y).abs().max(1.5);
            board = board.child(
                div()
                    .absolute()
                    .left(px(x2))
                    .top(px(v2_top))
                    .w(px(1.5))
                    .h(px(v2_h))
                    .bg(pal.diagram_stroke),
            );
            if edge.arrow {
                board = board.child(
                    div()
                        .absolute()
                        .left(px(x2 - 4.0))
                        .top(px(y2 - 5.0))
                        .text_size(px(9.0))
                        .text_color(pal.diagram_stroke)
                        .child("▼"),
                );
            }
            if let Some(lbl) = &edge.label {
                board = board.child(
                    div()
                        .absolute()
                        .left(px((x1 + x2) * 0.5 - 24.0))
                        .top(px(mid_y - 10.0))
                        .px(px(4.0))
                        .rounded(px(3.0))
                        .bg(pal.diagram_bg)
                        .text_size(px(10.0))
                        .text_color(pal.muted)
                        .child(lbl.clone()),
                );
            }
        }

        for node in &diag.nodes {
            let radius = match node.shape {
                MermaidNodeShape::Rounded | MermaidNodeShape::Stadium => 10.0,
                MermaidNodeShape::Circle | MermaidNodeShape::StateTerminal => node.h * 0.5,
                MermaidNodeShape::Diamond => 2.0,
                _ => 4.0,
            };
            board = board.child(
                div()
                    .absolute()
                    .left(px(node.x))
                    .top(px(node.y))
                    .w(px(node.w))
                    .h(px(node.h))
                    .rounded(px(radius))
                    .bg(pal.diagram_node_bg)
                    .border_1()
                    .border_color(pal.diagram_stroke)
                    .flex()
                    .items_center()
                    .justify_center()
                    .px_2()
                    .text_size(px((font_size - 2.0).max(11.0)))
                    .text_color(pal.text)
                    .child(node.label.clone()),
            );
        }

        div()
            .id("md-mermaid-scroll")
            .w_full()
            .overflow_x_scroll()
            .py_1()
            .child(board)
            .into_any_element()
    }
}

fn format_export_asset_summary(report: &momiji_core::markdown_export::ExportReport) -> String {
    let mut notes = Vec::new();
    if report.embedded_images > 0 {
        notes.push(format!("実画像 {} 件", report.embedded_images));
    }
    if !report.missing_assets.is_empty() {
        notes.push(format!("欠落 {} 件", report.missing_assets.len()));
    }
    if !report.rejected_assets.is_empty() {
        notes.push(format!("拒否 {} 件", report.rejected_assets.len()));
    }
    if !report.unsupported_assets.is_empty() {
        notes.push(format!("未対応 {} 件", report.unsupported_assets.len()));
    }
    if report.blocked_remote_images > 0 {
        notes.push(format!("外部ブロック {} 件", report.blocked_remote_images));
    }
    if notes.is_empty() {
        String::new()
    } else {
        format!("（{}）", notes.join("・"))
    }
}

impl Shell {
    /// Phase 8-9-1-R1 (P891-IA-02): the view a file opened into a new tab starts in, decided
    /// in one place for every way of opening a file (open dialog, command line, Finder, Dock,
    /// recent files, drag and drop, Markdown links, Grep results, file tree). In order:
    /// 1. a tab with a mode of its own (large-file view, comparison) keeps it;
    /// 2. a tab whose view was already chosen (by the user, or restored from the session)
    ///    keeps it (a file already open is shown in its tab and never gets here);
    /// 3. a Markdown file starts in `markdown.initial_mode`;
    /// 4. anything else stays in the plain text view.
    ///
    /// Applies only to the tab of `view` while it is the shown tab (a result arriving after
    /// the user switched tabs never changes another tab).
    pub(super) fn apply_initial_view_mode(
        &mut self,
        view: ViewId,
        path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        if tab.view != view
            || tab.large_file.is_some()
            || tab.lazy_large_file.is_some()
            || tab.diff_tab.is_some()
            || tab.folder_compare_tab.is_some()
            || tab.markdown.mode_explicitly_set
            || tab.outline.view_mode != TabViewMode::Text
        {
            return;
        }
        let mode = initial_view_mode_for_file(Some(path), self.markdown_cfg.initial_mode);
        if mode != TabViewMode::Text {
            self.apply_tab_view_mode(mode, window, cx);
        }
    }
}

/// Resolves initial tab view mode when opening a file, respecting `.md`/`.markdown` preference
/// while never overriding an already-explicit tab mode (§5).
pub(super) fn initial_view_mode_for_file(
    path: Option<&Path>,
    initial_md_mode: MarkdownInitialMode,
) -> TabViewMode {
    let is_md = path
        .and_then(Path::extension)
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("md") || e.eq_ignore_ascii_case("markdown"));
    if !is_md {
        return TabViewMode::Text;
    }
    match initial_md_mode {
        MarkdownInitialMode::Text => TabViewMode::Text,
        MarkdownInitialMode::Edit => TabViewMode::MarkdownEdit,
        MarkdownInitialMode::Split => TabViewMode::MarkdownSplit,
        MarkdownInitialMode::Preview => TabViewMode::MarkdownPreview,
    }
}

#[allow(dead_code)]
pub(super) fn preview_block_for_line(doc: &MarkdownDocument, line: LineIndex) -> Option<usize> {
    doc.block_index_for_line(line.0)
}
