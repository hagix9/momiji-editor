// SPDX-License-Identifier: Apache-2.0
//! Phase 8-9-1-R1 GUI harness (`--p8-9-1-r1-verify <state>`, gui-test builds only).
//!
//! F: the initial view of a Markdown file on every way of opening it (P891-IA-02).
//! V: the virtualized preview (P891-IA-01): only the blocks around the view are built; the
//!    scroll target, the end and the top are reachable; heights measured later keep the view
//!    on its content (scroll, search, heading jump, both sync directions, width, split ratio,
//!    font size, images, tab switch); the document is untouched.
//! H: hidden previews release their parse results beyond the kept ones (P891-IA-04).
//! I: an image re-check started before a Save As to another folder is not applied (IA-07).
//! M: memory (RSS) by stage and typing in the split view (gui-test build).
//!
//! Every check prints `P8_9_1_R1_<id>=PASS|FAIL`; the state file ends with
//! `P8_9_1_R1_STATUS=PASS|FAIL` (the battery requires PASS and a zero exit).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gpui::{AsyncWindowContext, Context, Keystroke, WeakEntity, px, size};
use momiji_core::BytePos;
use momiji_core::markdown::LinkTarget;

use super::Shell;
use super::a6_harness::wait_for;
use super::markdown_jobs;
use super::markdown_panel::{CachedImageStatus, KEPT_HIDDEN_PREVIEWS, PREVIEW_DRAWN};
use super::markdown_virtual::MAX_DRAWN_BLOCKS;
use super::outline_panel::TabViewMode as M;
use super::p8_8_7_harness::{caret, focus_editor, new_doc, pause, reset_tabs, select, text};
use crate::settings::{Language, MarkdownInitialMode};

struct Report {
    lines: Vec<String>,
    pass: bool,
    state_path: PathBuf,
}

impl Report {
    fn check(&mut self, id: &str, ok: bool, detail: String) {
        self.pass &= ok;
        self.lines.push(format!(
            "P8_9_1_R1_{id}={} {detail}",
            if ok { "PASS" } else { "FAIL" }
        ));
        let partial = self.state_path.with_file_name("fixture.partial");
        let _ = std::fs::write(partial, self.lines.join("\n"));
    }

    fn measure(&mut self, id: &str, value: String) {
        self.lines.push(format!("P8_9_1_R1_MEASURE_{id}={value}"));
    }
}

fn hash(t: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    t.hash(&mut h);
    h.finish()
}

/// What the virtualization must never change about the document.
fn doc_state(s: &Shell, cx: &Context<Shell>, with_selection: bool) -> String {
    let ed = s.editor.read(cx);
    let st = ed.app.view_state(ed.view).ok();
    format!(
        "{:x}|{:?}|{}|{}|{}|{:?}|{:?}|{:?}",
        hash(&text(s, cx)),
        st.as_ref().map(|st| st.revision),
        st.as_ref().is_some_and(|st| st.dirty),
        st.as_ref().map_or(0, |st| st.undo_depth),
        st.as_ref().map_or(0, |st| st.redo_depth),
        st.map(|st| st.selections).filter(|_| with_selection),
        ed.app.document_path(ed.view).ok().flatten(),
        ed.app.file_info(ed.view).ok().map(|fi| (
            fi.encoding,
            fi.has_bom,
            fi.original_line_endings
        )),
    )
}

use super::test_os::rss_mib;

/// The view of the active preview: (blocks, drawn start, drawn count, scroll y, max scroll,
/// viewport height, block at the top of the view, its distance into that block).
#[derive(Clone, Debug, Default)]
struct View {
    blocks: usize,
    start: usize,
    drawn: usize,
    y: f32,
    max: f32,
    viewport: f32,
    top: Option<usize>,
    /// Diagnostics (printed with the check details).
    #[allow(dead_code)]
    into: f32,
    /// The layout's header height and the top of the block at the top (for diagnostics).
    #[allow(dead_code)]
    header: f32,
    #[allow(dead_code)]
    top_y: f32,
    /// The block whose top is nearest the top of the view, and the distance to it (a view a
    /// fraction of a pixel above a block's top shows that block at the top).
    near: Option<usize>,
    near_d: f32,
    /// Self-review N-5: how far the blocks GPUI laid out are from where the layout says they
    /// are (the largest difference over the drawn blocks, relative to the first drawn one and
    /// to the top spacer), and where the first drawn block is on screen relative to the
    /// viewport against the layout's value (diagnostic).
    gui_gap: f32,
    screen_gap: f32,
}

fn view(s: &Shell) -> View {
    let Some(tab) = s.tabs.get(s.active) else {
        return View::default();
    };
    let h = &tab.markdown.scroll_handle;
    let l = tab.markdown.layout.borrow();
    let y = -f32::from(h.offset().y);
    let (start, drawn) = l.drawn().map_or((0, 0), |d| (d.start, d.used.len()));
    let top = l.block_at(y, 1.0);
    let (near, near_d) = top
        .map(|t| {
            [t, (t + 1).min(l.len().saturating_sub(1))]
                .into_iter()
                .map(|b| (b, y - l.y_of(b)))
                .min_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
                .map_or((None, 0.0), |(b, d)| (Some(b), d))
        })
        .unwrap_or((None, 0.0));
    let (gui_gap, screen_gap) = gui_placement(h, &l, start, drawn, y);
    View {
        gui_gap,
        screen_gap,
        blocks: l.len(),
        start,
        drawn,
        y,
        max: f32::from(h.max_offset().height),
        viewport: f32::from(h.bounds().size.height),
        top,
        into: top.map_or(0.0, |b| y - l.y_of(b)),
        header: l.header(),
        top_y: top.map_or(0.0, |b| l.y_of(b)),
        near,
        near_d,
    }
}

/// The blocks are where the layout says (on screen too), within a pixel.
fn placed(v: &View) -> bool {
    v.gui_gap <= 1.0 && v.screen_gap <= 1.0
}

/// The placement GPUI gave the drawn blocks (the bounds it recorded in the scroll handle:
/// header, top spacer, blocks, bottom spacer) against the layout's positions.
fn gui_placement(
    h: &gpui::ScrollHandle,
    l: &super::markdown_virtual::PreviewLayout,
    start: usize,
    drawn: usize,
    y: f32,
) -> (f32, f32) {
    if drawn == 0 || h.children_count() != drawn + 3 {
        return (f32::INFINITY, f32::INFINITY);
    }
    let top = |i: usize| {
        h.bounds_for_item(i)
            .map_or(f32::NAN, |b| f32::from(b.origin.y))
    };
    let first = top(2);
    let mut gap = ((first - top(1)) - (l.y_of(start) - l.y_of(0))).abs();
    for k in 1..drawn {
        let d = ((top(2 + k) - first) - (l.y_of(start + k) - l.y_of(start))).abs();
        gap = gap.max(d);
    }
    // GPUI records the children's bounds before the scroll offset; on screen a child is at
    // its recorded top plus the offset (`-y`).
    let screen = ((first - y - f32::from(h.bounds().origin.y)) - (l.y_of(start) - y)).abs();
    (if gap.is_nan() { f32::INFINITY } else { gap }, screen)
}

fn mode(s: &Shell) -> M {
    s.active_view_mode()
}

/// Lets the preview draw until its measured heights stop changing.
async fn frames(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) {
    for _ in 0..8 {
        let _ = weak.update_in(cx, |s, _, cx| {
            s.notify_markdown_preview(cx);
            cx.notify();
        });
        pause(cx, 60).await;
    }
}

/// The active preview shows the editor's revision and no parse is running.
async fn settle(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) -> bool {
    let ok = wait_for(weak, cx, |s, _, cx| {
        let ed = s.editor.read(cx);
        let rev = ed.app.visible_snapshot(ed.view).ok()?.revision();
        let doc = s.tabs.get(s.active)?.markdown.doc.as_ref()?;
        (doc.revision == rev && markdown_jobs::live().0 == 0).then_some(())
    })
    .await
    .is_some();
    frames(weak, cx).await;
    ok
}

async fn switch(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext, m: M) {
    let _ = weak.update_in(cx, |s, w, cx| s.set_tab_view_mode(m, w, cx));
    pause(cx, 120).await;
}

/// Scrolls the active preview so block `b` is at the top of the view.
async fn scroll_to_block(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext, b: usize) {
    let _ = weak.update_in(cx, |s, _, cx| {
        let font = s.markdown_cfg.preview_font_size;
        let tab = &s.tabs[s.active];
        if let Some(doc) = tab.markdown.doc.clone() {
            // Self-review N-6: the same layout sync the product uses (production estimates).
            let y = super::markdown_panel::preview_block_y(&tab.markdown, &doc, b, font);
            s.scroll_preview_to(f64::from(y), cx);
        }
    });
    frames(weak, cx).await;
}

/// About 3,800 blocks of every kind (headings, long wrapped paragraphs with Japanese,
/// full-width, combining characters and emoji, lists with tasks and nesting, quotes, code,
/// tables, links, rules) in about 600 KiB; each group has unique markers.
fn virt_doc(groups: usize) -> String {
    let mut t = String::with_capacity(groups * 700);
    for k in 0..groups {
        t.push_str(&format!(
            "## 区分 {k:04} 見出し\n\n本文の段落 検索目印{k:04} です。日本語の長い行が折り返されることを確かめる文章を続けます。全角ＡＢＣ１２３、結合文字 e\u{301} が\u{3099}、絵文字 🍁👨‍👩‍👧 を含みます。Long English words follow to wrap: lorem ipsum dolor sit amet consectetur.\n\n- 項目 {k}a\n- [ ] 課題 {k}\n  1. 入れ子 {k}\n     - さらに入れ子\n\n> 引用 {k} の文章\n\n```rust\nfn f{k}() -> u32 {{ {k} }}\n```\n\n| 列A | 列B |\n|---|---|\n| {k} | 値 |\n\n[リンク](#区分-{k:04}-見出し)\n\n---\n\n"
        ));
    }
    t
}

fn write(path: &Path, text: &str) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, text);
}

/// Waits until a tab holds `path` and is the shown tab; returns its view mode. If the tab
/// opened but another tab is shown, returns the tab's mode marked by `NotShown`.
async fn opened(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext, path: &Path) -> Option<M> {
    let path = path.to_path_buf();
    let found = wait_for(weak, cx, |s, _, cx| {
        let ed = s.editor.read(cx);
        let idx = s.tabs.iter().position(|t| {
            ed.app.document_path(t.view).ok().flatten().as_deref() == Some(path.as_path())
        })?;
        (idx == s.active).then_some(())
    })
    .await;
    pause(cx, 150).await;
    if found.is_none() {
        let p2 = path.clone();
        let state = weak
            .update_in(cx, |s, _, cx| {
                let ed = s.editor.read(cx);
                let idx = s.tabs.iter().position(|t| {
                    ed.app.document_path(t.view).ok().flatten().as_deref() == Some(p2.as_path())
                });
                (
                    idx,
                    s.active,
                    idx.map(|i| s.tabs[i].outline.view_mode),
                    s.tabs.len(),
                )
            })
            .ok();
        eprintln!(
            "P8_9_1_R1_DIAG opened {}: (tab, active, mode, tabs)={state:?}",
            path.display()
        );
        return None;
    }
    weak.update_in(cx, |s, _, _| mode(s)).ok()
}

/// A PNG of `w` x `h` grey pixels (uncompressed deflate blocks).
fn png(w: u32, h: u32) -> Vec<u8> {
    fn crc(data: &[u8]) -> u32 {
        let mut c = 0xFFFF_FFFFu32;
        for &b in data {
            c ^= u32::from(b);
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
        }
        !c
    }
    fn chunk(out: &mut Vec<u8>, kind: &[u8], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let mut body = kind.to_vec();
        body.extend_from_slice(data);
        out.extend_from_slice(&body);
        out.extend_from_slice(&crc(&body).to_be_bytes());
    }
    let mut raw = Vec::new();
    for _ in 0..h {
        raw.push(0u8);
        raw.extend(std::iter::repeat_n(0x80u8, w as usize));
    }
    let mut z = vec![0x78, 0x01];
    for (i, part) in raw.chunks(65_535).enumerate() {
        let last = (i + 1) * 65_535 >= raw.len();
        z.push(u8::from(last));
        let n = part.len() as u16;
        z.extend_from_slice(&n.to_le_bytes());
        z.extend_from_slice(&(!n).to_le_bytes());
        z.extend_from_slice(part);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &x in &raw {
        a = (a + u32::from(x)) % 65_521;
        b = (b + a) % 65_521;
    }
    z.extend_from_slice(&((b << 16) | a).to_be_bytes());
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 0, 0, 0, 0]);
    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &z);
    chunk(&mut out, b"IEND", &[]);
    out
}

pub(super) fn run(state_path: PathBuf, window: &mut gpui::Window, cx: &mut Context<Shell>) {
    cx.spawn_in(window, async move |weak, cx| {
        let root = state_path
            .parent()
            .expect("validated fixture path")
            .join("p891r1");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::create_dir_all(&root);
        let mut r = Report {
            lines: Vec::new(),
            pass: true,
            state_path: state_path.clone(),
        };
        let _ = weak.update_in(cx, |s, w, cx| {
            s.language = Language::Japanese;
            s.markdown_cfg.sync_scroll = true;
            s.apply_style(w, cx);
        });
        if let Ok(mut d) = PREVIEW_DRAWN.lock() {
            *d = (0, 0, 0);
        }

        // ============================================================ F: initial view
        // F1: `markdown.initial_mode = split` on every way of opening a file: open dialog,
        //     the common open (command line, Dock, recent files, drag and drop, file tree,
        //     diff panel), Finder, Grep (with a line), a Markdown link; a .txt stays text.
        {
            let dir = root.join("f1");
            let names = ["dialog.md", "common.md", "finder.md", "grep.md", "link.md", "plain.txt"];
            for n in names {
                write(&dir.join(n), &format!("# {n}\n\n本文\n\n[次](link.md)\n"));
            }
            let _ = weak.update_in(cx, |s, _, _| s.markdown_cfg.initial_mode = MarkdownInitialMode::Split);
            let mut seen = Vec::new();
            let p = dir.join("dialog.md");
            let _ = weak.update_in(cx, |s, w, cx| s.open_dialog_chosen_path(p.clone(), w, cx));
            seen.push(("dialog", opened(&weak, cx, &dir.join("dialog.md")).await));
            let p = dir.join("common.md");
            let _ = weak.update_in(cx, |s, w, cx| s.open_path_dedup(p.clone(), w, cx));
            seen.push(("common", opened(&weak, cx, &dir.join("common.md")).await));
            let url = url::Url::from_file_path(dir.join("finder.md")).map(|u| u.to_string()).unwrap_or_default();
            super::tab_ops::queue_open_urls(vec![url]);
            let _ = weak.update_in(cx, |s, w, cx| s.drain_pending_open_paths(w, cx));
            seen.push(("finder", opened(&weak, cx, &dir.join("finder.md")).await));
            let p = dir.join("grep.md");
            let _ = weak.update_in(cx, |s, w, cx| s.open_path_dedup_at(p.clone(), momiji_core::LineIndex(2), None, w, cx));
            seen.push(("grep", opened(&weak, cx, &dir.join("grep.md")).await));
            // A local link from the open Markdown file (grep.md links to link.md).
            let _ = settle(&weak, cx).await;
            let _ = weak.update_in(cx, |s, w, cx| {
                let tab = &s.tabs[s.active];
                let (view, rev) = (tab.view, tab.markdown.doc.as_ref().map(|d| d.revision));
                if let Some(rev) = rev {
                    s.handle_markdown_link_click_for_test(LinkTarget::LocalDocument("link.md".into()), view, rev, w, cx);
                }
            });
            seen.push(("link", opened(&weak, cx, &dir.join("link.md")).await));
            let p = dir.join("plain.txt");
            let _ = weak.update_in(cx, |s, w, cx| s.open_path_dedup(p.clone(), w, cx));
            let txt = opened(&weak, cx, &dir.join("plain.txt")).await;
            let all_split = seen.iter().all(|(_, m)| *m == Some(M::MarkdownSplit));
            r.check(
                "F1_INITIAL_MODE_ON_EVERY_OPEN_PATH",
                all_split && txt == Some(M::Text),
                format!("{seen:?} txt={txt:?}"),
            );

            // F2: a file already open keeps the view the user chose.
            let p = dir.join("common.md");
            let _ = weak.update_in(cx, |s, w, cx| s.open_path_dedup(p.clone(), w, cx));
            let _ = opened(&weak, cx, &dir.join("common.md")).await;
            switch(&weak, cx, M::MarkdownEdit).await;
            let _ = weak.update_in(cx, |s, w, cx| s.open_path_dedup(dir.join("plain.txt"), w, cx));
            let _ = opened(&weak, cx, &dir.join("plain.txt")).await;
            let p = dir.join("common.md");
            let _ = weak.update_in(cx, |s, w, cx| s.open_path_dedup(p.clone(), w, cx));
            let again = opened(&weak, cx, &dir.join("common.md")).await;
            let labels = weak
                .update_in(cx, |s, _, _| s.tabs.iter().map(|t| t.label.to_string()).collect::<Vec<_>>())
                .unwrap_or_default();
            r.check(
                "F2_REOPENED_TAB_KEEPS_USER_MODE",
                again == Some(M::MarkdownEdit)
                    && labels.iter().filter(|l| l.as_str() == "common.md").count() == 1
                    && labels.len() == 7,
                format!("mode={again:?} tabs={labels:?}"),
            );

            // F3: a view restored from the session (set before the decision runs) and a tab
            //     that is not the shown one are never changed.
            let (restored, other) = weak
                .update_in(cx, |s, w, cx| {
                    let idx = s.active;
                    let path = dir.join("common.md");
                    s.tabs[idx].outline.view_mode = M::MarkdownPreview;
                    s.tabs[idx].markdown.mode_explicitly_set = false;
                    let v = s.tabs[idx].view;
                    s.apply_initial_view_mode(v, &path, w, cx);
                    let restored = s.tabs[idx].outline.view_mode;
                    s.tabs[idx].outline.view_mode = M::Text;
                    let other_view = s.tabs.iter().find(|t| t.view != v).map(|t| t.view);
                    if let Some(ov) = other_view {
                        s.apply_initial_view_mode(ov, &path, w, cx);
                    }
                    let other = s.tabs[idx].outline.view_mode;
                    s.tabs[idx].outline.view_mode = M::MarkdownEdit;
                    (restored, other)
                })
                .unwrap_or((M::Text, M::Outline));
            r.check(
                "F3_RESTORED_AND_OTHER_TAB_NOT_OVERWRITTEN",
                restored == M::MarkdownPreview && other == M::Text,
                format!("restored={restored:?} not_shown_tab={other:?}"),
            );
            reset_tabs(&weak, cx).await;

            // F4: preview-only from Grep: the preview shows the target line's block.
            let big = dir.join("big.md");
            write(&big, &virt_doc(300));
            let line = virt_doc(300)[..virt_doc(300).find("区分 0200 見出し").unwrap_or(0)].matches('\n').count();
            let _ = weak.update_in(cx, |s, _, _| s.markdown_cfg.initial_mode = MarkdownInitialMode::Preview);
            let _ = weak.update_in(cx, |s, w, cx| s.open_path_dedup_at(big.clone(), momiji_core::LineIndex(line), None, w, cx));
            let m = opened(&weak, cx, &big).await;
            let _ = settle(&weak, cx).await;
            let (top, want) = weak
                .update_in(cx, |s, _, _| {
                    let t = &s.tabs[s.active].markdown;
                    let want = t.doc.as_ref().and_then(|d| d.headings.iter().find(|h| h.title.contains("0200")).map(|h| h.block_index));
                    (view(s).top, want)
                })
                .unwrap_or((None, None));
            r.check(
                "F4_GREP_PREVIEW_ONLY_SHOWS_LINE",
                m == Some(M::MarkdownPreview) && want.is_some() && top.zip(want).is_some_and(|(a, b)| a.abs_diff(b) <= 1),
                format!("mode={m:?} top_block={top:?} target_block={want:?} line={line}"),
            );
            let _ = weak.update_in(cx, |s, _, _| s.markdown_cfg.initial_mode = MarkdownInitialMode::Edit);
            reset_tabs(&weak, cx).await;
        }

        // ============================================================ V: virtualization
        let doc_text = virt_doc(480);
        let _ = new_doc(&weak, cx, &doc_text).await;
        switch(&weak, cx, M::MarkdownSplit).await;
        let parsed = settle(&weak, cx).await;
        let before = weak.update_in(cx, |s, _, cx| doc_state(s, cx, false)).unwrap_or_default();
        // The selection after the heading jump (V6 moves the caret to the heading by design).
        let before_sel: String;
        // V1: a few thousand blocks; only those around the view are built.
        {
            let v = weak.update_in(cx, |s, _, _| view(s)).unwrap_or_default();
            let last = PREVIEW_DRAWN.lock().map(|d| *d).unwrap_or_default();
            r.check(
                "V1_ONLY_VISIBLE_BLOCKS_BUILT",
                parsed && v.blocks >= 3000 && v.drawn > 0 && v.drawn <= 200 && last.1 == v.drawn,
                format!("blocks={} drawn={} laid_out={} viewport={:.0}", v.blocks, v.drawn, last.1, v.viewport),
            );
        }
        // V2: the middle: the block scrolled to is drawn and stays at the top once measured.
        {
            scroll_to_block(&weak, cx, 2000).await;
            let v = weak.update_in(cx, |s, _, _| view(s)).unwrap_or_default();
            r.check(
                "V2_SCROLL_TARGET_DRAWN_AND_KEPT",
                v.near == Some(2000) && v.near_d.abs() <= 1.0 && v.start <= 2000 && 2000 < v.start + v.drawn && placed(&v),
                format!("{v:?}"),
            );
        }
        // V3 / V4: the end and the top are reachable with the keys.
        {
            let _ = weak.update_in(cx, |s, w, cx| {
                s.markdown_cfg.preview_focus.focus(w);
                let m = gpui::Modifiers::default();
                s.preview_scroll_key("end", &m, cx);
            });
            frames(&weak, cx).await;
            let _ = weak.update_in(cx, |s, _, cx| {
                s.preview_scroll_key("end", &gpui::Modifiers::default(), cx);
            });
            frames(&weak, cx).await;
            let end = weak.update_in(cx, |s, _, _| view(s)).unwrap_or_default();
            let _ = weak.update_in(cx, |s, _, cx| {
                s.preview_scroll_key("home", &gpui::Modifiers::default(), cx);
            });
            frames(&weak, cx).await;
            let home = weak.update_in(cx, |s, _, _| view(s)).unwrap_or_default();
            r.check(
                "V3_END_REACHABLE",
                end.max > 0.0 && (end.y - end.max).abs() <= 1.0 && end.start + end.drawn == end.blocks && placed(&end),
                format!("{end:?}"),
            );
            r.check("V4_TOP_REACHABLE", home.y.abs() <= 0.5 && home.start == 0, format!("{home:?}"));
        }
        // V5: preview search: a match far below is drawn and shown at the top.
        {
            let _ = weak.update_in(cx, |s, _, cx| s.update_preview_search_query("検索目印0470".into(), cx));
            frames(&weak, cx).await;
            let (v, hit) = weak
                .update_in(cx, |s, _, _| (view(s), s.tabs[s.active].markdown.search_matches.first().copied()))
                .unwrap_or_default();
            r.check(
                "V5_OFFSCREEN_SEARCH_RESULT_SHOWN",
                hit.is_some() && v.near == hit && v.near_d.abs() <= 1.0 && hit.is_some_and(|h| h > 3000) && placed(&v),
                format!("hit={hit:?} {v:?}"),
            );
            let _ = weak.update_in(cx, |s, w, cx| s.close_preview_search(w, cx));
        }
        // V6: a heading link far away.
        {
            let (target, slug) = weak
                .update_in(cx, |s, _, _| {
                    let d = s.tabs[s.active].markdown.doc.clone();
                    d.and_then(|d| d.headings.iter().find(|h| h.title.contains("0300")).map(|h| (h.block_index, h.slug.clone())))
                })
                .ok()
                .flatten()
                .unwrap_or((0, String::new()));
            scroll_to_block(&weak, cx, 5).await;
            let _ = weak.update_in(cx, |s, w, cx| {
                let tab = &s.tabs[s.active];
                let (view, rev) = (tab.view, tab.markdown.doc.as_ref().map(|d| d.revision));
                if let Some(rev) = rev {
                    s.handle_markdown_link_click_for_test(LinkTarget::DocumentAnchor(slug.clone()), view, rev, w, cx);
                }
            });
            frames(&weak, cx).await;
            let v = weak.update_in(cx, |s, _, _| view(s)).unwrap_or_default();
            before_sel = weak.update_in(cx, |s, _, cx| doc_state(s, cx, true)).unwrap_or_default();
            r.check(
                "V6_HEADING_JUMP_SHOWN",
                target > 0 && v.near == Some(target) && v.near_d.abs() <= 1.0 && placed(&v),
                format!("target={target} {v:?}"),
            );
        }
        // V7 / V8: both sync directions.
        {
            let (block, start) = weak
                .update_in(cx, |s, _, _| {
                    let d = s.tabs[s.active].markdown.doc.clone().expect("doc");
                    let b = d.headings.iter().find(|h| h.title.contains("0420")).map_or(0, |h| h.block_index);
                    (b, d.blocks[b].source_range.start)
                })
                .unwrap_or((0, 0));
            pause(cx, 250).await; // past the preview-origin cooldown
            let _ = weak.update_in(cx, |s, _, cx| {
                let v = s.tabs[s.active].view;
                s.editor.update(cx, |ed, cx| {
                    let _ = ed.app.set_viewport(v, BytePos(start));
                    cx.notify();
                });
                s.sync_preview_from_editor(cx);
            });
            frames(&weak, cx).await;
            let v7 = weak.update_in(cx, |s, _, _| view(s)).unwrap_or_default();
            r.check(
                "V7_EDITOR_TO_PREVIEW_SYNC",
                v7.top.is_some_and(|t| t.abs_diff(block) <= 1),
                format!("block={block} {v7:?}"),
            );
            pause(cx, 250).await;
            scroll_to_block(&weak, cx, 1200).await;
            let _ = weak.update_in(cx, |s, _, cx| s.sync_editor_from_preview_scroll(cx));
            pause(cx, 100).await;
            let (vp, want) = weak
                .update_in(cx, |s, _, cx| {
                    let v = s.tabs[s.active].view;
                    let d = s.tabs[s.active].markdown.doc.clone().expect("doc");
                    let st = s.editor.read(cx).app.view_state(v).ok().map(|st| st.viewport.0);
                    (st, d.blocks[1200].source_range.start)
                })
                .unwrap_or((None, 0));
            r.check(
                "V8_PREVIEW_TO_EDITOR_SYNC",
                vp == Some(want),
                format!("editor_viewport={vp:?} block_1200_start={want}"),
            );
        }
        // V9: another width (window size and split ratio) and another font size keep the
        //     view on its block.
        {
            // Without the two-way sync (with it, the preview follows the editor's re-wrapped
            // top line, which V7 checks): the layout alone keeps the view on its block.
            let _ = weak.update_in(cx, |s, _, _| s.markdown_cfg.sync_scroll = false);
            scroll_to_block(&weak, cx, 2500).await;
            let a = weak.update_in(cx, |s, _, _| view(s)).unwrap_or_default();
            let original = weak.update_in(cx, |_, w, _| w.viewport_size()).ok();
            let wider = original.map_or(size(px(1100.), px(760.)), |o| size(o.width + px(240.), o.height + px(80.)));
            let _ = cx.update(|w, _| w.resize(wider));
            frames(&weak, cx).await;
            let b = weak.update_in(cx, |s, _, _| view(s)).unwrap_or_default();
            let _ = weak.update_in(cx, |s, _, cx| {
                s.set_markdown_split_ratio(0.3, false);
                cx.notify();
            });
            frames(&weak, cx).await;
            let c = weak.update_in(cx, |s, _, _| view(s)).unwrap_or_default();
            let _ = weak.update_in(cx, |s, _, cx| s.adjust_markdown_preview_font_size(3.0, cx));
            frames(&weak, cx).await;
            let d = weak.update_in(cx, |s, _, _| view(s)).unwrap_or_default();
            let _ = weak.update_in(cx, |s, _, cx| {
                s.reset_markdown_preview_font_size(cx);
                s.set_markdown_split_ratio(0.5, false);
            });
            if let Some(sz) = original {
                let _ = cx.update(|w, _| w.resize(sz));
            }
            frames(&weak, cx).await;
            let _ = weak.update_in(cx, |s, _, _| s.markdown_cfg.sync_scroll = true);
            let kept = [&a, &b, &c, &d].iter().all(|v| v.near == Some(2500) && v.near_d.abs() <= 1.0 && placed(v));
            r.check(
                "V9_WIDTH_RATIO_FONT_KEEP_POSITION",
                kept,
                format!("sync=off before={a:?} window={b:?} ratio={c:?} font={d:?}"),
            );
        }
        // V10: switching tabs keeps each preview where it was.
        {
            scroll_to_block(&weak, cx, 3100).await;
            let a = weak.update_in(cx, |s, _, _| view(s)).unwrap_or_default();
            let first = weak.update_in(cx, |s, _, _| s.active).unwrap_or(0);
            let _ = new_doc(&weak, cx, "# other\n\n本文\n").await;
            switch(&weak, cx, M::MarkdownSplit).await;
            let _ = settle(&weak, cx).await;
            let _ = weak.update_in(cx, |s, w, cx| s.activate_tab(first, w, cx));
            let _ = settle(&weak, cx).await;
            let b = weak.update_in(cx, |s, _, _| view(s)).unwrap_or_default();
            r.check(
                "V10_TAB_SWITCH_KEEPS_POSITION",
                a.near == Some(3100) && b.near == Some(3100) && b.near_d.abs() <= 1.0 && placed(&b),
                format!("before={a:?} after={b:?}"),
            );
        }
        // V11: a selection across blocks not drawn copies all of them.
        {
            let copied = weak
                .update_in(cx, |s, _, _| {
                    let md = &mut s.tabs[s.active].markdown;
                    md.select_anchor_block = Some(8);
                    md.select_head_block = Some(3500);
                    let t = md.selected_plain_text().unwrap_or_default();
                    md.clear_selection();
                    t
                })
                .unwrap_or_default();
            r.check(
                "V11_SELECTION_OVER_UNDRAWN_BLOCKS",
                copied.contains("検索目印0001") && copied.contains("検索目印0437"),
                format!("copied_bytes={}", copied.len()),
            );
        }
        // V12: the document is untouched by all of the above.
        {
            let after = weak.update_in(cx, |s, _, cx| doc_state(s, cx, false)).unwrap_or_default();
            let after_sel = weak.update_in(cx, |s, _, cx| doc_state(s, cx, true)).unwrap_or_default();
            let ok = before == after && before_sel == after_sel && !before.is_empty();
            let detail = if ok { String::new() } else { format!("before={before} after={after} sel_before={before_sel} sel_after={after_sel}") };
            r.check("V12_DOCUMENT_UNCHANGED", ok, detail);
        }
        // V13: typing in the split view: key to frame (gui-test build, foreground contract).
        {
            let _ = weak.update_in(cx, |s, w, cx| {
                s.set_tab_view_mode(M::MarkdownSplit, w, cx);
            });
            focus_editor(&weak, cx).await;
            let mid = doc_text.len() / 2;
            let mid = doc_text[mid..].find("\n\n").map_or(mid, |i| mid + i);
            let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![caret(mid)]));
            let mut ms = Vec::new();
            for c in "virtualized".chars() {
                ms.push(frame_ms(&weak, cx, c).await);
            }
            let p95 = p95(&ms);
            r.measure("V13_SPLIT_KEY_FRAME_MS", format!("{ms:.1?}"));
            r.check("V13_SPLIT_TYPING_FRAME_P95_WITHIN_50MS", p95 <= 50.0, format!("p95={p95:.1} n={}", ms.len()));
            for _ in 0.."virtualized".len() {
                let _ = weak.update_in(cx, |s, _, cx| {
                    s.editor.update(cx, |ed, cx| {
                        let _ = ed.dispatch_command(crate::CommandId::Undo, crate::CommandArgs::None, cx);
                    });
                });
            }
        }
        // V14: images: a tall image above the view, checked after the view was placed, keeps
        //      the view on its block; its height is measured.
        {
            let dir = root.join("v14");
            write(&dir.join("doc.md"), "");
            let _ = std::fs::write(dir.join("tall.png"), png(8, 400));
            let mut t = String::from("# 画像\n\n![高い](tall.png)\n\n");
            t.push_str(&virt_doc(20));
            write(&dir.join("doc.md"), &t);
            let p = dir.join("doc.md");
            let _ = weak.update_in(cx, |s, w, cx| s.open_path_in_new_tab(p.clone(), None, None, w, cx));
            let _ = opened(&weak, cx, &dir.join("doc.md")).await;
            switch(&weak, cx, M::MarkdownSplit).await;
            let _ = settle(&weak, cx).await;
            let ready = wait_for(&weak, cx, |s, _, _| {
                matches!(s.tabs[s.active].markdown.validated_images.get("tall.png"), Some(CachedImageStatus::Ready { .. })).then_some(())
            })
            .await
            .is_some();
            frames(&weak, cx).await;
            let img_h = weak.update_in(cx, |s, _, _| s.tabs[s.active].markdown.layout.borrow().height(1)).unwrap_or(0.0);
            scroll_to_block(&weak, cx, 12).await;
            let a = weak.update_in(cx, |s, _, _| view(s)).unwrap_or_default();
            // A new parse result (one more character at the end) checks the image again.
            focus_editor(&weak, cx).await;
            let _ = weak.update_in(cx, |s, _, cx| {
                let end = text(s, cx).len();
                select(s, cx, vec![caret(end)]);
            });
            let _ = cx.update(|w, app| {
                w.dispatch_keystroke(Keystroke { key: "x".into(), key_char: Some("x".into()), modifiers: gpui::Modifiers::default() }, app)
            });
            let _ = settle(&weak, cx).await;
            frames(&weak, cx).await;
            let b = weak.update_in(cx, |s, _, _| view(s)).unwrap_or_default();
            r.check(
                "V14_IMAGE_HEIGHT_CHANGE_KEEPS_POSITION",
                ready && a.near == Some(12) && b.near == Some(12) && b.near_d.abs() <= 1.0 && img_h >= 100.0 && placed(&b),
                format!("image_ready={ready} image_block_height={img_h:.0} before={a:?} after={b:?}"),
            );
            let _ = weak.update_in(cx, |s, _, cx| {
                s.editor.update(cx, |ed, cx| {
                    let _ = ed.dispatch_command(crate::CommandId::Undo, crate::CommandArgs::None, cx);
                });
            });
        }
        // V15: a huge single block (a table of 500 rows, a 120 KiB code block) is one drawn
        //      block; the rest stays virtualized.
        {
            let mut t = String::from("# 大きなブロック\n\n| a | b | c |\n|---|---|---|\n");
            for i in 0..500 {
                t.push_str(&format!("| {i} | 値{i} | 日本語{i} |\n"));
            }
            t.push_str("\n```text\n");
            while t.len() < 140 * 1024 {
                t.push_str("0123456789 code line 日本語 🍁\n");
            }
            t.push_str("```\n\n");
            t.push_str(&virt_doc(200));
            let rss0 = rss_mib();
            let _ = new_doc(&weak, cx, &t).await;
            switch(&weak, cx, M::MarkdownSplit).await;
            let ok = settle(&weak, cx).await;
            let v = weak.update_in(cx, |s, _, _| view(s)).unwrap_or_default();
            let rss1 = rss_mib();
            scroll_to_block(&weak, cx, 300).await;
            let w = weak.update_in(cx, |s, _, _| view(s)).unwrap_or_default();
            r.check(
                "V15_HUGE_SINGLE_BLOCK",
                ok && v.drawn <= 10 && w.near == Some(300) && w.drawn <= 200,
                format!("top={v:?} later={w:?} rss_mib={rss0:.0}->{rss1:.0}"),
            );
        }
        reset_tabs(&weak, cx).await;

        // ============================================================ H: hidden previews
        // H1: five Markdown tabs in the split view; at most `KEPT_HIDDEN_PREVIEWS` hidden ones
        //     keep a parse result; going back to a released one parses again at the same place.
        {
            let mut views = Vec::new();
            for k in 0..5 {
                let _ = new_doc(&weak, cx, &virt_doc(60 + k)).await;
                switch(&weak, cx, M::MarkdownSplit).await;
                let _ = settle(&weak, cx).await;
                views.push(weak.update_in(cx, |s, _, _| s.active).unwrap_or(0));
            }
            let _ = weak.update_in(cx, |s, w, cx| s.activate_tab(views[0], w, cx));
            let _ = settle(&weak, cx).await;
            scroll_to_block(&weak, cx, 250).await;
            let a = weak.update_in(cx, |s, _, _| view(s)).unwrap_or_default();
            let mut max_held = 0;
            for &i in &views[1..] {
                let _ = weak.update_in(cx, |s, w, cx| s.activate_tab(i, w, cx));
                let _ = settle(&weak, cx).await;
                let held = weak
                    .update_in(cx, |s, _, _| s.tabs.iter().enumerate().filter(|(j, t)| *j != s.active && t.markdown.doc.is_some()).count())
                    .unwrap_or(99);
                max_held = max_held.max(held);
            }
            let released = weak.update_in(cx, |s, _, _| s.tabs[views[0]].markdown.doc.is_none()).unwrap_or(false);
            let _ = weak.update_in(cx, |s, w, cx| s.activate_tab(views[0], w, cx));
            let reparsed = settle(&weak, cx).await;
            let b = weak.update_in(cx, |s, _, _| view(s)).unwrap_or_default();
            r.check(
                "H1_HIDDEN_PREVIEWS_BOUNDED",
                max_held <= KEPT_HIDDEN_PREVIEWS && released && reparsed && a.near == Some(250) && b.near == Some(250) && b.near_d.abs() <= 1.0 && placed(&b),
                format!("max_hidden_with_result={max_held} first_released={released} reparsed={reparsed} before={a:?} after={b:?}"),
            );
            // H2: hiding the preview of the shown tab (edit view) and closing tabs release too.
            switch(&weak, cx, M::MarkdownEdit).await;
            let rss_a = rss_mib();
            reset_tabs(&weak, cx).await;
            pause(cx, 500).await;
            let rss_b = rss_mib();
            r.measure("H2_RSS_MIB_BEFORE_AFTER_CLOSE", format!("{rss_a:.1} {rss_b:.1}"));
        }

        // ============================================================ I: image re-check
        // I1: an image check waiting for a slot is checked against the document's folder
        //     when it ends; a Save As to another folder meanwhile drops its result.
        {
            let a = root.join("i1a");
            let b = root.join("i1b");
            let _ = std::fs::create_dir_all(&b);
            write(&a.join("t.md"), "# target\n\n![t](t.png)\n");
            let _ = std::fs::write(a.join("t.png"), png(4, 4));
            // Both image slots are taken (as by two stalled reads elsewhere).
            let slots: Vec<_> = (0..markdown_jobs::MAX_IMAGE_JOBS)
                .filter_map(|_| markdown_jobs::try_image_slot())
                .collect();
            let p = a.join("t.md");
            let _ = weak.update_in(cx, |s, w, cx| s.open_path_in_new_tab(p.clone(), None, None, w, cx));
            let _ = opened(&weak, cx, &a.join("t.md")).await;
            switch(&weak, cx, M::MarkdownSplit).await;
            let deferred = wait_for(&weak, cx, |s, _, _| s.tabs[s.active].markdown.images_deferred.then_some(())).await.is_some();
            // The slots come free; the re-check takes one and stops in its read.
            crate::mount_runtime::io_stall_gates::set_md_image_hold(true, Some(a.join("t.png")));
            let held = slots.len() == markdown_jobs::MAX_IMAGE_JOBS;
            drop(slots);
            let in_read = wait_for(&weak, cx, |_, _, _| (crate::mount_runtime::io_stall_gates::md_image_entered() >= 1).then_some(())).await.is_some();
            let seq0 = weak.update_in(cx, |s, _, _| s.tabs[s.active].markdown.parse_seq).unwrap_or(0);
            let dest = b.join("t.md");
            let _ = weak.update_in(cx, |s, w, cx| {
                let ed = s.editor.read(cx);
                let v = s.tabs[s.active].view;
                let doc = ed.app.view(v).map(|e| e.document);
                let rev = ed.app.snapshot(v).map(|sn| sn.revision());
                if let (Ok(doc), Ok(rev)) = (doc, rev) {
                    s.begin_save_as_bound(v, doc, rev, dest.clone(), w, cx);
                }
            });
            let moved = wait_for(&weak, cx, |s, _, cx| {
                let v = s.tabs[s.active].view;
                (s.editor.read(cx).app.document_path(v).ok().flatten().as_deref() == Some(dest.as_path())).then_some(())
            })
            .await
            .is_some();
            let seq1 = weak.update_in(cx, |s, _, _| s.tabs[s.active].markdown.parse_seq).unwrap_or(0);
            crate::mount_runtime::io_stall_gates::release_md_image_hold();
            pause(cx, 800).await;
            let installed_from_a = weak
                .update_in(cx, |s, _, _| matches!(s.tabs[s.active].markdown.validated_images.get("t.png"), Some(CachedImageStatus::Ready { .. })))
                .unwrap_or(true);
            let live = markdown_jobs::live();
            r.check(
                "I1_IMAGE_RECHECK_AFTER_SAVE_AS_NOT_APPLIED",
                held && deferred && in_read && moved && seq0 == seq1 && !installed_from_a && live.1 == 0,
                format!("slots_held={held} deferred={deferred} recheck_in_read={in_read} saved_as={moved} same_parse={} old_folder_image_installed={installed_from_a} live={live:?}", seq0 == seq1),
            );
            reset_tabs(&weak, cx).await;
        }

        // ============================================================ M: memory
        // M1: RSS by stage for an 8 MiB Markdown text (4,000 blocks, the parse limit).
        {
            let mut big = String::with_capacity(8 << 20);
            while big.len() < (8 << 20) {
                big.push_str(&virt_doc(400));
            }
            let r0 = rss_mib();
            let _ = new_doc(&weak, cx, &big).await;
            drop(big);
            pause(cx, 500).await;
            let r_edit = rss_mib();
            let mut peak = r_edit;
            let _ = weak.update_in(cx, |s, w, cx| s.set_tab_view_mode(M::MarkdownSplit, w, cx));
            let t0 = Instant::now();
            while t0.elapsed() < Duration::from_secs(4) {
                pause(cx, 100).await;
                peak = peak.max(rss_mib());
            }
            let _ = settle(&weak, cx).await;
            for b in [1000usize, 2500, 3999] {
                scroll_to_block(&weak, cx, b).await;
                peak = peak.max(rss_mib());
            }
            let r_split = rss_mib();
            let (lay_bytes, lay_measured, lay_header, lay_len) = weak
                .update_in(cx, |s, _, _| {
                    let l = s.tabs[s.active].markdown.layout.borrow();
                    (l.heap_bytes(), l.measured_count(), l.header(), l.len())
                })
                .unwrap_or_default();
            r.measure(
                "M1_LAYOUT",
                format!("blocks={lay_len} measured={lay_measured} header_px={lay_header:.0} heap_bytes={lay_bytes}"),
            );
            switch(&weak, cx, M::MarkdownPreview).await;
            frames(&weak, cx).await;
            let r_prev = rss_mib();
            peak = peak.max(r_prev);
            switch(&weak, cx, M::MarkdownEdit).await;
            pause(cx, 800).await;
            let r_back = rss_mib();
            reset_tabs(&weak, cx).await;
            pause(cx, 800).await;
            let r_closed = rss_mib();
            let max_drawn = PREVIEW_DRAWN.lock().map(|d| d.2).unwrap_or(usize::MAX);
            r.measure(
                "M1_RSS_MIB",
                format!("start={r0:.1} edit={r_edit:.1} split_peak={peak:.1} split={r_split:.1} preview={r_prev:.1} edit_again={r_back:.1} closed={r_closed:.1}"),
            );
            r.check("M1_8MIB_PREVIEW_RSS_WITHIN_256MIB", peak <= 256.0, format!("peak={peak:.1}"));
            r.check(
                "M2_NEVER_MORE_THAN_THE_LIMIT_DRAWN",
                max_drawn <= 200,
                format!("max_laid_out_blocks={max_drawn} hard_cap={MAX_DRAWN_BLOCKS}"),
            );
        }

        r.lines.push(format!("P8_9_1_R1_STATUS={}", if r.pass { "PASS" } else { "FAIL" }));
        let _ = std::fs::write(&state_path, r.lines.join("\n") + "\n");
        let _ = cx.update(|_, app| app.quit());
    })
    .detach();
}

/// Time from a typed character to the next rendered frame, in ms.
async fn frame_ms(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext, c: char) -> f64 {
    let _ = weak;
    let seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = seen.clone();
    let _ = cx.update(|w, _| {
        w.on_next_frame(move |_, _| flag.store(true, std::sync::atomic::Ordering::SeqCst))
    });
    let started = Instant::now();
    let k = Keystroke {
        key: c.to_lowercase().to_string(),
        key_char: Some(c.to_string()),
        modifiers: gpui::Modifiers::default(),
    };
    let _ = cx.update(|w, app| w.dispatch_keystroke(k, app));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !seen.load(std::sync::atomic::Ordering::SeqCst) && Instant::now() < deadline {
        cx.background_executor()
            .timer(Duration::from_micros(500))
            .await;
    }
    let ms = started.elapsed().as_secs_f64() * 1e3;
    pause(cx, 40).await;
    ms
}

fn p95(v: &[f64]) -> f64 {
    let mut v = v.to_vec();
    v.sort_by(|a, b| a.total_cmp(b));
    v.get(((v.len() as f64 * 0.95).ceil() as usize).saturating_sub(1))
        .copied()
        .unwrap_or(0.0)
}
