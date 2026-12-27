// SPDX-License-Identifier: Apache-2.0

//! Phase 8-8-2 GUI verification (`#[cfg(feature = "gui-test")]` ONLY).
//!
//! Runs inside the real Shell window. Scrollbar operations are mouse events at the
//! positions of the painted scrollbars, handed to the editor's own mouse handlers
//! (`Editor::handle_test_input`: the scrollbar hit test, press, drag and release code
//! the element listeners run). GPUI 0.2.2 does not let an application inject window
//! input, so the OS event path (window hit testing, focus, the window-level drag
//! listener) is verified with real clicks and drags in the real GUI acceptance, not
//! here. Keys go through `Window::dispatch_keystroke` (the real keymap).
//! Every scrollbar check compares the scrollbar of a painted frame with the first line
//! and horizontal offset that the same paint drew (`Editor::paint_probe`).
//!
//! `--p8-8-2-verify` runs the functional items; `--p8-8-2-perf <fixture dir>` measures
//! the foreground display time: from the input event to the end of the paint that shows
//! the new position. The process exits with status 1 when any check fails; the report
//! ends with `P8_8_2_STATUS=PASS|FAIL`.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gpui::{
    AsyncWindowContext, Bounds, Context, Keystroke, Modifiers, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, PlatformInput, Point, ScrollDelta, ScrollWheelEvent,
    TouchPhase, WeakEntity, Window, point, px, size,
};
use momiji_core::{BytePos, LineIndex};
use momiji_storage::Encoding;

use super::Shell;
use super::a6_harness::wait_for;
use super::editor::ScrollbarProbe;
use crate::settings::Language;
use crate::{CommandArgs, CommandId, ViewId, ViewState};

struct Report {
    lines: Vec<String>,
    pass: bool,
    state_path: PathBuf,
}

impl Report {
    fn check(&mut self, id: &str, ok: bool, detail: String) {
        self.pass &= ok;
        self.lines.push(format!(
            "P8_8_2_{id}={} {detail}",
            if ok { "PASS" } else { "FAIL" }
        ));
        let partial = self.state_path.with_file_name("fixture.partial");
        let _ = std::fs::write(partial, self.lines.join("\n"));
    }

    fn info(&mut self, line: String) {
        self.lines.push(line);
    }
}

type Paint = (u64, Option<Instant>, Option<(LineIndex, usize, BytePos)>);

fn paint(s: &Shell, cx: &Context<Shell>) -> Paint {
    s.editor.read(cx).paint_probe
}

fn probe(s: &Shell, cx: &Context<Shell>) -> Option<ScrollbarProbe> {
    s.editor.read(cx).scrollbar_probe()
}

fn state(s: &Shell, cx: &Context<Shell>, view: ViewId) -> Option<ViewState> {
    s.editor.read(cx).app.view_state(view).ok()
}

/// What a scrollbar operation must leave unchanged: revision, selections, dirty flag
/// and the undo / redo depth.
fn effects(s: &Shell, cx: &Context<Shell>, view: ViewId) -> Option<String> {
    let st = state(s, cx, view)?;
    Some(format!(
        "rev={:?} sel={:?} dirty={} undo={} redo={}",
        st.revision, st.selections, st.dirty, st.undo_depth, st.redo_depth
    ))
}

fn keystroke(key: &str) -> Keystroke {
    super::test_os::key(key)
}

async fn send(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext, event: PlatformInput) {
    let _ = weak.update_in(cx, |s, w, cx| {
        s.editor
            .update(cx, |ed, cx| ed.handle_test_input(&event, w, cx));
    });
}

/// Presses at `at` and moves the pressed pointer to `to` within one update, so that no
/// real OS event (the harness window is a real window: a plain mouse move of the
/// physical pointer ends a drag, as it must in normal use) can come in between.
/// Returns whether the press started a thumb drag.
async fn press_move(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    at: Point<Pixels>,
    to: Point<Pixels>,
) -> bool {
    weak.update_in(cx, |s, w, cx| {
        s.editor.update(cx, |ed, cx| {
            ed.handle_test_input(&down(at), w, cx);
            let armed = ed.scrollbar_probe().is_some_and(|b| b.dragging);
            ed.handle_test_input(&moved(to, true), w, cx);
            armed
        })
    })
    .unwrap_or(false)
}

/// The current vertical (or horizontal) thumb of the last paint.
fn thumb_of(s: &Shell, cx: &Context<Shell>, vertical: bool) -> Option<Bounds<Pixels>> {
    let bars = probe(s, cx)?;
    if vertical {
        bars.vertical.1
    } else {
        bars.horizontal.and_then(|h| h.1)
    }
}

/// Types `k` into the editor. Keys go to the focused element, and the harness window is
/// a real window that may lose focus to a real OS event, so the editor is focused first
/// (that a scrollbar operation keeps the focus is checked separately by V2 and V3).
async fn key(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext, k: &str) {
    let _ = weak.update_in(cx, |s, w, cx| {
        let focus = s.editor.read(cx).focus.clone();
        w.focus(&focus);
    });
    let _ = cx.update(|w, app| {
        w.dispatch_keystroke(keystroke(k), app);
    });
}

fn down(at: Point<Pixels>) -> PlatformInput {
    PlatformInput::MouseDown(MouseDownEvent {
        button: MouseButton::Left,
        position: at,
        modifiers: Modifiers::default(),
        click_count: 1,
        first_mouse: false,
    })
}

fn moved(at: Point<Pixels>, pressed: bool) -> PlatformInput {
    PlatformInput::MouseMove(MouseMoveEvent {
        position: at,
        pressed_button: pressed.then_some(MouseButton::Left),
        modifiers: Modifiers::default(),
    })
}

fn up(at: Point<Pixels>) -> PlatformInput {
    PlatformInput::MouseUp(MouseUpEvent {
        button: MouseButton::Left,
        position: at,
        modifiers: Modifiers::default(),
        click_count: 1,
    })
}

fn wheel(at: Point<Pixels>, dx: f32, dy: f32) -> PlatformInput {
    PlatformInput::ScrollWheel(ScrollWheelEvent {
        position: at,
        delta: ScrollDelta::Pixels(point(px(dx), px(dy))),
        modifiers: Modifiers::default(),
        touch_phase: TouchPhase::Moved,
    })
}

fn center(b: Bounds<Pixels>) -> Point<Pixels> {
    point(b.left() + b.size.width / 2., b.top() + b.size.height / 2.)
}

/// Requests frames until a paint newer than `after` has completed, and returns it.
async fn next_paint(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    after: u64,
) -> Option<Paint> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let seen = weak
            .update_in(cx, |s, _, cx| {
                let p = paint(s, cx);
                if p.0 <= after {
                    s.editor.update(cx, |_, cx| cx.notify());
                }
                p
            })
            .ok()?;
        if seen.0 > after {
            return Some(seen);
        }
        cx.background_executor()
            .timer(Duration::from_millis(1))
            .await;
    }
    None
}

/// Two fresh paints, so that the probe reflects the latest state.
async fn settle(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) -> Option<Paint> {
    let now = weak.update_in(cx, |s, _, cx| paint(s, cx).0).ok()?;
    let first = next_paint(weak, cx, now).await?;
    next_paint(weak, cx, first.0).await
}

async fn open(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    path: &Path,
) -> Option<ViewId> {
    let p = path.to_path_buf();
    weak.update_in(cx, |s, w, cx| s.open_path_in_new_tab(p, None, None, w, cx))
        .ok()?;
    let view = wait_for(weak, cx, |s, _, cx| {
        let view = s.editor.read(cx).view;
        let at = s.editor.read(cx).app.document_path(view).ok().flatten()?;
        (at == path && s.phase7.external_watchers.contains_key(&view)).then_some(view)
    })
    .await?;
    let _ = weak.update_in(cx, |s, w, cx| {
        let focus = s.editor.read(cx).focus.clone();
        w.focus(&focus);
    });
    settle(weak, cx).await?;
    Some(view)
}

/// The scrollbar of the last paint agrees with what that paint drew: the vertical
/// offset is the first painted line (wrap off) and the horizontal offset the painted
/// horizontal column.
fn consistent(s: &Shell, cx: &Context<Shell>) -> (bool, String) {
    let p = paint(s, cx);
    let Some(bars) = probe(s, cx) else {
        return (false, "no scrollbars".into());
    };
    let Some((line, column, _)) = p.2 else {
        return (false, "nothing painted".into());
    };
    let vertical = bars.vertical.2;
    let wrap = s.wrap;
    let v_ok = if wrap {
        vertical.offset.floor() as usize == line.0
    } else {
        (vertical.offset - line.0 as f64).abs() < 1e-9
    };
    let h_ok = match bars.horizontal {
        Some((_, _, h)) => !wrap && (h.offset - column as f64).abs() < 1e-9,
        None => wrap,
    };
    (
        v_ok && h_ok,
        format!(
            "painted_line={} painted_col={column} v_offset={:.3}/{:.3} h={:?} wrap={wrap}",
            line.0,
            vertical.offset,
            vertical.max_offset,
            bars.horizontal.map(|(_, _, h)| (h.offset, h.max_offset))
        ),
    )
}

pub(super) fn run(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    cx.spawn_in(window, async move |weak, cx| {
        let root = state_path
            .parent()
            .expect("validated fixture path")
            .join("p882");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::create_dir_all(&root);
        let mut r = Report {
            lines: Vec::new(),
            pass: true,
            state_path: state_path.clone(),
        };
        let _ = weak.update_in(cx, |s, w, cx| {
            s.language = Language::Japanese;
            if s.wrap {
                s.wrap = false;
                s.apply_style(w, cx);
            }
        });

        // ---- V1: a short document keeps the vertical track, without a thumb.
        let short = root.join("v1-short.txt");
        // One line: nothing to scroll (a document with more lines can scroll its last
        // line to the top, as the wheel does, and then has a thumb).
        let _ = std::fs::write(&short, "短い文書");
        let mut v1 = (false, String::from("not opened"));
        if open(&weak, cx, &short).await.is_some() {
            v1 = weak
                .update_in(cx, |s, _, cx| {
                    let Some(bars) = probe(s, cx) else {
                        return (false, "no scrollbars".into());
                    };
                    let (track, thumb, metrics) = bars.vertical;
                    let ok = (f32::from(track.size.width) - 12.0).abs() < 0.01
                        && f32::from(track.size.height) > 100.0
                        && !metrics.scrollable()
                        && thumb.is_none();
                    (
                        ok,
                        format!(
                            "track={track:?} thumb={thumb:?} scrollable={}",
                            metrics.scrollable()
                        ),
                    )
                })
                .unwrap_or((false, "update failed".into()));
        }
        r.check("V1_SHORT_DOCUMENT_TRACK_RESERVED_NO_THUMB", v1.0, v1.1);

        // ---- Long document for the vertical items.
        let long = root.join("v-long.txt");
        let lines = 3000usize;
        let body: String = (0..lines).map(|i| format!("{i:05} 行の内容 line\n")).collect();
        let _ = std::fs::write(&long, &body);
        let Some(v) = open(&weak, cx, &long).await else {
            r.check("V_LONG_OPEN", false, "not opened".into());
            return finish(&weak, cx, &state_path, &root, r);
        };
        let before = weak.update_in(cx, |s, _, cx| effects(s, cx, v)).ok().flatten();

        // ---- V2: track clicks page down / up by (full rows - 1) lines; focus stays out.
        let _ = weak.update_in(cx, |_, w, _| w.blur());
        let _ = settle(&weak, cx).await;
        let start = weak.update_in(cx, |s, _, cx| (paint(s, cx), probe(s, cx))).ok();
        let mut v2 = (false, String::from("no geometry"));
        if let Some((p0, Some(bars))) = start
            && let (track, Some(thumb), m) = bars.vertical
        {
            let below = point(track.left() + px(6.), (thumb.bottom() + track.bottom()) / 2.);
            send(&weak, cx, down(below)).await;
            send(&weak, cx, up(below)).await;
            let after_down = settle(&weak, cx).await;
            let paged = after_down.and_then(|p| p.2).map(|(l, _, _)| l.0);
            let page = weak
                .update_in(cx, |s, _, cx| {
                    s.editor.read(cx).frame_metrics().0
                })
                .unwrap_or(0);
            let bars2 = weak.update_in(cx, |s, _, cx| probe(s, cx)).ok().flatten();
            let above = bars2
                .as_ref()
                .and_then(|b| b.vertical.1)
                .map(|thumb| point(track.left() + px(6.), (track.top() + thumb.top()) / 2.));
            let mut back = None;
            if let Some(above) = above {
                send(&weak, cx, down(above)).await;
                send(&weak, cx, up(above)).await;
                back = settle(&weak, cx).await.and_then(|p| p.2).map(|(l, _, _)| l.0);
            }
            let (focused, cons) = weak
                .update_in(cx, |s, w, cx| {
                    (s.editor.read(cx).focus.is_focused(w), consistent(s, cx))
                })
                .unwrap_or((true, (false, String::new())));
            let first = p0.2.map(|(l, _, _)| l.0);
            // A page is the number of full rows minus one; the painted rows include a
            // partly visible last row.
            let ok = first == Some(0)
                && paged.is_some_and(|l| l > 0 && l + 2 >= page.saturating_sub(1) && l < page)
                && back == Some(0)
                && !focused
                && cons.0
                && m.scrollable();
            v2 = (
                ok,
                format!(
                    "first={first:?} after_page_down={paged:?} painted_rows={page} after_page_up={back:?} editor_focused_after={focused} {}",
                    cons.1
                ),
            );
        }
        r.check("V2_TRACK_CLICK_PAGES_WITHOUT_FOCUS", v2.0, v2.1);

        // ---- V3: dragging the thumb reaches the exact last and first position, and the
        // drag follows the pointer outside the track (window-level listener).
        let _ = weak.update_in(cx, |s, w, cx| {
            let focus = s.editor.read(cx).focus.clone();
            w.focus(&focus);
        });
        let _ = settle(&weak, cx).await;
        let mut v3 = (false, String::from("no geometry"));
        let geometry = weak.update_in(cx, |s, _, cx| probe(s, cx)).ok().flatten();
        if let Some(bars) = geometry
            && let (track, Some(thumb), m) = bars.vertical
        {
            // Far below the window's text area, left of the track.
            let low = point(track.left() - px(300.), track.bottom() + px(400.));
            let mut pressed = press_move(&weak, cx, center(thumb), low).await;
            let at_end = settle(&weak, cx).await.and_then(|p| p.2).map(|(l, _, _)| l.0);
            let end_offset = weak
                .update_in(cx, |s, _, cx| probe(s, cx).map(|b| (b.vertical.2.offset, b.vertical.2.max_offset)))
                .ok()
                .flatten();
            // Back up with a second press on the thumb where it now is (the first drag
            // may have been ended by a real pointer move while the harness waited for
            // the paint).
            let high = point(track.left(), track.top() - px(400.));
            let thumb_end = weak
                .update_in(cx, |s, _, cx| thumb_of(s, cx, true))
                .ok()
                .flatten()
                .unwrap_or(thumb);
            pressed &= press_move(&weak, cx, center(thumb_end), high).await;
            let at_start = settle(&weak, cx).await.and_then(|p| p.2).map(|(l, _, _)| l.0);
            send(&weak, cx, up(high)).await;
            let _ = settle(&weak, cx).await;
            let (released, focused, cons) = weak
                .update_in(cx, |s, w, cx| {
                    (
                        probe(s, cx).is_some_and(|b| !b.dragging),
                        s.editor.read(cx).focus.is_focused(w),
                        consistent(s, cx),
                    )
                })
                .unwrap_or((false, false, (false, String::new())));
            let last_line = lines; // the empty line after the final newline
            let ok = pressed
                && at_end == Some(m.max_offset as usize)
                && m.max_offset as usize == last_line
                && end_offset.is_some_and(|(o, max)| (o - max).abs() < 1e-9)
                && at_start == Some(0)
                && released
                && focused
                && cons.0;
            v3 = (
                ok,
                format!(
                    "pressed={pressed} at_end={at_end:?} max_offset={} end_offset={end_offset:?} at_start={at_start:?} released={released} focus_kept={focused} {}",
                    m.max_offset, cons.1
                ),
            );
        }
        r.check("V3_THUMB_DRAG_REACHES_BOTH_ENDS", v3.0, v3.1);

        // ---- V4: keys, goto, bookmarks, edits, undo and the wheel move the same position
        // that the scrollbar shows.
        let mut steps = Vec::new();
        let mut all = true;
        for step in [
            "cmd-down", "cmd-up", "pagedown", "pagedown", "pageup", "goto-1500", "bookmark-200",
            "edit", "undo", "redo-undo", "wheel-down", "wheel-up", "end-line",
        ] {
            match step {
                "goto-1500" => {
                    let _ = weak.update_in(cx, |s, _, cx| {
                        s.editor.update(cx, |ed, cx| {
                            let _ = ed.dispatch_command(CommandId::GotoLine, CommandArgs::Line(1500), cx);
                        })
                    });
                }
                "bookmark-200" => {
                    let _ = weak.update_in(cx, |s, _, cx| {
                        s.editor.update(cx, |ed, cx| {
                            let _ = ed.dispatch_command(CommandId::GotoLine, CommandArgs::Line(200), cx);
                            let _ = ed.dispatch_command(CommandId::ToggleBookmark, CommandArgs::None, cx);
                            let _ = ed.dispatch_command(CommandId::GotoLine, CommandArgs::Line(2900), cx);
                            let _ = ed.dispatch_command(CommandId::NextBookmark, CommandArgs::None, cx);
                        })
                    });
                }
                "edit" => {
                    let _ = weak.update_in(cx, |s, _, cx| {
                        s.editor.update(cx, |ed, cx| {
                            let _ = ed.dispatch_command(CommandId::GotoLine, CommandArgs::Line(2500), cx);
                            let _ = ed.dispatch_command(CommandId::ReplaceSelection, CommandArgs::Text("追加\n".into()), cx);
                        })
                    });
                }
                "undo" => {
                    let _ = weak.update_in(cx, |s, _, cx| {
                        s.editor.update(cx, |ed, cx| {
                            let _ = ed.dispatch_command(CommandId::GotoLine, CommandArgs::Line(1), cx);
                            let _ = ed.dispatch_command(CommandId::Undo, CommandArgs::None, cx);
                        })
                    });
                }
                "redo-undo" => {
                    let _ = weak.update_in(cx, |s, _, cx| {
                        s.editor.update(cx, |ed, cx| {
                            let _ = ed.dispatch_command(CommandId::Redo, CommandArgs::None, cx);
                            let _ = ed.dispatch_command(CommandId::Undo, CommandArgs::None, cx);
                        })
                    });
                }
                "wheel-down" | "wheel-up" => {
                    let at = weak
                        .update_in(cx, |s, _, cx| s.editor.read(cx).frame_bounds().map(center))
                        .ok()
                        .flatten();
                    if let Some(at) = at {
                        let dy = if step == "wheel-down" { -400.0 } else { 160.0 };
                        send(&weak, cx, wheel(at, 0.0, dy)).await;
                    }
                }
                "end-line" => {
                    let _ = weak.update_in(cx, |s, _, cx| {
                        s.editor.update(cx, |ed, cx| {
                            let _ = ed.dispatch_command(CommandId::GotoLine, CommandArgs::Line(3000), cx);
                        })
                    });
                }
                k => key(&weak, cx, k).await,
            }
            let p = settle(&weak, cx).await;
            let (ok, detail) = weak
                .update_in(cx, |s, _, cx| consistent(s, cx))
                .unwrap_or((false, "update failed".into()));
            all &= ok && p.is_some();
            steps.push(format!("{step}:{}", detail));
        }
        let text_back = weak
            .update_in(cx, |s, _, cx| {
                let snap = s.editor.read(cx).app.snapshot(v).ok()?;
                snap.text(BytePos(0)..BytePos(snap.byte_len())).ok()
            })
            .ok()
            .flatten();
        r.check(
            "V4_KEYS_JUMPS_EDITS_WHEEL_IN_SYNC",
            all && text_back.as_deref() == Some(body.as_str()),
            steps.join(" | "),
        );

        // ---- V5: font size, window size and wrap changes keep the bar in sync; with wrap
        // on there is no horizontal bar.
        let mut v5 = Vec::new();
        let mut v5_ok = true;
        let original_size = weak.update_in(cx, |_, w, _| w.viewport_size()).ok();
        for step in ["font-24", "font-15", "resize-small", "resize-back", "wrap-on", "wrap-off"] {
            let _ = weak.update_in(cx, |s, w, cx| match step {
                "font-24" => s.set_font_size(24.0, false, w, cx),
                "font-15" => s.set_font_size(15.0, false, w, cx),
                "resize-small" => w.resize(size(px(720.), px(480.))),
                "resize-back" => {
                    if let Some(sz) = original_size {
                        w.resize(sz);
                    }
                }
                "wrap-on" | "wrap-off" => {
                    s.wrap = step == "wrap-on";
                    s.apply_style(w, cx);
                }
                _ => {}
            });
            let _ = settle(&weak, cx).await;
            let (ok, detail) = weak
                .update_in(cx, |s, _, cx| consistent(s, cx))
                .unwrap_or((false, "update failed".into()));
            v5_ok &= ok;
            v5.push(format!("{step}:{detail}"));
        }
        r.check("V5_FONT_RESIZE_WRAP_IN_SYNC", v5_ok, v5.join(" | "));

        let after = weak.update_in(cx, |s, _, cx| effects(s, cx, v)).ok().flatten();
        r.info(format!("P8_8_2_INFO_EFFECTS before={before:?} after={after:?}"));

        // ---- N1: scrollbar operations alone change nothing but the position.
        let fresh = root.join("n1.txt");
        let _ = std::fs::write(&fresh, &body);
        let mut n1 = (false, String::from("not opened"));
        if let Some(v) = open(&weak, cx, &fresh).await {
            let _ = weak.update_in(cx, |s, _, cx| {
                s.editor.update(cx, |ed, cx| {
                    let _ = ed.dispatch_command(CommandId::GotoLine, CommandArgs::Line(10), cx);
                    let _ = ed.dispatch_command(CommandId::ReplaceSelection, CommandArgs::Text("x".into()), cx);
                })
            });
            let _ = settle(&weak, cx).await;
            let before = weak.update_in(cx, |s, _, cx| effects(s, cx, v)).ok().flatten();
            let geometry = weak.update_in(cx, |s, _, cx| probe(s, cx)).ok().flatten();
            let mut operated = false;
            let mut moved_view = (None, None, None);
            if let Some(bars) = geometry
                && let (track, Some(thumb), _) = bars.vertical
            {
                operated = true;
                moved_view.0 = weak.update_in(cx, |s, _, cx| paint(s, cx).2).ok().flatten();
                let below = point(track.left() + px(6.), track.bottom() - px(4.));
                send(&weak, cx, down(below)).await;
                send(&weak, cx, up(below)).await;
                moved_view.1 = settle(&weak, cx).await.and_then(|p| p.2);
                let grab = weak
                    .update_in(cx, |s, _, cx| probe(s, cx).and_then(|b| b.vertical.1))
                    .ok()
                    .flatten()
                    .unwrap_or(thumb);
                press_move(&weak, cx, center(grab), point(track.left(), track.top() + px(40.))).await;
                let _ = settle(&weak, cx).await;
                send(&weak, cx, up(point(track.left(), track.top() + px(40.)))).await;
                moved_view.2 = settle(&weak, cx).await.and_then(|p| p.2);
            }
            let after = weak.update_in(cx, |s, _, cx| effects(s, cx, v)).ok().flatten();
            // Without a thumb nothing was operated: that is a failure, not a pass.
            // The track click and the drag must really have moved the view (review
            // cycle 2 LOW-D): first painted line before, after the click, after the drag.
            let line = |p: Option<(LineIndex, usize, BytePos)>| p.map(|(l, _, _)| l.0);
            let scrolled = line(moved_view.0) != line(moved_view.1)
                && line(moved_view.1) != line(moved_view.2);
            n1 = (
                operated && scrolled && before.is_some() && before == after,
                format!(
                    "operated={operated} lines={:?}/{:?}/{:?} before={before:?} after={after:?}",
                    line(moved_view.0),
                    line(moved_view.1),
                    line(moved_view.2)
                ),
            );
        }
        r.check("N1_SCROLLBAR_KEEPS_TEXT_SELECTION_DIRTY_UNDO", n1.0, n1.1);

        // ---- H1: wrap off, a long mixed line: the horizontal bar reaches the line end
        // (the last character is painted inside the text area) and the line start.
        let wide = root.join("h1-wide.txt");
        let mut line = String::new();
        for i in 0..600 {
            line.push_str(match i % 6 {
                0 => "abc",
                1 => "全角",
                2 => "\t",
                3 => "e\u{301}",
                4 => "😀",
                _ => "👨‍👩‍👧",
            });
        }
        line.push('終');
        let wide_text = format!("{line}\n短い行\n");
        let _ = std::fs::write(&wide, &wide_text);
        let end_char = BytePos(line.len() - '終'.len_utf8());
        let mut h1 = (false, String::from("not opened"));
        if open(&weak, cx, &wide).await.is_some() {
            let geometry = weak.update_in(cx, |s, _, cx| probe(s, cx)).ok().flatten();
            if let Some(bars) = geometry
                && let Some((track, Some(thumb), m)) = bars.horizontal
            {
                let right = point(track.right() + px(600.), track.top());
                press_move(&weak, cx, center(thumb), right).await;
                let _ = settle(&weak, cx).await;
                send(&weak, cx, up(right)).await;
                let _ = settle(&weak, cx).await;
                let at_right = weak
                    .update_in(cx, |s, _, cx| {
                        let ed = s.editor.read(cx);
                        (ed.horizontal_offset(), ed.painted_rect(end_char), consistent(s, cx))
                    })
                    .ok();
                let left = point(track.left() - px(600.), track.top());
                let thumb_now = weak
                    .update_in(cx, |s, _, cx| {
                        probe(s, cx).and_then(|b| b.horizontal).and_then(|h| h.1)
                    })
                    .ok()
                    .flatten()
                    .unwrap_or(thumb);
                press_move(&weak, cx, center(thumb_now), left).await;
                let _ = settle(&weak, cx).await;
                send(&weak, cx, up(left)).await;
                let _ = settle(&weak, cx).await;
                let at_left = weak.update_in(cx, |s, _, cx| s.editor.read(cx).horizontal_offset()).ok();
                if let Some((offset, rect, cons)) = at_right {
                    let visible = rect.is_some_and(|(r, right)| r.right() <= right + px(0.5));
                    h1 = (
                        offset == m.max_offset as usize
                            && offset > 0
                            && visible
                            && at_left == Some(0)
                            && cons.0,
                        format!(
                            "max={} at_right={offset} end_char_rect={rect:?} at_left={at_left:?} {}",
                            m.max_offset, cons.1
                        ),
                    );
                }
            } else {
                h1.1 = "no horizontal thumb".into();
            }
        }
        r.check("H1_HORIZONTAL_THUMB_REACHES_LINE_END_AND_START", h1.0, h1.1);

        // ---- H2: horizontal wheel / trackpad deltas and the End key (caret auto-scroll)
        // move the same offset the bar shows; track clicks page; wrap on removes the bar.
        let mut h2 = Vec::new();
        let mut h2_ok = true;
        let at = weak
            .update_in(cx, |s, _, cx| s.editor.read(cx).frame_bounds().map(center))
            .ok()
            .flatten();
        if let Some(at) = at {
            send(&weak, cx, wheel(at, -300.0, 0.0)).await;
            let _ = settle(&weak, cx).await;
            let (ok, d) = weak.update_in(cx, |s, _, cx| consistent(s, cx)).unwrap_or_default();
            let moved_by_wheel = weak.update_in(cx, |s, _, cx| s.editor.read(cx).horizontal_offset()).unwrap_or(0);
            h2_ok &= ok && moved_by_wheel > 0;
            h2.push(format!("wheel:{moved_by_wheel}:{d}"));
        }
        let _ = weak.update_in(cx, |s, w, cx| {
            let focus = s.editor.read(cx).focus.clone();
            w.focus(&focus);
            s.editor.update(cx, |ed, cx| {
                let _ = ed.dispatch_command(CommandId::GotoLine, CommandArgs::Line(1), cx);
            });
        });
        key(&weak, cx, "end").await;
        let _ = settle(&weak, cx).await;
        let (ok, d) = weak.update_in(cx, |s, _, cx| consistent(s, cx)).unwrap_or_default();
        let caret_visible = weak
            .update_in(cx, |s, _, cx| {
                let ed = s.editor.read(cx);
                let head = ed.app.view_state(ed.view).ok()?.selections.first()?.head;
                Some(ed.painted_rect(head).is_some())
            })
            .ok()
            .flatten()
            == Some(true);
        h2_ok &= ok && caret_visible;
        h2.push(format!("end_key:caret_painted={caret_visible}:{d}"));
        key(&weak, cx, "cmd-left").await;
        let _ = settle(&weak, cx).await;
        let back = weak.update_in(cx, |s, _, cx| s.editor.read(cx).horizontal_offset()).unwrap_or(1);
        h2_ok &= back == 0;
        h2.push(format!("line_start:{back}"));
        let geometry = weak.update_in(cx, |s, _, cx| probe(s, cx)).ok().flatten();
        if let Some((track, Some(thumb), _)) = geometry.and_then(|b| b.horizontal) {
            let click = point((thumb.right() + track.right()) / 2., track.top() + px(6.));
            send(&weak, cx, down(click)).await;
            send(&weak, cx, up(click)).await;
            let _ = settle(&weak, cx).await;
            let paged = weak.update_in(cx, |s, _, cx| s.editor.read(cx).horizontal_offset()).unwrap_or(0);
            let (ok, d) = weak.update_in(cx, |s, _, cx| consistent(s, cx)).unwrap_or_default();
            h2_ok &= ok && paged > 0;
            h2.push(format!("track_click:{paged}:{d}"));
        } else {
            h2_ok = false;
            h2.push("track_click:no thumb".into());
        }
        let _ = weak.update_in(cx, |s, w, cx| {
            s.wrap = true;
            s.apply_style(w, cx);
        });
        let _ = settle(&weak, cx).await;
        let no_bar = weak
            .update_in(cx, |s, _, cx| {
                probe(s, cx).is_some_and(|b| b.horizontal.is_none() && b.corner.is_none())
                    && s.editor.read(cx).horizontal_offset() == 0
            })
            .unwrap_or(false);
        h2_ok &= no_bar;
        h2.push(format!("wrap_on_no_bar:{no_bar}"));
        let _ = weak.update_in(cx, |s, w, cx| {
            s.wrap = false;
            s.apply_style(w, cx);
        });
        let _ = settle(&weak, cx).await;
        r.check("H2_WHEEL_CARET_TRACK_AND_WRAP", h2_ok, h2.join(" | "));

        // ---- V6: wrapping on, a document of one long line: the bar is active (the
        // wheel scrolls through the wrapped rows) and dragging to the end shows its end.
        let one = root.join("v6-one-line.txt");
        let one_text: String = "折り返し one long line 😀 ".repeat(1500);
        let _ = std::fs::write(&one, &one_text);
        let _ = weak.update_in(cx, |s, w, cx| {
            s.wrap = true;
            s.apply_style(w, cx);
        });
        let mut v6 = (false, String::from("not opened"));
        if open(&weak, cx, &one).await.is_some() {
            let geometry = weak.update_in(cx, |s, _, cx| probe(s, cx)).ok().flatten();
            if let Some(bars) = geometry
                && let (track, Some(thumb), m) = bars.vertical
            {
                let start = weak.update_in(cx, |s, _, cx| paint(s, cx).2).ok().flatten();
                let low = point(track.left(), track.bottom() + px(300.));
                press_move(&weak, cx, center(thumb), low).await;
                let _ = settle(&weak, cx).await;
                send(&weak, cx, up(low)).await;
                let end = settle(&weak, cx).await.and_then(|p| p.2);
                let end_visible = weak
                    .update_in(cx, |s, _, cx| {
                        s.editor
                            .read(cx)
                            .painted_rect(BytePos(one_text.len() - ' '.len_utf8()))
                            .is_some()
                    })
                    .unwrap_or(false);
                let (cons, detail) = weak
                    .update_in(cx, |s, _, cx| consistent(s, cx))
                    .unwrap_or_default();
                v6 = (
                    m.scrollable()
                        && start.is_some_and(|(_, _, b)| b.0 == 0)
                        && end.is_some_and(|(l, _, b)| l.0 == 0 && b.0 > 0)
                        && end_visible
                        && cons,
                    format!(
                        "max_offset={:.3} start={start:?} end={end:?} end_of_line_painted={end_visible} {detail}",
                        m.max_offset
                    ),
                );
            } else {
                v6.1 = "no vertical thumb".into();
            }
        }
        let _ = weak.update_in(cx, |s, w, cx| {
            s.wrap = false;
            s.apply_style(w, cx);
        });
        let _ = settle(&weak, cx).await;
        r.check("V6_WRAPPED_SINGLE_LINE_SCROLLS_TO_ITS_END", v6.0, v6.1);

        // ---- L1: a Shift_JIS document opens editable through the production open path
        // (CP932 by default, the characters read the same), and saves back byte-exactly.
        let sjis = root.join("l1-sjis.txt");
        let sjis_text = "シフトJISの文書です。\r\n二行目\r\n";
        let original = momiji_storage::encode(sjis_text, Encoding::ShiftJis, false, None).unwrap_or_default();
        let _ = std::fs::write(&sjis, &original);
        let mut l1 = (false, String::from("not opened"));
        if let Some(v) = open(&weak, cx, &sjis).await {
            let (ro, encoding) = weak
                .update_in(cx, |s, _, cx| {
                    let ed = s.editor.read(cx);
                    (
                        ed.app.view_state(v).map(|st| st.read_only).ok(),
                        ed.app.file_info(v).map(|i| i.encoding).ok(),
                    )
                })
                .unwrap_or((None, None));
            let _ = weak.update_in(cx, |s, _, cx| {
                s.editor.update(cx, |ed, cx| {
                    let end = ed.app.snapshot(v).map(|sn| sn.byte_len()).unwrap_or(0);
                    let _ = ed.app.dispatch(
                        v,
                        CommandId::SetSelection,
                        CommandArgs::Selections(vec![momiji_core::Selection {
                            anchor: BytePos(end),
                            head: BytePos(end),
                        }]),
                    );
                    let _ = ed.dispatch_command(CommandId::ReplaceSelection, CommandArgs::Text("追記\r\n".into()), cx);
                })
            });
            let _ = weak.update_in(cx, |s, w, cx| {
                s.notice = None;
                s.begin_save_with_encoding(v, None, None, w, cx);
            });
            let saved = wait_for(&weak, cx, |s, _, cx| {
                let st = s.editor.read(cx).app.view_state(v).ok()?;
                (!st.dirty && !matches!(st.save, crate::SaveStatus::InProgress)).then_some(())
            })
            .await
            .is_some();
            let disk = std::fs::read(&sjis).unwrap_or_default();
            let mut want = original.clone();
            want.extend(momiji_storage::encode("追記\r\n", Encoding::ShiftJis, false, None).unwrap_or_default());
            l1 = (
                ro == Some(false) && encoding == Some(Encoding::Cp932) && saved && disk == want,
                format!(
                    "read_only={ro:?} encoding={encoding:?} saved={saved} bytes_ok={}",
                    disk == want
                ),
            );
        }
        r.check("L1_SHIFT_JIS_OPENS_EDITABLE_AND_SAVES_EXACT", l1.0, l1.1);

        // ---- S1 (state only): a long notice is kept whole (its full text stays available
        // for the detail dialog) and the format label stays filled while it is shown.
        // This does NOT check the rendered layout: that the notice is cut short and the
        // essentials stay visible is verified in the real GUI acceptance.
        let long_notice: String = "長い通知の本文です。".repeat(40);
        let _ = weak.update_in(cx, |s, _, cx| {
            s.notice = Some(long_notice.clone().into());
            cx.notify();
        });
        let _ = settle(&weak, cx).await;
        let s1 = weak
            .update_in(cx, |s, _, cx| {
                let format = s.format_label(cx).to_string();
                let notice_kept = s.notice.as_ref().is_some_and(|n| n.as_ref() == long_notice);
                (
                    notice_kept && !format.is_empty(),
                    format!("format_label={format:?} notice_len={}", long_notice.chars().count()),
                )
            })
            .unwrap_or((false, "update failed".into()));
        let _ = weak.update_in(cx, |s, _, _| s.notice = None);
        r.check("S1_LONG_NOTICE_STATE_ONLY_LAYOUT_IN_REAL_GUI", s1.0, s1.1);

        finish(&weak, cx, &state_path, &root, r);
    })
    .detach();
}

fn finish(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    state_path: &Path,
    root: &Path,
    r: Report,
) {
    let mut report = r.lines.join("\n");
    report.push_str(&format!(
        "\nP8_8_2_STATUS={}\n",
        if r.pass { "PASS" } else { "FAIL" }
    ));
    let _ = std::fs::remove_dir_all(root);
    super::harness::finish(weak, cx, state_path, &report, r.pass);
}

fn stats(mut values: Vec<f64>) -> (f64, f64, f64) {
    if values.is_empty() {
        return (f64::NAN, f64::NAN, f64::NAN);
    }
    values.sort_by(|a, b| a.total_cmp(b));
    let at = |q: f64| {
        values[((values.len() as f64 * q).ceil() as usize)
            .saturating_sub(1)
            .min(values.len() - 1)]
    };
    (at(0.5), at(0.95), *values.last().unwrap_or(&f64::NAN))
}

/// `--p8-8-2-perf <dir>`: foreground display time for scrolling. For each fixture in
/// `dir` (opened with the production open path) and each operation, `WARMUP` unmeasured
/// and `SAMPLES` measured repetitions: t0 just before the input event is dispatched,
/// t1 at the end of the first editor paint whose first painted line / offset differs
/// from the one before the event (the paint that shows the result).
pub(super) fn run_perf(
    state_path: PathBuf,
    fixtures: PathBuf,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    const WARMUP: usize = 5;
    const SAMPLES: usize = 40;
    cx.spawn_in(window, async move |weak, cx| {
        let mut r = Report {
            lines: Vec::new(),
            pass: true,
            state_path: state_path.clone(),
        };
        let _ = weak.update_in(cx, |s, w, cx| {
            s.language = Language::Japanese;
            if s.wrap {
                s.wrap = false;
                s.apply_style(w, cx);
            }
        });
        let mut names: Vec<_> = std::fs::read_dir(&fixtures)
            .map(|d| {
                d.filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|x| x == "txt"))
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        let mut worst = 0.0f64;
        for path in names {
            let label = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            let opened_at = Instant::now();
            let Some(view) = open(&weak, cx, &path).await else {
                r.check(&format!("PERF_{label}_OPEN"), false, "not opened".into());
                continue;
            };
            let open_ms = opened_at.elapsed().as_secs_f64() * 1000.0;
            let line_count = weak
                .update_in(cx, |s, _, cx| {
                    s.editor
                        .read(cx)
                        .app
                        .snapshot(view)
                        .map(|snap| snap.line_count())
                        .ok()
                })
                .ok()
                .flatten()
                .unwrap_or(1);
            let read_only = weak
                .update_in(cx, |s, _, cx| s.editor.read(cx).app.view_state(view).map(|st| st.read_only).ok())
                .ok()
                .flatten();
            for wrap in [false, true] {
                let _ = weak.update_in(cx, |s, w, cx| {
                    s.wrap = wrap;
                    s.apply_style(w, cx);
                    s.editor.update(cx, |ed, cx| {
                        let _ = ed.dispatch_command(CommandId::GotoLine, CommandArgs::Line(1), cx);
                    });
                });
                let _ = settle(&weak, cx).await;
                let ops: &[&str] = if wrap {
                    &["wheel", "track", "drag", "jump-end", "search"]
                } else {
                    &["wheel", "track", "drag", "jump-end", "search", "h-drag"]
                };
                for op in ops {
                    if *op == "h-drag"
                        && !weak
                            .update_in(cx, |s, _, cx| {
                                probe(s, cx).is_some_and(|b| {
                                    b.horizontal.is_some_and(|(_, thumb, _)| thumb.is_some())
                                })
                            })
                            .unwrap_or(false)
                    {
                        // Every visible line fits: there is no horizontal thumb to drag.
                        r.info(format!(
                            "P8_8_2_PERF_{label}_NOWRAP_h-drag=NOT_APPLICABLE no horizontal thumb (all visible lines fit)"
                        ));
                        continue;
                    }
                    let mut samples = Vec::new();
                    let mut missed = 0usize;
                    for i in 0..(WARMUP + SAMPLES) {
                        let before = weak.update_in(cx, |s, _, cx| (paint(s, cx), probe(s, cx))).ok();
                        let Some((p0, Some(bars))) = before else {
                            missed += 1;
                            continue;
                        };
                        let text = weak.update_in(cx, |s, _, cx| s.editor.read(cx).frame_bounds()).ok().flatten();
                        let event: Option<PlatformInput> = match *op {
                            "wheel" => text.map(|b| wheel(center(b), 0.0, if i % 2 == 0 { -240.0 } else { 120.0 })),
                            "track" => bars.vertical.1.map(|thumb| {
                                let track = bars.vertical.0;
                                if thumb.bottom() + px(8.) < track.bottom() {
                                    down(point(track.left() + px(6.), track.bottom() - px(4.)))
                                } else {
                                    down(point(track.left() + px(6.), track.top() + px(4.)))
                                }
                            }),
                            "drag" => None,
                            "h-drag" => None,
                            _ => None,
                        };
                        // Drags need a pressed thumb, then the move.
                        let mut drag_from = None;
                        let event = match *op {
                            "drag" | "h-drag" => {
                                let bar = if *op == "drag" { Some(bars.vertical) } else { bars.horizontal };
                                let Some((track, Some(thumb), _)) = bar else {
                                    missed += 1;
                                    continue;
                                };
                                let fraction = ((i * 37) % 100) as f32 / 100.0;
                                let target = if *op == "drag" {
                                    point(center(thumb).x, track.top() + track.size.height * fraction)
                                } else {
                                    point(track.left() + track.size.width * fraction, center(thumb).y)
                                };
                                // Press and move go together (see `press_move`); the
                                // press itself does not move the view.
                                drag_from = Some(center(thumb));
                                Some(moved(target, true))
                            }
                            _ => event,
                        };
                        let p0 = if matches!(*op, "drag" | "h-drag") {
                            weak.update_in(cx, |s, _, cx| paint(s, cx)).unwrap_or(p0)
                        } else {
                            p0
                        };
                        let t0 = Instant::now();
                        match (*op, event) {
                            (_, Some(PlatformInput::MouseMove(m))) if drag_from.is_some() => {
                                press_move(&weak, cx, drag_from.unwrap_or_default(), m.position).await;
                            }
                            (_, Some(e)) => send(&weak, cx, e).await,
                            ("jump-end", None) => key(&weak, cx, if i % 2 == 0 { "cmd-down" } else { "cmd-up" }).await,
                            ("search", None) => {
                                // A line inside the document, a different one each time.
                                let target = 1 + (i * 7919) % line_count.max(1);
                                let _ = weak.update_in(cx, |s, _, cx| {
                                    s.editor.update(cx, |ed, cx| {
                                        let _ = ed.dispatch_command(CommandId::GotoLine, CommandArgs::Line(target), cx);
                                    })
                                });
                            }
                            _ => {
                                missed += 1;
                                continue;
                            }
                        }
                        // The paint that shows the new position.
                        let mut shown = None;
                        let deadline = Instant::now() + Duration::from_secs(2);
                        while Instant::now() < deadline {
                            let p = weak.update_in(cx, |s, _, cx| paint(s, cx)).ok();
                            if let Some(p) = p
                                && p.0 > p0.0
                                && p.2 != p0.2
                            {
                                shown = p.1;
                                break;
                            }
                            cx.background_executor().timer(Duration::from_millis(1)).await;
                        }
                        if matches!(*op, "drag" | "h-drag" | "track") {
                            let at = weak.update_in(cx, |s, _, cx| s.editor.read(cx).frame_bounds().map(center)).ok().flatten().unwrap_or_default();
                            send(&weak, cx, up(at)).await;
                            let _ = settle(&weak, cx).await;
                        }
                        match shown {
                            Some(t1) if i >= WARMUP => {
                                samples.push(t1.saturating_duration_since(t0).as_secs_f64() * 1000.0)
                            }
                            Some(_) => {}
                            // The position did not change (for example already at the end):
                            // not a display sample.
                            None => missed += 1,
                        }
                    }
                    let n = samples.len();
                    let (median, p95, max) = stats(samples);
                    let ok = n >= SAMPLES / 2 && p95 < 50.0;
                    if p95.is_finite() {
                        worst = worst.max(p95);
                    }
                    r.check(
                        &format!("PERF_{label}_{}_{op}", if wrap { "WRAP" } else { "NOWRAP" }),
                        ok,
                        format!(
                            "samples={n} missed={missed} warmup={WARMUP} median_ms={median:.2} p95_ms={p95:.2} max_ms={max:.2} read_only={read_only:?} open_ms={open_ms:.0}"
                        ),
                    );
                }
            }
            let rss = super::phase7_harness::self_rss_mib();
            r.info(format!("P8_8_2_INFO_RSS_{label} rss_mib={rss:.1}"));
            let _ = weak.update_in(cx, |s, w, cx| {
                if s.tabs.len() > 1 {
                    s.remove_tab(s.tabs.len() - 1, w, cx);
                }
            });
            let _ = settle(&weak, cx).await;
        }
        r.info(format!("P8_8_2_INFO_WORST_P95_MS={worst:.2}"));
        let root = state_path.with_file_name("p882-perf-none");
        finish(&weak, cx, &state_path, &root, r);
    })
    .detach();
}
