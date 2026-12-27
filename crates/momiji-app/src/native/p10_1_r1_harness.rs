// SPDX-License-Identifier: Apache-2.0
//! Phase 10-1-R1 verification (gui-test only): "Discard & Reload" while the two observers of a
//! file (the periodic look and the check on activation) report in every order.
//!
//! What happens between two lines of one `update_in` cannot be interrupted, and the background
//! looks of the product are held at a gate, so no order here depends on timing. Only the last
//! two scenes let the product look by itself. Every check prints `P10_1_R1_<id>=PASS|FAIL`.

use super::external_sync::test_gate;
use super::*;
use momiji_core::BytePos;
use momiji_storage::{
    DEFAULT_HASH_THRESHOLD_BYTES, DiskLook, ExternalChangeKind, ExternalConflictAction,
    FileFingerprint,
};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

type Weak = gpui::WeakEntity<Shell>;
type Acx = gpui::AsyncWindowContext;
type Cx<'a> = Context<'a, Shell>;

fn capture(path: &Path) -> FileFingerprint {
    FileFingerprint::capture(path, DEFAULT_HASH_THRESHOLD_BYTES).expect("fingerprint")
}

fn text_of(s: &Shell, cx: &Cx, view: ViewId) -> String {
    let app = &s.editor.read(cx).app;
    app.snapshot(view)
        .ok()
        .and_then(|snap| snap.text(BytePos(0)..BytePos(snap.byte_len())).ok())
        .unwrap_or_default()
}

fn edit(s: &mut Shell, cx: &mut Cx, view: ViewId, text: &str) {
    s.editor.update(cx, |ed, _| {
        let args = CommandArgs::Text(text.to_owned());
        let _ = ed.app.dispatch(view, CommandId::ReplaceSelection, args);
    });
}

/// The check on activation answers with this state of the file.
fn activation(
    s: &mut Shell,
    w: &mut Window,
    cx: &mut Cx,
    view: ViewId,
    path: &Path,
    found: Option<FileFingerprint>,
) {
    let app = &s.editor.read(cx).app;
    let document = app.view(view).expect("view").document;
    let origin = app.external_origin(document).expect("origin");
    let kind = if found.is_some() {
        ExternalChangeKind::ContentModified
    } else {
        ExternalChangeKind::Deleted
    };
    let found = (kind, ExternalConflictAction::PreserveBothAndPrompt, found);
    s.external_check_answered(view, path.to_path_buf(), &origin, found, w, cx);
}

/// The periodic look examines the file now.
fn periodic(s: &mut Shell, w: &mut Window, cx: &mut Cx, view: ViewId, path: &Path) {
    let document = s.editor.read(cx).app.view(view).expect("view").document;
    if let Some(mut begun) = s.external_test_begin(document, DiskLook::at(path), cx) {
        begun.run();
        s.external_test_finish(begun, w, cx);
    }
}

fn shown(s: &Shell) -> Option<(u64, Option<FileFingerprint>)> {
    let c = s.phase7.external_conflict.as_ref()?;
    Some((c.conflict_id, c.disk_fingerprint.clone()))
}

fn approve(s: &mut Shell, w: &mut Window, cx: &mut Cx) -> u64 {
    let id = shown(s).expect("a conflict").0;
    s.conflict_action_discard_and_reload(id, w, cx);
    id
}

fn loading(s: &Shell) -> bool {
    !s.pending_diff_loads.is_empty()
}

/// Until `f` answers, for at most 10 seconds (a reload of these files takes a few milliseconds).
async fn wait_for<R>(
    weak: &Weak,
    cx: &mut Acx,
    mut f: impl FnMut(&mut Shell, &mut Window, &mut Cx) -> Option<R>,
) -> Option<R> {
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(10) {
        if let Some(r) = weak.update_in(cx, |s, w, cx| f(s, w, cx)).ok()? {
            return Some(r);
        }
        cx.background_executor()
            .timer(Duration::from_millis(8))
            .await;
    }
    None
}

/// Until the reload has ended, however it ended.
async fn ended(weak: &Weak, cx: &mut Acx) {
    wait_for(weak, cx, |s, w, cx| {
        let _ = s.poll_all_diff_tabs(w, cx);
        (!loading(s)).then_some(())
    })
    .await;
}

async fn shows(weak: &Weak, cx: &mut Acx, view: ViewId, text: &str) -> bool {
    wait_for(weak, cx, |s, w, cx| {
        let _ = s.poll_all_diff_tabs(w, cx);
        (text_of(s, cx, view) == text).then_some(())
    })
    .await
    .is_some()
}

struct Scenes {
    weak: Weak,
    dir: PathBuf,
    lines: String,
    pass: bool,
}

impl Scenes {
    fn check(&mut self, id: &str, ok: bool, detail: String) {
        self.pass &= ok;
        let word = if ok { "PASS" } else { "FAIL" };
        self.lines
            .push_str(&format!("P10_1_R1_{id}={word} {detail}\n"));
        // What was found so far, should a later scene not end.
        let _ = std::fs::write(self.dir.with_file_name("fixture.partial"), &self.lines);
    }

    /// A document with an unsaved edit whose file another program then changed to "disk 1\n".
    async fn changed(&mut self, cx: &mut Acx, name: &str) -> (ViewId, PathBuf) {
        let path = self.dir.join(format!("{name}.txt"));
        std::fs::write(&path, "before\n").expect("file");
        let p = path.clone();
        let _ = self.weak.update_in(cx, |s, w, cx| {
            s.phase7.external_conflict = None;
            s.open_path_in_new_tab(p, None, None, w, cx)
        });
        let view = wait_for(&self.weak, cx, |s, _, cx| {
            let view = s.editor.read(cx).view;
            let at = s.editor.read(cx).app.document_path(view).ok().flatten()?;
            (at == path && s.phase7.external_watchers.contains_key(&view)).then_some(view)
        })
        .await
        .expect("open");
        std::fs::write(&path, "disk 1\n").expect("file");
        let _ = self
            .weak
            .update_in(cx, |s, _, cx| edit(s, cx, view, "edit "));
        (view, path)
    }

    fn now<R>(&self, cx: &mut Acx, f: impl FnOnce(&mut Shell, &mut Window, &mut Cx) -> R) -> R {
        self.weak.update_in(cx, f).expect("window")
    }
}

pub(super) fn run(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    cx.spawn_in(window, async move |weak, cx| {
        let dir = state_path.parent().expect("folder").join("p101r1");
        let _ = std::fs::create_dir_all(&dir);
        let mut t = Scenes {
            weak: weak.clone(),
            dir,
            lines: String::new(),
            pass: true,
        };
        let _ = weak.update_in(cx, |s, _, _| {
            s.isolated = false;
            s.external.set_auto_reload(false);
        });
        test_gate::close();
        reports_of_one_change(&mut t, cx).await;
        changes_during_the_reload(&mut t, cx).await;
        memory_and_banner(&mut t, cx).await;
        an_answer_right_after_a_refused_save(&mut t, cx).await;
        late_looks_and_closed_banners(&mut t, cx).await;
        several_views(&mut t, cx).await;
        test_gate::open();
        let _ = weak.update_in(cx, |s, w, cx| s.start_external_sync(w, cx));
        the_product_by_itself(&mut t, cx).await;
        t.lines.push_str(&format!(
            "P10_1_R1_RELOAD_STATUS={}\n",
            if t.pass { "PASS" } else { "FAIL" }
        ));
        super::harness::finish(&weak, cx, &state_path, &t.lines, t.pass);
    })
    .detach();
}

/// The same change is reported again while its approved reload runs: the reload goes on.
async fn reports_of_one_change(t: &mut Scenes, cx: &mut Acx) {
    for first_periodic in [true, false] {
        let name = if first_periodic { "pa" } else { "ap" };
        let (view, path) = t.changed(cx, &format!("dup-{name}")).await;
        let (same, still) = t.now(cx, |s, w, cx| {
            let fp = capture(&path);
            // Two looks that begin before the click and end after it.
            let document = s.editor.read(cx).app.view(view).expect("view").document;
            let mut late: Vec<_> = (0..2)
                .filter_map(|_| s.external_test_begin(document, DiskLook::at(&path), cx))
                .collect();
            if first_periodic {
                periodic(s, w, cx, view, &path);
            } else {
                activation(s, w, cx, view, &path, Some(fp.clone()));
            }
            let id = approve(s, w, cx);
            // Both observers report again. (No new periodic look begins during a reload.)
            assert_eq!(late.len(), 2);
            while let Some(mut look) = late.pop() {
                activation(s, w, cx, view, &path, Some(fp.clone()));
                look.run();
                s.external_test_finish(look, w, cx);
                s.external_refresh_banner(w, cx);
            }
            (shown(s).map(|c| c.0) == Some(id), loading(s))
        });
        let ok = shows(&t.weak, cx, view, "disk 1\n").await;
        t.check(
            &format!(
                "A1_SAME_CHANGE_AGAIN_KEEPS_THE_RELOAD_{}",
                name.to_uppercase()
            ),
            same && still && ok,
            format!("same_conflict={same} still_loading={still} reloaded={ok}"),
        );
    }
    // The click carries the number of the conflict that was drawn: it must not change under it.
    let (view, path) = t.changed(cx, "click").await;
    let (before, after) = t.now(cx, |s, w, cx| {
        periodic(s, w, cx, view, &path);
        let before = shown(s).map(|c| c.0);
        activation(s, w, cx, view, &path, Some(capture(&path)));
        (before, shown(s).map(|c| c.0))
    });
    t.check(
        "A2_SAME_CHANGE_KEEPS_ITS_NUMBER_BEFORE_THE_CLICK",
        before.is_some() && before == after,
        format!("same={}", before == after),
    );
}

/// Anything really new ends the approval, and the edit stays.
async fn changes_during_the_reload(t: &mut Scenes, cx: &mut Acx) {
    // A new version, seen by an observer while the reload runs.
    let (view, path) = t.changed(cx, "newer").await;
    let (new_number, cancelled) = t.now(cx, |s, w, cx| {
        periodic(s, w, cx, view, &path);
        let id = approve(s, w, cx);
        std::fs::write(&path, "disk 2, longer\n").expect("file");
        activation(s, w, cx, view, &path, Some(capture(&path)));
        (shown(s).is_some_and(|c| c.0 != id), !loading(s))
    });
    ended(&t.weak, cx).await;
    let kept = t.now(cx, |s, _, cx| text_of(s, cx, view)) == "edit before\n";
    t.now(cx, |s, w, cx| {
        approve(s, w, cx);
    });
    let fresh = shows(&t.weak, cx, view, "disk 2, longer\n").await;
    t.check(
        "B1_A_NEW_CHANGE_ENDS_THE_OLD_APPROVAL",
        new_number && cancelled && kept && fresh,
        format!("new_conflict={new_number} cancelled={cancelled} edit_kept={kept} new_approval_reloads={fresh}"),
    );
    // The same, but no observer sees it: the reload itself finds out.
    let (view, path) = t.changed(cx, "unseen").await;
    t.now(cx, |s, w, cx| {
        periodic(s, w, cx, view, &path);
        std::fs::write(&path, "disk 2, longer\n").expect("file");
        approve(s, w, cx);
    });
    ended(&t.weak, cx).await;
    let kept = t.now(cx, |s, _, cx| text_of(s, cx, view)) == "edit before\n";
    t.check(
        "B2_A_CHANGE_NOBODY_REPORTED_IS_NOT_LOADED",
        kept,
        format!("edit_kept={kept}"),
    );
    // Typing during the reload, with and without a report of the same change afterwards.
    for again in [false, true] {
        let (view, path) = t.changed(cx, &format!("typing-{again}")).await;
        t.now(cx, |s, w, cx| {
            periodic(s, w, cx, view, &path);
            approve(s, w, cx);
            edit(s, cx, view, "more ");
            if again {
                activation(s, w, cx, view, &path, Some(capture(&path)));
            }
        });
        ended(&t.weak, cx).await;
        let text = t.now(cx, |s, _, cx| text_of(s, cx, view));
        t.check(
            &format!(
                "B3_TYPING_DURING_THE_RELOAD_IS_KEPT{}",
                if again { "_AND_REPORTED_AGAIN" } else { "" }
            ),
            text == "edit more before\n",
            format!("bytes={}", text.len()),
        );
    }
    // The user cancels.
    let (view, path) = t.changed(cx, "cancel").await;
    let gone = t.now(cx, |s, w, cx| {
        periodic(s, w, cx, view, &path);
        let id = approve(s, w, cx);
        s.conflict_action_cancel(id, cx);
        !loading(s) && shown(s).is_none()
    });
    ended(&t.weak, cx).await;
    let kept = t.now(cx, |s, _, cx| text_of(s, cx, view)) == "edit before\n";
    t.check(
        "B4_CANCEL_ENDS_THE_RELOAD",
        gone && kept,
        format!("gone={gone} edit_kept={kept}"),
    );
    // The file is deleted, or replaced by one of the same bytes.
    for (id, replaced) in [("B5_DELETED", false), ("B6_REPLACED", true)] {
        for seen in [true, false] {
            let (view, path) = t.changed(cx, &format!("{id}-{seen}")).await;
            let new_number = t.now(cx, |s, w, cx| {
                periodic(s, w, cx, view, &path);
                let old = shown(s).expect("conflict").0;
                let other = path.with_extension("new");
                std::fs::write(&other, "disk 1\n").expect("file");
                if replaced {
                    std::fs::rename(&other, &path).expect("replace");
                } else {
                    std::fs::remove_file(&path).expect("delete");
                }
                approve(s, w, cx);
                if seen {
                    let found = replaced.then(|| capture(&path));
                    activation(s, w, cx, view, &path, found);
                }
                shown(s).is_some_and(|c| c.0 != old)
            });
            ended(&t.weak, cx).await;
            let kept = t.now(cx, |s, _, cx| text_of(s, cx, view)) == "edit before\n";
            t.check(
                &format!(
                    "{id}_DURING_THE_RELOAD_KEEPS_THE_EDIT_{}",
                    if seen { "SEEN" } else { "UNSEEN" }
                ),
                kept && new_number == seen,
                format!("edit_kept={kept} new_conflict={new_number}"),
            );
        }
    }
}

/// What the periodic look remembers never puts the banner back to an older state (the cause of
/// the failures of scene B07).
async fn memory_and_banner(t: &mut Scenes, cx: &mut Acx) {
    let (view, path) = t.changed(cx, "memory").await;
    let (bound, stays) = t.now(cx, |s, w, cx| {
        periodic(s, w, cx, view, &path);
        std::fs::write(&path, "disk 2, longer\n").expect("file");
        let now = capture(&path);
        // The activation sees the new version; the periodic look still waits for it to settle.
        activation(s, w, cx, view, &path, Some(now.clone()));
        let bound = shown(s);
        s.external_refresh_banner(w, cx);
        let stays = shown(s) == bound;
        approve(s, w, cx);
        (bound.is_some_and(|c| c.1 == Some(now)), stays)
    });
    let ok = shows(&t.weak, cx, view, "disk 2, longer\n").await;
    t.check(
        "C1_AN_OLD_MEMORY_DOES_NOT_REPLACE_THE_NEW_BANNER",
        bound && stays && ok,
        format!("bound_to_disk={bound} banner_stays={stays} reloaded={ok}"),
    );
    // A refused save raises the banner without a fingerprint and looks for one itself; the older
    // state that is known until then does not stay.
    let (view, path) = t.changed(cx, "refused").await;
    let now = t.now(cx, |s, w, cx| {
        periodic(s, w, cx, view, &path);
        std::fs::write(&path, "disk 2, longer\n").expect("file");
        let kind = ExternalChangeKind::ContentModified;
        s.record_external_conflict_banner(view, path.clone(), kind, None, Some(w), cx);
        s.external_refresh_banner(w, cx);
        capture(&path)
    });
    let bound = wait_for(&t.weak, cx, |s, _, _| (shown(s)?.1? == now).then_some(()))
        .await
        .is_some();
    let stays = t.now(cx, |s, w, cx| {
        let before = shown(s);
        s.external_refresh_banner(w, cx);
        let stays = shown(s) == before;
        approve(s, w, cx);
        stays
    });
    let ok = shows(&t.weak, cx, view, "disk 2, longer\n").await;
    t.check(
        "C2_THE_BANNER_OF_A_REFUSED_SAVE_STAYS_BOUND_TO_THE_DISK",
        bound && stays && ok,
        format!("bound_to_disk={bound} banner_stays={stays} reloaded={ok}"),
    );
}

/// The user answers at once, before the banner of a refused save has read the file itself: what
/// the periodic look knows of the file is used, and the approval still holds for that state only.
async fn an_answer_right_after_a_refused_save(t: &mut Scenes, cx: &mut Acx) {
    for changed in [false, true] {
        let (view, path) = t.changed(cx, &format!("at-once-{changed}")).await;
        let begun = t.now(cx, |s, w, cx| {
            periodic(s, w, cx, view, &path);
            if changed {
                std::fs::write(&path, "disk 2, longer\n").expect("file");
            }
            let kind = ExternalChangeKind::ContentModified;
            s.record_external_conflict_banner(view, path.clone(), kind, None, Some(w), cx);
            approve(s, w, cx);
            loading(s)
        });
        ended(&t.weak, cx).await;
        let text = t.now(cx, |s, _, cx| text_of(s, cx, view));
        let first = if changed { "edit before\n" } else { "disk 1\n" };
        // A changed file: the banner moves on to the new state, and that can be approved.
        let mut again = true;
        if changed {
            let now = capture(&path);
            again = wait_for(&t.weak, cx, |s, _, _| (shown(s)?.1? == now).then_some(()))
                .await
                .is_some();
            t.now(cx, |s, w, cx| {
                approve(s, w, cx);
            });
            again &= shows(&t.weak, cx, view, "disk 2, longer\n").await;
        }
        t.check(
            &format!(
                "C5_AN_ANSWER_RIGHT_AFTER_A_REFUSED_SAVE_{}",
                if changed { "FILE_CHANGED" } else { "SAME_FILE" }
            ),
            begun && text == first && again,
            format!(
                "reload_begun={begun} text_as_expected={} new_state_reloads={again}",
                text == first
            ),
        );
    }
}

/// More of the memory: a look that ends late, and what the user closed.
async fn late_looks_and_closed_banners(t: &mut Scenes, cx: &mut Acx) {
    // The look read the old version before the activation showed the new one, and ends after it.
    let (view, path) = t.changed(cx, "late").await;
    let stays = t.now(cx, |s, w, cx| {
        let document = s.editor.read(cx).app.view(view).expect("view").document;
        let mut look = s
            .external_test_begin(document, DiskLook::at(&path), cx)
            .expect("look");
        look.run();
        std::fs::write(&path, "disk 2, longer\n").expect("file");
        activation(s, w, cx, view, &path, Some(capture(&path)));
        let bound = shown(s);
        s.external_test_finish(look, w, cx);
        let stays = bound.is_some() && shown(s) == bound;
        approve(s, w, cx);
        stays
    });
    let ok = shows(&t.weak, cx, view, "disk 2, longer\n").await;
    t.check(
        "C3_A_LOOK_THAT_ENDS_LATE_DOES_NOT_REPLACE_THE_NEW_BANNER",
        stays && ok,
        format!("banner_stays={stays} reloaded={ok}"),
    );
    // The user closes the banner of a change; then the file is deleted: that is asked about,
    // also after a look at another tab.
    let (other, _) = t.changed(cx, "closed-other").await;
    let (view, path) = t.changed(cx, "closed").await;
    let (closed, asked, again) = t.now(cx, |s, w, cx| {
        periodic(s, w, cx, view, &path);
        let id = shown(s).expect("conflict").0;
        s.conflict_action_keep_edits(id, cx);
        s.external_refresh_banner(w, cx);
        let closed = shown(s).is_none();
        std::fs::remove_file(&path).expect("delete");
        activation(s, w, cx, view, &path, None);
        periodic(s, w, cx, view, &path);
        let deleted = |s: &Shell| {
            let c = s.phase7.external_conflict.as_ref();
            c.is_some_and(|c| c.view == view && c.kind == ExternalChangeKind::Deleted)
        };
        let asked = deleted(s);
        for v in [other, view] {
            let index = s.tabs.iter().position(|tab| tab.view == v).expect("tab");
            s.activate_tab(index, w, cx);
        }
        (closed, asked, deleted(s))
    });
    t.check(
        "C4_A_CLOSED_BANNER_DOES_NOT_CLOSE_THE_NEXT_KIND_OF_CHANGE",
        closed && asked && again,
        format!("closed={closed} asked={asked} after_another_tab={again}"),
    );
}

async fn several_views(t: &mut Scenes, cx: &mut Acx) {
    use super::diff_panel::CompareSourceChoice;
    let (view, path) = t.changed(cx, "views").await;
    let other = t.dir.join("views-other.txt");
    std::fs::write(&other, "other\n").expect("file");
    let _ = t.weak.update_in(cx, |s, w, cx| {
        s.open_diff_from_choices(
            CompareSourceChoice::OpenTab(s.active),
            CompareSourceChoice::File(Some(other.clone())),
            Default::default(),
            w,
            cx,
        );
    });
    let pane = wait_for(&t.weak, cx, |s, w, cx| {
        let _ = s.poll_all_diff_tabs(w, cx);
        let document = s.editor.read(cx).app.view(view).ok()?.document;
        let panes = s.diff_tabs.values().flat_map(|d| {
            use super::diff_panel::DiffPaneSide::{Left, Right};
            [d.side_view(Left), d.side_view(Right)]
        });
        let app = &s.editor.read(cx).app;
        panes
            .flatten()
            .find(|v| *v != view && app.view(*v).is_ok_and(|e| e.document == document))
    })
    .await;
    let Some(pane) = pane else {
        t.check("D1_COMPARISON", false, "no comparison".into());
        return;
    };
    ended(&t.weak, cx).await;
    let (same, still) = t.now(cx, |s, w, cx| {
        activation(s, w, cx, view, &path, Some(capture(&path)));
        let id = approve(s, w, cx);
        // The comparison pane of the same document reports the same change.
        activation(s, w, cx, pane, &path, Some(capture(&path)));
        (shown(s).map(|c| c.0) == Some(id), loading(s))
    });
    let both = shows(&t.weak, cx, view, "disk 1\n").await
        && t.now(cx, |s, _, cx| text_of(s, cx, pane)) == "disk 1\n";
    t.check(
        "D1_A_REPORT_FROM_THE_COMPARISON_KEEPS_THE_RELOAD",
        same && still && both,
        format!("same_conflict={same} still_loading={still} both_views={both}"),
    );
    // One more view of the document than the user approved for: asked again.
    let (view, path) = t.changed(cx, "one-more-view").await;
    let (new_number, cancelled) = t.now(cx, |s, w, cx| {
        activation(s, w, cx, view, &path, Some(capture(&path)));
        let id = approve(s, w, cx);
        s.editor.update(cx, |ed, _| {
            let document = ed.app.view(view).expect("view").document;
            let _ = ed.app.add_view(document, crate::Mode::Text);
        });
        activation(s, w, cx, view, &path, Some(capture(&path)));
        (shown(s).is_some_and(|c| c.0 != id), !loading(s))
    });
    ended(&t.weak, cx).await;
    let kept = t.now(cx, |s, _, cx| text_of(s, cx, view)) == "edit before\n";
    t.check(
        "D2_ANOTHER_VIEW_NEEDS_A_NEW_APPROVAL",
        new_number && cancelled && kept,
        format!("new_conflict={new_number} cancelled={cancelled} edit_kept={kept}"),
    );
}

/// The product's own observers, with another program that goes on writing.
async fn the_product_by_itself(t: &mut Scenes, cx: &mut Acx) {
    // Two observations whose order is not known: the periodic look has the last word.
    let (view, path) = t.changed(cx, "heals").await;
    let now = t.now(cx, |s, w, cx| {
        let old = capture(&path);
        std::fs::write(&path, "disk 2, longer\n").expect("file");
        periodic(s, w, cx, view, &path);
        activation(s, w, cx, view, &path, Some(old));
        capture(&path)
    });
    let healed = wait_for(&t.weak, cx, |s, _, _| {
        (shown(s)?.1.as_ref() == Some(&now)).then_some(())
    })
    .await
    .is_some();
    t.check(
        "E1_A_LATE_OLD_ANSWER_IS_CORRECTED",
        healed,
        format!("healed={healed}"),
    );
    // An agent writes 40 versions. Every time a conflict with a fingerprint is shown the user
    // approves it. Only what was approved may ever appear, and the last version in the end.
    let (view, path) = t.changed(cx, "agent").await;
    let version = |n: usize| format!("agent {n} {}\n", "x".repeat(n));
    let writer = {
        let path = path.clone();
        cx.background_executor().spawn(async move {
            for n in 1..=40 {
                std::fs::write(&path, version(n)).expect("file");
                std::thread::sleep(Duration::from_millis(50));
            }
        })
    };
    let (mut approved, mut wrong, mut last) = (vec!["edit before\n".to_owned()], 0, 0);
    let (started, last_text) = (Instant::now(), version(40));
    let mut done = false;
    while !done && started.elapsed() < Duration::from_secs(40) {
        done = t.now(cx, |s, w, cx| {
            let _ = s.poll_all_diff_tabs(w, cx);
            let text = text_of(s, cx, view);
            wrong += usize::from(!approved.contains(&text));
            if let Some((id, Some(fp))) = shown(s)
                && id != last
                && !loading(s)
            {
                last = id;
                approved.extend(
                    (0..=40)
                        .map(version)
                        .filter(|v| fp.sha256 == Some(momiji_storage::sha256_bytes(v.as_bytes()))),
                );
                s.conflict_action_discard_and_reload(id, w, cx);
            } else if shown(s).is_none() && !loading(s) {
                s.check_external(w, cx);
            }
            text == last_text
        });
        cx.background_executor()
            .timer(Duration::from_millis(8))
            .await;
    }
    writer.await;
    t.check(
        "E2_CONTINUOUS_CHANGES_ONLY_APPROVED_TEXTS_AND_THE_LAST_ONE",
        done && wrong == 0,
        format!(
            "last_version={done} approvals={} wrong_texts={wrong}",
            approved.len() - 1
        ),
    );
}
