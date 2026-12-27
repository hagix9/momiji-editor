// SPDX-License-Identifier: Apache-2.0

//! Phase 8-8-4 GUI verification (`#[cfg(feature = "gui-test")]` ONLY).
//!
//! Runs inside the real Shell window and drives the production paths: the restore-slot
//! removal (A-1), the stale identity-probe completion (A-3), line-target opens through the
//! duplicate check (A-4), the external-change banner title (A-5), the editing commands
//! through the real keymap (`Window::dispatch_keystroke`) and real actions
//! (`Window::dispatch_action`), the common edit guard (IME composition, read-only,
//! placeholder, text field) and the two-file drop setting (F). Typed text goes through the
//! editor's `EntityInputHandler` exactly as AppKit delivers it. Real IME, real menus and real
//! mouse input are verified in the real GUI acceptance, not here.
//!
//! The process exits with status 1 when any check fails; the report ends with
//! `P8_8_4_STATUS=PASS|FAIL`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui::{AsyncWindowContext, Context, EntityInputHandler, Keystroke, WeakEntity, Window};
use momiji_core::{BytePos, LineIndex, Selection};

use super::Shell;
use super::a6_harness::wait_for;
use super::tab_ops::{self, CloseSet};
use crate::settings::Language;
use crate::{CommandArgs, CommandId, SaveStatus, ViewId};

struct Report {
    lines: Vec<String>,
    pass: bool,
    state_path: PathBuf,
}

impl Report {
    fn check(&mut self, id: &str, ok: bool, detail: String) {
        self.pass &= ok;
        self.lines.push(format!(
            "P8_8_4_{id}={} {detail}",
            if ok { "PASS" } else { "FAIL" }
        ));
        let partial = self.state_path.with_file_name("fixture.partial");
        let _ = std::fs::write(partial, self.lines.join("\n"));
    }
}

fn text_of(s: &Shell, cx: &Context<Shell>, view: ViewId) -> Option<String> {
    let snap = s.editor.read(cx).app.snapshot(view).ok()?;
    snap.text(BytePos(0)..BytePos(snap.byte_len())).ok()
}

fn active_text(s: &Shell, cx: &Context<Shell>) -> String {
    let view = s.editor.read(cx).view;
    text_of(s, cx, view).unwrap_or_default()
}

fn selections(s: &Shell, cx: &Context<Shell>) -> Vec<Selection> {
    let ed = s.editor.read(cx);
    ed.app
        .view_state(ed.view)
        .map(|st| st.selections)
        .unwrap_or_default()
}

fn set_text(s: &mut Shell, cx: &mut Context<Shell>, text: &str) {
    s.editor.update(cx, |ed, _| {
        let view = ed.view;
        let len = ed.app.snapshot(view).map_or(0, |snap| snap.byte_len());
        let _ = ed.app.dispatch(
            view,
            CommandId::SetSelection,
            CommandArgs::Selections(vec![Selection {
                anchor: BytePos(0),
                head: BytePos(len),
            }]),
        );
        let _ = ed.app.dispatch(
            view,
            CommandId::ReplaceSelection,
            CommandArgs::Text(text.to_owned()),
        );
    });
}

fn select(s: &mut Shell, cx: &mut Context<Shell>, sels: Vec<Selection>) {
    s.editor.update(cx, |ed, _| {
        let view = ed.view;
        let _ = ed
            .app
            .dispatch(view, CommandId::SetSelection, CommandArgs::Selections(sels));
    });
}

fn sel(a: usize, h: usize) -> Selection {
    Selection {
        anchor: BytePos(a),
        head: BytePos(h),
    }
}

fn caret(p: usize) -> Selection {
    Selection::caret(BytePos(p))
}

fn tab_ids(s: &Shell) -> Vec<u64> {
    s.tabs.iter().map(|t| t.id).collect()
}

fn active_path(s: &Shell, cx: &Context<Shell>) -> Option<PathBuf> {
    let ed = s.editor.read(cx);
    ed.app.document_path(ed.view).ok().flatten()
}

/// Opens `path` through the production open path and waits for its watcher.
async fn open(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    path: &Path,
) -> Option<ViewId> {
    let p = path.to_path_buf();
    weak.update_in(cx, |s, w, cx| s.open_path_in_new_tab(p, None, None, w, cx))
        .ok()?;
    wait_for(weak, cx, |s, _, cx| {
        let view = s.editor.read(cx).view;
        let at = s.editor.read(cx).app.document_path(view).ok().flatten()?;
        (at == path && s.phase7.external_watchers.contains_key(&view)).then_some(view)
    })
    .await
}

async fn new_untitled(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext, text: &str) {
    let t = text.to_owned();
    let _ = weak.update_in(cx, |s, w, cx| {
        s.new_tab(w, cx);
        set_text(s, cx, &t);
    });
    pause(cx, 30).await;
}

async fn queue_done(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) -> bool {
    wait_for(weak, cx, |s, _, cx| {
        let busy = s.bulk_op_running
            || s.prompting
            || !s.opening_paths.is_empty()
            || s.all_live_views_with_labels().iter().any(|(v, _)| {
                s.editor
                    .read(cx)
                    .app
                    .view_state(*v)
                    .is_ok_and(|st| st.save == SaveStatus::InProgress)
            });
        (!busy).then_some(())
    })
    .await
    .is_some()
}

async fn pause(cx: &mut AsyncWindowContext, ms: u64) {
    cx.background_executor()
        .timer(Duration::from_millis(ms))
        .await;
}

async fn reset_tabs(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) {
    tab_ops::set_close_prompt_answer(Some(1));
    let _ = weak.update_in(cx, |s, w, cx| {
        s.phase7.external_conflict = None;
        s.notice = None;
        if let Some(id) = s.tabs.first().map(|t| t.id) {
            s.close_tab_set(id, CloseSet::All, w, cx);
        }
    });
    let _ = queue_done(weak, cx).await;
    tab_ops::set_close_prompt_answer(None);
    pause(cx, 50).await;
}

fn keystroke(key: &str) -> Keystroke {
    super::test_os::key(key)
}

async fn focus_editor(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) {
    let _ = weak.update_in(cx, |s, w, cx| {
        let focus = s.editor.read(cx).focus.clone();
        w.focus(&focus);
    });
    pause(cx, 20).await;
}

async fn key(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext, k: &str) {
    focus_editor(weak, cx).await;
    let _ = cx.update(|w, app| {
        w.dispatch_keystroke(keystroke(k), app);
    });
    pause(cx, 40).await;
}

async fn action(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext, a: Box<dyn gpui::Action>) {
    focus_editor(weak, cx).await;
    let _ = cx.update(|w, app| w.dispatch_action(a, app));
    pause(cx, 60).await;
}

/// Types `text` as AppKit delivers a key without an IME composition.
async fn type_direct(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext, text: &str) {
    let t = text.to_owned();
    let _ = weak.update_in(cx, |s, w, cx| {
        s.editor
            .update(cx, |ed, cx| ed.replace_text_in_range(None, &t, w, cx));
    });
    pause(cx, 20).await;
}

/// Starts (or updates) an IME composition with `text` marked.
async fn compose(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext, text: &str) {
    let t = text.to_owned();
    let _ = weak.update_in(cx, |s, w, cx| {
        s.editor.update(cx, |ed, cx| {
            ed.replace_and_mark_text_in_range(None, &t, None, w, cx)
        });
    });
    pause(cx, 20).await;
}

fn cancel_composition(s: &mut Shell, cx: &mut Context<Shell>) {
    s.editor.update(cx, |ed, _| {
        let view = ed.view;
        let _ = ed.app.ime_cancel(view);
    });
}

fn notice(s: &Shell) -> String {
    s.notice.as_ref().map(|n| n.to_string()).unwrap_or_default()
}

fn read(p: &Path) -> Vec<u8> {
    std::fs::read(p).unwrap_or_default()
}

/// Undoes once through the real keymap and returns the text.
async fn undo_once(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) -> String {
    key(weak, cx, "cmd-z").await;
    weak.update_in(cx, |s, _, cx| active_text(s, cx))
        .unwrap_or_default()
}

pub(super) fn run(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    cx.spawn_in(window, async move |weak, cx| {
        let root = state_path
            .parent()
            .expect("validated fixture path")
            .join("p884");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::create_dir_all(&root);
        let mut r = Report {
            lines: Vec::new(),
            pass: true,
            state_path: state_path.clone(),
        };
        // Phase 8-8-6: the clipboard of a gui-test build is the isolated in-process store
        // (`native::clipboard`); the user's system clipboard is never read or changed.
        let _ = weak.update_in(cx, |s, w, cx| {
            s.language = Language::Japanese;
            s.panels.auto_indent = true;
            s.panels.indent_with_spaces = false;
            s.panels.drop_two_files_compare = false;
            s.apply_style(w, cx);
        });
        let w_ = |n: &str, body: &[u8]| {
            let p = root.join(n);
            let _ = std::fs::write(&p, body);
            p
        };

        // ---- A1: removing the shown restore slot shows the tab that takes its place,
        //      and removing a slot left of the shown tab keeps the shown tab.
        let fa = w_("a1-a.txt", b"AAA\n");
        let fb = w_("a1-b.txt", b"BBB\n");
        let fc = w_("a1-c.txt", b"CCC\n");
        let (va, vb, vc) = (
            open(&weak, cx, &fa).await,
            open(&weak, cx, &fb).await,
            open(&weak, cx, &fc).await,
        );
        let mut a1 = (false, String::from("not opened"));
        if let (Some(_va), Some(vb), Some(vc)) = (va, vb, vc) {
            // Shown slot: tab B (index 1) is shown and becomes the slot.
            let _ = weak.update_in(cx, |s, w, cx| {
                let i = s.tabs.iter().position(|t| t.view == vb).unwrap_or(0);
                s.activate_tab(i, w, cx);
                s.tabs[i].restore_slot_id = Some(9_001);
                s.notice = Some("slot notice".into());
                s.remove_reserved_restore_slot(9_001, cx);
            });
            let shown = wait_for(&weak, cx, |s, _, cx| {
                let ed = s.editor.read(cx).view;
                (s.tabs.get(s.active).is_some_and(|t| t.view == ed)).then_some(())
            })
            .await
            .is_some();
            let (first_ok, first_detail) = weak
                .update_in(cx, |s, _, cx| {
                    let ed = s.editor.read(cx).view;
                    let ok = shown
                        && s.tabs.len() == 3
                        && s.tabs[s.active].view == vc
                        && ed == vc
                        && active_text(s, cx) == "CCC\n"
                        && notice(s) == "slot notice";
                    (
                        ok,
                        format!(
                            "tabs={} active={} editor_is_c={} text={:?} notice={:?}",
                            s.tabs.len(),
                            s.active,
                            ed == vc,
                            active_text(s, cx),
                            notice(s)
                        ),
                    )
                })
                .unwrap_or((false, "update failed".into()));
            // Slot left of the shown tab: A (index 0) becomes the slot while C is shown.
            let _ = weak.update_in(cx, |s, w, cx| {
                let ic = s.tabs.iter().position(|t| t.view == vc).unwrap_or(1);
                s.activate_tab(ic, w, cx);
                s.tabs[ic.saturating_sub(1)].restore_slot_id = Some(9_002);
                s.remove_reserved_restore_slot(9_002, cx);
            });
            pause(cx, 80).await;
            let (second_ok, second_detail) = weak
                .update_in(cx, |s, _, cx| {
                    let ed = s.editor.read(cx).view;
                    let ok = s.tabs.len() == 2
                        && s.tabs.get(s.active).is_some_and(|t| t.view == vc)
                        && ed == vc;
                    (ok, format!("tabs={} active={} editor_is_c={}", s.tabs.len(), s.active, ed == vc))
                })
                .unwrap_or((false, "update failed".into()));
            a1 = (
                first_ok && second_ok,
                format!("shown_slot[{first_detail}] left_slot[{second_detail}]"),
            );
        }
        r.check("A1_SLOT_REMOVAL_SHOWS_SELECTED_TAB", a1.0, a1.1);
        reset_tabs(&weak, cx).await;
        // Phase 9-5: the last tab stays, but not under the name of the file it waited for.
        let (named_ok, named) = weak
            .update_in(cx, |s, _, cx| {
                if s.tabs.len() != 1 {
                    return (false, format!("tabs={}", s.tabs.len()));
                }
                s.tabs[0].label = "a1-a.txt".into();
                s.tabs[0].restore_slot_id = Some(9_003);
                s.tabs[0].pending_session_path = Some(fa.clone());
                s.remove_reserved_restore_slot(9_003, cx);
                let label = s.tabs[0].label.to_string();
                (
                    s.tabs.len() == 1
                        && label == s.t("無題", "Untitled")
                        && s.tabs[0].pending_session_path.is_none(),
                    format!("label={label:?}"),
                )
            })
            .unwrap_or((false, "update failed".into()));
        r.check("A1_LAST_SLOT_LOSES_THE_FILE_NAME", named_ok, named);
        reset_tabs(&weak, cx).await;

        // ---- A3: a stale identity-probe result never selects another document; a valid
        //      one selects its tab; IME composition defers a plain open and refuses a
        //      line-target open.
        let fx = w_("a3-x.txt", b"XXX\n");
        let fy = w_("a3-y.txt", b"YYY\n");
        let vy = open(&weak, cx, &fy).await;
        let mut a3 = (false, String::from("not opened"));
        if let Some(vy) = vy {
            let stale = weak
                .update_in(cx, |s, w, cx| {
                    let y_id = s.tabs.iter().find(|t| t.view == vy).map(|t| t.id)?;
                    // The probe claims tab Y matched X, but its snapshot names another view:
                    // the result is stale (Y's tab no longer shows what was probed).
                    let snapshot = vec![(y_id, ViewId(u64::MAX), fy.clone(), (0, 0))];
                    s.opening_paths.insert(fx.clone());
                    s.finish_open_path_dedup(fx.clone(), false, None, Some(y_id), &snapshot, w, cx);
                    Some(y_id)
                })
                .ok()
                .flatten();
            let opened_x = wait_for(&weak, cx, |s, _, cx| {
                (active_path(s, cx).as_deref() == Some(fx.as_path())
                    && s.opening_paths.is_empty())
                .then_some(())
            })
            .await
            .is_some();
            let (stale_ok, stale_detail) = weak
                .update_in(cx, |s, _, cx| {
                    let y_still = s.tabs.iter().any(|t| t.view == vy);
                    let ok = opened_x
                        && stale.is_some()
                        && s.tabs.len() == 3
                        && y_still
                        && text_of(s, cx, vy).as_deref() == Some("YYY\n")
                        && !s.dedup_retried.contains(&fx);
                    (
                        ok,
                        format!(
                            "opened_x={opened_x} tabs={} y_kept={y_still} retried_left={}",
                            s.tabs.len(),
                            s.dedup_retried.contains(&fx)
                        ),
                    )
                })
                .unwrap_or((false, "update failed".into()));
            // Valid result: snapshot taken from the real tabs selects Y.
            let (valid_ok, valid_detail) = weak
                .update_in(cx, |s, w, cx| {
                    let ix = s
                        .tabs
                        .iter()
                        .position(|t| t.view != vy)
                        .unwrap_or(0);
                    s.activate_tab(ix, w, cx);
                    let candidates = s.identity_candidates(cx);
                    let snapshot = s.identity_snapshot(&candidates);
                    let y_id = s.tabs.iter().find(|t| t.view == vy).map(|t| t.id);
                    let before = s.tabs.len();
                    s.opening_paths.insert(fy.clone());
                    // A different spelling of the same path (no lexical match) as a probe hit.
                    let other = fy.parent().unwrap().join(".").join("a3-y.txt");
                    s.finish_open_path_dedup(other, false, None, y_id, &snapshot, w, cx);
                    let ok = y_id.is_some()
                        && s.tabs.len() == before
                        && s.editor.read(cx).view == vy
                        && !candidates.is_empty();
                    s.opening_paths.clear();
                    (ok, format!("candidates={} tabs={}", candidates.len(), s.tabs.len()))
                })
                .unwrap_or((false, "update failed".into()));
            // IME composing at completion.
            let fz = w_("a3-z.txt", b"ZZZ\n");
            compose(&weak, cx, "かな").await;
            let (ime_ok, ime_detail) = weak
                .update_in(cx, |s, w, cx| {
                    let before = s.tabs.len();
                    s.opening_paths.insert(fz.clone());
                    s.finish_open_path_dedup(fz.clone(), false, None, None, &[], w, cx);
                    let queued = s.open_queue.contains(&fz);
                    s.opening_paths.insert(fx.clone());
                    s.finish_open_path_dedup(
                        fx.clone(),
                        false,
                        Some((LineIndex(1), None)),
                        None,
                        &[],
                        w,
                        cx,
                    );
                    let line_target_refused =
                        !s.open_queue.contains(&fx) && notice(s).contains("変換中");
                    let still_composing = s.editor.read(cx).composing();
                    let ok = queued
                        && line_target_refused
                        && still_composing
                        && s.tabs.len() == before
                        && s.opening_paths.is_empty();
                    cancel_composition(s, cx);
                    (
                        ok,
                        format!(
                            "queued={queued} line_target_refused={line_target_refused} composing_kept={still_composing}"
                        ),
                    )
                })
                .unwrap_or((false, "update failed".into()));
            // The queued plain open proceeds once the composition has ended.
            let _ = weak.update_in(cx, |s, w, cx| s.drain_pending_open_paths(w, cx));
            let drained = wait_for(&weak, cx, |s, _, cx| {
                (active_path(s, cx).as_deref() == Some(fz.as_path())).then_some(())
            })
            .await
            .is_some();
            a3 = (
                stale_ok && valid_ok && ime_ok && drained,
                format!(
                    "stale[{stale_detail}] valid[{valid_detail}] ime[{ime_detail}] drained={drained}"
                ),
            );
        }
        r.check("A3_STALE_IDENTITY_RESULT_NEVER_SELECTS_WRONG_TAB", a3.0, a3.1);
        reset_tabs(&weak, cx).await;

        // ---- A4: a line-target open of an open, edited document reuses its tab, keeps the
        //      unsaved edits and moves the caret to that line of the current text.
        let fg = w_("a4-grep.txt", b"l0\nl1\nl2\nl3\n");
        let vg = open(&weak, cx, &fg).await;
        let mut a4 = (false, String::from("not opened"));
        if let Some(vg) = vg {
            let _ = weak.update_in(cx, |s, w, cx| {
                s.editor.update(cx, |ed, _| {
                    let _ = ed.app.dispatch(
                        vg,
                        CommandId::SetSelection,
                        CommandArgs::Selections(vec![caret(0)]),
                    );
                    let _ = ed.app.dispatch(
                        vg,
                        CommandId::ReplaceSelection,
                        CommandArgs::Text("new\n".into()),
                    );
                });
                s.new_tab(w, cx);
                s.open_path_dedup_at(fg.clone(), LineIndex(2), None, w, cx);
            });
            let reused = wait_for(&weak, cx, |s, _, cx| {
                (s.editor.read(cx).view == vg && s.opening_paths.is_empty()).then_some(())
            })
            .await
            .is_some();
            a4 = weak
                .update_in(cx, |s, _, cx| {
                    let text = active_text(s, cx);
                    let head = selections(s, cx).first().map(|x| x.head.0);
                    // Line 2 of the CURRENT text "new\nl0\nl1\n..." starts at byte 7.
                    let ok = reused
                        && s.tabs.len() == 3
                        && text == "new\nl0\nl1\nl2\nl3\n"
                        && head == Some(7)
                        && read(&fg) == b"l0\nl1\nl2\nl3\n";
                    (ok, format!("reused={reused} tabs={} head={head:?} text={text:?}", s.tabs.len()))
                })
                .unwrap_or((false, "update failed".into()));
            // Not open yet: opens a new tab at the line.
            let fh = w_("a4-new.txt", b"h0\nh1\nh2\n");
            let _ = weak.update_in(cx, |s, w, cx| {
                s.open_path_dedup_at(fh.clone(), LineIndex(1), None, w, cx)
            });
            let opened = wait_for(&weak, cx, |s, _, cx| {
                (active_path(s, cx).as_deref() == Some(fh.as_path())).then_some(())
            })
            .await
            .is_some();
            let new_ok = weak
                .update_in(cx, |s, _, cx| {
                    opened && selections(s, cx).first().map(|x| x.head.0) == Some(3)
                })
                .unwrap_or(false);
            a4 = (a4.0 && new_ok, format!("{} new_tab_at_line={new_ok}", a4.1));
        }
        r.check("A4_LINE_OPEN_REUSES_TAB_AND_KEEPS_EDITS", a4.0, a4.1);
        reset_tabs(&weak, cx).await;

        // ---- A5: a permission-only change says so and does not claim unsaved edits.
        let fp = w_("a5-perm.txt", b"perm\n");
        let vp = open(&weak, cx, &fp).await;
        let mut a5 = (false, String::from("not opened"));
        if vp.is_some() {
            super::test_os::change_permissions(&fp);
            let _ = weak.update_in(cx, |s, w, cx| s.check_external_watcher_async(Default::default(), w, cx));
            let got = wait_for(&weak, cx, |s, _, _| s.phase7.external_conflict.clone().map(|c| c.kind))
                .await;
            a5 = weak
                .update_in(cx, |s, _, cx| {
                    let title = s.external_conflict_title(cx);
                    let ok = got
                        == Some(momiji_storage::ExternalChangeKind::PermissionsOrAttributesChanged)
                        && title.is_some_and(|(t, dirty)| t.contains("権限") && !dirty);
                    (ok, format!("kind={got:?} title={title:?}"))
                })
                .unwrap_or((false, "update failed".into()));
        }
        r.check("A5_PERMISSION_ONLY_CHANGE_TITLE", a5.0, a5.1);
        reset_tabs(&weak, cx).await;

        // ---- Phase 9-3, Windows: Ctrl+Backspace / Ctrl+Delete remove a word, as one undo step.
        if cfg!(windows) {
            new_untitled(&weak, cx, "alpha beta gamma").await;
            let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![caret(10)]));
            key(&weak, cx, "ctrl-backspace").await;
            let back = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();
            let undone = undo_once(&weak, cx).await;
            let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![caret(6)]));
            key(&weak, cx, "ctrl-delete").await;
            let forward = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();
            r.check(
                "W1_CTRL_BACKSPACE_AND_DELETE_REMOVE_A_WORD",
                back == "alpha  gamma" && undone == "alpha beta gamma" && forward == "alpha  gamma",
                format!("back={back:?} undone={undone:?} forward={forward:?}"),
            );
            reset_tabs(&weak, cx).await;
        }

        // ---- B1: Enter copies the indentation (one undo); off: plain break; CRLF kept;
        //      an IME commit with Enter adds no extra line break.
        new_untitled(&weak, cx, "    foo").await;
        let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![caret(7)]));
        key(&weak, cx, "enter").await;
        let after = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();
        let back = undo_once(&weak, cx).await;
        let _ = weak.update_in(cx, |s, w, cx| {
            s.panels.auto_indent = false;
            s.apply_style(w, cx);
            select(s, cx, vec![caret(7)]);
        });
        key(&weak, cx, "enter").await;
        let off = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();
        let _ = weak.update_in(cx, |s, w, cx| {
            s.panels.auto_indent = true;
            s.apply_style(w, cx);
            set_text(s, cx, "\tx\r\ny\r\n");
            select(s, cx, vec![caret(2)]);
        });
        key(&weak, cx, "enter").await;
        let crlf = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();
        // IME: with an input method, Enter commits the composition through `insertText`
        // (no key event reaches the editor). A synthetic keystroke would bypass the input
        // method, so the commit is delivered as AppKit delivers it; the real Enter is checked
        // in the real IME acceptance.
        let _ = weak.update_in(cx, |s, _, cx| {
            set_text(s, cx, "  a");
            select(s, cx, vec![caret(3)]);
        });
        compose(&weak, cx, "か").await;
        let during = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();
        type_direct(&weak, cx, "か").await; // the input method's commit
        let ime = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();
        r.check(
            "B1_AUTO_INDENT",
            after == "    foo\n    "
                && back == "    foo"
                && off == "    foo\n"
                && crlf == "\tx\r\n\t\r\ny\r\n"
                && !during.contains('\n')
                && ime == "  aか",
            format!("after={after:?} undo={back:?} off={off:?} crlf={crlf:?} during={during:?} ime={ime:?}"),
        );

        // ---- B2: Tab over several lines indents them (one undo); Shift+Tab unindents; a
        //      caret gets a tab, or spaces to the next stop with the setting.
        let _ = weak.update_in(cx, |s, _, cx| {
            set_text(s, cx, "a\nb\nc\n");
            select(s, cx, vec![sel(0, 3)]);
        });
        key(&weak, cx, "tab").await;
        let ind = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();
        key(&weak, cx, "shift-tab").await;
        let unind = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();
        let _ = weak.update_in(cx, |s, _, cx| {
            set_text(s, cx, "ab");
            select(s, cx, vec![caret(1)]);
        });
        key(&weak, cx, "tab").await;
        let tab_char = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();
        let _ = weak.update_in(cx, |s, w, cx| {
            s.panels.indent_with_spaces = true;
            s.apply_style(w, cx);
            set_text(s, cx, "日x");
            select(s, cx, vec![caret(3)]);
        });
        key(&weak, cx, "tab").await;
        let spaces = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();
        let _ = weak.update_in(cx, |s, w, cx| {
            s.panels.indent_with_spaces = false;
            s.apply_style(w, cx);
            // A selection ending at the start of the next line takes one line only: typed.
            set_text(s, cx, "a\nb\n");
            select(s, cx, vec![sel(0, 2)]);
        });
        key(&weak, cx, "tab").await;
        let one_line = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();
        r.check(
            "B2_TAB_INDENT",
            ind == "\ta\n\tb\nc\n"
                && unind == "a\nb\nc\n"
                && tab_char == "a\tb"
                && spaces == "日  x"
                && one_line == "\tb\n",
            format!("indent={ind:?} unindent={unind:?} tab={tab_char:?} spaces={spaces:?} one_line={one_line:?}"),
        );

        // ---- B2b: Tab in a rectangle inserts the unit on every row (one undo); Enter with
        //      several carets indents each new line like its own line.
        let _ = weak.update_in(cx, |s, _, cx| {
            set_text(s, cx, "ab\ncd\nef");
            select(s, cx, vec![caret(0)]);
            s.editor.update(cx, |ed, _| {
                ed.set_rectangle_for_test(Some(momiji_core::Rectangle {
                    // `rows` is end-exclusive: rows 0, 1 and 2.
                    rows: LineIndex(0)..LineIndex(3),
                    columns: momiji_core::Column(0)..momiji_core::Column(0),
                }))
            });
        });
        key(&weak, cx, "tab").await;
        let rect = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();
        let rect_undo = undo_once(&weak, cx).await;
        let _ = weak.update_in(cx, |s, _, cx| {
            s.editor.update(cx, |ed, _| ed.set_rectangle_for_test(None));
            set_text(s, cx, "  a\n\tb");
            select(s, cx, vec![caret(3), caret(6)]);
        });
        key(&weak, cx, "enter").await;
        let multi = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();
        let multi_undo = undo_once(&weak, cx).await;
        r.check(
            "B2B_RECTANGLE_TAB_AND_MULTI_CARET_ENTER",
            rect == "\tab\n\tcd\n\tef"
                && rect_undo == "ab\ncd\nef"
                && multi == "  a\n  \n\tb\n\t"
                && multi_undo == "  a\n\tb",
            format!("rect={rect:?} undo={rect_undo:?} multi={multi:?} undo={multi_undo:?}"),
        );

        // ---- B3: line moves by keyboard; copy / cut of the whole line with no selection.
        let _ = weak.update_in(cx, |s, _, cx| {
            set_text(s, cx, "one\ntwo\nthree");
            select(s, cx, vec![caret(5)]);
        });
        key(&weak, cx, "ctrl-cmd-up").await;
        let up = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();
        key(&weak, cx, "ctrl-cmd-down").await;
        let down = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();
        let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![caret(5)]));
        key(&weak, cx, "cmd-c").await;
        let clip_copy = weak
            .update_in(cx, |_, _, cx| crate::native::clipboard::read(cx).and_then(|c| c.text()))
            .ok()
            .flatten();
        let copy_unchanged = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();
        key(&weak, cx, "cmd-x").await;
        let cut = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();
        let clip_cut = weak
            .update_in(cx, |_, _, cx| crate::native::clipboard::read(cx).and_then(|c| c.text()))
            .ok()
            .flatten();
        let cut_undo = undo_once(&weak, cx).await;
        // Last line without a line break: the copy gets one.
        let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![caret(10)]));
        key(&weak, cx, "cmd-c").await;
        let clip_last = weak
            .update_in(cx, |_, _, cx| crate::native::clipboard::read(cx).and_then(|c| c.text()))
            .ok()
            .flatten();
        r.check(
            "B3_LINE_MOVE_COPY_CUT",
            up == "two\none\nthree"
                && down == "one\ntwo\nthree"
                && clip_copy.as_deref() == Some("two\n")
                && copy_unchanged == "one\ntwo\nthree"
                && cut == "one\nthree"
                && clip_cut.as_deref() == Some("two\n")
                && cut_undo == "one\ntwo\nthree"
                && clip_last.as_deref() == Some("three\n"),
            format!(
                "up={up:?} down={down:?} copy={clip_copy:?} cut={cut:?} clip_cut={clip_cut:?} undo={cut_undo:?} last={clip_last:?}"
            ),
        );
        reset_tabs(&weak, cx).await;

        // ---- B4: comment toggle by ⌘/ (Rust, TOML), refused for JSON with a notice.
        let frs = w_("b4.rs", b"fn a() {\n    x();\n}\n");
        let ftoml = w_("b4.toml", b"key = 1\n");
        let fjson = w_("b4.json", b"{\"a\": 1}\n");
        let mut b4 = (false, String::from("not opened"));
        if open(&weak, cx, &frs).await.is_some() {
            let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![sel(0, 17)]));
            key(&weak, cx, "cmd-/").await;
            let on = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();
            let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![sel(0, 23)]));
            key(&weak, cx, "cmd-/").await;
            let off = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();
            let toml = if open(&weak, cx, &ftoml).await.is_some() {
                key(&weak, cx, "cmd-/").await;
                weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default()
            } else {
                String::new()
            };
            let json = if open(&weak, cx, &fjson).await.is_some() {
                key(&weak, cx, "cmd-/").await;
                weak.update_in(cx, |s, _, cx| (active_text(s, cx), notice(s)))
                    .unwrap_or_default()
            } else {
                Default::default()
            };
            b4 = (
                on == "// fn a() {\n//     x();\n}\n"
                    && off == "fn a() {\n    x();\n}\n"
                    && toml == "# key = 1\n"
                    && json.0 == "{\"a\": 1}\n"
                    && json.1.contains("JSON"),
                format!("on={on:?} off={off:?} toml={toml:?} json={json:?}"),
            );
        }
        r.check("B4_COMMENT_TOGGLE", b4.0, b4.1);
        reset_tabs(&weak, cx).await;

        // ---- B6/B7/B8 through the real actions: scope, notice, one undo, Markdown breaks.
        new_untitled(&weak, cx, "b\na\nc\n").await;
        let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![caret(0)]));
        action(&weak, cx, Box::new(super::SortLinesAsc)).await;
        let (sorted, sort_notice) = weak
            .update_in(cx, |s, _, cx| (active_text(s, cx), notice(s)))
            .unwrap_or_default();
        let sort_undo = undo_once(&weak, cx).await;
        action(&weak, cx, Box::new(super::SortLinesDesc)).await;
        let desc = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();
        let _ = weak.update_in(cx, |s, _, cx| {
            set_text(s, cx, "x\n\n\ny\n\n\nz\n");
            // Selection of lines 0..=3 only.
            select(s, cx, vec![sel(0, 5)]);
        });
        action(&weak, cx, Box::new(super::RemoveEmptyLines)).await;
        let (removed, remove_notice) = weak
            .update_in(cx, |s, _, cx| (active_text(s, cx), notice(s)))
            .unwrap_or_default();
        let _ = weak.update_in(cx, |s, _, cx| {
            set_text(s, cx, "Ab\nab\nAB\n");
            select(s, cx, vec![caret(0)]);
        });
        action(&weak, cx, Box::new(super::DeduplicateLinesIgnoreCase)).await;
        let dedup = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();
        let _ = weak.update_in(cx, |s, _, cx| {
            set_text(s, cx, "ＡＢ１ カタカナ　ｶﾞ");
            select(s, cx, vec![sel(0, "ＡＢ１ カタカナ　ｶﾞ".len())]);
        });
        action(&weak, cx, Box::new(super::KanaToHalfwidth)).await;
        let kana = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();
        r.check(
            "B6_B8_SCOPED_COMMANDS",
            sorted == "a\nb\nc\n"
                && sort_notice.contains("文書全体")
                && sort_undo == "b\na\nc\n"
                && desc == "c\nb\na\n"
                && removed == "x\ny\n\n\nz\n"
                && remove_notice.contains("選択範囲")
                && dedup == "Ab\n"
                && kana == "ＡＢ１ ｶﾀｶﾅ　ｶﾞ",
            format!(
                "sorted={sorted:?} notice={sort_notice:?} undo={sort_undo:?} desc={desc:?} removed={removed:?} remove_notice={remove_notice:?} dedup={dedup:?} kana={kana:?}"
            ),
        );
        // ---- B8b (source review M1): a selection plus an empty caret sorts only the selected
        //      lines; a one-line selection next to another selection is refused; a command
        //      with nothing to change says so.
        let _ = weak.update_in(cx, |s, _, cx| {
            set_text(s, cx, "c\nb\na\nz\ny\n");
            s.notice = None;
            select(s, cx, vec![sel(0, 6), caret(8)]);
        });
        action(&weak, cx, Box::new(super::SortLinesAsc)).await;
        let mixed = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();
        let _ = weak.update_in(cx, |s, _, cx| {
            set_text(s, cx, "c\nb\na\nz\ny\n");
            s.notice = None;
            select(s, cx, vec![sel(0, 4), sel(6, 7)]);
        });
        action(&weak, cx, Box::new(super::SortLinesAsc)).await;
        let (one_line, one_notice) = weak
            .update_in(cx, |s, _, cx| (active_text(s, cx), notice(s)))
            .unwrap_or_default();
        // CRLF, and a last line ending in a multi-byte character without a line break
        // (review cycle 2 MED-1): a one-line selection is refused there too.
        let _ = weak.update_in(cx, |s, _, cx| {
            set_text(s, cx, "c\r\nb\r\na\r\n");
            s.notice = None;
            select(s, cx, vec![sel(0, 1)]);
        });
        action(&weak, cx, Box::new(super::SortLinesAsc)).await;
        let crlf_one = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();
        let _ = weak.update_in(cx, |s, _, cx| {
            set_text(s, cx, "う\nい\nあ語");
            s.notice = None;
            select(s, cx, vec![sel(8, 14)]);
        });
        action(&weak, cx, Box::new(super::SortLinesAsc)).await;
        let mb_one = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();
        let one_line = if crlf_one == "c\r\nb\r\na\r\n" && mb_one == "う\nい\nあ語" {
            one_line
        } else {
            format!("{one_line} crlf={crlf_one:?} multibyte={mb_one:?}")
        };
        let _ = weak.update_in(cx, |s, _, cx| {
            set_text(s, cx, "a\nb\n");
            s.notice = None;
            select(s, cx, vec![caret(0)]);
        });
        action(&weak, cx, Box::new(super::SortLinesAsc)).await;
        let nothing = weak.update_in(cx, |s, _, _| notice(s)).unwrap_or_default();
        r.check(
            "B8B_SORT_SCOPE_WITH_SEVERAL_SELECTIONS",
            mixed == "a\nb\nc\nz\ny\n"
                && one_line == "c\nb\na\nz\ny\n"
                && one_notice.contains("2 行以上")
                && nothing.contains("変更する箇所はありませんでした"),
            format!("mixed={mixed:?} one_line={one_line:?} notice={one_notice:?} nothing={nothing:?}"),
        );
        reset_tabs(&weak, cx).await;
        let fmd = w_("b7.md", b"hard  \nsoft \n");
        let mut b7 = (false, String::from("not opened"));
        if open(&weak, cx, &fmd).await.is_some() {
            action(&weak, cx, Box::new(super::TrimTrailing)).await;
            let md = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();
            b7 = (md == "hard  \nsoft\n", format!("markdown={md:?}"));
        }
        r.check("B7_MARKDOWN_HARD_BREAK_KEPT", b7.0, b7.1);
        reset_tabs(&weak, cx).await;

        // ---- B9: overwrite mode: direct typing replaces one grapheme, never a line break;
        //      an IME commit is inserted; the status shows the mode.
        new_untitled(&weak, cx, "ab\ncd").await;
        key(&weak, cx, "insert").await;
        let on = weak
            .update_in(cx, |s, _, cx| s.editor.read(cx).overwrite())
            .unwrap_or(false);
        let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![caret(0)]));
        type_direct(&weak, cx, "X").await;
        let over = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();
        let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![caret(2)]));
        type_direct(&weak, cx, "Y").await;
        let at_eol = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();
        let over_undo = undo_once(&weak, cx).await;
        let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![caret(0)]));
        compose(&weak, cx, "に").await;
        type_direct(&weak, cx, "に").await;
        let ime_insert = weak.update_in(cx, |s, _, cx| active_text(s, cx)).unwrap_or_default();
        key(&weak, cx, "insert").await;
        let off = weak
            .update_in(cx, |s, _, cx| !s.editor.read(cx).overwrite())
            .unwrap_or(false);
        r.check(
            "B9_OVERWRITE_MODE",
            on && over == "Xb\ncd"
                && at_eol == "XbY\ncd"
                && over_undo == "Xb\ncd"
                && ime_insert == "にXb\ncd"
                && off,
            format!("on={on} over={over:?} eol={at_eol:?} undo={over_undo:?} ime={ime_insert:?} off={off}"),
        );

        // ---- B10: select word / deselect through the actions.
        let _ = weak.update_in(cx, |s, _, cx| {
            set_text(s, cx, "hello 世界 x");
            select(s, cx, vec![caret(2), caret(9)]);
        });
        action(&weak, cx, Box::new(super::SelectWord)).await;
        let words = weak
            .update_in(cx, |s, _, cx| selections(s, cx).iter().map(|x| x.range()).collect::<Vec<_>>())
            .unwrap_or_default();
        action(&weak, cx, Box::new(super::Deselect)).await;
        let after_deselect = weak.update_in(cx, |s, _, cx| selections(s, cx)).unwrap_or_default();
        r.check(
            "B10_SELECT_WORD_DESELECT",
            words == vec![BytePos(0)..BytePos(5), BytePos(6)..BytePos(12)]
                && after_deselect.len() == 1
                && after_deselect[0].range().is_empty(),
            format!("words={words:?} deselect={after_deselect:?}"),
        );

        // ---- C1: the edit guard: IME composition (nothing committed, nothing changed),
        //      read-only, restore placeholder, text field focus.
        let _ = weak.update_in(cx, |s, _, cx| {
            set_text(s, cx, "a\nb\n");
            select(s, cx, vec![caret(0)]);
        });
        compose(&weak, cx, "あ").await;
        key(&weak, cx, "cmd-d").await;
        action(&weak, cx, Box::new(super::ToUpper)).await;
        key(&weak, cx, "cmd-z").await;
        let (ime_text, ime_composing, ime_notice) = weak
            .update_in(cx, |s, _, cx| {
                (active_text(s, cx), s.editor.read(cx).composing(), notice(s))
            })
            .unwrap_or_default();
        let _ = weak.update_in(cx, |s, _, cx| cancel_composition(s, cx));
        let _ = weak.update_in(cx, |s, _, cx| {
            s.notice = None;
            s.editor.update(cx, |ed, _| {
                let view = ed.view;
                let _ = ed.app.set_view_read_only(view, true);
            });
        });
        key(&weak, cx, "cmd-d").await;
        key(&weak, cx, "enter").await;
        type_direct(&weak, cx, "z").await;
        let (ro_text, ro_notice) = weak
            .update_in(cx, |s, _, cx| (active_text(s, cx), notice(s)))
            .unwrap_or_default();
        let _ = weak.update_in(cx, |s, _, cx| {
            s.notice = None;
            s.editor.update(cx, |ed, _| {
                let view = ed.view;
                let _ = ed.app.set_view_read_only(view, false);
            });
            let a = s.active;
            s.tabs[a].restore_slot_id = Some(9_003);
        });
        key(&weak, cx, "cmd-d").await;
        let (slot_text, slot_notice) = weak
            .update_in(cx, |s, _, cx| {
                let a = s.active;
                s.tabs[a].restore_slot_id = None;
                (active_text(s, cx), notice(s))
            })
            .unwrap_or_default();
        // Text field focus: ⌘D aimed at the find field never edits the document.
        let _ = weak.update_in(cx, |s, w, cx| {
            s.toggle_find(w, cx);
        });
        pause(cx, 40).await;
        let _ = cx.update(|w, app| w.dispatch_keystroke(keystroke("cmd-d"), app));
        pause(cx, 40).await;
        let field_text = weak
            .update_in(cx, |s, w, cx| {
                s.close_find_panel(w, cx);
                active_text(s, cx)
            })
            .unwrap_or_default();
        r.check(
            "C1_EDIT_GUARD",
            ime_text == "a\nb\n"
                && ime_composing
                && ime_notice.contains("変換中")
                && ro_text == "a\nb\n"
                && ro_notice.contains("読み取り専用")
                && slot_text == "a\nb\n"
                && slot_notice.contains("読み取り専用")
                && field_text == "a\nb\n",
            format!(
                "ime_text={ime_text:?} composing={ime_composing} ime_notice={ime_notice:?} ro={ro_text:?} ro_notice={ro_notice:?} slot={slot_text:?} slot_notice={slot_notice:?} field={field_text:?}"
            ),
        );
        reset_tabs(&weak, cx).await;

        // ---- C2: Shift_JIS / CRLF document: indent + kana conversion, save; the bytes stay
        //      Shift_JIS with CRLF.
        // The 8-8-2 L1 text: it opens editable (a document whose reading is ambiguous opens
        // read-only until the user chooses the encoding, by the Owner's 8-8-2 decision).
        let sjis_text = "シフトJISの文書です。\r\n二行目\r\n";
        let enc = |t: &str| {
            momiji_storage::encode(t, momiji_storage::Encoding::ShiftJis, false, None)
                .unwrap_or_default()
        };
        let fs = w_("c2-sjis.txt", &enc(sjis_text));
        let mut c2 = (false, String::from("not opened"));
        if open(&weak, cx, &fs).await.is_some() {
            let _ = weak.update_in(cx, |s, _, cx| {
                let len = active_text(s, cx).len();
                select(s, cx, vec![sel(0, len)]);
            });
            key(&weak, cx, "tab").await;
            // "\tシフト" -> "\tｼﾌﾄ" (the first 3 katakana only).
            let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![sel(1, 10)]));
            action(&weak, cx, Box::new(super::KanaToHalfwidth)).await;
            let text = weak
                .update_in(cx, |s, _, cx| {
                    let ed = s.editor.read(cx);
                    let st = ed.app.view_state(ed.view).ok();
                    format!(
                        "{:?} read_only={:?} encoding={:?} notice={:?}",
                        active_text(s, cx),
                        st.map(|x| x.read_only),
                        ed.app.file_info(ed.view).map(|i| i.encoding).ok(),
                        notice(s)
                    )
                })
                .unwrap_or_default();
            key(&weak, cx, "cmd-s").await;
            let saved = wait_for(&weak, cx, |s, _, cx| {
                let ed = s.editor.read(cx);
                ed.app
                    .view_state(ed.view)
                    .ok()
                    .filter(|st| !st.dirty && st.save != SaveStatus::InProgress)
                    .map(|_| ())
            })
            .await
            .is_some();
            let bytes = read(&fs);
            let expected = enc("\tｼﾌﾄJISの文書です。\r\n\t二行目\r\n");
            c2 = (
                saved && !expected.is_empty() && bytes == expected,
                format!("text={text:?} saved={saved} bytes_match={}", bytes == expected),
            );
        }
        r.check("C2_SJIS_CRLF_EDIT_AND_SAVE", c2.0, c2.1);
        reset_tabs(&weak, cx).await;

        // ---- F: two dropped files open as tabs by default; the setting restores comparison.
        let d1 = w_("f-1.txt", b"one\n");
        let d2 = w_("f-2.txt", b"two\n");
        let before = weak.update_in(cx, |s, _, _| tab_ids(s).len()).unwrap_or(0);
        let _ = weak.update_in(cx, |s, w, cx| {
            s.apply_external_paths_drop(Vec::new(), vec![d1.clone(), d2.clone()], 0, w, cx)
        });
        let tabs_opened = wait_for(&weak, cx, |s, _, cx| {
            let paths: Vec<_> = s
                .tabs
                .iter()
                .filter_map(|t| s.editor.read(cx).app.document_path(t.view).ok().flatten())
                .collect();
            (paths.contains(&d1) && paths.contains(&d2) && s.opening_paths.is_empty()).then_some(())
        })
        .await
        .is_some();
        let (no_diff, count) = weak
            .update_in(cx, |s, _, _| (s.diff_tabs.is_empty(), s.tabs.len()))
            .unwrap_or_default();
        reset_tabs(&weak, cx).await;
        let _ = weak.update_in(cx, |s, w, cx| {
            s.panels.drop_two_files_compare = true;
            s.apply_external_paths_drop(Vec::new(), vec![d1.clone(), d2.clone()], 0, w, cx)
        });
        let compared = wait_for(&weak, cx, |s, _, _| (!s.diff_tabs.is_empty()).then_some(()))
            .await
            .is_some();
        let _ = weak.update_in(cx, |s, _, _| s.panels.drop_two_files_compare = false);
        r.check(
            "F_TWO_FILE_DROP_SETTING",
            tabs_opened && no_diff && count == before + 2 && compared,
            format!("tabs_opened={tabs_opened} no_diff={no_diff} tabs={count} before={before} compare_with_setting={compared}"),
        );

        reset_tabs(&weak, cx).await;
        let mut report = r.lines.join("\n");
        report.push_str(&format!(
            "\nP8_8_4_STATUS={}\n",
            if r.pass { "PASS" } else { "FAIL" }
        ));
        let _ = std::fs::remove_dir_all(&root);
        super::harness::finish(&weak, cx, &state_path, &report, r.pass);
    })
    .detach();
}
