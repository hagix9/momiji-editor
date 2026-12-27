// SPDX-License-Identifier: Apache-2.0

//! Phase 8-8-1 GUI verification (`#[cfg(feature = "gui-test")]` ONLY).
//!
//! Runs inside the real Shell window:
//! - keystrokes go through `Window::dispatch_keystroke`, i.e. the real keymap,
//!   key contexts and the editor's key handling;
//! - the keymap is queried for every built-in context the bar or the diff
//!   keys depend on, and every function-key label is checked against the
//!   binding that its key actually resolves to;
//! - documents are opened with the production open path and saved with the
//!   production save path (`begin_save_with_encoding`), and the bytes on disk
//!   are checked.
//!
//! The process exits with status 1 when any check fails (IA-04); the report
//! always ends with `P8_8_1_STATUS=PASS|FAIL`.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gpui::{Action, AsyncWindowContext, Context, KeyContext, Keystroke, WeakEntity, Window};
use momiji_core::{BytePos, Selection};
use momiji_storage::Encoding;

use super::Shell;
use super::a6_harness::wait_for;
use super::function_keys;
use crate::settings::Language;
use crate::storage::{
    SaveTestFailpoint, clear_save_test_failpoint, set_save_test_failpoint_for_path,
};
use crate::{CommandArgs, CommandId, SaveEncoding, ViewId};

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

fn read_only(s: &Shell, cx: &Context<Shell>, view: ViewId) -> Option<bool> {
    s.editor
        .read(cx)
        .app
        .view_state(view)
        .ok()
        .map(|st| st.read_only)
}

fn encoding_of(s: &Shell, cx: &Context<Shell>, view: ViewId) -> Option<(Encoding, bool)> {
    let info = s.editor.read(cx).app.file_info(view).ok()?;
    Some((info.encoding, info.has_bom))
}

fn idle_save(s: &Shell, cx: &Context<Shell>, view: ViewId) -> bool {
    s.editor
        .read(cx)
        .app
        .view_state(view)
        .is_ok_and(|st| !matches!(st.save, crate::SaveStatus::InProgress))
}

fn caret(s: &Shell, cx: &Context<Shell>, view: ViewId) -> Option<(usize, usize)> {
    let st = s.editor.read(cx).app.view_state(view).ok()?;
    let sel = st.selections.first()?;
    Some((sel.anchor.0, sel.head.0))
}

fn set_caret(s: &mut Shell, cx: &mut Context<Shell>, view: ViewId, at: usize) {
    s.editor.update(cx, |ed, _| {
        let _ = ed.app.dispatch(
            view,
            CommandId::SetSelection,
            CommandArgs::Selections(vec![Selection {
                anchor: BytePos(at),
                head: BytePos(at),
            }]),
        );
    });
}

fn append(s: &mut Shell, cx: &mut Context<Shell>, view: ViewId, text: &str) {
    let end = text_of(s, cx, view).map_or(0, |t| t.len());
    set_caret(s, cx, view, end);
    s.editor.update(cx, |ed, _| {
        let _ = ed.app.dispatch(
            view,
            CommandId::ReplaceSelection,
            CommandArgs::Text(text.to_owned()),
        );
    });
}

fn enc(text: &str, encoding: Encoding, bom: bool) -> Vec<u8> {
    momiji_storage::encode(text, encoding, bom, None).unwrap_or_default()
}

async fn quiet(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext, ms: u64) {
    let until = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < until {
        let _ = weak.update_in(cx, |_, _, cx| cx.notify());
        cx.background_executor()
            .timer(Duration::from_millis(16))
            .await;
    }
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
        let view = s.editor.read(cx).view;
        let at = s.editor.read(cx).app.document_path(view).ok().flatten()?;
        (at == path && s.phase7.external_watchers.contains_key(&view)).then_some(view)
    })
    .await
}

/// Saves `view` (in place when `path` is None) in `chosen` and waits until the
/// save has finished.
async fn save_with(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    view: ViewId,
    path: Option<PathBuf>,
    chosen: SaveEncoding,
) -> bool {
    let started = weak
        .update_in(cx, |s, w, cx| {
            s.notice = None;
            s.begin_save_with_encoding(view, path, Some(chosen), w, cx);
        })
        .is_ok();
    quiet(weak, cx, 120).await;
    started
        && wait_for(weak, cx, |s, _, cx| {
            (idle_save(s, cx, view) && s.pending_save_as.is_none()).then_some(())
        })
        .await
        .is_some()
}

fn keystroke(s: &str) -> Keystroke {
    super::test_os::key(s)
}

fn context(names: &[&'static str]) -> KeyContext {
    let mut c = KeyContext::default();
    for n in names {
        c.add(*n);
    }
    c
}

/// The action the keymap resolves `key` to for a focused node with this
/// context stack (outermost first), or None.
fn resolved(cx: &Context<Shell>, key: &str, stack: &[KeyContext]) -> Option<Box<dyn Action>> {
    let keymap = cx.key_bindings();
    let keymap = keymap.borrow();
    let (bindings, _) = keymap.bindings_for_input(&[keystroke(key)], stack);
    bindings.first().map(|b| b.action().boxed_clone())
}

struct Report {
    lines: Vec<String>,
    pass: bool,
    state_path: PathBuf,
}

impl Report {
    fn check(&mut self, id: &str, ok: bool, detail: String) {
        self.pass &= ok;
        self.lines.push(format!(
            "P8_8_1_{id}={} {detail}",
            if ok { "PASS" } else { "FAIL" }
        ));
        let partial = self.state_path.with_file_name("fixture.partial");
        let _ = std::fs::write(partial, self.lines.join("\n"));
    }
}

pub(super) fn run(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    cx.spawn_in(window, async move |weak, cx| {
        let root = state_path
            .parent()
            .expect("validated fixture path")
            .join("p881");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::create_dir_all(&root);
        let mut r = Report {
            lines: Vec::new(),
            pass: true,
            state_path: state_path.clone(),
        };
        let _ = weak.update_in(cx, |s, _, _| s.language = Language::Japanese);

        // ---- K1: Option+Left/Right in a normal editor tab moves by word, and
        // Shift+Option+Left/Right selects by word (real keystroke dispatch).
        let words = root.join("k1-words.txt");
        let _ = std::fs::write(&words, "alpha beta gamma\n");
        let mut k1 = (false, String::from("not opened"));
        if let Some(v) = open(&weak, cx, &words).await {
            let _ = weak.update_in(cx, |s, w, cx| {
                set_caret(s, cx, v, 0);
                let focus = s.editor.read(cx).focus.clone();
                w.focus(&focus);
            });
            quiet(&weak, cx, 100).await;
            let mut steps = Vec::new();
            for key in if cfg!(windows) {
                ["ctrl-right", "ctrl-right", "ctrl-shift-left", "ctrl-left", "ctrl-shift-right"]
            } else {
                ["alt-right", "alt-right", "shift-alt-left", "alt-left", "shift-alt-right"]
            } {
                // Outside any Shell update: the keystroke reaches the Shell's
                // own handlers exactly as a typed key does.
                let _ = cx.update(|w, app| {
                    w.dispatch_keystroke(keystroke(key), app);
                });
                quiet(&weak, cx, 30).await;
                let at = weak.update_in(cx, |s, _, cx| caret(s, cx, v)).ok().flatten();
                steps.push((key, at));
            }
            let unchanged = weak
                .update_in(cx, |s, _, cx| {
                    text_of(s, cx, v).as_deref() == Some("alpha beta gamma\n")
                        && dirty(s, cx, v) == Some(false)
                })
                .unwrap_or(false);
            let got: Vec<_> = steps.iter().map(|(_, at)| *at).collect();
            let expected = vec![
                Some((5, 5)),
                Some((10, 10)),
                Some((10, 6)),
                // Option+Left with a selection: one word left of its start
                // (the text-system convention), then Shift+Option+Right selects.
                Some((0, 0)),
                Some((0, 5)),
            ];
            k1 = (
                unchanged && got == expected,
                format!("steps={steps:?} expected={expected:?} text_unchanged={unchanged}"),
            );
        }
        r.check("K1_OPTION_WORD_MOVE_AND_SELECT", k1.0, k1.1);

        // ---- K2: key contexts. Option+arrows are diff-hunk keys only in a
        // comparison tab, and never inside a text field or the outline tree.
        let k2 = weak
            .update_in(cx, |_, _, cx| {
                let shell = context(&["MomijiShell"]);
                let diff_shell = context(&["MomijiShell", "MomijiDiffTab"]);
                let editor = context(&["MomijiEditor"]);
                let input = context(&["MomijiTextInput"]);
                let tree = context(&["MomijiOutlineTree"]);
                let is = |a: Option<Box<dyn Action>>, b: &dyn Action| {
                    a.is_some_and(|a| a.partial_eq(b))
                };
                let mut bad = Vec::new();
                for key in ["alt-left", "alt-right", "alt-up", "alt-down", "shift-alt-left", "shift-alt-right"] {
                    for (name, stack) in [
                        ("editor", vec![shell.clone(), editor.clone()]),
                        ("diff-input", vec![diff_shell.clone(), input.clone()]),
                        ("diff-tree", vec![diff_shell.clone(), tree.clone()]),
                        ("tree", vec![shell.clone(), tree.clone()]),
                        ("input", vec![shell.clone(), input.clone()]),
                    ] {
                        if let Some(a) = resolved(cx, key, &stack) {
                            // On Windows these two extend the rectangle outside a field.
                            if cfg!(windows)
                                && !name.ends_with("input")
                                && (key == "shift-alt-left"
                                    && a.name().ends_with("::RectExtendLeft")
                                    || key == "shift-alt-right"
                                        && a.name().ends_with("::RectExtendRight"))
                            {
                                continue;
                            }
                            bad.push(format!("{key}@{name}->{}", a.name()));
                        }
                    }
                }
                let diff = vec![diff_shell.clone(), editor.clone()];
                let diff_ok = is(resolved(cx, "alt-down", &diff), &super::DiffNextHunkAction)
                    && is(resolved(cx, "alt-up", &diff), &super::DiffPrevHunkAction)
                    && is(resolved(cx, "alt-right", &diff), &super::DiffMergeLeftToRightAction)
                    && is(resolved(cx, "alt-left", &diff), &super::DiffMergeRightToLeftAction)
                    && is(resolved(cx, "alt-home", &diff), &super::DiffFirstHunkAction)
                    && is(resolved(cx, "alt-end", &diff), &super::DiffLastHunkAction);
                (bad.is_empty() && diff_ok, format!("leaks={bad:?} diff_hunk_keys={diff_ok}"))
            })
            .unwrap_or((false, "update failed".into()));
        r.check("K2_KEY_CONTEXTS", k2.0, k2.1);

        // ---- K3 (A-3): document editing keys are not taken from a focused
        // text field (find/replace/grep/settings/AI/rename), and still work in
        // the editor.
        let k3 = weak
            .update_in(cx, |_, _, cx| {
                let editor = vec![context(&["MomijiShell"]), context(&["MomijiEditor"])];
                let field = vec![context(&["MomijiShell"]), context(&["MomijiTextInput"])];
                let mut bad = Vec::new();
                let keys: [(&str, Box<dyn Action>); 8] = [
                    ("cmd-l", Box::new(super::SelectLine)),
                    ("cmd-d", Box::new(super::DuplicateLines)),
                    ("cmd-shift-k", Box::new(super::DeleteLines)),
                    ("cmd-j", Box::new(super::JoinLines)),
                    ("cmd-]", Box::new(super::IndentLines)),
                    ("cmd-[", Box::new(super::UnindentLines)),
                    ("cmd-f2", Box::new(super::NextBookmarkAction)),
                    ("shift-f2", Box::new(super::PrevBookmarkAction)),
                ];
                for (key, action) in &keys {
                    if !resolved(cx, key, &editor).is_some_and(|a| a.partial_eq(action.as_ref())) {
                        bad.push(format!("{key}: not bound in the editor"));
                    }
                    if let Some(a) = resolved(cx, key, &field) {
                        bad.push(format!("{key}: taken from a text field by {}", a.name()));
                    }
                }
                // Clipboard and undo keys stay global: the Shell routes them to
                // the focused field.
                for key in ["cmd-c", "cmd-v", "cmd-x", "cmd-a", "cmd-z"] {
                    if resolved(cx, key, &field).is_none() {
                        bad.push(format!("{key}: unbound in a text field"));
                    }
                }
                (bad.is_empty(), format!("problems={bad:?}"))
            })
            .unwrap_or((false, "update failed".into()));
        r.check("K3_EDITOR_KEYS_NOT_IN_TEXT_FIELDS", k3.0, k3.1);

        // ---- K4 (review cycle 2): the same actions delivered without the
        // keymap (as a macOS menu key equivalent is) do not edit the document
        // while the find field has focus, and do edit it from the editor.
        let k4_path = root.join("k4.txt");
        let _ = std::fs::write(&k4_path, "one\ntwo\n");
        let mut k4 = (false, String::from("not opened"));
        if let Some(v) = open(&weak, cx, &k4_path).await {
            let _ = weak.update_in(cx, |s, w, cx| {
                set_caret(s, cx, v, 0);
                s.panels.show_find = true;
                let focus = gpui::Focusable::focus_handle(s.panels.find_input.read(cx), cx);
                w.focus(&focus);
                cx.notify();
            });
            quiet(&weak, cx, 120).await;
            let in_field = cx.update(|w, _| super::text_field_has_focus_for_test(w)).unwrap_or(false);
            let actions: [Box<dyn Action>; 6] = [
                Box::new(super::DuplicateLines),
                Box::new(super::DeleteLines),
                Box::new(super::JoinLines),
                Box::new(super::IndentLines),
                Box::new(super::SelectLine),
                Box::new(super::NextBookmarkAction),
            ];
            for action in &actions {
                let a = action.boxed_clone();
                let _ = cx.update(|w, app| w.dispatch_action(a, app));
                quiet(&weak, cx, 30).await;
            }
            let field_untouched = weak
                .update_in(cx, |s, _, cx| {
                    text_of(s, cx, v).as_deref() == Some("one\ntwo\n") && dirty(s, cx, v) == Some(false)
                })
                .unwrap_or(false);
            let _ = weak.update_in(cx, |s, w, cx| {
                s.panels.show_find = false;
                let focus = s.editor.read(cx).focus.clone();
                w.focus(&focus);
                cx.notify();
            });
            quiet(&weak, cx, 120).await;
            let _ = cx.update(|w, app| w.dispatch_action(Box::new(super::DuplicateLines), app));
            quiet(&weak, cx, 60).await;
            let editor_edits = weak
                .update_in(cx, |s, _, cx| text_of(s, cx, v).as_deref() == Some("one\none\ntwo\n"))
                .unwrap_or(false);
            k4 = (
                in_field && field_untouched && editor_edits,
                format!("focus_in_field={in_field} field_untouched={field_untouched} editor_duplicates={editor_edits}"),
            );
        }
        r.check("K4_EDITING_ACTIONS_IGNORE_TEXT_FIELDS", k4.0, k4.1);

        // ---- F1: every label on the function key bar is the action its key
        // resolves to, in both kinds of tab, in Japanese and English.
        let f1 = weak
            .update_in(cx, |_, _, cx| {
                let mut bad = Vec::new();
                let mut shown = Vec::new();
                for diff in [false, true] {
                    let stack = if diff {
                        vec![context(&["MomijiShell", "MomijiDiffTab"]), context(&["MomijiEditor"])]
                    } else {
                        vec![context(&["MomijiShell"]), context(&["MomijiEditor"])]
                    };
                    for entry in function_keys::shown(function_keys::active_keymap(cx), diff) {
                        let want = entry.command.and_then(|c| function_keys::action_for(c.id));
                        match (resolved(cx, &entry.key, &stack), want) {
                            (Some(got), Some(want)) if got.partial_eq(want.as_ref()) => {}
                            (other, _) => bad.push(format!(
                                "{}:{}->{:?}",
                                if diff { "diff" } else { "text" },
                                entry.key,
                                other.map(|a| a.name())
                            )),
                        }
                        shown.push(format!(
                            "{} {}/{}",
                            entry.key_label(),
                            entry.label(true),
                            entry.label(false)
                        ));
                    }
                }
                // F2 inside a text field is the field's (no bar action).
                let in_field = resolved(
                    cx,
                    "f2",
                    &[context(&["MomijiShell"]), context(&["MomijiTextInput"])],
                );
                (
                    bad.is_empty() && shown.len() == 24 && in_field.is_none(),
                    format!("mismatch={bad:?} labels={} f2_in_field={:?}", shown.join(", "), in_field.map(|a| a.name())),
                )
            })
            .unwrap_or((false, "update failed".into()));
        r.check("F1_FUNCTION_KEY_BAR_MATCHES_KEYMAP", f1.0, f1.1);

        // ---- E1 / E2: Japanese UTF-8 of even and of odd byte length opens editable.
        // Phase 8-8-2 (G-1): the E1 fixture is now really even ("日本語\n" is 10 bytes;
        // the earlier "日本語のテキスト\n" was 25 bytes). The item checks that the bytes
        // are valid UTF-8, that their length is even, and that they also read as BOM-less
        // UTF-16LE and UTF-16BE (so the rule before Phase 8-8-1, which asked for a choice
        // whenever more than one strict reading existed, made exactly this file
        // read-only), before checking that it opens editable as UTF-8.
        for (id, name, text, want_even) in [
            ("E1_EVEN_LENGTH_UTF8_EDITABLE", "e1-even.txt", "日本語\n", true),
            ("E2_ODD_LENGTH_UTF8_EDITABLE", "e2-odd.txt", "日本語のテキスト\n", false),
        ] {
            let path = root.join(name);
            let bytes = text.as_bytes();
            let _ = std::fs::write(&path, bytes);
            let detection = momiji_storage::detect(bytes);
            let utf8_valid = std::str::from_utf8(bytes).is_ok();
            let even = bytes.len().is_multiple_of(2);
            let old_rule_ambiguous = detection.candidates.len() > 1
                && detection.candidates.contains(&Encoding::Utf16Le)
                && detection.candidates.contains(&Encoding::Utf16Be);
            let mut result = (false, String::from("not opened"));
            if let Some(v) = open(&weak, cx, &path).await {
                result = weak
                    .update_in(cx, |s, _, cx| {
                        let ro = read_only(s, cx, v);
                        let encoding = encoding_of(s, cx, v);
                        let shape_ok = utf8_valid
                            && even == want_even
                            && (!want_even || old_rule_ambiguous);
                        (
                            shape_ok && ro == Some(false) && encoding == Some((Encoding::Utf8, false)),
                            format!(
                                "bytes={} even={even} utf8_valid={utf8_valid} old_rule_ambiguous={old_rule_ambiguous} candidates={:?} read_only={ro:?} encoding={encoding:?}",
                                bytes.len(),
                                detection.candidates
                            ),
                        )
                    })
                    .unwrap_or((false, "update failed".into()));
            }
            r.check(id, result.0, result.1);
        }

        // ---- S1: UTF-8 -> Shift_JIS in place, through the production save path.
        let s1_path = root.join("s1.txt");
        let s1_text = "保存テスト\r\n二行目\r\n";
        let _ = std::fs::write(&s1_path, s1_text);
        let mut s1 = (false, String::from("not opened"));
        if let Some(v) = open(&weak, cx, &s1_path).await {
            let _ = weak.update_in(cx, |s, _, cx| append(s, cx, v, "追記\r\n"));
            let saved = save_with(&weak, cx, v, None, SaveEncoding::new(Encoding::ShiftJis, false)).await;
            let want = enc(&format!("{s1_text}追記\r\n"), Encoding::ShiftJis, false);
            let disk = std::fs::read(&s1_path).unwrap_or_default();
            s1 = weak
                .update_in(cx, |s, _, cx| {
                    let label = s.format_label(cx).to_string();
                    let ok = saved
                        && disk == want
                        && dirty(s, cx, v) == Some(false)
                        && encoding_of(s, cx, v) == Some((Encoding::ShiftJis, false))
                        && label.starts_with("Shift_JIS");
                    (ok, format!("saved={saved} disk_matches={} label={label:?} notice={:?}", disk == want, s.notice))
                })
                .unwrap_or((false, "update failed".into()));
            // A later ordinary save stays in Shift_JIS.
            let _ = weak.update_in(cx, |s, _, cx| append(s, cx, v, "再保存\r\n"));
            let _ = weak.update_in(cx, |s, w, cx| s.begin_save(v, None, w, cx));
            quiet(&weak, cx, 120).await;
            let _ = wait_for(&weak, cx, |s, _, cx| idle_save(s, cx, v).then_some(())).await;
            let want2 = enc(&format!("{s1_text}追記\r\n再保存\r\n"), Encoding::ShiftJis, false);
            let disk2 = std::fs::read(&s1_path).unwrap_or_default();
            s1.0 &= disk2 == want2;
            s1.1.push_str(&format!(" later_ordinary_save_sjis={}", disk2 == want2));
        }
        r.check("S1_SAVE_IN_SHIFT_JIS_IN_PLACE", s1.0, s1.1);

        // ---- S2: Save As in UTF-16 LE with BOM; the original stays UTF-8.
        let s2_src = root.join("s2-source.txt");
        let s2_dst = root.join("s2-utf16le.txt");
        let s2_text = "別名保存のテスト\n";
        let _ = std::fs::write(&s2_src, s2_text);
        let mut s2 = (false, String::from("not opened"));
        if let Some(v) = open(&weak, cx, &s2_src).await {
            let saved = save_with(&weak, cx, v, Some(s2_dst.clone()), SaveEncoding::new(Encoding::Utf16Le, true)).await;
            let disk = std::fs::read(&s2_dst).unwrap_or_default();
            let original = std::fs::read(&s2_src).unwrap_or_default();
            let want = enc(s2_text, Encoding::Utf16Le, true);
            s2 = weak
                .update_in(cx, |s, _, cx| {
                    let label = s.format_label(cx).to_string();
                    let path = s.editor.read(cx).app.document_path(v).ok().flatten();
                    let ok = saved
                        && disk == want
                        && disk.starts_with(&[0xff, 0xfe])
                        && original == s2_text.as_bytes()
                        && path.as_deref() == Some(s2_dst.as_path())
                        && label.starts_with("UTF-16 LE (BOM)");
                    (ok, format!("saved={saved} bom={} original_unchanged={} label={label:?}", disk.starts_with(&[0xff, 0xfe]), original == s2_text.as_bytes()))
                })
                .unwrap_or((false, "update failed".into()));
        }
        r.check("S2_SAVE_AS_UTF16LE_BOM", s2.0, s2.1);

        // ---- S3: a character Shift_JIS cannot hold is refused with its
        // position; the file, the edits and the encoding stay as they were.
        let s3_path = root.join("s3.txt");
        // "一行目\n" alone is also valid CP932 and opens read-only by design;
        // this text is UTF-8 only.
        let s3_text = "一行目の文章です。\n";
        let _ = std::fs::write(&s3_path, s3_text);
        let mut s3 = (false, String::from("not opened"));
        if let Some(v) = open(&weak, cx, &s3_path).await {
            let _ = weak.update_in(cx, |s, _, cx| append(s, cx, v, "二行😀目\n"));
            let saved = save_with(&weak, cx, v, None, SaveEncoding::new(Encoding::ShiftJis, false)).await;
            let disk = std::fs::read(&s3_path).unwrap_or_default();
            let leftovers = std::fs::read_dir(&root)
                .map(|d| d.filter_map(Result::ok).filter(|e| e.file_name().to_string_lossy().contains(".momiji")).count())
                .unwrap_or(99);
            s3 = weak
                .update_in(cx, |s, _, cx| {
                    let notice = s.notice.as_ref().map(|n| n.to_string()).unwrap_or_default();
                    let ok = saved
                        && disk == s3_text.as_bytes()
                        && dirty(s, cx, v) == Some(true)
                        && text_of(s, cx, v).as_deref() == Some("一行目の文章です。\n二行😀目\n")
                        && encoding_of(s, cx, v) == Some((Encoding::Utf8, false))
                        && notice.contains("2 行 3 桁")
                        && notice.contains("U+1F600")
                        && notice.contains("Shift_JIS")
                        && leftovers == 0;
                    (ok, format!("file_unchanged={} notice={notice:?} temporaries={leftovers}", disk == s3_text.as_bytes()))
                })
                .unwrap_or((false, "update failed".into()));
            // S3-EN: the same refusal in English.
            let _ = weak.update_in(cx, |s, _, _| s.language = Language::English);
            let saved_en = save_with(&weak, cx, v, None, SaveEncoding::new(Encoding::EucJp, false)).await;
            let en = weak
                .update_in(cx, |s, _, _| s.notice.as_ref().map(|n| n.to_string()).unwrap_or_default())
                .unwrap_or_default();
            let _ = weak.update_in(cx, |s, _, _| s.language = Language::Japanese);
            let en_ok = saved_en && en.contains("line 2, column 3") && en.contains("EUC-JP") && en.contains("unchanged");
            s3.0 &= en_ok;
            s3.1.push_str(&format!(" english={en:?}"));
        }
        r.check("S3_UNCONVERTIBLE_REFUSED", s3.0, s3.1);

        // ---- S4: a conversion while the file was changed by another program is
        // refused; the other program's content stays on disk.
        let s4_path = root.join("s4.txt");
        let _ = std::fs::write(&s4_path, "S4 元\n");
        let mut s4 = (false, String::from("not opened"));
        if let Some(v) = open(&weak, cx, &s4_path).await {
            let _ = weak.update_in(cx, |s, _, cx| append(s, cx, v, "ローカル編集\n"));
            std::thread::sleep(Duration::from_millis(20));
            let _ = std::fs::write(&s4_path, "S4 外部で変更\n");
            let saved = save_with(&weak, cx, v, None, SaveEncoding::new(Encoding::ShiftJis, false)).await;
            let disk = std::fs::read(&s4_path).unwrap_or_default();
            s4 = weak
                .update_in(cx, |s, _, cx| {
                    let ok = saved
                        && disk == "S4 外部で変更\n".as_bytes()
                        && dirty(s, cx, v) == Some(true)
                        && text_of(s, cx, v).as_deref() == Some("S4 元\nローカル編集\n")
                        && encoding_of(s, cx, v) == Some((Encoding::Utf8, false))
                        // The save ran and was refused as a conflict, and the
                        // notice says the conversion was not carried out.
                        && s.notice.as_ref().is_some_and(|n| {
                            n.contains("Shift_JIS への変換は行っていません")
                        });
                    (ok, format!("external_kept={} notice={:?}", disk == "S4 外部で変更\n".as_bytes(), s.notice))
                })
                .unwrap_or((false, "update failed".into()));
        }
        r.check("S4_CONFLICT_REFUSES_CONVERSION", s4.0, s4.1);

        // ---- S5: a new document saved for the first time in EUC-JP.
        let s5_path = root.join("s5-new-eucjp.txt");
        let s5_text = "新規文書\n二行目\n";
        let _ = weak.update_in(cx, |s, w, cx| s.add_document("新規".into(), s5_text, w, cx));
        quiet(&weak, cx, 100).await;
        let v5 = weak.update_in(cx, |s, _, cx| s.editor.read(cx).view).ok();
        let mut s5 = (false, String::from("no view"));
        if let Some(v) = v5 {
            let saved = save_with(&weak, cx, v, Some(s5_path.clone()), SaveEncoding::new(Encoding::EucJp, false)).await;
            let disk = std::fs::read(&s5_path).unwrap_or_default();
            let want = enc(s5_text, Encoding::EucJp, false);
            s5 = weak
                .update_in(cx, |s, _, cx| {
                    let ok = saved
                        && disk == want
                        && encoding_of(s, cx, v) == Some((Encoding::EucJp, false))
                        && dirty(s, cx, v) == Some(false);
                    (ok, format!("saved={saved} disk_matches={}", disk == want))
                })
                .unwrap_or((false, "update failed".into()));
        }
        r.check("S5_NEW_DOCUMENT_FIRST_SAVE_EUC_JP", s5.0, s5.1);

        // ---- S6 (review cycle 2): a read-only document (undecodable bytes) is
        // not converted; the notice says why, and nothing is written.
        let s6_path = root.join("s6-undecodable.txt");
        let mut s6_bytes = "日本語".as_bytes().to_vec();
        s6_bytes.extend_from_slice(&[0xff, 0x0a]);
        let _ = std::fs::write(&s6_path, &s6_bytes);
        let s6_copy = root.join("s6-copy.txt");
        let mut s6 = (false, String::from("not opened"));
        if let Some(v) = open(&weak, cx, &s6_path).await {
            let _ = save_with(&weak, cx, v, Some(s6_copy.clone()), SaveEncoding::new(Encoding::Utf16Le, true)).await;
            let notice = weak
                .update_in(cx, |s, _, _| s.notice.as_ref().map(|n| n.to_string()).unwrap_or_default())
                .unwrap_or_default();
            let ok = notice.contains("読み取り専用")
                && notice.contains("開き直す")
                && !s6_copy.exists()
                && std::fs::read(&s6_path).unwrap_or_default() == s6_bytes;
            s6 = (ok, format!("notice={notice:?} copy_exists={}", s6_copy.exists()));
        }
        r.check("S6_READ_ONLY_DOCUMENT_NOT_CONVERTED", s6.0, s6.1);

        // ---- L1-L3 (IA-03): local saves that fail part-way through the real
        // streaming save pipeline (gui-test save hook on a local file): the
        // original keeps its bytes, the edits stay, no temporary file is left,
        // and a retry succeeds. Ordinary save and save in another encoding.
        for (id, failpoint, chosen) in [
            ("L1_MIDWRITE_FAILURE", SaveTestFailpoint::MidWrite, None),
            ("L2_PARTIAL_WRITE_FAILURE", SaveTestFailpoint::PartialWrite, None),
            ("L3_MIDWRITE_DURING_CONVERSION", SaveTestFailpoint::MidWrite, Some(SaveEncoding::new(Encoding::ShiftJis, false))),
            ("L4_BEFORE_WRITE_FAILURE", SaveTestFailpoint::BeforeWrite, None),
        ] {
            let dir = root.join(id.to_lowercase());
            let _ = std::fs::create_dir_all(&dir);
            let path = dir.join("doc.txt");
            let original = "保存失敗の試験\n";
            let _ = std::fs::write(&path, original);
            let mut result = (false, String::from("not opened"));
            if let Some(v) = open(&weak, cx, &path).await {
                let _ = weak.update_in(cx, |s, _, cx| append(s, cx, v, "編集\n"));
                set_save_test_failpoint_for_path(failpoint, false, path.clone());
                let started = weak
                    .update_in(cx, |s, w, cx| {
                        s.notice = None;
                        s.begin_save_with_encoding(v, None, chosen, w, cx);
                    })
                    .is_ok();
                quiet(&weak, cx, 150).await;
                let done = wait_for(&weak, cx, |s, _, cx| idle_save(s, cx, v).then_some(())).await;
                clear_save_test_failpoint();
                let disk = std::fs::read(&path).unwrap_or_default();
                let entries = std::fs::read_dir(&dir).map(|d| d.count()).unwrap_or(99);
                let (kept, notice) = weak
                    .update_in(cx, |s, _, cx| {
                        (
                            dirty(s, cx, v) == Some(true)
                                && text_of(s, cx, v).as_deref() == Some("保存失敗の試験\n編集\n")
                                && encoding_of(s, cx, v) == Some((Encoding::Utf8, false)),
                            s.notice.as_ref().map(|n| n.to_string()).unwrap_or_default(),
                        )
                    })
                    .unwrap_or((false, String::new()));
                let untouched = disk == original.as_bytes() && entries == 1;
                // Retry once the cause is gone (the uncertain-before-publish
                // case is a different state and is not retried here).
                let retried = if matches!(failpoint, SaveTestFailpoint::BeforeWrite) {
                    true
                } else {
                    let ok = save_with(
                        &weak,
                        cx,
                        v,
                        None,
                        chosen.unwrap_or(SaveEncoding::new(Encoding::Utf8, false)),
                    )
                    .await;
                    let want = enc(
                        "保存失敗の試験\n編集\n",
                        chosen.map_or(Encoding::Utf8, |c| c.encoding),
                        false,
                    );
                    ok && std::fs::read(&path).unwrap_or_default() == want
                };
                result = (
                    started && done.is_some() && untouched && kept && !notice.is_empty() && retried,
                    format!("original_unchanged={untouched} entries={entries} edits_kept={kept} notice={notice:?} retry_ok={retried}"),
                );
            }
            r.check(id, result.0, result.1);
        }

        // ---- P1/P2 (§11): GUI response while a large document is saved.
        // A ~60 MiB UTF-8 document is opened and saved in place: P1 as an
        // ordinary save after a small edit (reference), P2 in Shift_JIS.
        // Meanwhile the main thread is ticked every 10 ms and the largest gap
        // between ticks (and when it happened) is recorded (contract: GUI
        // response 100 ms). The bytes on disk must match the text.
        for (id, chosen) in [
            ("P1_LARGE_ORDINARY_SAVE_GUI_RESPONSE", None),
            (
                "P2_LARGE_CONVERSION_SAVE_GUI_RESPONSE",
                Some(SaveEncoding::new(Encoding::ShiftJis, false)),
            ),
        ] {
            let dir = root.join(id.to_lowercase());
            let _ = std::fs::create_dir_all(&dir);
            let path = dir.join("large.txt");
            let line = "日本語の大容量テキスト行です。ASCII abc 0123456789。\n";
            let mut text = line.repeat((60 * 1024 * 1024) / line.len());
            let _ = std::fs::write(&path, text.as_bytes());
            let mut result = (false, String::from("not opened"));
            if let Some(v) = open(&weak, cx, &path).await {
                let editable = weak
                    .update_in(cx, |s, _, cx| read_only(s, cx, v) == Some(false))
                    .unwrap_or(false);
                if chosen.is_none() {
                    let _ = weak.update_in(cx, |s, _, cx| append(s, cx, v, "追記\n"));
                    text.push_str("追記\n");
                }
                let started_at = Instant::now();
                let started = weak
                    .update_in(cx, |s, w, cx| {
                        s.notice = None;
                        s.begin_save_with_encoding(v, None, chosen, w, cx);
                    })
                    .is_ok();
                let start_call_ms = started_at.elapsed().as_secs_f64() * 1000.0;
                let mut ticks = 0usize;
                let mut max_gap_ms = start_call_ms;
                let mut max_gap_at_ms = 0.0f64;
                let mut last = Instant::now();
                let mut finished = false;
                while started_at.elapsed() < Duration::from_secs(120) {
                    cx.background_executor()
                        .timer(Duration::from_millis(10))
                        .await;
                    let gap = last.elapsed().as_secs_f64() * 1000.0;
                    if gap > max_gap_ms {
                        max_gap_ms = gap;
                        max_gap_at_ms = started_at.elapsed().as_secs_f64() * 1000.0;
                    }
                    last = Instant::now();
                    ticks += 1;
                    let done = weak
                        .update_in(cx, |s, _, cx| {
                            s.editor.update(cx, |_, cx| cx.notify());
                            ticks > 20 && idle_save(s, cx, v)
                        })
                        .unwrap_or(true);
                    if done {
                        finished = true;
                        break;
                    }
                }
                let save_ms = started_at.elapsed().as_secs_f64() * 1000.0;
                let want = chosen.map_or(Encoding::Utf8, |c| c.encoding);
                let disk = std::fs::read(&path).unwrap_or_default();
                let bytes_ok = disk == enc(&text, want, false);
                let label_ok = weak
                    .update_in(cx, |s, _, cx| encoding_of(s, cx, v) == Some((want, false)))
                    .unwrap_or(false);
                result = (
                    editable && started && finished && bytes_ok && label_ok && max_gap_ms < 100.0,
                    format!(
                        "doc_bytes={} saved_bytes={} save_ms={save_ms:.0} ticks={ticks} begin_call_ms={start_call_ms:.1} max_main_thread_gap_ms={max_gap_ms:.1} max_gap_ended_at_ms={max_gap_at_ms:.0} bytes_ok={bytes_ok} label_ok={label_ok}",
                        text.len(),
                        disk.len()
                    ),
                );
            }
            r.check(id, result.0, result.1);
        }

        let mut report = r.lines.join("\n");
        report.push_str(&format!(
            "\nP8_8_1_STATUS={}\n",
            if r.pass { "PASS" } else { "FAIL" }
        ));
        let _ = std::fs::remove_dir_all(&root);
        super::harness::finish(&weak, cx, &state_path, &report, r.pass);
    })
    .detach();
}
