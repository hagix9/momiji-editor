// SPDX-License-Identifier: Apache-2.0
//! Phase 10-1 verification (gui-test only): a document that was saved must not come back as a
//! recovery candidate, and a draft that is needed must stay.
//!
//! `p101-gates` runs in one process. The writer of a private draft is stopped at a fixed place
//! (`wait_at_draft_gate`), so that the order of events does not depend on timing.
//! `p101-step:<...>` is one start of the application on a data folder that several starts
//! share; `scripts/recovery-restart-check.py` runs the starts and compares the files.

use super::*;
use crate::storage::{
    SavePrepGate, clear_save_stage_gate, release_save_stage_gate, set_save_prep_gate,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

type Weak = gpui::WeakEntity<Shell>;
type Cx = gpui::AsyncWindowContext;

static DRAFT_HOLD: AtomicBool = AtomicBool::new(false);
static DRAFT_ENTERED: AtomicUsize = AtomicUsize::new(0);

/// Called by the writer of a periodic draft after its first chunk.
pub(super) fn wait_at_draft_gate() {
    if !DRAFT_HOLD.load(Ordering::SeqCst) {
        return;
    }
    DRAFT_ENTERED.fetch_add(1, Ordering::SeqCst);
    let limit = Instant::now() + Duration::from_secs(60);
    while DRAFT_HOLD.load(Ordering::SeqCst) && Instant::now() < limit {
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn hold_drafts(on: bool) {
    if on {
        DRAFT_ENTERED.store(0, Ordering::SeqCst);
    }
    DRAFT_HOLD.store(on, Ordering::SeqCst);
}

async fn sleep_ms(cx: &mut Cx, ms: u64) {
    cx.background_executor()
        .timer(Duration::from_millis(ms))
        .await;
}

async fn until(cx: &mut Cx, secs: u64, mut pred: impl FnMut(&mut Cx) -> bool) -> bool {
    let limit = Instant::now() + Duration::from_secs(secs);
    loop {
        if pred(cx) {
            return true;
        }
        if Instant::now() >= limit {
            return false;
        }
        sleep_ms(cx, 10).await;
    }
}

fn view_of(shell: &Shell, path: &Path, cx: &gpui::App) -> Option<ViewId> {
    let app = &shell.editor.read(cx).app;
    shell
        .tabs
        .iter()
        .map(|t| t.view)
        .find(|v| app.file_info(*v).ok().and_then(|i| i.path).as_deref() == Some(path))
}

async fn open(weak: &Weak, cx: &mut Cx, path: &Path) -> Option<ViewId> {
    let p = path.to_path_buf();
    weak.update_in(cx, |s, w, cx| s.open_path_in_new_tab(p, None, None, w, cx))
        .ok()?;
    let found = |cx: &mut Cx| weak.update(cx, |s, cx| view_of(s, path, cx)).ok().flatten();
    until(cx, 60, |cx| found(cx).is_some()).await;
    found(cx)
}

fn view_at(weak: &Weak, cx: &mut Cx, path: &Path) -> Option<ViewId> {
    weak.update(cx, |s, cx| view_of(s, path, cx)).ok().flatten()
}

fn insert(weak: &Weak, cx: &mut Cx, view: ViewId, text: &str) {
    let _ = weak.update(cx, |s, cx| {
        s.editor.update(cx, |ed, _| {
            let _ = ed.app.dispatch(
                view,
                CommandId::ReplaceSelection,
                CommandArgs::Text(text.to_owned()),
            );
        })
    });
}

fn state(weak: &Weak, cx: &mut Cx, view: ViewId) -> Option<crate::ViewState> {
    weak.update(cx, |s, cx| s.editor.read(cx).app.view_state(view).ok())
        .ok()
        .flatten()
}

fn clean(weak: &Weak, cx: &mut Cx, view: ViewId) -> bool {
    state(weak, cx, view).is_some_and(|s| !s.dirty && s.save == SaveStatus::Saved)
}

fn doc_id(weak: &Weak, cx: &mut Cx, view: ViewId) -> Option<String> {
    let doc = state(weak, cx, view)?.document;
    weak.update(cx, |s, _| s.phase7.doc_ids.get(&doc).cloned())
        .ok()
        .flatten()
}

fn autosave(weak: &Weak, cx: &mut Cx) {
    let _ = weak.update_in(cx, |s, w, cx| s.trigger_private_autosave(w, cx));
}

fn save(weak: &Weak, cx: &mut Cx, view: ViewId, path: Option<PathBuf>) {
    let _ = weak.update_in(cx, |s, w, cx| s.begin_save(view, path, w, cx));
}

async fn writer_idle(weak: &Weak, cx: &mut Cx) -> bool {
    until(cx, 60, |cx| {
        weak.update(cx, |s, _| {
            !s.phase7.autosave_in_flight.load(Ordering::Acquire)
        })
        .unwrap_or(false)
    })
    .await
}

/// What the next start would offer for one document: (candidates, their texts).
fn offered(weak: &Weak, cx: &mut Cx, id: Option<&str>) -> Vec<String> {
    weak.update(cx, |s, _| {
        let Some(store) = s.phase7.recovery.clone() else {
            return vec!["no store".to_owned()];
        };
        store
            .scan_recovery_candidates()
            .unwrap_or_default()
            .into_iter()
            .filter(|c| c.meta.as_ref().map(|m| m.doc_id.as_str()) == id)
            .map(|c| String::from_utf8_lossy(&c.recovered_content.unwrap_or_default()).into_owned())
            .collect()
    })
    .unwrap_or_default()
}

/// Edits, then stops the writer of the draft of that edit.
async fn edit_and_hold(weak: &Weak, cx: &mut Cx, view: ViewId, text: &str) -> bool {
    insert(weak, cx, view, text);
    hold_drafts(true);
    autosave(weak, cx);
    until(cx, 20, |_| DRAFT_ENTERED.load(Ordering::SeqCst) > 0).await
}

pub(super) fn run_gates(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    let dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    cx.spawn_in(window, async move |weak, cx| {
        sleep_ms(cx, 200).await;
        let _ = weak.update_in(cx, |s, _, _| s.isolated = false);
        let mut lines = String::new();
        let mut all = true;
        let mut check = |name: &str, ok: bool, detail: String| {
            all &= ok;
            lines.push_str(&format!(
                "P10_1_{name}={} ({detail})\n",
                if ok { "PASS" } else { "FAIL" }
            ));
        };
        let file = |name: &str, text: &str| {
            let p = dir.join(name);
            let _ = std::fs::write(&p, text);
            p
        };

        // R05 / R15: the save ends while the draft of the same edit is still being written.
        let p = file("p101_late.txt", "A\n");
        if let Some(v) = open(&weak, cx, &p).await {
            let held = edit_and_hold(&weak, cx, v, "late ").await;
            save(&weak, cx, v, None);
            let saved = until(cx, 20, |cx| clean(&weak, cx, v)).await;
            sleep_ms(cx, 300).await;
            hold_drafts(false);
            writer_idle(&weak, cx).await;
            let id = doc_id(&weak, cx, v);
            let left = offered(&weak, cx, id.as_deref());
            let disk = std::fs::read_to_string(&p).unwrap_or_default();
            check(
                "R05_SAVE_DURING_A_DRAFT_LEAVES_NO_CANDIDATE",
                held && saved && left.is_empty() && disk == "late A\n",
                format!("held:{held},saved:{saved},offered:{}", left.len()),
            );
        }
        // R06: the same, and the quit comes while the draft is still being written.
        let p = file("p101_quit.txt", "B\n");
        if let Some(v) = open(&weak, cx, &p).await {
            let held = edit_and_hold(&weak, cx, v, "quit ").await;
            save(&weak, cx, v, None);
            let saved = until(cx, 20, |cx| clean(&weak, cx, v)).await;
            let started = Instant::now();
            let quit = weak
                .update_in(cx, |s, w, cx| s.persist_recovery_for_quit(w, cx).is_ok())
                .unwrap_or(false);
            let waited = started.elapsed().as_millis();
            hold_drafts(false);
            writer_idle(&weak, cx).await;
            let id = doc_id(&weak, cx, v);
            let left = offered(&weak, cx, id.as_deref());
            check(
                "R06_QUIT_DURING_A_DRAFT_LEAVES_NO_CANDIDATE",
                held && saved && quit && left.is_empty() && waited <= 1500,
                format!(
                    "held:{held},saved:{saved},quit:{quit},waited_ms:{waited},offered:{}",
                    left.len()
                ),
            );
        }
        // The same with an edit that is not saved: its content must be offered.
        let p = file("p101_dirty.txt", "C\n");
        if let Some(v) = open(&weak, cx, &p).await {
            let held = edit_and_hold(&weak, cx, v, "one ").await;
            insert(&weak, cx, v, "two ");
            let quit = weak
                .update_in(cx, |s, w, cx| s.persist_recovery_for_quit(w, cx).is_ok())
                .unwrap_or(false);
            hold_drafts(false);
            writer_idle(&weak, cx).await;
            let id = doc_id(&weak, cx, v);
            let left = offered(&weak, cx, id.as_deref());
            check(
                "R10_UNSAVED_EDITS_ARE_KEPT_AT_QUIT",
                held && quit && left.iter().any(|t| t == "one two C\n"),
                format!("held:{held},quit:{quit},offered:{}", left.len()),
            );
        }
        // R07: an edit made after the save began keeps its draft.
        let p = file("p101_more.txt", "D\n");
        if let Some(v) = open(&weak, cx, &p).await {
            insert(&weak, cx, v, "first ");
            set_save_prep_gate(SavePrepGate::PendingCommit, true, Some(p.clone()));
            save(&weak, cx, v, None);
            let entered = until(cx, 20, |_| crate::storage::save_stage_gate_entered() > 0).await;
            insert(&weak, cx, v, "more ");
            autosave(&weak, cx);
            let written = until(cx, 20, |cx| {
                let Some(st) = state(&weak, cx, v) else {
                    return false;
                };
                weak.update(cx, |s, _| {
                    s.phase7.last_autosaved_revisions.get(&st.document).copied()
                        == Some(st.revision)
                })
                .unwrap_or(false)
            })
            .await;
            release_save_stage_gate();
            let saved = until(cx, 20, |cx| {
                state(&weak, cx, v).is_some_and(|s| s.save == SaveStatus::Saved)
            })
            .await;
            clear_save_stage_gate();
            sleep_ms(cx, 500).await;
            let id = doc_id(&weak, cx, v);
            let left = offered(&weak, cx, id.as_deref());
            let dirty = state(&weak, cx, v).is_some_and(|s| s.dirty);
            let disk = std::fs::read_to_string(&p).unwrap_or_default();
            check(
                "R07_AN_EDIT_DURING_THE_SAVE_KEEPS_ITS_DRAFT",
                entered
                    && written
                    && saved
                    && dirty
                    && disk == "first D\n"
                    && left == ["first more D\n"],
                format!(
                    "entered:{entered},written:{written},saved:{saved},dirty:{dirty},offered:{}",
                    left.len()
                ),
            );
        }
        // The file of a saved document disappears: the same revision needs a draft again.
        let p = file("p101_gone.txt", "E\n");
        if let Some(v) = open(&weak, cx, &p).await {
            insert(&weak, cx, v, "gone ");
            save(&weak, cx, v, None);
            let saved = until(cx, 20, |cx| clean(&weak, cx, v)).await;
            sleep_ms(cx, 500).await;
            let _ = std::fs::remove_file(&p);
            let _ = weak.update(cx, |s, cx| {
                let doc = s.editor.read(cx).app.view(v).map(|e| e.document);
                if let Ok(doc) = doc {
                    let _ = s
                        .editor
                        .update(cx, |ed, _| ed.app.external_mark_missing(doc));
                    s.phase7.last_autosaved_revisions.remove(&doc);
                }
            });
            autosave(&weak, cx);
            writer_idle(&weak, cx).await;
            let id = doc_id(&weak, cx, v);
            let left = offered(&weak, cx, id.as_deref());
            check(
                "R12_A_FILE_GONE_AFTER_THE_SAVE_GETS_A_DRAFT",
                saved && left == ["gone E\n"],
                format!("saved:{saved},offered:{}", left.len()),
            );
        }
        // R08: a failed save keeps the text.
        let p = file("p101_fail.txt", "F\n");
        if let Some(v) = open(&weak, cx, &p).await {
            insert(&weak, cx, v, "fail ");
            let _ = std::fs::write(&p, "changed outside\n");
            save(&weak, cx, v, None);
            let ended = until(cx, 20, |cx| {
                state(&weak, cx, v).is_some_and(|s| {
                    s.dirty && s.save != SaveStatus::InProgress && s.save != SaveStatus::Ready
                })
            })
            .await;
            let quit = weak
                .update_in(cx, |s, w, cx| s.persist_recovery_for_quit(w, cx).is_ok())
                .unwrap_or(false);
            let id = doc_id(&weak, cx, v);
            let left = offered(&weak, cx, id.as_deref());
            let disk = std::fs::read_to_string(&p).unwrap_or_default();
            check(
                "R08_A_FAILED_SAVE_KEEPS_THE_TEXT",
                ended
                    && quit
                    && disk == "changed outside\n"
                    && left.iter().any(|t| t == "fail F\n"),
                format!("ended:{ended},quit:{quit},offered:{}", left.len()),
            );
        }
        // The same document: "discard and reload" gives up its text, also the failed journal.
        if let Some(v) = view_at(&weak, cx, &p) {
            let ready = until(cx, 20, |cx| {
                weak.update_in(cx, |s, w, cx| {
                    s.external_look_now(w, cx);
                    s.phase7
                        .external_conflict
                        .as_ref()
                        .is_some_and(|c| c.view == v && c.disk_fingerprint.is_some())
                })
                .unwrap_or(false)
            })
            .await;
            let _ = weak.update_in(cx, |s, w, cx| {
                if let Some(id) = s.phase7.external_conflict.as_ref().map(|c| c.conflict_id) {
                    s.conflict_action_discard_and_reload(id, w, cx);
                }
            });
            let reloaded = until(cx, 20, |cx| state(&weak, cx, v).is_some_and(|s| !s.dirty)).await;
            sleep_ms(cx, 500).await;
            let id = doc_id(&weak, cx, v);
            let left = offered(&weak, cx, id.as_deref());
            check(
                "R08_DISCARD_AND_RELOAD_AFTER_A_FAILED_SAVE_LEAVES_NO_CANDIDATE",
                ready && reloaded && left.is_empty(),
                format!("ready:{ready},reloaded:{reloaded},offered:{}", left.len()),
            );
        }
        // A new document saved for the first time: its draft had no path.
        let _ = weak.update_in(cx, |s, w, cx| s.new_tab(w, cx));
        let v = weak.update(cx, |s, _| s.tabs[s.active].view).ok();
        if let Some(v) = v {
            let held = edit_and_hold(&weak, cx, v, "new document\n").await;
            hold_drafts(false);
            writer_idle(&weak, cx).await;
            let id = doc_id(&weak, cx, v);
            let before = offered(&weak, cx, id.as_deref()).len();
            let p = dir.join("p101_new.txt");
            save(&weak, cx, v, Some(p.clone()));
            let saved = until(cx, 20, |cx| clean(&weak, cx, v)).await;
            sleep_ms(cx, 500).await;
            let left = offered(&weak, cx, id.as_deref());
            check(
                "R11_FIRST_SAVE_OF_A_NEW_DOCUMENT_LEAVES_NO_CANDIDATE",
                held && before == 1 && saved && p.exists() && left.is_empty(),
                format!(
                    "held:{held},before:{before},saved:{saved},offered:{}",
                    left.len()
                ),
            );
        }
        // A comparison side whose draft is newer than the stored session waits for the user.
        let waits = weak
            .update(cx, |s, _| {
                let Some(store) = s.phase7.recovery.clone() else {
                    return false;
                };
                let _ = store.write_autosave_detailed(
                    "d_4_5_6",
                    1,
                    None,
                    None,
                    momiji_storage::Encoding::Utf8,
                    false,
                    momiji_storage::LineEnding::Lf,
                    1,
                    b"not seen yet\n",
                );
                let side = |id: &str| momiji_storage::SessionDiffSide {
                    doc_id: Some(id.to_owned()),
                    path: Some(dir.join("p101_side.txt")),
                    recovery_doc_id: None,
                    read_only: false,
                };
                s.phase7.pending_recovery = store.scan_recovery_candidates().unwrap_or_default();
                let result = s.diff_side_needs_recovery(&side("d_4_5_6"))
                    && !s.diff_side_needs_recovery(&side("d_7_8_9"));
                s.phase7.pending_recovery.clear();
                let _ = store.discard_candidate("d_4_5_6", 1);
                result
            })
            .unwrap_or(false);
        check(
            "R10_A_COMPARISON_SIDE_WAITS_FOR_ITS_DRAFT",
            waits,
            format!("waits:{waits}"),
        );
        // Recovered into a comparison whose other file is gone: the text is shown nowhere then,
        // and nobody gave it up.
        let started = weak
            .update_in(cx, |s, w, cx| {
                let Some(store) = s.phase7.recovery.clone() else {
                    return false;
                };
                let _ = store.write_autosave_detailed(
                    "d_8_8_8",
                    1,
                    None,
                    None,
                    momiji_storage::Encoding::Utf8,
                    false,
                    momiji_storage::LineEnding::Lf,
                    1,
                    b"only in a comparison\n",
                );
                let side =
                    |id: Option<&str>, path: Option<PathBuf>| momiji_storage::SessionDiffSide {
                        doc_id: id.map(str::to_owned),
                        path,
                        recovery_doc_id: id.map(str::to_owned),
                        read_only: false,
                    };
                let mut found = store.scan_recovery_candidates().unwrap_or_default();
                found.retain(|c| c.meta.as_ref().is_some_and(|m| m.doc_id == "d_8_8_8"));
                s.phase7.pending_recovery = found;
                s.phase7.pending_recovery_diff_tabs.push(
                    super::phase7_runtime::DeferredRecoveryDiffTab {
                        slot_id: u64::MAX,
                        tab: momiji_storage::SessionDiffTab {
                            tab_index: 0,
                            left: side(Some("d_8_8_8"), None),
                            right: side(None, Some(dir.join("p101_no_such_file.txt"))),
                            options_bits: 0,
                            swapped: false,
                            active_pane_right: false,
                            sync_scroll: true,
                            split_ratio_pct: 50,
                            visual_top_row: 0,
                        },
                    },
                );
                s.restore_recovery_candidate(0, w, cx);
                !s.pending_diff_pairs.is_empty()
            })
            .unwrap_or(false);
        let given_up = until(cx, 20, |cx| {
            weak.update(cx, |s, _| s.pending_diff_pairs.is_empty())
                .unwrap_or(false)
        })
        .await;
        let shown = weak
            .update(cx, |s, cx| {
                let app = &s.editor.read(cx).app;
                s.phase7
                    .restored_doc_map
                    .get("d_8_8_8")
                    .map_or(0, |d| app.document_view_count(*d))
            })
            .unwrap_or(9);
        autosave(&weak, cx);
        writer_idle(&weak, cx).await;
        let quit = weak
            .update_in(cx, |s, w, cx| s.persist_recovery_for_quit(w, cx).is_ok())
            .unwrap_or(false);
        sleep_ms(cx, 500).await;
        let left = offered(&weak, cx, Some("d_8_8_8"));
        check(
            "R10_A_RESTORED_TEXT_SHOWN_NOWHERE_IS_KEPT",
            started && given_up && shown == 0 && quit && left == ["only in a comparison\n"],
            format!(
                "started:{started},given_up:{given_up},views:{shown},quit:{quit},offered:{}",
                left.len()
            ),
        );
        // Undone, opened again in another encoding (its revisions start again at 0) and edited
        // up to the number of the old draft: the quit must not take the old draft for the new.
        let p = file("p101_encoding.txt", "H\n");
        if let Some(v) = open(&weak, cx, &p).await {
            insert(&weak, cx, v, "old ");
            autosave(&weak, cx);
            let written = writer_idle(&weak, cx).await;
            let _ = weak.update(cx, |s, cx| {
                s.editor.update(cx, |ed, _| {
                    let _ = ed.app.dispatch(v, CommandId::Undo, CommandArgs::None);
                })
            });
            let undone = until(cx, 5, |cx| state(&weak, cx, v).is_some_and(|s| !s.dirty)).await;
            let before = state(&weak, cx, v).map(|s| s.revision);
            super::set_encoding_prompt_answer(Some(4)); // Shift_JIS
            let _ = weak.update_in(cx, |s, w, cx| s.choose_encoding(w, cx));
            let reopened = until(cx, 20, |cx| {
                state(&weak, cx, v).is_some_and(|s| {
                    Some(s.revision.document_id()) != before.map(|r| r.document_id())
                })
            })
            .await;
            super::set_encoding_prompt_answer(None);
            insert(&weak, cx, v, "new ");
            let quit = weak
                .update_in(cx, |s, w, cx| s.persist_recovery_for_quit(w, cx).is_ok())
                .unwrap_or(false);
            let id = doc_id(&weak, cx, v);
            let left = offered(&weak, cx, id.as_deref());
            check(
                "R10_AN_EDIT_AFTER_OPENING_IN_ANOTHER_ENCODING_IS_KEPT",
                written && undone && reopened && quit && left == ["new H\n"],
                format!(
                    "written:{written},undone:{undone},reopened:{reopened},quit:{quit},offered:{}",
                    left.len()
                ),
            );
        }
        // Recovered, edited and saved: the drafts of the earlier start have higher revisions.
        // `unseen`: a newer text with a lower number (an earlier version could write that) is
        // not in the restored text, so it must stay.
        for (id, unseen) in [("d_1_2_3", false), ("d_1_2_4", true)] {
            let p = file(&format!("p101_{id}.txt"), "G\n");
            let sha = momiji_storage::sha256_hex(b"G\n");
            let first = if unseen {
                (1, 60, "unseen G\n")
            } else {
                (1, 40, "older G\n")
            };
            let made = weak
                .update_in(cx, |s, w, cx| {
                    let Some(store) = s.phase7.recovery.clone() else {
                        return false;
                    };
                    for (generation, rev, text) in [first, (2, 50, "newer G\n")] {
                        let _ = store.write_autosave_detailed(
                            id,
                            generation,
                            Some(&p),
                            Some(&sha),
                            momiji_storage::Encoding::Utf8,
                            false,
                            momiji_storage::LineEnding::Lf,
                            rev,
                            text.as_bytes(),
                        );
                    }
                    let mut found = store.scan_recovery_candidates().unwrap_or_default();
                    found.retain(|c| c.meta.as_ref().is_some_and(|m| m.doc_id == id));
                    let n = found.len();
                    s.phase7.pending_recovery = found;
                    s.restore_recovery_candidate(0, w, cx);
                    n == 2
                })
                .unwrap_or(false);
            let Ok(v) = weak.update(cx, |s, _| s.tabs[s.active].view) else {
                continue;
            };
            let kept = offered(&weak, cx, Some(id)).len();
            insert(&weak, cx, v, "again ");
            let target = dir.join(format!("p101_{id}_as.txt"));
            save(&weak, cx, v, Some(target.clone()));
            let saved = until(cx, 20, |cx| clean(&weak, cx, v)).await;
            sleep_ms(cx, 500).await;
            let left = offered(&weak, cx, Some(id));
            let disk = std::fs::read_to_string(&target).unwrap_or_default();
            let expected: &[&str] = if unseen { &["unseen G\n"] } else { &[] };
            check(
                if unseen {
                    "R16_A_NEWER_TEXT_NOT_SHOWN_AT_THE_RESTORE_STAYS"
                } else {
                    "R16_RECOVERED_THEN_SAVED_LEAVES_NO_CANDIDATE"
                },
                made && kept == 2 && saved && disk == "again newer G\n" && left == expected,
                format!(
                    "made:{made},kept_before_save:{kept},saved:{saved},offered:{}",
                    left.len()
                ),
            );
        }
        lines.push_str(&format!(
            "P10_1_GATES_STATUS={}\n",
            if all { "PASS" } else { "FAIL" }
        ));
        let _ = std::fs::write(&state_path, lines);
        let _ = cx.update(|_, cx| cx.quit());
        if !all {
            std::process::exit(1);
        }
    })
    .detach();
}

/// One start of the application. `spec` is `<action>[+<action>...]`; the documents are the
/// files `doc-*` beside the report. Actions: `restore` (the session of the last start), `recover`
/// (take the first candidate and save it as `doc-recovered.txt`), `open`,
/// `edit`, `draft` (start the periodic draft, do not wait), `drafted` (start it and wait), `save`
/// (wait for its end), `savestart` (do not wait), `quit` (the real quit, answer: quit), `kill`
/// (end the process at once), `report`.
pub(super) fn run_step(
    spec: String,
    state_path: PathBuf,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    let dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    cx.spawn_in(window, async move |weak, cx| {
        sleep_ms(cx, 200).await;
        let _ = weak.update_in(cx, |s, _, _| s.isolated = false);
        let mut docs: Vec<PathBuf> = std::fs::read_dir(&dir)
            .map(|d| d.flatten().map(|e| e.path()).collect())
            .unwrap_or_default();
        docs.retain(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("doc-"))
        });
        docs.sort();
        let mut out = String::new();
        let views = |cx: &mut Cx| -> Vec<ViewId> {
            weak.update(cx, |s, cx| {
                docs.iter().filter_map(|p| view_of(s, p, cx)).collect()
            })
            .unwrap_or_default()
        };
        for action in spec.split('+') {
            let began = Instant::now();
            match action {
                "restore" => {
                    let _ =
                        weak.update_in(cx, |s, w, cx| s.restore_phase7_session_on_startup(w, cx));
                    until(cx, 60, |cx| {
                        weak.update(cx, |s, _| {
                            let waiting = s.phase7.pending_recovery_normal_slots.len();
                            s.tabs
                                .iter()
                                .filter(|t| t.restore_slot_id.is_some())
                                .count()
                                <= waiting
                        })
                        .unwrap_or(false)
                    })
                    .await;
                }
                "open" => {
                    for p in &docs {
                        let _ = open(&weak, cx, p).await;
                    }
                }
                "edit" => {
                    for v in views(cx) {
                        insert(&weak, cx, v, "編集 ");
                    }
                }
                "draft" => autosave(&weak, cx),
                "drafted" => {
                    autosave(&weak, cx);
                    writer_idle(&weak, cx).await;
                }
                "save" | "savestart" => {
                    let all = views(cx);
                    for v in &all {
                        save(&weak, cx, *v, None);
                    }
                    if action == "save" {
                        until(cx, 120, |cx| all.iter().all(|v| clean(&weak, cx, *v))).await;
                    }
                }
                "recover" => {
                    // The first candidate offered at this start, then Save As beside the others.
                    let view = weak
                        .update_in(cx, |s, w, cx| {
                            s.restore_recovery_candidate(0, w, cx);
                            s.tabs[s.active].view
                        })
                        .ok();
                    if let Some(v) = view {
                        save(&weak, cx, v, Some(dir.join("doc-recovered.txt")));
                        until(cx, 60, |cx| clean(&weak, cx, v)).await;
                    }
                }
                "report" => {
                    let line = weak
                        .update(cx, |s, cx| {
                            let app = &s.editor.read(cx).app;
                            let tabs: Vec<String> = docs
                                .iter()
                                .map(|p| {
                                    let name = p
                                        .file_name()
                                        .unwrap_or_default()
                                        .to_string_lossy()
                                        .into_owned();
                                    match view_of(s, p, cx) {
                                        Some(v) => {
                                            let ro = app.view_state(v).is_ok_and(|x| x.read_only);
                                            let mut h = momiji_storage::Sha256::new();
                                            let mut len = 0;
                                            if let Ok(snap) = app.snapshot(v) {
                                                len = snap.byte_len();
                                                for c in snap.chunks() {
                                                    h.update(c.as_bytes());
                                                }
                                            }
                                            format!(
                                                "{name}:len={len},read_only={ro},sha={}",
                                                momiji_storage::encode_hex(&h.finalize())
                                            )
                                        }
                                        None => format!("{name}:closed"),
                                    }
                                })
                                .collect();
                            let offered: Vec<String> = s
                                .phase7
                                .pending_recovery
                                .iter()
                                .map(|c| {
                                    let sha = c
                                        .recovered_content
                                        .as_deref()
                                        .map(momiji_storage::sha256_hex)
                                        .unwrap_or_default();
                                    format!("{:?}:{sha}", c.status)
                                })
                                .collect();
                            format!(
                                "tabs={}\ncandidates={}\noffered={}\nwaiting_slots={}\n",
                                tabs.join("|"),
                                offered.len(),
                                offered.join("|"),
                                s.phase7.pending_recovery_normal_slots.len()
                            )
                        })
                        .unwrap_or_default();
                    out.push_str(&line);
                }
                "kill" => {
                    out.push_str("killed\n");
                    let _ = std::fs::write(&state_path, &out);
                    super::test_os::kill_this_process();
                }
                "quit" => {
                    let ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis())
                        .unwrap_or(0);
                    out.push_str(&format!("request_unix_ms={ms}\n"));
                    let _ = std::fs::write(&state_path, &out);
                    super::set_quit_prompt_answer(Some(1));
                    let _ = weak.update_in(cx, |s, w, cx| s.request_quit(w, cx));
                    out.push_str(&format!("quit_call_ms={}\n", began.elapsed().as_millis()));
                    let _ = std::fs::write(&state_path, &out);
                    return;
                }
                other => out.push_str(&format!("unknown={other}\n")),
            }
            out.push_str(&format!("{action}_ms={}\n", began.elapsed().as_millis()));
            let _ = std::fs::write(&state_path, &out);
        }
        let _ = cx.update(|_, cx| cx.quit());
    })
    .detach();
}
