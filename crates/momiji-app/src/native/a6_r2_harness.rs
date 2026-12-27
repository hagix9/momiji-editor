// SPDX-License-Identifier: Apache-2.0

//! Additional Phase A-6-R2 verification suite.
//!
//! Drives the real Shell / LargeDiffTab paths for:
//! - B-A6-R1-01: typed external-change detection during scroll invalidates the
//!   verdict and old generations cannot apply.
//! - B-A6-R1-02: external-change checks use the shared WorkerPool / bounded
//!   LargeIoRequest admission, including dedupe, shortage and close cases.
//! - B-A6-R1-03: GUI connections for non-UTF-8 direct-edit saves, large-pane
//!   selection/copy, read-only behaviour and copy-reservation arbitration.

use std::path::{Path, PathBuf};

use gpui::{
    AsyncWindowContext, BackgroundExecutor, Context, EntityInputHandler, WeakEntity, Window,
};
use momiji_core::BytePos;
use momiji_core::diff::DiffOptions;
use momiji_storage::large_compare::LargeComparison;
use momiji_storage::{Encoding, encode};

use super::Shell;
use super::a6_harness::{soak_click_or_select, wait_for};
use super::diff_panel::{DiffPaneSide, DiffSideMeta};
use crate::diff_session::{DiffSideSource, WorkerKind, global_worker_pool};
use crate::{CommandArgs, CommandId, Mode, OpenDocument, ViewId};

pub(super) const SIZE: u64 = 65 * 1024 * 1024;
const LINE_BYTES: usize = 1024;

fn stage(root: &Path, label: &str) {
    let _ = std::fs::write(root.join("r2-stage"), label);
}

pub(super) fn write_large(path: &Path, last: Option<u8>) -> std::io::Result<()> {
    use std::io::Write;
    let file = std::fs::File::create(path)?;
    let mut writer = std::io::BufWriter::with_capacity(256 * 1024, file);
    let mut written = 0u64;
    let mut index = 0usize;
    while written < SIZE {
        let prefix = format!("{index:08} ");
        let body = "A".repeat(LINE_BYTES - prefix.len() - 1);
        let line = format!("{prefix}{body}\n");
        let bytes = line.as_bytes();
        let amount = ((SIZE - written) as usize).min(bytes.len());
        writer.write_all(&bytes[..amount])?;
        written += amount as u64;
        index += 1;
    }
    if let Some(byte) = last {
        writer.flush()?;
        let file = std::fs::OpenOptions::new().write(true).open(path)?;
        super::test_os::write_at(&file, &[byte], SIZE - 1)?;
    }
    writer.flush()?;
    Ok(())
}

pub(super) async fn write_byte(
    executor: &BackgroundExecutor,
    path: PathBuf,
    offset: u64,
    byte: u8,
) -> bool {
    executor
        .spawn(async move {
            let file = std::fs::OpenOptions::new().write(true).open(&path)?;
            super::test_os::write_at(&file, &[byte], offset)?;
            file.sync_all()?;
            Ok::<_, std::io::Error>(())
        })
        .await
        .is_ok()
}

pub(super) async fn read_bytes(executor: &BackgroundExecutor, path: PathBuf) -> Option<Vec<u8>> {
    executor
        .spawn(async move { std::fs::read(&path).ok() })
        .await
}

/// Opens a large-file comparison and waits for its tab.
///
/// Phase 8-7-2 (§5): since 1297d79 the size probe runs in the background and the
/// large tab is created in a later step, so the tab has to be awaited instead of
/// looked up right after `open_diff_files` (the old synchronous lookup always got
/// `None`, and every large-file check of A-6/A-6-R1/R2/R3 reported FAIL).
pub(super) async fn open_large(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    left: PathBuf,
    right: PathBuf,
) -> Option<u64> {
    let before: Vec<u64> = weak
        .update_in(cx, |s, _, _| s.large_diff_tabs.keys().copied().collect())
        .ok()?;
    let _ = weak.update_in(cx, |s, w, cx| {
        s.open_diff_files(left, right, DiffOptions::default(), w, cx);
    });
    wait_for(weak, cx, |s, _, _| {
        s.large_diff_tabs
            .keys()
            .copied()
            .find(|id| !before.contains(id))
    })
    .await
}

pub(super) async fn open_text_diff(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    left_path: PathBuf,
    right_path: PathBuf,
) -> Option<(u64, ViewId, ViewId)> {
    let before: Vec<u64> = weak
        .update_in(cx, |s, _, _| s.diff_tabs.keys().copied().collect())
        .ok()?;
    let _ = weak.update_in(cx, |s, w, cx| {
        s.open_diff_files(left_path, right_path, DiffOptions::default(), w, cx);
    });
    wait_for(weak, cx, |s, _, _| {
        let id = s
            .diff_tabs
            .keys()
            .copied()
            .find(|id| !before.contains(id))?;
        let tab = s.diff_tabs.get(&id)?;
        let left = tab.side_view(DiffPaneSide::Left)?;
        let right = tab.side_view(DiffPaneSide::Right)?;
        tab.session.latest_result()?;
        Some((id, left, right))
    })
    .await
}

pub(super) async fn wait_scan(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    id: u64,
    expected: LargeComparison,
) -> bool {
    wait_for(weak, cx, |s, _, _| {
        (s.large_diff_tabs.get(&id)?.scan_outcome()? == expected).then_some(())
    })
    .await
    .is_some()
}

pub(super) async fn wait_io_idle(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) -> bool {
    wait_for(weak, cx, |s, _, _| {
        let io = super::large_diff_panel::large_io_stats();
        (io.outstanding == 0
            && io.pending == 0
            && io.active == 0
            && s.diff_loader.outstanding_count() == 0
            && crate::diff_session::global_worker_pool().in_use() == 0)
            .then_some(())
    })
    .await
    .is_some()
}

pub(super) fn run(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    cx.spawn_in(window, async move |weak, cx| {
        let root = state_path.parent().expect("validated fixture path").to_path_buf();
        let large_left = root.join("a6-r2-left-large");
        let large_right = root.join("a6-r2-right-large");
        let make = write_large(&large_left, None).and_then(|_| write_large(&large_right, None));
        super::large_diff_panel::reset_large_io_peaks();
        let mut scroll_ok = false;
        let mut external_ok = false;
        let mut generation_ok = false;
        let mut save_ok = false;
        let mut copy_ok = false;
        let mut readonly_ok = false;
        let mut reservation_ok = false;
        let mut details = String::new();

        if make.is_ok() {
            stage(&root, "ident_open");
            // 1. Identical -> external change -> scroll detects Changed -> stale.
            let id = open_large(&weak, cx, large_left.clone(), large_right.clone()).await;
            if let Some(id) = id {
                stage(&root, "ident_wait_scan");
                let identical = wait_scan(&weak, cx, id, LargeComparison::Identical).await;
                let changed =
                    write_byte(cx.background_executor(), large_left.clone(), 0, b'Z').await;
                let _ = weak.update_in(cx, |s, w, cx| {
                    s.move_large_diff_viewport(id, 0, SIZE / 2, w, cx)
                });
                let stale = wait_for(&weak, cx, |s, _, _| {
                    s.large_diff_tabs.get(&id)?.is_stale().then_some(())
                })
                .await
                .is_some();
                let no_verdict = weak
                    .update_in(cx, |s, _, _| {
                        s.large_diff_tabs
                            .get(&id)
                            .is_some_and(|tab| tab.scan_outcome().is_none())
                    })
                    .unwrap_or(false);
                let restored =
                    write_byte(cx.background_executor(), large_left.clone(), 0, b'0').await;
                let _ = weak.update_in(cx, |s, w, cx| s.retry_large_diff(id, w, cx));
                let recovered =
                    wait_scan(&weak, cx, id, LargeComparison::Identical).await;
                scroll_ok = identical && changed && stale && no_verdict && restored && recovered;

                stage(&root, "different");
                // 2. Different -> external change -> first difference invalidated.
                let _ = write_large(&large_left, Some(b'B'));
                stage(&root, "different_retry");
                let _ = weak.update_in(cx, |s, w, cx| s.retry_large_diff(id, w, cx));
                stage(&root, "different_wait");
                let different = wait_scan(
                    &weak,
                    cx,
                    id,
                    LargeComparison::Different {
                        first_byte: SIZE - 1,
                    },
                )
                .await;
                stage(&root, "different_modify");
                let changed2 =
                    write_byte(cx.background_executor(), large_left.clone(), 0, b'Y').await;
                let _ = weak.update_in(cx, |s, w, cx| {
                    s.move_large_diff_viewport(id, 0, SIZE / 3, w, cx)
                });
                stage(&root, "different_stale_wait");
                let stale2 = wait_for(&weak, cx, |s, _, _| {
                    s.large_diff_tabs.get(&id)?.is_stale().then_some(())
                })
                .await
                .is_some();
                let no_verdict2 = weak
                    .update_in(cx, |s, _, _| {
                        s.large_diff_tabs
                            .get(&id)
                            .is_some_and(|tab| tab.scan_outcome().is_none())
                    })
                    .unwrap_or(false);
                stage(&root, "different_restore");
                let restored2 =
                    write_byte(cx.background_executor(), large_left.clone(), 0, b'0').await;
                let _ = weak.update_in(cx, |s, w, cx| s.retry_large_diff(id, w, cx));
                stage(&root, "different_recover_wait");
                let recovered2 = wait_scan(
                    &weak,
                    cx,
                    id,
                    LargeComparison::Different {
                        first_byte: SIZE - 1,
                    },
                )
                .await;
                scroll_ok &= different && changed2 && stale2 && no_verdict2 && restored2 && recovered2;

                stage(&root, "pending_change");
                // 3. A pending newer request must not swallow the older request's change.
                stage(&root, "pending_hold");
                let pool = global_worker_pool();
                let p1 = pool.try_acquire_typed(WorkerKind::LoadSource);
                let p2 = pool.try_acquire_typed(WorkerKind::LoadSource);
                let _ = weak.update_in(cx, |s, w, cx| {
                    s.move_large_diff_viewport(id, 0, SIZE / 4, w, cx)
                });
                stage(&root, "pending_modify");
                let changed3 =
                    write_byte(cx.background_executor(), large_left.clone(), 0, b'W').await;
                let _ = weak.update_in(cx, |s, w, cx| {
                    s.move_large_diff_viewport(id, 0, SIZE / 5, w, cx)
                });
                stage(&root, "pending_wait");
                drop(p1);
                drop(p2);
                let pending_change = wait_for(&weak, cx, |s, _, _| {
                    s.large_diff_tabs.get(&id)?.is_stale().then_some(())
                })
                .await
                .is_some();
                stage(&root, "pending_retry");
                let _ = write_byte(cx.background_executor(), large_left.clone(), 0, b'0').await;
                let _ = weak.update_in(cx, |s, w, cx| s.retry_large_diff(id, w, cx));
                stage(&root, "pending_recover");
                let recovered3 = wait_scan(
                    &weak,
                    cx,
                    id,
                    LargeComparison::Different {
                        first_byte: SIZE - 1,
                    },
                )
                .await;
                scroll_ok &= changed3 && pending_change && recovered3;

                stage(&root, "regeneration");
                // 4. Old scroll completion after a new generation must not apply.
                stage(&root, "regen_hold");
                let p1 = pool.try_acquire_typed(WorkerKind::LoadSource);
                let p2 = pool.try_acquire_typed(WorkerKind::LoadSource);
                let _ = weak.update_in(cx, |s, w, cx| {
                    s.move_large_diff_viewport(id, 1, SIZE / 2, w, cx)
                });
                let _ = weak.update_in(cx, |s, w, cx| s.retry_large_diff(id, w, cx));
                drop(p1);
                drop(p2);
                stage(&root, "regen_wait");
                let regen = wait_scan(
                    &weak,
                    cx,
                    id,
                    LargeComparison::Different {
                        first_byte: SIZE - 1,
                    },
                )
                .await;
                let start_zero = weak
                    .update_in(cx, |s, _, _| {
                        s.large_diff_tabs
                            .get(&id)
                            .and_then(|tab| tab.viewport_bytes(1))
                            .is_some_and(|(start, _, _)| start == 0)
                    })
                    .unwrap_or(false);
                generation_ok = regen && start_zero;

                stage(&root, "external_check");
                // 5. External check is admitted under shared limits; shortage defers.
                let second = open_large(&weak, cx, large_left.clone(), large_right.clone()).await;
                if let Some(second) = second {
                    let _ = wait_scan(
                        &weak,
                        cx,
                        second,
                        LargeComparison::Different {
                            first_byte: SIZE - 1,
                        },
                    )
                    .await;
                    let p1 = pool.try_acquire_typed(WorkerKind::LoadSource);
                    let p2 = pool.try_acquire_typed(WorkerKind::LoadSource);
                    let before = weak
                        .update_in(cx, |_, _, _| super::large_diff_panel::large_io_stats())
                        .unwrap_or(super::large_diff_panel::large_io_stats());
                    for _ in 0..50 {
                        let _ = weak.update_in(cx, |s, w, cx| s.check_large_diff_external(w, cx));
                    }
                    let deferred = weak
                        .update_in(cx, |s, _, _| {
                            s.large_diff_tabs
                                .get(&id)
                                .is_some_and(|tab| tab.external_check_state().1)
                                && s.large_diff_tabs
                                    .get(&second)
                                    .is_some_and(|tab| tab.external_check_state().1)
                        })
                        .unwrap_or(false);
                    let no_task = weak
                        .update_in(cx, |_, _, _| super::large_diff_panel::large_io_stats())
                        .unwrap_or(super::large_diff_panel::large_io_stats())
                        .outstanding
                        == before.outstanding;
                    drop(p1);
                    drop(p2);
                    let changed4 =
                        write_byte(cx.background_executor(), large_left.clone(), 0, b'V').await;
                    let _ = weak.update_in(cx, |s, w, cx| s.check_large_diff_external(w, cx));
                    let external_stale = wait_for(&weak, cx, |s, _, _| {
                        (s.large_diff_tabs.get(&id)?.is_stale()
                            && s.large_diff_tabs.get(&second)?.is_stale())
                            .then_some(())
                    })
                    .await
                    .is_some();
                    let _ = write_byte(cx.background_executor(), large_left.clone(), 0, b'0').await;

                    // Close while a deferred check is pending.
                    let third = open_large(&weak, cx, large_left.clone(), large_right.clone()).await;
                    if let Some(third) = third {
                        let p1 = pool.try_acquire_typed(WorkerKind::LoadSource);
                        let p2 = pool.try_acquire_typed(WorkerKind::LoadSource);
                        let _ = weak.update_in(cx, |s, w, cx| s.check_large_diff_external(w, cx));
                        let _ = weak.update_in(cx, |s, w, cx| {
                            if let Some(index) =
                                s.tabs.iter().position(|tab| tab.diff_tab == Some(third))
                            {
                                s.close_tab(index, w, cx);
                            }
                        });
                        drop(p1);
                        drop(p2);
                        let _ = wait_io_idle(&weak, cx).await;
                    }
                    let _ = weak.update_in(cx, |s, w, cx| {
                        if let Some(index) = s.tabs.iter().position(|tab| tab.diff_tab == Some(second)) {
                            s.close_tab(index, w, cx);
                        }
                    });
                    let closed_ok = wait_for(&weak, cx, |s, _, _| {
                        (!s.large_diff_tabs.contains_key(&second)
                            && third.is_none_or(|v| !s.large_diff_tabs.contains_key(&v))
                            && super::large_diff_panel::large_io_stats().outstanding == 0)
                            .then_some(())
                    })
                    .await
                    .is_some();
                    details.push_str(&format!("external deferred={deferred} no_task={no_task} changed4={changed4} stale={external_stale} closed={closed_ok}\n"));
                    external_ok = deferred && no_task && changed4 && external_stale && closed_ok;

                    let _ = weak.update_in(cx, |s, w, cx| {
                        if let Some(index) = s.tabs.iter().position(|tab| tab.diff_tab == Some(id)) {
                            s.close_tab(index, w, cx);
                        }
                    });
                }
            }

            stage(&root, "direct_save");
            // 6. Direct-edit CP932 / UTF-16 save through real diff panes.
            let cp932 = root.join("a6-r2-cp932.txt");
            let other = root.join("a6-r2-other.txt");
            let cp932_text = "古い日本語の文章です。\r\n二行目の文章です。\r\n";
            let _ = std::fs::write(
                &cp932,
                encode(cp932_text, Encoding::ShiftJis, false, None).unwrap(),
            );
            let _ = std::fs::write(&other, "参照テキスト\n");
            let explicit = weak
                .update_in(cx, |s, w, cx| {
                    let (left, right) = s.editor.update(cx, |ed, _| {
                        let left_doc = ed
                            .app
                            .attach_opened(
                                OpenDocument::load(&cp932, Some(Encoding::ShiftJis)).ok()?,
                            )
                            .ok()?;
                        let left = ed.app.add_view(left_doc, Mode::Text).ok()?;
                        let right_doc = ed
                            .app
                            .attach_opened(OpenDocument::load(&other, Some(Encoding::Utf8)).ok()?)
                            .ok()?;
                        let right = ed.app.add_view(right_doc, Mode::Text).ok()?;
                        Some((left, right))
                    })?;
                    let id = s.create_diff_tab(
                        DiffSideSource::AppView {
                            view: left,
                            read_only: false,
                        },
                        DiffSideMeta {
                            label: "CP932".into(),
                            encoding: Some(Encoding::ShiftJis),
                            line_endings: None,
                        },
                        DiffSideSource::AppView {
                            view: right,
                            read_only: false,
                        },
                        DiffSideMeta {
                            label: "UTF-8".into(),
                            encoding: Some(Encoding::Utf8),
                            line_endings: None,
                        },
                        DiffOptions::default(),
                        w,
                        cx,
                    );
                    Some((id, left, right))
                })
                .ok()
                .flatten();
            let pair = if let Some((id, left, right)) = explicit {
                wait_for(&weak, cx, |s, _, _| {
                    s.diff_tabs.get(&id)?.session.latest_result().map(|_| ())
                })
                .await
                .map(|_| (id, left, right))
            } else {
                None
            };
            if let Some((id, left, right)) = pair {
                let ready = true;
                let edited = weak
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
                        let left_edited = s.editor.update(cx, |ed, _| {
                            ed.app
                                .dispatch(
                                    left,
                                    CommandId::ReplaceSelection,
                                    CommandArgs::Text("新".into()),
                                )
                                .is_ok()
                                && ed
                                    .app
                                    .snapshot(left)
                                    .ok()
                                    .and_then(|sn| {
                                        sn.text(BytePos(0)..BytePos(sn.byte_len())).ok()
                                    })
                                    .is_some_and(|text| text.starts_with("新古い"))
                        });
                        // Switching to the right pane must route input there.
                        let right_edited = soak_click_or_select(
                            s,
                            id,
                            DiffPaneSide::Right,
                            right,
                            BytePos(0),
                            w,
                            cx,
                        )
                        .is_some()
                            && s.editor.update(cx, |ed, _| {
                                let _ = ed.app.dispatch(
                                    right,
                                    CommandId::ReplaceSelection,
                                    CommandArgs::Text("追".into()),
                                );
                                let right_ok = ed
                                    .app
                                    .snapshot(right)
                                    .ok()
                                    .and_then(|sn| {
                                        sn.text(BytePos(0)..BytePos(sn.byte_len())).ok()
                                    })
                                    .is_some_and(|text| text.starts_with("追参照"));
                                let left_unchanged = ed
                                    .app
                                    .snapshot(left)
                                    .ok()
                                    .and_then(|sn| {
                                        sn.text(BytePos(0)..BytePos(sn.byte_len())).ok()
                                    })
                                    .is_some_and(|text| !text.contains('追'));
                                right_ok && left_unchanged
                            });
                        // Undo/Redo on the shared Document.
                        let undo_ok = s.editor.update(cx, |ed, _| {
                            ed.app
                                .dispatch(left, CommandId::Undo, CommandArgs::None)
                                .is_ok()
                                && ed
                                    .app
                                    .dispatch(left, CommandId::Redo, CommandArgs::None)
                                    .is_ok()
                        });
                        let right_clean = s.editor.update(cx, |ed, _| {
                            ed.app
                                .dispatch(right, CommandId::Undo, CommandArgs::None)
                                .is_ok()
                        });
                        left_edited && right_edited && undo_ok && right_clean
                    })
                    .unwrap_or(false);
                let _ = weak.update_in(cx, |s, w, cx| s.begin_save(left, None, w, cx));
                let saved = wait_for(&weak, cx, |s, _, cx| {
                    let state = s.editor.read(cx).app.view_state(left).ok()?;
                    (!state.dirty).then_some(())
                })
                .await
                .is_some();
                let expected = encode("新古い日本語の文章です。\r\n二行目の文章です。\r\n", Encoding::ShiftJis, false, None).unwrap();
                let disk = read_bytes(cx.background_executor(), cp932.clone()).await;
                let other_disk = read_bytes(cx.background_executor(), other.clone()).await;
                let bytes_ok = disk.as_deref() == Some(expected.as_slice())
                    && other_disk.as_deref() == Some("参照テキスト\n".as_bytes());

                // UTF-16 with BOM, opened as a new comparison right side.
                let utf16 = root.join("a6-r2-utf16.txt");
                let utf16_text = "前の行\r\n";
                let _ = std::fs::write(
                    &utf16,
                    encode(utf16_text, Encoding::Utf16Le, true, None).unwrap(),
                );
                let utf_explicit = weak
                    .update_in(cx, |s, w, cx| {
                        let (left, right) = s.editor.update(cx, |ed, _| {
                            let left_doc = ed
                                .app
                                .attach_opened(
                                    OpenDocument::load(&utf16, Some(Encoding::Utf16Le)).ok()?,
                                )
                                .ok()?;
                            let left = ed.app.add_view(left_doc, Mode::Text).ok()?;
                            let right_doc = ed.app.create_document("参照\n").ok()?;
                            let right = ed.app.add_view(right_doc, Mode::Text).ok()?;
                            Some((left, right))
                        })?;
                        let id = s.create_diff_tab(
                            DiffSideSource::AppView {
                                view: left,
                                read_only: false,
                            },
                            DiffSideMeta {
                                label: "UTF-16".into(),
                                encoding: Some(Encoding::Utf16Le),
                                line_endings: None,
                            },
                            DiffSideSource::AppView {
                                view: right,
                                read_only: false,
                            },
                            DiffSideMeta {
                                label: "UTF-8".into(),
                                encoding: Some(Encoding::Utf8),
                                line_endings: None,
                            },
                            DiffOptions::default(),
                            w,
                            cx,
                        );
                        Some((id, left))
                    })
                    .ok()
                    .flatten();
                let utf_pair = if let Some((uid, uview)) = utf_explicit {
                    wait_for(&weak, cx, |s, _, _| {
                        s.diff_tabs.get(&uid)?.session.latest_result().map(|_| ())
                    })
                    .await
                    .map(|_| (uid, uview))
                } else {
                    None
                };
                let mut utf_ok = false;
                if let Some((uid, uview)) = utf_pair {
                    let edited16 = weak
                        .update_in(cx, |s, w, cx| {
                            soak_click_or_select(
                                s,
                                uid,
                                DiffPaneSide::Right,
                                uview,
                                BytePos(0),
                                w,
                                cx,
                            )
                            .is_some()
                                && s.editor.update(cx, |ed, _| {
                                    let _ = ed.app.dispatch(
                                        uview,
                                        CommandId::ReplaceSelection,
                                        CommandArgs::Text("後".into()),
                                    );
                                    ed.app
                                        .snapshot(uview)
                                        .ok()
                                        .and_then(|sn| {
                                            sn.text(BytePos(0)..BytePos(sn.byte_len())).ok()
                                        })
                                        .is_some_and(|text| text.starts_with("後前"))
                                })
                        })
                        .unwrap_or(false);
                    let _ = weak.update_in(cx, |s, w, cx| s.begin_save(uview, None, w, cx));
                    let saved16 = wait_for(&weak, cx, |s, _, cx| {
                        let state = s.editor.read(cx).app.view_state(uview).ok()?;
                        (!state.dirty).then_some(())
                    })
                    .await
                    .is_some();
                    let expected16 = encode("後前の行\r\n", Encoding::Utf16Le, true, None).unwrap();
                    let disk16 = read_bytes(cx.background_executor(), utf16.clone()).await;
                    utf_ok = edited16
                        && saved16
                        && disk16.as_deref() == Some(expected16.as_slice());
                    details.push_str(&format!(
                        "utf edited={edited16} saved={saved16} disk={:?} expected={:?}\n",
                        disk16.as_ref().map(|d| d.len()),
                        expected16.len()
                    ));
                } else {
                    details.push_str("utf pair=false\n");
                }
                let enc = weak.update_in(cx, |s, _, cx| {
                    s.editor.read(cx).app.file_info(left).map(|fi| fi.encoding).ok()
                }).ok().flatten();
                details.push_str(&format!("save ready={ready} edited={edited} saved={saved} bytes={bytes_ok} utf={utf_ok} enc={enc:?} disk_len={} expected_len={}\n", disk.as_ref().map(|d| d.len()).unwrap_or(0), expected.len()));
                save_ok = ready && edited && saved && bytes_ok && utf_ok;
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

            stage(&root, "select_copy");
            // 7. Large selection / copy text without touching the clipboard.
            let id = open_large(&weak, cx, large_left.clone(), large_right.clone()).await;
            if let Some(id) = id {
                let scanned = wait_scan(
                    &weak,
                    cx,
                    id,
                    LargeComparison::Different {
                        first_byte: SIZE - 1,
                    },
                )
                .await;
                let start_ok = weak
                    .update_in(cx, |s, _, _| {
                        s.select_large_diff_lines(id, 0, 0, 2)
                            && s.large_diff_selection_text(id)
                                .is_some_and(|text| text.lines().count() == 3)
                    })
                    .unwrap_or(false);
                let _ = weak.update_in(cx, |s, w, cx| {
                    s.move_large_diff_viewport(id, 1, SIZE / 2, w, cx)
                });
                let middle = wait_for(&weak, cx, |s, _, _| {
                    let tab = s.large_diff_tabs.get(&id)?;
                    let (active, _) = tab.scroll_activity();
                    (!active).then_some(())
                })
                .await
                .is_some();
                let middle_ok = weak
                    .update_in(cx, |s, _, _| {
                        let Some(line0) = s.large_diff_viewport_line_text(id, 1, 0) else {
                            return false;
                        };
                        let Some(line1) = s.large_diff_viewport_line_text(id, 1, 1) else {
                            return false;
                        };
                        s.select_large_diff_lines(id, 1, 0, 1);
                        s.large_diff_selection_text(id)
                            .is_some_and(|text| text == format!("{line0}\n{line1}"))
                    })
                    .unwrap_or(false);
                let invalid_ok = weak
                    .update_in(cx, |s, _, _| !s.select_large_diff_lines(id, 1, 0, 10_000))
                    .unwrap_or(false);
                copy_ok = scanned && start_ok && middle && middle_ok && invalid_ok;
                let _ = weak.update_in(cx, |s, w, cx| {
                    if let Some(index) = s.tabs.iter().position(|tab| tab.diff_tab == Some(id)) {
                        s.close_tab(index, w, cx);
                    }
                });
            }

            stage(&root, "readonly");
            // 8. Large-pane read-only: no App view exists; edit/IME/merge/save
            // cannot target the source, and the bytes stay unchanged.
            let original = std::fs::read(&large_left).ok();
            let id = open_large(&weak, cx, large_left.clone(), large_right.clone()).await;
            if let Some(id) = id {
                let _ = wait_scan(
                    &weak,
                    cx,
                    id,
                    LargeComparison::Different {
                        first_byte: SIZE - 1,
                    },
                )
                .await;
                let out_of_scope = weak
                    .update_in(cx, |s, w, cx| {
                        let anchor = s.tabs[s.active].view;
                        let no_diff_view = !s.diff_tabs.contains_key(&id)
                            && s.large_diff_tabs.contains_key(&id);
                        s.request_active_diff_merge(
                            momiji_core::diff::MergeDirection::RightToLeft,
                            momiji_core::diff::MergeSelection::AllHunks,
                            w,
                            cx,
                        );
                        s.editor.update(cx, |ed, cx| {
                            ed.replace_text_in_range(None, "X", w, cx);
                            let _ = ed.app.ime_set_marked(anchor, None, "へんかん", None);
                        });
                        s.begin_save(anchor, None, w, cx);
                        no_diff_view
                    })
                    .unwrap_or(false);
                let unchanged = read_bytes(cx.background_executor(), large_left.clone())
                    .await
                    .as_ref()
                    == original.as_ref();
                readonly_ok = out_of_scope && unchanged;
                let _ = weak.update_in(cx, |s, w, cx| {
                    if let Some(index) = s.tabs.iter().position(|tab| tab.diff_tab == Some(id)) {
                        s.close_tab(index, w, cx);
                    }
                });
            }

            stage(&root, "reservation");
            // 9. Copy reservation arbitration on the real diff edit path.
            let reserved = root.join("a6-r2-reserved.txt");
            let free = root.join("a6-r2-free.txt");
            let _ = std::fs::write(&reserved, "予約対象\n");
            let _ = std::fs::write(&free, "自由文書\n");
            let guard = weak
                .update_in(cx, |s, _, _| {
                    s.live_doc_registry
                        .acquire_reservation(&reserved, None)
                        .ok()
                })
                .ok()
                .flatten();
            if guard.is_none() {
                details.push_str("reservation guard=false\n");
            }
            if guard.is_some() {
                let pair = open_text_diff(&weak, cx, reserved.clone(), free.clone()).await;
                if let Some((_id, left, right)) = pair {
                    let rejected = weak
                        .update_in(cx, |s, _, cx| {
                            let before = s
                                .editor
                                .read(cx)
                                .app
                                .snapshot(left)
                                .ok()
                                .map(|sn| (sn.revision(), sn.text(BytePos(0)..BytePos(sn.byte_len())).unwrap_or_default()));
                            let dirty_before = s
                                .editor
                                .read(cx)
                                .app
                                .view_state(left)
                                .map(|st| st.dirty)
                                .unwrap_or(false);
                            let edit = s.editor.update(cx, |ed, _| {
                                ed.app.dispatch(
                                    left,
                                    CommandId::ReplaceSelection,
                                    CommandArgs::Text("拒否".into()),
                                )
                            });
                            let ime = s.editor.update(cx, |ed, _| {
                                ed.app.ime_set_marked(left, None, "へんかん", None)
                            });
                            let save = s.editor.update(cx, |ed, _| {
                                ed.app.dispatch(left, CommandId::Save, CommandArgs::None)
                            });
                            let free_ok = s.editor.update(cx, |ed, _| {
                                ed.app.dispatch(
                                    right,
                                    CommandId::ReplaceSelection,
                                    CommandArgs::Text("可".into()),
                                )
                            });
                            let after = s
                                .editor
                                .read(cx)
                                .app
                                .snapshot(left)
                                .ok()
                                .map(|sn| (sn.revision(), sn.text(BytePos(0)..BytePos(sn.byte_len())).unwrap_or_default()));
                            let dirty_after = s
                                .editor
                                .read(cx)
                                .app
                                .view_state(left)
                                .map(|st| st.dirty)
                                .unwrap_or(false);
                            matches!(edit, Err(crate::AppError::CopyCommitInProgress))
                                && matches!(ime, Err(crate::AppError::CopyCommitInProgress))
                                && matches!(save, Err(crate::AppError::CopyCommitInProgress))
                                && free_ok.is_ok()
                                && before == after
                                && dirty_before == dirty_after
                        })
                        .unwrap_or(false);
                    drop(guard);
                    let resumed = weak
                        .update_in(cx, |s, _, cx| {
                            s.live_doc_registry.active_reservation_count() == 0
                                && s.editor.update(cx, |ed, _| {
                                    ed.app.dispatch(
                                        left,
                                        CommandId::ReplaceSelection,
                                        CommandArgs::Text("再".into()),
                                    )
                                })
                                .is_ok()
                        })
                        .unwrap_or(false);
                    details.push_str(&format!("reservation guard=true rejected={rejected} resumed={resumed} active={}\n", weak.update_in(cx, |s, _, _| s.live_doc_registry.active_reservation_count()).unwrap_or(usize::MAX)));
                    let _ = weak.update_in(cx, |s, _, cx| {
                        s.editor.update(cx, |ed, _| {
                            let _ = ed.app.dispatch(left, CommandId::Undo, CommandArgs::None);
                            let _ = ed.app.dispatch(right, CommandId::Undo, CommandArgs::None);
                        });
                    });
                    reservation_ok = rejected && resumed;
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
            for _ in 0..16 {
                let Some(index) = s.tabs.iter().position(|tab| tab.diff_tab.is_some()) else {
                    break;
                };
                let before = s.tabs.len();
                s.close_tab(index, w, cx);
                if s.tabs.len() == before {
                    break;
                }
            }
        });
        stage(&root, "cleanup");
        let pre_cleanup = weak.update_in(cx, |s, _, cx| {
            let io = super::large_diff_panel::large_io_stats();
            let reserved = crate::diff_session::global_shared_memory_budget_snapshot().1;
            let tabinfo: Vec<String> = s.tabs.iter().map(|t| format!("{:?}:{}", t.diff_tab, t.label)).collect();
            let diffinfo: Vec<String> = s.diff_tabs.iter().map(|(id, dt)| {
                let views: Vec<bool> = dt.owned_views().iter().map(|(_, v)| {
                    s.editor.read(cx).app.view_state(*v).map(|st| st.dirty).unwrap_or(false)
                }).collect();
                format!("{id}:running={}:dirty={views:?}", dt.session.is_running())
            }).collect();
            format!(
                "cleanup_pre tabs={} diff={} large={} folder={} io={io:?} reserved={reserved} workers={} loader={} tabinfo={tabinfo:?} diffinfo={diffinfo:?}\n",
                s.tabs.len(), s.diff_tabs.len(), s.large_diff_tabs.len(),
                s.folder_compare_tabs.len(),
                crate::diff_session::global_worker_pool().in_use(),
                s.diff_loader.outstanding_count(),
            )
        }).unwrap_or_default();
        details.push_str(&pre_cleanup);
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
            "A6_R2_SCROLL_EXTERNAL_INVALIDATE_STATUS={}\nA6_R2_EXTERNAL_CHECK_RESOURCE_STATUS={}\nA6_R2_GENERATION_CLEANUP_STATUS={}\nA6_R2_DIRECT_EDIT_SAVE_STATUS={}\nA6_R2_LARGE_SELECT_COPY_STATUS={}\nA6_R2_LARGE_READONLY_STATUS={}\nA6_R2_COPY_RESERVATION_STATUS={}\nA6_R2_RESOURCE_LIMITS_STATUS={}\nA6_R2_CLEANUP_STATUS={}\nexternal_check_peak={}\nlarge_io_active_peak={}\nlarge_io_outstanding_peak={}\nlarge_io_pending_peak={}\nworker_pool_peak={}\nfinal_large_io_outstanding={}\nfinal_large_io_pending={}\nfinal_large_io_active={}\n",
            status(scroll_ok),
            status(external_ok),
            status(generation_ok),
            status(save_ok),
            status(copy_ok),
            status(readonly_ok),
            status(reservation_ok),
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
        let _ = std::fs::write(root.join("r2-details.txt"), details);
        if std::fs::write(state_path, report).is_ok() {
            let _ = weak.update_in(cx, |_, _, cx| cx.quit());
        }
    })
    .detach();
}
