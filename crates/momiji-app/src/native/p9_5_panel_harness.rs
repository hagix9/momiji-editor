// SPDX-License-Identifier: Apache-2.0

//! Phase 9-5-R1 (`#[cfg(feature = "gui-test")]` ONLY, macOS): with a real file panel of the
//! system open, no editing command of the menu bar may change the document behind it.
//!
//! The scene opens the real Open, Save As and folder panels, reads where AppKit would send each
//! command, and gives every command to this application itself, never to a field of the panel:
//! that could change the user's clipboard. (The clipboard of a gui-test build is a store inside
//! the program.) Command-A, Command-Z and Shift-Command-Z also go as keys. What a person does in
//! the panel's own fields is part of the acceptance by hand, not of this scene.

use std::path::PathBuf;
use std::time::Duration;

use gpui::{AsyncWindowContext, Context, EntityInputHandler, WeakEntity, Window};
use momiji_core::{BytePos, Selection};

use super::a6_harness::wait_for;
use super::p8_8_7_harness::{pause, view};
use super::test_os::panel;
use super::{SaveFileAs, Shell};
use crate::{CommandArgs, CommandId};

/// Text, selection and caret, change state, revision, Undo/Redo depth and the clipboard of this
/// program, as one value.
fn state(s: &Shell, cx: &Context<Shell>) -> String {
    let v = view(s, cx);
    let app = &s.editor.read(cx).app;
    let text = app
        .snapshot(v)
        .ok()
        .and_then(|snap| snap.text(BytePos(0)..BytePos(snap.byte_len())).ok());
    let st = app.view_state(v).ok();
    let st = st.map(|t| {
        (
            t.selections,
            t.dirty,
            t.revision,
            t.undo_depth,
            t.redo_depth,
        )
    });
    let clip = super::clipboard::read(cx).and_then(|c| c.text());
    format!(
        "text={text:?} state={st:?} tabs={} clipboard={clip:?}",
        s.tabs.len()
    )
}

const COMMANDS: [(&str, &str, bool); 6] = [
    ("cut", "x", false),
    ("copy", "c", false),
    ("paste", "v", false),
    ("select_all", "a", false),
    ("undo", "z", false),
    ("redo", "z", true),
];

pub(super) fn run(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    cx.spawn_in(window, async move |weak, cx| {
        let mut lines = Vec::new();
        let pass = scenes(&weak, cx, &state_path, &mut lines).await;
        lines.push(format!(
            "P9_5_PANEL_STATUS={}",
            if pass { "PASS" } else { "FAIL" }
        ));
        super::harness::finish(
            &weak,
            cx,
            &state_path,
            &format!("{}\n", lines.join("\n")),
            pass,
        );
    })
    .detach();
}

async fn scenes(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    state_path: &std::path::Path,
    lines: &mut Vec<String>,
) -> bool {
    let file = state_path.with_file_name("behind.txt");
    let _ = std::fs::write(&file, "AAA\nBBB\n");
    let path = file.clone();
    let _ = weak.update_in(cx, |s, w, cx| {
        s.open_path_in_new_tab(path, None, None, w, cx)
    });
    let opened = wait_for(weak, cx, |s, _, cx| {
        let v = view(s, cx);
        (s.editor.read(cx).app.document_path(v).ok().flatten()? == file).then_some(())
    })
    .await
    .is_some();
    // One step to undo, one to redo, a selection, and text of this program's own clipboard.
    let _ = weak.update_in(cx, |s, w, cx| {
        super::clipboard::write(cx, gpui::ClipboardItem::new_string("PASTED".to_owned()));
        s.editor.update(cx, |ed, cx| {
            ed.isolated = false;
            let v = ed.view;
            for text in ["one ", "two "] {
                ed.replace_text_in_range(None, text, w, cx);
            }
            let _ = ed.app.dispatch(v, CommandId::Undo, CommandArgs::None);
            let two = Selection {
                anchor: BytePos(1),
                head: BytePos(3),
            };
            let _ = ed.app.dispatch(
                v,
                CommandId::SetSelection,
                CommandArgs::Selections(vec![two]),
            );
        });
    });
    // Undo, Redo, Cut and Copy would each show in the state.
    let prepared = weak
        .update_in(cx, |s, _, cx| {
            let ed = s.editor.read(cx);
            ed.app.view_state(ed.view).is_ok_and(|t| {
                t.dirty
                    && t.undo_depth > 0
                    && t.redo_depth > 0
                    && t.selections[0].anchor != t.selections[0].head
            })
        })
        .unwrap_or(false);
    lines.push(format!("P9_5_PANEL_PREPARED={prepared}"));
    let mut pass = opened && prepared;
    for kind in ["none", "open", "save_as", "folder"] {
        let before = weak
            .update_in(cx, |s, _, cx| state(s, cx))
            .unwrap_or_default();
        let _ = weak.update_in(cx, |s, w, cx| match kind {
            "open" => s.open_dialog(w, cx),
            "save_as" => w.dispatch_action(Box::new(SaveFileAs), cx),
            "folder" => s.prompt_add_sync_root(w, cx),
            _ => {}
        });
        let mut shown = kind == "none";
        for _ in 0..100 {
            if shown {
                break;
            }
            pause(cx, 100).await;
            shown = panel::is_open();
        }
        pause(cx, 1200).await;
        lines.push(format!(
            "P9_5_PANEL_{kind}: shown={shown} {}",
            panel::front()
        ));
        lines.push(format!("P9_5_PANEL_{kind}: before {before}"));
        let mut reached = 0;
        for (name, key, shift) in COMMANDS {
            // Without a panel only the route is read: the commands may then change the document.
            let run = kind != "none";
            // With another program in front the commands would prove nothing: checked every time.
            let mut in_front = panel::has_the_keys();
            let (what, ran) = panel::send(key, shift, run);
            cx.background_executor()
                .timer(Duration::from_millis(150))
                .await;
            let pressed = run && panel::press(key, shift);
            pause(cx, 250).await;
            in_front &= panel::has_the_keys();
            let valid = !run || (ran && in_front && pressed == matches!(key, "a" | "z"));
            let after = weak
                .update_in(cx, |s, _, cx| state(s, cx))
                .unwrap_or_default();
            let same = after == before;
            reached += usize::from(ran);
            pass &= same && valid;
            let more = if same {
                String::new()
            } else {
                format!(" now {after}")
            };
            lines.push(format!(
                "P9_5_PANEL_{kind}_{name}={} {what} ran={ran} key_pressed={pressed} panel_in_front={in_front}{more}",
                match (same, valid, run) {
                    (false, ..) => "FAIL",
                    (true, false, _) => "NOT_VALID",
                    (true, true, true) => "PASS",
                    (true, true, false) => "ROUTE_ONLY",
                }
            ));
        }
        let disk = std::fs::read_to_string(&file).unwrap_or_default() == "AAA\nBBB\n";
        let closed = kind == "none" || panel::cancel();
        pause(cx, 600).await;
        let gone = !panel::is_open();
        // What arrives late, or while the panel closes, counts too.
        let still = weak
            .update_in(cx, |s, _, cx| state(s, cx))
            .unwrap_or_default()
            == before;
        pass &= shown && disk && closed && gone && still;
        lines.push(format!(
            "P9_5_PANEL_{kind}: reached_this_app={reached} disk_unchanged={disk} closed={closed} gone={gone} unchanged_after_closing={still}"
        ));
    }
    // After the panels the same commands act on the document again.
    let mut works = Vec::new();
    for (name, key, shift) in COMMANDS {
        let before = weak
            .update_in(cx, |s, _, cx| state(s, cx))
            .unwrap_or_default();
        let (_, ran) = panel::send(key, shift, true);
        pause(cx, 150).await;
        let after = weak
            .update_in(cx, |s, _, cx| state(s, cx))
            .unwrap_or_default();
        works.push((name, ran, after != before));
    }
    // Key presses made this way do act on a document. (With a panel they take the way of the panel
    // and the menu; `send` covers the menu.)
    for (name, key, shift) in [
        ("key_select_all", "a", false),
        ("key_undo", "z", false),
        ("key_redo", "z", true),
    ] {
        if name == "key_select_all" {
            let _ = weak.update_in(cx, |s, _, cx| {
                s.editor.update(cx, |ed, _| {
                    let caret = Selection {
                        anchor: BytePos(0),
                        head: BytePos(0),
                    };
                    let set = CommandArgs::Selections(vec![caret]);
                    let _ = ed.app.dispatch(ed.view, CommandId::SetSelection, set);
                });
            });
        }
        let before = weak
            .update_in(cx, |s, _, cx| state(s, cx))
            .unwrap_or_default();
        let pressed = panel::press(key, shift);
        pause(cx, 250).await;
        let after = weak
            .update_in(cx, |s, _, cx| state(s, cx))
            .unwrap_or_default();
        works.push((name, pressed, after != before));
    }
    let good = works.iter().all(|(_, ran, ok)| *ran && *ok);
    pass &= good;
    lines.push(format!(
        "P9_5_PANEL_AFTERWARDS_COMMANDS_WORK={} {works:?}",
        if good { "PASS" } else { "FAIL" }
    ));
    pass
}
