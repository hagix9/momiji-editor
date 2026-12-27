// SPDX-License-Identifier: Apache-2.0

//! Phase 8-8-5 GUI verification (`#[cfg(feature = "gui-test")]` ONLY).
//!
//! Runs inside the real Shell window and drives the production paths: the file insert fixed
//! to the tab where it started (C), the Undo-capacity refusal of paste and Replace All (B),
//! key bindings changed through the key binding screen's code path and taking effect at once
//! for keys, menus and the function key bar (E–G), the capture of a new key, the scope guard
//! against menu key equivalents, persistence in the user settings, broken settings, and the
//! tab strip in narrow windows (H). Keys go through the real keymap
//! (`Window::dispatch_keystroke`). Real IME, real menus and real mouse input are verified in the
//! real GUI acceptance, not here.
//!
//! The process exits with status 1 when any check fails; the report ends with
//! `P8_8_5_STATUS=PASS|FAIL`.

use std::path::PathBuf;
use std::time::Duration;

use gpui::{
    Action, AsyncWindowContext, Context, EntityInputHandler, Focusable, KeyContext, Keystroke,
    WeakEntity, Window, px, size,
};
use momiji_core::{BytePos, Selection};

use super::a6_harness::wait_for;
use super::tab_ops::{self, CloseSet};
use super::{Shell, function_keys};
use crate::keymap::Keymap;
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
            "P8_8_5_{id}={} {detail}",
            if ok { "PASS" } else { "FAIL" }
        ));
        let partial = self.state_path.with_file_name("fixture.partial");
        let _ = std::fs::write(partial, self.lines.join("\n"));
    }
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

fn active_text(s: &Shell, cx: &Context<Shell>) -> String {
    let view = s.editor.read(cx).view;
    text_of(s, cx, view)
}

fn active_view(s: &Shell, cx: &Context<Shell>) -> ViewId {
    s.editor.read(cx).view
}

fn select(s: &mut Shell, cx: &mut Context<Shell>, sels: Vec<Selection>) {
    s.editor.update(cx, |ed, _| {
        let view = ed.view;
        let _ = ed
            .app
            .dispatch(view, CommandId::SetSelection, CommandArgs::Selections(sels));
    });
}

fn caret(p: usize) -> Selection {
    Selection::caret(BytePos(p))
}

fn notice(s: &Shell) -> String {
    s.notice.as_ref().map(|n| n.to_string()).unwrap_or_default()
}

fn keystroke(key: &str) -> Keystroke {
    super::test_os::key(key)
}

fn context(names: &[&'static str]) -> KeyContext {
    let mut c = KeyContext::default();
    for n in names {
        c.add(*n);
    }
    c
}

fn resolved(cx: &Context<Shell>, key: &str, stack: &[KeyContext]) -> Option<Box<dyn Action>> {
    let keymap = cx.key_bindings();
    let keymap = keymap.borrow();
    let (bindings, _) = keymap.bindings_for_input(&[keystroke(key)], stack);
    bindings.first().map(|b| b.action().boxed_clone())
}

/// Keys of `action` in the GPUI keymap (what `set_menus` shows next to a menu item).
fn bound_keys(cx: &Context<Shell>, action: &dyn Action) -> Vec<String> {
    let keymap = cx.key_bindings();
    let keymap = keymap.borrow();
    let mut keys: Vec<String> = keymap
        .bindings()
        .filter(|b| b.action().partial_eq(action))
        .map(|b| {
            b.keystrokes()
                .iter()
                .map(|k| crate::keymap::canonical(&k.unparse()).unwrap_or_default())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();
    keys.sort();
    keys
}

async fn pause(cx: &mut AsyncWindowContext, ms: u64) {
    cx.background_executor()
        .timer(Duration::from_millis(ms))
        .await;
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

async fn new_doc(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext, text: &str) -> ViewId {
    let t = text.to_owned();
    let view = weak
        .update_in(cx, |s, w, cx| {
            s.new_tab(w, cx);
            s.editor.update(cx, |ed, cx| {
                ed.replace_text_in_range(None, &t, w, cx);
            });
            active_view(s, cx)
        })
        .expect("shell alive");
    pause(cx, 30).await;
    view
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

fn set_keymap(s: &mut Shell, cx: &mut Context<Shell>, keymap: Keymap) {
    s.commit_keymap(keymap, cx);
}

/// Width of the tab strip (the scroll area holding the tabs) as last laid out.
/// B1: the document text and (dirty, revision).
type B1State = (String, Option<(bool, momiji_core::Revision)>);

fn tab_strip_width(s: &Shell) -> f32 {
    f32::from(s.tabs_scroll.bounds().size.width)
}

pub(super) fn run(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    cx.spawn_in(window, async move |weak, cx| {
        let root = state_path
            .parent()
            .expect("validated fixture path")
            .join("p885");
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
            s.apply_style(w, cx);
        });

        // ---- C1: an insert that started in tab A goes to A at the selection it started with,
        //      and one Undo removes it.
        let va = new_doc(&weak, cx, "AAA\n").await;
        let c1 = weak
            .update_in(cx, |s, w, cx| {
                select(s, cx, vec![caret(1)]);
                let target = s.file_insert_target(cx);
                let ok = target
                    .as_ref()
                    .is_some_and(|t| s.insert_file_text(t, "xyz", w, cx));
                let after = text_of(s, cx, va);
                s.editor.update(cx, |ed, _| {
                    let _ = ed.app.dispatch(va, CommandId::Undo, CommandArgs::None);
                });
                let undone = text_of(s, cx, va);
                (ok && after == "AxyzAA\n" && undone == "AAA\n", format!("after={after:?} undone={undone:?}"))
            })
            .unwrap_or_default();
        r.check("C1_INSERT_AT_START_TARGET_ONE_UNDO", c1.0, c1.1);

        // ---- C2: switched to tab B before completion: nothing is inserted anywhere.
        let c2 = {
            let target = weak
                .update_in(cx, |s, _, cx| {
                    select(s, cx, vec![caret(0)]);
                    s.file_insert_target(cx)
                })
                .ok()
                .flatten();
            let vb = new_doc(&weak, cx, "BBB\n").await;
            weak.update_in(cx, |s, w, cx| {
                let ok = target.as_ref().is_some_and(|t| s.insert_file_text(t, "xyz", w, cx));
                let (ta, tb) = (text_of(s, cx, va), text_of(s, cx, vb));
                (
                    !ok && ta == "AAA\n" && tb == "BBB\n" && active_view(s, cx) == vb,
                    format!("inserted={ok} a={ta:?} b={tb:?} notice={:?}", notice(s)),
                )
            })
            .unwrap_or_default()
        };
        r.check("C2_TAB_SWITCH_REFUSED", c2.0, c2.1);
        reset_tabs(&weak, cx).await;

        // ---- C3: the target tab was closed before completion.
        let c3 = {
            let _va = new_doc(&weak, cx, "AAA\n").await;
            let target = weak.update_in(cx, |s, _, cx| s.file_insert_target(cx)).ok().flatten();
            let _ = weak.update_in(cx, |s, w, cx| {
                // Close every tab but the first one (the target is the last).
                let id = s.tabs.first().map(|t| t.id);
                tab_ops::set_close_prompt_answer(Some(1));
                if let Some(id) = id
                    && s.tabs.len() > 1
                {
                    s.close_tab_set(id, CloseSet::Others, w, cx);
                }
            });
            let _ = queue_done(&weak, cx).await;
            tab_ops::set_close_prompt_answer(None);
            weak.update_in(cx, |s, w, cx| {
                let before = active_text(s, cx);
                let ok = target.as_ref().is_some_and(|t| s.insert_file_text(t, "xyz", w, cx));
                let after = active_text(s, cx);
                (!ok && before == after, format!("inserted={ok} shown={after:?} notice={:?}", notice(s)))
            })
            .unwrap_or_default()
        };
        r.check("C3_TAB_CLOSED_REFUSED", c3.0, c3.1);
        reset_tabs(&weak, cx).await;

        // ---- C4: the document was edited, the caret moved, it became read-only, or a
        //      composition started: each refused, nothing changes.
        let va = new_doc(&weak, cx, "AAA\n").await;
        let mut c4 = Vec::new();
        for case in ["edited", "caret", "read_only", "ime"] {
            let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![caret(0)]));
            let target = weak.update_in(cx, |s, _, cx| s.file_insert_target(cx)).ok().flatten();
            match case {
                "edited" => {
                    let _ = weak.update_in(cx, |s, w, cx| {
                        s.editor.update(cx, |ed, cx| ed.replace_text_in_range(None, "e", w, cx));
                    });
                }
                "caret" => {
                    let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![caret(2)]));
                }
                "read_only" => {
                    let _ = weak.update_in(cx, |s, _, cx| {
                        s.editor.update(cx, |ed, _| {
                            let _ = ed.app.set_view_read_only(va, true);
                        });
                    });
                }
                _ => compose(&weak, cx, "あ").await,
            }
            let res = weak
                .update_in(cx, |s, w, cx| {
                    let before = text_of(s, cx, va);
                    let ok = target.as_ref().is_some_and(|t| s.insert_file_text(t, "xyz", w, cx));
                    let after = text_of(s, cx, va);
                    cancel_composition(s, cx);
                    s.editor.update(cx, |ed, _| {
                        let _ = ed.app.set_view_read_only(va, false);
                    });
                    (case, !ok && before == after && !after.contains("xyz"), notice(s))
                })
                .unwrap_or(("?", false, String::new()));
            c4.push(res);
        }
        r.check(
            "C4_EDIT_CARET_READONLY_IME_REFUSED",
            c4.iter().all(|(case, ok, n)| {
                *ok && n.contains(match *case {
                    "edited" => "文書が変更",
                    "caret" => "カーソル",
                    "read_only" => "読み取り専用",
                    _ => "変換中",
                })
            }),
            format!("{c4:?}"),
        );

        // ---- C5: a newer insert supersedes an older one; the old result is never applied.
        let c5 = weak
            .update_in(cx, |s, w, cx| {
                select(s, cx, vec![caret(0)]);
                let old = s.file_insert_target(cx);
                let new = s.file_insert_target(cx);
                let old_ok = old.as_ref().is_some_and(|t| s.insert_file_text(t, "OLD", w, cx));
                let new_ok = new.as_ref().is_some_and(|t| s.insert_file_text(t, "NEW", w, cx));
                let text = text_of(s, cx, va);
                (!old_ok && new_ok && text.starts_with("NEW") && !text.contains("OLD"), format!("text={text:?}"))
            })
            .unwrap_or_default();
        r.check("C5_OLD_RESULT_NEVER_APPLIED", c5.0, c5.1);

        // ---- B1: inserting, pasting or Replace All beyond the Undo capacity is refused and
        //      changes nothing (text, dirty, history).
        let huge = "x".repeat(33 * 1024 * 1024);
        let b1 = {
            let state = |s: &Shell, cx: &Context<Shell>| {
                let st = s.editor.read(cx).app.view_state(va).ok();
                (text_of(s, cx, va), st.map(|st| (st.dirty, st.revision)))
            };
            let before = weak.update_in(cx, |s, _, cx| state(s, cx)).ok();
            let insert = weak
                .update_in(cx, |s, w, cx| {
                    select(s, cx, vec![caret(0)]);
                    let t = s.file_insert_target(cx);
                    t.as_ref().is_some_and(|t| s.insert_file_text(t, &huge, w, cx))
                })
                .unwrap_or(true);
            let after_insert = weak.update_in(cx, |s, _, cx| (state(s, cx), notice(s))).ok();
            // The fixture editor ignores the clipboard (`isolated`); the real Paste path is used
            // here for this one step (the clipboard is restored at the end of the run). The
            // refusal of an editor action is reported in the status bar (`last_error`).
            let _ = weak.update_in(cx, |s, _, cx| {
                crate::native::clipboard::write(cx, gpui::ClipboardItem::new_string(huge.clone()));
                s.notice = None;
                s.editor.update(cx, |ed, _| {
                    ed.isolated = false;
                    ed.last_error = None;
                });
            });
            key(&weak, cx, "cmd-v").await;
            let after_paste = weak
                .update_in(cx, |s, _, cx| {
                    let ed = s.editor.read(cx);
                    let shown = ed
                        .last_error
                        .as_ref()
                        .map(|e| super::files::describe_error(e, Language::Japanese).to_owned())
                        .unwrap_or_default();
                    (state(s, cx), shown)
                })
                .ok();
            let _ = weak.update_in(cx, |s, _, cx| {
                s.editor.update(cx, |ed, _| ed.isolated = true);
            });
            let replace_all = weak
                .update_in(cx, |s, _, cx| {
                    s.editor.update(cx, |ed, _| {
                        ed.app.dispatch(
                            va,
                            CommandId::ReplaceAll,
                            CommandArgs::Replace {
                                pattern: "A".into(),
                                replacement: huge.clone(),
                                options: momiji_core::SearchOptions::default(),
                            },
                        )
                    })
                })
                .ok();
            let after_replace = weak.update_in(cx, |s, _, cx| state(s, cx)).ok();
            let same = |a: &Option<(B1State, String)>| {
                a.as_ref().map(|(st, _)| st) == before.as_ref()
            };
            let refused_notice = |a: &Option<(_, String)>| {
                a.as_ref().is_some_and(|(_, n): &(_, String)| n.contains("元に戻せなく"))
            };
            (
                !insert
                    && same(&after_insert)
                    && refused_notice(&after_insert)
                    && same(&after_paste)
                    && refused_notice(&after_paste)
                    && matches!(replace_all, Some(Err(crate::AppError::Edit(momiji_core::EditError::SizeLimit))))
                    && after_replace == before,
                format!(
                    "insert={insert} insert_same={} paste_same={} paste_notice={} replace_all_err={}",
                    same(&after_insert),
                    same(&after_paste),
                    refused_notice(&after_paste),
                    matches!(replace_all, Some(Err(crate::AppError::Edit(momiji_core::EditError::SizeLimit))))
                ),
            )
        };
        drop(huge);
        r.check("B1_UNDO_CAPACITY_REFUSAL_INSERT_PASTE_REPLACE_ALL", b1.0, b1.1);
        reset_tabs(&weak, cx).await;

        // ---- K1: a changed key works at once, the old key no longer does, and the menus'
        //      shortcut source (the keymap) shows only the new key.
        let vk = new_doc(&weak, cx, "abc\ndef\nghi\njkl\nmno\npqr\n").await;
        let _ = weak.update_in(cx, |s, _, cx| {
            let mut k = Keymap::default();
            let _ = k.assign("edit.join_lines", &super::test_os::key_text("cmd-u"), false);
            set_keymap(s, cx, k);
            select(s, cx, vec![caret(0)]);
        });
        let before = weak.update_in(cx, |s, _, cx| text_of(s, cx, vk)).unwrap_or_default();
        key(&weak, cx, "cmd-j").await;
        let after_old = weak.update_in(cx, |s, _, cx| text_of(s, cx, vk)).unwrap_or_default();
        key(&weak, cx, "cmd-u").await;
        let after_new = weak.update_in(cx, |s, _, cx| text_of(s, cx, vk)).unwrap_or_default();
        let menu_keys = weak
            .update_in(cx, |_, _, cx| bound_keys(cx, &super::JoinLines))
            .unwrap_or_default();
        r.check(
            "K1_CHANGED_KEY_IMMEDIATE_OLD_KEY_GONE",
            after_old == before && after_new != before && menu_keys == [super::test_os::key_text("cmd-u")],
            format!("old_key_changed={} new_key_changed={} menu_keys={menu_keys:?}", after_old != before, after_new != before),
        );

        // ---- K2: a removed key does nothing, including the editor's own ⌘C/⌘V/⌘Z handling.
        let k2 = {
            // The fixture editor ignores the clipboard (`isolated`); the real Copy path is used
            // for this check (review cycle 1, M4). Control: with ⌘C bound, it copies.
            let _ = weak.update_in(cx, |s, _, cx| {
                set_keymap(s, cx, Keymap::default());
                s.editor.update(cx, |ed, _| ed.isolated = false);
                crate::native::clipboard::write(cx, gpui::ClipboardItem::new_string("CLIP".into()));
                select(s, cx, vec![Selection { anchor: BytePos(0), head: BytePos(3) }]);
            });
            focus_editor(&weak, cx).await;
            key(&weak, cx, "cmd-c").await;
            let control = weak
                .update_in(cx, |_, _, cx| crate::native::clipboard::read(cx).and_then(|c| c.text()))
                .ok()
                .flatten();
            let _ = weak.update_in(cx, |s, _, cx| {
                let mut k = Keymap::default();
                let _ = k.unbind("edit.copy");
                let _ = k.unbind("edit.undo");
                set_keymap(s, cx, k);
                crate::native::clipboard::write(cx, gpui::ClipboardItem::new_string("CLIP".into()));
                select(s, cx, vec![Selection { anchor: BytePos(0), head: BytePos(3) }]);
            });
            key(&weak, cx, "cmd-c").await;
            let clip = weak
                .update_in(cx, |_, _, cx| crate::native::clipboard::read(cx).and_then(|c| c.text()))
                .ok()
                .flatten();
            let before = weak.update_in(cx, |s, _, cx| text_of(s, cx, vk)).unwrap_or_default();
            key(&weak, cx, "cmd-z").await;
            let after = weak.update_in(cx, |s, _, cx| text_of(s, cx, vk)).unwrap_or_default();
            let _ = weak.update_in(cx, |s, _, cx| s.editor.update(cx, |ed, _| ed.isolated = true));
            let copied = control.as_deref().is_some_and(|c| c != "CLIP" && !c.is_empty());
            (
                copied && clip.as_deref() == Some("CLIP") && before == after,
                format!("bound_copy={control:?} unbound_clipboard={clip:?} undo_ran={}", before != after),
            )
        };
        r.check("K2_REMOVED_KEY_DOES_NOTHING", k2.0, k2.1);

        // ---- K3: the function key bar shows and runs what its key runs.
        let k3 = {
            let _ = weak.update_in(cx, |s, _, cx| {
                let mut k = Keymap::default();
                let _ = k.assign("edit.duplicate_lines", "f5", true);
                set_keymap(s, cx, k);
                select(s, cx, vec![caret(0)]);
            });
            let shown = weak
                .update_in(cx, |_, _, cx| {
                    function_keys::shown(function_keys::active_keymap(cx), false)
                        .into_iter()
                        .map(|e| (e.key.clone(), e.command.map(|c| c.id)))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let before = weak.update_in(cx, |s, _, cx| text_of(s, cx, vk)).unwrap_or_default();
            key(&weak, cx, "f5").await;
            let after = weak.update_in(cx, |s, _, cx| text_of(s, cx, vk)).unwrap_or_default();
            let f5 = shown.iter().find(|(k, _)| k == "f5").and_then(|(_, c)| *c);
            let extract_free = shown
                .iter()
                .all(|(_, c)| *c != Some("search.extract_matching_lines"));
            (
                f5 == Some("edit.duplicate_lines") && extract_free && after.lines().count() == before.lines().count() + 1,
                format!("f5={f5:?} extract_unbound={extract_free} before={before:?} after={after:?}"),
            )
        };
        r.check("K3_FUNCTION_KEY_BAR_FOLLOWS_KEYMAP", k3.0, k3.1);

        // ---- K4: scopes — a document command does not run in a text field, neither by key
        //      nor as a menu action (the scope guard), and comparison keys stay comparison-only.
        let k4 = {
            let _ = weak.update_in(cx, |s, w, cx| {
                set_keymap(s, cx, Keymap::default());
                s.panels.show_find = true;
                let focus = s.panels.find_input.read(cx).focus_handle(cx);
                w.focus(&focus);
            });
            pause(cx, 40).await;
            let before = weak.update_in(cx, |s, _, cx| text_of(s, cx, vk)).unwrap_or_default();
            let overwrite_before = weak.update_in(cx, |s, _, cx| s.editor.read(cx).overwrite()).unwrap_or_default();
            let _ = cx.update(|w, app| {
                w.dispatch_keystroke(keystroke("cmd-d"), app);
                w.dispatch_action(Box::new(super::DuplicateLines), app);
                w.dispatch_action(Box::new(super::ToggleLineComment), app);
                // The editing commands also refuse a focused text field themselves
                // (`edit_refusal`); the overwrite toggle has no check of its own, so only the
                // scope guard keeps it (and its menu key equivalent) out of a text field.
                w.dispatch_action(Box::new(super::ToggleOverwrite), app);
            });
            pause(cx, 60).await;
            let after = weak.update_in(cx, |s, _, cx| text_of(s, cx, vk)).unwrap_or_default();
            let overwrite_after = weak.update_in(cx, |s, _, cx| s.editor.read(cx).overwrite()).unwrap_or_default();
            let ctx = weak
                .update_in(cx, |_, _, cx| {
                    let editor = [context(&["MomijiShell"]), context(&["MomijiEditor"])];
                    (
                        resolved(cx, "alt-left", &editor).map(|a| a.name()),
                        resolved(cx, "f2", &[context(&["MomijiShell"]), context(&["MomijiTextInput"])])
                            .map(|a| a.name()),
                    )
                })
                .unwrap_or_default();
            let _ = weak.update_in(cx, |s, _, _| s.panels.show_find = false);
            (
                before == after && overwrite_before == overwrite_after && ctx.0.is_none() && ctx.1.is_none(),
                format!(
                    "doc_changed_from_field={} overwrite_toggled_from_field={} alt_left_in_editor={:?} f2_in_field={:?}",
                    before != after,
                    overwrite_before != overwrite_after,
                    ctx.0,
                    ctx.1
                ),
            )
        };
        r.check("K4_SCOPES_AND_MENU_GUARD", k4.0, k4.1);

        // ---- K5: while composing, a custom key does not edit the document.
        let k5 = {
            let _ = weak.update_in(cx, |s, _, cx| {
                let mut k = Keymap::default();
                let _ = k.assign("edit.join_lines", &super::test_os::key_text("cmd-u"), false);
                set_keymap(s, cx, k);
                select(s, cx, vec![caret(0)]);
            });
            focus_editor(&weak, cx).await;
            compose(&weak, cx, "にほん").await;
            let before = weak.update_in(cx, |s, _, cx| text_of(s, cx, vk)).unwrap_or_default();
            let _ = cx.update(|w, app| {
                w.dispatch_keystroke(keystroke("cmd-u"), app);
            });
            pause(cx, 40).await;
            weak.update_in(cx, |s, _, cx| {
                let after = text_of(s, cx, vk);
                let composing = s.any_ime_composing(cx);
                cancel_composition(s, cx);
                (before == after && composing, format!("changed={} still_composing={composing} notice={:?}", before != after, notice(s)))
            })
            .unwrap_or_default()
        };
        r.check("K5_CUSTOM_KEY_REFUSED_WHILE_COMPOSING", k5.0, k5.1);

        // ---- K6: capturing a new key takes the keystroke (it runs no command); a conflict
        //      changes nothing until the user replaces.
        let k6 = {
            let _ = weak.update_in(cx, |s, w, cx| {
                set_keymap(s, cx, Keymap::default());
                select(s, cx, vec![caret(0)]);
                s.panels.show_settings = true;
                if !s.keymap_panel.open {
                    s.toggle_keymap_panel(w, cx);
                }
                s.start_key_capture_for_test("edit.join_lines", w, cx);
            });
            pause(cx, 30).await;
            let before = weak.update_in(cx, |s, _, cx| text_of(s, cx, vk)).unwrap_or_default();
            let _ = cx.update(|w, app| {
                w.dispatch_keystroke(keystroke("cmd-d"), app);
            });
            pause(cx, 60).await;
            let mid = weak
                .update_in(cx, |s, _, cx| {
                    (
                        text_of(s, cx, vk),
                        s.keymap_panel.pending.is_some(),
                        function_keys::active_keymap(cx).keys("edit.join_lines").to_vec(),
                    )
                })
                .unwrap_or_default();
            let _ = weak.update_in(cx, |s, _, cx| s.replace_pending_key_change_for_test(cx));
            let after = weak
                .update_in(cx, |s, _, cx| {
                    let k = function_keys::active_keymap(cx);
                    (k.keys("edit.join_lines").to_vec(), k.keys("edit.duplicate_lines").to_vec(), s.keymap_panel.capture_sub.is_none())
                })
                .unwrap_or_default();
            (
                mid.0 == before && mid.1 && mid.2 == [super::test_os::key_text("cmd-j")] && after.0 == [super::test_os::key_text("cmd-d")] && after.1.is_empty() && after.2,
                format!("ran_command={} conflict_shown={} before_replace={:?} after={:?}", mid.0 != before, mid.1, mid.2, after),
            )
        };
        r.check("K6_CAPTURE_AND_EXPLICIT_CONFLICT_REPLACE", k6.0, k6.1);

        // ---- K7: the change is saved in the user settings and read back the same. The file is
        //      written on a background thread: wait (bounded) for it to land.
        let saved_key = crate::keymap::setting_text(&super::test_os::key_text("cmd-d"));
        for _ in 0..60 {
            let landed = super::user_settings_path()
                .and_then(|p| std::fs::read_to_string(p).ok())
                .is_some_and(|t| t.contains(&format!("keys.edit.join_lines = \"{saved_key}\"")) || t.contains(&format!("\"keys.edit.join_lines\" = \"{saved_key}\"")));
            if landed {
                break;
            }
            pause(cx, 50).await;
        }
        let k7 = weak
            .update_in(cx, |s, _, cx| {
                let saved = s.user_settings_layer.entries().get("keys.edit.join_lines").cloned();
                let path = super::user_settings_path();
                let on_disk = path
                    .as_ref()
                    .and_then(|p| std::fs::read_to_string(p).ok())
                    .unwrap_or_default();
                let (reloaded, issues) = Keymap::from_settings(s.user_settings_layer.entries());
                let same = &reloaded == function_keys::active_keymap(cx);
                (
                    saved.as_deref() == Some(saved_key.as_str()) && on_disk.contains("keys.edit.join_lines") && same && issues.is_empty(),
                    format!("saved={saved:?} on_disk={} reload_same={same} issues={}", on_disk.contains("keys.edit.join_lines"), issues.len()),
                )
            })
            .unwrap_or_default();
        r.check("K7_SAVED_AND_RELOADED", k7.0, k7.1);

        // ---- K7B: a capture whose focus moved away (a click into the document) ends without
        //      taking the next keystroke (review cycle 1, M1).
        let k7b = {
            let before = weak.update_in(cx, |_, _, cx| function_keys::active_keymap(cx).clone()).ok();
            let _ = weak.update_in(cx, |s, w, cx| {
                s.panels.show_settings = true;
                if !s.keymap_panel.open {
                    s.toggle_keymap_panel(w, cx);
                }
                s.start_key_capture_for_test("edit.duplicate_lines", w, cx);
            });
            pause(cx, 30).await;
            focus_editor(&weak, cx).await;
            let _ = weak.update_in(cx, |s, _, cx| select(s, cx, vec![caret(0)]));
            let text0 = weak.update_in(cx, |s, _, cx| text_of(s, cx, vk)).unwrap_or_default();
            // ⌘D is "join lines" since K6: the keystroke does its usual work in the document.
            let _ = cx.update(|w, app| {
                w.dispatch_keystroke(keystroke("cmd-d"), app);
            });
            pause(cx, 60).await;
            let res = weak
                .update_in(cx, |s, _, cx| {
                    let same = before.as_ref() == Some(function_keys::active_keymap(cx));
                    let ended = s.keymap_panel.capturing.is_none();
                    let worked = text_of(s, cx, vk) != text0;
                    (
                        same && ended && worked && s.keymap_panel.pending.is_none(),
                        format!(
                            "keymap_unchanged={same} capture_ended={ended} key_worked_in_document={worked} pending={}",
                            s.keymap_panel.pending.is_some()
                        ),
                    )
                })
                .unwrap_or_default();
            key(&weak, cx, "cmd-z").await;
            res
        };
        r.check("K7B_CAPTURE_ENDS_WHEN_FOCUS_MOVES", k7b.0, k7b.1);

        // ---- K7C: closing the panel while its search box has the focus gives the focus back
        //      to the document, so ⌘, (and every menu item) still works (real GUI acceptance).
        let k7c = {
            let _ = weak.update_in(cx, |s, w, cx| {
                s.panels.show_settings = true;
                if !s.keymap_panel.open {
                    s.toggle_keymap_panel(w, cx);
                }
                if let Some(input) = &s.keymap_panel.search {
                    input.read(cx).focus_handle(cx).focus(w);
                }
            });
            pause(cx, 30).await;
            let _ = weak.update_in(cx, |s, w, cx| s.toggle_keymap_panel(w, cx));
            pause(cx, 30).await;
            let focused = weak
                .update_in(cx, |s, w, cx| s.editor.read(cx).focus.is_focused(w))
                .unwrap_or(false);
            let _ = cx.update(|w, app| {
                w.dispatch_keystroke(keystroke("cmd-,"), app);
            });
            pause(cx, 60).await;
            let closed = weak
                .update_in(cx, |s, _, _| !s.panels.show_settings)
                .unwrap_or(false);
            let _ = weak.update_in(cx, |s, _, cx| {
                s.panels.show_settings = false;
                cx.notify();
            });
            (
                focused && closed,
                format!("editor_focused_after_close={focused} cmd_comma_closed_settings={closed}"),
            )
        };
        r.check("K7C_PANEL_CLOSE_KEEPS_KEYS_REACHABLE", k7c.0, k7c.1);

        // ---- K8: broken settings: the bad entries are not used, a notice says so, the
        //      defaults stay, and the settings screen key (⌘,) still works.
        let k8 = weak
            .update_in(cx, |s, _, cx| {
                let entries = s.user_settings_layer.entries_mut();
                entries.insert("keys.edit.indent".into(), crate::keymap::setting_text(&super::test_os::key_text("cmd-s")));
                entries.insert("keys.no.such.command".into(), "Cmd+Y".into());
                entries.insert("keys.edit.unindent".into(), "Bogus+Key".into());
                entries.insert("keys.view.toggle_settings".into(), "none".into());
                s.notice = None;
                s.reload_keymap_from_settings(cx);
                let k = function_keys::active_keymap(cx);
                let settings_key = resolved(cx, "cmd-,", &[context(&["MomijiShell"]), context(&["MomijiEditor"])])
                    .map(|a| a.name());
                let ok = k.keys("edit.indent") == [super::test_os::key_text("cmd-]")]
                    && k.keys("edit.unindent") == [super::test_os::key_text("cmd-[")]
                    && k.keys("file.save") == [super::test_os::key_text("cmd-s")]
                    && settings_key.is_some()
                    && notice(s).contains("キー割り当て");
                (ok, format!("indent={:?} settings_key={settings_key:?} notice={:?}", k.keys("edit.indent"), notice(s)))
            })
            .unwrap_or_default();
        r.check("K8_BROKEN_SETTINGS_RECOVER", k8.0, k8.1);

        // ---- K9: restore all defaults.
        let k9 = weak
            .update_in(cx, |s, _, cx| {
                for key in ["keys.edit.indent", "keys.no.such.command", "keys.edit.unindent", "keys.view.toggle_settings"] {
                    s.user_settings_layer.entries_mut().remove(key);
                }
                s.commit_keymap(Keymap::default(), cx);
                let all_default = function_keys::active_keymap(cx).is_all_default();
                let left = s
                    .user_settings_layer
                    .entries()
                    .keys()
                    .filter(|k| k.starts_with("keys.") && crate::keymap::find(&k[5..]).is_some())
                    .count();
                (all_default && left == 0, format!("all_default={all_default} table_entries_left={left}"))
            })
            .unwrap_or_default();
        r.check("K9_RESTORE_ALL_DEFAULTS", k9.0, k9.1);
        // Phase 9-5: the system's panels get the standard editing commands from the menu bar.
        let k10 = weak
            .update(cx, |_, cx| super::test_os::menu_edit_commands(cx))
            .unwrap_or_default();
        let want = [("copy:", "cmd-c"), ("cut:", "cmd-x"), ("paste:", "cmd-v"), ("selectAll:", "cmd-a")];
        let ok = k10.iter().map(|(n, k)| (n.as_str(), k.as_str())).eq(want);
        r.check("K10_SYSTEM_PANELS_GET_EDIT_KEYS", ok, format!("{k10:?}"));
        let _ = weak.update_in(cx, |s, w, cx| {
            if s.keymap_panel.open {
                s.toggle_keymap_panel(w, cx);
            }
            s.panels.show_settings = false;
        });
        reset_tabs(&weak, cx).await;

        // ---- H1: narrow windows keep the tab strip usable (it never collapses to zero).
        let mut h1 = Vec::new();
        for _ in 0..55 {
            let _ = weak.update_in(cx, |s, w, cx| s.new_tab(w, cx));
        }
        pause(cx, 50).await;
        let original = cx.update(|w, _| w.bounds().size).ok();
        // From wide to narrow (the strip keeps its scroll offset while the window narrows, so
        // the current tab, at the right end, must be brought back into view).
        let mut visible = Vec::new();
        for width in [1024.0_f32, 800., 640., 550., 470.] {
            let _ = cx.update(|w, _| w.resize(size(px(width), px(600.))));
            pause(cx, 250).await;
            let res = weak
                .update_in(cx, |s, w, _| {
                    visible.push(active_tab_in_view(s));
                    (width, f32::from(w.viewport_size().width), tab_strip_width(s))
                })
                .unwrap_or_default();
            h1.push(res);
        }
        if let Some(size) = original {
            let _ = cx.update(|w, _| w.resize(size));
        }
        pause(cx, 100).await;
        r.check(
            "H1_TAB_STRIP_NEVER_COLLAPSES",
            // The scrolling tab area is the left part (minimum `TAB_STRIP_MIN_WIDTH`) less the
            // logo and the + button (about 58 px; review cycle 1, M4).
            h1.iter().all(|(_, _, strip)| *strip >= super::TAB_STRIP_MIN_WIDTH - 64.0)
                && visible.len() == h1.len()
                && visible.iter().all(|v| *v),
            format!("(requested, viewport, strip)={h1:?} current_tab_in_view={visible:?}"),
        );
        reset_tabs(&weak, cx).await;

        let mut report = r.lines.join("\n");
        report.push_str(&format!(
            "\nP8_8_5_STATUS={}\n",
            if r.pass { "PASS" } else { "FAIL" }
        ));
        let _ = std::fs::remove_dir_all(&root);
        super::harness::finish(&weak, cx, &state_path, &report, r.pass);
    })
    .detach();
}

/// Whether the current tab lies inside the visible part of the scrolling tab strip (as last
/// laid out; GPUI keeps the children's unscrolled bounds and the scroll offset apart).
fn active_tab_in_view(s: &Shell) -> bool {
    let strip = s.tabs_scroll.bounds();
    let offset = s.tabs_scroll.offset();
    s.tabs_scroll.bounds_for_item(s.active).is_some_and(|tab| {
        let left = tab.left() + offset.x;
        let right = tab.right() + offset.x;
        left >= strip.left() - px(1.) && right <= strip.right() + px(1.)
    })
}
