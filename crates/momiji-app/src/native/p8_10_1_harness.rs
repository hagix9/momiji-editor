// SPDX-License-Identifier: Apache-2.0

//! Phase 8-10-1 verification (`#[cfg(feature = "gui-test")]` ONLY): other programs change the
//! files of open documents while the user keeps working. The files are changed by separate
//! processes (`/bin/sh`), and the product's own one-second loop runs; nothing here calls the
//! detection directly. Only synthetic files in the fixture directory are used.
//!
//! Every check prints `P8_10_1_<id>=PASS|FAIL`; the state file has `P8_10_1_STATUS`, and the
//! last scene quits while a file is being read.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gpui::{AsyncWindowContext, Context, EntityInputHandler, WeakEntity, Window, point, px};
use momiji_core::BytePos;
use momiji_storage::ExternalChangeKind;

use super::Shell;
use super::a6_harness::wait_for;
use super::outline_panel::TabViewMode as M;
use super::p8_8_7_harness::{
    caret, char_key, focus_editor, named, notice, pause, reset_tabs, select, selections, send,
    text, view,
};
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
            "P8_10_1_{id}={} {detail}",
            if ok { "PASS" } else { "FAIL" }
        ));
        let partial = self.state_path.with_file_name("fixture.partial");
        let _ = std::fs::write(partial, self.lines.join("\n"));
    }

    fn measure(&mut self, id: &str, value: String) {
        self.lines.push(format!("P8_10_1_MEASURE_{id}={value}"));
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

fn max(v: &[f64]) -> f64 {
    v.iter().copied().fold(0.0, f64::max)
}

/// A separate process runs `script` in `dir` (the other program).
fn other_program(script: &str, dir: &Path) -> Option<std::process::Child> {
    super::test_os::shell(script, dir).spawn().ok()
}

/// Runs `script` to its end without blocking the GUI thread.
async fn run_other(cx: &mut AsyncWindowContext, script: &str, dir: &Path) -> bool {
    let Some(mut child) = other_program(script, dir) else {
        return false;
    };
    cx.background_executor()
        .spawn(async move { child.wait().is_ok_and(|status| status.success()) })
        .await
}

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

fn text_of(s: &Shell, cx: &Context<Shell>, view: ViewId) -> String {
    s.editor
        .read(cx)
        .app
        .snapshot(view)
        .ok()
        .and_then(|snap| snap.text(BytePos(0)..BytePos(snap.byte_len())).ok())
        .unwrap_or_default()
}

fn dirty(s: &Shell, cx: &Context<Shell>, view: ViewId) -> bool {
    s.editor
        .read(cx)
        .app
        .view_state(view)
        .is_ok_and(|state| state.dirty)
}

fn attention(s: &Shell, cx: &Context<Shell>, view: ViewId) -> Option<(ExternalChangeKind, bool)> {
    let document = s.editor.read(cx).app.view(view).ok()?.document;
    s.external
        .attention(document)
        .map(|a| (a.kind, a.acknowledged))
}

fn tab_of(s: &Shell, view: ViewId) -> usize {
    s.tabs
        .iter()
        .position(|tab| tab.view == view)
        .unwrap_or(usize::MAX)
}

fn mark(s: &Shell, cx: &Context<Shell>, view: ViewId) -> Option<&'static str> {
    s.external_tab_mark(tab_of(s, view), cx)
}

fn show(s: &mut Shell, view: ViewId, w: &mut Window, cx: &mut Context<Shell>) {
    let index = tab_of(s, view);
    if index < s.tabs.len() {
        s.activate_tab(index, w, cx);
    }
}

fn type_at(s: &mut Shell, cx: &mut Context<Shell>, view: ViewId, t: &str) {
    s.editor.update(cx, |ed, cx| {
        let _ = ed.app.dispatch(
            view,
            CommandId::ReplaceSelection,
            CommandArgs::Text(t.to_owned()),
        );
        cx.notify();
    });
}

/// Waits (at most `ms`) until `view` shows exactly `expect`.
async fn shows(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    view: ViewId,
    expect: &str,
    ms: u64,
) -> Option<f64> {
    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(ms) {
        if weak
            .update_in(cx, |s, _, cx| text_of(s, cx, view) == expect)
            .ok()?
        {
            return Some(started.elapsed().as_secs_f64() * 1e3);
        }
        pause(cx, 16).await;
    }
    None
}

async fn attention_within(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    view: ViewId,
    ms: u64,
) -> Option<ExternalChangeKind> {
    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(ms) {
        if let Some((kind, _)) = weak
            .update_in(cx, |s, _, cx| attention(s, cx, view))
            .ok()
            .flatten()
        {
            return Some(kind);
        }
        pause(cx, 16).await;
    }
    None
}

fn sheet(tag: &str, lines: usize) -> String {
    (0..lines)
        .map(|i| format!("{tag} {i:05} 本文 line\n"))
        .collect()
}

pub(super) fn run(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    cx.spawn_in(window, async move |weak, cx| {
        let root = state_path.parent().expect("validated fixture path").join("p8101");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::create_dir_all(&root);
        let mut r = Report { lines: Vec::new(), pass: true, state_path: state_path.clone() };
        let _ = weak.update_in(cx, |s, w, cx| {
            s.language = Language::Japanese;
            s.start_external_sync(w, cx);
        });

        // ---- A: the user types in one tab; another program changes an unmodified tab's file.
        let (a, b) = (root.join("a.txt"), root.join("b.txt"));
        let b0 = sheet("b", 400);
        let _ = std::fs::write(&a, "draft\n");
        let _ = std::fs::write(&b, &b0);
        let vb = open(&weak, cx, &b).await.unwrap_or(ViewId(u64::MAX));
        let b_at = b0.find("b 00200").unwrap_or(0);
        let _ = weak.update_in(cx, |s, _, cx| {
            select(s, cx, vec![caret(b_at + 3)]);
            s.editor.update(cx, |ed, cx| ed.test_scroll_to(BytePos(b_at), cx));
        });
        let va = open(&weak, cx, &a).await.unwrap_or(ViewId(u64::MAX));
        focus_editor(&weak, cx).await;
        pause(cx, 500).await;
        let before = weak
            .update_in(cx, |s, w, cx| {
                s.notice = None;
                (s.active, s.tabs.len(), w.is_window_active(), s.editor.read(cx).focus.is_focused(w))
            })
            .unwrap_or_default();
        let wrote = other_program("{ echo '追加 1'; echo '追加 2'; cat b.txt; } > b.new && cat b.new > b.txt && rm b.new", &root);
        let mut typed = String::new();
        for c in "typing while others write".chars() {
            let _ = send(&weak, cx, char_key(&c.to_string())).await;
            typed.push(c);
        }
        let b1 = format!("追加 1\n追加 2\n{b0}");
        let took = shows(&weak, cx, vb, &b1, 6_000).await;
        if let Some(mut child) = wrote { let _ = child.wait(); }
        pause(cx, 60).await;
        let after = weak
            .update_in(cx, |s, w, cx| {
                (
                    (s.active, s.tabs.len(), w.is_window_active(), s.editor.read(cx).focus.is_focused(w)),
                    text_of(s, cx, va),
                    mark(s, cx, vb),
                    s.external_status().map(|(t, _)| t.to_string()),
                    notice(s),
                    s.phase7.external_conflict.is_some(),
                    dirty(s, cx, vb),
                )
            })
            .unwrap_or_default();
        r.check(
            "A1_BACKGROUND_TAB_FOLLOWS_WHILE_TYPING",
            took.is_some()
                && before == after.0
                && after.1 == format!("{typed}draft\n")
                && after.2 == Some("↻")
                && after.3.as_deref() == Some("外部変更: 更新 1")
                && after.4.is_empty()
                && !after.5
                && !after.6,
            format!("ms={took:?} place_before={before:?} after={:?} typed_text={:?} mark={:?} status={:?} notice={:?} banner={} dirty={}",
                after.0, after.1, after.2, after.3, after.4, after.5, after.6),
        );
        let shown = weak
            .update_in(cx, |s, w, cx| {
                show(s, vb, w, cx);
                let sel = selections(s, cx);
                let top = s.editor.read(cx).test_view_top();
                (sel, top, mark(s, cx, vb), s.external_status().is_some())
            })
            .unwrap_or_default();
        let shift = b1.len() - b0.len();
        r.check(
            "A2_CARET_AND_SCROLL_STAY_ON_THEIR_LINE",
            shown.0 == vec![caret(b_at + 3 + shift)]
                && shown.1 == Some(BytePos(b_at + shift))
                && shown.2.is_none()
                && !shown.3,
            format!("caret={:?} want={} top={:?} mark_cleared={}", shown.0.first().map(|s| s.head.0), b_at + 3 + shift, shown.1, shown.2.is_none()),
        );

        // ---- A3: the shown, unmodified document: undo brings the old text back, and the file is
        //      then not forced in again.
        let _ = run_other(cx, "printf 'short\\n' > b.txt", &root).await;
        let a3 = shows(&weak, cx, vb, "short\n", 6_000).await;
        let a3n = weak.update_in(cx, |s, _, _| notice(s)).unwrap_or_default();
        let _ = weak.update_in(cx, |s, _, cx| {
            s.editor.update(cx, |ed, cx| { let _ = ed.dispatch_command(CommandId::Undo, CommandArgs::None, cx); });
        });
        pause(cx, 2_500).await;
        let a3u = weak.update_in(cx, |s, _, cx| (text(s, cx) == b1, dirty(s, cx, vb))).unwrap_or_default();
        r.check(
            "A3_ONE_UNDO_STEP_AND_NOT_FORCED_AGAIN",
            a3.is_some() && a3n.contains("外部の変更を反映しました") && a3u == (true, true) && std::fs::read(&b).ok().as_deref() == Some(b"short\n"),
            format!("reloaded={a3:?} notice={a3n:?} undone={} dirty={}", a3u.0, a3u.1),
        );
        reset_tabs(&weak, cx).await;

        // ---- B: unsaved edits. Never replaced; banner only on its own tab; stays closed once
        //      closed; saving does not overwrite the other program's version silently.
        let (c, d) = (root.join("c.txt"), root.join("d.txt"));
        let _ = std::fs::write(&c, "c0\n");
        let _ = std::fs::write(&d, "d0\n");
        let vc = open(&weak, cx, &c).await.unwrap_or(ViewId(u64::MAX));
        let _ = weak.update_in(cx, |s, _, cx| type_at(s, cx, vc, "未保存 "));
        let vd = open(&weak, cx, &d).await.unwrap_or(ViewId(u64::MAX));
        let _ = run_other(cx, "printf 'c1 external\\n' > c.txt", &root).await;
        let b_kind = attention_within(&weak, cx, vc, 6_000).await;
        let b1s = weak
            .update_in(cx, |s, w, cx| {
                let away = (view(s, cx) == vd, s.phase7.external_conflict.is_some(), mark(s, cx, vc), s.external_status().map(|x| x.0.to_string()));
                show(s, vc, w, cx);
                let id = s.phase7.external_conflict.as_ref().map(|b| b.conflict_id);
                (away, id, text(s, cx), dirty(s, cx, vc))
            })
            .unwrap_or_default();
        r.check(
            "B1_UNSAVED_EDITS_KEPT_BANNER_ON_ITS_TAB_ONLY",
            b_kind == Some(ExternalChangeKind::ContentModified)
                && b1s.0 == (true, false, Some("⚠"), Some("外部変更: 要確認 1".into()))
                && b1s.1.is_some()
                && b1s.2 == "未保存 c0\n"
                && b1s.3,
            format!("kind={b_kind:?} other_tab={:?} banner_on_tab={} text_kept={}", b1s.0, b1s.1.is_some(), b1s.2 == "未保存 c0\n"),
        );
        let _ = weak.update_in(cx, |s, _, cx| {
            if let Some(id) = b1s.1 { s.conflict_action_keep_edits(id, cx); }
        });
        // The user goes on typing; the closed banner does not come back for the same file state.
        for ch in "ab".chars() { let _ = send(&weak, cx, char_key(&ch.to_string())).await; }
        pause(cx, 2_600).await;
        let b2 = weak
            .update_in(cx, |s, w, cx| {
                let closed = s.phase7.external_conflict.is_none();
                let still = attention(s, cx, vc);
                let typed = text(s, cx);
                s.external_show_next(w, cx);
                (closed, still, s.phase7.external_conflict.is_some(), typed)
            })
            .unwrap_or_default();
        r.check(
            "B2_CLOSED_BANNER_STAYS_CLOSED_UNTIL_ASKED",
            b2.0 && b2.1 == Some((ExternalChangeKind::ContentModified, true)) && b2.2,
            format!("closed={} attention={:?} click_shows_it={} text={:?}", b2.0, b2.1, b2.2, b2.3),
        );
        let _ = weak.update_in(cx, |s, w, cx| s.save_active(false, w, cx));
        let b3 = wait_for(&weak, cx, |s, _, cx| {
            let save = s.editor.read(cx).app.view_state(vc).ok()?.save;
            (save == SaveStatus::Conflicted).then_some(())
        })
        .await;
        r.check(
            "B3_SAVE_STILL_REFUSES_TO_OVERWRITE",
            b3.is_some() && std::fs::read(&c).ok().as_deref() == Some("c1 external\n".as_bytes()),
            format!("conflicted={} disk_is_the_other_programs={}", b3.is_some(), std::fs::read(&c).ok().as_deref() == Some("c1 external\n".as_bytes())),
        );
        // Discard & reload on the user's word.
        let _ = weak.update_in(cx, |s, w, cx| {
            s.external_show_next(w, cx);
            if let Some(id) = s.phase7.external_conflict.as_ref().map(|b| b.conflict_id) {
                s.conflict_action_discard_and_reload(id, w, cx);
            }
        });
        let b4 = shows(&weak, cx, vc, "c1 external\n", 6_000).await;
        pause(cx, 1_500).await;
        let b4s = weak
            .update_in(cx, |s, _, cx| (attention(s, cx, vc), s.phase7.external_conflict.is_some(), dirty(s, cx, vc), s.external_status().is_some()))
            .unwrap_or_default();
        r.check(
            "B4_DISCARD_AND_RELOAD_CLEARS_EVERYTHING",
            b4.is_some() && b4s == (None, false, false, false),
            format!("reloaded={b4:?} attention_banner_dirty_status={b4s:?}"),
        );
        reset_tabs(&weak, cx).await;

        // ---- C: delete, rename, replace, same size and time.
        let e = root.join("e.txt");
        let _ = std::fs::write(&e, "e0\n");
        let ve = open(&weak, cx, &e).await.unwrap_or(ViewId(u64::MAX));
        // As if this revision's draft had been written and then removed by a save.
        let _ = weak.update_in(cx, |s, _, cx| {
            let state = s.editor.read(cx).app.view_state(ve).ok()?;
            s.phase7.last_autosaved_revisions.insert(state.document, state.revision)
        });
        let _ = run_other(cx, "rm e.txt", &root).await;
        let c_kind = attention_within(&weak, cx, ve, 8_000).await;
        pause(cx, 1_300).await;
        let c1 = weak.update_in(cx, |s, _, cx| (text_of(s, cx, ve), dirty(s, cx, ve), s.phase7.external_conflict.is_some())).unwrap_or_default();
        let c1a = weak
            .update_in(cx, |s, _, cx| {
                let document = s.editor.read(cx).app.view(ve).ok()?.document;
                Some(!s.phase7.last_autosaved_revisions.contains_key(&document))
            })
            .ok()
            .flatten();
        r.check(
            "C1_DELETED_FILE_KEEPS_TEXT_AND_IS_NOT_RECREATED",
            c_kind == Some(ExternalChangeKind::Deleted) && c1 == ("e0\n".into(), true, true) && c1a == Some(true) && !e.exists(),
            format!("kind={c_kind:?} text_dirty_banner={c1:?} draft_will_be_written={c1a:?} exists={}", e.exists()),
        );
        let _ = run_other(cx, "printf 'e1 back\\n' > e.txt", &root).await;
        let c2 = shows(&weak, cx, ve, "e1 back\n", 6_000).await;
        let c2s = weak.update_in(cx, |s, _, cx| (dirty(s, cx, ve), attention(s, cx, ve).is_some(), s.phase7.external_conflict.is_some())).unwrap_or_default();
        r.check(
            "C2_RECREATED_FILE_IS_FOLLOWED_AGAIN",
            c2.is_some() && c2s == (false, false, false),
            format!("ms={c2:?} dirty_attention_banner={c2s:?}"),
        );
        let _ = run_other(cx, "printf 'e2 renamed over\\n' > .tmp && mv .tmp e.txt", &root).await;
        let c3 = shows(&weak, cx, ve, "e2 renamed over\n", 6_000).await;
        // Same size and the same modification time.
        let _ = run_other(cx, "touch -r e.txt ref && printf 'e3 RENAMED OVER\\n' > e.txt && touch -r ref e.txt && rm ref", &root).await;
        let c4 = shows(&weak, cx, ve, "e3 RENAMED OVER\n", 6_000).await;
        // A short absence (delete, then create again) is no deletion.
        let _ = run_other(cx, "rm e.txt; sleep 0.7; printf 'e4\\n' > e.txt", &root).await;
        let c5 = shows(&weak, cx, ve, "e4\n", 6_000).await;
        let c5s = weak.update_in(cx, |s, _, cx| (attention(s, cx, ve).is_none(), dirty(s, cx, ve))).unwrap_or_default();
        r.check("C3_ATOMIC_REPLACEMENT", c3.is_some(), format!("ms={c3:?}"));
        r.check("C4_SAME_SIZE_AND_TIME", c4.is_some(), format!("ms={c4:?}"));
        r.check("C5_SHORT_ABSENCE_IS_NO_DELETION", c5.is_some() && c5s == (true, false), format!("ms={c5:?} no_attention_dirty={c5s:?}"));
        // git checkout style: content changed and changed back between two looks, then touched.
        let rev = weak.update_in(cx, |s, _, cx| s.editor.read(cx).app.snapshot(ve).map(|x| x.revision().generation()).unwrap_or(0)).unwrap_or_default();
        let _ = run_other(cx, "touch e.txt; printf 'e4\\n' > e.txt", &root).await;
        pause(cx, 2_500).await;
        let c6 = weak.update_in(cx, |s, _, cx| (s.editor.read(cx).app.snapshot(ve).map(|x| x.revision().generation()).unwrap_or(0) == rev, attention(s, cx, ve).is_none(), dirty(s, cx, ve), mark(s, cx, ve).is_none())).unwrap_or_default();
        let _ = weak.update_in(cx, |s, w, cx| { type_at(s, cx, ve, "x"); s.save_active(false, w, cx); });
        let c6s = wait_for(&weak, cx, |s, _, cx| (!dirty(s, cx, ve)).then_some(())).await;
        r.check(
            "C6_SAME_CONTENT_CHANGES_NOTHING_AND_SAVES",
            c6 == (true, true, false, true) && c6s.is_some() && std::fs::read_to_string(&e).is_ok_and(|t| t.contains('x') && t.contains("e4")),
            format!("revision_attention_dirty_mark={c6:?} saved={}", c6s.is_some()),
        );
        // A banner from elsewhere (here as a refused save records it) is closed by the user
        // before the periodic look has seen the change: it stays closed.
        let closed = weak
            .update_in(cx, |s, w, cx| {
                type_at(s, cx, ve, "y");
                let _ = std::fs::write(&e, "e5 other\n");
                let id = s.record_external_conflict_banner(ve, e.clone(), ExternalChangeKind::ContentModified, None, Some(w), cx);
                if let Some(id) = id { s.conflict_action_cancel(id, cx); }
                id.is_some() && s.phase7.external_conflict.is_none()
            })
            .unwrap_or_default();
        pause(cx, 3_500).await;
        let c7 = weak.update_in(cx, |s, _, cx| (s.phase7.external_conflict.is_none(), mark(s, cx, ve), dirty(s, cx, ve), text_of(s, cx, ve).contains('y'))).unwrap_or_default();
        r.check(
            "C7_CLOSED_BANNER_STAYS_CLOSED",
            closed && c7 == (true, Some("⚠"), true, true),
            format!("closed={closed} no_banner_mark_dirty_edit={c7:?}"),
        );
        reset_tabs(&weak, cx).await;

        // ---- D: IME composition. Neither its own nor another document is touched until it ends.
        let (f, g) = (root.join("f.txt"), root.join("g.txt"));
        let _ = std::fs::write(&f, "f0\n");
        let _ = std::fs::write(&g, "g0\n");
        let vg = open(&weak, cx, &g).await.unwrap_or(ViewId(u64::MAX));
        let vf = open(&weak, cx, &f).await.unwrap_or(ViewId(u64::MAX));
        let _ = weak.update_in(cx, |s, w, cx| {
            s.editor.update(cx, |ed, cx| ed.replace_and_mark_text_in_range(None, "にほんご", None, w, cx));
        });
        let _ = run_other(cx, "printf 'f1\\n' > f.txt; printf 'g1\\n' > g.txt", &root).await;
        pause(cx, 3_000).await;
        let d1 = weak
            .update_in(cx, |s, _, cx| (s.editor.read(cx).composing(), text_of(s, cx, vg), s.phase7.external_conflict.is_some(), s.external.stats.inspections))
            .unwrap_or_default();
        let _ = weak.update_in(cx, |s, w, cx| {
            s.editor.update(cx, |ed, cx| ed.replace_text_in_range(None, "日本語", w, cx));
        });
        let d2 = shows(&weak, cx, vg, "g1\n", 6_000).await;
        let d2k = attention_within(&weak, cx, vf, 6_000).await;
        let d3 = weak.update_in(cx, |s, _, cx| text_of(s, cx, vf)).unwrap_or_default();
        r.check(
            "D1_COMPOSITION_IS_NOT_DISTURBED",
            d1.0 && d1.1 == "g0\n" && !d1.2 && d2.is_some() && d2k == Some(ExternalChangeKind::ContentModifiedSameSize) && d3 == "日本語f0\n",
            format!("still_composing={} other_waits={} banner={} after_commit_other={d2:?} own={d2k:?} text={d3:?}", d1.0, d1.1 == "g0\n", d1.2),
        );
        reset_tabs(&weak, cx).await;

        // ---- E: Markdown split view and outline: mode, preview scroll, selection and collapsed
        //      items stay; a drag in the outline is not cut off.
        let m = root.join("m.md");
        let mut md = String::from("# 一\n\n## 一の一\n\n本文\n\n# 二\n\n## 二の一\n\n本文\n\n");
        for i in 0..120 { md.push_str(&format!("段落 {i} の本文です。\n\n")); }
        let _ = std::fs::write(&m, &md);
        let vm = open(&weak, cx, &m).await.unwrap_or(ViewId(u64::MAX));
        let _ = weak.update_in(cx, |s, w, cx| s.set_tab_view_mode(M::MarkdownSplit, w, cx));
        let parsed = wait_for(&weak, cx, |s, _, _| s.tabs.get(s.active)?.markdown.doc.is_some().then_some(())).await;
        pause(cx, 400).await;
        let e0 = weak
            .update_in(cx, |s, _, cx| {
                s.scroll_preview_to(600.0, cx);
                let tab = &s.tabs[s.active];
                (f32::from(tab.markdown.scroll_handle.offset().y), tab.markdown.content_gen)
            })
            .unwrap_or_default();
        pause(cx, 500).await;
        let md1 = md.replace("段落 119 の本文です。", "段落 119 は外部で変更されました。");
        let _ = std::fs::write(root.join("m.new"), &md1);
        let _ = run_other(cx, "mv m.new m.md", &root).await;
        let e1 = shows(&weak, cx, vm, &md1, 6_000).await;
        let e1p = wait_for(&weak, cx, |s, _, _| (s.tabs[s.active].markdown.content_gen > e0.1).then_some(())).await;
        pause(cx, 300).await;
        let e2 = weak
            .update_in(cx, |s, _, _| (s.active_view_mode(), f32::from(s.tabs[s.active].markdown.scroll_handle.offset().y)))
            .ok();
        r.check(
            "E1_SPLIT_VIEW_MODE_AND_PREVIEW_PLACE_KEPT",
            parsed.is_some() && e1.is_some() && e1p.is_some() && e0.0 < -100.0
                && e2.as_ref().is_some_and(|(mode, y)| *mode == M::MarkdownSplit && (y - e0.0).abs() < 2.0),
            format!("ms={e1:?} reparsed={} scroll={} after={e2:?}", e1p.is_some(), e0.0),
        );
        let _ = weak.update_in(cx, |s, w, cx| {
            s.set_tab_view_mode(M::Outline, w, cx);
            s.outline.pane_visible = true;
        });
        let _ = wait_for(&weak, cx, |s, _, _| (s.outline.tree.nodes.len() == 4).then_some(())).await;
        pause(cx, 200).await;
        let _ = weak.update_in(cx, |s, w, cx| {
            let (one, sub) = (s.outline.tree.nodes[0].id, s.outline.tree.nodes[3].id);
            s.outline.collapsed.insert(one);
            s.select_outline_node(sub, false, w, cx);
            let id = s.outline.tree.nodes[2].id;
            s.outline_row_pressed(id, point(px(10.0), px(10.0)), w, cx);
        });
        let md2 = format!("# 零\n\n{md1}");
        let _ = std::fs::write(root.join("m.new"), &md2);
        let _ = run_other(cx, "mv m.new m.md", &root).await;
        pause(cx, 2_500).await;
        let e3 = weak.update_in(cx, |s, _, cx| {
            let waits = text_of(s, cx, vm) == md1 && s.outline.press.is_some();
            let sub = s.outline.tree.nodes[3].id;
            s.cancel_outline_drag(cx);
            s.outline.selected_id = Some(sub);
            waits
        }).unwrap_or_default();
        let e4 = shows(&weak, cx, vm, &md2, 6_000).await;
        let _ = wait_for(&weak, cx, |s, _, _| (s.outline.tree.nodes.len() == 5).then_some(())).await;
        let e5 = weak
            .update_in(cx, |s, _, _| {
                let name = |id| s.outline.tree.nodes.iter().find(|n| n.id == id).map(|n| n.title.clone());
                (s.outline.selected_id.and_then(name), s.outline.collapsed.iter().filter_map(|id| name(*id)).collect::<Vec<_>>())
            })
            .unwrap_or_default();
        r.check(
            "E2_OUTLINE_DRAG_NOT_CUT_OFF_AND_STATE_KEPT",
            e3 && e4.is_some() && e5.0.as_deref() == Some("二の一") && e5.1 == vec!["一".to_string()],
            format!("waits_during_press={e3} then={e4:?} selected={:?} collapsed={:?}", e5.0, e5.1),
        );
        reset_tabs(&weak, cx).await;

        // ---- G: the setting is off: nothing is brought in, the change is reported.
        let h = root.join("h.txt");
        let _ = std::fs::write(&h, "h0\n");
        let vh = open(&weak, cx, &h).await.unwrap_or(ViewId(u64::MAX));
        let _ = weak.update_in(cx, |s, _, _| s.external.set_auto_reload(false));
        let _ = run_other(cx, "printf 'h1\\n' > h.txt", &root).await;
        let g1 = attention_within(&weak, cx, vh, 6_000).await;
        let g2 = weak.update_in(cx, |s, _, cx| (text_of(s, cx, vh), s.phase7.external_conflict.is_some())).unwrap_or_default();
        let _ = weak.update_in(cx, |s, _, _| s.external.set_auto_reload(true));
        let g3 = shows(&weak, cx, vh, "h1\n", 6_000).await;
        r.check(
            "G1_SETTING_OFF_ONLY_REPORTS",
            g1.is_some() && g2 == ("h0\n".into(), true) && g3.is_some(),
            format!("kind={g1:?} text_banner={g2:?} on_again={g3:?}"),
        );
        reset_tabs(&weak, cx).await;

        // ---- I: a folder comparison tab repeats the view of the tab it was opened from.
        let k = root.join("k.txt");
        let k0 = sheet("k", 400);
        let _ = std::fs::write(&k, &k0);
        for d in ["fl", "fr"] { let _ = std::fs::create_dir_all(root.join(d)); }
        let vk = open(&weak, cx, &k).await.unwrap_or(ViewId(u64::MAX));
        let k_at = k0.find("k 00200").unwrap_or(0);
        let (fl, fr) = (root.join("fl"), root.join("fr"));
        let folder = weak
            .update_in(cx, |s, w, cx| {
                s.editor.update(cx, |ed, cx| ed.test_scroll_to(BytePos(k_at), cx));
                let _ = s.open_folder_compare_tab(fl, fr, Default::default(), false, w, cx);
                s.active
            })
            .unwrap_or_default();
        let add = sheet("new", 10);
        let k1 = format!("{add}{k0}");
        let _ = std::fs::write(root.join("k.new"), &k1);
        let _ = run_other(cx, "mv k.new k.txt", &root).await;
        let i1 = shows(&weak, cx, vk, &k1, 6_000).await;
        let i2 = weak
            .update_in(cx, |s, w, cx| {
                let marks = (s.external_tab_mark(folder, cx), mark(s, cx, vk), s.active == folder);
                s.external_show_next(w, cx);
                (marks, s.active == tab_of(s, vk), s.editor.read(cx).test_view_top(), s.external_status().is_none())
            })
            .unwrap_or_default();
        r.check(
            "I1_FOLDER_TAB_HAS_NO_MARK_AND_SCROLL_MOVES_ONCE",
            i1.is_some() && i2.0 == (None, Some("↻"), true) && i2.1 && i2.2 == Some(BytePos(k_at + add.len())) && i2.3,
            format!("ms={i1:?} folder_document_stays={:?} click_shows_it={} top={:?} want={} cleared={}", i2.0, i2.1, i2.2, k_at + add.len(), i2.3),
        );
        reset_tabs(&weak, cx).await;

        // ---- H: bursts, with the user typing. One file rewritten 300 times; ten open files
        //      changed at once, ten rounds; 10, 100 and 1,000 files that are not open.
        let _ = run_other(cx, "i=0; while [ $i -lt 1024 ]; do printf '%01023d\\n' $i; i=$((i+1)); done > mb; i=0; while [ $i -lt 24 ]; do cat mb; i=$((i+1)); done > big.txt", &root).await;
        let work = root.join("work.txt");
        let _ = std::fs::write(&work, sheet("work", 2_000));
        let mut views = Vec::new();
        for i in 0..10 {
            let p = root.join(format!("n{i}.txt"));
            let _ = std::fs::write(&p, sheet("n", 2_000));
            views.push(open(&weak, cx, &p).await.unwrap_or(ViewId(u64::MAX)));
        }
        let vw = open(&weak, cx, &work).await.unwrap_or(ViewId(u64::MAX));
        let _ = std::fs::create_dir_all(root.join("tree"));
        let rss_idle = rss_mib();
        let scenes: [(&str, &str); 7] = [
            ("QUIET", "sleep 3"),
            ("ONE_FILE_300_TIMES", "i=0; while [ $i -lt 300 ]; do echo \"round $i\" > n0.txt; sleep 0.01; i=$((i+1)); done"),
            ("TEN_OPEN_FILES_10_ROUNDS", "r=0; while [ $r -lt 10 ]; do for i in 0 1 2 3 4 5 6 7 8 9; do { echo \"round $r\"; cat mb | head -c 200000; echo; echo done; } > t.$i && mv t.$i n$i.txt; done; sleep 0.4; r=$((r+1)); done"),
            ("UNOPENED_10", "i=0; while [ $i -lt 10 ]; do echo x$i > tree/a$i.md; i=$((i+1)); done; sleep 2"),
            ("UNOPENED_100", "i=0; while [ $i -lt 100 ]; do echo x$i > tree/b$i.md; i=$((i+1)); done; sleep 2"),
            ("UNOPENED_1000", "i=0; while [ $i -lt 1000 ]; do echo x$i > tree/c$i.md; i=$((i+1)); done; rm tree/c*; sleep 2"),
            ("QUIET_AGAIN", "sleep 3"),
        ];
        let mut total = 0usize;
        for (name, script) in scenes {
            let _ = weak.update_in(cx, |s, _, _| { s.external.stats = Default::default(); s.notice = None; });
            focus_editor(&weak, cx).await;
            let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let flag = done.clone();
            let started = Instant::now();
            let child = other_program(script, &root);
            cx.background_executor()
                .spawn(async move {
                    if let Some(mut child) = child { let _ = child.wait(); }
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                })
                .detach();
            // The GUI thread's own rhythm: how late a 5 ms timer fires.
            let gaps = std::rc::Rc::new(std::cell::RefCell::new(Vec::<f64>::new()));
            let stop = std::rc::Rc::new(std::cell::Cell::new(false));
            let (g, st) = (gaps.clone(), stop.clone());
            let ticker = cx.spawn(async move |cx| {
                let mut last = Instant::now();
                while !st.get() {
                    cx.background_executor().timer(Duration::from_millis(5)).await;
                    g.borrow_mut().push(last.elapsed().as_secs_f64() * 1e3);
                    last = Instant::now();
                }
            });
            let (mut keys, mut peak) = (Vec::new(), 0.0f64);
            let mut n = 0usize;
            let settle = Duration::from_millis(2_500);
            let mut ended: Option<Instant> = None;
            loop {
                keys.push(send(&weak, cx, if n % 40 == 39 { named("enter") } else { char_key(if n.is_multiple_of(2) { "a" } else { "b" }) }).await.as_secs_f64() * 1e3);
                n += 1;
                if n.is_multiple_of(20) {
                    peak = peak.max(cx.background_executor().spawn(async { rss_mib() }).await);
                }
                if done.load(std::sync::atomic::Ordering::SeqCst) && ended.is_none() { ended = Some(Instant::now()); }
                if ended.is_some_and(|t| t.elapsed() >= settle) || started.elapsed() > Duration::from_secs(60) { break; }
            }
            stop.set(true);
            ticker.await;
            let gaps = gaps.borrow().clone();
            let (stats, conflicts, quiet_notice, active, typed) = weak
                .update_in(cx, |s, _, cx| {
                    (s.external.stats, s.phase7.external_conflict.is_some(), notice(s), view(s, cx) == vw, text(s, cx).find("work 00000").unwrap_or(0))
                })
                .unwrap_or_default();
            let current = match name {
                "ONE_FILE_300_TIMES" => shows(&weak, cx, views[0], "round 299\n", 3_000).await.is_some(),
                "TEN_OPEN_FILES_10_ROUNDS" => {
                    let mut ok = true;
                    for (i, v) in views.iter().enumerate() {
                        let disk = std::fs::read_to_string(root.join(format!("n{i}.txt"))).unwrap_or_default();
                        ok &= disk.starts_with("round 9\n") && shows(&weak, cx, *v, &disk, 3_000).await.is_some();
                    }
                    ok
                }
                _ => stats.inspections == 0 && stats.reloads == 0,
            };
            r.measure(
                &format!("H_{name}"),
                format!(
                    "keys={} key_p95_ms={:.2} key_max_ms={:.2} gui_gap_p95_ms={:.2} gui_gap_max_ms={:.2} rss_idle_mib={rss_idle:.1} rss_peak_mib={peak:.1} looks={} inspections={} reloads={} dropped={} max_passes={} commit_max_ms={:.2}",
                    keys.len(), p95(&keys), max(&keys), p95(&gaps), max(&gaps), stats.looks, stats.inspections, stats.reloads, stats.dropped, stats.max_running, stats.max_commit_micros as f64 / 1e3
                ),
            );
            r.check(
                &format!("H_{name}"),
                current && active && !conflicts && quiet_notice.is_empty() && typed >= total + keys.len()
                    && stats.max_running <= 1 && p95(&keys) <= 50.0 && max(&gaps) <= 100.0 && peak <= 256.0,
                format!("final_content_or_untouched={current} own_tab={active} banner={conflicts} notice={quiet_notice:?} typed={typed}/{}", total + keys.len()),
            );
            total = typed;
        }
        reset_tabs(&weak, cx).await;

        // ---- F: results of a read that no longer fit. A 24 MiB file is read while the user edits
        //      the document, or closes its tab.
        let big = root.join("big.txt");
        let vbig = open(&weak, cx, &big).await.unwrap_or(ViewId(u64::MAX));
        let _ = weak.update_in(cx, |s, _, _| s.external.stats = Default::default());
        let _ = run_other(cx, "echo tail >> big.txt", &root).await;
        let f0 = wait_for(&weak, cx, |s, _, _| (s.external.stats.inspections >= 1).then_some(())).await;
        let _ = weak.update_in(cx, |s, _, cx| type_at(s, cx, vbig, "EDIT"));
        let _ = attention_within(&weak, cx, vbig, 20_000).await;
        let f1 = weak
            .update_in(cx, |s, _, cx| {
                let t = text_of(s, cx, vbig);
                (t.starts_with("EDIT"), t.ends_with("tail\n"), s.external.stats.reloads, attention(s, cx, vbig).is_some())
            })
            .unwrap_or_default();
        r.check(
            "F1_EDIT_DURING_THE_READ_WINS",
            f0.is_some() && f1 == (true, false, 0, true),
            format!("edit_kept_tail_reloads_attention={f1:?}"),
        );
        reset_tabs(&weak, cx).await;
        let vbig = open(&weak, cx, &big).await;
        let _ = weak.update_in(cx, |s, _, _| s.external.stats = Default::default());
        let _ = run_other(cx, "echo tail2 >> big.txt", &root).await;
        let f2 = wait_for(&weak, cx, |s, _, _| (s.external.stats.inspections >= 1).then_some(())).await;
        reset_tabs(&weak, cx).await;
        pause(cx, 1_500).await;
        let f3 = weak.update_in(cx, |s, _, _| (s.external.stats.reloads, s.external.stats.running <= 1, s.external_status().is_none())).unwrap_or_default();
        r.check(
            "F2_CLOSED_TAB_DROPS_THE_RESULT",
            vbig.is_some() && f2.is_some() && f3 == (0, true, true),
            format!("reloads_running_status={f3:?}"),
        );

        // ---- L: a large document (24 MiB, shown) follows its file. Its RSS is measured on the
        //      product binary in a process of its own (docs: performance), not after the scenes above.
        let vbig = open(&weak, cx, &big).await.unwrap_or(ViewId(u64::MAX));
        pause(cx, 500).await;
        let rss0 = rss_mib();
        let _ = weak.update_in(cx, |s, _, _| s.external.stats = Default::default());
        let _ = run_other(cx, "echo tail3 >> big.txt", &root).await;
        let started = Instant::now();
        let (mut peak, mut worst, mut last) = (rss0, 0.0f64, Instant::now());
        let mut l1 = None;
        while started.elapsed() < Duration::from_secs(15) {
            cx.background_executor().timer(Duration::from_millis(5)).await;
            worst = worst.max(last.elapsed().as_secs_f64() * 1e3);
            let (reloads, _) = weak.update_in(cx, |s, _, _| (s.external.stats.reloads, ())).unwrap_or_default();
            peak = peak.max(cx.background_executor().spawn(async { rss_mib() }).await);
            last = Instant::now();
            if reloads > 0 {
                l1.get_or_insert(started.elapsed().as_secs_f64() * 1e3);
                if started.elapsed().as_secs_f64() * 1e3 > l1.unwrap_or(0.0) + 500.0 { break; }
            }
        }
        let commit = weak.update_in(cx, |s, _, _| s.external.stats.max_commit_micros).unwrap_or_default() as f64 / 1e3;
        let same = weak.update_in(cx, |s, _, cx| text_of(s, cx, vbig).ends_with("tail3\n")).unwrap_or_default();
        r.measure("L_24MIB", format!("reload_ms={l1:?} commit_ms={commit:.2} gui_gap_max_ms={worst:.2} rss_before_mib={rss0:.1} rss_peak_mib={peak:.1}"));
        r.check("L1_LARGE_DOCUMENT", l1.is_some() && same && worst <= 100.0, format!("content={same} gui_gap_max={worst:.1}<=100"));

        let mut report = r.lines.join("\n");
        report.push_str(&format!("\nP8_10_1_STATUS={}\n", if r.pass { "PASS" } else { "FAIL" }));
        if !r.pass {
            super::harness::finish(&weak, cx, &state_path, &report, false);
            return;
        }
        // ---- Q: quit while the large file is being read.
        let _ = weak.update_in(cx, |s, _, _| s.external.stats = Default::default());
        let _ = run_other(cx, "echo tail4 >> big.txt", &root).await;
        let _ = wait_for(&weak, cx, |s, _, _| (s.external.stats.inspections >= 1).then_some(())).await;
        let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
        report.push_str(&format!("P8_10_1_QUIT_DURING_READ=REQUESTED\nrequest_unix_ms={at}\n"));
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
