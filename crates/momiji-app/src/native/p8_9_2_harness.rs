// SPDX-License-Identifier: Apache-2.0
//! Phase 8-9-2 GUI harness (`--p8-9-2-verify <state>`, gui-test builds only).
//!
//! K: the outline tree by keyboard (↑↓, Home/End, PageUp/PageDown, the new key commands) and
//!    the rows it builds (only those of the tree area).
//! B: the tree's scrollbar (track click, thumb drag) and the wheel.
//! T: the tree's scroll position and the editor's view are kept across a tab switch
//!    (R1-IA-04); an explicit move still shows the caret.
//! D: drag and drop: the drop position inside a row (D-1), the drag threshold and a release
//!    outside the pane (D-2), a refused drop keeps the expand state (D-3), the moved item is
//!    the selected one (D-4); one undo step restores the document.
//! A: adding an item to a large outline selects the new item (D-5); a plain-text outline's
//!    new item gets a title and is renamed (D-6).
//! S: title search shows "n / m" and expands collapsed parents.
//! U: untitled tabs follow the UI language (R1-IA-05).
//! I: a structure edit during an IME composition is refused.
//! P: outlines of 100 to 10,000 items: open, keys, scroll, expand, move, search, undo, RSS.
//! IA01 (Phase 8-9-2-R1): what a drag opens by resting on an item closes again when the drag
//!    is cancelled (Escape, release outside, button no longer held), refused, ended by a tab
//!    switch or a new parse, or applied; the dragged item's own descendants do not open; the
//!    user's own expand choices are kept. The hover time comes from a harness clock.
//!    K delivers real `NSEvent`s through AppKit and GPUI (`os_events`), with the real 500 ms.
//! IA02 (Phase 8-9-2-R1): a pane resize ends on a move with no button held and on a tab switch.
//!
//! Every check prints `P8_9_2_<id>=PASS|FAIL`; the state file ends with
//! `P8_9_2_STATUS=PASS|FAIL` (the battery requires PASS and a zero exit).

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui::{
    AsyncWindowContext, Context, EntityInputHandler, Modifiers, MouseButton, MouseMoveEvent,
    Pixels, Point, ScrollDelta, WeakEntity, Window, point, px,
};
use momiji_core::{BytePos, LineIndex};

use crate::{CommandArgs, CommandId};

use super::Shell;
use super::a6_harness::wait_for;
use super::outline_panel::{DropZone, TabViewMode as M};
use super::p8_8_7_harness::{caret, new_doc, pause, reset_tabs, select, text};
use crate::settings::Language;

#[cfg_attr(windows, path = "os_events_windows.rs")]
#[cfg_attr(not(windows), path = "os_events.rs")]
mod os_events;

const ROW: f32 = 24.0;

struct Report {
    lines: Vec<String>,
    pass: bool,
    state_path: PathBuf,
}

impl Report {
    fn check(&mut self, id: &str, ok: bool, detail: String) {
        self.pass &= ok;
        self.lines.push(format!(
            "P8_9_2_{id}={} {detail}",
            if ok { "PASS" } else { "FAIL" }
        ));
        let partial = self.state_path.with_file_name("fixture.partial");
        let _ = std::fs::write(partial, self.lines.join("\n"));
    }

    fn measure(&mut self, id: &str, value: String) {
        self.lines.push(format!("P8_9_2_MEASURE_{id}={value}"));
    }
}

use super::test_os::rss_mib;

fn p95(v: &[f64]) -> f64 {
    let mut v = v.to_vec();
    v.sort_by(|a, b| a.total_cmp(b));
    v.get(((v.len() as f64 * 0.95).ceil() as usize).saturating_sub(1))
        .copied()
        .unwrap_or(0.0)
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

/// Undo depth, redo depth and dirty flag of the shown view.
fn history(s: &Shell, cx: &Context<Shell>) -> (usize, usize, bool) {
    let ed = s.editor.read(cx);
    ed.app
        .view_state(ed.view)
        .map(|st| (st.undo_depth, st.redo_depth, st.dirty))
        .unwrap_or_default()
}

/// Titles of the tree in document order.
fn titles(s: &Shell) -> Vec<String> {
    s.outline
        .tree
        .nodes
        .iter()
        .map(|n| n.title.clone())
        .collect()
}

fn selected_title(s: &Shell) -> Option<String> {
    let idx = s.outline.tree.find_by_id(s.outline.selected_id?)?;
    Some(s.outline.tree.nodes[idx].title.clone())
}

fn title_index(s: &Shell, title: &str) -> Option<usize> {
    s.outline.tree.nodes.iter().position(|n| n.title == title)
}

/// Position of the selected item in the visible rows, and the visible count.
fn selected_row(s: &Shell) -> (Option<usize>, usize) {
    let visible = s.outline.tree.visible_indices(&s.outline.collapsed);
    let sel = s.outline.selected_id;
    (
        visible
            .iter()
            .position(|&i| Some(s.outline.tree.nodes[i].id) == sel),
        visible.len(),
    )
}

/// A point `y_in` pixels below the top of visible row `slot` (counted from the first row
/// shown), 40 px into the row.
fn row_point(s: &Shell, slot: usize, y_in: f32) -> Point<Pixels> {
    let b = s.outline.rows_handle.bounds();
    point(
        b.origin.x + px(40.0),
        b.origin.y + px(slot as f32 * ROW + y_in),
    )
}

/// A pointer event for the simulated tree (GPUI 0.2.2 gives an application no way to inject a
/// `PlatformInput`: `Window::dispatch_event` returns a private type).
#[derive(Clone, Copy, Debug)]
enum Ev {
    Down(Point<Pixels>),
    Move(Point<Pixels>, bool),
    Up(Point<Pixels>),
    Wheel(Point<Pixels>, f32),
    /// Phase 8-9-2-R1: the harness clock moves on by this many ms (nothing is waited for).
    Wait(u64),
}

thread_local! {
    /// Phase 8-9-2-R1: the time hover events are delivered at. It starts at the first use and
    /// only `Ev::Wait` moves it, so a hover's 500 ms do not depend on how fast the run is.
    static HOVER_NOW: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

fn hover_now() -> Instant {
    HOVER_NOW.with(|c| {
        let t = c.get().unwrap_or_else(Instant::now);
        c.set(Some(t));
        t
    })
}

fn hover_wait(ms: u64) {
    HOVER_NOW.with(|c| {
        let t = c.get().unwrap_or_else(Instant::now);
        c.set(Some(t + Duration::from_millis(ms)));
    });
}

fn down_at(at: Point<Pixels>) -> Ev {
    Ev::Down(at)
}

fn move_to(at: Point<Pixels>, pressed: bool) -> Ev {
    Ev::Move(at, pressed)
}

fn up_at(at: Point<Pixels>) -> Ev {
    Ev::Up(at)
}

/// What the drawn tree has at `p`, as the window's hit test of the last frame finds it: a row
/// (its slot and node), the root-end strip, the scrollbar, elsewhere on the pane, or outside.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Hit {
    Row(usize, usize),
    RootStrip,
    Scrollbar,
    Pane,
    Outside,
}

fn hit(s: &Shell, p: Point<Pixels>) -> Hit {
    let b = s.outline.rows_handle.bounds();
    let (x, y) = (f32::from(p.x), f32::from(p.y));
    let left = f32::from(b.origin.x);
    let top = f32::from(b.origin.y);
    let right = left + f32::from(b.size.width);
    let bottom = top + f32::from(b.size.height);
    let bar = super::editor::scrollbar::THICKNESS;
    if x < left - 2.0 || x > right + bar + 4.0 {
        return Hit::Outside;
    }
    if x >= right && x < right + bar && y >= top && y < bottom {
        return Hit::Scrollbar;
    }
    if x >= left && x < right && y >= top && y < bottom {
        let visible = s.outline.tree.visible_indices(&s.outline.collapsed);
        let rows = s.outline_tree_rows();
        let start = s
            .outline
            .scroll_offset
            .min(visible.len().saturating_sub(rows));
        let slot = ((y - top) / ROW) as usize;
        return match visible.get(start + slot) {
            Some(&idx) => Hit::Row(slot, idx),
            None => Hit::Pane,
        };
    }
    if s.outline.dragging_id.is_some() && y >= bottom && y < bottom + 22.0 && x < right + bar {
        return Hit::RootStrip;
    }
    Hit::Pane
}

/// Delivers `ev` to the listeners the drawn tree has under the pointer, children before the
/// pane (GPUI's bubble order), calling the same methods as those listeners.
fn simulate(s: &mut Shell, ev: Ev, w: &mut Window, cx: &mut Context<Shell>) {
    match ev {
        Ev::Down(p) => match hit(s, p) {
            Hit::Scrollbar => s.outline_scrollbar_press(f32::from(p.y), cx),
            Hit::Row(_, idx) => {
                let id = s.outline.tree.nodes[idx].id;
                s.outline_row_pressed(id, p, w, cx);
            }
            _ => {}
        },
        Ev::Move(p, pressed) => {
            let h = hit(s, p);
            match h {
                Hit::Row(slot, idx) => s.outline_row_hovered_at(idx, slot, p, hover_now(), cx),
                Hit::RootStrip => s.outline_root_strip_hovered(cx),
                _ => {}
            }
            if h != Hit::Outside {
                s.outline_resize_to(f32::from(p.x), pressed, cx);
                s.outline_pointer_moved(
                    &MouseMoveEvent {
                        position: p,
                        pressed_button: pressed.then_some(MouseButton::Left),
                        modifiers: Modifiers::default(),
                    },
                    cx,
                );
            }
            // The shell's root listener sees every move in the window.
            s.outline_resize_to(f32::from(p.x), pressed, cx);
            s.outline_root_pointer_moved(p);
        }
        Ev::Up(p) => {
            match hit(s, p) {
                Hit::Row(..) | Hit::RootStrip => {
                    s.outline_drop_released(w, cx);
                    s.outline_pane_released(w, cx);
                }
                Hit::Outside => s.outline_released_outside(cx),
                _ => s.outline_pane_released(w, cx),
            }
            // The shell's root listener sees every release in the window.
            s.outline_resize_end(cx);
        }
        Ev::Wheel(p, lines) => {
            if hit(s, p) != Hit::Outside {
                s.outline_tree_wheel(ScrollDelta::Lines(point(0.0, lines)), cx);
            }
        }
        Ev::Wait(ms) => hover_wait(ms),
    }
}

/// Phase 8-9-2-R1: a point `y_in` px into the row of the item titled `title`, if it is shown.
fn title_point(s: &Shell, title: &str, y_in: f32) -> Option<Point<Pixels>> {
    let idx = title_index(s, title)?;
    let visible = s.outline.tree.visible_indices(&s.outline.collapsed);
    let rows = s.outline_tree_rows();
    let start = s
        .outline
        .scroll_offset
        .min(visible.len().saturating_sub(rows));
    let pos = visible.iter().position(|&i| i == idx)?;
    pos.checked_sub(start)
        .filter(|slot| *slot < rows)
        .map(|slot| row_point(s, slot, y_in))
}

/// Phase 8-9-2-R1: collapses exactly the items titled `list` (all others open), tree at the top.
fn set_collapsed(s: &mut Shell, list: &[&str], cx: &mut Context<Shell>) {
    s.outline.collapsed.clear();
    for t in list {
        if let Some(i) = title_index(s, t) {
            let id = s.outline.tree.nodes[i].id;
            s.outline.collapsed.insert(id);
        }
    }
    s.outline_scroll_to(0.0, cx);
    cx.notify();
}

/// Phase 8-9-2-R1: titles of the collapsed items, sorted.
fn collapsed_titles(s: &Shell) -> Vec<String> {
    let mut v: Vec<String> = s
        .outline
        .tree
        .nodes
        .iter()
        .filter(|n| s.outline.collapsed.contains(&n.id))
        .map(|n| n.title.clone())
        .collect();
    v.sort();
    v
}

/// Phase 8-9-2-R1: no drag state is left (drag, target, hover wait, opened items, press).
fn drag_state_clear(s: &Shell) -> bool {
    s.outline.dragging_id.is_none()
        && s.outline.drop_target.is_none()
        && !s.outline.drop_to_root_end
        && s.outline.hover_expand_id.is_none()
        && s.outline.drag_expanded.is_empty()
        && s.outline.press.is_none()
}

/// Phase 8-9-2-R1: presses `src`, drags it past the threshold and rests on each of `hovers`
/// for 600 ms of the harness clock (a move onto the row, `Ev::Wait(600)`, another move on it).
/// False when a row is not shown or no drag is running at the end.
fn drag_and_rest(
    s: &mut Shell,
    src: &str,
    hovers: &[&str],
    w: &mut Window,
    cx: &mut Context<Shell>,
) -> bool {
    let Some(p) = title_point(s, src, 12.0) else {
        return false;
    };
    // A press on the same item within 400 ms of the last one renames it (a double click): the
    // scenarios run faster than that, so each drag starts from a first click.
    s.outline.last_click = None;
    s.outline.renaming_id = None;
    simulate(s, down_at(p), w, cx);
    simulate(s, move_to(p + point(px(0.0), px(5.0)), true), w, cx);
    for t in hovers {
        let Some(q) = title_point(s, t, 11.0) else {
            return false;
        };
        simulate(s, move_to(q, true), w, cx);
        simulate(s, Ev::Wait(600), w, cx);
        let Some(q) = title_point(s, t, 12.0) else {
            return false;
        };
        simulate(s, move_to(q, true), w, cx);
    }
    s.outline.dragging_id.is_some()
}

/// Delivers `events` in one update (no real pointer event of the OS can come in between),
/// reading the shell after each one with `probe`.
fn input<T>(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    events: Vec<Ev>,
    probe: impl Fn(&Shell, &Context<Shell>) -> T,
) -> Vec<T> {
    weak.update_in(cx, |s, w, cx| {
        let mut out = Vec::new();
        for e in events {
            simulate(s, e, w, cx);
            out.push(probe(s, cx));
        }
        out
    })
    .unwrap_or_default()
}

async fn key(cx: &mut AsyncWindowContext, k: &str) -> Duration {
    let took = cx
        .update(|w, app| {
            let started = Instant::now();
            w.dispatch_keystroke(super::test_os::key(k), app);
            started.elapsed()
        })
        .unwrap_or(Duration::MAX);
    pause(cx, 15).await;
    took
}

/// Phase 8-9-2-R1: posts a real left-button event at `p` (window coordinates, y down).
async fn os_mouse(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    kind: os_events::Mouse,
    p: Point<Pixels>,
) -> bool {
    let posted = weak
        .update_in(cx, |_, w, _| {
            let height = f32::from(w.viewport_size().height);
            os_events::post_mouse(
                kind,
                f64::from(f32::from(p.x)),
                f64::from(height - f32::from(p.y)),
            )
        })
        .unwrap_or(false);
    pause(cx, 60).await;
    posted
}

/// How `os_drag` ends a drag.
#[derive(Clone, Copy, Debug)]
enum OsEnd {
    /// Escape, 700 ms more on the same row with the button held, released over the body.
    EscapeThenBody,
    /// Escape, then released over the row of B.
    EscapeThenRow,
    /// Released over the body without Escape.
    Body,
}

/// Phase 8-9-2-R1: drags E onto the collapsed A with real events, rests there until A opens by
/// the real clock, and ends the drag as `end` says. Returns whether every event was posted, the
/// collapsed items while A was open, those right after Escape, those at the end, and whether
/// no drag state is left.
async fn os_drag(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    end: OsEnd,
) -> (bool, Vec<String>, Vec<String>, Vec<String>, bool) {
    use os_events::{Mouse, post_escape};
    let at = weak
        .update_in(cx, |s, w, cx| {
            w.activate_window();
            s.outline.last_click = None;
            set_collapsed(s, &["A", "B", "C"], cx);
            let rb = s.outline.rows_handle.bounds();
            let body = point(
                rb.origin.x + rb.size.width + px(300.0),
                rb.origin.y + px(60.0),
            );
            Some((title_point(s, "E", 12.0)?, title_point(s, "A", 12.0)?, body))
        })
        .ok()
        .flatten();
    let Some((from, onto, body)) = at else {
        return Default::default();
    };
    pause(cx, 120).await;
    let mut posted = os_mouse(weak, cx, Mouse::Down, from).await;
    posted &= os_mouse(weak, cx, Mouse::Dragged, from - point(px(0.0), px(6.0))).await;
    posted &= os_mouse(weak, cx, Mouse::Dragged, onto).await;
    pause(cx, 560).await;
    posted &= os_mouse(weak, cx, Mouse::Dragged, onto + point(px(1.0), px(0.0))).await;
    let shown = |s: &mut Shell, _: &mut Window, _: &mut Context<Shell>| collapsed_titles(s);
    let during = weak.update_in(cx, shown).unwrap_or_default();
    let mut escaped = Vec::new();
    if !matches!(end, OsEnd::Body) {
        posted &= weak.update_in(cx, |_, _, _| post_escape()).unwrap_or(false);
        pause(cx, 60).await;
        escaped = weak.update_in(cx, shown).unwrap_or_default();
    }
    let release = match end {
        OsEnd::EscapeThenBody => {
            posted &= os_mouse(weak, cx, Mouse::Dragged, onto).await;
            pause(cx, 700).await;
            body
        }
        OsEnd::EscapeThenRow => weak
            .update_in(cx, |s, _, _| title_point(s, "B", 12.0))
            .ok()
            .flatten()
            .unwrap_or(body),
        OsEnd::Body => body,
    };
    posted &= os_mouse(weak, cx, Mouse::Dragged, release).await;
    posted &= os_mouse(weak, cx, Mouse::Up, release).await;
    let (after, clear) = weak
        .update_in(cx, |s, _, _| (collapsed_titles(s), drag_state_clear(s)))
        .unwrap_or_default();
    (posted, during, escaped, after, clear)
}

async fn focus_tree(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) {
    let _ = weak.update_in(cx, |s, w, cx| {
        s.outline.pane_visible = true;
        s.outline.tree_focus.focus(w);
        cx.notify();
    });
    pause(cx, 40).await;
}

/// Time from a key to the next rendered frame, in ms.
async fn frame_ms(cx: &mut AsyncWindowContext, k: &str) -> f64 {
    let seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = seen.clone();
    let _ = cx.update(|w, _| {
        w.on_next_frame(move |_, _| flag.store(true, std::sync::atomic::Ordering::SeqCst))
    });
    let started = Instant::now();
    let _ = cx.update(|w, app| w.dispatch_keystroke(super::test_os::key(k), app));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !seen.load(std::sync::atomic::Ordering::SeqCst) && Instant::now() < deadline {
        cx.background_executor()
            .timer(Duration::from_micros(500))
            .await;
    }
    let took = ms(started.elapsed());
    pause(cx, 20).await;
    took
}

/// Opens `t` in a new tab in the outline view and waits for its `items` items.
async fn open_outline(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    t: &str,
    items: usize,
) -> Option<f64> {
    let _ = new_doc(weak, cx, t).await;
    let started = Instant::now();
    let _ = weak.update_in(cx, |s, w, cx| {
        s.set_tab_view_mode(M::Outline, w, cx);
        s.outline.pane_visible = true;
    });
    let ok = wait_for(weak, cx, |s, _, _| {
        (s.outline.tree.nodes.len() == items).then_some(())
    })
    .await;
    let took = ms(started.elapsed());
    pause(cx, 80).await;
    ok.map(|_| took)
}

/// Selects the item titled `title` in the tree (no focus change).
fn select_title(s: &mut Shell, title: &str, w: &mut Window, cx: &mut Context<Shell>) -> bool {
    let Some(idx) = title_index(s, title) else {
        return false;
    };
    let id = s.outline.tree.nodes[idx].id;
    s.select_outline_node(id, false, w, cx);
    true
}

fn flat(n: usize, body: &str) -> String {
    let mut t = String::new();
    for i in 0..n {
        t.push_str(&format!("# Item {i:05}\n{body}\n"));
    }
    t
}

/// Chapters of 1 + 4 sections of 1 + 4 subsections (21 items each), `n` items in all.
fn nested(n: usize) -> String {
    let mut t = String::new();
    let mut count = 0;
    let mut c = 0;
    'outer: loop {
        t.push_str(&format!("# 第{c}章 Chapter {c}\n本文 body {c}\n"));
        count += 1;
        if count == n {
            break;
        }
        for s in 0..4 {
            t.push_str(&format!("## 節 {c}.{s}\n本文\n"));
            count += 1;
            if count == n {
                break 'outer;
            }
            for u in 0..4 {
                t.push_str(&format!("### 項 {c}.{s}.{u}\n本文\n"));
                count += 1;
                if count == n {
                    break 'outer;
                }
            }
        }
        c += 1;
    }
    t
}

/// Chains of levels 1..=5 repeated, `n` items (one below the maximum level, so that the demote
/// measured below stays within it: a demote past level 6 is refused by design).
fn deep(n: usize) -> String {
    let mut t = String::new();
    for i in 0..n {
        let level = i % 5 + 1;
        t.push_str(&format!(
            "{} Deep {i} level {level}\nbody\n",
            "#".repeat(level)
        ));
    }
    t
}

fn long_titles(n: usize) -> String {
    let long = "とても長い見出しの例です😀絵文字と日本語と English words ".repeat(8);
    let mut t = String::new();
    for i in 0..n {
        t.push_str(&format!("# {i:04} {long}\n本文\n"));
    }
    t
}

pub(super) fn run(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    cx.spawn_in(window, async move |weak, cx| {
        let mut r = Report {
            lines: Vec::new(),
            pass: true,
            state_path: state_path.clone(),
        };
        let _ = weak.update_in(cx, |s, w, cx| {
            s.language = Language::Japanese;
            s.apply_style(w, cx);
        });
        reset_tabs(&weak, cx).await;

        // ---- K1: Home/End/PageUp/PageDown/↑↓ select the right row and keep it in view.
        let opened = open_outline(&weak, cx, &flat(200, "body"), 200).await;
        focus_tree(&weak, cx).await;
        let _ = weak.update_in(cx, |s, w, cx| select_title(s, "Item 00000", w, cx));
        let mut k1 = Vec::new();
        for k in ["end", "home", "pagedown", "down", "pageup", "up", "end", "pageup"] {
            key(cx, k).await;
            k1.push(
                weak.update_in(cx, |s, _, _| {
                    let (pos, total) = selected_row(s);
                    let rows = s.outline_tree_rows();
                    let scroll = s.outline.scroll_offset;
                    (k, pos, total, rows, scroll)
                })
                .unwrap_or_default(),
            );
        }
        let rows = k1.first().map_or(0, |x| x.3);
        let page = rows.saturating_sub(1).max(1);
        let expect = [
            199,
            0,
            page,
            page + 1,
            1,
            0,
            199,
            199 - page,
        ];
        let in_view = k1.iter().all(|&(_, pos, _, rows, scroll)| {
            pos.is_some_and(|p| p >= scroll && p < scroll + rows)
        });
        let positions: Vec<Option<usize>> = k1.iter().map(|x| x.1).collect();
        r.check(
            "K1_TREE_HOME_END_PAGE_KEYS_SELECT_AND_SHOW",
            opened.is_some()
                && rows > 1
                && positions == expect.iter().map(|&p| Some(p)).collect::<Vec<_>>()
                && in_view,
            format!("rows={rows} positions={positions:?} expect={expect:?} in_view={in_view}"),
        );

        // ---- K2: the rows built follow the tree area's height (not a fixed 36).
        let k2 = weak
            .update_in(cx, |s, _, _| {
                let h = f32::from(s.outline.rows_handle.bounds().size.height);
                (h, s.outline.rows_used.get(), s.outline_tree_rows())
            })
            .unwrap_or_default();
        r.check(
            "K2_ROWS_FOLLOW_TREE_HEIGHT",
            k2.0 > 0.0 && k2.1 == ((k2.0 / ROW).floor() as usize).max(1) && k2.1 == k2.2,
            format!("height={:.1} rows_used={} rows={}", k2.0, k2.1, k2.2),
        );

        // ---- B1/B2/B3: scrollbar track click pages, thumb drag reaches the end, wheel scrolls.
        let _ = weak.update_in(cx, |s, w, cx| {
            select_title(s, "Item 00000", w, cx);
            s.outline_scroll_to(0.0, cx);
        });
        pause(cx, 80).await;
        let track = weak
            .update_in(cx, |s, _, _| {
                let b = s.outline.rows_handle.bounds();
                let x = b.origin.x + b.size.width + px(super::editor::scrollbar::THICKNESS / 2.0);
                (x, b.origin.y, b.origin.y + b.size.height)
            })
            .unwrap_or((px(0.), px(0.), px(0.)));
        let b1 = input(
            &weak,
            cx,
            vec![down_at(point(track.0, track.2 - px(3.0))), up_at(point(track.0, track.2 - px(3.0)))],
            |s, _| s.outline.scroll_offset,
        );
        let b1_offset = b1.first().copied().unwrap_or(0);
        r.check(
            "B1_SCROLLBAR_TRACK_CLICK_PAGES",
            b1_offset == page,
            format!("offset={b1_offset} expect={page}"),
        );
        pause(cx, 80).await;
        let thumb_center = weak
            .update_in(cx, |s, _, _| {
                let total = s.outline.tree.visible_indices(&s.outline.collapsed).len();
                let h = f32::from(track.2 - track.1);
                s.outline_scroll_metrics(total)
                    .thumb(h)
                    .map(|(top, len)| track.1 + px(top + len / 2.0))
            })
            .ok()
            .flatten()
            .unwrap_or(track.1);
        let b2 = input(
            &weak,
            cx,
            vec![
                down_at(point(track.0, thumb_center)),
                move_to(point(track.0, track.2 - px(1.0)), true),
                up_at(point(track.0, track.2 - px(1.0))),
            ],
            |s, _| {
                let total = s.outline.tree.visible_indices(&s.outline.collapsed).len();
                (s.outline.scroll_offset, total.saturating_sub(s.outline_tree_rows()), s.outline.tree_scrollbar_grab.is_some())
            },
        );
        let b2_end = b2.get(1).copied().unwrap_or_default();
        let b2_released = b2.get(2).is_some_and(|x| !x.2);
        r.check(
            "B2_SCROLLBAR_THUMB_DRAG_REACHES_END",
            b2_end.0 == b2_end.1 && b2_end.1 > 0 && b2_released,
            format!("offset={} max={} grab_cleared={b2_released}", b2_end.0, b2_end.1),
        );
        let _ = weak.update_in(cx, |s, _, cx| s.outline_scroll_to(10.0, cx));
        pause(cx, 60).await;
        let at = weak
            .update_in(cx, |s, _, _| row_point(s, 2, 12.0))
            .unwrap_or_default();
        let b3 = input(
            &weak,
            cx,
            vec![Ev::Wheel(at, -1.0)],
            |s, _| s.outline.scroll_offset,
        );
        r.check(
            "B3_WHEEL_SCROLLS_TREE",
            b3.first() == Some(&12),
            format!("offset={:?} expect=12", b3.first()),
        );

        // ---- B4 (self-review M-1): a stored position above the largest one (as after a
        //      collapse, a delete, a taller pane or another tab's position) does not swallow
        //      the wheel: one step up moves the tree at once.
        let b4_pre = weak
            .update_in(cx, |s, _, cx| {
                let total = s.outline.tree.visible_indices(&s.outline.collapsed).len();
                let max = total.saturating_sub(s.outline_tree_rows());
                s.outline.scroll_offset = max + 20;
                cx.notify();
                max
            })
            .unwrap_or_default();
        pause(cx, 60).await;
        let at = weak
            .update_in(cx, |s, _, _| row_point(s, 2, 12.0))
            .unwrap_or_default();
        let b4 = input(&weak, cx, vec![Ev::Wheel(at, 1.0)], |s, _| {
            let total = s.outline.tree.visible_indices(&s.outline.collapsed).len();
            s.outline
                .scroll_offset
                .min(total.saturating_sub(s.outline_tree_rows()))
        });
        r.check(
            "B4_WHEEL_UP_MOVES_AT_ONCE_ABOVE_LARGEST",
            b4_pre > 2 && b4.first() == Some(&(b4_pre - 2)),
            format!(
                "stored={} largest={b4_pre} shown_after_wheel_up={:?}",
                b4_pre + 20,
                b4.first()
            ),
        );

        // ---- R1 (real GUI): the pane resize follows a fast drag into the body, and after the
        //      release (outside the pane) a plain hover over the tree does not resize it. The
        //      press is what the handle's mouse-down listener does.
        let r1_pre = weak
            .update_in(cx, |s, _, cx| {
                s.outline.pane_width = 264.0;
                s.outline.resizing = true;
                s.outline.resize_origin_x = 264.0;
                s.outline.resize_origin_width = 264.0;
                cx.notify();
                s.outline.pane_width
            })
            .unwrap_or_default();
        let (left, mid_y) = weak
            .update_in(cx, |s, _, _| {
                let b = s.outline.rows_handle.bounds();
                (
                    f32::from(b.origin.x),
                    f32::from(b.origin.y) + f32::from(b.size.height) / 2.0,
                )
            })
            .unwrap_or_default();
        let body = point(px(264.0 + 150.0 + 40.0), px(mid_y));
        let r1 = input(
            &weak,
            cx,
            vec![
                move_to(point(px(264.0 + 150.0), px(mid_y)), true),
                up_at(body),
                move_to(point(px(left + 40.0), px(mid_y)), false),
                move_to(point(px(left + 20.0), px(mid_y)), false),
            ],
            |s, _| (s.outline.pane_width, s.outline.resizing),
        );
        let r1_ok = r1.len() == 4
            && (r1[0].0 - 414.0).abs() < 0.5
            && r1[0].1
            && !r1[1].1
            && r1[2] == r1[1]
            && r1[3] == r1[1];
        r.check(
            "R1_PANE_RESIZE_FOLLOWS_AND_ENDS_ON_RELEASE_OUTSIDE",
            r1_ok,
            format!("before={r1_pre} after_each_event={r1:?} expect_width=414 then unchanged"),
        );
        let _ = weak.update_in(cx, |s, _, cx| {
            s.outline.resizing = false;
            s.outline.pane_width = 264.0;
            cx.notify();
        });
        pause(cx, 60).await;

        // ---- T1: the tree's scroll position is kept across a tab switch.
        let _ = weak.update_in(cx, |s, _, cx| s.outline_scroll_to(120.0, cx));
        pause(cx, 60).await;
        let t1 = weak
            .update_in(cx, |s, w, cx| {
                let tab = s.active;
                let before = s.outline.scroll_offset;
                s.new_tab(w, cx);
                s.activate_tab(tab, w, cx);
                (before, s.outline.scroll_offset)
            })
            .unwrap_or_default();
        pause(cx, 80).await;
        let t1_after = weak
            .update_in(cx, |s, _, _| s.outline.scroll_offset)
            .unwrap_or(0);
        r.check(
            "T1_TREE_SCROLL_KEPT_ON_TAB_SWITCH",
            t1.0 == 120 && t1.1 == 120 && t1_after == 120,
            format!("before={} after_switch={} after_paint={t1_after}", t1.0, t1.1),
        );
        reset_tabs(&weak, cx).await;

        // ---- T2 (R1-IA-04): the editor shows the tab where it was left, though the view's
        //      style differs between the tabs (Markdown and plain text); an explicit move to the
        //      caret's line still shows the caret.
        let mut long = String::new();
        for i in 0..3000 {
            long.push_str(&format!("line {i:04} 本文\n"));
        }
        let _ = new_doc(&weak, cx, &long).await;
        // The view switch itself shows the caret on its first paint; scroll after it.
        let _ = weak.update_in(cx, |s, w, cx| s.set_tab_view_mode(M::MarkdownEdit, w, cx));
        pause(cx, 150).await;
        let t2 = weak
            .update_in(cx, |s, _, cx| {
                let tab = s.active;
                select(s, cx, vec![caret(0)]);
                let top = BytePos("line 0000 本文\n".len() * 1500);
                s.editor.update(cx, |ed, cx| ed.test_scroll_to(top, cx));
                (tab, top)
            })
            .unwrap_or((0, BytePos(0)));
        pause(cx, 150).await;
        let before = weak
            .update_in(cx, |s, _, cx| s.editor.read(cx).test_view_top())
            .ok()
            .flatten();
        let _ = weak.update_in(cx, |s, w, cx| {
            s.new_tab(w, cx);
            let other = s.active;
            s.activate_tab(t2.0, w, cx);
            s.activate_tab(other, w, cx);
            s.activate_tab(t2.0, w, cx);
        });
        pause(cx, 200).await;
        let after = weak
            .update_in(cx, |s, _, cx| {
                let ed = s.editor.read(cx);
                (ed.test_view_top(), s.active_view_mode())
            })
            .unwrap_or((None, M::Text));
        r.check(
            "T2_EDITOR_VIEW_KEPT_ON_TAB_SWITCH",
            before == Some(t2.1) && after.0 == before && after.1 == M::MarkdownEdit,
            format!("set={:?} before={before:?} after={:?} mode={:?}", t2.1, after.0, after.1),
        );
        let _ = weak.update_in(cx, |s, _, cx| {
            s.editor.update(cx, |ed, cx| {
                let _ = ed.caret_to_line(LineIndex(0), cx);
            });
        });
        pause(cx, 150).await;
        let shown = weak
            .update_in(cx, |s, _, cx| s.editor.read(cx).test_view_top())
            .ok()
            .flatten();
        r.check(
            "T3_EXPLICIT_MOVE_STILL_SHOWS_CARET",
            shown == Some(BytePos(0)),
            format!("top={shown:?}"),
        );
        reset_tabs(&weak, cx).await;

        // ---- D1/D4: drop zones are measured inside the row; the moved item is selected; one
        //      undo step restores the document.
        let abcd = "# A\n# B\n# C\n# D\n";
        let _ = open_outline(&weak, cx, abcd, 4).await;
        let base = weak
            .update_in(cx, |s, _, cx| {
                s.outline.collapsed.clear();
                s.outline_scroll_to(0.0, cx);
                history(s, cx)
            })
            .unwrap_or_default();
        pause(cx, 80).await;
        let pts = weak
            .update_in(cx, |s, _, _| {
                [
                    row_point(s, 3, 12.0),
                    row_point(s, 3, 12.0) + point(px(0.0), px(-10.0)),
                    row_point(s, 0, 3.0),
                    row_point(s, 0, 12.0),
                    row_point(s, 0, 21.0),
                    point(px(0.0), s.outline.rows_handle.bounds().origin.y),
                ]
            })
            .ok();
        let (zones, origin_y) = match pts {
            Some(p) => {
                let z = input(
                    &weak,
                    cx,
                    vec![
                        down_at(p[0]),
                        move_to(p[1], true),
                        move_to(p[2], true),
                        move_to(p[3], true),
                        move_to(p[4], true),
                        up_at(p[4]),
                    ],
                    |s, _| {
                        (
                            s.outline.dragging_id.is_some(),
                            s.outline.drop_target.map(|(id, z)| {
                                let t = s
                                    .outline
                                    .tree
                                    .find_by_id(id)
                                    .map(|i| s.outline.tree.nodes[i].title.clone());
                                (t, z)
                            }),
                        )
                    },
                );
                (z, f32::from(p[5].y))
            }
            None => (Vec::new(), 0.0),
        };
        let zone_of = |i: usize| zones.get(i).and_then(|z| z.1.clone());
        let a = Some("A".to_owned());
        let d1_ok = zones.get(1).is_some_and(|z| z.0)
            && zone_of(2) == Some((a.clone(), DropZone::Before))
            && zone_of(3) == Some((a.clone(), DropZone::IntoChild))
            && zone_of(4) == Some((a.clone(), DropZone::After));
        r.check(
            "D1_DROP_ZONE_MEASURED_INSIDE_ROW",
            d1_ok,
            format!(
                "rows_top_mod_24={:.1} zones={:?}",
                origin_y % ROW,
                zones.iter().map(|z| z.1.clone()).collect::<Vec<_>>()
            ),
        );
        pause(cx, 80).await;
        let d4 = weak
            .update_in(cx, |s, _, cx| (text(s, cx), selected_title(s), history(s, cx)))
            .unwrap_or_default();
        r.check(
            "D4_MOVED_ITEM_SELECTED_ONE_UNDO_STEP",
            d4.0 == "# A\n# D\n# B\n# C\n"
                && d4.1.as_deref() == Some("D")
                && d4.2.0 == base.0 + 1,
            format!("text={:?} selected={:?} undo={}->{}", d4.0, d4.1, base.0, d4.2.0),
        );
        let _ = weak.update_in(cx, |s, _, cx| {
            s.editor.update(cx, |ed, cx| {
                let _ = ed.dispatch_command(CommandId::Undo, CommandArgs::None, cx);
            });
        });
        pause(cx, 80).await;
        let undone = weak.update_in(cx, |s, _, cx| text(s, cx)).unwrap_or_default();
        r.check(
            "D4B_UNDO_RESTORES_ORDER",
            undone == abcd,
            format!("text={undone:?}"),
        );

        // ---- D2: no drag below the threshold; a drag released outside the pane, or ended
        //      with the button no longer held, changes nothing.
        let _ = weak.update_in(cx, |s, _, cx| s.outline_scroll_to(0.0, cx));
        pause(cx, 60).await;
        let p = weak
            .update_in(cx, |s, _, _| {
                let b = s.outline.rows_handle.bounds();
                (
                    row_point(s, 1, 12.0),
                    row_point(s, 2, 12.0),
                    point(b.origin.x + b.size.width + px(300.0), b.origin.y + px(40.0)),
                )
            })
            .unwrap_or_default();
        let small = input(
            &weak,
            cx,
            vec![
                down_at(p.0),
                move_to(p.0 + point(px(0.0), px(2.0)), true),
                up_at(p.0 + point(px(0.0), px(2.0))),
            ],
            |s, cx| (s.outline.dragging_id.is_some(), s.outline.press.is_some(), text(s, cx)),
        );
        // A second press on the same row within 400 ms is a double click (rename).
        pause(cx, 450).await;
        let outside = input(
            &weak,
            cx,
            vec![
                down_at(p.0),
                move_to(p.0 + point(px(0.0), px(10.0)), true),
                move_to(p.1, true),
                move_to(p.2, true),
                up_at(p.2),
            ],
            |s, _| (s.outline.dragging_id.is_some(), s.outline.drop_target.is_some()),
        );
        pause(cx, 450).await;
        let released = input(
            &weak,
            cx,
            vec![
                down_at(p.0),
                move_to(p.0 + point(px(0.0), px(10.0)), true),
                move_to(p.1, true),
                move_to(p.1, false),
            ],
            |s, _| (s.outline.dragging_id.is_some(), s.outline.drop_target.is_some()),
        );
        pause(cx, 60).await;
        let d2_text = weak.update_in(cx, |s, _, cx| text(s, cx)).unwrap_or_default();
        let d2_ok = small.get(1).is_some_and(|x| !x.0 && x.1)
            && small.get(2).is_some_and(|x| !x.0 && !x.1)
            && outside.get(1).is_some_and(|x| x.0)
            && outside.get(2).is_some_and(|x| x.0 && x.1)
            // Outside the pane no listener of the tree sees the pointer (GPUI's hover rule).
            && outside.get(3).is_some_and(|x| x.0)
            && outside.get(4).is_some_and(|x| !x.0 && !x.1)
            && released.get(2).is_some_and(|x| x.0 && x.1)
            && released.get(3).is_some_and(|x| !x.0 && !x.1)
            && d2_text == abcd;
        r.check(
            "D2_THRESHOLD_AND_RELEASE_OUTSIDE_CHANGE_NOTHING",
            d2_ok,
            format!(
                "small={:?} outside={outside:?} released={released:?} text_same={}",
                small.iter().map(|x| (x.0, x.1)).collect::<Vec<_>>(),
                d2_text == abcd
            ),
        );
        reset_tabs(&weak, cx).await;

        // ---- D3: a refused drop (into its own descendant) keeps the expand state.
        let pcgq = "# P\n## C\n### G\n# Q\n";
        let _ = open_outline(&weak, cx, pcgq, 4).await;
        let c_id = weak
            .update_in(cx, |s, _, cx| {
                let id = title_index(s, "C").map(|i| s.outline.tree.nodes[i].id);
                s.outline.collapsed.clear();
                if let Some(id) = id {
                    s.outline.collapsed.insert(id);
                }
                s.outline_scroll_to(0.0, cx);
                id
            })
            .ok()
            .flatten();
        pause(cx, 80).await;
        let p = weak
            .update_in(cx, |s, _, _| (row_point(s, 0, 12.0), row_point(s, 1, 12.0)))
            .unwrap_or_default();
        let d3 = input(
            &weak,
            cx,
            vec![
                down_at(p.0),
                move_to(p.0 + point(px(0.0), px(8.0)), true),
                move_to(p.1, true),
                up_at(p.1),
            ],
            |s, _| s.outline.drop_target.map(|(_, z)| z),
        );
        pause(cx, 60).await;
        let d3_after = weak
            .update_in(cx, |s, _, cx| {
                (
                    text(s, cx),
                    c_id.is_some_and(|id| s.outline.collapsed.contains(&id)),
                    s.notice.clone().map(|n| n.to_string()).unwrap_or_default(),
                )
            })
            .unwrap_or_default();
        r.check(
            "D3_REFUSED_DROP_KEEPS_EXPAND_STATE",
            d3.get(2) == Some(&Some(DropZone::IntoChild))
                && d3_after.0 == pcgq
                && d3_after.1
                && !d3_after.2.is_empty(),
            format!(
                "zone={:?} text_same={} still_collapsed={} notice={:?}",
                d3.get(2),
                d3_after.0 == pcgq,
                d3_after.1,
                d3_after.2
            ),
        );
        reset_tabs(&weak, cx).await;

        // ---- A1 (D-5): an item added to a large outline (parsed in the background) is the
        //      selected one, and its body has the focus.
        let big = flat(400, &"本文 body text ".repeat(12));
        let big_len = big.len();
        let _ = open_outline(&weak, cx, &big, 400).await;
        let _ = weak.update_in(cx, |s, w, cx| {
            select_title(s, "Item 00010", w, cx);
            s.outline.tree_focus.focus(w);
            s.outline_add_sibling(w, cx);
        });
        let a1 = wait_for(&weak, cx, |s, _, _| {
            (s.outline.tree.nodes.len() == 401 && s.outline.pending_select.is_none()).then_some(())
        })
        .await;
        pause(cx, 120).await;
        let a1_state = weak
            .update_in(cx, |s, w, cx| {
                let sel = s
                    .outline
                    .selected_id
                    .and_then(|id| s.outline.tree.find_by_id(id));
                let focus = s.editor.read(cx).focus.is_focused(w);
                (sel, sel.map(|i| s.outline.tree.nodes[i].title.clone()), focus)
            })
            .unwrap_or_default();
        r.check(
            "A1_LARGE_OUTLINE_ADD_SELECTS_NEW_ITEM",
            big_len > 64 * 1024
                && a1.is_some()
                && a1_state.0 == Some(11)
                && a1_state.1.as_deref() == Some("")
                && a1_state.2,
            format!(
                "bytes={big_len} parsed={} selected={:?} title={:?} body_focus={}",
                a1.is_some(),
                a1_state.0,
                a1_state.1,
                a1_state.2
            ),
        );
        reset_tabs(&weak, cx).await;

        // ---- A3 (self-review M-2): when the user chooses another item before the background
        //      parse of an add arrives, the pending selection does not take it back.
        let _ = open_outline(&weak, cx, &big, 400).await;
        let a3_pre = weak
            .update_in(cx, |s, w, cx| {
                select_title(s, "Item 00010", w, cx);
                s.outline.tree_focus.focus(w);
                s.outline_add_sibling(w, cx);
                let pending = s.outline.pending_select.is_some();
                if let Some(i) = title_index(s, "Item 00005") {
                    let id = s.outline.tree.nodes[i].id;
                    s.outline_row_pressed(id, point(px(0.0), px(0.0)), w, cx);
                    s.outline.press = None;
                }
                pending
            })
            .unwrap_or(false);
        let a3 = wait_for(&weak, cx, |s, _, _| {
            (s.outline.tree.nodes.len() == 401 && s.outline.pending_select.is_none()).then_some(())
        })
        .await;
        pause(cx, 120).await;
        let a3_state = weak
            .update_in(cx, |s, w, cx| {
                (
                    selected_title(s),
                    s.editor.read(cx).focus.is_focused(w),
                    s.outline.renaming_id.is_some(),
                )
            })
            .unwrap_or_default();
        r.check(
            "A3_USER_CHOICE_BEATS_PENDING_SELECTION",
            a3_pre
                && a3.is_some()
                && a3_state.0.as_deref() == Some("Item 00005")
                && !a3_state.1
                && !a3_state.2,
            format!(
                "pending_at_add={a3_pre} parsed={} selected={:?} body_focus={} renaming={}",
                a3.is_some(),
                a3_state.0,
                a3_state.1,
                a3_state.2
            ),
        );
        reset_tabs(&weak, cx).await;

        // ---- A2 (D-6): a plain-text outline's new item gets a title and is renamed.
        let dots = ". 一\n本文\n. 二\n本文\n. 三\n本文\n";
        let _ = open_outline(&weak, cx, dots, 3).await;
        let _ = weak.update_in(cx, |s, w, cx| {
            select_title(s, "一", w, cx);
            s.outline.tree_focus.focus(w);
            s.outline_add_sibling(w, cx);
        });
        pause(cx, 120).await;
        let a2 = weak
            .update_in(cx, |s, w, cx| {
                let renaming = s
                    .outline
                    .renaming_id
                    .and_then(|id| s.outline.tree.find_by_id(id))
                    .map(|i| s.outline.tree.nodes[i].title.clone());
                let out = (titles(s), renaming, text(s, cx));
                s.cancel_outline_rename(w, cx);
                out
            })
            .unwrap_or_default();
        r.check(
            "A2_PLAIN_TEXT_ADD_IS_AN_ITEM_AND_RENAMED",
            a2.0 == ["一", "新しい項目", "二", "三"] && a2.1.as_deref() == Some("新しい項目"),
            format!("titles={:?} renaming={:?} text={:?}", a2.0, a2.1, a2.2),
        );
        reset_tabs(&weak, cx).await;

        // ---- K3: the new key commands (tree: ⌘↩ ⇧⌘↩ ⌥→ ⌥←; anywhere: ⌥⇥ ⌥⌘R).
        let _ = open_outline(&weak, cx, "# A\nbody a\n## a1\n# B\nbody b\n", 3).await;
        focus_tree(&weak, cx).await;
        let _ = weak.update_in(cx, |s, w, cx| select_title(s, "B", w, cx));
        key(cx, "cmd-enter").await;
        pause(cx, 60).await;
        let k3a = weak
            .update_in(cx, |s, w, cx| {
                (titles(s), s.editor.read(cx).focus.is_focused(w))
            })
            .unwrap_or_default();
        focus_tree(&weak, cx).await;
        let _ = weak.update_in(cx, |s, w, cx| select_title(s, "A", w, cx));
        key(cx, "shift-cmd-enter").await;
        pause(cx, 60).await;
        let k3b = weak
            .update_in(cx, |s, _, _| {
                s.outline
                    .tree
                    .nodes
                    .iter()
                    .map(|n| (n.title.clone(), n.level))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        focus_tree(&weak, cx).await;
        let _ = weak.update_in(cx, |s, w, cx| select_title(s, "A", w, cx));
        key(cx, "alt-left").await;
        let collapsed_a = weak
            .update_in(cx, |s, _, _| {
                title_index(s, "A").is_some_and(|i| s.outline.collapsed.contains(&s.outline.tree.nodes[i].id))
            })
            .unwrap_or(false);
        key(cx, "alt-right").await;
        let expanded_a = weak
            .update_in(cx, |s, _, _| s.outline.collapsed.is_empty())
            .unwrap_or(false);
        key(cx, "alt-tab").await;
        let to_body = weak
            .update_in(cx, |s, w, cx| s.editor.read(cx).focus.is_focused(w))
            .unwrap_or(false);
        key(cx, "alt-tab").await;
        let to_tree = weak
            .update_in(cx, |s, w, _| s.outline.tree_focus.is_focused(w))
            .unwrap_or(false);
        // The caret in B's body; ⌥⌘R selects B in the tree.
        let _ = weak.update_in(cx, |s, w, cx| {
            select_title(s, "B", w, cx);
            let body = text(s, cx).find("body b").unwrap_or(0);
            s.editor.update(cx, |ed, _| {
                let view = ed.view;
                let _ = ed.app.dispatch(
                    view,
                    CommandId::SetSelection,
                    CommandArgs::Selections(vec![momiji_core::Selection::caret(BytePos(body))]),
                );
            });
            select_title(s, "A", w, cx);
            let focus = s.editor.read(cx).focus.clone();
            w.focus(&focus);
        });
        pause(cx, 40).await;
        let a_selected = weak.update_in(cx, |s, _, _| selected_title(s)).ok().flatten();
        let _ = weak.update_in(cx, |s, w, cx| {
            let body = text(s, cx).find("body b").unwrap_or(0);
            s.editor.update(cx, |ed, _| {
                let view = ed.view;
                let _ = ed.app.dispatch(
                    view,
                    CommandId::SetSelection,
                    CommandArgs::Selections(vec![momiji_core::Selection::caret(BytePos(body))]),
                );
            });
            let focus = s.editor.read(cx).focus.clone();
            w.focus(&focus);
        });
        key(cx, "alt-cmd-r").await;
        let revealed = weak.update_in(cx, |s, _, _| selected_title(s)).ok().flatten();
        r.check(
            "K3_OUTLINE_KEY_COMMANDS",
            k3a.0 == ["A", "a1", "B", ""]
                && k3a.1
                && k3b.iter().filter(|(_, l)| *l == 2).count() == 2
                && collapsed_a
                && expanded_a
                && to_body
                && to_tree
                && revealed.as_deref() == Some("B"),
            format!(
                "add={:?} body_focus={} child={k3b:?} collapse={collapsed_a} expand={expanded_a} \
                 to_body={to_body} to_tree={to_tree} before_reveal={a_selected:?} revealed={revealed:?}",
                k3a.0, k3a.1
            ),
        );
        reset_tabs(&weak, cx).await;

        // ---- S1: title search "n / m" and collapsed parents expanded.
        let srch = "# P\n## apple 1\n# apple 2\n# Q\n## apple 3\n";
        let _ = open_outline(&weak, cx, srch, 5).await;
        let s1 = weak
            .update_in(cx, |s, w, cx| {
                s.outline.collapsed.clear();
                for t in ["P", "Q"] {
                    if let Some(i) = title_index(s, t) {
                        let id = s.outline.tree.nodes[i].id;
                        s.outline.collapsed.insert(id);
                    }
                }
                s.outline
                    .title_search_input
                    .update(cx, |inp, cx| inp.set_text("apple", cx));
                s.outline_update_title_search(cx);
                s.outline_step_title_search(true, w, cx);
                let first = (
                    selected_title(s),
                    s.outline.title_search_shown,
                    s.outline.title_search_hits.len(),
                    s.outline.collapsed.len(),
                );
                s.outline_step_title_search(true, w, cx);
                s.outline_step_title_search(true, w, cx);
                let third = (selected_title(s), s.outline.title_search_shown, s.outline.collapsed.len());
                (first, third)
            })
            .unwrap_or_default();
        r.check(
            "S1_TITLE_SEARCH_N_OF_M_EXPANDS_PARENTS",
            s1.0 .0.as_deref() == Some("apple 1")
                && s1.0 .1 == Some(0)
                && s1.0 .2 == 3
                && s1.0 .3 == 1
                && s1.1 .0.as_deref() == Some("apple 3")
                && s1.1 .1 == Some(2)
                && s1.1 .2 == 0,
            format!("first={:?} third={:?}", s1.0, s1.1),
        );
        reset_tabs(&weak, cx).await;

        // ---- U1 (R1-IA-05): untitled tabs follow the UI language.
        let _ = new_doc(&weak, cx, "").await;
        let u_ja = weak
            .update_in(cx, |s, _, _| s.tabs[s.active].label.to_string())
            .unwrap_or_default();
        let _ = cx.update(|w, app| w.dispatch_action(Box::new(super::ToggleLanguage), app));
        pause(cx, 60).await;
        let u_en = weak
            .update_in(cx, |s, _, _| (s.language, s.tabs.iter().map(|t| t.label.to_string()).collect::<Vec<_>>()))
            .unwrap_or((Language::Japanese, Vec::new()));
        let _ = cx.update(|w, app| w.dispatch_action(Box::new(super::ToggleLanguage), app));
        pause(cx, 60).await;
        let u_back = weak
            .update_in(cx, |s, _, _| (s.language, s.tabs.iter().map(|t| t.label.to_string()).collect::<Vec<_>>()))
            .unwrap_or((Language::English, Vec::new()));
        r.check(
            "U1_UNTITLED_TABS_FOLLOW_LANGUAGE",
            u_ja == "無題"
                && u_en.0 == Language::English
                && !u_en.1.is_empty()
                && u_en.1.iter().all(|l| l == "Untitled")
                && u_back.0 == Language::Japanese
                && u_back.1.iter().all(|l| l == "無題"),
            format!("ja={u_ja:?} en={:?} back={:?}", u_en.1, u_back.1),
        );
        reset_tabs(&weak, cx).await;

        // ---- I1: a structure edit during an IME composition is refused; nothing moves.
        let _ = open_outline(&weak, cx, "# A\nbody\n# B\nbody\n", 2).await;
        let i1 = weak
            .update_in(cx, |s, w, cx| {
                select_title(s, "A", w, cx);
                let focus = s.editor.read(cx).focus.clone();
                w.focus(&focus);
                s.editor.update(cx, |ed, cx| {
                    ed.replace_and_mark_text_in_range(None, "にほ", None, w, cx)
                });
                let before = (text(s, cx), history(s, cx));
                s.outline_move_down(w, cx);
                s.outline_demote(w, cx);
                s.outline_delete_selected(w, cx);
                let after = (text(s, cx), history(s, cx), s.editor.read(cx).composing());
                s.editor.update(cx, |ed, cx| ed.unmark_text(w, cx));
                (before, after)
            })
            .unwrap_or_default();
        r.check(
            "I1_STRUCTURE_EDIT_REFUSED_DURING_COMPOSITION",
            i1.0 .0 == i1.1 .0 && i1.0 .1 == i1.1 .1 && i1.1 .2,
            format!("text_same={} history_same={} composing={}", i1.0 .0 == i1.1 .0, i1.0 .1 == i1.1 .1, i1.1 .2),
        );
        reset_tabs(&weak, cx).await;

        // ---- R1: a subtree move is one undo step and undo restores the document exactly.
        let sub = "# A\n## a1\n## a2\n# B\n";
        let _ = open_outline(&weak, cx, sub, 4).await;
        let r1 = weak
            .update_in(cx, |s, w, cx| {
                select_title(s, "A", w, cx);
                let h0 = history(s, cx);
                s.outline_move_down(w, cx);
                let moved = (text(s, cx), history(s, cx), selected_title(s));
                s.editor.update(cx, |ed, cx| {
                    let _ = ed.dispatch_command(CommandId::Undo, CommandArgs::None, cx);
                });
                (h0, moved, text(s, cx))
            })
            .unwrap_or_default();
        r.check(
            "R1_SUBTREE_MOVE_ONE_UNDO_STEP",
            r1.1 .0 == "# B\n# A\n## a1\n## a2\n"
                && r1.1 .1 .0 == r1.0 .0 + 1
                && r1.1 .2.as_deref() == Some("A")
                && r1.2 == sub,
            format!("moved={:?} undo={}->{} selected={:?} undone_same={}", r1.1 .0, r1.0 .0, r1.1 .1 .0, r1.1 .2, r1.2 == sub),
        );
        reset_tabs(&weak, cx).await;

        // ---- IA01 (Phase 8-9-2-R1, P892-IA-01): what a drag opens by resting on an item.
        //      Items A, B and C are collapsed, E is open before the drag; E is dragged.
        let fx = "# A\n## A1\n### A1x\n# B\n## B1\n# C\n## C1\n# E\n## E1\n";
        let base_collapsed: Vec<String> = ["A", "B", "C"].iter().map(|t| t.to_string()).collect();

        // a) Escape (the real key, through the tree's key handler) after two items opened.
        let _ = open_outline(&weak, cx, fx, 9).await;
        let a0 = weak
            .update_in(cx, |s, _, cx| {
                set_collapsed(s, &["A", "B", "C"], cx);
                (text(s, cx), history(s, cx))
            })
            .unwrap_or_default();
        pause(cx, 60).await;
        let a_mid = weak
            .update_in(cx, |s, w, cx| {
                let ok = drag_and_rest(s, "E", &["A", "B"], w, cx);
                (ok, collapsed_titles(s), s.outline.drag_expanded.len())
            })
            .unwrap_or_default();
        focus_tree(&weak, cx).await;
        let _ = key(cx, "escape").await;
        let a_after = weak
            .update_in(cx, |s, _, cx| {
                (collapsed_titles(s), text(s, cx), history(s, cx), drag_state_clear(s))
            })
            .unwrap_or_default();
        r.check(
            "IA01_A_LONG_HOVER_THEN_ESCAPE_RESTORES",
            a_mid.0
                && a_mid.1 == vec!["C".to_string()]
                && a_mid.2 == 2
                && a_after.0 == base_collapsed
                && a_after.1 == a0.0
                && a_after.2 == a0.1
                && a_after.3,
            format!(
                "drag={} during={:?} opened={} after={:?} text_same={} history_same={} clear={}",
                a_mid.0, a_mid.1, a_mid.2, a_after.0, a_after.1 == a0.0, a_after.2 == a0.1, a_after.3
            ),
        );

        // b) Released outside the pane; c) a move with no button held (the release was lost).
        let bc = weak
            .update_in(cx, |s, w, cx| {
                set_collapsed(s, &["A", "B", "C"], cx);
                let b_ok = drag_and_rest(s, "E", &["A"], w, cx);
                let b_mid = collapsed_titles(s);
                let rb = s.outline.rows_handle.bounds();
                let outside = point(rb.origin.x + rb.size.width + px(300.0), rb.origin.y + px(30.0));
                simulate(s, up_at(outside), w, cx);
                let b_after = (collapsed_titles(s), drag_state_clear(s));
                let c_ok = drag_and_rest(s, "E", &["A", "B"], w, cx);
                let c_mid = collapsed_titles(s);
                let inside = title_point(s, "C", 12.0).unwrap_or(outside);
                simulate(s, move_to(inside, false), w, cx);
                let c_after = (collapsed_titles(s), drag_state_clear(s));
                (b_ok, b_mid, b_after, c_ok, c_mid, c_after, text(s, cx), history(s, cx))
            })
            .unwrap_or_default();
        r.check(
            "IA01_B_RELEASE_OUTSIDE_RESTORES",
            bc.0 && bc.1 == vec!["B".to_string(), "C".to_string()] && bc.2 .0 == base_collapsed && bc.2 .1,
            format!("drag={} during={:?} after={:?} clear={}", bc.0, bc.1, bc.2 .0, bc.2 .1),
        );
        r.check(
            "IA01_C_BUTTON_NO_LONGER_HELD_RESTORES",
            bc.3 && bc.4 == vec!["C".to_string()]
                && bc.5 .0 == base_collapsed
                && bc.5 .1
                && bc.6 == a0.0
                && bc.7 == a0.1,
            format!(
                "drag={} during={:?} after={:?} clear={} text_same={} history_same={}",
                bc.3, bc.4, bc.5 .0, bc.5 .1, bc.6 == a0.0, bc.7 == a0.1
            ),
        );

        // d) The dragged item's own collapsed descendant does not open however long the pointer
        //    rests on it; a drop into it is refused and what opened elsewhere (B) closes again.
        let d = weak
            .update_in(cx, |s, w, cx| {
                set_collapsed(s, &["A1", "B", "C"], cx);
                let ok = drag_and_rest(s, "A", &["A1", "B"], w, cx);
                let mid = (collapsed_titles(s), s.outline.drag_expanded.len());
                let into_a1 = title_point(s, "A1", 12.0);
                if let Some(q) = into_a1 {
                    simulate(s, move_to(q, true), w, cx);
                    simulate(s, up_at(q), w, cx);
                }
                (
                    ok && into_a1.is_some(),
                    mid,
                    collapsed_titles(s),
                    drag_state_clear(s),
                    text(s, cx),
                    history(s, cx),
                    s.notice.clone().map(|n| n.to_string()).unwrap_or_default(),
                )
            })
            .unwrap_or_default();
        r.check(
            "IA01_D_OWN_DESCENDANT_NOT_OPENED_REFUSED_DROP_RESTORES",
            d.0 && d.1 .0 == vec!["A1".to_string(), "C".to_string()]
                && d.1 .1 == 1
                && d.2 == vec!["A1".to_string(), "B".to_string(), "C".to_string()]
                && d.3
                && d.4 == a0.0
                && d.5 == a0.1
                && !d.6.is_empty(),
            format!(
                "drag={} during={:?} opened={} after={:?} clear={} text_same={} history_same={} notice={:?}",
                d.0, d.1 .0, d.1 .1, d.2, d.3, d.4 == a0.0, d.5 == a0.1, d.6
            ),
        );

        // e) The user's own choice during the drag (A closed and opened again) is kept; B,
        //    opened by the drag only, closes.
        let e = weak
            .update_in(cx, |s, w, cx| {
                s.notice = None;
                set_collapsed(s, &["A", "B", "C"], cx);
                let ok = drag_and_rest(s, "E", &["A", "B"], w, cx);
                if let Some(i) = title_index(s, "A") {
                    let id = s.outline.tree.nodes[i].id;
                    s.toggle_outline_collapse(id, cx);
                    s.toggle_outline_collapse(id, cx);
                }
                let at = title_point(s, "C", 12.0).unwrap_or_default();
                simulate(s, move_to(at, false), w, cx);
                (ok, collapsed_titles(s), drag_state_clear(s))
            })
            .unwrap_or_default();
        r.check(
            "IA01_E_USER_CHOICE_DURING_DRAG_KEPT",
            e.0 && e.1 == vec!["B".to_string(), "C".to_string()] && e.2,
            format!("drag={} after={:?} clear={}", e.0, e.1, e.2),
        );

        // l) Phase 8-10-1 (P892R1-IA-01): expanding or collapsing only C's subtree during the drag
        //    is the user's choice for C alone; A and B, opened by the drag, still close.
        for (id, expand) in [
            ("IA01_L1_SUBTREE_EXPAND_KEEPS_OTHER_RECORDS", true),
            ("IA01_L2_SUBTREE_COLLAPSE_KEEPS_OTHER_RECORDS", false),
        ] {
            let l = weak
                .update_in(cx, |s, w, cx| {
                    set_collapsed(s, &["A", "B", "C"], cx);
                    let ok = drag_and_rest(s, "E", &["A", "B"], w, cx);
                    let root = title_index(s, if expand { "C" } else { "B" })
                        .map(|i| s.outline.tree.nodes[i].id);
                    if expand {
                        s.expand_all_outline(root, cx);
                    } else {
                        s.collapse_all_outline(root, cx);
                    }
                    let left = s.outline.drag_expanded.len();
                    let at = title_point(s, "E", 12.0).unwrap_or_default();
                    simulate(s, move_to(at, false), w, cx);
                    (ok, left, collapsed_titles(s), drag_state_clear(s))
                })
                .unwrap_or_default();
            let want: &[&str] = if expand { &["A", "B"] } else { &["A", "B", "C"] };
            r.check(
                id,
                l.0 && l.1 == if expand { 2 } else { 1 } && l.2 == want && l.3,
                format!("drag={} records_left={} after={:?} clear={}", l.0, l.1, l.2, l.3),
            );
        }

        // f) A tab switch during the drag: the tab is stored with what the drag opened closed,
        //    the other tab's expand state is untouched, nothing of the drag is left.
        // The other tab is an outline too, with an item of its own collapsed.
        let f_tab = weak.update_in(cx, |s, _, _| s.active).unwrap_or_default();
        let _ = open_outline(&weak, cx, "# P\n## P1\n# Q\n## Q1\n", 4).await;
        let f_tabs = weak
            .update_in(cx, |s, w, cx| {
                set_collapsed(s, &["Q"], cx);
                let other = s.active;
                s.activate_tab(f_tab, w, cx);
                (f_tab, other)
            })
            .unwrap_or_default();
        let _ = wait_for(&weak, cx, |s, _, _| {
            (s.outline.tree.nodes.len() == 9).then_some(())
        })
        .await;
        let _ = weak.update_in(cx, |s, _, cx| set_collapsed(s, &["A", "B", "C"], cx));
        pause(cx, 80).await;
        let f = weak
            .update_in(cx, |s, w, cx| {
                let (tab, other) = f_tabs;
                let ids: std::collections::HashSet<_> = ["A", "B", "C"]
                    .iter()
                    .filter_map(|t| title_index(s, t).map(|i| s.outline.tree.nodes[i].id))
                    .collect();
                let other_before = s.tabs.get(other).map(|t| t.outline.collapsed.clone());
                let other_has_own = other_before.as_ref().is_some_and(|c| c.len() == 1);
                let ok = drag_and_rest(s, "E", &["A", "B"], w, cx);
                s.activate_tab(other, w, cx);
                let stored = s.tabs.get(tab).map(|t| t.outline.collapsed.clone());
                let other_after = s.tabs.get(other).map(|t| t.outline.collapsed.clone());
                let clear_away = drag_state_clear(s);
                s.activate_tab(tab, w, cx);
                (
                    ok && ids.len() == 3 && other_has_own,
                    stored.as_ref() == Some(&ids),
                    other_before == other_after,
                    clear_away && drag_state_clear(s),
                    s.outline.collapsed == ids,
                )
            })
            .unwrap_or_default();
        r.check(
            "IA01_F_TAB_SWITCH_DURING_DRAG_RESTORES",
            f.0 && f.1 && f.2 && f.3 && f.4,
            format!(
                "drag={} stored_without_drag_opening={} other_tab_unchanged={} clear={} back_same={}",
                f.0, f.1, f.2, f.3, f.4
            ),
        );
        reset_tabs(&weak, cx).await;

        // g) A new parse of another revision (an item added during the drag) ends the drag;
        //    what it opened closes again.
        let _ = open_outline(&weak, cx, fx, 9).await;
        let g_mid = weak
            .update_in(cx, |s, w, cx| {
                set_collapsed(s, &["A", "B", "C"], cx);
                let ok = drag_and_rest(s, "E", &["A"], w, cx);
                let opened = collapsed_titles(s);
                // Position 0 of the body editor: in the outline view it shows the selected item
                // (E) from its title on, so "Z\n# " there makes "# Z\n# E": one item more.
                s.editor.update(cx, |ed, cx| {
                    ed.replace_text_in_range(Some(0..0), "Z\n# ", w, cx)
                });
                (ok, opened, s.outline.dragging_id.is_some())
            })
            .unwrap_or_default();
        let g_parsed = wait_for(&weak, cx, |s, _, _| {
            (s.outline.tree.nodes.len() == 10).then_some(())
        })
        .await
        .is_some();
        pause(cx, 40).await;
        let g = weak
            .update_in(cx, |s, _, cx| {
                (
                    collapsed_titles(s),
                    drag_state_clear(s),
                    s.outline.tree.nodes.len(),
                    text(s, cx),
                )
            })
            .unwrap_or_default();
        r.check(
            "IA01_G_NEW_PARSE_DURING_DRAG_ENDS_IT_AND_RESTORES",
            g_mid.0
                && g_mid.1 == vec!["B".to_string(), "C".to_string()]
                && g_mid.2
                && g_parsed
                && g.0 == base_collapsed
                && g.1,
            format!(
                "drag={} during={:?} still_dragging_after_edit={} parsed={g_parsed} after={:?} clear={} items={} text={:?}",
                g_mid.0, g_mid.1, g_mid.2, g.0, g.1, g.2, g.3
            ),
        );
        reset_tabs(&weak, cx).await;

        // h) An IME composition begun during the drag: the drop is refused, nothing moves and
        //    what the drag opened closes.
        let _ = open_outline(&weak, cx, fx, 9).await;
        let h = weak
            .update_in(cx, |s, w, cx| {
                set_collapsed(s, &["A", "B", "C"], cx);
                let ok = drag_and_rest(s, "E", &["B"], w, cx);
                let focus = s.editor.read(cx).focus.clone();
                w.focus(&focus);
                s.editor.update(cx, |ed, cx| {
                    ed.replace_and_mark_text_in_range(None, "にほ", None, w, cx)
                });
                let before = (text(s, cx), history(s, cx));
                let composing = s.editor.read(cx).composing();
                if let Some(q) = title_point(s, "C", 12.0) {
                    simulate(s, move_to(q, true), w, cx);
                    simulate(s, up_at(q), w, cx);
                }
                let after = (text(s, cx), history(s, cx));
                let state = (collapsed_titles(s), drag_state_clear(s));
                let notice = s.notice.clone().map(|n| n.to_string()).unwrap_or_default();
                s.editor.update(cx, |ed, _| {
                    let _ = ed.app.ime_cancel(ed.view);
                });
                (ok && composing && !notice.is_empty(), before == after, state.0, state.1, notice)
            })
            .unwrap_or_default();
        r.check(
            "IA01_H_IME_DURING_DRAG_REFUSED_RESTORES",
            h.0 && h.1 && h.2 == base_collapsed && h.3,
            format!(
                "drag_composing_notice={} unchanged={} after={:?} clear={} notice={:?}",
                h.0, h.1, h.2, h.3, h.4
            ),
        );
        reset_tabs(&weak, cx).await;

        // i) An applied drop after two items opened: E moves into B, B stays open (its new
        //    child is shown and selected), A closes again; one undo restores the document.
        let _ = open_outline(&weak, cx, fx, 9).await;
        let i_mid = weak
            .update_in(cx, |s, w, cx| {
                set_collapsed(s, &["A", "B", "C"], cx);
                let h0 = history(s, cx);
                let ok = drag_and_rest(s, "E", &["A", "B"], w, cx);
                if let Some(q) = title_point(s, "B", 12.0) {
                    simulate(s, move_to(q, true), w, cx);
                    simulate(s, up_at(q), w, cx);
                }
                (ok, h0)
            })
            .unwrap_or_default();
        let moved_text = "# A\n## A1\n### A1x\n# B\n## B1\n## E\n### E1\n# C\n## C1\n";
        let i_seen = wait_for(&weak, cx, |s, _, cx| {
            (text(s, cx) == moved_text && selected_title(s).as_deref() == Some("E"))
                .then_some(())
        })
        .await
        .is_some();
        pause(cx, 40).await;
        let i = weak
            .update_in(cx, |s, _, cx| {
                let after = (collapsed_titles(s), drag_state_clear(s), history(s, cx));
                s.editor.update(cx, |ed, cx| {
                    let _ = ed.dispatch_command(CommandId::Undo, CommandArgs::None, cx);
                });
                (after, text(s, cx))
            })
            .unwrap_or_default();
        r.check(
            "IA01_I_APPLIED_DROP_SELECTS_AND_RESTORES_OTHERS",
            i_mid.0
                && i_seen
                && i.0 .0 == vec!["A".to_string(), "C".to_string()]
                && i.0 .1
                && i.0 .2 .0 == i_mid.1 .0 + 1
                && i.1 == fx,
            format!(
                "drag={} moved_and_selected={i_seen} collapsed_after={:?} clear={} undo={}->{} undone_same={}",
                i_mid.0, i.0 .0, i.0 .1, i_mid.1 .0, i.0 .2 .0, i.1 == fx
            ),
        );
        reset_tabs(&weak, cx).await;


        // j) 499 ms do not open, 500 ms do; leaving the rows restarts the wait (coming back
        //    later does not open at once); leaving the outline view ends the drag and closes
        //    what it opened.
        let _ = open_outline(&weak, cx, fx, 9).await;
        let j = weak
            .update_in(cx, |s, w, cx| {
                set_collapsed(s, &["A", "B", "C"], cx);
                s.outline.last_click = None;
                let Some(p) = title_point(s, "E", 12.0) else {
                    return (false, false, false, false, false, false);
                };
                simulate(s, down_at(p), w, cx);
                simulate(s, move_to(p + point(px(0.0), px(5.0)), true), w, cx);
                let a = title_point(s, "A", 11.0).unwrap_or(p);
                simulate(s, move_to(a, true), w, cx);
                simulate(s, Ev::Wait(499), w, cx);
                simulate(s, move_to(a + point(px(1.0), px(0.0)), true), w, cx);
                let at_499 = s.outline.collapsed.len() == 3;
                simulate(s, Ev::Wait(1), w, cx);
                simulate(s, move_to(a + point(px(2.0), px(0.0)), true), w, cx);
                let at_500 = collapsed_titles(s) == vec!["B".to_string(), "C".to_string()];
                // B: rest 100 ms, leave the rows (to the right of the pane), wait 600 ms there,
                // come back: the wait starts again.
                let b = title_point(s, "B", 11.0).unwrap_or(p);
                simulate(s, move_to(b, true), w, cx);
                simulate(s, Ev::Wait(100), w, cx);
                let rb = s.outline.rows_handle.bounds();
                let away = point(rb.origin.x + rb.size.width + px(200.0), b.y);
                simulate(s, move_to(away, true), w, cx);
                simulate(s, Ev::Wait(600), w, cx);
                simulate(s, move_to(b, true), w, cx);
                let back_not_open = s
                    .outline
                    .collapsed
                    .iter()
                    .any(|id| title_index(s, "B").map(|i| s.outline.tree.nodes[i].id) == Some(*id));
                simulate(s, Ev::Wait(600), w, cx);
                simulate(s, move_to(b + point(px(1.0), px(0.0)), true), w, cx);
                let then_open = collapsed_titles(s) == vec!["C".to_string()];
                s.set_tab_view_mode(M::Text, w, cx);
                let ended = drag_state_clear(s);
                s.set_tab_view_mode(M::Outline, w, cx);
                (at_499, at_500, back_not_open, then_open, ended, collapsed_titles(s) == base_collapsed)
            })
            .unwrap_or_default();
        r.check(
            "IA01_J_DELAY_BOUNDARY_RESTART_AND_VIEW_SWITCH",
            j.0 && j.1 && j.2 && j.3 && j.4 && j.5,
            format!(
                "closed_at_499ms={} open_at_500ms={} back_after_leaving_not_open={} open_after_new_wait={} view_switch_ended_drag={} restored={}",
                j.0, j.1, j.2, j.3, j.4, j.5
            ),
        );
        reset_tabs(&weak, cx).await;

        // k) Real events of this process's own queue (AppKit, GPUI's hit test, the listeners)
        //    and the real 500 ms: Escape closes at once and nothing opens or moves after it.
        let _ = open_outline(&weak, cx, fx, 9).await;
        let k0 = weak
            .update_in(cx, |s, _, cx| (text(s, cx), history(s, cx)))
            .unwrap_or_default();
        for (id, end) in [
            ("IA01_K1_OS_EVENTS_ESCAPE_THEN_BODY", OsEnd::EscapeThenBody),
            ("IA01_K2_OS_EVENTS_ESCAPE_THEN_ROW", OsEnd::EscapeThenRow),
            ("IA01_K3_OS_EVENTS_RELEASE_OVER_BODY", OsEnd::Body),
        ] {
            let k = os_drag(&weak, cx, end).await;
            let (t, h) = weak
                .update_in(cx, |s, _, cx| (text(s, cx), history(s, cx)))
                .unwrap_or_default();
            let escape_ok = matches!(end, OsEnd::Body) || k.2 == base_collapsed;
            r.check(
                id,
                k.0 && k.1 == vec!["B".to_string(), "C".to_string()]
                    && escape_ok
                    && k.3 == base_collapsed
                    && k.4
                    && t == k0.0
                    && h == k0.1,
                format!(
                    "posted={} during={:?} after_escape={:?} after_release={:?} clear={} text_same={} history_same={}",
                    k.0, k.1, k.2, k.3, k.4, t == k0.0, h == k0.1
                ),
            );
        }
        reset_tabs(&weak, cx).await;

        // ---- IA02 (Phase 8-9-2-R1, P892-IA-02): a pane resize ends on a move with no button
        //      held (its release was not seen) and on a tab switch; the width does not jump.
        let _ = open_outline(&weak, cx, fx, 9).await;
        let ia02 = weak
            .update_in(cx, |s, w, cx| {
                s.outline.pane_width = 264.0;
                s.outline.resizing = true;
                s.outline.resize_origin_x = 264.0;
                s.outline.resize_origin_width = 264.0;
                let rb = s.outline.rows_handle.bounds();
                let y = rb.origin.y + px(40.0);
                simulate(s, move_to(point(px(300.0), y), true), w, cx);
                let held = (s.outline.pane_width, s.outline.resizing);
                simulate(s, move_to(point(px(500.0), y), false), w, cx);
                simulate(s, move_to(point(px(200.0), y), false), w, cx);
                let unheld = (s.outline.pane_width, s.outline.resizing);
                s.outline.resizing = true;
                s.outline.resize_origin_x = 300.0;
                s.outline.resize_origin_width = s.outline.pane_width;
                let tab = s.active;
                s.new_tab(w, cx);
                let after_switch = s.outline.resizing;
                s.activate_tab(tab, w, cx);
                (held, unheld, after_switch, s.outline.resizing)
            })
            .unwrap_or_default();
        r.check(
            "IA02_RESIZE_ENDS_ON_UNHELD_MOVE_AND_TAB_SWITCH",
            (ia02.0 .0 - 300.0).abs() < 0.5
                && ia02.0 .1
                && (ia02.1 .0 - 300.0).abs() < 0.5
                && !ia02.1 .1
                && !ia02.2
                && !ia02.3,
            format!(
                "held={:?} after_unheld_moves={:?} resizing_after_tab_switch={} back={}",
                ia02.0, ia02.1, ia02.2, ia02.3
            ),
        );
        let _ = weak.update_in(cx, |s, _, cx| {
            s.outline.resizing = false;
            s.outline.pane_width = 264.0;
            cx.notify();
        });
        reset_tabs(&weak, cx).await;

        // ---- P: outlines of 100 to 10,000 items.
        let fixtures: Vec<(&str, String, usize)> = vec![
            ("nested100", nested(100), 100),
            ("nested1000", nested(1000), 1000),
            ("nested4000", nested(4000), 4000),
            ("nested10000", nested(10_000), 10_000),
            ("flat10000", flat(10_000, "body"), 10_000),
            ("deep4000", deep(4000), 4000),
            ("long1000", long_titles(1000), 1000),
            ("bigbody1000", flat(1000, &"大きな本文 large body ".repeat(140)), 1000),
        ];
        for (name, doc, items) in fixtures {
            let rss0 = rss_mib();
            let open = open_outline(&weak, cx, &doc, items).await;
            focus_tree(&weak, cx).await;
            let _ = weak.update_in(cx, |s, w, cx| {
                if let Some(id) = s.outline.tree.nodes.first().map(|n| n.id) {
                    s.select_outline_node(id, false, w, cx);
                }
            });
            let mut keys = Vec::new();
            for _ in 0..30 {
                keys.push(frame_ms(cx, "down").await);
            }
            let end = frame_ms(cx, "end").await;
            let page = frame_ms(cx, "pageup").await;
            let home = frame_ms(cx, "home").await;
            let ops = weak
                .update_in(cx, |s, w, cx| {
                    let t = Instant::now();
                    s.collapse_all_outline(None, cx);
                    let collapse = ms(t.elapsed());
                    let t = Instant::now();
                    s.expand_all_outline(None, cx);
                    let expand = ms(t.elapsed());
                    let t = Instant::now();
                    s.outline_scroll_to((items / 2) as f64, cx);
                    let scroll = ms(t.elapsed());
                    let mid = s.outline.tree.nodes.get(items / 2).map(|n| n.id);
                    let t = Instant::now();
                    if let Some(id) = mid {
                        s.select_outline_node(id, false, w, cx);
                    }
                    let select = ms(t.elapsed());
                    s.outline
                        .title_search_input
                        .update(cx, |inp, cx| inp.set_text("9", cx));
                    let t = Instant::now();
                    s.outline_update_title_search(cx);
                    s.outline_step_title_search(true, w, cx);
                    let search = ms(t.elapsed());
                    s.outline
                        .title_search_input
                        .update(cx, |inp, cx| inp.set_text("", cx));
                    s.outline_update_title_search(cx);
                    if let Some(id) = s.outline.tree.nodes.first().map(|n| n.id) {
                        s.select_outline_node(id, false, w, cx);
                    }
                    let h0 = history(s, cx).0;
                    let t = Instant::now();
                    s.outline_move_down(w, cx);
                    let mv = ms(t.elapsed());
                    (collapse, expand, scroll, select, search, mv, 0.0, h0)
                })
                .unwrap_or_default();
            // A structure edit on a tree older than the document is refused, so the next one
            // waits for the background parse of this one (documents of 64 KiB or more).
            let settled = Instant::now();
            let parsed = wait_for(&weak, cx, |s, _, cx| {
                let ed = s.editor.read(cx);
                let rev = ed.app.view_state(ed.view).map(|st| st.revision).ok();
                (s.outline.pending_select.is_none() && rev == Some(s.outline.tree.revision))
                    .then_some(())
            })
            .await;
            let parse_ms = ms(settled.elapsed());
            let demote = weak
                .update_in(cx, |s, w, cx| {
                    let t = Instant::now();
                    s.outline_demote(w, cx);
                    ms(t.elapsed())
                })
                .unwrap_or(f64::MAX);
            let parsed2 = wait_for(&weak, cx, |s, _, cx| {
                let ed = s.editor.read(cx);
                let rev = ed.app.view_state(ed.view).map(|st| st.revision).ok();
                (s.outline.pending_select.is_none() && rev == Some(s.outline.tree.revision))
                    .then_some(())
            })
            .await;
            let ops = (ops.0, ops.1, ops.2, ops.3, ops.4, ops.5, demote, ops.7);
            let edits = weak.update_in(cx, |s, _, cx| history(s, cx).0).unwrap_or(0);
            let undo = weak
                .update_in(cx, |s, _, cx| {
                    let t = Instant::now();
                    s.editor.update(cx, |ed, cx| {
                        let _ = ed.dispatch_command(CommandId::Undo, CommandArgs::None, cx);
                        let _ = ed.dispatch_command(CommandId::Undo, CommandArgs::None, cx);
                    });
                    let took = ms(t.elapsed());
                    (took, text(s, cx) == doc, history(s, cx).0 == ops.7 && edits == ops.7 + 2)
                })
                .unwrap_or_default();
            let rss1 = rss_mib();
            let kp95 = p95(&keys);
            r.measure(
                &format!("P_{name}"),
                format!(
                    "items={items} bytes={} open_ms={:.1} key_p95_ms={kp95:.1} key_max_ms={:.1} n={} \
                     end_ms={end:.1} pageup_ms={page:.1} home_ms={home:.1} collapse_all_ms={:.2} \
                     expand_all_ms={:.2} scroll_ms={:.2} select_ms={:.2} search_ms={:.2} \
                     move_ms={:.2} demote_ms={:.2} reparse_ms={parse_ms:.1} undo2_ms={:.2} \
                     rss_before_mib={rss0:.1} rss_after_mib={rss1:.1}",
                    doc.len(),
                    open.unwrap_or(-1.0),
                    keys.iter().copied().fold(0.0, f64::max),
                    keys.len(),
                    ops.0,
                    ops.1,
                    ops.2,
                    ops.3,
                    ops.4,
                    ops.5,
                    ops.6,
                    undo.0
                ),
            );
            let gui_ops = [ops.0, ops.1, ops.2, ops.3, ops.4, ops.5, ops.6, undo.0, end, page, home];
            r.check(
                &format!("P_{name}_CONTRACTS"),
                open.is_some()
                    && parsed.is_some()
                    && parsed2.is_some()
                    && kp95 <= 50.0
                    && gui_ops.iter().all(|&v| v <= 100.0)
                    && undo.1
                    && undo.2
                    && rss1 <= 256.0,
                format!(
                    "key_p95={kp95:.1}<=50 gui_ops_max={:.1}<=100 undo_restores={} two_edits_one_step_each_and_back={} rss={rss1:.1}<=256",
                    gui_ops.iter().copied().fold(0.0, f64::max),
                    undo.1,
                    undo.2
                ),
            );
            reset_tabs(&weak, cx).await;
        }

        reset_tabs(&weak, cx).await;
        r.lines.push(format!("P8_9_2_STATUS={}", if r.pass { "PASS" } else { "FAIL" }));
        let _ = std::fs::write(&state_path, r.lines.join("\n") + "\n");
        let _ = cx.update(|_, app| app.quit());
    })
    .detach();
}
