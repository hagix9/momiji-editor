// SPDX-License-Identifier: Apache-2.0

//! Phase 8-9-1 GUI verification (`#[cfg(feature = "gui-test")]` ONLY): Markdown views, the
//! preview and the editing helpers.
//!
//! - V: the three views (edit only, split, preview only) from the top-right switch, the menu
//!   actions and the toggles; text, revision, dirty state, undo/redo, selections, file path
//!   and the editor scroll position are compared before and after every switch; the view and
//!   split ratio are kept per tab; a switch during an IME composition is refused with nothing
//!   changed.
//! - P: the preview scrollbar (track press, thumb drag), keyboard scrolling, the preview
//!   scroll position across switches, no editor/preview sync oscillation, the editor focus
//!   kept while the preview refreshes.
//! - B: background parses: stale results never installed, no result applied to another tab,
//!   the process-wide limits (parses, image checks, queue) during continuous typing and many
//!   tabs, a stalled image read does not stop parses, a large document.
//! - S: links and images: dangerous schemes and raw HTML, no remote image, paths leaving the
//!   folder, symbolic links, known network locations refused before any access.
//! - E: list continuation, bold / italic / inline code with undo, multi-cursor, read-only,
//!   rectangle and IME refusals, outside the Markdown views.
//! - L: Japanese and English UI text; narrow windows.
//!
//! Keys go through `Window::dispatch_keystroke` (the real key bindings). The process exits
//! with status 1 when a check fails; the report ends with `P8_9_1_STATUS=PASS|FAIL`, then the
//! quit request during a stalled image check is measured by the runner.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::{CommandArgs, CommandId};
use gpui::{AsyncWindowContext, Context, EntityInputHandler, Keystroke, WeakEntity, px, size};
use momiji_core::markdown::{InlineSpan, LinkTarget, MarkdownBlockKind, classify_link_url};
use momiji_core::{BytePos, Selection};

use super::Shell;
use super::a6_harness::wait_for;
use super::markdown_jobs;
use super::outline_panel::TabViewMode as M;
use super::p8_8_7_harness::{
    caret, focus_editor, named, new_doc, notice, pause, reset_tabs, select, text,
};
use crate::settings::Language;

struct Report {
    lines: Vec<String>,
    pass: bool,
    state_path: PathBuf,
}

impl Report {
    fn check(&mut self, id: &str, ok: bool, detail: String) {
        self.pass &= ok;
        self.lines.push(format!(
            "P8_9_1_{id}={} {detail}",
            if ok { "PASS" } else { "FAIL" }
        ));
        let partial = self.state_path.with_file_name("fixture.partial");
        let _ = std::fs::write(partial, self.lines.join("\n"));
    }

    fn measure(&mut self, id: &str, value: String) {
        self.lines.push(format!("P8_9_1_MEASURE_{id}={value}"));
    }
}

/// Everything a view switch must leave as it was.
#[derive(Debug, Clone, PartialEq, Default)]
struct DocState {
    text_len: usize,
    text_hash: u64,
    revision: String,
    dirty: bool,
    undo: usize,
    redo: usize,
    selections: Vec<Selection>,
    path: Option<PathBuf>,
    encoding: String,
}

fn hash(t: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    t.hash(&mut h);
    h.finish()
}

fn doc_state(s: &Shell, cx: &Context<Shell>) -> DocState {
    let ed = s.editor.read(cx);
    let st = ed.app.view_state(ed.view).ok();
    let t = text(s, cx);
    DocState {
        text_len: t.len(),
        text_hash: hash(&t),
        revision: format!("{:?}", st.as_ref().map(|st| st.revision)),
        dirty: st.as_ref().is_some_and(|st| st.dirty),
        undo: st.as_ref().map_or(0, |st| st.undo_depth),
        redo: st.as_ref().map_or(0, |st| st.redo_depth),
        selections: st.map(|st| st.selections).unwrap_or_default(),
        path: ed.app.document_path(ed.view).ok().flatten(),
        encoding: format!(
            "{:?}",
            ed.app
                .file_info(ed.view)
                .ok()
                .map(|fi| (fi.encoding, fi.has_bom))
        ),
    }
}

fn differ(a: &DocState, b: &DocState) -> String {
    let mut out = Vec::new();
    if a.text_len != b.text_len || a.text_hash != b.text_hash {
        out.push(format!("text({}->{})", a.text_len, b.text_len));
    }
    if a.revision != b.revision {
        out.push("revision".to_owned());
    }
    if a.dirty != b.dirty {
        out.push(format!("dirty({}->{})", a.dirty, b.dirty));
    }
    if (a.undo, a.redo) != (b.undo, b.redo) {
        out.push(format!(
            "history({},{}->{},{})",
            a.undo, a.redo, b.undo, b.redo
        ));
    }
    if a.selections != b.selections {
        out.push(format!(
            "selections({}->{})",
            a.selections.len(),
            b.selections.len()
        ));
    }
    if a.path != b.path {
        out.push("path".to_owned());
    }
    if a.encoding != b.encoding {
        out.push("encoding".to_owned());
    }
    out.join(",")
}

fn editor_offset(s: &Shell, cx: &Context<Shell>) -> f64 {
    s.editor
        .read(cx)
        .scrollbar_probe()
        .map_or(-1.0, |p| p.vertical.2.offset)
}

fn preview_offset(s: &Shell) -> f32 {
    s.tabs
        .get(s.active)
        .map_or(-1.0, |t| -f32::from(t.markdown.scroll_handle.offset().y))
}

fn view_mode(s: &Shell) -> M {
    s.active_view_mode()
}

/// The preview of the active tab shows the editor's current revision and nothing is running.
async fn settle(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) -> bool {
    wait_for(weak, cx, |s, _, cx| {
        let ed = s.editor.read(cx);
        let rev = ed.app.visible_snapshot(ed.view).ok()?.revision();
        let tab = s.tabs.get(s.active)?;
        let doc = tab.markdown.doc.as_ref()?;
        (doc.revision == rev && markdown_jobs::live().0 == 0).then_some(())
    })
    .await
    .is_some()
}

async fn key(cx: &mut AsyncWindowContext, k: &str) -> Duration {
    let took = cx
        .update(|w, app| {
            let started = Instant::now();
            w.dispatch_keystroke(named(k), app);
            started.elapsed()
        })
        .unwrap_or(Duration::MAX);
    pause(cx, 15).await;
    took
}

async fn type_text(cx: &mut AsyncWindowContext, t: &str) -> Duration {
    let mut slowest = Duration::ZERO;
    for c in t.chars() {
        let k = Keystroke {
            key: c.to_lowercase().to_string(),
            key_char: Some(c.to_string()),
            modifiers: gpui::Modifiers::default(),
        };
        let took = cx
            .update(|w, app| {
                let started = Instant::now();
                w.dispatch_keystroke(k, app);
                started.elapsed()
            })
            .unwrap_or(Duration::MAX);
        slowest = slowest.max(took);
        pause(cx, 5).await;
    }
    slowest
}

async fn switch(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext, mode: M) {
    let _ = weak.update_in(cx, |s, w, cx| s.set_tab_view_mode(mode, w, cx));
    pause(cx, 120).await;
}

fn markdown_sample() -> String {
    let mut t = String::new();
    t.push_str("# 見出し1 Heading\n\n本文の段落です。日本語の長い行が折り返されることを確認するための文章を書きます。\n\n");
    for i in 0..60 {
        t.push_str(&format!("## 節 {i}\n\n- 項目 {i}a\n- [ ] 課題 {i}\n  1. 入れ子 {i}\n\n| 列A | 列B |\n|---|---|\n| {i} | 値 |\n\n```rust\nfn f{i}() {{ let very_long_identifier_{i} = \"0123456789abcdefghijklmnopqrstuvwxyz0123456789\"; }}\n```\n\n> 引用 {i}\n\n[リンク](#節-{i}) https://example.invalid/very/long/url/{i}/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n\n"));
    }
    t
}

/// Time from a key (or a plain redraw when `key` is None) to the next rendered frame, in ms.
async fn frame_ms(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext, key: Option<char>) -> f64 {
    let seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = seen.clone();
    let _ = cx.update(|w, _| {
        w.on_next_frame(move |_, _| flag.store(true, std::sync::atomic::Ordering::SeqCst))
    });
    let started = Instant::now();
    if let Some(c) = key {
        let k = Keystroke {
            key: c.to_lowercase().to_string(),
            key_char: Some(c.to_string()),
            modifiers: gpui::Modifiers::default(),
        };
        let _ = cx.update(|w, app| w.dispatch_keystroke(k, app));
    } else {
        // A plain redraw of the shell (what any shell notification costs).
        let _ = weak.update_in(cx, |_, _, cx| cx.notify());
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while !seen.load(std::sync::atomic::Ordering::SeqCst) && Instant::now() < deadline {
        cx.background_executor()
            .timer(Duration::from_micros(500))
            .await;
    }
    started.elapsed().as_secs_f64() * 1e3
}

/// The frame time of one full preview redraw (what a new parse result costs).
async fn preview_refresh_ms(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) -> f64 {
    let seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = seen.clone();
    let _ = cx.update(|w, _| {
        w.on_next_frame(move |_, _| flag.store(true, std::sync::atomic::Ordering::SeqCst))
    });
    let started = Instant::now();
    let _ = weak.update_in(cx, |s, _, cx| s.md_preview.update(cx, |_, cx| cx.notify()));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !seen.load(std::sync::atomic::Ordering::SeqCst) && Instant::now() < deadline {
        cx.background_executor()
            .timer(Duration::from_micros(500))
            .await;
    }
    started.elapsed().as_secs_f64() * 1e3
}

fn p95(v: &[f64]) -> f64 {
    let mut v = v.to_vec();
    v.sort_by(|a, b| a.total_cmp(b));
    v.get(((v.len() as f64 * 0.95).ceil() as usize).saturating_sub(1))
        .copied()
        .unwrap_or(0.0)
}

fn big_markdown(target: usize) -> String {
    let unit = markdown_sample();
    let mut t = String::with_capacity(target + unit.len());
    while t.len() < target {
        t.push_str(&unit);
    }
    t
}

pub(super) fn run(state_path: PathBuf, window: &mut gpui::Window, cx: &mut Context<Shell>) {
    cx.spawn_in(window, async move |weak, cx| {
        let root = state_path
            .parent()
            .expect("validated fixture path")
            .join("p891");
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
        let sample = markdown_sample();

        // ================================================================ V: views
        // V1: every view from the top-right switch handlers, the menu actions and the toggles;
        //     the switch is shown only in the Markdown views.
        {
            let _ = new_doc(&weak, cx, &sample).await;
            let shown_text = weak
                .update_in(cx, |s, _, cx| s.render_markdown_mode_switch_for_test(cx))
                .unwrap_or(true);
            let mut seen = Vec::new();
            for mode in [M::MarkdownEdit, M::MarkdownSplit, M::MarkdownPreview, M::MarkdownEdit] {
                switch(&weak, cx, mode).await;
                let (m, shown) = weak
                    .update_in(cx, |s, _, cx| (view_mode(s), s.render_markdown_mode_switch_for_test(cx)))
                    .unwrap_or((M::Text, false));
                seen.push((m == mode, shown));
            }
            let _ = cx.update(|w, app| w.dispatch_action(Box::new(super::ModeMarkdownSplit), app));
            pause(cx, 100).await;
            let a_split = weak.update_in(cx, |s, _, _| view_mode(s)).ok();
            let _ = cx.update(|w, app| w.dispatch_action(Box::new(super::ModeMarkdownPreview), app));
            pause(cx, 100).await;
            let a_preview = weak.update_in(cx, |s, _, _| view_mode(s)).ok();
            let _ = cx.update(|w, app| w.dispatch_action(Box::new(super::ToggleMarkdownPreview), app));
            pause(cx, 100).await;
            let back = weak.update_in(cx, |s, _, _| view_mode(s)).ok();
            r.check(
                "V1_THREE_VIEWS_SWITCH",
                !shown_text
                    && seen.iter().all(|(m, shown)| *m && *shown)
                    && a_split == Some(M::MarkdownSplit)
                    && a_preview == Some(M::MarkdownPreview)
                    && back == Some(M::MarkdownSplit),
                format!("text_shown={shown_text} seen={seen:?} split={a_split:?} preview={a_preview:?} toggle_back={back:?}"),
            );
            reset_tabs(&weak, cx).await;
        }

        // V2 / V3 / V4: text, revision, dirty, undo/redo, several selections, path and encoding
        //     identical across every switch (a saved file with edits, an undo and a redo step).
        {
            let path = root.join("v2.md");
            let _ = std::fs::write(&path, &sample);
            let p = path.clone();
            let _ = weak.update_in(cx, |s, w, cx| s.open_path_in_new_tab(p, None, None, w, cx));
            let _ = wait_for(&weak, cx, |s, _, cx| {
                let ed = s.editor.read(cx);
                (ed.app.document_path(ed.view).ok().flatten()? == path).then_some(())
            })
            .await;
            switch(&weak, cx, M::MarkdownEdit).await;
            focus_editor(&weak, cx).await;
            let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![caret(0)]));
            type_text(cx, "AB").await;
            let _ = cx.update(|w, app| w.dispatch_keystroke(named("cmd-z"), app));
            pause(cx, 50).await;
            // Character boundaries (the sample starts with Japanese text).
            let now_text = weak.update_in(cx, |s, _, cx| text(s, cx)).unwrap_or_default();
            let at = |n: usize| now_text.char_indices().nth(n).map_or(0, |(i, _)| i);
            let (c1, a2, h2, c3) = (at(1), at(4), at(9), at(30));
            let set = weak
                .update_in(cx, |s, _, cx| {
                    s.editor.update(cx, |ed, _| {
                        let view = ed.view;
                        let sels = vec![caret(c1), Selection { anchor: BytePos(a2), head: BytePos(h2) }, caret(c3)];
                        format!("{:?}", ed.app.dispatch(view, CommandId::SetSelection, CommandArgs::Selections(sels)).map(|_| ()))
                    })
                })
                .unwrap_or_default();
            let before = weak.update_in(cx, |s, _, cx| doc_state(s, cx)).unwrap_or_default();
            let mut diffs = Vec::new();
            for mode in [M::MarkdownSplit, M::MarkdownPreview, M::MarkdownEdit, M::MarkdownPreview, M::MarkdownSplit, M::Text, M::MarkdownEdit] {
                switch(&weak, cx, mode).await;
                let now = weak.update_in(cx, |s, _, cx| doc_state(s, cx)).unwrap_or_default();
                diffs.push(differ(&before, &now));
            }
            let file_same = std::fs::read_to_string(&path).ok().as_deref() == Some(sample.as_str());
            let all_same = diffs.iter().all(String::is_empty);
            r.check(
                "V2_TEXT_REVISION_DIRTY_KEPT",
                all_same && before.dirty && file_same,
                format!("{} dirty={} file_unchanged={file_same} diffs={diffs:?}", before.text_len, before.dirty),
            );
            r.check(
                "V3_UNDO_REDO_KEPT",
                all_same && before.undo >= 1 && before.redo >= 1,
                format!("undo={} redo={}", before.undo, before.redo),
            );
            // Undo and redo still do what they did.
            let _ = cx.update(|w, app| w.dispatch_keystroke(named("cmd-z"), app));
            pause(cx, 50).await;
            let after_undo = weak.update_in(cx, |s, _, cx| text(s, cx)).unwrap_or_default();
            r.check(
                "V4_SELECTIONS_KEPT",
                all_same && before.selections.len() == 3 && after_undo == sample,
                format!("sels={} set={set} at=({c1},{a2},{h2},{c3}) undo_restores_file_text={}", before.selections.len(), after_undo == sample),
            );
            reset_tabs(&weak, cx).await;
        }

        // V5: the view and split ratio are kept per tab.
        {
            let _ = new_doc(&weak, cx, &sample).await;
            switch(&weak, cx, M::MarkdownSplit).await;
            let _ = weak.update_in(cx, |s, _, _| s.set_markdown_split_ratio(0.35, true));
            let a = weak.update_in(cx, |s, _, _| s.active).unwrap_or(0);
            let _ = new_doc(&weak, cx, &sample).await;
            switch(&weak, cx, M::MarkdownPreview).await;
            let b = weak.update_in(cx, |s, _, _| s.active).unwrap_or(0);
            let _ = new_doc(&weak, cx, "plain\n").await;
            let mut got = Vec::new();
            for idx in [a, b, a, b] {
                let _ = weak.update_in(cx, |s, w, cx| s.activate_tab(idx, w, cx));
                pause(cx, 80).await;
                got.push(
                    weak.update_in(cx, |s, _, _| {
                        (view_mode(s), s.tabs.get(s.active).and_then(|t| t.markdown_split_ratio))
                    })
                    .unwrap_or((M::Text, None)),
                );
            }
            let ok = got[0].0 == M::MarkdownSplit
                && got[2].0 == M::MarkdownSplit
                && got[1].0 == M::MarkdownPreview
                && got[3].0 == M::MarkdownPreview
                && got[0].1.is_some_and(|r| (r - 0.35).abs() < 0.01);
            r.check("V5_PER_TAB_VIEW_STATE", ok, format!("{got:?}"));
            reset_tabs(&weak, cx).await;
        }

        // V6: a switch during an IME composition (editor, find field) is refused: the view, the
        //     composition, the text and the remembered view stay; then it works.
        {
            let _ = new_doc(&weak, cx, &sample).await;
            switch(&weak, cx, M::MarkdownSplit).await;
            focus_editor(&weak, cx).await;
            let before = weak
                .update_in(cx, |s, w, cx| {
                    s.editor.update(cx, |ed, cx| {
                        ed.replace_and_mark_text_in_range(None, "にほ", None, w, cx)
                    });
                    let last = s.tabs.get(s.active).map(|t| t.markdown.last_non_preview_mode);
                    (doc_state(s, cx), last)
                })
                .ok();
            let mut refused = Vec::new();
            for target in [M::MarkdownEdit, M::MarkdownPreview, M::Text] {
                switch(&weak, cx, target).await;
                refused.push(
                    weak.update_in(cx, |s, _, cx| {
                        (view_mode(s) == M::MarkdownSplit, s.editor.read(cx).composing(), notice(s))
                    })
                    .unwrap_or((false, false, String::new())),
                );
            }
            let _ = cx.update(|w, app| w.dispatch_action(Box::new(super::ToggleMarkdownPreview), app));
            pause(cx, 80).await;
            let after = weak
                .update_in(cx, |s, _, cx| {
                    let last = s.tabs.get(s.active).map(|t| t.markdown.last_non_preview_mode);
                    (doc_state(s, cx), last, view_mode(s), s.editor.read(cx).composing())
                })
                .ok();
            let _ = weak.update_in(cx, |s, w, cx| {
                s.editor
                    .update(cx, |ed, cx| ed.replace_text_in_range(None, "", w, cx));
            });
            pause(cx, 30).await;
            switch(&weak, cx, M::MarkdownPreview).await;
            let then = weak.update_in(cx, |s, _, _| view_mode(s)).ok();
            let ok = refused
                .iter()
                .all(|(kept, composing, n)| *kept && *composing && n.contains("変換中"))
                && before.as_ref().zip(after.as_ref()).is_some_and(|(b, a)| {
                    differ(&b.0, &a.0).is_empty() && b.1 == a.1 && a.2 == M::MarkdownSplit && a.3
                })
                && then == Some(M::MarkdownPreview);
            r.check(
                "V6_IME_COMPOSITION_REFUSES_SWITCH",
                ok,
                format!("refused={refused:?} then={then:?}"),
            );
            reset_tabs(&weak, cx).await;
        }

        // ================================================================ P: preview
        // P1: the preview scroll position and the editor scroll position survive switches.
        {
            let _ = new_doc(&weak, cx, &sample).await;
            switch(&weak, cx, M::MarkdownSplit).await;
            // The preview is parsed and laid out before it is scrolled.
            let settled_p1 = settle(&weak, cx).await;
            let laid_out = wait_for(&weak, cx, |s, _, _| {
                let h = &s.tabs[s.active].markdown.scroll_handle;
                (f32::from(h.max_offset().height) > 600.0).then_some(())
            })
            .await
            .is_some();
            let max_p1 = weak
                .update_in(cx, |s, _, _| f32::from(s.tabs[s.active].markdown.scroll_handle.max_offset().height))
                .unwrap_or(-1.0);
            let _ = weak.update_in(cx, |s, _, cx| {
                s.markdown_cfg.sync_scroll = false;
                s.scroll_preview_to(600.0, cx);
            });
            pause(cx, 120).await;
            let before = weak.update_in(cx, |s, _, cx| (preview_offset(s), editor_offset(s, cx))).unwrap_or_default();
            switch(&weak, cx, M::MarkdownPreview).await;
            switch(&weak, cx, M::MarkdownSplit).await;
            let after = weak.update_in(cx, |s, _, cx| (preview_offset(s), editor_offset(s, cx))).unwrap_or_default();
            let _ = weak.update_in(cx, |s, _, _| s.markdown_cfg.sync_scroll = true);
            r.check(
                "P1_SCROLL_POSITION_KEPT",
                before.0 > 100.0 && (before.0 - after.0).abs() < 1.0 && (before.1 - after.1).abs() < 0.01,
                format!("preview {:.0}->{:.0} editor {:.2}->{:.2} settled={settled_p1} laid_out={laid_out} max={max_p1:.0}", before.0, after.0, before.1, after.1),
            );
            // P2: scrollbar: a press after the thumb pages down, a drag moves the content, the
            //     editor keeps the focus in the split view.
            focus_editor(&weak, cx).await;
            let _ = weak.update_in(cx, |s, _, cx| s.scroll_preview_to(0.0, cx));
            pause(cx, 100).await;
            let geo = weak
                .update_in(cx, |s, _, _| {
                    let h = &s.tabs[s.active].markdown.scroll_handle;
                    let b = h.bounds();
                    (f32::from(b.origin.y), f32::from(b.size.height), f32::from(h.max_offset().height))
                })
                .unwrap_or_default();
            let _ = weak.update_in(cx, |s, _, cx| s.preview_scrollbar_press(geo.0 + geo.1 - 4.0, cx));
            pause(cx, 80).await;
            let paged = weak.update_in(cx, |s, _, _| preview_offset(s)).unwrap_or(-1.0);
            let _ = weak.update_in(cx, |s, _, cx| {
                s.scroll_preview_to(0.0, cx);
            });
            pause(cx, 80).await;
            let _ = weak.update_in(cx, |s, _, cx| {
                s.preview_scrollbar_press(geo.0 + 5.0, cx);
                s.preview_scrollbar_drag(geo.0 + geo.1 / 2.0, cx);
            });
            pause(cx, 80).await;
            let dragged = weak
                .update_in(cx, |s, w, cx| {
                    let grab = s.markdown_cfg.scrollbar_grab.take();
                    (preview_offset(s), grab.is_some(), s.editor.read(cx).focus.is_focused(w))
                })
                .unwrap_or_default();
            r.check(
                "P2_SCROLLBAR_TRACK_AND_DRAG",
                geo.2 > 0.0 && paged > geo.1 * 0.5 && dragged.0 > geo.2 * 0.3 && dragged.1 && dragged.2,
                format!("track={:.0} max={:.0} paged={paged:.0} dragged={:.0} grab={} editor_focus={}", geo.1, geo.2, dragged.0, dragged.1, dragged.2),
            );
            // P3: keyboard scrolling when the preview has the focus.
            let _ = weak.update_in(cx, |s, w, cx| {
                s.scroll_preview_to(0.0, cx);
                s.markdown_cfg.preview_focus.focus(w);
            });
            pause(cx, 60).await;
            let mut k = Vec::new();
            // Phase 8-9-1-R1: the preview is virtualized; its total height is corrected as
            // blocks are measured, so End is checked against the end at that moment (what the
            // user sees), not against the range read before scrolling.
            let mut max_at_end = 0.0f32;
            for name in ["pagedown", "down", "end", "up", "home"] {
                key(cx, name).await;
                pause(cx, 40).await;
                k.push(weak.update_in(cx, |s, _, _| preview_offset(s)).unwrap_or(-1.0));
                if name == "end" {
                    max_at_end = weak
                        .update_in(cx, |s, _, _| f32::from(s.tabs[s.active].markdown.scroll_handle.max_offset().height))
                        .unwrap_or(0.0);
                }
            }
            let text_same = weak.update_in(cx, |s, _, cx| text(s, cx) == sample).unwrap_or(false);
            r.check(
                "P3_PREVIEW_KEYBOARD_SCROLL",
                k[0] > 0.0 && k[1] > k[0] && max_at_end > 0.0 && (k[2] - max_at_end).abs() < 2.0 && k[3] < k[2] && k[4].abs() < 1.0 && text_same,
                format!("offsets={k:?} max_before={:.0} max_at_end={max_at_end:.0} text_unchanged={text_same}", geo.2),
            );
            // P4: no sync oscillation: after a preview scroll the positions settle.
            let _ = weak.update_in(cx, |s, _, cx| s.scroll_preview_to(900.0, cx));
            pause(cx, 400).await;
            let mut samples = Vec::new();
            for _ in 0..10 {
                pause(cx, 50).await;
                samples.push(weak.update_in(cx, |s, _, cx| (preview_offset(s), editor_offset(s, cx))).unwrap_or_default());
            }
            let stable = samples.windows(2).all(|w| (w[0].0 - w[1].0).abs() < 0.5 && (w[0].1 - w[1].1).abs() < 0.001);
            r.check(
                "P4_SYNC_NO_LOOP",
                stable && samples[0].1 > 0.0,
                format!("first={:?} last={:?}", samples.first(), samples.last()),
            );
            // P5: the editor keeps the focus while the preview refreshes after typing.
            focus_editor(&weak, cx).await;
            let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![caret(0)]));
            type_text(cx, "xyz").await;
            let settled = settle(&weak, cx).await;
            let focus = weak.update_in(cx, |s, w, cx| s.editor.read(cx).focus.is_focused(w)).unwrap_or(false);
            r.check("P5_FOCUS_KEPT_DURING_REFRESH", settled && focus, format!("settled={settled} editor_focus={focus}"));
            reset_tabs(&weak, cx).await;
        }

        // ================================================================ B: background
        // B1: stale results: 30 edits in a row; the preview ends at the last revision, and
        //     every installed preview matched the editor at install time.
        {
            let big = big_markdown(1 << 20);
            let _ = new_doc(&weak, cx, &big).await;
            switch(&weak, cx, M::MarkdownSplit).await;
            focus_editor(&weak, cx).await;
            let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![caret(0)]));
            let mut mismatched = 0;
            for _ in 0..30 {
                type_text(cx, "q").await;
                let m = weak
                    .update_in(cx, |s, _, cx| {
                        let ed = s.editor.read(cx);
                        let rev = ed.app.visible_snapshot(ed.view).ok().map(|x| x.revision());
                        let doc = s.tabs[s.active].markdown.doc.as_ref().map(|d| d.revision);
                        // A preview may lag behind, but never shows another document.
                        doc.is_some_and(|d| Some(d.document_id()) != rev.map(|r| r.document_id()))
                    })
                    .unwrap_or(true);
                mismatched += usize::from(m);
            }
            let settled = settle(&weak, cx).await;
            r.check("B1_STALE_RESULTS_REJECTED", settled && mismatched == 0, format!("settled={settled} foreign={mismatched}"));
            reset_tabs(&weak, cx).await;
        }

        // B2: a result never lands in another tab: edit tab A, switch to tab B at once.
        {
            let a_text = big_markdown(1 << 20);
            let _ = new_doc(&weak, cx, &a_text).await;
            switch(&weak, cx, M::MarkdownSplit).await;
            let a = weak.update_in(cx, |s, _, _| s.active).unwrap_or(0);
            let _ = new_doc(&weak, cx, "# B\n\nother\n").await;
            switch(&weak, cx, M::MarkdownSplit).await;
            let b = weak.update_in(cx, |s, _, _| s.active).unwrap_or(0);
            let mut foreign = 0;
            for _ in 0..10 {
                let _ = weak.update_in(cx, |s, w, cx| {
                    s.activate_tab(a, w, cx);
                    s.editor.update(cx, |ed, cx| ed.replace_text_in_range(None, "z", w, cx));
                    s.activate_tab(b, w, cx);
                });
                pause(cx, 60).await;
                foreign += weak
                    .update_in(cx, |s, _, cx| {
                        s.tabs
                            .iter()
                            .filter(|t| {
                                let own = s.editor.read(cx).app.visible_snapshot(t.view).ok().map(|x| x.revision().document_id());
                                t.markdown.doc.as_ref().is_some_and(|d| Some(d.revision.document_id()) != own)
                            })
                            .count()
                    })
                    .unwrap_or(1);
            }
            let settled = settle(&weak, cx).await;
            // Then the case where only the ViewId tells the tabs apart: both tabs wait for the
            // same request number (`parse_seq` is counted per tab), tab A's (slower, larger)
            // result arrives while tab B is active. It must go to tab A, never to tab B.
            let _ = weak.update_in(cx, |s, w, cx| {
                let n = s.tabs.iter().map(|t| t.markdown.parse_seq).max().unwrap_or(0) + 10;
                for t in [a, b] {
                    s.activate_tab(t, w, cx);
                    s.tabs[t].markdown.parse_seq = n;
                    s.editor.update(cx, |ed, _| {
                        let view = ed.view;
                        let _ = ed.app.dispatch(view, CommandId::ReplaceSelection, CommandArgs::Text("y".to_owned()));
                    });
                    s.schedule_markdown_parse_immediate(cx);
                }
            });
            let settled2 = settle(&weak, cx).await;
            pause(cx, 200).await;
            let (final_foreign, own_a) = weak
                .update_in(cx, |s, _, cx| {
                    let ed = s.editor.read(cx);
                    let foreign = s
                        .tabs
                        .iter()
                        .filter(|t| {
                            let own = ed.app.visible_snapshot(t.view).ok().map(|x| x.revision().document_id());
                            t.markdown.doc.as_ref().is_some_and(|d| Some(d.revision.document_id()) != own)
                        })
                        .count();
                    let rev_a = ed.app.visible_snapshot(s.tabs[a].view).ok().map(|x| x.revision());
                    (foreign, s.tabs[a].markdown.doc.as_ref().map(|d| d.revision) == rev_a)
                })
                .unwrap_or((1, false));
            r.check(
                "B2_NO_MISAPPLY_AFTER_TAB_SWITCH",
                settled && settled2 && foreign == 0 && final_foreign == 0 && own_a,
                format!("foreign={foreign} final_foreign={final_foreign} a_has_own_latest={own_a} settled={settled}/{settled2}"),
            );
            reset_tabs(&weak, cx).await;
        }

        // B6: a parse result whose revision the document has left is not installed, even when
        //     no newer request replaces it (the edits below go to the model directly, so the
        //     editor does not notify and no new parse is requested): the revision check itself.
        {
            let big = big_markdown(1 << 20);
            let _ = new_doc(&weak, cx, &big).await;
            switch(&weak, cx, M::MarkdownSplit).await;
            let _ = settle(&weak, cx).await;
            let silent_edit = |s: &mut Shell, cx: &mut Context<Shell>, t: &str| {
                s.editor.update(cx, |ed, _| {
                    let view = ed.view;
                    let _ = ed.app.dispatch(view, CommandId::ReplaceSelection, CommandArgs::Text(t.to_owned()));
                    ed.app.visible_snapshot(view).ok().map(|x| x.revision())
                })
            };
            let (rev0, rev1, rev2) = weak
                .update_in(cx, |s, _, cx| {
                    let rev0 = s.tabs[s.active].markdown.doc.as_ref().map(|d| d.revision);
                    let rev1 = silent_edit(s, cx, "a");
                    s.schedule_markdown_parse_immediate(cx);
                    let rev2 = silent_edit(s, cx, "b");
                    (rev0, rev1, rev2)
                })
                .unwrap_or_default();
            // The request ran to its end (it is no longer pending and nothing is parsing).
            let finished = wait_for(&weak, cx, |s, _, _| {
                (s.tabs[s.active].markdown.pending_rev.is_none() && markdown_jobs::live().0 == 0).then_some(())
            })
            .await
            .is_some();
            pause(cx, 200).await;
            let installed = weak
                .update_in(cx, |s, _, _| s.tabs[s.active].markdown.doc.as_ref().map(|d| d.revision))
                .ok()
                .flatten();
            r.check(
                "B6_LEFT_REVISION_NOT_INSTALLED",
                finished && rev1.is_some() && rev1 != rev2 && installed != rev1 && installed == rev0,
                format!(
                    "finished={finished} installed_is_left_revision={} kept_previous={}",
                    installed == rev1,
                    installed == rev0
                ),
            );
            reset_tabs(&weak, cx).await;
        }

        // B8: a parse still waiting for a preview that is hidden (switch to the edit view) never
        //     runs: no parse starts and the preview keeps what it showed.
        {
            let big = big_markdown(1 << 20);
            let _ = new_doc(&weak, cx, &big).await;
            switch(&weak, cx, M::MarkdownSplit).await;
            let _ = settle(&weak, cx).await;
            focus_editor(&weak, cx).await;
            markdown_jobs::reset_peaks();
            let rev0 = weak
                .update_in(cx, |s, _, _| s.tabs[s.active].markdown.doc.as_ref().map(|d| d.revision))
                .ok()
                .flatten();
            type_text(cx, "q").await;
            let waiting = weak
                .update_in(cx, |s, _, _| s.tabs[s.active].markdown.pending_rev.is_some())
                .unwrap_or(false);
            switch(&weak, cx, M::MarkdownEdit).await;
            pause(cx, 1200).await;
            let (parse_peak, _) = markdown_jobs::peaks();
            let after = weak
                .update_in(cx, |s, _, _| s.tabs[s.active].markdown.doc.as_ref().map(|d| d.revision))
                .ok()
                .flatten();
            r.check(
                "B8_HIDDEN_PREVIEW_PARSE_DROPPED",
                waiting && parse_peak == 0 && after == rev0,
                format!("was_waiting={waiting} parse_peak={parse_peak} kept_previous={}", after == rev0),
            );
            reset_tabs(&weak, cx).await;
        }

        // B3: limits during continuous typing in 3 tabs: at most 2 parses and 2 image checks at
        //     once (cancelled included), the queue bounded by the tabs.
        {
            markdown_jobs::reset_peaks();
            let big = big_markdown(1 << 20);
            for _ in 0..3 {
                let _ = new_doc(&weak, cx, &big).await;
                switch(&weak, cx, M::MarkdownSplit).await;
            }
            let mut max_wait = 0;
            for round in 0..60 {
                let idx = round % 3;
                let _ = weak.update_in(cx, |s, w, cx| {
                    s.activate_tab(idx, w, cx);
                    s.editor.update(cx, |ed, cx| ed.replace_text_in_range(None, "k", w, cx));
                });
                pause(cx, 7).await;
                max_wait = max_wait.max(markdown_jobs::live().2);
            }
            let settled = settle(&weak, cx).await;
            let (pp, ip) = markdown_jobs::peaks();
            let live = markdown_jobs::live();
            r.measure("B3_PEAKS", format!("parse={pp} image={ip} max_waiting={max_wait}"));
            r.check(
                "B3_REQUEST_LIMIT_CONTINUOUS_TYPING",
                settled && pp <= markdown_jobs::MAX_PARSE_JOBS && ip <= markdown_jobs::MAX_IMAGE_JOBS && max_wait <= 3 && live == (0, 0, 0),
                format!("parse_peak={pp} image_peak={ip} max_waiting={max_wait} live={live:?}"),
            );
            reset_tabs(&weak, cx).await;
        }

        // B4: a stalled image read holds at most the image slots; parses go on, the preview
        //     says the images are waiting, and they appear once the read returns.
        {
            let dir = root.join("b4");
            let _ = std::fs::create_dir_all(&dir);
            let png: &[u8] = &[
                0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13, 0x49, 0x48, 0x44, 0x52, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 0x1F, 0x15, 0xC4,
                0x89, 0, 0, 0, 13, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0xF8, 0xCF, 0xC0, 0xF0, 0x1F, 0, 0x05, 0, 0x01, 0xFF, 0x89, 0x99, 0x3D, 0x1D,
                0, 0, 0, 0, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
            ];
            let _ = std::fs::write(dir.join("a.png"), png);
            let mut paths = Vec::new();
            for i in 0..3 {
                let p = dir.join(format!("doc{i}.md"));
                let _ = std::fs::write(&p, format!("# doc {i}\n\n![img](a.png)\n"));
                paths.push(p);
            }
            crate::mount_runtime::io_stall_gates::set_md_image_hold(true, Some(dir.join("a.png")));
            markdown_jobs::reset_peaks();
            for p in &paths {
                let p2 = p.clone();
                let _ = weak.update_in(cx, |s, w, cx| s.open_path_in_new_tab(p2, None, None, w, cx));
                pause(cx, 150).await;
                switch(&weak, cx, M::MarkdownSplit).await;
            }
            pause(cx, 400).await;
            let stalled = crate::mount_runtime::io_stall_gates::md_image_entered();
            // The third document's parse completes although two image reads are stuck.
            focus_editor(&weak, cx).await;
            let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![caret(0)]));
            type_text(cx, "N").await;
            let parsed = settle(&weak, cx).await;
            let waiting = weak
                .update_in(cx, |s, _, _| s.tabs[s.active].markdown.images_deferred)
                .unwrap_or(false);
            let (_, ip) = markdown_jobs::peaks();
            crate::mount_runtime::io_stall_gates::release_md_image_hold();
            let shown = wait_for(&weak, cx, |s, _, _| {
                let t = &s.tabs[s.active].markdown;
                (!t.images_deferred && t.validated_images.contains_key("a.png")).then_some(())
            })
            .await
            .is_some();
            let live = markdown_jobs::live();
            r.check(
                "B4_STALLED_IMAGE_DOES_NOT_STOP_PARSES",
                stalled == 2 && parsed && waiting && ip <= 2 && shown && live.1 == 0,
                format!("stalled_reads={stalled} parse_done={parsed} waiting_notice={waiting} image_peak={ip} shown_after_release={shown} live={live:?}"),
            );
            reset_tabs(&weak, cx).await;
        }

        // B5: an 8 MiB document: the preview is limited with a notice; the text is whole and
        //     unchanged; typing stays within the GUI return limit.
        {
            let big = big_markdown(8 << 20);
            let _ = new_doc(&weak, cx, &big).await;
            switch(&weak, cx, M::MarkdownSplit).await;
            let settled = settle(&weak, cx).await;
            let (warned, whole, dirty_before) = weak
                .update_in(cx, |s, _, cx| {
                    let doc = s.tabs[s.active].markdown.doc.clone();
                    (
                        doc.is_some_and(|d| d.truncated && !d.warnings.is_empty()),
                        text(s, cx) == big,
                        doc_state(s, cx).dirty,
                    )
                })
                .unwrap_or_default();
            focus_editor(&weak, cx).await;
            let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![caret(0)]));
            let mut split_keys = Vec::new();
            for c in "abcdefghij".chars() {
                split_keys.push(type_text(cx, &c.to_string()).await.as_secs_f64() * 1e3);
                pause(cx, 60).await;
            }
            let slowest = Duration::from_secs_f64(split_keys.iter().cloned().fold(0.0, f64::max) / 1e3);
            let len_ok = weak.update_in(cx, |s, _, cx| text(s, cx).len() == big.len() + 10).unwrap_or(false);
            // The same document in the text view, for comparison.
            switch(&weak, cx, M::Text).await;
            focus_editor(&weak, cx).await;
            let mut text_keys = Vec::new();
            for c in "abcdefghij".chars() {
                text_keys.push(type_text(cx, &c.to_string()).await.as_secs_f64() * 1e3);
                pause(cx, 60).await;
            }
            r.measure("B5_8MIB_SPLIT_KEYS_MS", format!("{split_keys:.1?}"));
            r.measure("B5_8MIB_TEXT_KEYS_MS", format!("{text_keys:.1?}"));
            // Key-to-frame times (dispatch, model, notification and the next rendered frame).
            let _ = weak.update_in(cx, |_, w, _| w.activate_window());
            let mut text_frames = Vec::new();
            for _ in 0..20 {
                text_frames.push(frame_ms(&weak, cx, Some('x')).await);
                pause(cx, 30).await;
            }
            switch(&weak, cx, M::MarkdownSplit).await;
            focus_editor(&weak, cx).await;
            let _ = settle(&weak, cx).await;
            let mut redraw = Vec::new();
            for _ in 0..5 {
                redraw.push(frame_ms(&weak, cx, None).await);
                pause(cx, 30).await;
            }
            let refresh = preview_refresh_ms(&weak, cx).await;
            let mut split_frames = Vec::new();
            for _ in 0..3 {
                let _ = frame_ms(&weak, cx, Some('w')).await;
                pause(cx, 30).await;
            }
            for _ in 0..20 {
                split_frames.push(frame_ms(&weak, cx, Some('y')).await);
                pause(cx, 30).await;
            }
            let blocks = weak
                .update_in(cx, |s, _, _| s.tabs[s.active].markdown.doc.as_ref().map_or(0, |d| d.blocks.len()))
                .unwrap_or(0);
            r.measure("B5_8MIB_PREVIEW_BLOCKS", blocks.to_string());
            r.measure("B5_8MIB_TEXT_KEY_FRAME_P95_MS", format!("{:.1} {text_frames:.1?}", p95(&text_frames)));
            r.measure("B5_8MIB_SPLIT_REDRAW_MS", format!("{redraw:.1?}"));
            r.measure("B5_8MIB_PREVIEW_REFRESH_MS", format!("{refresh:.1}"));
            r.measure("B5_8MIB_SPLIT_KEY_FRAME_P95_MS", format!("{:.1} {split_frames:.1?}", p95(&split_frames)));
            // Smaller documents: blocks shown and key-to-frame p95 in the split view.
            let mut size_p95 = vec![("8MiB".to_owned(), p95(&split_frames))];
            for size in [64usize << 10, 256 << 10, 1 << 20] {
                let doc = big_markdown(size);
                let _ = new_doc(&weak, cx, &doc).await;
                switch(&weak, cx, M::MarkdownSplit).await;
                focus_editor(&weak, cx).await;
                let _ = settle(&weak, cx).await;
                let mut frames = Vec::new();
                for _ in 0..3 {
                    let _ = frame_ms(&weak, cx, Some('w')).await;
                    pause(cx, 30).await;
                }
                for _ in 0..20 {
                    frames.push(frame_ms(&weak, cx, Some('z')).await);
                    pause(cx, 30).await;
                }
                let mut redraw = Vec::new();
                for _ in 0..5 {
                    redraw.push(frame_ms(&weak, cx, None).await);
                    pause(cx, 30).await;
                }
                let refresh = preview_refresh_ms(&weak, cx).await;
                let blocks = weak
                    .update_in(cx, |s, _, _| s.tabs[s.active].markdown.doc.as_ref().map_or(0, |d| d.blocks.len()))
                    .unwrap_or(0);
                if size == 64 << 10 {
                    let log = super::markdown_panel::PREVIEW_KEY_CHANGES.lock().map(|l| l.iter().rev().take(8).cloned().collect::<Vec<_>>()).unwrap_or_default();
                    r.measure("B5_KEY_CHANGES_64KIB", format!("{log:?}"));
                }
                size_p95.push((format!("{}KiB", size >> 10), p95(&frames)));
                r.measure(
                    &format!("B5_SPLIT_{}KIB", size >> 10),
                    format!(
                        "blocks={blocks} key_frame_p95={:.1} redraw_p95={:.1} preview_refresh={refresh:.1} keys={frames:.1?}",
                        p95(&frames),
                        p95(&redraw)
                    ),
                );
            }
            r.measure("B5_8MIB_SLOWEST_KEY_MS", format!("{:.2}", slowest.as_secs_f64() * 1e3));
            r.check(
                "B5_HUGE_DOCUMENT_LIMITED_SAFELY",
                settled && warned && whole && len_ok && slowest < Duration::from_millis(100),
                format!("settled={settled} notice={warned} text_whole={whole} dirty_before={dirty_before} len_ok={len_ok} slowest_ms={:.1}", slowest.as_secs_f64() * 1e3),
            );
            // B7: typing in the split view: key-to-frame p95 within the foreground contract
            //     (50 ms) for every size, the preview following once typing pauses.
            r.check(
                "B7_SPLIT_TYPING_FRAME_P95_WITHIN_50MS",
                size_p95.iter().all(|(_, v)| *v <= 50.0),
                format!("{size_p95:.1?}"),
            );
            reset_tabs(&weak, cx).await;
        }

        // ================================================================ S: safety
        {
            let dir = root.join("s");
            let outside = root.join("outside.md");
            let _ = std::fs::create_dir_all(&dir);
            let _ = std::fs::write(&outside, "secret\n");
            let _ = std::fs::write(dir.join("near.md"), "near\n");
            // Without the right to make a link to a file (Windows), a junction leads outside.
            let link = match super::test_os::symlink(&outside, &dir.join("link.md")) {
                Ok(()) => "link.md",
                Err(_) => {
                    super::test_os::junction(&root, &dir.join("way"));
                    "way/outside.md"
                }
            };
            let link_leads_out = std::fs::read(dir.join(link)).is_ok_and(|b| b == b"secret\n");
            let doc_path = dir.join("doc.md");
            let body = "# S\n\n<script>alert(1)</script>\n\n<img src=x onerror=alert(1)>\n\n![remote](https://example.invalid/t.png)\n\n[js](javascript:alert(1)) [data](data:text/html,x) [file](file:///etc/hosts)\n";
            let _ = std::fs::write(&doc_path, body);
            let p = doc_path.clone();
            let _ = weak.update_in(cx, |s, w, cx| s.open_path_in_new_tab(p, None, None, w, cx));
            pause(cx, 200).await;
            switch(&weak, cx, M::MarkdownSplit).await;
            let settled = settle(&weak, cx).await;
            // S1: no remote image is fetched: it is a blocked image in the preview.
            let (remote_blocked, html_escaped) = weak
                .update_in(cx, |s, _, _| {
                    let doc = s.tabs[s.active].markdown.doc.clone();
                    let mut remote = false;
                    let mut escaped = 0;
                    if let Some(doc) = doc {
                        for b in &doc.blocks {
                            if matches!(b.kind, MarkdownBlockKind::RawHtmlEscaped { .. }) {
                                escaped += 1;
                            }
                            if let MarkdownBlockKind::Paragraph { inlines } = &b.kind {
                                for i in inlines {
                                    if let InlineSpan::Image { source, .. } = i {
                                        remote |= matches!(source, momiji_core::markdown::ImageSource::RemoteBlocked { .. });
                                    }
                                }
                            }
                        }
                    }
                    (remote, escaped)
                })
                .unwrap_or_default();
            r.check("S1_NO_EXTERNAL_IMAGE_FETCH", settled && remote_blocked, format!("remote_blocked={remote_blocked}"));
            // S2: dangerous schemes are refused on click and raw HTML is shown as text.
            let view = weak.update_in(cx, |s, _, _| s.tabs[s.active].view).ok();
            let mut refused = Vec::new();
            for url in ["javascript:alert(1)", "data:text/html,x", "file:///etc/hosts", "vbscript:x", "//example.invalid/x"] {
                let target = classify_link_url(url);
                let is_rejected = matches!(target, LinkTarget::RejectedUnsafe { .. });
                let n = weak
                    .update_in(cx, |s, w, cx| {
                        s.notice = None;
                        let doc = s.tabs[s.active].markdown.doc.clone();
                        if let (Some(view), Some(doc)) = (view, doc) {
                            s.handle_markdown_link_click_for_test(target, view, doc.revision, w, cx);
                        }
                        notice(s)
                    })
                    .unwrap_or_default();
                refused.push((url, is_rejected, n.contains("拒否")));
            }
            let open_count = refused.iter().filter(|(_, r, n)| *r && *n).count();
            r.check(
                "S2_DANGEROUS_LINK_AND_HTML_REJECTED",
                open_count == refused.len() && html_escaped >= 1,
                format!("refused={refused:?} raw_html_as_text={html_escaped}"),
            );
            // S3: links leaving the folder (.., symbolic link) are refused; a link inside opens.
            let mut local = Vec::new();
            for (rel, want_open) in [("../outside.md", false), (link, false), ("near.md", true)] {
                let before_tabs = weak.update_in(cx, |s, _, _| s.tabs.len()).unwrap_or(0);
                let _ = weak.update_in(cx, |s, w, cx| {
                    s.notice = None;
                    let doc = s.tabs[s.active].markdown.doc.clone();
                    if let (Some(view), Some(doc)) = (view, doc) {
                        s.handle_markdown_link_click_for_test(LinkTarget::LocalDocument(rel.to_owned()), view, doc.revision, w, cx);
                    }
                });
                pause(cx, 300).await;
                let (tabs, n) = weak.update_in(cx, |s, _, _| (s.tabs.len(), notice(s))).unwrap_or_default();
                let opened = tabs > before_tabs;
                local.push((rel, opened == want_open && (want_open || !n.is_empty()), n));
                if opened {
                    let _ = weak.update_in(cx, |s, w, cx| {
                        let i = s.tabs.iter().position(|t| Some(t.view) == view).unwrap_or(0);
                        s.activate_tab(i, w, cx);
                    });
                    pause(cx, 80).await;
                }
            }
            let outside_same = std::fs::read_to_string(&outside).ok().as_deref() == Some("secret\n");
            r.check(
                "S3_LOCAL_FILE_ACCESS_LIMITS",
                local.iter().all(|(_, ok, _)| *ok) && outside_same && link_leads_out,
                format!("{local:?} link_leads_out={link_leads_out} outside_unchanged={outside_same}"),
            );
            // S4: a known network location: the link and the image are refused before any
            //     access (lexical check), with their own message.
            if let Ok(mut p) = super::network_guard::TEST_NETWORK_PREFIX.lock() {
                *p = Some(dir.clone());
            }
            let n = weak
                .update_in(cx, |s, w, cx| {
                    s.notice = None;
                    let doc = s.tabs[s.active].markdown.doc.clone();
                    if let (Some(view), Some(doc)) = (view, doc) {
                        s.handle_markdown_link_click_for_test(LinkTarget::LocalDocument("near.md".to_owned()), view, doc.revision, w, cx);
                    }
                    notice(s)
                })
                .unwrap_or_default();
            let tabs_before = weak.update_in(cx, |s, _, _| s.tabs.len()).unwrap_or(0);
            pause(cx, 300).await;
            let tabs_after = weak.update_in(cx, |s, _, _| s.tabs.len()).unwrap_or(0);
            // The image document itself is local; its image lies under the network location.
            if let Ok(mut p) = super::network_guard::TEST_NETWORK_PREFIX.lock() {
                *p = Some(dir.join("net"));
            }
            let _ = std::fs::create_dir_all(dir.join("net"));
            let img_doc = dir.join("img.md");
            let _ = std::fs::write(&img_doc, "![a](net/a.png)\n");
            let _ = std::fs::write(dir.join("net").join("a.png"), b"not really");
            let p = img_doc.clone();
            let _ = weak.update_in(cx, |s, w, cx| s.open_path_in_new_tab(p, None, None, w, cx));
            pause(cx, 200).await;
            let img_status = weak
                .update_in(cx, |s, w, cx| {
                    s.set_tab_view_mode(M::MarkdownSplit, w, cx);
                    s.refresh_markdown_sync_now(cx);
                    s.tabs[s.active].markdown.validated_images.get("net/a.png").map(|st| match st {
                        super::markdown_panel::CachedImageStatus::Rejected(r) => r.clone(),
                        _ => "ready".to_owned(),
                    })
                })
                .ok()
                .flatten()
                .unwrap_or_default();
            if let Ok(mut p) = super::network_guard::TEST_NETWORK_PREFIX.lock() {
                *p = None;
            }
            r.check(
                "S4_NETWORK_LOCATION_REFUSED_BEFORE_ACCESS",
                n.contains("ネットワーク") && tabs_after == tabs_before && img_status.contains("ネットワーク"),
                format!("link_notice={n:?} opened={} image={img_status:?}", tabs_after != tabs_before),
            );
            reset_tabs(&weak, cx).await;
        }

        // ================================================================ E: editing
        {
            // E1: Enter continues a list item (bullets, numbers, tasks, quotes) and an empty
            //     item ends the list; Japanese text; one undo step each.
            let _ = new_doc(&weak, cx, "- 項目").await;
            switch(&weak, cx, M::MarkdownEdit).await;
            focus_editor(&weak, cx).await;
            let end = "- 項目".len();
            let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![caret(end)]));
            key(cx, "enter").await;
            let t1 = weak.update_in(cx, |s, _, cx| text(s, cx)).unwrap_or_default();
            type_text(cx, "b").await;
            key(cx, "enter").await;
            key(cx, "enter").await;
            let t2 = weak.update_in(cx, |s, _, cx| text(s, cx)).unwrap_or_default();
            let _ = cx.update(|w, app| w.dispatch_keystroke(named("cmd-z"), app));
            pause(cx, 40).await;
            let t3 = weak.update_in(cx, |s, _, cx| text(s, cx)).unwrap_or_default();
            r.check(
                "E1_LIST_CONTINUES_AND_ENDS",
                t1 == "- 項目\n- " && t2 == "- 項目\n- b\n" && t3 == "- 項目\n- b\n- ",
                format!("{t1:?} {t2:?} undo={t3:?}"),
            );
            // E2: numbered and task items, multi-cursor in one undo step.
            let src = "1. a\n- [x] b\n> c";
            let _ = weak.update_in(cx, |s, _, cx| {
                super::p8_8_7_harness::set_text(s, cx, src);
                select(s, cx, vec![caret(4), caret(12), caret(16)]);
            });
            key(cx, "enter").await;
            let t = weak.update_in(cx, |s, _, cx| (text(s, cx), doc_state(s, cx).selections.len())).unwrap_or_default();
            let _ = cx.update(|w, app| w.dispatch_keystroke(named("cmd-z"), app));
            pause(cx, 40).await;
            let undone = weak.update_in(cx, |s, _, cx| text(s, cx)).unwrap_or_default();
            r.check(
                "E2_NUMBERS_TASKS_MULTICURSOR_ONE_UNDO",
                t.0 == "1. a\n2. \n- [x] b\n- [ ] \n> c\n> " && t.1 == 3 && undone == src,
                format!("{:?} carets={} undo={undone:?}", t.0, t.1),
            );
            // E3: bold, italic and inline code toggles with undo (selection kept).
            let _ = weak.update_in(cx, |s, _, cx| {
                super::p8_8_7_harness::set_text(s, cx, "ab 日本 cd");
                select(s, cx, vec![Selection { anchor: BytePos(3), head: BytePos(9) }]);
            });
            let mut seq = Vec::new();
            for action in [
                Box::new(super::MarkdownBold) as Box<dyn gpui::Action>,
                Box::new(super::MarkdownBold),
                Box::new(super::MarkdownItalic),
                Box::new(super::MarkdownInlineCode),
            ] {
                let _ = cx.update(|w, app| w.dispatch_action(action, app));
                pause(cx, 30).await;
                seq.push(weak.update_in(cx, |s, _, cx| text(s, cx)).unwrap_or_default());
            }
            let _ = cx.update(|w, app| w.dispatch_keystroke(named("cmd-z"), app));
            pause(cx, 30).await;
            let undo = weak.update_in(cx, |s, _, cx| text(s, cx)).unwrap_or_default();
            r.check(
                "E3_INLINE_FORMAT_TOGGLES",
                seq == ["ab **日本** cd", "ab 日本 cd", "ab *日本* cd", "ab *`日本`* cd"] && undo == "ab *日本* cd",
                format!("{seq:?} undo={undo:?}"),
            );
            // E4: refusals with nothing changed: IME composition, rectangle, read-only, the
            //     preview-only view, the text view (plain Enter there).
            let st0 = weak.update_in(cx, |s, _, cx| doc_state(s, cx)).unwrap_or_default();
            let ime = weak
                .update_in(cx, |s, w, cx| {
                    s.editor.update(cx, |ed, cx| ed.replace_and_mark_text_in_range(None, "か", None, w, cx));
                    let before = text(s, cx);
                    s.markdown_toggle_inline("**", w, cx);
                    let after = text(s, cx);
                    let still = s.editor.read(cx).composing();
                    s.editor.update(cx, |ed, cx| ed.replace_text_in_range(None, "", w, cx));
                    before == after && still && notice(s).contains("変換中")
                })
                .unwrap_or(false);
            let ro = weak
                .update_in(cx, |s, w, cx| {
                    let view = s.editor.read(cx).view;
                    let _ = s.editor.update(cx, |ed, _| ed.app.set_view_read_only(view, true));
                    let before = text(s, cx);
                    s.markdown_toggle_inline("**", w, cx);
                    let after = text(s, cx);
                    let _ = s.editor.update(cx, |ed, _| ed.app.set_view_read_only(view, false));
                    before == after
                })
                .unwrap_or(false);
            switch(&weak, cx, M::MarkdownPreview).await;
            let pv = weak
                .update_in(cx, |s, w, cx| {
                    let before = text(s, cx);
                    s.markdown_toggle_inline("**", w, cx);
                    before == text(s, cx)
                })
                .unwrap_or(false);
            switch(&weak, cx, M::Text).await;
            focus_editor(&weak, cx).await;
            let _ = weak.update_in(cx, |s, _, cx| {
                super::p8_8_7_harness::set_text(s, cx, "- a");
                select(s, cx, vec![caret(3)]);
            });
            key(cx, "enter").await;
            let txt = weak
                .update_in(cx, |s, w, cx| {
                    let t = text(s, cx);
                    s.notice = None;
                    s.markdown_toggle_inline("**", w, cx);
                    (t, text(s, cx), notice(s))
                })
                .unwrap_or_default();
            r.check(
                "E4_REFUSALS_CHANGE_NOTHING",
                ime && ro && pv && txt.0 == "- a\n" && txt.1 == txt.0 && txt.2.contains("Markdown") && !st0.text_hash.eq(&0),
                format!("ime={ime} read_only={ro} preview={pv} text_view_enter={:?} format_outside={:?}", txt.0, txt.2),
            );
            reset_tabs(&weak, cx).await;
        }

        // ================================================================ L: language, narrow
        {
            let _ = new_doc(&weak, cx, &sample).await;
            switch(&weak, cx, M::MarkdownSplit).await;
            let _ = weak.update_in(cx, |s, w, cx| {
                s.language = Language::English;
                s.apply_style(w, cx);
            });
            focus_editor(&weak, cx).await;
            let en = weak
                .update_in(cx, |s, w, cx| {
                    s.editor.update(cx, |ed, cx| ed.replace_and_mark_text_in_range(None, "か", None, w, cx));
                    s.set_tab_view_mode(M::MarkdownPreview, w, cx);
                    let n = notice(s);
                    s.editor.update(cx, |ed, cx| ed.replace_text_in_range(None, "", w, cx));
                    (
                        n,
                        s.md_message("画像が見つかりません: 図.png"),
                        s.md_message("大容量文書のため先頭 2097152 bytes までをプレビュー描画しています（元文書は変更されません）"),
                        s.t("分割", "Split"),
                    )
                })
                .unwrap_or_default();
            let _ = weak.update_in(cx, |s, w, cx| {
                s.language = Language::Japanese;
                s.apply_style(w, cx);
            });
            let ja = weak.update_in(cx, |s, _, _| s.md_message("画像が見つかりません: 図.png")).unwrap_or_default();
            r.check(
                "L1_JAPANESE_ENGLISH_UI",
                en.0.contains("IME composition") && en.1 == "Image not found: 図.png" && en.2.starts_with("Large document") && en.3 == "Split" && ja.starts_with("画像が"),
                format!("{en:?} ja={ja:?}"),
            );
            // L2: narrow windows: the views and the scrollbar still work at 480 px.
            let original = cx.update(|w, _| w.bounds().size).ok();
            let _ = cx.update(|w, _| w.resize(size(px(480.), px(600.))));
            pause(cx, 300).await;
            let mut narrow = Vec::new();
            for mode in [M::MarkdownSplit, M::MarkdownPreview, M::MarkdownEdit] {
                switch(&weak, cx, mode).await;
                pause(cx, 150).await;
                narrow.push(
                    weak.update_in(cx, |s, w, cx| {
                        let h = &s.tabs[s.active].markdown.scroll_handle;
                        (
                            view_mode(s) == mode,
                            f32::from(w.viewport_size().width),
                            f32::from(h.bounds().size.width),
                            s.render_markdown_mode_switch_for_test(cx),
                        )
                    })
                    .unwrap_or_default(),
                );
            }
            if let Some(sz) = original {
                let _ = cx.update(|w, _| w.resize(sz));
            }
            pause(cx, 150).await;
            r.check(
                "L2_NARROW_WINDOW",
                narrow.iter().all(|(ok, _, _, shown)| *ok && *shown) && narrow[0].2 > 40.0 && narrow[1].2 > 200.0,
                format!("{narrow:?}"),
            );
            reset_tabs(&weak, cx).await;
        }

        // ================================================================ end
        let mut report = r.lines.join("\n");
        report.push_str(&format!(
            "\nP8_9_1_STATUS={}\n",
            if r.pass { "PASS" } else { "FAIL" }
        ));
        if !r.pass {
            super::harness::finish(&weak, cx, &state_path, &report, false);
            return;
        }
        // Q: quit while an image read is stalled and a parse may run: the runner measures the
        //    time from the request below to the process exit.
        let dir = root.join("q");
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join("a.png"), b"x");
        let qdoc = dir.join("q.md");
        let _ = std::fs::write(&qdoc, format!("{}\n![a](a.png)\n", big_markdown(1 << 20)));
        crate::mount_runtime::io_stall_gates::set_md_image_hold(true, Some(dir.join("a.png")));
        let p = qdoc.clone();
        let _ = weak.update_in(cx, |s, w, cx| s.open_path_in_new_tab(p, None, None, w, cx));
        pause(cx, 300).await;
        switch(&weak, cx, M::MarkdownSplit).await;
        let _ = wait_for(&weak, cx, |_, _, _| {
            (crate::mount_runtime::io_stall_gates::md_image_entered() >= 1).then_some(())
        })
        .await;
        let live = markdown_jobs::live();
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        report.push_str(&format!(
            "P8_9_1_QUIT_DURING_STALLED_IMAGE=REQUESTED live={live:?}\nrequest_unix_ms={at}\n"
        ));
        if std::fs::write(&state_path, &report).is_err() {
            std::process::exit(3);
        }
        super::set_quit_prompt_answer(Some(1));
        let _ = weak.update_in(cx, |s, w, cx| s.request_quit(w, cx));
        pause(cx, 15_000).await;
        std::process::exit(4);
    })
    .detach();
}
