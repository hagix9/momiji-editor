// SPDX-License-Identifier: Apache-2.0

//! Phase 8-10-2 verification (`#[cfg(feature = "gui-test")]` ONLY): the LAN sharing panel on the
//! real `Shell`. The other side is a second share in this process; both meet on the loopback
//! interface, so nothing is announced on a real network. Only synthetic files in the fixture
//! directory, a made-up code and the isolated test clipboard are used. Every check prints
//! `P8_10_2_<id>=PASS|FAIL`; the last scene quits while a file is being received.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::{
    AsyncWindowContext, Context, Entity, EntityInputHandler, Focusable, WeakEntity, Window,
};
use momiji_lan::{
    Destination, Incoming, LanShare, ShareCode, Status, TransferError, TransferState,
};
use momiji_storage::received::ReceivedFile;

use super::Shell;
use super::a6_harness::wait_for;
use super::editor::Editor;
use super::lan_panel::{LanPanel, SaveFolder, TEST_PEERS};
use super::p8_8_7_harness::{char_key, clipboard_text, focus_editor, named, pause, send, text};
use crate::settings::Language;

pub(super) const CODE: &str = "T7ST";
const SHARED: &str = "みんなの文";
const DOCUMENT: &str = "文書は変わらない\n";

struct Report {
    lines: Vec<String>,
    pass: bool,
    state_path: PathBuf,
}

impl Report {
    fn check(&mut self, id: &str, ok: bool, detail: impl std::fmt::Display) {
        self.pass &= ok;
        self.lines.push(format!(
            "P8_10_2_{id}={} {detail}",
            if ok { "PASS" } else { "FAIL" }
        ));
        let partial = self.state_path.with_file_name("fixture.partial");
        let _ = std::fs::write(partial, self.lines.join("\n"));
    }
}

pub(super) fn lan(s: &Shell) -> Entity<LanPanel> {
    s.lan.clone().expect("the panel was opened")
}

fn field_text(editor: &Entity<Editor>, cx: &Context<Shell>) -> String {
    let ed = editor.read(cx);
    ed.app
        .snapshot(ed.view)
        .ok()
        .and_then(|s| {
            s.text(momiji_core::BytePos(0)..momiji_core::BytePos(s.byte_len()))
                .ok()
        })
        .unwrap_or_default()
}

pub(super) fn on_panel<R>(
    s: &mut Shell,
    cx: &mut Context<Shell>,
    f: impl FnOnce(&mut LanPanel, &mut Context<LanPanel>) -> R,
) -> R {
    lan(s).update(cx, f)
}

pub(super) fn set_code(s: &mut Shell, cx: &mut Context<Shell>, code: &str) {
    let input = lan(s).read(cx).code_input.clone();
    input.update(cx, |input, cx| {
        input.set_text(code, cx);
        cx.emit(super::text_input::PanelInputEvent::Changed);
    });
}

fn editor_focused(s: &Shell, w: &Window, cx: &Context<Shell>) -> bool {
    s.editor.read(cx).focus.is_focused(w)
}

fn peer(folder: &Path, code: &str) -> LanShare {
    LanShare::start(
        ShareCode::parse(code).expect("a test code"),
        momiji_lan::test_support::loopback(folder.to_path_buf()),
    )
    .expect("the other side")
}

async fn until(cx: &mut AsyncWindowContext, mut ready: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(30);
    while Instant::now() < end {
        if ready() {
            return true;
        }
        pause(cx, 10).await;
    }
    false
}

fn names(folder: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// The user alone may read and write it, and nobody may run it.
fn is_private(path: &Path) -> bool {
    #[cfg(windows)]
    return momiji_storage::received::is_private(path);
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    #[cfg(unix)]
    std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o7777 == 0o600)
}

/// A folder that lets everybody read what is made in it, so no received file may go there.
/// Windows has none: a received file never takes over what the folder hands on.
fn unsafe_folder(path: PathBuf) -> PathBuf {
    if cfg!(windows) {
        unreachable!("not used there");
    }
    std::fs::create_dir_all(&path).expect("a test folder");
    let end = std::process::Command::new("/bin/chmod")
        .args(["+a", "everyone allow read,file_inherit"])
        .arg(&path)
        .status();
    assert!(end.is_ok_and(|s| s.success()), "the test folder is open");
    path
}

pub(super) fn last_state(s: &Shell, cx: &Context<Shell>) -> Option<TransferState> {
    let panel = lan(s);
    let view = panel.read(cx).view.as_ref()?;
    view.transfers.last().map(|t| t.state.clone())
}

pub(super) fn run(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    cx.spawn_in(window, async move |weak, cx| {
        let root = state_path
            .parent()
            .expect("the fixture directory")
            .join("p8-10-2");
        let (meet, out, src) = (root.join("meet"), root.join("out"), root.join("src"));
        for folder in [&meet, &out, &src] {
            let _ = std::fs::remove_dir_all(folder);
            std::fs::create_dir_all(folder).expect("a test folder");
        }
        *TEST_PEERS.lock().expect("no panic holds it") = Some(meet.clone());
        let _more = momiji_lan::test_support::allow_more_shares(1);
        let mut r = Report {
            lines: Vec::new(),
            pass: true,
            state_path: state_path.clone(),
        };
        let _ = weak.update_in(cx, |s, _, cx| {
            s.language = Language::Japanese;
            s.isolated = false;
            super::p8_8_7_harness::set_text(s, cx, DOCUMENT);
        });
        focus_editor(&weak, cx).await;

        start_scenes(&weak, cx, &meet, &mut r).await;
        let other = peer(&meet, CODE);
        other.set_text("すでにあった文");
        {
            let third = peer(&meet, CODE);
            text_scenes(&weak, cx, &other, &third, &mut r).await;
            list_scene(&weak, cx, &other, &third, &src, &mut r).await;
        }
        let _ = until(cx, || momiji_lan::active_shares() == 2).await;
        let _ = wait_for(&weak, cx, |s, _, cx| {
            (lan(s).read(cx).connected() == 1).then_some(())
        })
        .await;
        file_scenes(&weak, cx, &other, &src, &out, &mut r).await;
        drag_scenes(&weak, cx, &other, &src, &root, &mut r).await;
        load_scene(&weak, cx, &other, &src, &out, &mut r).await;
        end_scenes(&weak, cx, other, &meet, &out, &mut r).await;

        let mut report = r.lines.join("\n");
        report.push_str(&format!(
            "\nP8_10_2_STATUS={}\n",
            if r.pass { "PASS" } else { "FAIL" }
        ));
        if !r.pass {
            super::harness::finish(&weak, cx, &state_path, &report, false);
            return;
        }
        // ---- Q: quit while a large file is being received.
        let other = peer(&meet, CODE);
        let big = src.join("quit.bin");
        let file = std::fs::File::create(&big).expect("a test file");
        file.set_len(8 << 30).expect("a sparse file");
        drop(file);
        other.add_files(vec![big]);
        let _ = weak.update_in(cx, |s, _, cx| {
            on_panel(s, cx, |p, cx| {
                p.start(cx);
            })
        });
        let before = names(&out).len();
        let _ = wait_for(&weak, cx, |s, _, cx| {
            let (peer, file) = {
                let panel = lan(s);
                let view = panel.read(cx).view.clone()?;
                let peer = view.peers.first()?;
                (peer.id, peer.files.iter().find(|f| f.size > 0)?.id)
            };
            on_panel(s, cx, |p, cx| p.save(peer, file, cx));
            Some(())
        })
        .await;
        let receiving = until(cx, || names(&out).len() == before + 1).await;
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        report.push_str(&format!(
            "P8_10_2_QUIT_WHILE_RECEIVING={}\nrequest_unix_ms={at}\n",
            if receiving { "REQUESTED" } else { "FAIL" }
        ));
        if std::fs::write(&state_path, &report).is_err() {
            std::process::exit(3);
        }
        std::mem::forget(other);
        super::set_quit_prompt_answer(Some(1));
        let _ = weak.update_in(cx, |s, w, cx| s.request_quit(w, cx));
        pause(cx, 15_000).await;
        std::process::exit(4);
    })
    .detach();
}

async fn start_scenes(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    meet: &Path,
    r: &mut Report,
) {
    let off = weak
        .update_in(cx, |s, _, _| s.lan.is_none() && !s.lan_open)
        .unwrap_or(false);
    let quiet = momiji_lan::active_shares() == 0 && names(meet).is_empty();
    r.check("O1_NOTHING_BEFORE_THE_PANEL_IS_OPENED", off && quiet, "");

    let _ = weak.update_in(cx, |s, w, cx| s.toggle_lan_panel(w, cx));
    pause(cx, 100).await;
    let kept = weak
        .update_in(cx, |s, w, cx| s.lan_open && editor_focused(s, w, cx))
        .unwrap_or(false);
    let quiet = momiji_lan::active_shares() == 0 && names(meet).is_empty();
    r.check(
        "O2_OPENING_KEEPS_FOCUS_AND_STARTS_NOTHING",
        kept && quiet,
        "",
    );

    let mut refused = true;
    for code in ["", "abc", "abcde", "もみじ1"] {
        refused &= weak
            .update_in(cx, |s, _, cx| {
                set_code(s, cx, code);
                on_panel(s, cx, |p, cx| {
                    p.start(cx);
                    !p.is_sharing() && p.message.is_some()
                })
            })
            .unwrap_or(false);
    }
    let quiet = momiji_lan::active_shares() == 0 && names(meet).is_empty();
    r.check("O3_NO_START_WITHOUT_A_VALID_CODE", refused && quiet, "");

    let started = weak
        .update_in(cx, |s, _, cx| {
            // Full-width and lower case are the same code.
            set_code(s, cx, "ｔ7sT");
            on_panel(s, cx, |p, cx| {
                p.start(cx);
                p.is_sharing() && p.code_input.read(cx).text() == CODE
            })
        })
        .unwrap_or(false);
    let announced = until(cx, || names(meet).len() == 1).await;
    r.check("O4_START_WITH_A_CODE", started && announced, "");
}

fn focus_field(s: &Shell, w: &mut Window, cx: &mut Context<Shell>) {
    let field = lan(s).read(cx).text.clone();
    field.read(cx).focus.clone().focus(w);
}

/// The text in the panel.
fn shown(s: &Shell, cx: &Context<Shell>) -> String {
    field_text(&lan(s).read(cx).text.clone(), cx)
}

async fn until_shown(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext, wanted: &str) -> bool {
    wait_for(weak, cx, |s, _, cx| (shown(s, cx) == wanted).then_some(()))
        .await
        .is_some()
}

fn mark(s: &Shell, text: &str, w: &mut Window, cx: &mut Context<Shell>) {
    let field = lan(s).read(cx).text.clone();
    field.update(cx, |ed, cx| {
        let end = text.encode_utf16().count();
        ed.replace_and_mark_text_in_range(None, text, Some(end..end), w, cx);
    });
}

fn commit(s: &Shell, text: &str, w: &mut Window, cx: &mut Context<Shell>) {
    let field = lan(s).read(cx).text.clone();
    field.update(cx, |ed, cx| {
        ed.replace_text_in_range(None, text, w, cx);
    });
}

async fn text_scenes(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    other: &LanShare,
    third: &LanShare,
    r: &mut Report,
) {
    // The others had a text before this panel met them.
    let connected = wait_for(weak, cx, |s, _, cx| {
        (lan(s).read(cx).connected() == 2).then_some(())
    })
    .await
    .is_some();
    let kept = weak
        .update_in(cx, |s, w, cx| editor_focused(s, w, cx))
        .unwrap_or(false);
    let early = until_shown(weak, cx, "すでにあった文").await;
    r.check(
        "T1_JOINED_LATE_TEXT_SHOWN_FOCUS_KEPT",
        connected && kept && early,
        format!("connected={connected} focus={kept} text={early}"),
    );
    let _ = weak.update_in(cx, |s, _, cx| on_panel(s, cx, |p, cx| p.clear_text(cx)));
    let everywhere = |text: &str| *other.view().text == *text && *third.view().text == *text;
    let cleared = until(cx, || everywhere("")).await;
    r.check("T1B_CLEARED_FOR_EVERYBODY", cleared, "");

    // Japanese composition in the field: not sent half way, sent by itself after the commit.
    let _ = weak.update_in(cx, |s, w, cx| focus_field(s, w, cx));
    pause(cx, 50).await;
    let composing = weak
        .update_in(cx, |s, w, cx| {
            mark(s, "にほん", w, cx);
            s.any_ime_composing(cx)
        })
        .unwrap_or_default();
    pause(cx, 1500).await;
    let nothing = everywhere("");
    let _ = weak.update_in(cx, |s, w, cx| commit(s, "日本語", w, cx));
    for key in ["enter", "tab"] {
        send(weak, cx, named(key)).await;
    }
    for c in ["o", "k"] {
        send(weak, cx, char_key(c)).await;
    }
    let typed = weak
        .update_in(cx, |s, _, cx| shown(s, cx))
        .unwrap_or_default();
    let began = Instant::now();
    let arrived = until(cx, || everywhere(&typed)).await;
    r.check(
        "T2_TEXT_GOES_BY_ITSELF_AFTER_THE_COMMIT",
        composing && nothing && arrived && typed == "日本語\n\tok",
        format!("{typed:?} after_ms={}", began.elapsed().as_millis()),
    );

    // Somebody else edits during a composition: the composition goes on, then the text comes.
    let _ = weak.update_in(cx, |s, w, cx| mark(s, "か", w, cx));
    third.set_text("相手の文\n");
    pause(cx, 700).await;
    let held = weak
        .update_in(cx, |s, w, cx| {
            let held = s.any_ime_composing(cx) && shown(s, cx) == typed;
            mark(s, "", w, cx);
            commit(s, "", w, cx);
            held && !s.any_ime_composing(cx)
        })
        .unwrap_or(false);
    let after = until_shown(weak, cx, "相手の文\n").await;
    let focus = weak
        .update_in(cx, |s, w, cx| {
            lan(s).read(cx).text.read(cx).focus.is_focused(w)
        })
        .unwrap_or(false);
    r.check(
        "T2B_A_COMPOSITION_IS_NOT_INTERRUPTED",
        held && after && focus,
        format!("held={held} after={after} focus={focus}"),
    );
    // The caret stays in its place when the others change the text before it.
    send(weak, cx, named("cmd-down")).await;
    third.set_text("行が増えた\n相手の文\n");
    let _ = until_shown(weak, cx, "行が増えた\n相手の文\n").await;
    send(weak, cx, char_key("z")).await;
    let end = until(cx, || everywhere("行が増えた\n相手の文\nz")).await;
    r.check("T2C_THE_CARET_KEEPS_ITS_PLACE", end, "");

    // Keys that also exist for the document work in the field only.
    let _ = weak.update_in(cx, |s, w, cx| {
        on_panel(s, cx, |p, cx| p.clear_text(cx));
        commit(s, &typed, w, cx);
    });
    for key in [
        "cmd-a", "cmd-c", "cmd-x", "cmd-z", "cmd-a", "cmd-v", "cmd-v",
    ] {
        send(weak, cx, named(key)).await;
    }
    for key in ["cmd-shift-k", "cmd-l", "alt-down", "cmd-/"] {
        if let Ok(key) = gpui::Keystroke::parse(&super::test_os::key_text(key)) {
            send(weak, cx, key).await;
        }
    }
    let (field, document, clip) = weak
        .update_in(cx, |s, _, cx| {
            (shown(s, cx), text(s, cx), clipboard_text(cx))
        })
        .unwrap_or_default();
    let same = until(cx, || everywhere(&field)).await;
    r.check(
        "T3_EDIT_KEYS_STAY_IN_THE_FIELD",
        same && field == typed.repeat(2) && document == DOCUMENT && clip.as_deref() == Some(&typed),
        format!(
            "{field:?} document_chars={} clipboard={}",
            document.chars().count(),
            clip.as_deref() == Some(&typed)
        ),
    );

    // Document commands that work from anywhere do not act while the caret is in the panel.
    let _ = cx.update(|w, app| w.dispatch_action(Box::new(super::InsertTimestampAction), app));
    let _ = cx.update(|w, app| w.dispatch_action(Box::new(super::OutlineAddItem), app));
    pause(cx, 50).await;
    let kept = weak
        .update_in(cx, |s, _, cx| text(s, cx) == DOCUMENT)
        .unwrap_or(false);
    focus_editor(weak, cx).await;
    let _ = cx.update(|w, app| w.dispatch_action(Box::new(super::InsertTimestampAction), app));
    pause(cx, 50).await;
    let inserted = weak
        .update_in(cx, |s, _, cx| text(s, cx) != DOCUMENT)
        .unwrap_or(false);
    send(weak, cx, named("cmd-z")).await;
    let back = weak
        .update_in(cx, |s, _, cx| text(s, cx) == DOCUMENT)
        .unwrap_or(false);
    r.check(
        "T3B_INSERT_COMMANDS_ONLY_FROM_THE_DOCUMENT",
        kept && inserted && back,
        format!("kept={kept} inserted={inserted} undone={back}"),
    );

    // Vi keys are for the document.
    let _ = weak.update_in(cx, |s, w, cx| {
        on_panel(s, cx, |p, cx| p.clear_text(cx));
        s.toggle_vi_mode(cx);
        focus_field(s, w, cx);
    });
    pause(cx, 50).await;
    for c in ["d", "d", "x", "i"] {
        send(weak, cx, char_key(c)).await;
    }
    let (field, document) = weak
        .update_in(cx, |s, _, cx| {
            let result = (shown(s, cx), text(s, cx));
            s.toggle_vi_mode(cx);
            result
        })
        .unwrap_or_default();
    r.check(
        "T4_NO_VI_IN_THE_FIELD",
        field == "ddxi" && document == DOCUMENT,
        format!("{field:?}"),
    );
    let _ = until(cx, || everywhere("ddxi")).await;

    // Text that arrives: shown, and nothing else.
    focus_editor(weak, cx).await;
    let incoming = "届いた文\r\n\t$(touch x) 🍁👨‍👩‍👧\n";
    other.set_text(incoming);
    let arrived = until_shown(weak, cx, incoming).await;
    let untouched = weak
        .update_in(cx, |s, w, cx| {
            editor_focused(s, w, cx)
                && text(s, cx) == DOCUMENT
                && clipboard_text(cx).as_deref() == Some(&typed)
        })
        .unwrap_or(false);
    // Showing it is no edit: nothing comes back.
    let before = (other.view().text_serial, third.view().text_serial);
    pause(cx, 1500).await;
    let quiet =
        everywhere(incoming) && before == (other.view().text_serial, third.view().text_serial);
    r.check(
        "T6_TEXT_FROM_OTHERS_IS_ONLY_SHOWN",
        arrived && untouched && quiet,
        "",
    );
    let copied = weak
        .update_in(cx, |s, _, cx| {
            on_panel(s, cx, |p, cx| p.copy_text(cx));
            clipboard_text(cx).as_deref() == Some(incoming)
        })
        .unwrap_or(false);
    other.set_text("");
    let empty = until_shown(weak, cx, "").await;
    r.check("T7_COPY_AND_CLEARED_BY_ANOTHER", copied && empty, "");

    // Too large: nothing is cut, the others keep what they have, and it goes on afterwards.
    let before = other.view().text_serial;
    let large = "x".repeat(momiji_lan::limits::MAX_TEXT_BYTES + 1);
    let _ = weak.update_in(cx, |s, w, cx| {
        focus_field(s, w, cx);
        commit(s, &large, w, cx);
    });
    pause(cx, 1500).await;
    let refused = weak
        .update_in(cx, |s, _, cx| {
            shown(s, cx).len() == large.len() && lan(s).read(cx).message.is_some()
        })
        .unwrap_or(false)
        && other.view().text_serial == before;
    send(weak, cx, named("backspace")).await;
    let fits = until(cx, || everywhere(&large[1..])).await;
    let _ = weak.update_in(cx, |s, _, cx| on_panel(s, cx, |p, cx| p.clear_text(cx)));
    let _ = until(cx, || everywhere("")).await;
    r.check(
        "T7B_TOO_LARGE_TEXT_STAYS_HERE",
        refused && fits,
        format!("refused={refused} fits={fits}"),
    );
    send(weak, cx, named("escape")).await;
    let back = weak
        .update_in(cx, |s, w, cx| editor_focused(s, w, cx) && s.lan_open)
        .unwrap_or(false);
    r.check("T8_ESCAPE_RETURNS_TO_THE_DOCUMENT", back, "");
}

/// One list of all files, the same for everybody.
async fn list_scene(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    other: &LanShare,
    third: &LanShare,
    src: &Path,
    r: &mut Report,
) {
    let path = |folder: &str, body: &str| {
        let folder = src.join(folder);
        std::fs::create_dir_all(&folder).expect("a test folder");
        std::fs::write(folder.join("同じ名前.txt"), body).expect("a test file");
        folder.join("同じ名前.txt")
    };
    let (one, two, three) = (path("1", "1"), path("2", "22"), path("3", "333"));
    let listed = |count: usize| {
        move |s: &mut Shell, _: &mut Window, cx: &mut Context<Shell>| {
            let list = lan(s).read(cx).list();
            (list.len() == count).then(|| {
                let rows = list.iter().map(|l| (l.own, l.file.size, l.file.order));
                rows.collect::<Vec<_>>()
            })
        }
    };
    other.add_files(vec![one]);
    let _ = wait_for(weak, cx, listed(1)).await;
    let _ = weak.update_in(cx, |s, _, cx| {
        on_panel(s, cx, |p, cx| p.add_files(&[two], cx))
    });
    let _ = wait_for(weak, cx, listed(2)).await;
    let seen = until(cx, || {
        third
            .view()
            .peers
            .iter()
            .map(|p| p.files.len())
            .sum::<usize>()
            == 2
    })
    .await;
    third.add_files(vec![three]);
    let rows = wait_for(weak, cx, listed(3)).await.unwrap_or_default();
    let order: Vec<_> = rows.iter().map(|r| (r.0, r.1)).collect();
    let idle = other.view().transfers.is_empty() && third.view().transfers.is_empty();
    r.check(
        "F0_ONE_LIST_IN_ONE_ORDER_WITHOUT_CONTENT",
        seen && idle && order == [(false, 1), (true, 2), (false, 3)],
        format!("{order:?}"),
    );
    // Only the own one can be taken back here; the others' ones are not even reached.
    let _ = weak.update_in(cx, |s, _, cx| {
        for listed in lan(s).read(cx).list() {
            on_panel(s, cx, |p, cx| {
                if listed.own {
                    p.remove_file(listed.file.id, cx)
                }
            });
        }
    });
    let left = wait_for(weak, cx, listed(2)).await.is_some();
    let others = until(cx, || {
        other.view().files.len() == 1
            && third.view().files.len() == 1
            && third
                .view()
                .peers
                .iter()
                .map(|p| p.files.len())
                .sum::<usize>()
                == 1
    })
    .await;
    r.check("F0B_UNSHARED_FOR_EVERYBODY", left && others, "");
    other.remove_file(other.view().files[0].id);
    third.stop();
    let gone = wait_for(weak, cx, listed(0)).await.is_some();
    r.check("F0C_FILES_OF_WHO_LEFT_ARE_GONE", gone, "");
}

async fn file_scenes(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    other: &LanShare,
    src: &Path,
    out: &Path,
    r: &mut Report,
) {
    // Offered from the panel.
    let good = src.join("送る ファイル.txt");
    std::fs::write(&good, "内容").expect("a test file");
    let share = src.join("share");
    std::fs::create_dir_all(&share).expect("a test folder");
    std::fs::write(share.join("net.txt"), "x").expect("a test file");
    let before_mount = SaveFolder::of(&share);
    // A link to a folder on the share is followed before the check.
    let link = src.join("link-to-share");
    super::test_os::symlink(&share, &link).expect("a link");
    let network = share.canonicalize().expect("the test folder");
    *super::network_guard::TEST_NETWORK_PREFIX
        .lock()
        .expect("no panic holds it") = Some(network);
    let paths = vec![
        good.clone(),
        src.to_path_buf(),
        share.join("net.txt"),
        link.join("net.txt"),
    ];
    let _ = weak.update_in(cx, |s, _, cx| {
        on_panel(s, cx, |p, cx| p.add_files(&paths, cx))
    });
    let offered = until(cx, || {
        other.view().peers.first().is_some_and(|p| {
            p.files.len() == 1 && p.files[0].name == "送る ファイル.txt" && p.files[0].size == 6
        })
    })
    .await;
    r.check("F1_ONLY_LOCAL_REGULAR_FILES_OFFERED", offered, "");

    // Received into the chosen folder, twice, next to a file that was there.
    let remote = src.join("受け取る.bin");
    let content: Vec<u8> = (0..3_000_000u32).map(|i| (i * 7 % 251) as u8).collect();
    std::fs::write(&remote, &content).expect("a test file");
    std::fs::write(out.join("受け取る.bin"), "mine").expect("a test file");
    other.add_files(vec![remote]);
    let _ = wait_for(weak, cx, |s, _, cx| {
        let panel = lan(s);
        let view = panel.read(cx).view.clone()?;
        (view.peers.first()?.files.len() == 1).then_some(())
    })
    .await;
    let _ = weak.update_in(cx, |s, _, cx| {
        let view = lan(s).read(cx).view.clone().expect("connected");
        let (peer, file) = (view.peers[0].id, view.peers[0].files[0].id);
        on_panel(s, cx, |p, cx| {
            p.folder = SaveFolder::of(out);
            p.save(peer, file, cx);
        });
    });
    let done = wait_for(weak, cx, |s, _, cx| {
        last_state(s, cx).filter(TransferState::finished)
    })
    .await;
    let at = out
        .canonicalize()
        .expect("the test folder")
        .join("受け取る (2).bin");
    let same = std::fs::read(&at).is_ok_and(|b| b == content);
    let kept = std::fs::read(out.join("受け取る.bin")).is_ok_and(|b| b == b"mine");
    r.check(
        "F2_SAVED_WITHOUT_REPLACING",
        done == Some(TransferState::Done(Some(at.clone())))
            && same
            && kept
            && names(out).len() == 2
            && is_private(&at),
        "",
    );

    #[cfg(unix)]
    {
        // A folder that is no safe place is refused before anything is written, and asked again.
        let open = unsafe_folder(src.join("open"));
        let _ = weak.update_in(cx, |s, _, cx| {
            let view = lan(s).read(cx).view.clone().expect("connected");
            let (peer, file) = (view.peers[0].id, view.peers[0].files[0].id);
            on_panel(s, cx, |p, cx| {
                p.folder = SaveFolder::of(&open);
                p.save(peer, file, cx);
            });
        });
        let refused = wait_for(weak, cx, |s, _, cx| {
            let panel = lan(s).read(cx);
            let last = panel.view.as_ref()?.transfers.last()?;
            (last.state == TransferState::Failed(TransferError::UnsafeFolder)).then(|| {
                let text = panel.message.clone().unwrap_or_default();
                last.done == 0 && panel.folder.is_none() && text.contains("安全に保存できません")
            })
        })
        .await;
        r.check(
            "F2C_UNSAFE_FOLDER_REFUSED_AND_ASKED_AGAIN",
            refused == Some(true) && names(&open).is_empty(),
            "",
        );
    }

    // Another folder in the place of the chosen one is refused, and the folder is asked again.
    let (chosen, elsewhere) = (src.join("chosen"), src.join("elsewhere"));
    std::fs::create_dir_all(&chosen).expect("a test folder");
    std::fs::create_dir_all(&elsewhere).expect("a test folder");
    let folder = SaveFolder::of(&chosen);
    std::fs::remove_dir(&chosen).expect("an empty folder");
    super::test_os::symlink(&elsewhere, &chosen).expect("a link");
    let _ = weak.update_in(cx, |s, _, cx| {
        let view = lan(s).read(cx).view.clone().expect("connected");
        let (peer, file) = (view.peers[0].id, view.peers[0].files[0].id);
        on_panel(s, cx, |p, cx| {
            p.folder = folder;
            p.save(peer, file, cx);
        });
    });
    let refused = wait_for(weak, cx, |s, _, cx| {
        (last_state(s, cx) == Some(TransferState::Failed(TransferError::FolderChanged)))
            .then(|| lan(s).read(cx).folder.is_none())
    })
    .await;
    r.check(
        "F2B_REPLACED_FOLDER_REFUSED_AND_ASKED_AGAIN",
        refused == Some(true) && names(&elsewhere).is_empty(),
        "",
    );

    // A folder on a network volume is refused, also if it was chosen before.
    let before = other.view().transfers.len();
    let refused = weak
        .update_in(cx, |s, _, cx| {
            let view = lan(s).read(cx).view.clone().expect("connected");
            let (peer, file) = (view.peers[0].id, view.peers[0].files[0].id);
            on_panel(s, cx, |p, cx| {
                // Chosen before the volume was known to be a network volume.
                p.folder = before_mount.clone();
                p.save(peer, file, cx);
                let refused = p.folder.is_none();
                p.folder = SaveFolder::of(out);
                refused
            })
        })
        .unwrap_or(false);
    pause(cx, 200).await;
    r.check(
        "F3_NETWORK_FOLDER_REFUSED",
        refused && other.view().transfers.len() == before && names(&share).len() == 1,
        "",
    );
    *super::network_guard::TEST_NETWORK_PREFIX
        .lock()
        .expect("no panic holds it") = None;

    // Cancel a large one.
    let big = src.join("big.bin");
    let file = std::fs::File::create(&big).expect("a test file");
    file.set_len(4 << 30).expect("a sparse file");
    drop(file);
    other.add_files(vec![big]);
    let started = wait_for(weak, cx, |s, _, cx| {
        let view = lan(s).read(cx).view.clone()?;
        let peer = view.peers.first()?;
        let file = peer.files.iter().find(|f| f.name == "big.bin")?.id;
        let id = peer.id;
        on_panel(s, cx, |p, cx| p.save(id, file, cx));
        Some(())
    })
    .await
    .is_some();
    let running = until(cx, || names(out).len() == 3).await;
    let _ = weak.update_in(cx, |s, _, cx| {
        let view = lan(s).read(cx).view.clone().expect("connected");
        let id = view.transfers.last().expect("the transfer").id;
        on_panel(s, cx, |p, cx| p.cancel(id, cx));
    });
    let cancelled = wait_for(weak, cx, |s, _, cx| {
        (last_state(s, cx) == Some(TransferState::Failed(TransferError::Cancelled))).then_some(())
    })
    .await
    .is_some();
    let gone = until(cx, || names(out).len() == 2).await;
    r.check(
        "F4_CANCEL_LEAVES_NOTHING",
        started && running && cancelled && gone,
        "",
    );
}

async fn drag_scenes(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    other: &LanShare,
    src: &Path,
    root: &Path,
    r: &mut Report,
) {
    let target = root.join("finder");
    std::fs::create_dir_all(&target).expect("a test folder");
    let file = src.join("ドラッグ.txt");
    std::fs::write(&file, "dragged").expect("a test file");
    other.add_files(vec![file.clone()]);
    let result: Arc<Mutex<Option<Result<(), String>>>> = Arc::default();
    let ends = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let before = other.view().transfers.len();
    let drop_into = |weak: &WeakEntity<Shell>,
                     cx: &mut AsyncWindowContext,
                     name: &'static str,
                     target: &Path| {
        let (result, ends, target) = (result.clone(), ends.clone(), target.to_path_buf());
        weak.update_in(cx, |s, _, cx| {
            let view = lan(s).read(cx).view.clone()?;
            let peer = view.peers.first()?;
            let file = peer.files.iter().find(|f| f.name == name)?;
            let done = move |end| {
                ends.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                *result.lock().expect("no panic holds it") = Some(end)
            };
            #[cfg(target_os = "macos")]
            {
                let writer = lan(s).read(cx).promise_writer(peer.id, file.id)?;
                super::file_promise::write_like_appkit(&file.name, writer, &target, done)
            }
            #[cfg(windows)]
            {
                let promise = lan(s).read(cx).promise(peer.id, file)?;
                super::file_promise::write_like_explorer(promise, &target, done)
            }
        })
        .ok()
        .flatten()
    };
    let _ = wait_for(weak, cx, |s, _, cx| {
        let view = lan(s).read(cx).view.clone()?;
        let peer = view.peers.first()?;
        peer.files
            .iter()
            .find(|f| f.name == "ドラッグ.txt")
            .map(|_| ())
    })
    .await;
    // Making the promise alone fetches nothing (a drag that is cancelled).
    let made = weak
        .update_in(cx, |s, _, cx| {
            let view = lan(s).read(cx).view.clone()?;
            let peer = view.peers.first()?;
            let file = peer.files.iter().find(|f| f.name == "ドラッグ.txt")?;
            #[cfg(target_os = "macos")]
            let promise = lan(s).read(cx).promise_writer(peer.id, file.id);
            #[cfg(windows)]
            let promise = lan(s).read(cx).promise(peer.id, file);
            promise.map(drop)
        })
        .ok()
        .flatten()
        .is_some();
    pause(cx, 300).await;
    r.check(
        "D1_NOTHING_IS_FETCHED_BEFORE_THE_DROP",
        made && other.view().transfers.len() == before && names(&target).is_empty(),
        "",
    );
    let began = drop_into(weak, cx, "ドラッグ.txt", &target);
    let ended = until(cx, || result.lock().is_ok_and(|r| r.is_some())).await;
    let first = result.lock().ok().and_then(|mut r| r.take());
    let content = std::fs::read(target.join("ドラッグ.txt")).unwrap_or_default();
    r.check(
        "D2_PROMISE_WRITES_THE_FILE",
        began.as_deref() == Some("ドラッグ.txt")
            && ended
            && matches!(first, Some(Ok(_)))
            && content == b"dragged"
            // Explorer writes the file on Windows, with what its folder hands on.
            && (cfg!(windows) || is_private(&target.join("ドラッグ.txt"))),
        format!("files={}", names(&target).len()),
    );
    // The source changed: the promise fails and leaves nothing new.
    std::fs::write(&file, "something else").expect("a test file");
    let there = names(&target);
    let _ = drop_into(weak, cx, "ドラッグ.txt", &target);
    let ended = until(cx, || result.lock().is_ok_and(|r| r.is_some())).await;
    let second = result.lock().ok().and_then(|mut r| r.take());
    r.check(
        "D3_FAILED_PROMISE_REPORTS_AND_LEAVES_NOTHING",
        ended && matches!(second, Some(Err(_))) && names(&target) == there,
        "",
    );
    // A folder that is no safe place, and a name that exists (Finder normally picks a free one).
    let again = src.join("二つ目.txt");
    std::fs::write(&again, "second").expect("a test file");
    let big = src.join("drag-big.bin");
    std::fs::File::create(&big)
        .and_then(|f| f.set_len(4 << 30))
        .expect("a sparse file");
    std::fs::write(target.join("二つ目.txt"), "mine").expect("a test file");
    other.add_files(vec![again, big]);
    let _ = wait_for(weak, cx, |s, _, cx| {
        let view = lan(s).read(cx).view.clone()?;
        let files = &view.peers.first()?.files;
        files.iter().any(|f| f.name == "drag-big.bin").then_some(())
    })
    .await;
    let there = names(&target);
    let mut failed = Vec::new();
    let mut places = vec![target.clone()];
    if cfg!(unix) {
        places.push(unsafe_folder(src.join("open-drag")));
    }
    for folder in &places {
        let _ = drop_into(weak, cx, "二つ目.txt", folder);
        let _ = until(cx, || result.lock().is_ok_and(|r| r.is_some())).await;
        failed.push(result.lock().ok().and_then(|mut r| r.take()));
    }
    let kept = std::fs::read(target.join("二つ目.txt")).is_ok_and(|b| b == b"mine");
    r.check(
        "D3B_PROMISE_INTO_UNSAFE_FOLDER_OR_ON_A_FILE_FAILS",
        matches!(&failed[0], Some(Err(text)) if text.contains("同じ名前") || cfg!(windows))
            && failed[1..]
                .iter()
                .all(|end| matches!(end, Some(Err(text)) if text.contains("安全に保存できません")))
            && places[1..].iter().all(|open| names(open).is_empty())
            && names(&target) == there
            && kept,
        "",
    );
    // Cancelled while it arrives.
    let _ = drop_into(weak, cx, "drag-big.bin", &target);
    let running = until(cx, || names(&target).len() == there.len() + 1).await;
    let early = result.lock().is_ok_and(|r| r.is_some());
    // The panel shows it a moment later than the folder does.
    let _ = wait_for(weak, cx, |s, _, cx| {
        let view = lan(s).read(cx).view.clone()?;
        let id = view.transfers.last().filter(|t| !t.state.finished())?.id;
        on_panel(s, cx, |p, cx| p.cancel(id, cx));
        Some(())
    })
    .await;
    let ended = until(cx, || result.lock().is_ok_and(|r| r.is_some())).await;
    let end = result.lock().ok().and_then(|mut r| r.take());
    let gone = until(cx, || names(&target) == there).await;
    r.check(
        "D3C_CANCELLED_PROMISE_FAILS_AND_LEAVES_NOTHING",
        running && !early && ended && matches!(end, Some(Err(_))) && gone,
        "",
    );
    let count = ends.load(std::sync::atomic::Ordering::SeqCst);
    r.check(
        "D3D_EVERY_PROMISE_ENDS_ONCE",
        count == 3 + places.len(),
        format!("ends={count}"),
    );
    // An exact path never replaces a file.
    let exact = ReceivedFile::create(&target, 0)
        .and_then(|f| f.publish_exact("ドラッグ.txt"))
        .is_err();
    r.check("D4_EXACT_NAME_NEVER_REPLACES", exact, "");
    // The program itself, its window and the keyboard still work.
    let typed = {
        focus_editor(weak, cx).await;
        send(weak, cx, char_key("q")).await;
        send(weak, cx, named("cmd-z")).await;
        weak.update_in(cx, |s, _, cx| text(s, cx) == DOCUMENT)
            .unwrap_or(false)
    };
    r.check("D5_EDITING_GOES_ON", typed, "");
}

/// 300 keys into the document: the p95 and the longest GUI time of a key, and the longest delay
/// of a 4 ms timer in between.
pub(super) async fn typing(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
) -> (Duration, Duration, Duration) {
    focus_editor(weak, cx).await;
    let mut times = Vec::new();
    let mut gap = Duration::ZERO;
    for i in 0..300 {
        let key = if i % 2 == 0 {
            char_key("a")
        } else {
            named("backspace")
        };
        times.push(send(weak, cx, key).await);
        let tick = Instant::now();
        cx.background_executor()
            .timer(Duration::from_millis(4))
            .await;
        gap = gap.max(tick.elapsed());
    }
    times.sort();
    (times[times.len() * 95 / 100], times[times.len() - 1], gap)
}

/// Typing while a large file arrives: the GUI thread never stops for long.
async fn load_scene(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    other: &LanShare,
    src: &Path,
    out: &Path,
    r: &mut Report,
) {
    let (p95, max, gap) = typing(weak, cx).await;
    r.check(
        "L0_TYPING_WHILE_CONNECTED",
        p95 < Duration::from_millis(50) && gap < Duration::from_millis(100),
        format!(
            "p95_ms={:.2} max_ms={:.2} gap_max_ms={:.2}",
            p95.as_secs_f64() * 1000.,
            max.as_secs_f64() * 1000.,
            gap.as_secs_f64() * 1000.
        ),
    );
    // A long list in the open panel.
    let many = src.join("many");
    std::fs::create_dir_all(&many).expect("a test folder");
    let paths: Vec<_> = (0..90).map(|i| many.join(format!("{i}.txt"))).collect();
    for path in &paths {
        std::fs::write(path, "x").expect("a test file");
    }
    let before = other.view().files.len();
    other.add_files(paths.clone());
    let _ = weak.update_in(cx, |s, _, cx| {
        on_panel(s, cx, |p, cx| p.add_files(&paths, cx))
    });
    let listed = wait_for(weak, cx, |s, _, cx| {
        (lan(s).read(cx).list().len() >= 180).then_some(())
    })
    .await
    .is_some();
    let (p95, max, gap) = typing(weak, cx).await;
    r.check(
        "L0B_TYPING_WITH_A_LONG_LIST",
        listed && p95 < Duration::from_millis(50) && gap < Duration::from_millis(100),
        format!(
            "p95_ms={:.2} max_ms={:.2} gap_max_ms={:.2}",
            p95.as_secs_f64() * 1000.,
            max.as_secs_f64() * 1000.,
            gap.as_secs_f64() * 1000.
        ),
    );
    for file in &other.view().files[before..] {
        other.remove_file(file.id);
    }
    let big = src.join("load.bin");
    let file = std::fs::File::create(&big).expect("a test file");
    file.set_len(16 << 30).expect("a sparse file");
    drop(file);
    other.add_files(vec![big]);
    let _ = wait_for(weak, cx, |s, _, cx| {
        let view = lan(s).read(cx).view.clone()?;
        let peer = view.peers.first()?;
        let file = peer.files.iter().find(|f| f.name == "load.bin")?.id;
        let id = peer.id;
        on_panel(s, cx, |p, cx| p.save(id, file, cx));
        Some(())
    })
    .await;
    let running = until(cx, || names(out).len() == 3).await;
    let (p95, max, gap) = typing(weak, cx).await;
    let still = weak
        .update_in(cx, |s, _, cx| {
            last_state(s, cx) == Some(TransferState::Running)
        })
        .unwrap_or(false);
    r.check(
        "L1_TYPING_WHILE_RECEIVING",
        running && still && p95 < Duration::from_millis(50) && gap < Duration::from_millis(100),
        format!(
            "p95_ms={:.2} max_ms={:.2} gap_max_ms={:.2}",
            p95.as_secs_f64() * 1000.,
            max.as_secs_f64() * 1000.,
            gap.as_secs_f64() * 1000.
        ),
    );
}

/// A file whose naming takes until the second flag is set.
struct SlowEnd(Arc<AtomicBool>, Arc<AtomicBool>);

impl Incoming for SlowEnd {
    fn write(&mut self, _: &[u8]) -> std::io::Result<()> {
        Ok(())
    }
    fn publish(
        self: Box<Self>,
        name: &str,
        may_appear: &dyn Fn() -> bool,
    ) -> std::io::Result<PathBuf> {
        if !may_appear() {
            return Err(std::io::ErrorKind::Interrupted.into());
        }
        self.0.store(true, Ordering::SeqCst);
        while !self.1.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(PathBuf::from(name))
    }
}

async fn end_scenes(
    weak: &WeakEntity<Shell>,
    cx: &mut AsyncWindowContext,
    other: LanShare,
    meet: &Path,
    out: &Path,
    r: &mut Report,
) {
    // Closing the panel does not stop sharing; the document gets the focus.
    let closed = weak
        .update_in(cx, |s, w, cx| {
            let input = lan(s).read(cx).code_input.clone();
            input.read(cx).focus_handle(cx).focus(w);
            s.toggle_lan_panel(w, cx);
            !s.lan_open && editor_focused(s, w, cx) && lan(s).read(cx).is_sharing()
        })
        .unwrap_or(false);
    r.check("E1_CLOSED_PANEL_KEEPS_SHARING", closed, "");
    other.set_text(SHARED);
    let _ = until_shown(weak, cx, SHARED).await;
    // A transfer was running: changing the code ends everything at once.
    let began = Instant::now();
    let _ = weak.update_in(cx, |s, w, cx| {
        s.toggle_lan_panel(w, cx);
        set_code(s, cx, "T7S");
    });
    // The event of the field is delivered when the update above has ended.
    let stopped = weak
        .update_in(cx, |s, _, cx| {
            let panel = lan(s);
            let panel = panel.read(cx);
            !panel.is_sharing()
                && panel.message.is_some()
                && panel.view.as_ref().is_some_and(|v| {
                    matches!(v.status, Status::Stopped(_))
                        && v.peers.is_empty()
                        && v.transfers.iter().all(|t| t.state.finished())
                })
        })
        .unwrap_or(false);
    let at_once = began.elapsed() < Duration::from_millis(50);
    let left = until(cx, || other.view().peers.is_empty()).await;
    let ended = until(cx, || momiji_lan::active_shares() == 1).await;
    r.check(
        "E2_CHANGED_CODE_ENDS_SHARING_AT_ONCE",
        stopped && at_once && left && ended,
        "",
    );
    // What the others write now does not come any more.
    other.set_text("after the stop");
    pause(cx, 500).await;
    let late = weak
        .update_in(cx, |s, _, cx| shown(s, cx))
        .unwrap_or_default();
    r.check(
        "E2C_NO_TEXT_AFTER_THE_STOP",
        late == SHARED && *other.view().text == *"after the stop",
        format!("{late:?}"),
    );
    let removed = until(cx, || names(out).len() == 2).await;
    r.check("E2B_NO_PARTIAL_FILE_AFTER_THE_STOP", removed, "");
    // With another code the two do not meet.
    let _ = weak.update_in(cx, |s, _, cx| {
        set_code(s, cx, "T7SU");
        on_panel(s, cx, |p, cx| p.start(cx));
    });
    pause(cx, 7000).await;
    let apart = weak
        .update_in(cx, |s, _, cx| {
            let panel = lan(s);
            let panel = panel.read(cx);
            panel.is_sharing() && panel.connected() == 0
        })
        .unwrap_or(false)
        && other.view().peers.is_empty();
    // Neither does the text of the first group go to the second one.
    let left_behind = weak
        .update_in(cx, |s, _, cx| shown(s, cx).is_empty())
        .unwrap_or(false);
    r.check(
        "E3_ANOTHER_CODE_NEVER_CONNECTS",
        apart && left_behind,
        format!("apart={apart} text_left_behind={left_behind}"),
    );
    until(cx, || momiji_lan::active_shares() == 2).await;
    // And with the first code again they do: the others were really there.
    let _ = weak.update_in(cx, |s, _, cx| {
        set_code(s, cx, CODE);
    });
    // A start is refused while the share before it still ends.
    until(cx, || momiji_lan::active_shares() == 1).await;
    let _ = weak.update_in(cx, |s, _, cx| on_panel(s, cx, |p, cx| p.start(cx)));
    let again = wait_for(weak, cx, |s, _, cx| {
        (lan(s).read(cx).connected() == 1).then_some(())
    })
    .await
    .is_some();
    let again = again && until_shown(weak, cx, "after the stop").await;
    r.check("E3B_THE_SAME_CODE_CONNECTS_AGAIN", again, "");
    // An edited text of the last group is not given to people with another code either.
    let refused = weak
        .update_in(cx, |s, w, cx| {
            on_panel(s, cx, |p, cx| p.stop(cx));
            commit(s, " と追記", w, cx);
            set_code(s, cx, "T7SV");
            on_panel(s, cx, |p, cx| {
                p.start(cx);
                !p.is_sharing() && p.message.is_some()
            }) && shown(s, cx).contains(" と追記")
        })
        .unwrap_or(false);
    // Cleared and written anew it is the user's own text. It also stays when nobody was there,
    // for example after a mistyped code.
    const OWN: &str = "自分のメモ";
    let started = weak
        .update_in(cx, |s, w, cx| {
            on_panel(s, cx, |p, cx| p.clear_text(cx));
            commit(s, OWN, w, cx);
            on_panel(s, cx, |p, cx| {
                p.start(cx);
                p.is_sharing()
            }) && shown(s, cx) == OWN
        })
        .unwrap_or(false);
    pause(cx, 500).await;
    let _ = weak.update_in(cx, |s, _, cx| on_panel(s, cx, |p, cx| p.stop(cx)));
    until(cx, || momiji_lan::active_shares() == 1).await;
    let kept = weak
        .update_in(cx, |s, _, cx| {
            set_code(s, cx, "T7SW");
            on_panel(s, cx, |p, cx| {
                p.start(cx);
                p.is_sharing()
            }) && shown(s, cx) == OWN
        })
        .unwrap_or(false);
    r.check(
        "E3E_A_TEXT_NOBODY_ELSE_HAD_STAYS",
        kept,
        format!("kept={kept}"),
    );
    r.check(
        "E3D_AN_EDITED_TEXT_STAYS_WITH_ITS_CODE",
        refused && started,
        format!("refused={refused} after_clear={started}"),
    );
    // And back to the group.
    let _ = weak.update_in(cx, |s, _, cx| set_code(s, cx, CODE));
    until(cx, || momiji_lan::active_shares() == 1).await;
    let _ = weak.update_in(cx, |s, _, cx| on_panel(s, cx, |p, cx| p.start(cx)));
    let back = until_shown(weak, cx, "after the stop").await;
    r.check("E3F_THE_GROUPS_TEXT_WINS_OVER_A_BROUGHT_ONE", back, "");
    // A stop at the moment a file gets its name: the panel shows the real end of that file.
    let (asked, go) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let (seen, held) = (asked.clone(), go.clone());
    let slow: Destination =
        Arc::new(move |_| Ok(Box::new(SlowEnd(seen.clone(), held.clone())) as Box<dyn Incoming>));
    let late = out.with_file_name("late.txt");
    std::fs::write(&late, b"late").expect("a test file");
    other.add_files(vec![late]);
    let started = wait_for(weak, cx, |s, _, cx| {
        let panel = lan(s).read(cx);
        let peer = panel.view.as_ref()?.peers.first()?;
        let file = peer.files.iter().find(|f| f.name == "late.txt")?;
        let share = &panel.sharing.as_ref()?.share;
        share.receive(peer.id, file.id, slow.clone())
    })
    .await
    .is_some();
    let naming = until(cx, || asked.load(Ordering::SeqCst)).await;
    let _ = weak.update_in(cx, |s, _, cx| on_panel(s, cx, |p, cx| p.stop(cx)));
    pause(cx, 300).await;
    let running = weak
        .update_in(cx, |s, _, cx| {
            last_state(s, cx) == Some(TransferState::Running)
        })
        .unwrap_or(false);
    go.store(true, Ordering::SeqCst);
    let mut done = false;
    for _ in 0..100 {
        pause(cx, 20).await;
        done = weak
            .update_in(cx, |s, _, cx| {
                matches!(last_state(s, cx), Some(TransferState::Done(Some(_))))
                    && !lan(s).read(cx).is_sharing()
            })
            .unwrap_or(false);
        if done {
            break;
        }
    }
    r.check(
        "E3C_A_LATE_STOP_SHOWS_THE_REAL_END",
        started && naming && running && done,
        format!("started={started} naming={naming} running={running} done={done}"),
    );
    drop(other);
    let ended = until(cx, || {
        momiji_lan::active_shares() == 0
            && momiji_lan::test_support::disk_work() == 0
            && names(meet).is_empty()
    })
    .await;
    r.check("E4_NOTHING_RUNS_AFTER_THE_STOP", ended, "");
    // A composition in the code field ends when the panel closes; else it would hold up the
    // document's commands.
    let _ = weak.update_in(cx, |s, w, cx| {
        if !s.lan_open {
            s.toggle_lan_panel(w, cx);
        }
        let input = lan(s).read(cx).code_input.clone();
        input.read(cx).focus_handle(cx).focus(w);
    });
    pause(cx, 100).await;
    let composing = weak
        .update_in(cx, |s, w, cx| {
            let input = lan(s).read(cx).code_input.clone();
            input.update(cx, |i, cx| {
                i.replace_and_mark_text_in_range(None, "か", Some(0..1), w, cx);
            });
            s.any_ime_composing(cx)
        })
        .unwrap_or(false);
    pause(cx, 50).await;
    let _ = weak.update_in(cx, |s, w, cx| s.toggle_lan_panel(w, cx));
    pause(cx, 100).await;
    let settled = weak
        .update_in(cx, |s, w, cx| {
            !s.lan_open && !s.any_ime_composing(cx) && editor_focused(s, w, cx)
        })
        .unwrap_or(false);
    r.check(
        "E4B_CLOSING_ENDS_A_COMPOSITION",
        composing && settled,
        format!("composing={composing} settled={settled}"),
    );
    let _ = weak.update_in(cx, |s, w, cx| s.toggle_lan_panel(w, cx));
    let _ = weak.update_in(cx, |s, _, cx| set_code(s, cx, CODE));
    // English labels and the same panel.
    let english = weak
        .update_in(cx, |s, _, cx| {
            s.language = Language::English;
            cx.notify();
            s.lan_open
        })
        .unwrap_or(false);
    pause(cx, 100).await;
    let panel = weak
        .update_in(cx, |s, _, cx| lan(s).read(cx).language == Language::English)
        .unwrap_or(false);
    r.check("E5_LANGUAGE_SWITCH", english && panel, "");
    let document = weak
        .update_in(cx, |s, _, cx| text(s, cx) == DOCUMENT)
        .unwrap_or(false);
    r.check("E6_DOCUMENT_UNCHANGED", document, "");
}
