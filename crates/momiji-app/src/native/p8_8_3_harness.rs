// SPDX-License-Identifier: Apache-2.0

//! Phase 8-8-3 GUI verification (`#[cfg(feature = "gui-test")]` ONLY).
//!
//! Runs inside the real Shell window and drives the production code paths: Save All
//! (`Shell::save_all`), close sets (`close_tab_set` / `close_tab`), Reload from Disk,
//! tab switching through the real keymap (`Window::dispatch_keystroke`), tab reorder by
//! ID, duplicate-open detection, the Finder open queue, drop classification and Reveal in
//! Finder. Modal prompts and save panels are answered through gui-test hooks placed at the
//! exact points where the real prompt would be shown; everything after the answer is the
//! production code. Real mouse drag, real Finder windows and real prompts are verified in
//! the real GUI acceptance, not here.
//!
//! The process exits with status 1 when any check fails; the report ends with
//! `P8_8_3_STATUS=PASS|FAIL`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui::{AsyncWindowContext, Context, EntityInputHandler, Keystroke, WeakEntity, Window};
use momiji_core::BytePos;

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
            "P8_8_3_{id}={} {detail}",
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

fn dirty(s: &Shell, cx: &Context<Shell>, view: ViewId) -> Option<bool> {
    s.editor
        .read(cx)
        .app
        .view_state(view)
        .ok()
        .map(|st| st.dirty)
}

fn append(s: &mut Shell, cx: &mut Context<Shell>, view: ViewId, text: &str) {
    let end = text_of(s, cx, view).map_or(0, |t| t.len());
    s.editor.update(cx, |ed, _| {
        let _ = ed.app.dispatch(
            view,
            CommandId::SetSelection,
            CommandArgs::Selections(vec![momiji_core::Selection::caret(BytePos(end))]),
        );
        let _ = ed.app.dispatch(
            view,
            CommandId::ReplaceSelection,
            CommandArgs::Text(text.to_owned()),
        );
    });
}

fn tab_ids(s: &Shell) -> Vec<u64> {
    s.tabs.iter().map(|t| t.id).collect()
}

fn tab_of_view(s: &Shell, view: ViewId) -> Option<u64> {
    s.tabs.iter().find(|t| t.view == view).map(|t| t.id)
}

fn view_open(s: &Shell, view: ViewId) -> bool {
    s.tabs.iter().any(|t| t.view == view)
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

async fn new_untitled(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    text: &str,
) -> Option<ViewId> {
    let t = text.to_owned();
    weak.update_in(cx, |s, w, cx| {
        s.new_tab(w, cx);
        let v = s.editor.read(cx).view;
        append(s, cx, v, &t);
        v
    })
    .ok()
}

/// Waits until no save queue runs and no prompt is pending.
async fn queue_done(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) -> bool {
    wait_for(weak, cx, |s, _, cx| {
        let busy = s.bulk_op_running
            || s.prompting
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

/// Closes every tab without prompts, leaving one fresh untitled tab (between scenarios).
async fn reset_tabs(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) {
    tab_ops::set_close_prompt_answer(Some(1));
    let _ = weak.update_in(cx, |s, w, cx| {
        s.phase7.external_conflict = None;
        s.last_save_queue_report = None;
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

async fn key(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext, k: &str) {
    let _ = weak.update_in(cx, |s, w, cx| {
        let focus = s.editor.read(cx).focus.clone();
        w.focus(&focus);
    });
    let _ = cx.update(|w, app| {
        w.dispatch_keystroke(keystroke(k), app);
    });
    pause(cx, 30).await;
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap_or_else(|_| "<unreadable>".into())
}

use super::test_os::set_mode;

pub(super) fn run(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    cx.spawn_in(window, async move |weak, cx| {
        let root = state_path
            .parent()
            .expect("validated fixture path")
            .join("p883");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::create_dir_all(&root);
        let mut r = Report {
            lines: Vec::new(),
            pass: true,
            state_path: state_path.clone(),
        };
        let _ = weak.update_in(cx, |s, _, _| s.language = Language::Japanese);
        let w_ = |n: &str, body: &str| {
            let p = root.join(n);
            let _ = std::fs::write(&p, body);
            p
        };

        // ---- F01 / F02: Save All saves every dirty document, asks for untitled ones.
        let a = w_("f01-a.txt", "A\n");
        let b = w_("f01-b.txt", "B\n");
        let c = w_("f01-c.txt", "C\n");
        let untitled_dest = root.join("f02-untitled.txt");
        let (va, vb, vc) = (
            open(&weak, cx, &a).await,
            open(&weak, cx, &b).await,
            open(&weak, cx, &c).await,
        );
        let vu = new_untitled(&weak, cx, "無題の内容\n").await;
        let mut f01 = (false, String::from("not opened"));
        if let (Some(va), Some(vb), Some(_vc), Some(vu)) = (va, vb, vc, vu) {
            let _ = weak.update_in(cx, |s, _, cx| {
                append(s, cx, va, "a追記\n");
                append(s, cx, vb, "b追記\n");
            });
            tab_ops::push_queue_save_path_for_test(Some(untitled_dest.clone()));
            let _ = weak.update_in(cx, |s, w, cx| s.save_all(w, cx));
            let done = queue_done(&weak, cx).await;
            f01 = weak
                .update_in(cx, |s, _, cx| {
                    let rep = s.last_save_queue_report.clone().unwrap_or_default();
                    let ok = done
                        && read(&a) == "A\na追記\n"
                        && read(&b) == "B\nb追記\n"
                        && read(&c) == "C\n"
                        && read(&untitled_dest) == "無題の内容\n"
                        && dirty(s, cx, va) == Some(false)
                        && dirty(s, cx, vb) == Some(false)
                        && dirty(s, cx, vu) == Some(false)
                        && rep.saved.len() == 3
                        && rep.failed.is_empty()
                        && rep.cancelled.is_empty();
                    (ok, format!("done={done} report={rep:?}"))
                })
                .unwrap_or((false, "update failed".into()));
        }
        r.check("F01_F02_SAVE_ALL_SAVES_DIRTY_AND_UNTITLED", f01.0, f01.1);
        reset_tabs(&weak, cx).await;

        // ---- F03: cancelling the save panel stops the queue; nothing is reported as saved.
        let d = w_("f03-d.txt", "D\n");
        let vu = new_untitled(&weak, cx, "保存しない\n").await;
        let vd = open(&weak, cx, &d).await;
        let mut f03 = (false, String::from("not opened"));
        if let (Some(vu), Some(vd)) = (vu, vd) {
            let _ = weak.update_in(cx, |s, _, cx| append(s, cx, vd, "d追記\n"));
            tab_ops::push_queue_save_path_for_test(None);
            let _ = weak.update_in(cx, |s, w, cx| s.save_all(w, cx));
            let done = queue_done(&weak, cx).await;
            f03 = weak
                .update_in(cx, |s, _, cx| {
                    let rep = s.last_save_queue_report.clone().unwrap_or_default();
                    // The untitled document comes first in tab order: its cancel cancels
                    // the rest; d stays dirty and unchanged on disk.
                    let ok = done
                        && dirty(s, cx, vu) == Some(true)
                        && dirty(s, cx, vd) == Some(true)
                        && read(&d) == "D\n"
                        && rep.saved.is_empty()
                        && rep.cancelled.len() == 2;
                    (ok, format!("done={done} report={rep:?}"))
                })
                .unwrap_or((false, "update failed".into()));
        }
        r.check("F03_SAVE_PANEL_CANCEL_STOPS_QUEUE", f03.0, f03.1);
        reset_tabs(&weak, cx).await;

        // ---- F04: a failing save is reported as failed and stays dirty; others save.
        let ro_dir = root.join("f04-ro");
        let _ = std::fs::create_dir_all(&ro_dir);
        let e = ro_dir.join("e.txt");
        let _ = std::fs::write(&e, "E\n");
        let f = w_("f04-f.txt", "F\n");
        // On Windows before the opening: there this also counts as a change of the files inside.
        #[cfg(windows)]
        set_mode(&ro_dir, 0o555);
        let (ve, vf) = (open(&weak, cx, &e).await, open(&weak, cx, &f).await);
        let mut f04 = (false, String::from("not opened"));
        if let (Some(ve), Some(vf)) = (ve, vf) {
            #[cfg(unix)]
            set_mode(&ro_dir, 0o555);
            let _ = weak.update_in(cx, |s, _, cx| {
                append(s, cx, ve, "e追記\n");
                append(s, cx, vf, "f追記\n");
            });
            let _ = weak.update_in(cx, |s, w, cx| s.save_all(w, cx));
            let done = queue_done(&weak, cx).await;
            f04 = weak
                .update_in(cx, |s, _, cx| {
                    let rep = s.last_save_queue_report.clone().unwrap_or_default();
                    let st = s.editor.read(cx).app.view_state(ve).ok().map(|x| x.save);
                    let ok = done
                        && dirty(s, cx, ve) == Some(true)
                        && read(&e) == "E\n"
                        && dirty(s, cx, vf) == Some(false)
                        && read(&f) == "F\nf追記\n"
                        && rep.failed.len() == 1
                        && rep.saved.len() == 1;
                    (ok, format!("done={done} e_status={st:?} report={rep:?}"))
                })
                .unwrap_or((false, "update failed".into()));
        }
        r.check("F04_PARTIAL_FAILURE_KEPT_DIRTY_AND_REPORTED", f04.0, f04.1);

        // ---- F11: Save and Close with a failing save keeps that tab open (still dirty).
        let g = w_("f11-g.txt", "G\n");
        let vg = open(&weak, cx, &g).await;
        let mut f11 = (false, String::from("not opened"));
        if let (Some(ve), Some(vg)) = (ve, vg) {
            let _ = weak.update_in(cx, |s, _, cx| append(s, cx, vg, "g追記\n"));
            tab_ops::set_close_prompt_answer(Some(0));
            let _ = weak.update_in(cx, |s, w, cx| {
                if let Some(id) = s.tabs.first().map(|t| t.id) {
                    s.close_tab_set(id, CloseSet::All, w, cx);
                }
            });
            let done = queue_done(&weak, cx).await;
            tab_ops::set_close_prompt_answer(None);
            f11 = weak
                .update_in(cx, |s, _, cx| {
                    let ok = done
                        && view_open(s, ve)
                        && dirty(s, cx, ve) == Some(true)
                        && !view_open(s, vg)
                        && read(&g) == "G\ng追記\n";
                    (
                        ok,
                        format!(
                            "done={done} e_open={} g_open={} notice={:?}",
                            view_open(s, ve),
                            view_open(s, vg),
                            s.notice
                        ),
                    )
                })
                .unwrap_or((false, "update failed".into()));
        }
        r.check("F11_FAILED_SAVE_NEVER_CLOSES_TAB", f11.0, f11.1);
        set_mode(&ro_dir, 0o755);
        reset_tabs(&weak, cx).await;

        // ---- F05: an external change makes Save All report a conflict; disk keeps the
        // external content (never overwritten), the document stays dirty.
        let h = w_("f05-h.txt", "H\n");
        let vh = open(&weak, cx, &h).await;
        let mut f05 = (false, String::from("not opened"));
        if let Some(vh) = vh {
            let _ = weak.update_in(cx, |s, _, cx| append(s, cx, vh, "h追記\n"));
            let _ = std::fs::write(&h, "外部で変更された内容\n");
            pause(cx, 50).await;
            let _ = weak.update_in(cx, |s, w, cx| s.save_all(w, cx));
            let done = queue_done(&weak, cx).await;
            f05 = weak
                .update_in(cx, |s, _, cx| {
                    let rep = s.last_save_queue_report.clone().unwrap_or_default();
                    let ok = done
                        && dirty(s, cx, vh) == Some(true)
                        && read(&h) == "外部で変更された内容\n"
                        && rep.saved.is_empty()
                        && (rep.conflicted.len() + rep.failed.len()) == 1;
                    (ok, format!("done={done} report={rep:?}"))
                })
                .unwrap_or((false, "update failed".into()));
        }
        r.check("F05_EXTERNAL_CHANGE_NOT_OVERWRITTEN", f05.0, f05.1);
        reset_tabs(&weak, cx).await;

        // ---- F06: an unconvertible character refuses the save (no silent replacement).
        let sj = root.join("f06-sjis.txt");
        let _ = std::fs::write(&sj, [0x93, 0xfa, 0x96, 0x7b, 0x8c, 0xea, 0x0a]); // 日本語\n
        let vs = open(&weak, cx, &sj).await;
        let mut f06 = (false, String::from("not opened"));
        if let Some(vs) = vs {
            let _ = weak.update_in(cx, |s, _, cx| append(s, cx, vs, "😀\n"));
            let _ = weak.update_in(cx, |s, w, cx| s.save_all(w, cx));
            let done = queue_done(&weak, cx).await;
            f06 = weak
                .update_in(cx, |s, _, cx| {
                    let rep = s.last_save_queue_report.clone().unwrap_or_default();
                    let disk = std::fs::read(&sj).unwrap_or_default();
                    let ok = done
                        && dirty(s, cx, vs) == Some(true)
                        && disk == [0x93, 0xfa, 0x96, 0x7b, 0x8c, 0xea, 0x0a]
                        && rep.failed.len() == 1;
                    (ok, format!("done={done} report={rep:?}"))
                })
                .unwrap_or((false, "update failed".into()));
        }
        r.check("F06_UNCONVERTIBLE_REFUSED_FILE_UNCHANGED", f06.0, f06.1);
        reset_tabs(&weak, cx).await;

        // ---- F07: a read-only (protected) document is never written by Save All.
        let f07 = weak
            .update_in(cx, |s, w, cx| {
                // No dirty documents at all: Save All writes nothing and says so.
                s.save_all(w, cx);
                let msg = s.notice.clone().map(|m| m.to_string()).unwrap_or_default();
                (!s.bulk_op_running && msg.contains("保存が必要な文書はありません"), msg)
            })
            .unwrap_or((false, "update failed".into()));
        r.check("F07A_NOTHING_TO_SAVE_WRITES_NOTHING", f07.0, f07.1);

        // ---- F07: a read-only document is listed as read-only and never written.
        let ro = w_("f07-ro.txt", "RO\n");
        let vro = open(&weak, cx, &ro).await;
        let mut f07b = (false, String::from("not opened"));
        if let Some(vro) = vro {
            let _ = weak.update_in(cx, |s, _, cx| append(s, cx, vro, "ro追記\n"));
            let pre = weak
                .update_in(cx, |s, _, cx| {
                    s.editor.update(cx, |ed, _| {
                        let _ = ed.app.set_view_read_only(vro, true);
                    });
                    let st = s.editor.read(cx).app.view_state(vro).ok();
                    format!("pre dirty={:?} ro={:?} text={:?}", st.as_ref().map(|x| x.dirty), st.as_ref().map(|x| x.read_only), text_of(s, cx, vro))
                })
                .unwrap_or_default();
            let _ = weak.update_in(cx, |s, w, cx| s.save_all(w, cx));
            let done = queue_done(&weak, cx).await;
            f07b = weak
                .update_in(cx, |s, _, cx| {
                    let rep = s.last_save_queue_report.clone().unwrap_or_default();
                    // Only a read-only document is dirty: no save starts and the notice says why.
                    let msg = s.notice.clone().map(|n| n.to_string()).unwrap_or_default();
                    let ok = done
                        && read(&ro) == "RO\n"
                        && dirty(s, cx, vro) == Some(true)
                        && msg.contains("読み取り専用")
                        && rep.saved.is_empty();
                    (ok, format!("{pre} done={done} notice={:?} report={rep:?}", s.notice))
                })
                .unwrap_or((false, "update failed".into()));
        }
        r.check("F07_READ_ONLY_NEVER_WRITTEN", f07b.0, f07b.1);
        reset_tabs(&weak, cx).await;

        // ---- F08: editing during the save: the newer edit stays unsaved (dirty). A 16 MiB
        // document keeps the save running long enough to edit while it is in progress.
        let k = root.join("f08-k.txt");
        let big: String = "K".repeat(16 * 1024 * 1024 - 1) + "\n";
        let _ = std::fs::write(&k, &big);
        let vk = open(&weak, cx, &k).await;
        let mut f08 = (false, String::from("not opened"));
        if let Some(vk) = vk {
            let _ = weak.update_in(cx, |s, w, cx| {
                append(s, cx, vk, "k1\n");
                s.save_all(w, cx);
            });
            let edited_in_progress = wait_for(&weak, cx, |s, _, cx| {
                let st = s.editor.read(cx).app.view_state(vk).ok()?;
                if st.save == SaveStatus::InProgress {
                    append(s, cx, vk, "k2\n");
                    Some(true)
                } else if st.save == SaveStatus::Saved && !st.dirty {
                    Some(false)
                } else {
                    None
                }
            })
            .await
            .unwrap_or(false);
            let done = queue_done(&weak, cx).await;
            f08 = weak
                .update_in(cx, |s, _, cx| {
                    let rep = s.last_save_queue_report.clone().unwrap_or_default();
                    let disk = std::fs::read(&k).unwrap_or_default();
                    let disk_ok = disk.len() == big.len() + 3 && disk.ends_with(b"\nk1\n");
                    let ok = edited_in_progress
                        && done
                        && disk_ok
                        && dirty(s, cx, vk) == Some(true)
                        && text_of(s, cx, vk).is_some_and(|t| t.ends_with("\nk1\nk2\n"))
                        && rep.saved_then_edited.len() == 1;
                    (
                        ok,
                        format!(
                            "edited_while_saving={edited_in_progress} done={done} disk_ok={disk_ok} report={rep:?}"
                        ),
                    )
                })
                .unwrap_or((false, "update failed".into()));
        }
        r.check("F08_EDIT_DURING_SAVE_STAYS_DIRTY", f08.0, f08.1);
        reset_tabs(&weak, cx).await;

        // ---- Q (source review M1/M2): while Save All runs, (1) closing a dirty tab does not
        // start a second save queue, and (2) a queued view that is closed before its turn is
        // saved through another view of the same document.
        let qbig = root.join("q-big.txt");
        let _ = std::fs::write(&qbig, "Q".repeat(16 * 1024 * 1024 - 1) + "\n");
        let qx = w_("q-x.txt", "QX\n");
        let qy = w_("q-y.txt", "QY\n");
        let (vbig, vx, vy) = (
            open(&weak, cx, &qbig).await,
            open(&weak, cx, &qx).await,
            open(&weak, cx, &qy).await,
        );
        let mut q = (false, String::from("not opened"));
        if let (Some(vbig), Some(vx), Some(vy)) = (vbig, vx, vy) {
            let setup = weak
                .update_in(cx, |s, w, cx| {
                    append(s, cx, vbig, "big\n");
                    append(s, cx, vx, "x追記\n");
                    // A second view of q-x.txt in its own tab (after the first one).
                    let second = s.editor.update(cx, |ed, _| {
                        let doc = ed.app.view(vx).ok()?.document;
                        ed.app.add_view(doc, crate::Mode::Text).ok()
                    })?;
                    s.tabs.push(super::Tab::new(second, "q-x.txt (2)".into()));
                    s.save_all(w, cx);
                    Some(second)
                })
                .ok()
                .flatten();
            let in_progress = wait_for(&weak, cx, |s, _, cx| {
                let st = s.editor.read(cx).app.view_state(vbig).ok()?;
                (st.save == SaveStatus::InProgress).then_some(())
            })
            .await
            .is_some();
            let during = weak
                .update_in(cx, |s, w, cx| {
                    // (1) a dirty tab's close asks nothing and starts nothing while the queue runs.
                    append(s, cx, vy, "y追記\n");
                    tab_ops::set_close_prompt_answer(Some(0));
                    if let Some(i) = s.tabs.iter().position(|t| t.view == vy) {
                        s.close_tab(i, w, cx);
                    }
                    tab_ops::set_close_prompt_answer(None);
                    let refused = view_open(s, vy)
                        && s.notice.as_ref().is_some_and(|n| n.contains("一括保存の実行中"));
                    // (2) the first view of q-x.txt closes (the document lives on in the second).
                    if let Some(i) = s.tabs.iter().position(|t| t.view == vx) {
                        s.remove_tab(i, w, cx);
                    }
                    refused
                })
                .unwrap_or(false);
            let done = queue_done(&weak, cx).await;
            q = weak
                .update_in(cx, |s, _, cx| {
                    let rep = s.last_save_queue_report.clone().unwrap_or_default();
                    let x_saved = read(&qx) == "QX\nx追記\n"
                        && setup.is_some_and(|v2| dirty(s, cx, v2) == Some(false));
                    let ok = setup.is_some()
                        && in_progress
                        && during
                        && done
                        && x_saved
                        && read(&qy) == "QY\n"
                        && dirty(s, cx, vy) == Some(true)
                        && rep.saved.len() == 2;
                    (
                        ok,
                        format!("in_progress={in_progress} second_queue_refused={during} x_saved_via_other_view={x_saved} report={rep:?}"),
                    )
                })
                .unwrap_or((false, "update failed".into()));
        }
        r.check("Q_SAVE_ALL_RUNNING_NO_SECOND_QUEUE_AND_RETARGET", q.0, q.1);
        let _ = std::fs::remove_file(&qbig);
        reset_tabs(&weak, cx).await;

        // ---- F10 / F13 / F14: close sets with Don't Save / Cancel / Save.
        let names = ["t1.txt", "t2.txt", "t3.txt", "t4.txt"];
        let mut views = Vec::new();
        for n in names {
            let p = w_(n, &format!("{n}\n"));
            if let Some(v) = open(&weak, cx, &p).await {
                views.push((v, p));
            }
        }
        let mut f13 = (false, String::from("not opened"));
        let mut f14 = (false, String::from("not opened"));
        let mut f10 = (false, String::from("not opened"));
        if views.len() == 4 {
            let (v1, v2, v3, v4) = (views[0].0, views[1].0, views[2].0, views[3].0);
            // Close Right of t2 (t3 dirty): Cancel keeps everything.
            let _ = weak.update_in(cx, |s, _, cx| append(s, cx, v3, "dirty3\n"));
            tab_ops::set_close_prompt_answer(Some(2));
            let _ = weak.update_in(cx, |s, w, cx| {
                if let Some(id) = tab_of_view(s, v2) {
                    s.close_tab_set(id, CloseSet::Right, w, cx);
                }
            });
            pause(cx, 50).await;
            let cancel_ok = weak
                .update_in(cx, |s, _, _| [v1, v2, v3, v4].iter().all(|v| view_open(s, *v)))
                .unwrap_or(false);
            // Close Right of t2 with Don't Save: t3, t4 close; t3's disk content is unchanged.
            tab_ops::set_close_prompt_answer(Some(1));
            let _ = weak.update_in(cx, |s, w, cx| {
                if let Some(id) = tab_of_view(s, v2) {
                    s.close_tab_set(id, CloseSet::Right, w, cx);
                }
            });
            pause(cx, 50).await;
            f14 = weak
                .update_in(cx, |s, _, _| {
                    let ok = cancel_ok
                        && view_open(s, v1)
                        && view_open(s, v2)
                        && !view_open(s, v3)
                        && !view_open(s, v4)
                        && read(&views[2].1) == "t3.txt\n";
                    (ok, format!("cancel_kept_all={cancel_ok} tabs={}", s.tabs.len()))
                })
                .unwrap_or((false, "update failed".into()));
            // Close Others of t2 (t1 dirty) with Save: t1 is saved, then closed.
            let _ = weak.update_in(cx, |s, _, cx| append(s, cx, v1, "dirty1\n"));
            tab_ops::set_close_prompt_answer(Some(0));
            let _ = weak.update_in(cx, |s, w, cx| {
                if let Some(id) = tab_of_view(s, v2) {
                    s.close_tab_set(id, CloseSet::Others, w, cx);
                }
            });
            let done = queue_done(&weak, cx).await;
            f13 = weak
                .update_in(cx, |s, _, _| {
                    let ok = done
                        && !view_open(s, v1)
                        && view_open(s, v2)
                        && read(&views[0].1) == "t1.txt\ndirty1\n";
                    (ok, format!("done={done} tabs={}", s.tabs.len()))
                })
                .unwrap_or((false, "update failed".into()));
            // Close All with Don't Save (t2 dirty): every tab closes, one untitled remains.
            let _ = weak.update_in(cx, |s, _, cx| append(s, cx, v2, "dirty2\n"));
            tab_ops::set_close_prompt_answer(Some(1));
            let _ = weak.update_in(cx, |s, w, cx| {
                if let Some(id) = tab_of_view(s, v2) {
                    s.close_tab_set(id, CloseSet::All, w, cx);
                }
            });
            pause(cx, 50).await;
            f10 = weak
                .update_in(cx, |s, _, cx| {
                    let fresh = s.tabs.len() == 1
                        && dirty(s, cx, s.tabs[0].view) == Some(false)
                        && s.editor.read(cx).app.document_path(s.tabs[0].view).ok().flatten().is_none();
                    let ok = !view_open(s, v2) && fresh && read(&views[1].1) == "t2.txt\n";
                    (ok, format!("tabs={} fresh_untitled={fresh}", s.tabs.len()))
                })
                .unwrap_or((false, "update failed".into()));
            tab_ops::set_close_prompt_answer(None);
        }
        r.check("F14_CLOSE_RIGHT_CANCEL_AND_DONT_SAVE", f14.0, f14.1);
        r.check("F13_CLOSE_OTHERS_SAVE_THEN_CLOSE", f13.0, f13.1);
        r.check("F10_CLOSE_ALL_DONT_SAVE_LEAVES_FRESH_TAB", f10.0, f10.1);
        reset_tabs(&weak, cx).await;

        // ---- F12: an approval for a revision that changed is never reused.
        let m = w_("f12-m.txt", "M\n");
        let vm = open(&weak, cx, &m).await;
        let mut f12 = (false, String::from("not opened"));
        if let Some(vm) = vm {
            f12 = weak
                .update_in(cx, |s, w, cx| {
                    append(s, cx, vm, "承認前\n");
                    let Some(id) = tab_of_view(s, vm) else {
                        return (false, "no tab".into());
                    };
                    let idx = s.tab_index_by_id(id).unwrap_or(0);
                    let views = s.tab_closing_views(idx);
                    let super::diff_panel::CloseProtectionCheck::NeedsConfirmation(endangered) =
                        s.check_views_close_protection(&views, cx)
                    else {
                        return (false, "no confirmation needed".into());
                    };
                    // The user approved "Don't Save" for this revision; then an edit arrives.
                    append(s, cx, vm, "承認後の編集\n");
                    s.finish_close_with_answer(Some(1), vec![id], endangered, w, cx);
                    let kept = view_open(s, vm)
                        && text_of(s, cx, vm).as_deref() == Some("M\n承認前\n承認後の編集\n");
                    (kept, format!("kept={kept} notice={:?}", s.notice))
                })
                .unwrap_or((false, "update failed".into()));
        }
        r.check("F12_STALE_APPROVAL_NOT_REUSED", f12.0, f12.1);
        reset_tabs(&weak, cx).await;

        // ---- B2: closing one dirty tab (cmd-w path) offers Save / Don't Save / Cancel;
        // Cancel keeps it, Save and Close writes the file and then closes the tab.
        // ASCII: a short Japanese fixture can be ambiguous between encodings and would open
        // read-only (the existing detection protection), which is not what this check tests.
        let one = w_("b2-one.txt", "b2 one\n");
        let v1 = open(&weak, cx, &one).await;
        let mut b2 = (false, String::from("not opened"));
        if let Some(v1) = v1 {
            let (was_dirty, before_close) = weak
                .update_in(cx, |s, _, cx| {
                    append(s, cx, v1, "閉じる前\n");
                    (
                        dirty(s, cx, v1) == Some(true),
                        format!(
                            "before: dirty={:?} tabs={} st={:?} text={:?} notice={:?}",
                            dirty(s, cx, v1),
                            s.tabs.len(),
                            s.editor.read(cx).app.view_state(v1).ok().map(|x| (x.read_only, x.save, x.revision)),
                            text_of(s, cx, v1),
                            s.notice
                        ),
                    )
                })
                .unwrap_or_default();
            let idx = |s: &Shell| s.tabs.iter().position(|t| t.view == v1);
            tab_ops::set_close_prompt_answer(Some(2));
            let _ = weak.update_in(cx, |s, w, cx| {
                if let Some(i) = idx(s) {
                    s.close_tab(i, w, cx);
                }
            });
            pause(cx, 50).await;
            let (cancel_kept, pre) = weak
                .update_in(cx, |s, _, cx| {
                    (
                        view_open(s, v1) && dirty(s, cx, v1) == Some(true),
                        format!("open={} dirty={:?} notice={:?}", view_open(s, v1), dirty(s, cx, v1), s.notice),
                    )
                })
                .unwrap_or_default();
            tab_ops::set_close_prompt_answer(Some(0));
            let _ = weak.update_in(cx, |s, w, cx| {
                if let Some(i) = idx(s) {
                    s.close_tab(i, w, cx);
                }
            });
            let done = queue_done(&weak, cx).await;
            tab_ops::set_close_prompt_answer(None);
            b2 = weak
                .update_in(cx, |s, _, _| {
                    let ok = was_dirty && cancel_kept && done && !view_open(s, v1) && read(&one) == "b2 one\n閉じる前\n";
                    (ok, format!("{before_close} cancel_kept={cancel_kept} [{pre}] done={done} closed={} disk={:?}", !view_open(s, v1), read(&one)))
                })
                .unwrap_or((false, "update failed".into()));
        }
        r.check("B2_SINGLE_TAB_CLOSE_CANCEL_THEN_SAVE_AND_CLOSE", b2.0, b2.1);
        reset_tabs(&weak, cx).await;

        // ---- C1 (design review): two tabs sharing one dirty document closed together are
        // never both closed by counting each other as the survivor.
        let n = w_("c1-n.txt", "N\n");
        let vn = open(&weak, cx, &n).await;
        let mut c1 = (false, String::from("not opened"));
        if let Some(vn) = vn {
            c1 = weak
                .update_in(cx, |s, w, cx| {
                    append(s, cx, vn, "共有\n");
                    // A second tab on the same document (as "Compare This Tab" does).
                    let second = s.editor.update(cx, |ed, _| {
                        let doc = ed.app.view(vn).ok()?.document;
                        ed.app.add_view(doc, crate::Mode::Text).ok()
                    });
                    let Some(v2) = second else {
                        return (false, "no second view".into());
                    };
                    s.tabs.push(super::Tab::new(v2, "c1-n.txt (2)".into()));
                    let ids: Vec<u64> = s
                        .tabs
                        .iter()
                        .filter(|t| t.view == vn || t.view == v2)
                        .map(|t| t.id)
                        .collect();
                    let kept = s.close_tabs_if_safe(&ids, w, cx);
                    let ok = kept == 2 && view_open(s, vn) && view_open(s, v2);
                    (ok, format!("kept={kept}"))
                })
                .unwrap_or((false, "update failed".into()));
        }
        r.check("C1_SHARED_DIRTY_DOCUMENT_NOT_CLOSED_BY_SET", c1.0, c1.1);
        reset_tabs(&weak, cx).await;

        // ---- F15 / F16 / F17 / F18: reorder by ID keeps identity, undo and selection;
        // the session saves the new order.
        let mut rv = Vec::new();
        for n in ["r1.txt", "r2.txt", "r3.txt"] {
            let p = w_(n, &format!("{n}\n"));
            if let Some(v) = open(&weak, cx, &p).await {
                rv.push((v, p));
            }
        }
        let mut f15 = (false, String::from("not opened"));
        let mut f17 = (false, String::from("not opened"));
        let mut f18 = (false, String::from("not opened"));
        if rv.len() == 3 {
            let (r1, r2, r3) = (rv[0].0, rv[1].0, rv[2].0);
            f15 = weak
                .update_in(cx, |s, w, cx| {
                    // Drop the untitled placeholder left by the reset so the order is r1 r2 r3.
                    let extra: Vec<u64> = s
                        .tabs
                        .iter()
                        .filter(|t| ![r1, r2, r3].contains(&t.view))
                        .map(|t| t.id)
                        .collect();
                    for id in extra {
                        if let Some(i) = s.tab_index_by_id(id) {
                            s.remove_tab(i, w, cx);
                        }
                    }
                    append(s, cx, r2, "r2編集\n");
                    let before = s.editor.read(cx).app.view_state(r2).ok();
                    if let Some(i) = s.tabs.iter().position(|t| t.view == r2) {
                        s.activate_tab(i, w, cx);
                    }
                    let (id1, id3) = (tab_of_view(s, r1), tab_of_view(s, r3));
                    let (Some(id1), Some(id3)) = (id1, id3) else {
                        return (false, "ids".into());
                    };
                    s.reorder_tab(id3, Some(id1), cx);
                    let order: Vec<ViewId> = s.tabs.iter().map(|t| t.view).collect();
                    let after = s.editor.read(cx).app.view_state(r2).ok();
                    let active_view = s.tabs.get(s.active).map(|t| t.view);
                    let same = match (&before, &after) {
                        (Some(b), Some(a)) => {
                            b.revision == a.revision
                                && b.selections == a.selections
                                && b.dirty == a.dirty
                                && b.undo_depth == a.undo_depth
                                && b.redo_depth == a.redo_depth
                        }
                        _ => false,
                    };
                    let ok = order == vec![r3, r1, r2]
                        && active_view == Some(r2)
                        && s.editor.read(cx).view == r2
                        && same;
                    // Close Right of r1 must close r2 by identity (not by the old position).
                    (ok, format!("order_ok={} active_ok={} state_same={same}", order == vec![r3, r1, r2], active_view == Some(r2)))
                })
                .unwrap_or((false, "update failed".into()));
            // F18: a drop on itself / no movement changes nothing.
            f18 = weak
                .update_in(cx, |s, _, cx| {
                    let before = tab_ids(s);
                    if let Some(id) = tab_of_view(s, r1) {
                        s.reorder_tab(id, Some(id), cx);
                    }
                    let after = tab_ids(s);
                    (before == after, format!("unchanged={}", before == after))
                })
                .unwrap_or((false, "update failed".into()));
            // F17: the saved session lists the tabs in the new order.
            f17 = weak
                .update_in(cx, |s, w, cx| {
                    let persisted = s.persist_phase7_session(false, w, cx);
                    let Some(store) = s.phase7.session.clone() else {
                        return (false, "no session store (lock not acquired)".into());
                    };
                    let restored = store
                        .restore_without_disk_probe(
                            momiji_storage::WindowRect {
                                x: 0,
                                y: 0,
                                width: 1600,
                                height: 1000,
                            },
                            u64::MAX,
                        )
                        .ok()
                        .flatten();
                    let paths: Vec<Option<PathBuf>> = restored
                        .as_ref()
                        .map(|rs| rs.tabs.iter().map(|t| t.tab.path.clone()).collect())
                        .unwrap_or_default();
                    let want = vec![Some(rv[2].1.clone()), Some(rv[0].1.clone()), Some(rv[1].1.clone())];
                    let active = restored.as_ref().map(|rs| rs.active_tab);
                    let ok = persisted && paths == want && active == Some(2);
                    (ok, format!("persisted={persisted} paths_ok={} active={active:?}", paths == want))
                })
                .unwrap_or((false, "update failed".into()));
            // F16: undo after the reorder applies to the same document.
            let f16 = weak
                .update_in(cx, |s, _, cx| {
                    let _ = s.editor.update(cx, |ed, _| ed.app.dispatch(r2, CommandId::Undo, CommandArgs::None));
                    let t2 = text_of(s, cx, r2);
                    let t1 = text_of(s, cx, r1);
                    let ok = t2.as_deref() == Some("r2.txt\n") && t1.as_deref() == Some("r1.txt\n");
                    (ok, format!("r2={t2:?} r1={t1:?}"))
                })
                .unwrap_or((false, "update failed".into()));
            r.check("F16_UNDO_AFTER_REORDER_SAME_DOCUMENT", f16.0, f16.1);
        }
        r.check("F15_REORDER_KEEPS_IDENTITY_AND_STATE", f15.0, f15.1);
        r.check("F17_SESSION_SAVES_NEW_ORDER", f17.0, f17.1);
        r.check("F18_NO_MOVE_CHANGES_NOTHING", f18.0, f18.1);

        // ---- C-1: tab keys through the real keymap.
        let kb = weak
            .update_in(cx, |s, w, cx| {
                s.activate_tab(0, w, cx);
                s.active
            })
            .unwrap_or(99);
        let mut seq = vec![kb];
        for k in ["ctrl-tab", "cmd-shift-]", "ctrl-shift-tab", "cmd-alt-left", "ctrl-9", "ctrl-1", "ctrl-2"] {
            key(&weak, cx, k).await;
            seq.push(weak.update_in(cx, |s, _, _| s.active).unwrap_or(99));
        }
        r.check(
            "C1_TAB_KEYS_NEXT_PREV_NUMBER_LAST",
            seq == vec![0, 1, 2, 1, 0, 2, 0, 1],
            format!("active sequence={seq:?}"),
        );
        reset_tabs(&weak, cx).await;

        // ---- F19 / F20 / F23: duplicate open selects the existing tab (same file through a
        // symbolic link or a relative spelling); a different file always opens its own tab.
        let dup_dir = root.join("日本語 フォルダ");
        let _ = std::fs::create_dir_all(&dup_dir);
        let dp = dup_dir.join("重複 テスト.txt");
        let _ = std::fs::write(&dp, "dup\n");
        let other = dup_dir.join("別のファイル.txt");
        let _ = std::fs::write(&other, "dup\n");
        // Windows: a link is refused by design, and names ignore case.
        let link = if cfg!(windows) {
            dup_dir.join("重複 テスト.TXT")
        } else {
            root.join("dup-link.txt")
        };
        if !cfg!(windows) {
            super::test_os::symlink(&dp, &link).expect("a link");
        }
        let vd = open(&weak, cx, &dp).await;
        let mut f19 = (false, String::from("not opened"));
        if let Some(vd) = vd {
            let count_before = weak.update_in(cx, |s, _, _| s.tabs.len()).unwrap_or(0);
            for p in [dp.clone(), link.clone(), dup_dir.join(".").join("重複 テスト.txt")] {
                let _ = weak.update_in(cx, |s, w, cx| {
                    s.activate_tab(0, w, cx);
                    s.open_path_dedup(p, w, cx);
                });
                pause(cx, 300).await;
            }
            f19 = weak
                .update_in(cx, |s, _, cx| {
                    let ok = s.tabs.len() == count_before && s.editor.read(cx).view == vd;
                    (ok, format!("tabs {count_before}->{} active_is_doc={}", s.tabs.len(), s.editor.read(cx).view == vd))
                })
                .unwrap_or((false, "update failed".into()));
            let _ = weak.update_in(cx, |s, w, cx| s.open_path_dedup(other.clone(), w, cx));
            let vo = wait_for(&weak, cx, |s, _, cx| {
                let v = s.editor.read(cx).view;
                (s.editor.read(cx).app.document_path(v).ok().flatten().as_deref() == Some(other.as_path()))
                    .then_some(v)
            })
            .await;
            r.check(
                "F20_DIFFERENT_FILE_SAME_CONTENT_OPENS_OWN_TAB",
                vo.is_some_and(|v| v != vd),
                format!("other_view={vo:?}"),
            );
        }
        r.check("F19_F23_DUPLICATE_OPEN_SELECTS_EXISTING", f19.0, f19.1);

        // ---- F21: Finder open requests (the on_open_urls queue): new files open once each,
        // an already-open document is selected, URLs other than file:// are ignored.
        let fa = w_("finder-a.txt", "fa\n");
        let fb = w_("finder b 日本.txt", "fb\n");
        let before = weak.update_in(cx, |s, _, _| s.tabs.len()).unwrap_or(0);
        let urls = vec![
            url::Url::from_file_path(&fa).map(|u| u.to_string()).unwrap_or_default(),
            url::Url::from_file_path(&fb).map(|u| u.to_string()).unwrap_or_default(),
            url::Url::from_file_path(&fa).map(|u| u.to_string()).unwrap_or_default(),
            url::Url::from_file_path(&dp).map(|u| u.to_string()).unwrap_or_default(),
            "https://example.invalid/x.txt".to_owned(),
        ];
        tab_ops::queue_open_urls(urls);
        let opened = wait_for(&weak, cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            let has = |p: &Path| s.tabs.iter().any(|t| ed.app.document_path(t.view).ok().flatten().as_deref() == Some(p));
            (has(&fa) && has(&fb)).then_some(())
        })
        .await;
        pause(cx, 500).await;
        let f21 = weak
            .update_in(cx, |s, _, _| {
                let ok = opened.is_some() && s.tabs.len() == before + 2;
                (ok, format!("tabs {before}->{}", s.tabs.len()))
            })
            .unwrap_or((false, "update failed".into()));
        r.check("F21_FINDER_OPEN_QUEUE_EACH_ONCE", f21.0, f21.1);

        // ---- F22 / F24: drop classification and rules (no folder scan, no execution).
        let drop_dir = root.join("drop-folder");
        let _ = std::fs::create_dir_all(&drop_dir);
        let script = w_("drop-script.sh", "#!/bin/sh\necho should-never-run > ran.txt\n");
        let missing = root.join("does-not-exist.txt");
        let (dirs, files, other_n) = super::diff_panel::classify_dropped(vec![
            drop_dir.clone(),
            script.clone(),
            missing.clone(),
        ]);
        let class_ok = dirs == vec![drop_dir.clone()] && files == vec![script.clone()] && other_n == 1;
        let before = weak.update_in(cx, |s, _, _| s.tabs.len()).unwrap_or(0);
        let _ = weak.update_in(cx, |s, w, cx| {
            s.apply_external_paths_drop(dirs, files, other_n, w, cx);
        });
        let opened_script = wait_for(&weak, cx, |s, _, cx| {
            let v = s.editor.read(cx).view;
            (s.editor.read(cx).app.document_path(v).ok().flatten().as_deref() == Some(script.as_path()))
                .then_some(v)
        })
        .await;
        pause(cx, 300).await;
        let f22 = weak
            .update_in(cx, |s, _, cx| {
                let text = opened_script.and_then(|v| text_of(s, cx, v));
                let ok = class_ok
                    && s.tabs.len() == before + 1
                    && text.as_deref() == Some("#!/bin/sh\necho should-never-run > ran.txt\n")
                    && !root.join("ran.txt").exists()
                    && s.notice.as_ref().is_some_and(|n| n.contains("フォルダ"));
                (ok, format!("class_ok={class_ok} tabs {before}->{} notice={:?}", s.tabs.len(), s.notice))
            })
            .unwrap_or((false, "update failed".into()));
        r.check("F22_F24_DROP_OPENS_FILE_ONLY_NO_SCAN_NO_RUN", f22.0, f22.1);

        // ---- D-3: Reveal in Finder for a saved file; refused for an untitled document.
        if let Ok(mut log) = tab_ops::REVEAL_LOG.lock() {
            log.clear();
        }
        let _ = weak.update_in(cx, |s, _, cx| {
            let i = s.active;
            s.reveal_tab_in_finder(i, cx);
        });
        pause(cx, 300).await;
        let _ = new_untitled(&weak, cx, "").await;
        let untitled_msg = weak
            .update_in(cx, |s, _, cx| {
                let i = s.active;
                s.reveal_tab_in_finder(i, cx);
                s.notice.clone().map(|n| n.to_string()).unwrap_or_default()
            })
            .unwrap_or_default();
        pause(cx, 100).await;
        let log = tab_ops::REVEAL_LOG.lock().map(|l| l.clone()).unwrap_or_default();
        r.check(
            "D3_REVEAL_SAVED_FILE_REFUSE_UNTITLED",
            log == vec![script.clone()] && untitled_msg.contains(crate::os_words::file_manager!(ja)),
            format!("log_len={} untitled_notice={untitled_msg:?}", log.len()),
        );

        // ---- F26 / F27: recent files: reopen selects the open tab; one entry removed;
        // clear empties the list (files themselves untouched).
        let f26 = weak
            .update_in(cx, |s, w, cx| {
                let recent: Vec<PathBuf> = s.editor.read(cx).app.recent_and_favorites().recent().to_vec();
                let has_fa = recent.contains(&fa);
                let before = s.tabs.len();
                s.open_path_dedup(fa.clone(), w, cx);
                let selected = s
                    .tabs
                    .get(s.active)
                    .and_then(|t| s.editor.read(cx).app.document_path(t.view).ok().flatten())
                    .as_deref()
                    == Some(fa.as_path());
                s.remove_recent_file(&fa, cx);
                let removed = !s.editor.read(cx).app.recent_and_favorites().recent().contains(&fa);
                let menu_synced = super::RECENT_MENU_PATHS
                    .lock()
                    .is_ok_and(|m| !m.contains(&fa));
                s.clear_recent_files(cx);
                let cleared = s.editor.read(cx).app.recent_and_favorites().recent().is_empty();
                let ok = has_fa
                    && selected
                    && s.tabs.len() == before
                    && removed
                    && menu_synced
                    && cleared
                    && fa.exists();
                (
                    ok,
                    format!("has={has_fa} selected={selected} removed={removed} menu={menu_synced} cleared={cleared}"),
                )
            })
            .unwrap_or((false, "update failed".into()));
        r.check("F26_F27_RECENT_REOPEN_REMOVE_CLEAR", f26.0, f26.1);

        // ---- F28: no tab switch, Save All or close while IME composition is active.
        let f28 = weak
            .update_in(cx, |s, w, cx| {
                let active = s.active;
                let tabs = s.tabs.len();
                s.editor.update(cx, |ed, cx| {
                    ed.replace_and_mark_text_in_range(None, "にほん", Some(0..3), w, cx);
                });
                let composing = s.any_ime_composing(cx);
                s.activate_next_tab(true, w, cx);
                s.save_all(w, cx);
                if let Some(id) = s.tabs.get(s.active).map(|t| t.id) {
                    s.close_tab_set(id, CloseSet::Others, w, cx);
                }
                let ok = composing && s.active == active && s.tabs.len() == tabs && !s.bulk_op_running;
                s.editor.update(cx, |ed, cx| ed.unmark_text(w, cx));
                (ok, format!("composing={composing} active_kept={} tabs_kept={}", s.active == active, s.tabs.len() == tabs))
            })
            .unwrap_or((false, "update failed".into()));
        r.check("F28_IME_COMPOSING_BLOCKS_TAB_OPERATIONS", f28.0, f28.1);
        reset_tabs(&weak, cx).await;

        // ---- B-3: Reload from Disk: confirmation when dirty; reload shows the disk content.
        let rl = w_("reload.txt", "版1\n");
        let vr = open(&weak, cx, &rl).await;
        let mut b3 = (false, String::from("not opened"));
        if let Some(vr) = vr {
            let _ = weak.update_in(cx, |s, _, cx| append(s, cx, vr, "未保存の編集\n"));
            // Cancel keeps the edit.
            tab_ops::set_reload_prompt_answer(Some(1));
            let _ = weak.update_in(cx, |s, w, cx| s.reload_from_disk(w, cx));
            pause(cx, 300).await;
            let kept = weak
                .update_in(cx, |s, _, cx| text_of(s, cx, vr).as_deref() == Some("版1\n未保存の編集\n"))
                .unwrap_or(false);
            // The external change and the watcher's banner for this view (raised through the
            // watcher's own function: the watcher reports on window activation); the reload
            // must reuse that banner instead of creating a second one.
            let _ = std::fs::write(&rl, "版2 外部\n");
            let fp = momiji_storage::FileFingerprint::capture(&rl, momiji_storage::DEFAULT_HASH_THRESHOLD_BYTES).ok();
            let watcher_banner = weak
                .update_in(cx, |s, w, cx| {
                    s.record_external_conflict_banner(
                        vr,
                        rl.clone(),
                        momiji_storage::ExternalChangeKind::ContentModified,
                        fp,
                        Some(w),
                        cx,
                    )
                })
                .ok()
                .flatten();
            let seq_before = weak.update_in(cx, |s, _, _| s.phase7.conflict_seq).unwrap_or(0);
            tab_ops::set_reload_prompt_answer(Some(0));
            let _ = weak.update_in(cx, |s, w, cx| s.reload_from_disk(w, cx));
            let reloaded = wait_for(&weak, cx, |s, _, cx| {
                (text_of(s, cx, vr).as_deref() == Some("版2 外部\n") && dirty(s, cx, vr) == Some(false))
                    .then_some(())
            })
            .await
            .is_some();
            tab_ops::set_reload_prompt_answer(None);
            let seq_after = weak.update_in(cx, |s, _, _| s.phase7.conflict_seq).unwrap_or(0);
            let reused = watcher_banner.is_some() && seq_after == seq_before;
            b3 = (
                kept && reloaded && reused,
                format!("cancel_kept={kept} reloaded={reloaded} reused_same_view_banner={reused} (seq {seq_before}->{seq_after})"),
            );
            // H2: another document's conflict banner is never taken over by a reload.
            let other = w_("reload-other.txt", "他の\n");
            if let Some(vo) = open(&weak, cx, &other).await {
                // A dirty document: an external change raises the conflict banner (a clean one
                // is reloaded silently).
                let _ = weak.update_in(cx, |s, _, cx| append(s, cx, vo, "他の編集\n"));
                let _ = std::fs::write(&other, "他 外部\n");
                // The watcher reports external changes on window activation; raise the same
                // banner through the watcher's own function.
                let fp = momiji_storage::FileFingerprint::capture(&other, momiji_storage::DEFAULT_HASH_THRESHOLD_BYTES).ok();
                let banner = weak
                    .update_in(cx, |s, w, cx| {
                        s.record_external_conflict_banner(
                            vo,
                            other.clone(),
                            momiji_storage::ExternalChangeKind::ContentModified,
                            fp,
                            Some(w),
                            cx,
                        )
                    })
                    .ok()
                    .flatten();
                let _ = weak.update_in(cx, |s, w, cx| {
                    if let Some(i) = s.tabs.iter().position(|t| t.view == vr) {
                        s.activate_tab(i, w, cx);
                    }
                    s.reload_from_disk(w, cx);
                });
                pause(cx, 400).await;
                let kept_banner = weak
                    .update_in(cx, |s, _, _| {
                        s.phase7.external_conflict.as_ref().map(|c| (c.view, c.conflict_id))
                    })
                    .ok()
                    .flatten();
                let (msg, vr_text) = weak
                    .update_in(cx, |s, _, cx| {
                        (s.notice.clone().map(|n| n.to_string()).unwrap_or_default(), text_of(s, cx, vr))
                    })
                    .unwrap_or_default();
                r.check(
                    "B3_H2_OTHER_BANNER_NOT_TAKEN_OVER",
                    banner.is_some()
                        && kept_banner == banner.map(|id| (vo, id))
                        && msg.contains("別の文書の外部変更")
                        && vr_text.as_deref() == Some("版2 外部\n"),
                    format!("banner={banner:?} after={kept_banner:?} notice={msg:?}"),
                );
            } else {
                r.check("B3_H2_OTHER_BANNER_NOT_TAKEN_OVER", false, "not opened".into());
            }
        }
        r.check("B3_RELOAD_FROM_DISK_CONFIRM_AND_RELOAD", b3.0, b3.1);

        // ---- F25: a known network location is refused before any I/O (a local folder is
        // registered as a network mount for the test); no tab, no reservation left behind.
        let net = root.join("net-share");
        let _ = std::fs::create_dir_all(&net);
        let net_file = net.join("doc.txt");
        let _ = std::fs::write(&net_file, "net\n");
        if let Ok(mut p) = super::network_guard::TEST_NETWORK_PREFIX.lock() {
            *p = Some(net.clone());
        }
        let before = weak.update_in(cx, |s, _, _| s.tabs.len()).unwrap_or(0);
        let is_net_notice = |s: &Shell| {
            s.notice
                .as_ref()
                .is_some_and(|n| n.contains("ネットワーク上の場所"))
        };
        // (a) direct open
        let direct = weak
            .update_in(cx, |s, w, cx| {
                s.notice = None;
                s.open_path_dedup(net_file.clone(), w, cx);
                is_net_notice(s)
            })
            .unwrap_or(false);
        // (b) the Finder queue: refused when drained, the queue empties
        let _ = weak.update_in(cx, |s, _, _| s.notice = None);
        tab_ops::queue_open_urls(vec![url::Url::from_file_path(&net_file).map(|u| u.to_string()).unwrap_or_default()]);
        let queued = wait_for(&weak, cx, |s, _, _| (is_net_notice(s) && s.open_queue.is_empty()).then_some(()))
            .await
            .is_some();
        // (c) the load path itself releases a reservation it refuses
        let load_path = weak
            .update_in(cx, |s, w, cx| {
                s.notice = None;
                s.opening_paths.insert(net_file.clone());
                s.open_path_in_new_tab(net_file.clone(), None, None, w, cx);
                is_net_notice(s) && !s.opening_paths.contains(&net_file)
            })
            .unwrap_or(false);
        pause(cx, 500).await;
        let f25 = weak
            .update_in(cx, |s, _, _| {
                let ok = direct && queued && load_path && s.tabs.len() == before && s.opening_paths.is_empty();
                (
                    ok,
                    format!("direct={direct} queue={queued} load_path_released={load_path} tabs {before}->{} reservations={}", s.tabs.len(), s.opening_paths.len()),
                )
            })
            .unwrap_or((false, "update failed".into()));
        if let Ok(mut p) = super::network_guard::TEST_NETWORK_PREFIX.lock() {
            *p = None;
        }
        r.check("F25_NETWORK_PATH_REFUSED_NO_TAB_NO_RESERVATION", f25.0, f25.1);

        // ---- F29: a file opened from Finder carries com.apple.lastuseddate#PS (LaunchServices).
        // Save All saves it and keeps that attribute byte-for-byte (formerly refused as an
        // unsupported attribute: Finder-opened files could not be saved in place).
        reset_tabs(&weak, cx).await;
        let fa = w_("f29-finder.txt", "finder opened\n");
        #[cfg(unix)]
        let xattr = |args: &[&str]| {
            std::process::Command::new("/usr/bin/xattr")
                .args(args)
                .arg("com.apple.lastuseddate#PS")
                .args((args == ["-wx"]).then_some("0102030405060708090A0B0C0D0E0F10"))
                .arg(&fa)
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        };
        // On Windows the mark of a file from the web lies in a second stream of the file.
        #[cfg(windows)]
        let xattr = |args: &[&str]| {
            let stream = format!("{}:Zone.Identifier", fa.display());
            if args == ["-wx"] {
                std::fs::write(&stream, "0102030405060708090A0B0C0D0E0F10").ok()?;
            }
            std::fs::read_to_string(&stream).ok()
        };
        let set = xattr(&["-wx"]).is_some();
        let mut f29 = (false, format!("xattr set={set}"));
        if let (true, Some(v)) = (set, open(&weak, cx, &fa).await) {
            let _ = weak.update_in(cx, |s, w, cx| {
                append(s, cx, v, "saved\n");
                s.save_all(w, cx);
            });
            let done = queue_done(&weak, cx).await;
            let kept = xattr(&["-px"]).unwrap_or_default();
            let kept_ok = kept.split_whitespace().collect::<String>() == "0102030405060708090A0B0C0D0E0F10";
            f29 = weak
                .update_in(cx, |s, _, cx| {
                    let rep = s.last_save_queue_report.clone().unwrap_or_default();
                    let ok = done
                        && read(&fa) == "finder opened\nsaved\n"
                        && dirty(s, cx, v) == Some(false)
                        && kept_ok
                        && rep.saved.len() == 1;
                    (ok, format!("saved={:?} attribute_kept={kept_ok} report={rep:?}", read(&fa)))
                })
                .unwrap_or((false, "update failed".into()));
        }
        r.check("F29_FINDER_OPENED_FILE_SAVES_AND_KEEPS_ATTRIBUTE", f29.0, f29.1);

        reset_tabs(&weak, cx).await;
        let mut report = r.lines.join("\n");
        report.push_str(&format!(
            "\nP8_8_3_STATUS={}\n",
            if r.pass { "PASS" } else { "FAIL" }
        ));
        set_mode(&ro_dir, 0o755);
        let _ = std::fs::remove_dir_all(&root);
        super::harness::finish(&weak, cx, &state_path, &report, r.pass);
    })
    .detach();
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

/// Largest gap between GUI-thread turns while `busy` holds, sampled every ~4 ms: an
/// operation that blocked the GUI thread shows up as one long gap.
async fn max_gui_gap_while(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    limit: Duration,
    mut busy: impl FnMut(&Shell, &Context<Shell>) -> bool,
) -> (f64, f64, bool) {
    let start = std::time::Instant::now();
    let mut last = start;
    let mut worst = 0.0f64;
    let mut finished = false;
    while start.elapsed() < limit {
        let still = weak.update_in(cx, |s, _, cx| busy(s, cx)).unwrap_or(false);
        let now = std::time::Instant::now();
        worst = worst.max(now.duration_since(last).as_secs_f64() * 1000.0);
        last = now;
        if !still {
            finished = true;
            break;
        }
        cx.background_executor()
            .timer(Duration::from_millis(4))
            .await;
    }
    (start.elapsed().as_secs_f64() * 1000.0, worst, finished)
}

/// `--p8-8-3-perf <dir>`: response of the Phase 8-8-3 operations on the production paths.
/// `dir` holds `small-NN.txt` documents (opened together through the Finder open queue) and
/// optionally `big.txt`. Measured: the open of all of them (total time and the largest GUI
/// stall), tab switching by keyboard (time from the key event to the first painted frame
/// of the new tab, warm-up excluded), and Save All of every document after an edit (total
/// time and the largest GUI stall). RSS is sampled outside the process by the runner.
pub(super) fn run_perf(
    state_path: PathBuf,
    fixtures: PathBuf,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    const WARMUP: usize = 5;
    const SAMPLES: usize = 60;
    cx.spawn_in(window, async move |weak, cx| {
        let mut r = Report {
            lines: Vec::new(),
            pass: true,
            state_path: state_path.clone(),
        };
        let _ = weak.update_in(cx, |s, _, _| s.language = Language::Japanese);
        let mut paths: Vec<PathBuf> = std::fs::read_dir(&fixtures)
            .map(|d| {
                d.filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|x| x == "txt"))
                    .collect()
            })
            .unwrap_or_default();
        paths.sort();
        let n = paths.len();
        // ---- Multi-open through the Finder open queue.
        let urls: Vec<String> = paths
            .iter()
            .filter_map(|p| url::Url::from_file_path(p).ok().map(|u| u.to_string()))
            .collect();
        let want = paths.clone();
        tab_ops::queue_open_urls(urls);
        let (open_ms, open_gap, opened) =
            max_gui_gap_while(&weak, cx, Duration::from_secs(120), move |s, cx| {
                let ed = s.editor.read(cx);
                !want.iter().all(|p| {
                    s.tabs.iter().any(|t| {
                        ed.app.document_path(t.view).ok().flatten().as_deref() == Some(p.as_path())
                            && s.phase7.external_watchers.contains_key(&t.view)
                    })
                })
            })
            .await;
        r.check(
            "PERF_MULTI_OPEN",
            opened && open_gap < 100.0,
            format!("documents={n} total_ms={open_ms:.0} max_gui_gap_ms={open_gap:.1} (limit 100)"),
        );
        let _ = std::fs::write(state_path.with_file_name("phase-open-done"), "1");
        pause(cx, 1500).await;

        // ---- Tab switching by keyboard: key event -> first painted frame of the new tab.
        let mut samples = Vec::new();
        let mut missed = 0usize;
        for i in 0..(WARMUP + SAMPLES) {
            let Ok((before_view, p0)) = weak.update_in(cx, |s, _, cx| {
                let ed = s.editor.read(cx);
                (ed.view, ed.paint_probe.0)
            }) else {
                break;
            };
            let t0 = std::time::Instant::now();
            key(&weak, cx, if i % 7 == 6 { "ctrl-shift-tab" } else { "ctrl-tab" }).await;
            let mut shown = None;
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                let p = weak
                    .update_in(cx, |s, _, cx| {
                        let (v, p) = {
                            let ed = s.editor.read(cx);
                            (ed.view, ed.paint_probe)
                        };
                        if p.0 <= p0 {
                            s.editor.update(cx, |_, cx| cx.notify());
                        }
                        (v, p)
                    })
                    .ok();
                if let Some((v, p)) = p
                    && v != before_view
                    && p.0 > p0
                {
                    shown = p.1;
                    break;
                }
                cx.background_executor().timer(Duration::from_millis(1)).await;
            }
            match shown {
                Some(t1) if i >= WARMUP => {
                    samples.push(t1.saturating_duration_since(t0).as_secs_f64() * 1000.0)
                }
                Some(_) => {}
                None => missed += 1,
            }
        }
        let got = samples.len();
        let (median, p95, max) = stats(samples);
        r.check(
            "PERF_TAB_SWITCH_DISPLAY",
            got >= SAMPLES * 9 / 10 && p95 < 50.0,
            format!("samples={got} missed={missed} warmup={WARMUP} median_ms={median:.2} p95_ms={p95:.2} max_ms={max:.2} (limit p95 50)"),
        );

        // ---- Save All after one edit per document.
        let _ = weak.update_in(cx, |s, _, cx| {
            let views: Vec<ViewId> = s.tabs.iter().map(|t| t.view).collect();
            for v in views {
                if s.editor.read(cx).app.document_path(v).ok().flatten().is_some() {
                    append(s, cx, v, "追記\n");
                }
            }
        });
        let _ = std::fs::write(state_path.with_file_name("phase-save-start"), "1");
        let _ = weak.update_in(cx, |s, w, cx| s.save_all(w, cx));
        let (save_ms, save_gap, saved) =
            max_gui_gap_while(&weak, cx, Duration::from_secs(300), |s, _| s.bulk_op_running).await;
        let rep = weak
            .update_in(cx, |s, _, _| s.last_save_queue_report.clone().unwrap_or_default())
            .unwrap_or_default();
        r.check(
            "PERF_SAVE_ALL",
            saved && save_gap < 100.0 && rep.saved.len() == n && rep.failed.is_empty(),
            format!(
                "documents={n} saved={} failed={} total_ms={save_ms:.0} max_gui_gap_ms={save_gap:.1} (limit 100)",
                rep.saved.len(),
                rep.failed.len()
            ),
        );
        let _ = std::fs::write(state_path.with_file_name("phase-save-done"), "1");
        pause(cx, 3000).await;

        let mut report = r.lines.join("\n");
        report.push_str(&format!(
            "\nP8_8_3_PERF_STATUS={}\n",
            if r.pass { "PASS" } else { "FAIL" }
        ));
        super::harness::finish(&weak, cx, &state_path, &report, r.pass);
    })
    .detach();
}
