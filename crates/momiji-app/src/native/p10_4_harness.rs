// SPDX-License-Identifier: Apache-2.0
//! Phase 10-4 verification (gui-test only): text typed while the files named at start are still
//! being read. Reading a file is stopped at a gate, so the order does not depend on timing.
//! Every check prints `P10_4_<id>=PASS|FAIL`.

use super::*;
use gpui::EntityInputHandler;
use momiji_core::BytePos;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

type Weak = gpui::WeakEntity<Shell>;
type Acx = gpui::AsyncWindowContext;
type Cx<'a> = Context<'a, Shell>;

static HELD: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Called by every read of a text file, off the GUI thread.
pub(super) fn wait_at_read_gate(path: &Path) {
    let limit = Instant::now() + Duration::from_secs(30);
    while HELD.lock().is_ok_and(|h| h.iter().any(|p| p == path)) && Instant::now() < limit {
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn hold(paths: &[&PathBuf]) {
    *HELD.lock().expect("gate") = paths.iter().map(|p| (*p).clone()).collect();
}

struct Scenes {
    weak: Weak,
    dir: PathBuf,
    lines: String,
    pass: bool,
}

fn text_of(s: &Shell, cx: &Cx, view: ViewId) -> String {
    let app = &s.editor.read(cx).app;
    app.snapshot(view)
        .ok()
        .and_then(|snap| snap.text(BytePos(0)..BytePos(snap.byte_len())).ok())
        .unwrap_or_default()
}

/// (file name or "", text, changed) of every tab, and which one is shown.
type Tabs = (Vec<(String, String, bool)>, usize);

fn tabs(s: &Shell, cx: &Cx) -> Tabs {
    let app = &s.editor.read(cx).app;
    let all = s.tabs.iter().map(|t| {
        let path = app.document_path(t.view).ok().flatten();
        let name = path.and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
        let dirty = app.view_state(t.view).is_ok_and(|v| v.dirty);
        (name.unwrap_or_default(), text_of(s, cx, t.view), dirty)
    });
    (all.collect(), s.active)
}

fn tab(name: &str, text: &str, changed: bool) -> (String, String, bool) {
    (name.to_owned(), text.to_owned(), changed)
}

impl Scenes {
    fn check(&mut self, id: &str, ok: bool, detail: String) {
        self.pass &= ok;
        let word = if ok { "PASS" } else { "FAIL" };
        self.lines.push_str(&format!(
            "P10_4_{id}={word} {}\n",
            detail.replace('\n', "\\n")
        ));
        let _ = std::fs::write(self.dir.with_file_name("fixture.partial"), &self.lines);
    }

    fn now<R>(&self, cx: &mut Acx, f: impl FnOnce(&mut Shell, &mut Window, &mut Cx) -> R) -> R {
        self.weak.update_in(cx, f).expect("window")
    }

    async fn pause(&self, cx: &mut Acx, ms: u64) {
        let timer = cx.background_executor().timer(Duration::from_millis(ms));
        timer.await;
    }

    fn file(&self, name: &str, text: &str) -> PathBuf {
        let path = self.dir.join(name);
        std::fs::write(&path, text).expect("file");
        path
    }

    /// One untitled tab, as after a start.
    fn fresh(&self, cx: &mut Acx) {
        self.now(cx, |s, w, cx| {
            s.startup_open = None;
            s.editor.update(cx, |ed, _| ed.hold_input(None));
            s.open_text_in_new_tab("", "無題", w, cx);
            let last = s.tabs.pop().expect("tab");
            let old = std::mem::replace(&mut s.tabs, vec![last]);
            s.active = 0;
            s.editor.update(cx, |ed, _| {
                for t in old {
                    ed.close_view(t.view);
                }
            });
            s.notice = None;
            cx.notify();
        });
    }

    /// What the system's text input delivers for typed characters.
    fn typed(&self, cx: &mut Acx, text: &str) {
        self.now(cx, |s, w, cx| {
            s.editor
                .update(cx, |ed, cx| ed.replace_text_in_range(None, text, w, cx))
        });
    }

    async fn key(&self, cx: &mut Acx, key: &str) {
        let stroke = gpui::Keystroke::parse(key).expect("key");
        let _ = cx.update(|w, app| w.dispatch_keystroke(stroke, app));
        self.pause(cx, 30).await;
    }

    fn start(&self, cx: &mut Acx, paths: &[&PathBuf]) {
        let paths = paths.iter().map(|p| (*p).clone()).collect();
        self.now(cx, |s, w, cx| s.open_startup_paths(paths, w, cx));
    }

    async fn settled(&self, cx: &mut Acx) -> bool {
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(15) {
            if self.now(cx, |s, _, _| {
                s.startup_open.is_none() && s.opening_paths.is_empty() && s.open_queue.is_empty()
            }) {
                self.pause(cx, 50).await;
                return true;
            }
            self.pause(cx, 10).await;
        }
        false
    }

    fn state(&self, cx: &mut Acx) -> (Tabs, String) {
        self.now(cx, |s, _, cx| {
            let notice = s.notice.clone().unwrap_or_default().to_string();
            (tabs(s, cx), notice)
        })
    }
}

pub(super) fn run(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    cx.spawn_in(window, async move |weak, cx| {
        let dir = state_path.parent().expect("folder").join("p104");
        std::fs::create_dir_all(&dir).expect("folder");
        let mut t = Scenes {
            weak: weak.clone(),
            dir,
            lines: String::new(),
            pass: true,
        };
        let _ = weak.update(cx, |s, _| s.isolated = false);
        one_file(&mut t, cx).await;
        composing(&mut t, cx).await;
        several_files(&mut t, cx).await;
        where_it_cannot_go(&mut t, cx).await;
        while_it_is_held(&mut t, cx).await;
        restored_tab(&mut t, cx).await;
        after_the_review(&mut t, cx).await;
        quitting_from_a_second_view(&mut t, cx).await;
        t.fresh(cx);
        t.lines.push_str(&format!(
            "P10_4_STARTUP_STATUS={}\n",
            if t.pass { "PASS" } else { "FAIL" }
        ));
        super::harness::finish(&weak, cx, &state_path, &t.lines, t.pass);
    })
    .detach();
}

async fn one_file(t: &mut Scenes, cx: &mut Acx) {
    let file = t.file("一つ.txt", "本文\r\n二行目\r\n");
    t.fresh(cx);
    hold(&[&file]);
    t.start(cx, &[&file]);
    t.typed(cx, "abX");
    t.key(cx, "backspace").await;
    t.typed(cx, "あ");
    t.key(cx, "enter").await;
    // The window looks every 200 ms while nothing is known to be opening.
    t.pause(cx, 400).await;
    let (before, said) = t.state(cx);
    t.check(
        "A_NOTHING_CHANGES_WHILE_THE_FILE_IS_READ",
        before == (vec![tab("", "", false)], 0) && said.contains("開いています"),
        format!("{before:?} notice={said:?}"),
    );
    hold(&[]);
    let done = t.settled(cx).await;
    let (after, notice) = t.state(cx);
    let want = (
        vec![
            tab("", "", false),
            tab("一つ.txt", "abあ\r\n本文\r\n二行目\r\n", true),
        ],
        1,
    );
    let disk = std::fs::read_to_string(&file).expect("file");
    t.check(
        "A_THE_TEXT_GOES_INTO_THE_FILE",
        done && after == want && notice.is_empty() && disk == "本文\r\n二行目\r\n",
        format!("{after:?} notice={notice:?}"),
    );
    t.typed(cx, "Z");
    let (next, _) = t.state(cx);
    t.now(cx, |s, w, cx| {
        s.route(EditorAction::Undo, w, cx);
        s.route(EditorAction::Undo, w, cx);
    });
    let (undone, _) = t.state(cx);
    t.check(
        "A_TYPING_GOES_ON_AND_UNDO_TAKES_IT_BACK",
        next.0[1].1 == "abあ\r\nZ本文\r\n二行目\r\n"
            && undone.0[1] == tab("一つ.txt", "本文\r\n二行目\r\n", false),
        format!("{next:?} {undone:?}"),
    );
    t.fresh(cx);
    t.start(cx, &[&file]);
    let done = t.settled(cx).await;
    let (after, notice) = t.state(cx);
    t.check(
        "A_WITHOUT_TYPING_AS_BEFORE",
        done && after
            == (
                vec![
                    tab("", "", false),
                    tab("一つ.txt", "本文\r\n二行目\r\n", false),
                ],
                1,
            )
            && notice.is_empty(),
        format!("{after:?} notice={notice:?}"),
    );
}

async fn composing(t: &mut Scenes, cx: &mut Acx) {
    let file = t.file("変換.txt", "本文\n");
    t.fresh(cx);
    hold(&[&file]);
    t.start(cx, &[&file]);
    t.pause(cx, 200).await;
    let mark = |t: &Scenes, cx: &mut Acx, text: &str| {
        t.now(cx, |s, w, cx| {
            s.editor.update(cx, |ed, cx| {
                ed.replace_and_mark_text_in_range(None, text, None, w, cx)
            })
        })
    };
    mark(t, cx, "きょう");
    hold(&[]);
    t.pause(cx, 500).await;
    let (during, _) = t.state(cx);
    let still = t.now(cx, |s, _, cx| s.editor.read(cx).composing());
    t.check(
        "B_A_COMPOSITION_IS_NOT_CUT_OFF",
        still && during == (vec![tab("", "", false)], 0),
        format!("composing={still} {during:?}"),
    );
    t.typed(cx, "今日");
    let done = t.settled(cx).await;
    let (after, _) = t.state(cx);
    t.check(
        "B_THE_COMMITTED_TEXT_GOES_INTO_THE_FILE",
        done && after
            == (
                vec![tab("", "", false), tab("変換.txt", "今日本文\n", true)],
                1,
            ),
        format!("{after:?}"),
    );
    // A click or another window ends the composition with the text it shows.
    t.fresh(cx);
    hold(&[&file]);
    t.start(cx, &[&file]);
    t.pause(cx, 100).await;
    mark(t, cx, "あす");
    t.now(cx, |s, w, cx| {
        s.editor.update(cx, |ed, cx| ed.unmark_text(w, cx));
    });
    hold(&[]);
    let done = t.settled(cx).await;
    let (after, _) = t.state(cx);
    t.check(
        "B_AN_ENDED_COMPOSITION_GOES_INTO_THE_FILE",
        done && after
            == (
                vec![tab("", "", false), tab("変換.txt", "あす本文\n", true)],
                1,
            ),
        format!("{after:?}"),
    );
}

async fn several_files(t: &mut Scenes, cx: &mut Acx) {
    let first = t.file("先.txt", "先\n");
    let second = t.file("後.txt", "後\n");
    t.fresh(cx);
    hold(&[&first, &second]);
    t.start(cx, &[&first, &second]);
    t.typed(cx, "1");
    hold(&[&second]);
    t.pause(cx, 300).await;
    t.typed(cx, "2");
    let (between, _) = t.state(cx);
    hold(&[]);
    let done = t.settled(cx).await;
    let (after, _) = t.state(cx);
    let want = vec![
        tab("", "", false),
        tab("先.txt", "先\n", false),
        tab("後.txt", "12後\n", true),
    ];
    t.check(
        "C_SEVERAL_FILES_ALL_OPEN_THEN_THE_SHOWN_ONE_TAKES_IT",
        between == (vec![tab("", "", false), tab("先.txt", "先\n", false)], 1)
            && done
            && after == (want, 2),
        format!("{between:?} {after:?}"),
    );
}

async fn where_it_cannot_go(t: &mut Scenes, cx: &mut Acx) {
    let missing = t.dir.join("ない.txt");
    t.fresh(cx);
    hold(&[&missing]);
    t.start(cx, &[&missing]);
    t.typed(cx, "残る");
    hold(&[]);
    let done = t.settled(cx).await;
    let (after, notice) = t.state(cx);
    t.check(
        "D_A_FAILURE_IS_SAID_AND_THE_TEXT_STAYS",
        done && after == (vec![tab("", "残る", true)], 0)
            && notice.lines().count() >= 2
            && notice.contains("「無題」のタブに入れました"),
        format!("{after:?} notice={notice:?}"),
    );

    let large = t.dir.join("大きい.log");
    let made = std::fs::File::create(&large).and_then(|f| f.set_len(65 * 1024 * 1024));
    t.fresh(cx);
    t.start(cx, &[&large]);
    t.typed(cx, "残る");
    let done = made.is_ok() && t.settled(cx).await;
    t.pause(cx, 1000).await;
    let (after, notice) = t.state(cx);
    let shown = t.now(cx, |s, _, _| s.tabs[s.active].large_file.is_some());
    t.check(
        "D_A_READ_ONLY_FILE_IS_NOT_CHANGED",
        done && shown
            && after.0[0] == tab("", "残る", true)
            && after.0.len() == 2
            && notice.contains("大容量閲覧")
            && notice.contains("「無題」"),
        format!(
            "shown={shown} tabs={} first={:?} notice={notice:?}",
            after.0.len(),
            after.0[0]
        ),
    );

    // Six bytes that are Shift_JIS as well: read-only until the user has chosen.
    let unclear = t.file("文字コード.txt", "前回\n");
    t.fresh(cx);
    t.start(cx, &[&unclear]);
    t.typed(cx, "残る");
    let done = t.settled(cx).await;
    let (after, notice) = t.state(cx);
    t.check(
        "D_A_FILE_THAT_WAITS_FOR_ITS_ENCODING_IS_NOT_CHANGED",
        done && after.0[0] == tab("", "残る", true)
            && after.0[1] == tab("文字コード.txt", "前回\n", false)
            && notice.contains("「無題」"),
        format!("{after:?} notice={notice:?}"),
    );

    let slow = t.file("遅い.txt", "遅い\n");
    t.fresh(cx);
    hold(&[&slow]);
    t.start(cx, &[&slow]);
    t.typed(cx, "残る");
    t.now(cx, |s, _, _| {
        if let Some(open) = s.startup_open.as_mut() {
            open.long_ago();
        }
    });
    t.pause(cx, 400).await;
    let (late, notice) = t.state(cx);
    hold(&[]);
    let done = t.settled(cx).await;
    let (after, _) = t.state(cx);
    t.check(
        "D_A_VERY_SLOW_FILE_DOES_NOT_KEEP_THE_TEXT",
        late == (vec![tab("", "残る", true)], 0)
            && notice.contains("「無題」")
            && done
            && after
                == (
                    vec![tab("", "残る", true), tab("遅い.txt", "遅い\n", false)],
                    1,
                ),
        format!("{late:?} {after:?} notice={notice:?}"),
    );
}

async fn while_it_is_held(t: &mut Scenes, cx: &mut Acx) {
    let file = t.file("終了.txt", "本文\n");
    t.fresh(cx);
    hold(&[&file]);
    t.start(cx, &[&file]);
    t.typed(cx, "未保存");
    let (told, asks) = t.now(cx, |s, w, cx| {
        s.route(EditorAction::Paste, w, cx);
        let told = s.notice.clone().unwrap_or_default().to_string();
        // Quitting, and answering its question with "cancel".
        super::set_quit_prompt_answer(Some(0));
        s.request_quit(w, cx);
        super::set_quit_prompt_answer(None);
        let asks = !s.quitting && !s.prompting;
        (told, asks)
    });
    let (state, _) = t.state(cx);
    t.check(
        "E_COMMANDS_WAIT_AND_QUITTING_ASKS",
        told.contains("もう一度") && asks && state == (vec![tab("", "未保存", true)], 0),
        format!("told={told:?} asks={asks} {state:?}"),
    );
    hold(&[]);
    t.settled(cx).await;

    // A file handed over to a window in use: its document is the user's, nothing is held.
    t.fresh(cx);
    t.now(cx, |s, _, _| {
        if let Some(past) = Instant::now().checked_sub(Duration::from_secs(60)) {
            s.started = past;
        }
    });
    hold(&[&file]);
    tab_ops::queue_open_paths(vec![file.clone()]);
    t.pause(cx, 500).await;
    t.typed(cx, "今の文書");
    let held = t.now(cx, |s, _, _| s.startup_open.is_some());
    hold(&[]);
    let done = t.settled(cx).await;
    let (after, _) = t.state(cx);
    t.check(
        "E_A_WINDOW_IN_USE_IS_NOT_HELD_UP",
        !held
            && done
            && after
                == (
                    vec![tab("", "今の文書", true), tab("終了.txt", "本文\n", false)],
                    1,
                ),
        format!("held={held} {after:?}"),
    );
    // Finder delivers the file of a start as an event.
    t.fresh(cx);
    t.now(cx, |s, _, _| s.started = Instant::now());
    hold(&[&file]);
    tab_ops::queue_open_paths(vec![file.clone()]);
    t.pause(cx, 500).await;
    t.typed(cx, "渡");
    hold(&[]);
    let done = t.settled(cx).await;
    let (after, _) = t.state(cx);
    t.check(
        "E_A_START_FROM_FINDER_IS_HELD",
        done && after
            == (
                vec![tab("", "", false), tab("終了.txt", "渡本文\n", true)],
                1,
            ),
        format!("{after:?}"),
    );
}

/// A tab of the last session whose file has not been read yet; another tab is shown.
fn placeholder(t: &Scenes, cx: &mut Acx, file: &Path) {
    t.fresh(cx);
    t.now(cx, |s, w, cx| {
        s.open_text_in_new_tab("", "前回.txt", w, cx);
        let last = s.tabs.len() - 1;
        s.tabs[last].pending_session_path = Some(file.to_path_buf());
        s.tabs[last].restore_slot_id = Some(9_000_001);
        let view = s.tabs[last].view;
        s.editor.update(cx, |ed, _| {
            let _ = ed.app.set_view_read_only(view, true);
        });
        s.activate_tab(0, w, cx);
    });
}

/// The file named at start is one the session brings back, in a tab that is not shown.
async fn restored_tab(t: &mut Scenes, cx: &mut Acx) {
    let file = t.file("前回.txt", "last time\n");
    placeholder(t, cx, &file);
    t.start(cx, &[&file]);
    t.typed(cx, "追記");
    t.pause(cx, 200).await;
    let (before, _) = t.state(cx);
    t.now(cx, |s, w, cx| {
        s.fill_restored_slot_for_test(9_000_001, file.clone(), w, cx)
    });
    let done = t.settled(cx).await;
    let (after, notice) = t.state(cx);
    t.check(
        "F_A_RESTORED_FILE_IS_SHOWN_AND_TAKES_IT",
        before == (vec![tab("", "", false), tab("", "", false)], 1)
            && done
            && after
                == (
                    vec![tab("", "", false), tab("前回.txt", "追記last time\n", true)],
                    1,
                )
            && notice.is_empty(),
        format!("{before:?} {after:?} notice={notice:?}"),
    );
}

/// What the limited review of the first version found.
async fn after_the_review(t: &mut Scenes, cx: &mut Acx) {
    let missing = t.dir.join("ない.txt");
    let file = t.file("名前.txt", "本文\n");

    // The shown document is neither the named file nor untitled.
    t.fresh(cx);
    t.now(cx, |s, w, cx| {
        s.open_text_in_new_tab("別の文書\n", "別", w, cx)
    });
    hold(&[&missing]);
    t.start(cx, &[&missing]);
    t.typed(cx, "残");
    let edit = t.now(cx, |s, w, cx| {
        s.save_active(false, w, cx);
        let saving = s.prompting;
        let result = s.editor.update(cx, |ed, _| {
            (ed.app).convert_line_endings(ed.view, momiji_storage::LineEnding::CrLf)
        });
        (saving, format!("{result:?}"))
    });
    hold(&[]);
    let done = t.settled(cx).await;
    t.typed(cx, "る");
    let (after, notice) = t.state(cx);
    t.check(
        "G_A_THIRD_DOCUMENT_NEVER_TAKES_THE_TEXT",
        done && after == (vec![tab("", "残る", true), tab("", "別の文書\n", false)], 0)
            && notice.contains("ない.txt"),
        format!("{after:?} notice={notice:?}"),
    );
    t.check(
        "G_NO_OTHER_EDIT_AND_NO_SAVE_WHILE_HELD",
        edit == (false, "Err(FilesOpening)".to_owned()),
        format!("{edit:?}"),
    );

    t.fresh(cx);
    hold(&[&file]);
    t.start(cx, &[&missing, &file]);
    t.typed(cx, "入");
    t.pause(cx, 300).await;
    hold(&[]);
    let done = t.settled(cx).await;
    let (after, notice) = t.state(cx);
    t.check(
        "G_A_FAILURE_STAYS_WHEN_ANOTHER_FILE_OPENS",
        done && after
            == (
                vec![tab("", "", false), tab("名前.txt", "入本文\n", true)],
                1,
            )
            && notice.contains("ない.txt"),
        format!("{after:?} notice={notice:?}"),
    );

    placeholder(t, cx, &file);
    t.start(cx, &[&file]);
    t.now(cx, |s, w, cx| {
        s.editor.update(cx, |ed, cx| {
            ed.replace_and_mark_text_in_range(None, "きょう", None, w, cx)
        });
        s.fill_restored_slot_for_test(9_000_001, file.clone(), w, cx);
    });
    t.pause(cx, 400).await;
    let still = t.now(cx, |s, _, cx| s.editor.read(cx).composing());
    t.typed(cx, "今日");
    let done = t.settled(cx).await;
    let (after, _) = t.state(cx);
    t.check(
        "G_A_COMPOSITION_OVER_A_RESTORED_TAB_IS_KEPT",
        still && done && after.0[1] == tab("名前.txt", "今日本文\n", true),
        format!("composing={still} {after:?}"),
    );

    // Nothing typed for long: what comes later is still held.
    t.fresh(cx);
    t.now(cx, |s, w, cx| {
        s.open_text_in_new_tab("別の文書\n", "別", w, cx)
    });
    hold(&[&file]);
    t.start(cx, &[&file]);
    // Really longer than the limit, and the key is seen before the file opens.
    t.pause(cx, 10_500).await;
    let held = t.now(cx, |s, _, _| s.startup_open.is_some());
    t.typed(cx, "後");
    t.pause(cx, 100).await;
    hold(&[]);
    let done = t.settled(cx).await;
    let (after, _) = t.state(cx);
    t.check(
        "G_A_LONG_WAIT_WITHOUT_TYPING_IS_STILL_HELD",
        held && done
            && after.0[1..]
                == [
                    tab("", "別の文書\n", false),
                    tab("名前.txt", "後本文\n", true),
                ],
        format!("held={held} {after:?}"),
    );

    // The hold is over, and the slow file is read while text is being composed.
    t.fresh(cx);
    hold(&[&file]);
    t.start(cx, &[&file]);
    t.typed(cx, "先");
    t.pause(cx, 100).await;
    t.now(cx, |s, w, cx| {
        s.enter_held_input(w, cx);
        s.editor.update(cx, |ed, cx| {
            ed.replace_and_mark_text_in_range(None, "きょう", None, w, cx)
        });
    });
    hold(&[]);
    t.pause(cx, 400).await;
    let still = t.now(cx, |s, _, cx| s.any_ime_composing(cx) && s.tabs.len() == 1);
    t.typed(cx, "今日");
    let done = t.settled(cx).await;
    let (after, _) = t.state(cx);
    t.check(
        "G_A_LATE_FILE_WAITS_FOR_A_COMPOSITION",
        still && done && after.0 == [tab("", "先今日", true), tab("名前.txt", "本文\n", false)],
        format!("composing={still} {after:?}"),
    );

    // The shown tab is still being restored when the named file fails.
    placeholder(t, cx, &file);
    t.now(cx, |s, w, cx| s.activate_tab(1, w, cx));
    t.start(cx, &[&missing]);
    t.typed(cx, "残");
    let done = t.settled(cx).await;
    t.now(cx, |s, w, cx| {
        s.fill_restored_slot_for_test(9_000_001, file.clone(), w, cx);
    });
    t.pause(cx, 500).await;
    t.typed(cx, "る");
    let (after, notice) = t.state(cx);
    t.check(
        "G_A_TAB_STILL_LOADING_DOES_NOT_TAKE_THE_REST",
        done && after
            == (
                vec![tab("", "残る", true), tab("名前.txt", "本文\n", false)],
                0,
            ),
        format!("{after:?} notice={notice:?}"),
    );

    // The restored tab is the named file, and it cannot be read.
    placeholder(t, cx, &missing);
    t.start(cx, &[&missing]);
    t.typed(cx, "残");
    t.now(cx, |s, w, cx| {
        s.fill_restored_slot_for_test(9_000_001, missing.clone(), w, cx);
    });
    let done = t.settled(cx).await;
    let (after, notice) = t.state(cx);
    t.check(
        "G_A_RESTORED_FILE_THAT_FAILS_IS_SAID",
        done && after.0.iter().any(|x| *x == tab("", "残", true)) && notice.contains("ない.txt"),
        format!("{after:?} notice={notice:?}"),
    );

    // The keys of Vi: i, then text; INSERT goes on in the file.
    t.fresh(cx);
    t.now(cx, |s, _, cx| super::p8_8_7_harness::set_vi(s, true, cx));
    t.pause(cx, 50).await;
    hold(&[&file]);
    t.start(cx, &[&file]);
    for key in ["i", "a", "d", "d"] {
        t.key(cx, key).await;
    }
    hold(&[]);
    let done = t.settled(cx).await;
    t.key(cx, "x").await;
    let (after, _) = t.state(cx);
    t.now(cx, |s, _, cx| super::p8_8_7_harness::set_vi(s, false, cx));
    t.check(
        "G_VI_INSERT_IS_HELD_TOO",
        done && after
            == (
                vec![tab("", "", false), tab("名前.txt", "addx本文\n", true)],
                1,
            ),
        format!("{after:?}"),
    );
}

/// Phase 10-4-R1: the document typed into is shown twice, and the composition is in the second
/// view. Quitting then waits, as for the first view; what was held before it is not lost.
async fn quitting_from_a_second_view(t: &mut Scenes, cx: &mut Acx) {
    let file = t.file("二つの表示.txt", "本文\n");
    t.fresh(cx);
    t.now(cx, |s, w, cx| {
        let first = s.tabs[0].view;
        let second = s.editor.update(cx, |ed, _| {
            let doc = ed.app.view_state(first).expect("view").document;
            ed.app.add_view(doc, crate::Mode::Text).expect("view")
        });
        s.tabs.push(super::Tab::new(second, "無題".into()));
        s.activate_tab(1, w, cx);
    });
    hold(&[&file]);
    t.start(cx, &[&file]);
    t.typed(cx, "残");
    t.now(cx, |s, w, cx| {
        s.editor.update(cx, |ed, cx| {
            ed.replace_and_mark_text_in_range(None, "に", None, w, cx)
        })
    });
    let check = t.now(cx, |s, _, cx| s.check_views_quit_protection(cx));
    let waits = matches!(check, diff_panel::CloseProtectionCheck::BlockedImeComposing);
    // Without the check the window would close here, and the scene with it.
    let stays = waits
        && t.now(cx, |s, w, cx| {
            s.request_quit(w, cx);
            !s.quitting && s.editor.read(cx).held_input.as_deref() == Some("残")
        });
    t.typed(cx, "二");
    hold(&[]);
    let done = t.settled(cx).await;
    let (after, _) = t.state(cx);
    t.check(
        "H_QUITTING_WAITS_FOR_A_COMPOSITION_IN_A_SECOND_VIEW",
        stays && done && after.0[2] == tab("二つの表示.txt", "残二本文\n", true),
        format!("{check:?} stays={stays} {after:?}"),
    );
}
