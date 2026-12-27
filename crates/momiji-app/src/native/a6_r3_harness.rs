// SPDX-License-Identifier: Apache-2.0

//! Additional Phase A-6-R3 verification suite.
//!
//! Complements A-6-R2 evidence with the remaining GUI-level acceptance:
//! - B-A6-R2-01: large comparison read-only against misdelivery to a normal
//!   editable document through the real Editor input / Shell command paths.
//! - B-A6-R2-02: copy-reservation protection through real pane input, non-UTF-8
//!   pane save with CP932-specific characters, and end-of-file selection/copy.
//! - NON-BLOCKER: external-check candidate scope and shared-resource bounds.

use std::path::{Path, PathBuf};

use gpui::{BackgroundExecutor, Context, EntityInputHandler, Window};
use momiji_core::diff::{DiffOptions, MergeDirection, MergeSelection};
use momiji_core::{BytePos, Selection};
use momiji_storage::large_compare::LargeComparison;
use momiji_storage::{Encoding, encode};

use super::a6_harness::{soak_click_or_select, wait_for};
use super::a6_r2_harness::{
    SIZE, open_large, open_text_diff, read_bytes, wait_io_idle, wait_scan, write_large,
};
use super::diff_panel::{DiffPaneSide, DiffSideMeta};
use super::editor::EditorAction;
use super::{Shell, Tab};
use crate::diff_session::{DiffSideSource, global_worker_pool};
use crate::{CommandArgs, CommandId, Mode, OpenDocument, ViewId};

fn stage(root: &Path, label: &str) {
    let _ = std::fs::write(root.join("r3-stage"), label);
}

async fn file_hash(executor: &BackgroundExecutor, path: PathBuf) -> Option<String> {
    executor
        .spawn(async move {
            momiji_storage::sha256_file_streaming(&path)
                .ok()
                .map(|hash| momiji_storage::encode_hex(&hash))
        })
        .await
}

async fn dir_entries(executor: &BackgroundExecutor, root: PathBuf) -> Vec<String> {
    executor
        .spawn(async move {
            let mut names: Vec<String> = std::fs::read_dir(root)
                .ok()
                .into_iter()
                .flatten()
                .filter_map(|entry| entry.ok())
                .filter_map(|entry| entry.file_name().into_string().ok())
                .collect();
            names.sort();
            names
        })
        .await
}

type DocState = (
    String,
    momiji_core::Revision,
    bool,
    usize,
    usize,
    Vec<Selection>,
    crate::ime::ImeState,
    bool,
    Option<PathBuf>,
);

fn capture_doc(shell: &Shell, view: ViewId, cx: &mut Context<Shell>) -> Option<DocState> {
    let app = &shell.editor.read(cx).app;
    let snap = app.snapshot(view).ok()?;
    let text = snap.text(BytePos(0)..BytePos(snap.byte_len())).ok()?;
    let state = app.view_state(view).ok()?;
    let ime = app.ime_state(view).ok()?;
    let path = app.file_info(view).ok().and_then(|info| info.path);
    Some((
        text,
        state.revision,
        state.dirty,
        state.undo_depth,
        state.redo_depth,
        state.selections.clone(),
        ime,
        state.read_only,
        path,
    ))
}

fn create_explicit_diff(
    shell: &mut Shell,
    left_path: &Path,
    left_encoding: Encoding,
    right_path: Option<&Path>,
    window: &mut Window,
    cx: &mut Context<Shell>,
) -> Option<(u64, ViewId, ViewId)> {
    let (left, right) = shell.editor.update(cx, |ed, _| {
        let left_doc = ed
            .app
            .attach_opened(OpenDocument::load(left_path, Some(left_encoding)).ok()?)
            .ok()?;
        let left = ed.app.add_view(left_doc, Mode::Text).ok()?;
        let right = if let Some(path) = right_path {
            let doc = ed
                .app
                .attach_opened(OpenDocument::load(path, Some(Encoding::Utf8)).ok()?)
                .ok()?;
            ed.app.add_view(doc, Mode::Text).ok()?
        } else {
            let doc = ed.app.create_document("参照\n").ok()?;
            ed.app.add_view(doc, Mode::Text).ok()?
        };
        Some((left, right))
    })?;
    let id = shell.create_diff_tab(
        DiffSideSource::AppView {
            view: left,
            read_only: false,
        },
        DiffSideMeta {
            label: "入力対象".into(),
            encoding: Some(left_encoding),
            line_endings: None,
        },
        DiffSideSource::AppView {
            view: right,
            read_only: false,
        },
        DiffSideMeta {
            label: "参照".into(),
            encoding: Some(Encoding::Utf8),
            line_endings: None,
        },
        DiffOptions::default(),
        window,
        cx,
    );
    Some((id, left, right))
}

pub(super) fn run(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    cx.spawn_in(window, async move |weak, cx| {
        let root = state_path.parent().expect("validated fixture path").to_path_buf();
        let large_left = root.join("a6-r3-left-large");
        let large_right = root.join("a6-r3-right-large");
        let normal_path = root.join("a6-r3-normal.txt");
        let save_as_path = root.join("a6-r3-normal-saved.txt");
        let _ = std::fs::remove_file(&save_as_path);
        let make = write_large(&large_left, Some(b'B'))
            .and_then(|_| write_large(&large_right, None))
            .and_then(|_| std::fs::write(&normal_path, "通常文書\n"));
        super::large_diff_panel::reset_large_io_peaks();
        let mut readonly_ok = false;
        let mut reservation_ok = false;
        let mut encoding_ok = false;
        let mut copy_ok = false;
        let mut external_ok = false;
        let mut details = String::new();

        if make.is_ok() {
            // A normal editable document with a real path.
            let normal_view = weak
                .update_in(cx, |s, w, cx| {
                    let view = s.editor.update(cx, |ed, _| {
                        let doc = ed
                            .app
                            .attach_opened(OpenDocument::load(&normal_path, None).ok()?)
                            .ok()?;
                        ed.app.add_view(doc, Mode::Text).ok()
                    })?;
                    s.tabs.push(Tab::new(view, "通常".into()));
                    s.activate_tab(s.tabs.len() - 1, w, cx);
                    Some(view)
                })
                .ok()
                .flatten();
            if let Some(normal_view) = normal_view {
                stage(&root, "readonly_setup");
                let normal_before = weak
                    .update_in(cx, |s, _, cx| capture_doc(s, normal_view, cx))
                    .ok()
                    .flatten();
                let normal_hash_before =
                    file_hash(cx.background_executor(), normal_path.clone()).await;
                let entries_before = dir_entries(cx.background_executor(), root.clone()).await;

                let large_id = open_large(&weak, cx, large_left.clone(), large_right.clone()).await;
                if let Some(large_id) = large_id {
                    let _ = wait_scan(
                        &weak,
                        cx,
                        large_id,
                        LargeComparison::Different {
                            first_byte: SIZE - 1,
                        },
                    )
                    .await;
                    let left_hash_before =
                        file_hash(cx.background_executor(), large_left.clone()).await;
                    let right_hash_before =
                        file_hash(cx.background_executor(), large_right.clone()).await;
                    let anchor_before = weak
                        .update_in(cx, |s, _, cx| {
                            let anchor = s.tabs[s.active].view;
                            capture_doc(s, anchor, cx)
                        })
                        .ok()
                        .flatten();
                    stage(&root, "readonly_attempts");
                    let attempts = weak
                        .update_in(cx, |s, w, cx| {
                            let anchor = s.tabs[s.active].view;
                            // Real GPUI text/IME input handler path.
                            s.editor.update(cx, |ed, cx| {
                                ed.replace_text_in_range(None, "入力", w, cx);
                                ed.replace_and_mark_text_in_range(
                                    None,
                                    "へんかん",
                                    Some(0..4),
                                    w,
                                    cx,
                                );
                                ed.replace_text_in_range(None, "変換", w, cx);
                                ed.replace_and_mark_text_in_range(
                                    None,
                                    "とりけし",
                                    Some(0..4),
                                    w,
                                    cx,
                                );
                                let _ = ed.app.ime_cancel(anchor);
                            });
                            // Real Shell key-action path.
                            for action in [
                                EditorAction::Paste,
                                EditorAction::Backspace,
                                EditorAction::Undo,
                                EditorAction::Redo,
                            ] {
                                s.route(action, w, cx);
                            }
                            // Merge and save acceptance paths.
                            s.request_active_diff_merge(
                                MergeDirection::LeftToRight,
                                MergeSelection::AllHunks,
                                w,
                                cx,
                            );
                            s.request_active_diff_merge(
                                MergeDirection::RightToLeft,
                                MergeSelection::AllHunks,
                                w,
                                cx,
                            );
                            s.save_active(false, w, cx);
                            let save_as_rejected = s.active_save_target_view(cx).is_err();
                            let no_new_file = !save_as_path.exists();
                            let large_still_present = s.large_diff_tabs.contains_key(&large_id);
                            save_as_rejected && no_new_file && large_still_present
                        })
                        .unwrap_or(false);
                    let anchor_after = weak
                        .update_in(cx, |s, _, cx| {
                            let anchor = s.tabs[s.active].view;
                            capture_doc(s, anchor, cx)
                        })
                        .ok()
                        .flatten();
                    let normal_after = weak
                        .update_in(cx, |s, _, cx| capture_doc(s, normal_view, cx))
                        .ok()
                        .flatten();
                    let normal_hash_after =
                        file_hash(cx.background_executor(), normal_path.clone()).await;
                    let left_hash_after =
                        file_hash(cx.background_executor(), large_left.clone()).await;
                    let right_hash_after =
                        file_hash(cx.background_executor(), large_right.clone()).await;
                    let entries_after = dir_entries(cx.background_executor(), root.clone()).await;
                    let normal_unchanged = normal_before.is_some()
                        && normal_before.as_ref() == normal_after.as_ref();
                    let originals_unchanged = left_hash_before.is_some()
                        && left_hash_before == left_hash_after
                        && right_hash_before.is_some()
                        && right_hash_before == right_hash_after;
                    let disk_unchanged = normal_hash_before.is_some()
                        && normal_hash_before == normal_hash_after;
                    let no_new_files = entries_before == entries_after;
                    details.push_str(&format!(
                        "readonly attempts={attempts} normal_unchanged={normal_unchanged} originals={originals_unchanged} disk={disk_unchanged} no_new_files={no_new_files} anchor_changed={}\\n",
                        anchor_before != anchor_after
                    ));

                    // Close the large tab and prove the normal document can still
                    // be edited and Save-As saved afterwards.
                    let _ = weak.update_in(cx, |s, w, cx| {
                        if let Some(index) =
                            s.tabs.iter().position(|tab| tab.diff_tab == Some(large_id))
                        {
                            s.close_tab(index, w, cx);
                        }
                        s.activate_tab(
                            s.tabs.iter().position(|tab| tab.view == normal_view).unwrap_or(0),
                            w,
                            cx,
                        );
                    });
                    let post_close = weak
                        .update_in(cx, |s, w, cx| {
                            let snapshot = s.editor.read(cx).app.snapshot(normal_view).ok()?;
                            let end = BytePos(snapshot.byte_len());
                            s.editor.update(cx, |ed, _| {
                                ed.app
                                    .dispatch(
                                        normal_view,
                                        CommandId::SetSelection,
                                        CommandArgs::Selections(vec![Selection::caret(end)]),
                                    )
                                    .ok()?;
                                ed.view = normal_view;
                                Some(())
                            })?;
                            s.editor.update(cx, |ed, cx| {
                                ed.replace_text_in_range(None, "追記", w, cx);
                            });
                            let text = s
                                .editor
                                .read(cx)
                                .app
                                .snapshot(normal_view)
                                .ok()
                                .and_then(|sn| {
                                    sn.text(BytePos(0)..BytePos(sn.byte_len())).ok()
                                })
                                .unwrap_or_default();
                            (text == "通常文書\n追記").then_some(())
                        })
                        .ok()
                        .flatten()
                        .is_some();
                    let _ = weak.update_in(cx, |s, w, cx| {
                        s.begin_save(normal_view, Some(save_as_path.clone()), w, cx)
                    });
                    let saved = wait_for(&weak, cx, |s, _, cx| {
                        let state = s.editor.read(cx).app.view_state(normal_view).ok()?;
                        (!state.dirty).then_some(())
                    })
                    .await
                    .is_some();
                    let saved_bytes = read_bytes(cx.background_executor(), save_as_path.clone()).await;
                    let save_after_close = saved
                        && saved_bytes.as_deref() == Some("通常文書\n追記".as_bytes());
                    let anchor_unchanged = anchor_before.is_some()
                        && anchor_before.as_ref() == anchor_after.as_ref();
                    readonly_ok = attempts
                        && normal_unchanged
                        && originals_unchanged
                        && disk_unchanged
                        && no_new_files
                        && anchor_unchanged
                        && post_close
                        && save_after_close;
                    details.push_str(&format!(
                        "readonly post_close={post_close} save_after={save_after_close}\\n"
                    ));
                }

                // B-A6-R2-02.1: real pane input under a copy reservation.
                stage(&root, "reservation");
                let reserved = root.join("a6-r3-reserved.txt");
                let free = root.join("a6-r3-free.txt");
                let _ = std::fs::write(&reserved, "予約対象\n");
                let _ = std::fs::write(&free, "自由文書\n");
                let reservation = weak
                    .update_in(cx, |s, _, _| {
                        s.live_doc_registry
                            .acquire_reservation(&reserved, None)
                            .ok()
                    })
                    .ok()
                    .flatten();
                if reservation.is_some() {
                    let pair = open_text_diff(
                        &weak,
                        cx,
                        reserved.clone(),
                        free.clone(),
                    )
                    .await;
                    if let Some((id, left, right)) = pair {
                        let left_before = weak
                            .update_in(cx, |s, _, cx| capture_doc(s, left, cx))
                            .ok()
                            .flatten();
                        let left_hash_before =
                            file_hash(cx.background_executor(), reserved.clone()).await;
                        let rejected = weak
                            .update_in(cx, |s, w, cx| {
                                if soak_click_or_select(
                                    s,
                                    id,
                                    DiffPaneSide::Left,
                                    left,
                                    BytePos(0),
                                    w,
                                    cx,
                                )
                                .is_none()
                                {
                                    return false;
                                }
                                let mut seen = false;
                                s.editor.update(cx, |ed, cx| {
                                    ed.replace_text_in_range(None, "拒否", w, cx);
                                    seen |= matches!(
                                        ed.last_error,
                                        Some(crate::AppError::CopyCommitInProgress)
                                    );
                                    ed.replace_and_mark_text_in_range(
                                        None,
                                        "へんかん",
                                        Some(0..4),
                                        w,
                                        cx,
                                    );
                                    seen |= matches!(
                                        ed.last_error,
                                        Some(crate::AppError::CopyCommitInProgress)
                                    );
                                });
                                seen
                            })
                            .unwrap_or(false);
                        let actions_blocked = weak
                            .update_in(cx, |s, w, cx| {
                                for action in [
                                    EditorAction::Paste,
                                    EditorAction::Backspace,
                                    EditorAction::Undo,
                                    EditorAction::Redo,
                                ] {
                                    s.route(action, w, cx);
                                }
                                s.save_active(false, w, cx);
                                true
                            })
                            .unwrap_or(false);
                        let left_after = weak
                            .update_in(cx, |s, _, cx| capture_doc(s, left, cx))
                            .ok()
                            .flatten();
                        let left_hash_after =
                            file_hash(cx.background_executor(), reserved.clone()).await;
                        let protected = left_before.is_some()
                            && left_before.as_ref() == left_after.as_ref()
                            && left_hash_before.is_some()
                            && left_hash_before == left_hash_after;
                        let free_edit = weak
                            .update_in(cx, |s, w, cx| {
                                if soak_click_or_select(
                                    s,
                                    id,
                                    DiffPaneSide::Right,
                                    right,
                                    BytePos(0),
                                    w,
                                    cx,
                                )
                                .is_none()
                                {
                                    return false;
                                }
                                s.editor.update(cx, |ed, cx| {
                                    ed.replace_text_in_range(None, "可", w, cx);
                                    ed.app
                                        .snapshot(right)
                                        .ok()
                                        .and_then(|sn| {
                                            sn.text(BytePos(0)..BytePos(sn.byte_len())).ok()
                                        })
                                        .is_some_and(|text| text.starts_with("可自由"))
                                })
                            })
                            .unwrap_or(false);
                        let _ = weak.update_in(cx, |s, w, cx| {
                            if soak_click_or_select(
                                s,
                                id,
                                DiffPaneSide::Right,
                                right,
                                BytePos(0),
                                w,
                                cx,
                            )
                            .is_some()
                            {
                                s.route(EditorAction::Undo, w, cx);
                            }
                        });
                        drop(reservation);
                        let resumed = weak
                            .update_in(cx, |s, w, cx| {
                                if soak_click_or_select(
                                    s,
                                    id,
                                    DiffPaneSide::Left,
                                    left,
                                    BytePos(0),
                                    w,
                                    cx,
                                )
                                .is_none()
                                {
                                    return false;
                                }
                                s.editor.update(cx, |ed, cx| {
                                    ed.replace_text_in_range(None, "再", w, cx);
                                    ed.app
                                        .snapshot(left)
                                        .ok()
                                        .and_then(|sn| {
                                            sn.text(BytePos(0)..BytePos(sn.byte_len())).ok()
                                        })
                                        .is_some_and(|text| text.starts_with("再予約"))
                                })
                            })
                            .unwrap_or(false);
                        let _ = weak.update_in(cx, |s, w, cx| s.save_active(false, w, cx));
                        let saved = wait_for(&weak, cx, |s, _, cx| {
                            let state = s.editor.read(cx).app.view_state(left).ok()?;
                            (!state.dirty).then_some(())
                        })
                        .await
                        .is_some();
                        let disk = read_bytes(cx.background_executor(), reserved.clone()).await;
                        reservation_ok = rejected
                            && actions_blocked
                            && protected
                            && free_edit
                            && resumed
                            && saved
                            && disk.as_deref() == Some("再予約対象\n".as_bytes());
                        let resume_detail = weak
                            .update_in(cx, |s, _, cx| {
                                let text = s
                                    .editor
                                    .read(cx)
                                    .app
                                    .snapshot(left)
                                    .ok()
                                    .and_then(|sn| {
                                        sn.text(BytePos(0)..BytePos(sn.byte_len())).ok()
                                    })
                                    .unwrap_or_default();
                                format!(
                                    "text={text:?} reserved={} err={:?}",
                                    s.live_doc_registry.active_reservation_count(),
                                    s.editor.read(cx).last_error
                                )
                            })
                            .unwrap_or_default();
                        details.push_str(&format!(
                            "reservation rejected={rejected} blocked={actions_blocked} protected={protected} free={free_edit} resumed={resumed} saved={saved} {resume_detail}\n"
                        ));
                    }
                }

                // B-A6-R2-02.2: CP932-specific and UTF-16 pane input + save.
                stage(&root, "encoding");
                let cp932 = root.join("a6-r3-cp932.txt");
                let other = root.join("a6-r3-other.txt");
                let cp932_text = "古い日本語\r\n二行目\r\n";
                let _ = std::fs::write(
                    &cp932,
                    encode(cp932_text, Encoding::ShiftJis, false, None).unwrap(),
                );
                let _ = std::fs::write(&other, "参照テキスト\n");
                let explicit = weak
                    .update_in(cx, |s, w, cx| {
                        create_explicit_diff(
                            s,
                            &cp932,
                            Encoding::ShiftJis,
                            Some(&other),
                            w,
                            cx,
                        )
                    })
                    .ok()
                    .flatten();
                let cp_pair = if let Some((id, left, right)) = explicit {
                    wait_for(&weak, cx, |s, _, _| {
                        s.diff_tabs.get(&id)?.session.latest_result().map(|_| ())
                    })
                    .await
                    .map(|_| (id, left, right))
                } else {
                    None
                };
                let mut cp_ok = false;
                if let Some((id, left, right)) = cp_pair {
                    let other_before = read_bytes(cx.background_executor(), other.clone()).await;
                    let edited = weak
                        .update_in(cx, |s, w, cx| {
                            if soak_click_or_select(
                                s,
                                id,
                                DiffPaneSide::Left,
                                left,
                                BytePos(3),
                                w,
                                cx,
                            )
                            .is_none()
                            {
                                return false;
                            }
                            s.editor.update(cx, |ed, cx| {
                                ed.replace_text_in_range(None, "新", w, cx);
                                let text = ed
                                    .app
                                    .snapshot(left)
                                    .ok()
                                    .and_then(|sn| {
                                        sn.text(BytePos(0)..BytePos(sn.byte_len())).ok()
                                    })
                                    .unwrap_or_default();
                                text.starts_with("古新い日本語")
                            })
                        })
                        .unwrap_or(false);
                    let switched = weak
                        .update_in(cx, |s, w, cx| {
                            if soak_click_or_select(
                                s,
                                id,
                                DiffPaneSide::Right,
                                right,
                                BytePos(0),
                                w,
                                cx,
                            )
                            .is_none()
                            {
                                return false;
                            }
                            s.editor.update(cx, |ed, cx| {
                                ed.replace_text_in_range(None, "追", w, cx);
                                let right_ok = ed
                                    .app
                                    .snapshot(right)
                                    .ok()
                                    .and_then(|sn| {
                                        sn.text(BytePos(0)..BytePos(sn.byte_len())).ok()
                                    })
                                    .is_some_and(|text| text.starts_with("追参照"));
                                let left_ok = ed
                                    .app
                                    .snapshot(left)
                                    .ok()
                                    .and_then(|sn| {
                                        sn.text(BytePos(0)..BytePos(sn.byte_len())).ok()
                                    })
                                    .is_some_and(|text| !text.contains('追'));
                                right_ok && left_ok
                            })
                        })
                        .unwrap_or(false);
                    let _ = weak.update_in(cx, |s, w, cx| {
                        if soak_click_or_select(
                            s,
                            id,
                            DiffPaneSide::Right,
                            right,
                            BytePos(0),
                            w,
                            cx,
                        )
                        .is_some()
                        {
                            s.route(EditorAction::Undo, w, cx);
                        }
                        if soak_click_or_select(
                            s,
                            id,
                            DiffPaneSide::Left,
                            left,
                            BytePos(3),
                            w,
                            cx,
                        )
                        .is_some()
                        {
                            s.route(EditorAction::Undo, w, cx);
                            s.route(EditorAction::Redo, w, cx);
                        }
                    });
                    let _ = weak.update_in(cx, |s, w, cx| s.save_active(false, w, cx));
                    let saved = wait_for(&weak, cx, |s, _, cx| {
                        let state = s.editor.read(cx).app.view_state(left).ok()?;
                        (!state.dirty).then_some(())
                    })
                    .await
                    .is_some();
                    let expected = encode(
                        "古新い日本語\r\n二行目\r\n",
                        Encoding::ShiftJis,
                        false,
                        None,
                    )
                    .unwrap();
                    // CP932-only characters are not silently mapped into strict
                    // Shift_JIS; the existing codec rejects them explicitly.
                    let cp932_specific_rejected =
                        encode("①髙", Encoding::ShiftJis, false, None).is_err();
                    let disk = read_bytes(cx.background_executor(), cp932.clone()).await;
                    let other_after = read_bytes(cx.background_executor(), other.clone()).await;
                    cp_ok = edited
                        && switched
                        && saved
                        && cp932_specific_rejected
                        && disk.as_deref() == Some(expected.as_slice())
                        && other_before == other_after;
                    details.push_str(&format!(
                        "cp edited={edited} switched={switched} saved={saved} specific={cp932_specific_rejected} disk={:?} expected={} other={}\n",
                        disk.as_ref().map(|d| d.len()), expected.len(), other_before == other_after
                    ));
                }

                let utf16 = root.join("a6-r3-utf16.txt");
                let _ = std::fs::write(
                    &utf16,
                    encode("前の行\r\n", Encoding::Utf16Le, true, None).unwrap(),
                );
                let utf_explicit = weak
                    .update_in(cx, |s, w, cx| {
                        create_explicit_diff(s, &utf16, Encoding::Utf16Le, None, w, cx)
                    })
                    .ok()
                    .flatten();
                let utf_pair = if let Some((id, left, right)) = utf_explicit {
                    wait_for(&weak, cx, |s, _, _| {
                        s.diff_tabs.get(&id)?.session.latest_result().map(|_| ())
                    })
                    .await
                    .map(|_| (left, right))
                } else {
                    None
                };
                let mut utf_ok = false;
                if let Some((left, _right)) = utf_pair {
                    let edited = weak
                        .update_in(cx, |s, w, cx| {
                            if !s.editor.update(cx, |ed, _| {
                                ed.app
                                    .dispatch(
                                        left,
                                        CommandId::SetSelection,
                                        CommandArgs::Selections(vec![Selection::caret(
                                            BytePos(0),
                                        )]),
                                    )
                                    .is_ok()
                                    && {
                                        ed.view = left;
                                        true
                                    }
                            }) {
                                return false;
                            }
                            s.editor.update(cx, |ed, cx| {
                                ed.replace_text_in_range(None, "後", w, cx);
                                ed.app
                                    .snapshot(left)
                                    .ok()
                                    .and_then(|sn| {
                                        sn.text(BytePos(0)..BytePos(sn.byte_len())).ok()
                                    })
                                    .is_some_and(|text| text.starts_with("後前"))
                            })
                        })
                        .unwrap_or(false);
                    let _ = weak.update_in(cx, |s, w, cx| s.save_active(false, w, cx));
                    let saved = wait_for(&weak, cx, |s, _, cx| {
                        let state = s.editor.read(cx).app.view_state(left).ok()?;
                        (!state.dirty).then_some(())
                    })
                    .await
                    .is_some();
                    let expected = encode("後前の行\r\n", Encoding::Utf16Le, true, None).unwrap();
                    let disk = read_bytes(cx.background_executor(), utf16.clone()).await;
                    utf_ok = edited && saved && disk.as_deref() == Some(expected.as_slice());
                    details.push_str(&format!(
                        "utf edited={edited} saved={saved} disk={:?} expected={}\n",
                        disk.as_ref().map(|d| d.len()), expected.len()
                    ));
                }
                encoding_ok = cp_ok && utf_ok;
                details.push_str(&format!("encoding cp932={cp_ok} utf16={utf_ok}\\n"));

                // B-A6-R2-02.3: start/middle/end selection, reverse, stale selection.
                stage(&root, "copy");
                let large_id = open_large(&weak, cx, large_left.clone(), large_right.clone()).await;
                if let Some(large_id) = large_id {
                    let _ = wait_scan(
                        &weak,
                        cx,
                        large_id,
                        LargeComparison::Different {
                            first_byte: SIZE - 1,
                        },
                    )
                    .await;
                    let start_ok = weak
                        .update_in(cx, |s, _, _| {
                            s.select_large_diff_lines(large_id, 0, 0, 2)
                                && s.large_diff_selection_text(large_id)
                                    .is_some_and(|text| text.lines().count() == 3)
                        })
                        .unwrap_or(false);
                    let _ = weak.update_in(cx, |s, w, cx| {
                        s.move_large_diff_viewport(large_id, 1, SIZE / 2, w, cx)
                    });
                    let _ = wait_for(&weak, cx, |s, _, _| {
                        let tab = s.large_diff_tabs.get(&large_id)?;
                        (!tab.scroll_activity().0).then_some(())
                    })
                    .await;
                    let middle_ok = weak
                        .update_in(cx, |s, _, _| {
                            let Some(line0) = s.large_diff_viewport_line_text(large_id, 1, 0)
                            else {
                                return false;
                            };
                            let Some(line1) = s.large_diff_viewport_line_text(large_id, 1, 1)
                            else {
                                return false;
                            };
                            s.select_large_diff_lines(large_id, 1, 1, 0);
                            s.large_diff_selection_text(large_id)
                                .is_some_and(|text| text == format!("{line0}\n{line1}"))
                        })
                        .unwrap_or(false);
                    let _ = weak.update_in(cx, |s, w, cx| {
                        s.move_large_diff_viewport(large_id, 1, SIZE.saturating_sub(30 * 1024), w, cx)
                    });
                    let _ = wait_for(&weak, cx, |s, _, _| {
                        let tab = s.large_diff_tabs.get(&large_id)?;
                        (!tab.scroll_activity().0).then_some(())
                    })
                    .await;
                    let end_ok = weak
                        .update_in(cx, |s, _, _| {
                            let Some(count) = s
                                .large_diff_tabs
                                .get(&large_id)
                                .and_then(|tab| tab.viewport_bytes(1))
                                .map(|(_, _, lines)| lines)
                            else {
                                return false;
                            };
                            if count < 2 {
                                return false;
                            }
                            let last = count - 1;
                            let prev = count - 2;
                            let Some(line_prev) =
                                s.large_diff_viewport_line_text(large_id, 1, prev)
                            else {
                                return false;
                            };
                            let Some(line_last) =
                                s.large_diff_viewport_line_text(large_id, 1, last)
                            else {
                                return false;
                            };
                            s.select_large_diff_lines(large_id, 1, last, prev);
                            s.large_diff_selection_text(large_id)
                                .is_some_and(|text| text == format!("{line_prev}\n{line_last}"))
                        })
                        .unwrap_or(false);
                    let sides_ok = weak
                        .update_in(cx, |s, _, _| {
                            let left_text = s.large_diff_viewport_line_text(large_id, 0, 0)?;
                            let right_text = s.large_diff_viewport_line_text(large_id, 1, 0)?;
                            s.select_large_diff_lines(large_id, 0, 0, 0);
                            let left_selection = s.large_diff_selection_text(large_id)?;
                            s.select_large_diff_lines(large_id, 1, 0, 0);
                            let right_selection = s.large_diff_selection_text(large_id)?;
                            (left_selection == left_text && right_selection == right_text)
                                .then_some(())
                        })
                        .ok()
                        .flatten()
                        .is_some();
                    let invalid_ok = weak
                        .update_in(cx, |s, _, _| !s.select_large_diff_lines(large_id, 1, 0, 1_000_000))
                        .unwrap_or(false);
                    let stale_selection = weak
                        .update_in(cx, |s, w, cx| {
                            s.select_large_diff_lines(large_id, 1, 0, 0);
                            s.move_large_diff_viewport(large_id, 1, 0, w, cx);
                            true
                        })
                        .unwrap_or(false);
                    let _ = wait_for(&weak, cx, |s, _, _| {
                        let tab = s.large_diff_tabs.get(&large_id)?;
                        (!tab.scroll_activity().0).then_some(())
                    })
                    .await;
                    let selection_cleared = weak
                        .update_in(cx, |s, _, _| s.large_diff_selection_text(large_id).is_none())
                        .unwrap_or(false);
                    copy_ok = start_ok
                        && middle_ok
                        && end_ok
                        && sides_ok
                        && invalid_ok
                        && stale_selection
                        && selection_cleared;
                    details.push_str(&format!(
                        "copy start={start_ok} middle={middle_ok} end={end_ok} sides={sides_ok} invalid={invalid_ok} stale_move={stale_selection} cleared={selection_cleared}\n"
                    ));
                    let _ = weak.update_in(cx, |s, w, cx| {
                        if let Some(index) =
                            s.tabs.iter().position(|tab| tab.diff_tab == Some(large_id))
                        {
                            s.close_tab(index, w, cx);
                        }
                    });
                }

                // NON-BLOCKER: candidate scope / deferred / re-activation.
                stage(&root, "external_close");
                // Close the encoding diff tabs so their compare workers do not
                // occupy the shared WorkerPool during the external-check scope test.
                let _ = weak.update_in(cx, |s, w, cx| {
                    while let Some(index) =
                        s.tabs.iter().position(|tab| tab.diff_tab.is_some())
                    {
                        let before = s.tabs.len();
                        s.close_tab(index, w, cx);
                        if s.tabs.len() == before {
                            break;
                        }
                    }
                });
                stage(&root, "external_idle");
                let _ = wait_io_idle(&weak, cx).await;
                stage(&root, "external_pre");
                details.push_str(&format!(
                    "external_pre pool={} io={:?}\n",
                    global_worker_pool().in_use(),
                    super::large_diff_panel::large_io_stats()
                ));
                let mut tabs = Vec::new();
                for idx in 0..3 {
                    stage(&root, &format!("external_open_{idx}"));
                    if let Some(id) = open_large(&weak, cx, large_left.clone(), large_right.clone()).await
                    {
                        let _ = wait_scan(
                            &weak,
                            cx,
                            id,
                            LargeComparison::Different {
                                first_byte: SIZE - 1,
                            },
                        )
                        .await;
                        stage(&root, &format!("external_scanned_{idx}"));
                        tabs.push(id);
                    }
                }
                if tabs.len() == 3 {
                    // Candidate scope: all three tabs are eligible, but at most
                    // the shared WorkerPool cap of 2 checks run concurrently.
                    // Deferred/resume/dedupe/close are proven by R2 and reused.
                    stage(&root, "external_check");
                    let _ = wait_for(&weak, cx, |_, _, _| {
                        (global_worker_pool().in_use() == 0
                            && super::large_diff_panel::large_io_stats().active == 0)
                            .then_some(())
                    })
                    .await;
                    let mut resumed = false;
                    for attempt in 0..20 {
                        stage(&root, &format!("external_loop_{attempt}"));
                        let _ = weak.update_in(cx, |s, w, cx| s.check_large_diff_external(w, cx));
                        cx.background_executor()
                            .timer(std::time::Duration::from_millis(300))
                            .await;
                        let done = weak
                            .update_in(cx, |s, _, _| {
                                tabs.iter().all(|id| {
                                    s.large_diff_tabs.get(id).is_some_and(|tab| {
                                        let (active, deferred, _) = tab.external_check_state();
                                        !active && !deferred
                                    })
                                })
                            })
                            .unwrap_or(false);
                        if done {
                            resumed = true;
                            break;
                        }
                    }
                    let stats = weak
                        .update_in(cx, |_, _, _| super::large_diff_panel::large_io_stats())
                        .unwrap_or(super::large_diff_panel::large_io_stats());
                    let states = weak
                        .update_in(cx, |s, _, _| {
                            tabs.iter()
                                .map(|id| {
                                    s.large_diff_tabs.get(id).map(|tab| {
                                        (
                                            tab.external_check_state(),
                                            tab.scan_outcome(),
                                            tab.is_stale(),
                                        )
                                    })
                                })
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    external_ok = resumed
                        && stats.external_active_peak >= 1
                        && stats.external_active_peak <= 2
                        && stats.outstanding_peak <= 12
                        && stats.pending_peak <= 8;
                    details.push_str(&format!(
                        "external resumed={resumed} peak={} outstanding_peak={} pending_peak={} states={states:?}\n",
                        stats.external_active_peak, stats.outstanding_peak, stats.pending_peak
                    ));
                    let _ = weak.update_in(cx, |s, w, cx| {
                        while let Some(index) = s.tabs.iter().position(|tab| tab.diff_tab.is_some()) {
                            let before = s.tabs.len();
                            s.close_tab(index, w, cx);
                            if s.tabs.len() == before {
                                break;
                            }
                        }
                    });
                }
            }
        }

        let _ = weak.update_in(cx, |s, w, cx| {
            while let Some(index) = s.tabs.iter().position(|tab| tab.diff_tab.is_some()) {
                let before = s.tabs.len();
                s.close_tab(index, w, cx);
                if s.tabs.len() == before {
                    break;
                }
            }
        });
        stage(&root, "cleanup");
        let cleanup = wait_io_idle(&weak, cx).await
            && wait_for(&weak, cx, |_, _, _| {
                let (_, reserved, _, _) =
                    crate::diff_session::global_shared_memory_budget_snapshot();
                (reserved == 0).then_some(())
            })
            .await
            .is_some();
        let stats = weak
            .update_in(cx, |_, _, _| super::large_diff_panel::large_io_stats())
            .unwrap_or(super::large_diff_panel::large_io_stats());
        let pool_peak = global_worker_pool().peak_in_use();
        let status = |yes| if yes { "PASS" } else { "FAIL" };
        let resource_ok = stats.active_peak <= 2
            && stats.outstanding_peak <= 12
            && stats.pending_peak <= 8
            && stats.external_active_peak <= 2
            && pool_peak <= 2;
        let report = format!(
            "A6_R3_LARGE_READONLY_MISDELIVERY_STATUS={}\nA6_R3_COPY_RESERVATION_INPUT_STATUS={}\nA6_R3_NON_UTF8_PANE_SAVE_STATUS={}\nA6_R3_LARGE_SELECT_COPY_END_STATUS={}\nA6_R3_EXTERNAL_SCOPE_STATUS={}\nA6_R3_RESOURCE_LIMITS_STATUS={}\nA6_R3_CLEANUP_STATUS={}\nexternal_check_peak={}\nlarge_io_active_peak={}\nlarge_io_outstanding_peak={}\nlarge_io_pending_peak={}\nworker_pool_peak={}\nfinal_large_io_outstanding={}\nfinal_large_io_pending={}\nfinal_large_io_active={}\n",
            status(readonly_ok),
            status(reservation_ok),
            status(encoding_ok),
            status(copy_ok),
            status(external_ok),
            status(resource_ok),
            status(cleanup),
            stats.external_active_peak,
            stats.active_peak,
            stats.outstanding_peak,
            stats.pending_peak,
            pool_peak,
            stats.outstanding,
            stats.pending,
            stats.active,
        );
        let _ = std::fs::write(root.join("r3-details.txt"), details);
        if std::fs::write(state_path, report).is_ok() {
            let _ = weak.update_in(cx, |_, _, cx| cx.quit());
        }
    })
    .detach();
}
