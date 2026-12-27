// SPDX-License-Identifier: Apache-2.0

//! Phase 8-10-1-R1 verification (`#[cfg(feature = "gui-test")]` ONLY): results of a background
//! examination that arrive after the setting, the file or the document changed.
//!
//! The S and A scenes are deterministic: the product's own `external_begin` and
//! `external_finish` are called in a chosen order on the real `Shell`, within one turn of the GUI
//! thread, so no timing is involved. The L scenes use the product's one-second loop. Only
//! synthetic files in the fixture directory are used. Every check prints
//! `P8_10_1_R1_<id>=PASS|FAIL`; the last scene quits while a look at the disk does not answer.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gpui::{AsyncWindowContext, Context, EntityInputHandler, WeakEntity, Window, px, size};
use momiji_core::BytePos;
use momiji_storage::{DiskLook, ExternalChangeKind};

use super::Shell;
use super::a6_harness::wait_for;
use super::external_sync::test_gate;
use super::files;
use super::p8_8_7_harness::{char_key, focus_editor, pause, reset_tabs, send, view};
use super::phase7_runtime::conflict_button_bounds;
use crate::settings::Language;
use crate::{AppError, CommandArgs, CommandId, DocumentId, ViewId};

struct Report {
    lines: Vec<String>,
    pass: bool,
    state_path: PathBuf,
}

impl Report {
    fn check(&mut self, id: &str, ok: bool, detail: String) {
        self.pass &= ok;
        self.lines.push(format!(
            "P8_10_1_R1_{id}={} {detail}",
            if ok { "PASS" } else { "FAIL" }
        ));
        let partial = self.state_path.with_file_name("fixture.partial");
        let _ = std::fs::write(partial, self.lines.join("\n"));
    }

    fn measure(&mut self, id: &str, value: String) {
        self.lines.push(format!("P8_10_1_R1_MEASURE_{id}={value}"));
    }
}

type Cx<'a> = Context<'a, Shell>;

async fn open(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    path: &Path,
) -> Option<ViewId> {
    let p = path.to_path_buf();
    weak.update_in(cx, |s, w, cx| s.open_path_in_new_tab(p, None, None, w, cx))
        .ok()?;
    wait_for(weak, cx, |s, _, cx| {
        let v = view(s, cx);
        let at = s.editor.read(cx).app.document_path(v).ok().flatten()?;
        (at == path && s.phase7.external_watchers.contains_key(&v)).then_some(v)
    })
    .await
}

fn document(s: &Shell, cx: &Cx, view: ViewId) -> DocumentId {
    s.editor
        .read(cx)
        .app
        .view(view)
        .expect("an open view")
        .document
}

fn text_of(s: &Shell, cx: &Cx, view: ViewId) -> String {
    s.editor
        .read(cx)
        .app
        .snapshot(view)
        .ok()
        .and_then(|snap| snap.text(BytePos(0)..BytePos(snap.byte_len())).ok())
        .unwrap_or_default()
}

fn dirty(s: &Shell, cx: &Cx, view: ViewId) -> bool {
    s.editor
        .read(cx)
        .app
        .view_state(view)
        .is_ok_and(|state| state.dirty)
}

fn undo_depth(s: &Shell, cx: &Cx, view: ViewId) -> usize {
    s.editor
        .read(cx)
        .app
        .view_state(view)
        .map_or(0, |state| state.undo_depth)
}

fn attention(s: &Shell, cx: &Cx, view: ViewId) -> Option<ExternalChangeKind> {
    s.external.attention(document(s, cx, view)).map(|a| a.kind)
}

fn banner(s: &Shell) -> Option<(DocumentId, ExternalChangeKind)> {
    s.phase7
        .external_conflict
        .as_ref()
        .map(|b| (b.doc_id, b.kind))
}

fn command(s: &mut Shell, cx: &mut Cx, view: ViewId, id: CommandId, args: CommandArgs) {
    s.editor.update(cx, |ed, cx| {
        let _ = ed.app.dispatch(view, id, args);
        cx.notify();
    });
}

fn type_at(s: &mut Shell, cx: &mut Cx, view: ViewId, t: &str) {
    command(
        s,
        cx,
        view,
        CommandId::ReplaceSelection,
        CommandArgs::Text(t.to_owned()),
    );
}

/// A complete save (to `to`, or to the document's own file) at once, on this thread.
fn save(s: &mut Shell, cx: &mut Cx, view: ViewId, to: Option<&Path>) -> bool {
    let id = document(s, cx, view);
    s.editor.update(cx, |ed, _| {
        ed.app
            .prepare_save(id, to.map(Path::to_path_buf))
            .is_ok_and(|job| ed.app.complete_save(job.run()).is_ok())
    })
}

fn set_auto(s: &mut Shell, on: bool) {
    s.external.set_auto_reload(on);
}

fn forget(s: &mut Shell) {
    s.phase7.external_conflict = None;
    s.external.forget_for_test();
    s.external.stats = Default::default();
    set_auto(s, true);
}

/// The whole examination at once.
fn examine(s: &mut Shell, w: &mut Window, cx: &mut Cx, view: ViewId, path: &Path) {
    let id = document(s, cx, view);
    if let Some(mut begun) = s.external_test_begin(id, DiskLook::at(path), cx) {
        begun.run();
        s.external_test_finish(begun, w, cx);
    }
}

fn select_tab(s: &mut Shell, view: ViewId, w: &mut Window, cx: &mut Cx) {
    if let Some(index) = s.tabs.iter().position(|tab| tab.view == view) {
        s.activate_tab(index, w, cx);
    }
}

async fn shows(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    view: ViewId,
    expect: &str,
    ms: u64,
) -> bool {
    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(ms) {
        if weak
            .update_in(cx, |s, _, cx| text_of(s, cx, view) == expect)
            .unwrap_or(false)
        {
            return true;
        }
        pause(cx, 16).await;
    }
    false
}

/// Shift_JIS / CP932 bytes of a text of these few characters and ASCII.
fn sjis(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '日' => bytes.extend([0x93, 0xfa]),
            '本' => bytes.extend([0x96, 0x7b]),
            '語' => bytes.extend([0x8c, 0xea]),
            '①' => bytes.extend([0x87, 0x40]),
            c => bytes.push(c as u8),
        }
    }
    bytes
}

fn lines_of(line: &str, size: usize) -> String {
    line.repeat(size / line.len())
}

pub(super) fn run(state_path: PathBuf, memory: bool, window: &mut Window, cx: &mut Context<Shell>) {
    cx.spawn_in(window, async move |weak, cx| {
        let root = state_path
            .parent()
            .expect("validated fixture path")
            .join("p8101r1");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::create_dir_all(&root);
        let mut r = Report {
            lines: Vec::new(),
            pass: true,
            state_path: state_path.clone(),
        };
        let _ = weak.update_in(cx, |s, _, _| s.language = Language::Japanese);
        pause(cx, 300).await;
        if memory {
            memory_phases(&weak, cx, &root, &mut r).await;
            let report = format!("{}\nP8_10_1_R1_MEMORY=DONE\n", r.lines.join("\n"));
            super::harness::finish(&weak, cx, &state_path, &report, r.pass);
            return;
        }
        setting_scenes(&weak, cx, &root, &mut r).await;
        stale_result_scenes(&weak, cx, &root, &mut r).await;
        activation_scenes(&weak, cx, &root, &mut r).await;
        undo_scenes(&weak, cx, &root, &mut r).await;
        banner_scenes(&weak, cx, &root, &mut r).await;
        loop_scenes(&weak, cx, &root, &mut r).await;

        let mut report = r.lines.join("\n");
        report.push_str(&format!(
            "\nP8_10_1_R1_STATUS={}\n",
            if r.pass { "PASS" } else { "FAIL" }
        ));
        if !r.pass {
            test_gate::open();
            super::harness::finish(&weak, cx, &state_path, &report, false);
            return;
        }
        // ---- Q: quit while a look at the disk does not answer.
        test_gate::close();
        let _ = weak.update_in(cx, |s, w, cx| s.external_look_now(w, cx));
        let _ = wait_for(&weak, cx, |_, _, _| {
            (test_gate::waiting() > 0).then_some(())
        })
        .await;
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        report.push_str(&format!(
            "P8_10_1_R1_QUIT_WHILE_STALLED=REQUESTED\nrequest_unix_ms={at}\n"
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

// ---- S (P8101-IA-01): the setting changes while a file is being examined.
async fn setting_scenes(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    root: &Path,
    r: &mut Report,
) {
    let (a, b) = (root.join("a.txt"), root.join("b.txt"));
    let _ = std::fs::write(&a, "a0\n");
    let _ = std::fs::write(&b, "b0\n");
    let vb = open(weak, cx, &b).await.unwrap_or(ViewId(u64::MAX));
    let va = open(weak, cx, &a).await.unwrap_or(ViewId(u64::MAX));
    // Each scene starts from an unmodified document that has its file's version.
    let fresh = |s: &mut Shell, w: &mut Window, cx: &mut Cx| {
        forget(s);
        examine(s, w, cx, va, &a);
        forget(s);
    };
    let out = weak.update_in(cx, |s, w, cx| {
        let mut out = Vec::new();
        let id = document(s, cx, va);

        fresh(s, w, cx);
        let _ = std::fs::write(&a, "a1 on-off\n");
        let mut begun = s
            .external_test_begin(id, DiskLook::at(&a), cx)
            .expect("begun");
        begun.run();
        set_auto(s, false);
        s.external_test_finish(begun, w, cx);
        let late = (text_of(s, cx, va), s.external.stats.reloads);
        examine(s, w, cx, va, &a);
        let told = (
            attention(s, cx, va).is_some(),
            banner(s).is_some(),
            text_of(s, cx, va),
        );
        out.push((
            "S1_ON_BEGIN_OFF_FINISH_NOT_APPLIED",
            late == ("a0\n".into(), 0) && told == (true, true, "a0\n".into()),
            format!("after_late_result={late:?} next_look_attention_banner_text={told:?}"),
        ));

        fresh(s, w, cx);
        let before = text_of(s, cx, va);
        let _ = std::fs::write(&a, "a2 on-off-on\n");
        let mut begun = s
            .external_test_begin(id, DiskLook::at(&a), cx)
            .expect("begun");
        set_auto(s, false);
        set_auto(s, true);
        begun.run();
        s.external_test_finish(begun, w, cx);
        let late = (text_of(s, cx, va) == before, s.external.stats.reloads);
        examine(s, w, cx, va, &a);
        let next = text_of(s, cx, va);
        out.push((
            "S2_ON_BEGIN_OFF_ON_FINISH_IS_EXAMINED_AGAIN",
            late == (true, 0) && next == "a2 on-off-on\n",
            format!("old_setting_result_unapplied_reloads={late:?} next_look={next:?}"),
        ));

        fresh(s, w, cx);
        let _ = std::fs::write(&a, "a3 off-on\n");
        set_auto(s, false);
        let mut begun = s
            .external_test_begin(id, DiskLook::at(&a), cx)
            .expect("begun");
        begun.run();
        set_auto(s, true);
        s.external_test_finish(begun, w, cx);
        let late = attention(s, cx, va);
        examine(s, w, cx, va, &a);
        let next = (text_of(s, cx, va), attention(s, cx, va), banner(s));
        out.push((
            "S3_OFF_BEGIN_ON_FINISH_IS_FOLLOWED",
            late.is_none() && next == ("a3 off-on\n".into(), None, None),
            format!("old_setting_attention={late:?} next_look={next:?}"),
        ));

        fresh(s, w, cx);
        let _ = std::fs::write(&a, "a4 tab\n");
        let mut begun = s
            .external_test_begin(id, DiskLook::at(&a), cx)
            .expect("begun");
        begun.run();
        select_tab(s, vb, w, cx);
        set_auto(s, false);
        s.external_test_finish(begun, w, cx);
        let late = (text_of(s, cx, va), banner(s).is_none(), view(s, cx) == vb);
        examine(s, w, cx, va, &a);
        let elsewhere = banner(s).is_none();
        select_tab(s, va, w, cx);
        let shown = banner(s).map(|(doc, _)| doc == id);
        out.push((
            "S4_SETTING_AND_TAB_SWITCH",
            late == ("a3 off-on\n".into(), true, true) && elsewhere && shown == Some(true),
            format!("late={late:?} no_banner_elsewhere={elsewhere} banner_on_its_tab={shown:?}"),
        ));

        fresh(s, w, cx);
        let _ = std::fs::write(&a, "a5 ime\n");
        let mut begun = s
            .external_test_begin(id, DiskLook::at(&a), cx)
            .expect("begun");
        begun.run();
        set_auto(s, false);
        s.editor.update(cx, |ed, cx| {
            ed.replace_and_mark_text_in_range(None, "にほん", None, w, cx);
        });
        s.external_test_finish(begun, w, cx);
        let during = (s.editor.read(cx).composing(), banner(s).is_none());
        s.editor
            .update(cx, |ed, cx| ed.replace_text_in_range(None, "日本", w, cx));
        examine(s, w, cx, va, &a);
        let after = (text_of(s, cx, va), attention(s, cx, va).is_some());
        out.push((
            "S5_SETTING_AND_COMPOSITION",
            during == (true, true)
                && after.1
                && after.0.contains("日本")
                && after.0.contains("a4 tab"),
            format!("composing_no_banner={during:?} text_attention={after:?}"),
        ));
        command(s, cx, va, CommandId::Undo, CommandArgs::None);
        (out, text_of(s, cx, va))
    });
    let Ok((out, left)) = out else {
        r.check("S_SCENES_RAN", false, "the window went away".into());
        return;
    };
    for (id, ok, detail) in out {
        r.check(id, ok, detail);
    }
    r.measure("S_TEXT_AFTER_UNDO", format!("{left:?}"));
    reset_tabs(weak, cx).await;

    let _ = std::fs::write(&a, "a0\n");
    let va = open(weak, cx, &a).await.unwrap_or(ViewId(u64::MAX));
    let s6 = weak.update_in(cx, |s, w, cx| {
        forget(s);
        let id = document(s, cx, va);
        let _ = std::fs::write(&a, "a6 theirs\n");
        let mut begun = s
            .external_test_begin(id, DiskLook::at(&a), cx)
            .expect("begun");
        begun.run();
        set_auto(s, false);
        type_at(s, cx, va, "mine ");
        let pending = s
            .editor
            .update(cx, |ed, _| ed.app.prepare_save(id, None).expect("a save"));
        s.external_test_finish(begun, w, cx);
        let during = (text_of(s, cx, va), attention(s, cx, va));
        let refused = s
            .editor
            .update(cx, |ed, _| ed.app.complete_save(pending.run()).is_err());
        examine(s, w, cx, va, &a);
        (
            during,
            refused,
            text_of(s, cx, va),
            attention(s, cx, va).is_some(),
        )
    });
    let s6 = s6.ok();
    r.check(
        "S6_SETTING_AND_SAVE",
        s6.as_ref()
            .is_some_and(|x| x.0 == ("mine a0\n".into(), None) && x.1 && x.2 == "mine a0\n" && x.3)
            && std::fs::read(&a).is_ok_and(|b| b == b"a6 theirs\n"),
        format!("during_refused_text_attention={s6:?}"),
    );
    reset_tabs(weak, cx).await;
}

// ---- A (P8101-IA-02): a result that belongs to an earlier version of the document's file.
async fn stale_result_scenes(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    root: &Path,
    r: &mut Report,
) {
    let dir = root.join("stale");
    let _ = std::fs::create_dir_all(&dir);

    // A1: judged deleted, then saved under another name.
    let (p, q) = (dir.join("a1.txt"), dir.join("a1-new.txt"));
    let _ = std::fs::write(&p, "one\n");
    let v = open(weak, cx, &p).await.unwrap_or(ViewId(u64::MAX));
    let x = weak.update_in(cx, |s, w, cx| {
        forget(s);
        let id = document(s, cx, v);
        let _ = std::fs::remove_file(&p);
        let mut begun = s
            .external_test_begin(id, DiskLook::at(&p), cx)
            .expect("begun");
        begun.run();
        let saved = save(s, cx, v, Some(&q));
        // The saved revision's draft is settled: a wrong judgement would have it written again.
        let revision = s.editor.read(cx).app.view_state(v).map(|x| x.revision);
        s.phase7
            .last_autosaved_revisions
            .insert(id, revision.expect("revision"));
        s.external_test_finish(begun, w, cx);
        let kept = s.phase7.last_autosaved_revisions.contains_key(&id);
        (
            saved,
            dirty(s, cx, v),
            attention(s, cx, v),
            banner(s).is_some(),
            kept,
            text_of(s, cx, v),
        )
    });
    let x = x.ok();
    r.check(
        "A1_DELETED_THEN_SAVED_ELSEWHERE",
        x.as_ref()
            .is_some_and(|x| *x == (true, false, None, false, true, "one\n".into()))
            && !p.exists()
            && std::fs::read(&q).is_ok_and(|b| b == b"one\n"),
        format!(
            "saved_dirty_attention_banner_draft_text={x:?} old_recreated={}",
            p.exists()
        ),
    );
    reset_tabs(weak, cx).await;

    // A2: judged deleted, then back and saved normally.
    let p = dir.join("a2.txt");
    let _ = std::fs::write(&p, "one\n");
    let v = open(weak, cx, &p).await.unwrap_or(ViewId(u64::MAX));
    let x = weak.update_in(cx, |s, w, cx| {
        forget(s);
        let id = document(s, cx, v);
        let away = dir.join("a2.away");
        let _ = std::fs::rename(&p, &away);
        let mut begun = s
            .external_test_begin(id, DiskLook::at(&p), cx)
            .expect("begun");
        begun.run();
        let _ = std::fs::rename(&away, &p);
        // A rename changes the file's own times: the document takes the same content first.
        examine(s, w, cx, v, &p);
        type_at(s, cx, v, "two ");
        let saved = save(s, cx, v, None);
        s.external_test_finish(begun, w, cx);
        (
            saved,
            dirty(s, cx, v),
            attention(s, cx, v),
            banner(s).is_some(),
        )
    });
    let x = x.ok();
    r.check(
        "A2_DELETED_THEN_SAVED_NORMALLY",
        x == Some((true, false, None, false)) && std::fs::read(&p).is_ok_and(|b| b == b"two one\n"),
        format!("saved_dirty_attention_banner={x:?}"),
    );
    reset_tabs(weak, cx).await;

    // A3: the file comes back while it is being judged, before and after the judgement itself.
    let p = dir.join("a3.txt");
    let _ = std::fs::write(&p, "one\n");
    let v = open(weak, cx, &p).await.unwrap_or(ViewId(u64::MAX));
    let x = weak.update_in(cx, |s, w, cx| {
        forget(s);
        let id = document(s, cx, v);
        let _ = std::fs::remove_file(&p);
        let mut begun = s
            .external_test_begin(id, DiskLook::at(&p), cx)
            .expect("begun");
        let _ = std::fs::write(&p, "two\n");
        begun.run();
        s.external_test_finish(begun, w, cx);
        let first = (dirty(s, cx, v), attention(s, cx, v));
        examine(s, w, cx, v, &p);
        let followed = text_of(s, cx, v);
        // Gone, judged, and back: the next look brings everything to rest, nothing is lost.
        let _ = std::fs::remove_file(&p);
        let mut begun = s
            .external_test_begin(id, DiskLook::at(&p), cx)
            .expect("begun");
        begun.run();
        let _ = std::fs::write(&p, "three\n");
        s.external_test_finish(begun, w, cx);
        examine(s, w, cx, v, &p);
        (
            first,
            followed,
            text_of(s, cx, v),
            dirty(s, cx, v),
            attention(s, cx, v),
            banner(s).is_some(),
        )
    });
    let x = x.ok();
    r.check(
        "A3_RECREATED_WHILE_JUDGED",
        x.as_ref().is_some_and(|x| {
            *x == (
                (false, None),
                "two\n".into(),
                "three\n".into(),
                false,
                None,
                false,
            )
        }),
        format!("unstable_followed_then_dirty_attention_banner={x:?}"),
    );
    reset_tabs(weak, cx).await;

    // A4: a conflict judged for the old file; the edits are saved elsewhere meanwhile.
    let (p, q) = (dir.join("a4.txt"), dir.join("a4-new.txt"));
    let _ = std::fs::write(&p, "one\n");
    let v = open(weak, cx, &p).await.unwrap_or(ViewId(u64::MAX));
    let x = weak.update_in(cx, |s, w, cx| {
        forget(s);
        let id = document(s, cx, v);
        type_at(s, cx, v, "mine ");
        let _ = std::fs::write(&p, "theirs\n");
        let mut begun = s
            .external_test_begin(id, DiskLook::at(&p), cx)
            .expect("begun");
        begun.run();
        let saved = save(s, cx, v, Some(&q));
        s.external_test_finish(begun, w, cx);
        (
            saved,
            dirty(s, cx, v),
            attention(s, cx, v),
            banner(s).is_some(),
        )
    });
    let x = x.ok();
    r.check(
        "A4_CONFLICT_THEN_SAVED_ELSEWHERE",
        x == Some((true, false, None, false))
            && std::fs::read(&p).is_ok_and(|b| b == b"theirs\n")
            && std::fs::read(&q).is_ok_and(|b| b == b"mine one\n"),
        format!("saved_dirty_attention_banner={x:?}"),
    );
    reset_tabs(weak, cx).await;

    // A5: replaced by a rename while it is being judged.
    let p = dir.join("a5.txt");
    let _ = std::fs::write(&p, "one\n");
    let v = open(weak, cx, &p).await.unwrap_or(ViewId(u64::MAX));
    let x = weak.update_in(cx, |s, w, cx| {
        forget(s);
        let id = document(s, cx, v);
        let _ = std::fs::write(&p, "two\n");
        let mut begun = s
            .external_test_begin(id, DiskLook::at(&p), cx)
            .expect("begun");
        let _ = std::fs::write(dir.join("a5.tmp"), "renamed over\n");
        let _ = std::fs::rename(dir.join("a5.tmp"), &p);
        begun.run();
        s.external_test_finish(begun, w, cx);
        let first = text_of(s, cx, v);
        examine(s, w, cx, v, &p);
        (
            first,
            text_of(s, cx, v),
            dirty(s, cx, v),
            attention(s, cx, v),
        )
    });
    let x = x.ok();
    r.check(
        "A5_REPLACED_WHILE_JUDGED",
        x.as_ref()
            .is_some_and(|x| *x == ("one\n".into(), "renamed over\n".into(), false, None)),
        format!("first_then_dirty_attention={x:?}"),
    );
    reset_tabs(weak, cx).await;

    // A6: judged, the tab is closed, and the same path is opened again.
    let p = dir.join("a6.txt");
    let _ = std::fs::write(&p, "one\n");
    let v = open(weak, cx, &p).await.unwrap_or(ViewId(u64::MAX));
    let begun = weak
        .update_in(cx, |s, _, cx| {
            forget(s);
            let id = document(s, cx, v);
            type_at(s, cx, v, "mine ");
            let _ = std::fs::write(&p, "two\n");
            let mut begun = s
                .external_test_begin(id, DiskLook::at(&p), cx)
                .expect("begun");
            begun.run();
            let _ = std::fs::remove_file(&p);
            let mut gone = s
                .external_test_begin(id, DiskLook::at(&p), cx)
                .expect("begun");
            gone.run();
            (begun, gone)
        })
        .ok();
    reset_tabs(weak, cx).await;
    let _ = std::fs::write(&p, "two\n");
    let closed = begun.and_then(|(begun, gone)| {
        weak.update_in(cx, |s, w, cx| {
            s.external_test_finish(begun, w, cx);
            (gone, s.external_status().is_none(), banner(s).is_none())
        })
        .ok()
    });
    let v = open(weak, cx, &p).await.unwrap_or(ViewId(u64::MAX));
    let x = closed.and_then(|(gone, status, none)| {
        weak.update_in(cx, |s, w, cx| {
            s.external_test_finish(gone, w, cx);
            (
                status,
                none,
                dirty(s, cx, v),
                attention(s, cx, v),
                banner(s).is_some(),
                text_of(s, cx, v),
            )
        })
        .ok()
    });
    r.check(
        "A6_CLOSED_AND_REOPENED",
        x.as_ref()
            .is_some_and(|x| *x == (true, true, false, None, false, "two\n".into())),
        format!("closed_status_banner_reopened_dirty_attention_banner_text={x:?}"),
    );
    reset_tabs(weak, cx).await;

    // A7: "same content" found for the version before a save.
    let p = dir.join("a7.txt");
    let _ = std::fs::write(&p, "one\n");
    let v = open(weak, cx, &p).await.unwrap_or(ViewId(u64::MAX));
    let x = weak.update_in(cx, |s, w, cx| {
        forget(s);
        let id = document(s, cx, v);
        let _ = std::fs::write(&p, "one\n");
        let mut begun = s
            .external_test_begin(id, DiskLook::at(&p), cx)
            .expect("begun");
        begun.run();
        examine(s, w, cx, v, &p);
        type_at(s, cx, v, "two ");
        let saved = save(s, cx, v, None);
        s.external_test_finish(begun, w, cx);
        type_at(s, cx, v, "three ");
        // Only with the saved version as its base does the next save go through.
        let again = save(s, cx, v, None);
        (saved, again, attention(s, cx, v))
    });
    let x = x.ok();
    r.check(
        "A7_OLD_SAME_CONTENT_AFTER_A_SAVE",
        x == Some((true, true, None)),
        format!("saved_saved_again_attention={x:?}"),
    );
    reset_tabs(weak, cx).await;

    // A8: a reload prepared before a save; A9: a conflict judged before the user resolved it.
    let p = dir.join("a8.txt");
    let _ = std::fs::write(&p, "one\n");
    let v = open(weak, cx, &p).await.unwrap_or(ViewId(u64::MAX));
    let x = weak.update_in(cx, |s, w, cx| {
        forget(s);
        let id = document(s, cx, v);
        let _ = std::fs::write(&p, "two\n");
        let mut begun = s
            .external_test_begin(id, DiskLook::at(&p), cx)
            .expect("begun");
        begun.run();
        examine(s, w, cx, v, &p);
        type_at(s, cx, v, "mine ");
        let saved = save(s, cx, v, None);
        s.external_test_finish(begun, w, cx);
        let a8 = (
            saved,
            text_of(s, cx, v),
            dirty(s, cx, v),
            attention(s, cx, v),
        );

        type_at(s, cx, v, "more ");
        let _ = std::fs::write(&p, "three\n");
        let mut begun = s
            .external_test_begin(id, DiskLook::at(&p), cx)
            .expect("begun");
        begun.run();
        // The user approved the overwrite of exactly this version.
        let fp = momiji_storage::FileFingerprint::capture(
            &p,
            momiji_storage::DEFAULT_HASH_THRESHOLD_BYTES,
        )
        .expect("a fingerprint");
        let revision = s
            .editor
            .read(cx)
            .app
            .view_state(v)
            .expect("a view")
            .revision;
        let saved = s.editor.update(cx, |ed, _| {
            ed.app
                .prepare_approved_conflict_overwrite(v, id, revision, fp)
                .is_ok_and(|job| ed.app.complete_save(job.run()).is_ok())
        });
        s.external_test_finish(begun, w, cx);
        (
            a8,
            (
                saved,
                dirty(s, cx, v),
                attention(s, cx, v),
                banner(s).is_some(),
            ),
        )
    });
    let x = x.ok();
    r.check(
        "A8_OLD_RELOAD_AFTER_A_SAVE",
        x.as_ref()
            .is_some_and(|x| x.0 == (true, "mine two\n".into(), false, None)),
        format!("saved_text_dirty_attention={:?}", x.as_ref().map(|x| &x.0)),
    );
    r.check(
        "A9_OLD_CONFLICT_AFTER_THE_APPROVED_SAVE",
        x.as_ref()
            .is_some_and(|x| x.1 == (true, false, None, false)),
        format!(
            "saved_dirty_attention_banner={:?}",
            x.as_ref().map(|x| &x.1)
        ),
    );
    reset_tabs(weak, cx).await;

    // A10: a decided conflict of the old file must not be shown for the new one.
    let (p, q) = (dir.join("a10.txt"), dir.join("a10-new.txt"));
    let _ = std::fs::write(&p, "one\n");
    let other = dir.join("other.txt");
    let _ = std::fs::write(&other, "other\n");
    let vo = open(weak, cx, &other).await.unwrap_or(ViewId(u64::MAX));
    let v = open(weak, cx, &p).await.unwrap_or(ViewId(u64::MAX));
    let x = weak.update_in(cx, |s, w, cx| {
        forget(s);
        type_at(s, cx, v, "mine ");
        let _ = std::fs::write(&p, "theirs\n");
        examine(s, w, cx, v, &p);
        let real = banner(s).is_some();
        let saved = save(s, cx, v, Some(&q));
        // As the save's completion does.
        s.phase7.external_conflict = None;
        select_tab(s, vo, w, cx);
        select_tab(s, v, w, cx);
        (real, saved, banner(s).is_some(), attention(s, cx, v))
    });
    let x = x.ok();
    r.check(
        "A10_OLD_BANNER_NOT_SHOWN_AFTER_SAVE_AS",
        x == Some((true, true, false, None)),
        format!("banner_before_saved_banner_attention={x:?}"),
    );
    reset_tabs(weak, cx).await;

    // A11: a conflict stays valid while the user goes on editing the same version.
    let p = dir.join("a11.txt");
    let _ = std::fs::write(&p, "one\n");
    let v = open(weak, cx, &p).await.unwrap_or(ViewId(u64::MAX));
    let x = weak.update_in(cx, |s, w, cx| {
        forget(s);
        let id = document(s, cx, v);
        type_at(s, cx, v, "mine ");
        let _ = std::fs::write(&p, "theirs\n");
        let mut begun = s
            .external_test_begin(id, DiskLook::at(&p), cx)
            .expect("begun");
        begun.run();
        type_at(s, cx, v, "more ");
        s.external_test_finish(begun, w, cx);
        (
            attention(s, cx, v).is_some(),
            banner(s).is_some(),
            text_of(s, cx, v),
        )
    });
    let x = x.ok();
    r.check(
        "A11_CONFLICT_STAYS_VALID_WHILE_TYPING",
        x.as_ref()
            .is_some_and(|x| *x == (true, true, "mine more one\n".into())),
        format!("attention_banner_text={x:?}"),
    );
    reset_tabs(weak, cx).await;
}

/// What only the check on activation says (in Japanese) about changed content. Its two parts
/// run side by side and the later one's words stay: the watcher's, or the file comparison's.
fn activation_notices() -> [String; 2] {
    let changed = AppError::Save(momiji_storage::SaveError::Conflict(
        momiji_storage::Conflict::FileChanged,
    ));
    [
        "双方の内容を保全しています".into(),
        files::describe_error(&changed, crate::settings::Language::Japanese).to_string(),
    ]
}

/// The check on activation (setting off) gets its answer after `then` ran.
async fn activation_check(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    then: impl FnOnce(&mut Shell, &mut Cx) -> bool,
) -> Option<((bool, bool), String)> {
    test_gate::close();
    let _ = weak.update_in(cx, |s, w, cx| {
        forget(s);
        set_auto(s, false);
        s.notice = None;
        s.check_external(w, cx);
    });
    let asked = wait_for(weak, cx, |_, _, _| (test_gate::waiting() > 1).then_some(())).await;
    let done = weak.update_in(cx, |s, _, cx| then(s, cx)).unwrap_or(false);
    test_gate::open();
    pause(cx, 600).await;
    // (The notice is this check's own: the periodic look shows the same banner without it.)
    let shown = weak
        .update_in(cx, |s, _, _| {
            let told = s
                .notice
                .as_ref()
                .is_some_and(|n| activation_notices().iter().any(|a| n.contains(a.as_str())));
            let notice = s.notice.as_ref().map(ToString::to_string);
            ((banner(s).is_some(), told), notice.unwrap_or_default())
        })
        .ok()?;
    (asked.is_some() && done).then_some(shown)
}

// ---- V (P8101-IA-02): the older check on activation, which runs with the setting off.
async fn activation_scenes(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    root: &Path,
    r: &mut Report,
) {
    let dir = root.join("activation");
    let _ = std::fs::create_dir_all(&dir);
    // V1: a change is reported. V2: saved elsewhere while it runs. V3: it runs with the watcher
    // of the file before the Save As. V4: with the watcher's version before an ordinary save.
    let (mut seen, mut first_notice) = (Vec::new(), String::new());
    for n in 1..=4 {
        let (p, q) = (
            dir.join(format!("{n}.txt")),
            dir.join(format!("{n}-new.txt")),
        );
        let _ = std::fs::write(&p, "one\n");
        let v = open(weak, cx, &p).await.unwrap_or(ViewId(u64::MAX));
        let _ = weak.update_in(cx, |s, _, cx| type_at(s, cx, v, "mine "));
        // (Only the checks started below are wanted.)
        pause(cx, 300).await;
        if n == 3 {
            let _ = weak.update_in(cx, |s, _, cx| save(s, cx, v, Some(&q)));
        }
        if n == 4 {
            let _ = weak.update_in(cx, |s, _, cx| save(s, cx, v, None));
        } else {
            let _ = std::fs::write(&p, "theirs\n");
        }
        let shown = activation_check(weak, cx, |s, cx| n != 2 || save(s, cx, v, Some(&q))).await;
        if n == 1 {
            first_notice = shown.as_ref().map(|x| x.1.clone()).unwrap_or_default();
        }
        seen.push(shown.map(|x| x.0));
        reset_tabs(weak, cx).await;
    }
    r.check(
        "V1_ACTIVATION_CHECK_REPORTS_ONLY_THE_DOCUMENTS_OWN_FILE",
        seen == [
            Some((true, true)),
            Some((false, false)),
            Some((false, false)),
            Some((false, false)),
        ],
        format!(
            "changed_savedas_oldwatcher_saved(banner,notice)={seen:?} first_notice={first_notice:?}"
        ),
    );
    let _ = weak.update_in(cx, |s, _, _| forget(s));
}

// ---- U (P8101-IA-03): whatever is brought in by itself can be undone; the rest is reported.
async fn undo_scenes(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    root: &Path,
    r: &mut Report,
) {
    const MIB: usize = 1 << 20;
    const ASCII: &str = "0123456789 the quick brown fox jumps over the lazy dog\n";
    const JP: &str = "0123456789 日本語の本文です。外部の変更を確かめる行。\n";
    #[derive(Clone, Copy, PartialEq)]
    enum Before {
        Opened,
        Undo,
        Redo,
        Gone,
    }
    type Case = (&'static str, Vec<u8>, Vec<u8>, Before);
    let tail = |text: String, line: &str| -> (Vec<u8>, Vec<u8>) {
        let new = format!("{text}{line}");
        (text.into_bytes(), new.into_bytes())
    };
    let mut cases: Vec<Box<dyn Fn() -> Case>> = Vec::new();
    let mut add = |f: Box<dyn Fn() -> Case>| cases.push(f);
    // (What is expected to be brought in; the rest must only be reported.)
    const REPORTED: [&str; 6] = [
        "utf8_100kib_with_redo",
        "utf8_24mib_every_line",
        "bom_added",
        "bom_removed",
        "encoding_changed",
        "encoding_undecided",
    ];
    for (name, size, before) in [
        ("utf8_100kib", 100 * 1024, Before::Opened),
        ("utf8_8mib_below", 8 * MIB - 4096, Before::Opened),
        ("utf8_8mib_above", 8 * MIB + 4096, Before::Opened),
        ("utf8_8mib_above_with_undo", 8 * MIB + 4096, Before::Undo),
        ("utf8_24mib", 24 * MIB, Before::Opened),
        ("utf8_32mib", 32 * MIB - 4096, Before::Opened),
        ("utf8_100kib_with_undo", 100 * 1024, Before::Undo),
        ("utf8_100kib_with_redo", 100 * 1024, Before::Redo),
        ("utf8_100kib_recreated", 100 * 1024, Before::Gone),
        ("utf8_9mib_recreated", 9 * MIB, Before::Gone),
    ] {
        add(Box::new(move || {
            let (old, new) = tail(lines_of(ASCII, size), "added line\n");
            (name, old, new, before)
        }));
    }
    add(Box::new(move || {
        let (old, new) = tail(lines_of(JP, 32 * MIB - 4096), "追加の行\n");
        ("utf8_japanese_32mib", old, new, Before::Opened)
    }));
    add(Box::new(move || {
        let old = lines_of(ASCII, 8 * MIB);
        let new = old.replace("quick", "QUICK");
        (
            "utf8_8mib_every_line",
            old.into_bytes(),
            new.into_bytes(),
            Before::Opened,
        )
    }));
    add(Box::new(move || {
        let old = lines_of(ASCII, 24 * MIB);
        let new = old.replace("quick", "QUICK");
        (
            "utf8_24mib_every_line",
            old.into_bytes(),
            new.into_bytes(),
            Before::Opened,
        )
    }));
    add(Box::new(move || {
        let old = "日本語 abc\r\n".repeat(400);
        let new = format!("{old}日本\r\n");
        ("shift_jis", sjis(&old), sjis(&new), Before::Opened)
    }));
    add(Box::new(move || {
        let old = "日本語 ① abc\r\n".repeat(400);
        let new = format!("{old}① 日本\r\n");
        ("cp932", sjis(&old), sjis(&new), Before::Opened)
    }));
    add(Box::new(move || {
        let old = "日本語 ① abc\r\n".repeat(9 * MIB / 16);
        let new = format!("{old}① 日本\r\n");
        ("cp932_9mib", sjis(&old), sjis(&new), Before::Opened)
    }));
    add(Box::new(|| {
        let old = "日本語の本文\n".repeat(50);
        (
            "bom_added",
            old.clone().into(),
            format!("\u{feff}{old}").into(),
            Before::Opened,
        )
    }));
    add(Box::new(|| {
        let old = "日本語の本文\n".repeat(50);
        (
            "bom_removed",
            format!("\u{feff}{old}").into(),
            old.into(),
            Before::Opened,
        )
    }));
    add(Box::new(|| {
        let old = "日本語の本文\n".repeat(50);
        (
            "line_ends_changed",
            old.clone().into(),
            old.replace('\n', "\r\n").into(),
            Before::Opened,
        )
    }));
    add(Box::new(|| {
        let old = "日本語\n".repeat(50);
        (
            "encoding_changed",
            old.clone().into(),
            sjis(&old),
            Before::Opened,
        )
    }));
    add(Box::new(|| {
        (
            "encoding_undecided",
            "作業中\n".into(),
            "作業中作業中\n".into(),
            Before::Opened,
        )
    }));

    let (mut wrong, mut worst) = (Vec::new(), 0.0f64);
    let path = root.join("undo.txt");
    for case in &cases {
        let (name, old, new, before) = case();
        let _ = std::fs::write(&path, &old);
        let v = open(weak, cx, &path).await.unwrap_or(ViewId(u64::MAX));
        let row = weak.update_in(cx, |s, w, cx| {
            forget(s);
            let id = document(s, cx, v);
            if name.starts_with("shift_jis") || name.starts_with("cp932") {
                // The user names the encoding, as a document that reads uncertainly asks for.
                let encoding = if name.starts_with("cp932") {
                    momiji_storage::Encoding::Cp932
                } else {
                    momiji_storage::Encoding::ShiftJis
                };
                let _ = s.editor.update(cx, |ed, _| {
                    let revision = ed.app.view_state(v)?.revision;
                    let read = crate::OpenDocument::load(&path, Some(encoding))?;
                    ed.app.reload_opened(v, revision, read)
                });
            }
            match before {
                Before::Opened => {}
                Before::Undo | Before::Redo => {
                    type_at(s, cx, v, "x");
                    if before == Before::Redo {
                        command(s, cx, v, CommandId::Undo, CommandArgs::None);
                    } else {
                        let _ = save(s, cx, v, None);
                    }
                }
                Before::Gone => {
                    let _ = std::fs::remove_file(&path);
                    examine(s, w, cx, v, &path);
                }
            }
            let (text0, depth0) = (text_of(s, cx, v), undo_depth(s, cx, v));
            let redo0 = s.editor.read(cx).app.view_state(v).map_or(0, |x| x.redo_depth);
            let new = if before == Before::Undo {
                [b"x".as_slice(), &new].concat()
            } else {
                new
            };
            let _ = std::fs::write(&path, &new);
            s.notice = None;
            let mut begun = s.external_test_begin(id, DiskLook::at(&path), cx).expect("begun");
            begun.run();
            let started = Instant::now();
            s.external_test_finish(begun, w, cx);
            let commit = started.elapsed().as_secs_f64() * 1e3;
            let applied = s.external.stats.reloads > 0;
            let told = attention(s, cx, v).is_some() && banner(s).is_some();
            let says_undo = s.notice.as_ref().is_some_and(|n| n.contains("取り消し"));
            let encoding = s.editor.read(cx).app.file_info(v).map(|i| format!("{:?}", i.encoding));
            let (mut undone, mut redone) = (false, false);
            if applied {
                let text1 = text_of(s, cx, v);
                let depth1 = undo_depth(s, cx, v);
                command(s, cx, v, CommandId::Undo, CommandArgs::None);
                undone = depth1 == depth0 + 1 && text_of(s, cx, v) == text0;
                command(s, cx, v, CommandId::Redo, CommandArgs::None);
                redone = text_of(s, cx, v) == text1 && !dirty(s, cx, v);
            }
            let kept = applied
                || (text_of(s, cx, v) == text0
                    && s.editor.read(cx).app.view_state(v).map_or(0, |x| x.redo_depth) == redo0);
            let ok = kept
                && applied != REPORTED.contains(&name)
                && if applied {
                    undone && redone && !told && says_undo
                } else {
                    told && !says_undo
                };
            (ok, commit, format!("{name} encoding={} applied={applied} undo_restores={undone} redo={redone} says_undo={says_undo} told={told} text_and_redo_kept={kept} commit_ms={commit:.2}", encoding.unwrap_or_default()))
        });
        match row {
            Ok((ok, commit, row)) => {
                worst = worst.max(commit);
                if !ok {
                    wrong.push(name);
                }
                r.measure("U", row);
            }
            Err(_) => wrong.push(name),
        }
        reset_tabs(weak, cx).await;
    }
    r.check(
        "U1_APPLIED_ONLY_IF_UNDO_RESTORES",
        wrong.is_empty(),
        format!("cases={} wrong={wrong:?}", cases.len()),
    );
    r.check(
        "U2_APPLYING_IS_SHORT",
        worst <= 100.0,
        format!("max_ms={worst:.1}<=100"),
    );

    // A document that waits for its encoding is never edited; the user can still take the file.
    let _ = std::fs::write(&path, "作業中\n");
    let v = open(weak, cx, &path).await.unwrap_or(ViewId(u64::MAX));
    let _ = weak.update_in(cx, |s, w, cx| {
        forget(s);
        let _ = std::fs::write(&path, "作業中作業中\n");
        examine(s, w, cx, v, &path);
        if let Some(id) = s.phase7.external_conflict.as_ref().map(|b| b.conflict_id) {
            s.conflict_action_discard_and_reload(id, w, cx);
        }
    });
    pause(cx, 1_500).await;
    let u3 = weak
        .update_in(cx, |s, _, cx| {
            (text_of(s, cx, v), s.notice.as_ref().map(|n| n.to_string()))
        })
        .unwrap_or_default();
    r.check(
        "U3_UNDECIDED_IS_TAKEN_ON_THE_USERS_WORD",
        u3.0 == "作業中作業中\n",
        format!("text_notice={u3:?}"),
    );
    reset_tabs(weak, cx).await;
}

// ---- B (P8101-IA-07): the banner's buttons stay where they are whatever the text says.
async fn banner_scenes(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    root: &Path,
    r: &mut Report,
) {
    let (p, long) = (
        root.join("n.txt"),
        root.join("a file name that is a good deal longer than the others 長い名前の文書.txt"),
    );
    let _ = std::fs::write(&p, "one\n");
    let _ = std::fs::write(&long, "one\n");
    let v = open(weak, cx, &p).await.unwrap_or(ViewId(u64::MAX));
    let vl = open(weak, cx, &long).await.unwrap_or(ViewId(u64::MAX));
    let original = cx.update(|w, _| w.window_bounds().get_bounds().size).ok();
    let mut moved = Vec::new();
    for language in [Language::Japanese, Language::English] {
        for width in [470.0, 640.0, 1000.0] {
            let _ = cx.update(|w, _| w.resize(size(px(width), px(600.))));
            let mut first: Option<Vec<_>> = None;
            for (v, path, edit, kind) in [
                (v, &p, false, ExternalChangeKind::ContentModified),
                (v, &p, true, ExternalChangeKind::ContentModified),
                (v, &p, true, ExternalChangeKind::ContentModifiedSameSize),
                (
                    v,
                    &p,
                    false,
                    ExternalChangeKind::PermissionsOrAttributesChanged,
                ),
                (v, &p, true, ExternalChangeKind::SymlinkOrUnsafeChanged),
                (v, &p, true, ExternalChangeKind::Deleted),
                (vl, &long, true, ExternalChangeKind::ReplacedAtomically),
            ] {
                let _ = weak.update_in(cx, |s, w, cx| {
                    s.language = language;
                    select_tab(s, v, w, cx);
                    while undo_depth(s, cx, v) > 0 {
                        command(s, cx, v, CommandId::Undo, CommandArgs::None);
                    }
                    if edit {
                        type_at(s, cx, v, "x");
                    }
                    conflict_button_bounds().lock().expect("bounds").clear();
                    s.record_external_conflict_banner(v, path.clone(), kind, None, None, cx);
                    cx.notify();
                });
                pause(cx, 120).await;
                let now: Vec<_> = conflict_button_bounds()
                    .lock()
                    .expect("bounds")
                    .iter()
                    .map(|(i, b)| {
                        let f = f32::from;
                        (
                            *i,
                            f(b.origin.x),
                            f(b.origin.y),
                            f(b.size.width),
                            f(b.size.height),
                        )
                    })
                    .collect();
                let inside = now.iter().all(|b| b.1 >= 0.0 && b.1 + b.3 <= width);
                if now.len() != 6 || !inside {
                    moved.push(format!(
                        "{language:?}/{width}/{kind:?}: buttons={} inside={inside}",
                        now.len()
                    ));
                }
                let reference = first.get_or_insert_with(|| now.clone());
                if *reference != now {
                    let by = reference
                        .iter()
                        .zip(&now)
                        .map(|(a, b)| (a.1 - b.1).abs().max((a.2 - b.2).abs()))
                        .fold(0.0f32, f32::max);
                    moved.push(format!(
                        "{language:?}/{width}/{kind:?}/unsaved={edit}: {by:.0}px"
                    ));
                }
            }
        }
    }
    r.check(
        "B1_BUTTONS_DO_NOT_MOVE",
        moved.is_empty(),
        format!("moved={moved:?}"),
    );
    let _ = weak.update_in(cx, |s, w, _| {
        s.language = Language::Japanese;
        forget(s);
        if let Some(size) = original {
            w.resize(size);
        }
    });
    reset_tabs(weak, cx).await;
}

// ---- L: with the product's loop: switching off for real, and a disk that does not answer.
async fn loop_scenes(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    root: &Path,
    r: &mut Report,
) {
    let (a, b) = (root.join("la.txt"), root.join("lb.txt"));
    let _ = std::fs::write(&a, "a0\n");
    let _ = std::fs::write(&b, "b0\n");
    let _ = weak.update_in(cx, |s, w, cx| {
        forget(s);
        s.start_external_sync(w, cx);
    });
    let vb = open(weak, cx, &b).await.unwrap_or(ViewId(u64::MAX));
    let va = open(weak, cx, &a).await.unwrap_or(ViewId(u64::MAX));

    // L1: deleted, back, deleted again.
    let _ = std::fs::remove_file(&b);
    pause(cx, 900).await;
    let _ = std::fs::write(&b, "b1\n");
    let back = shows(weak, cx, vb, "b1\n", 8_000).await;
    let quiet = weak
        .update_in(cx, |s, _, cx| (attention(s, cx, vb), dirty(s, cx, vb)))
        .ok();
    let _ = std::fs::remove_file(&b);
    let gone = wait_for(weak, cx, |s, _, cx| attention(s, cx, vb)).await;
    let marked = weak
        .update_in(cx, |s, _, cx| (dirty(s, cx, vb), text_of(s, cx, vb)))
        .ok();
    let _ = std::fs::write(&b, "b1\n");
    let rest = wait_for(weak, cx, |s, _, cx| {
        (attention(s, cx, vb).is_none() && !dirty(s, cx, vb)).then_some(())
    })
    .await;
    r.check(
        "L1_DELETED_BACK_DELETED",
        back && quiet == Some((None, false))
            && gone == Some(ExternalChangeKind::Deleted)
            && marked == Some((true, "b1\n".into()))
            && rest.is_some(),
        format!(
            "followed={back} then={quiet:?} gone={gone:?} dirty_text={marked:?} at_rest={}",
            rest.is_some()
        ),
    );

    // L2: the disk does not answer. The user goes on; nothing piles up, also with the setting
    // off (the check on activation) and with the window activated again and again.
    focus_editor(weak, cx).await;
    for off in [false, true] {
        let _ = weak.update_in(cx, |s, _, _| set_auto(s, !off));
        test_gate::close();
        let _ = std::fs::write(&b, format!("b2 {off}\n"));
        let stuck = wait_for(weak, cx, |_, _, _| (test_gate::waiting() > 0).then_some(())).await;
        let mut slowest = 0.0f64;
        for _ in 0..40 {
            let started = Instant::now();
            let _ = weak.update_in(cx, |s, w, cx| s.check_external(w, cx));
            let _ = send(weak, cx, char_key("k")).await;
            slowest = slowest.max(started.elapsed().as_secs_f64() * 1e3);
            pause(cx, 20).await;
        }
        let waiting = test_gate::waiting();
        let state = weak
            .update_in(cx, |s, _, cx| {
                (
                    s.external.stats.max_running,
                    text_of(s, cx, va).matches('k').count(),
                )
            })
            .unwrap_or_default();
        test_gate::open();
        let after = if off {
            wait_for(weak, cx, |s, _, cx| attention(s, cx, vb))
                .await
                .is_some()
        } else {
            shows(weak, cx, vb, "b2 false\n", 8_000).await
        };
        r.check(
            if off { "L3_STALLED_DISK_SETTING_OFF" } else { "L2_STALLED_DISK" },
            stuck.is_some() && state.0 == 1 && state.1 >= 40 && waiting <= 3 && slowest <= 50.0 && after,
            format!("stalled={} passes_at_once={} typed={} waiting_jobs={waiting}<=3 slowest_key_ms={slowest:.1} recovers={after}", stuck.is_some(), state.0, state.1),
        );
        let _ = weak.update_in(cx, |s, _, cx| {
            while undo_depth(s, cx, va) > 0 {
                command(s, cx, va, CommandId::Undo, CommandArgs::None);
            }
        });
    }
    let _ = weak.update_in(cx, |s, _, _| set_auto(s, true));
    reset_tabs(weak, cx).await;
    let _ = open(weak, cx, &a).await;
}

use super::test_os::rss_mib;

/// The live heap of this process: one number of `vmmap`'s malloc summary, picked by the shell.
fn live_heap() -> String {
    let pick = "/usr/bin/vmmap -summary \"$0\" 2>/dev/null | /usr/bin/awk '/^MALLOC ZONE/ {m=1} m && /^TOTAL/ {print $7; exit}'";
    std::process::Command::new("/bin/sh")
        .args(["-c", pick, &std::process::id().to_string()])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default()
}

// ---- Memory (measurement only, `--p8-10-1-r1-memory`): one 32 MiB document by stage.
async fn memory_phases(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    root: &Path,
    r: &mut Report,
) {
    let line = "0123456789 the quick brown fox jumps over the lazy dog\n";
    let text = lines_of(line, (32 << 20) - 4096);
    let path = root.join("memory.txt");
    let _ = std::fs::write(&path, &text);
    let mark = |r: &mut Report, stage: &str, kept: usize| {
        let rss = rss_mib();
        r.measure(
            "MEMORY",
            format!(
                "{stage}: rss={rss:.1} live_heap={} undo_lists_old_file={:.1}",
                live_heap(),
                kept as f64 / (1 << 20) as f64
            ),
        );
    };
    let kept = |s: &Shell, cx: &Cx, v: ViewId| {
        s.editor
            .read(cx)
            .app
            .external_kept_for_test(document(s, cx, v))
    };
    pause(cx, 1_000).await;
    mark(r, "no document (the test holds 32 MiB of text)", 0);
    let v = open(weak, cx, &path).await.unwrap_or(ViewId(u64::MAX));
    pause(cx, 1_500).await;
    mark(r, "opened", 0);
    let _ = weak.update_in(cx, |s, _, _| forget(s));
    for n in 0..12 {
        let _ = std::fs::write(&path, format!("{text}round {n}\n"));
        let k = weak.update_in(cx, |s, w, cx| {
            examine(s, w, cx, v, &path);
            kept(s, cx, v)
        });
        pause(cx, 300).await;
        if matches!(n, 0 | 1 | 5 | 11) {
            mark(r, &format!("update {}", n + 1), k.unwrap_or_default());
        }
    }
    pause(cx, 5_000).await;
    let k = weak
        .update_in(cx, |s, _, cx| kept(s, cx, v))
        .unwrap_or_default();
    mark(r, "updates stopped, 5 s later", k);
    let _ = std::fs::write(&path, format!("{text}dropped\n"));
    for _ in 0..10 {
        let _ = weak.update_in(cx, |s, w, cx| {
            let id = document(s, cx, v);
            if let Some(mut begun) = s.external_test_begin(id, DiskLook::at(&path), cx) {
                begun.run();
                set_auto(s, !s.external.auto_reload());
                s.external_test_finish(begun, w, cx);
                set_auto(s, true);
            }
        });
        pause(cx, 100).await;
    }
    mark(r, "10 results dropped", k);
    let _ = weak.update_in(cx, |s, w, cx| {
        set_auto(s, false);
        examine(s, w, cx, v, &path);
    });
    pause(cx, 1_500).await;
    mark(r, "setting off, the change reported", k);
    reset_tabs(weak, cx).await;
    pause(cx, 3_000).await;
    mark(r, "tab closed", 0);
    // Typing (Phase 8-10-1 changed how typed text is kept): 1,000 keys, 1,000 undo steps.
    use momiji_storage::Encoding;
    for (name, encoding, scattered) in [
        ("1000 keys in one place, UTF-8", Encoding::Utf8, false),
        ("1000 keys in 1000 places, UTF-8", Encoding::Utf8, true),
        (
            "1000 keys in one place, ISO-2022-JP",
            Encoding::Iso2022Jp,
            false,
        ),
    ] {
        let path = root.join("typing.txt");
        let body = lines_of("日本語の本文です。\n", 64 * 1024);
        let lines = body.lines().count();
        let Ok(raw) = momiji_storage::encode(&body, encoding, false, None) else {
            continue;
        };
        let _ = std::fs::write(&path, raw);
        let v = open(weak, cx, &path).await.unwrap_or(ViewId(u64::MAX));
        let _ = weak.update_in(cx, |s, _, cx| {
            let _ = s.editor.update(cx, |ed, _| {
                let revision = ed.app.view_state(v)?.revision;
                let read = crate::OpenDocument::load(&path, Some(encoding))?;
                ed.app.reload_opened(v, revision, read)
            });
        });
        pause(cx, 1_000).await;
        mark(r, &format!("{name}: opened"), 0);
        let line = "日本語の本文です。\n".len();
        let typed = weak.update_in(cx, |s, _, cx| {
            for n in 0..1_000 {
                if scattered {
                    // From the end to the start, so the places before it do not move.
                    let at = momiji_core::BytePos((lines - 1 - n) * line);
                    let caret = vec![momiji_core::Selection::caret(at)];
                    let args = CommandArgs::Selections(caret);
                    command(s, cx, v, CommandId::SetSelection, args);
                }
                type_at(s, cx, v, "あ");
            }
            let ok = text_of(s, cx, v).matches('あ').count() == 1_000;
            (ok, kept(s, cx, v))
        });
        pause(cx, 1_000).await;
        let (ok, k) = typed.unwrap_or_default();
        mark(r, &format!("{name}: typed ok={ok}"), k);
        reset_tabs(weak, cx).await;
    }
}
