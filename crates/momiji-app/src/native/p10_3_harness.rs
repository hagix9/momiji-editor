// SPDX-License-Identifier: Apache-2.0
//! Phase 10-3 verification (gui-test only): the recovery candidates in the window. What is shown
//! is what is compared, restored and discarded; nothing else is removed. The records are written
//! by separate stores, as earlier starts of the program would leave them. Keys go through
//! `Window::dispatch_keystroke`. Every check prints `P10_3_<id>=PASS|FAIL`.

use super::*;
use crate::diff_session::{DiffSideSource, DiffTopology};
use momiji_core::BytePos;
use momiji_storage::{Encoding, LineEnding, RecoveryStore, sha256_hex};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

type Weak = gpui::WeakEntity<Shell>;
type Acx = gpui::AsyncWindowContext;
type Cx<'a> = Context<'a, Shell>;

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

/// A record as another start of the program leaves it.
fn leave(root: &Path, doc: &str, generation: u64, path: Option<&Path>, base: &str, text: &str) {
    let store = RecoveryStore::open(root).expect("store");
    leave_in(&store, doc, generation, path, base, text);
}

fn leave_in(
    store: &RecoveryStore,
    doc: &str,
    generation: u64,
    path: Option<&Path>,
    base: &str,
    text: &str,
) {
    let sha = path.map(|_| sha256_hex(base.as_bytes()));
    store
        .write_autosave_detailed(
            doc,
            generation,
            path,
            sha.as_deref(),
            Encoding::Utf8,
            false,
            LineEnding::Lf,
            generation,
            text.as_bytes(),
        )
        .expect("record");
}

/// The two sides of the comparison opened last.
fn compared(s: &Shell) -> Option<(String, String, String)> {
    let id = s.tabs.last()?.diff_tab?;
    let tab = s.diff_tabs.get(&id)?;
    let side = |source: &DiffSideSource| match source {
        DiffSideSource::ReadOnlyText { text, .. } => text.to_string(),
        DiffSideSource::AppView { .. } => "<editable>".to_owned(),
    };
    let DiffTopology::TwoWay { left, right } = tab.session.topology();
    Some((side(left), side(right), tab.right_meta.label.to_string()))
}

impl Scenes {
    fn check(&mut self, id: &str, ok: bool, detail: String) {
        self.pass &= ok;
        let word = if ok { "PASS" } else { "FAIL" };
        self.lines
            .push_str(&format!("P10_3_{id}={word} {detail}\n"));
        let _ = std::fs::write(self.dir.with_file_name("fixture.partial"), &self.lines);
    }

    fn now<R>(&self, cx: &mut Acx, f: impl FnOnce(&mut Shell, &mut Window, &mut Cx) -> R) -> R {
        self.weak.update_in(cx, f).expect("window")
    }

    async fn pause(&self, cx: &mut Acx, ms: u64) {
        let timer = cx.background_executor().timer(Duration::from_millis(ms));
        timer.await;
    }

    async fn until(&self, cx: &mut Acx, mut f: impl FnMut(&mut Shell, &mut Cx) -> bool) -> bool {
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(10) {
            let done = self.now(cx, |s, w, cx| {
                let _ = s.poll_all_diff_tabs(w, cx);
                f(s, cx)
            });
            if done {
                return true;
            }
            self.pause(cx, 10).await;
        }
        false
    }

    /// Finds the records again, as a start does. Returns their number.
    fn scan(&self, cx: &mut Acx) -> usize {
        self.now(cx, |s, _, cx| {
            let store = s.phase7.recovery.clone().expect("store");
            s.phase7.pending_recovery = store.scan_recovery_candidates().expect("scan");
            s.phase7.recovery_choice = Default::default();
            s.phase7.restored_doc_map.clear();
            s.notice = None;
            cx.notify();
            s.phase7.pending_recovery.len()
        })
    }

    fn on_disk(&self, cx: &mut Acx) -> Vec<String> {
        self.now(cx, |s, _, _| {
            let store = s.phase7.recovery.clone().expect("store");
            let all = store.scan_recovery_candidates().expect("scan");
            let mut texts: Vec<String> = all
                .into_iter()
                .filter_map(|c| c.recovered_content)
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .collect();
            texts.sort();
            texts
        })
    }

    /// Chooses the candidate with this text. Returns its record.
    fn choose(&self, cx: &mut Acx, text: &str) -> PathBuf {
        self.now(cx, |s, _, cx| {
            let list = &s.phase7.pending_recovery;
            let index = list
                .iter()
                .position(|c| c.recovered_content.as_deref() == Some(text.as_bytes()))
                .expect("candidate");
            let record = list[index].meta_path.clone();
            s.show_recovery_candidate(index, cx);
            record
        })
    }

    fn asking(&self, cx: &mut Acx) -> bool {
        self.now(cx, |s, _, _| s.phase7.recovery_choice.confirm.is_some())
    }

    async fn key(&self, cx: &mut Acx, key: &str) {
        let stroke = gpui::Keystroke::parse(key).expect("key");
        let _ = cx.update(|w, app| w.dispatch_keystroke(stroke, app));
        self.pause(cx, 60).await;
    }

    fn clear(&self, cx: &mut Acx) {
        self.now(cx, |s, _, cx| {
            let store = s.phase7.recovery.clone().expect("store");
            for c in store.scan_recovery_candidates().expect("scan") {
                if let Some(m) = c.meta {
                    let _ = store.discard_candidate(&m.doc_id, m.generation);
                }
                let _ = std::fs::remove_file(&c.meta_path);
                let _ = std::fs::remove_file(&c.content_path);
            }
            s.phase7.pending_recovery.clear();
            s.phase7.recovery_choice = Default::default();
            cx.notify();
        });
    }
}

pub(super) fn run(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    cx.spawn_in(window, async move |weak, cx| {
        let dir = state_path.parent().expect("folder").join("p103");
        std::fs::create_dir_all(dir.join("a")).expect("folder");
        std::fs::create_dir_all(dir.join("b")).expect("folder");
        let root = weak
            .update_in(cx, |s, _, _| {
                s.isolated = false;
                let store = s.phase7.recovery.as_ref().expect("store");
                store.root().to_path_buf()
            })
            .expect("window");
        let mut t = Scenes {
            weak: weak.clone(),
            dir,
            lines: String::new(),
            pass: true,
        };
        what_is_compared_is_restored(&mut t, &root, cx).await;
        names(&mut t, &root, cx).await;
        the_question(&mut t, &root, cx).await;
        nothing_reaches_the_document(&mut t, &root, cx).await;
        encodings(&mut t, &root, cx).await;
        records_that_changed(&mut t, &root, cx).await;
        earlier_version(&mut t, cx).await;
        t.clear(cx);
        t.lines.push_str(&format!(
            "P10_3_RECOVERY_STATUS={}\n",
            if t.pass { "PASS" } else { "FAIL" }
        ));
        super::harness::finish(&weak, cx, &state_path, &t.lines, t.pass);
    })
    .detach();
}

async fn what_is_compared_is_restored(t: &mut Scenes, root: &Path, cx: &mut Acx) {
    let file = t.dir.join("report.txt");
    std::fs::write(&file, "on disk\n").expect("file");
    let texts = ["first edit\n", "second edit\n", "third edit\n"];
    for wanted in [2, 0, 1] {
        for (i, text) in texts.iter().enumerate() {
            leave(
                root,
                "d_10_1_1",
                i as u64 + 1,
                Some(&file),
                "on disk\n",
                text,
            );
        }
        let found = t.scan(cx);
        let newest_first = t.now(cx, |s, _, _| {
            s.phase7.pending_recovery[s.shown_recovery_index()]
                .recovered_content
                .as_deref()
                == Some(texts[2].as_bytes())
        });
        let record = t.choose(cx, texts[wanted]);
        t.now(cx, |s, w, cx| s.compare_recovery_candidate(&record, w, cx));
        let opened = t
            .until(cx, |s, _| {
                compared(s).is_some_and(|(_, right, _)| right == texts[wanted])
            })
            .await;
        let (left, right, label) = t.now(cx, |s, _, _| compared(s)).unwrap_or_default();
        let restored = t.now(cx, |s, w, cx| {
            let index = s.shown_recovery_index();
            s.restore_recovery_candidate(index, w, cx);
            let view = s.tabs[s.active].view;
            text_of(s, cx, view)
        });
        let disk = std::fs::read_to_string(&file).unwrap_or_default();
        let kept = t.on_disk(cx);
        t.check(
            &format!("A{wanted}_COMPARED_IS_RESTORED"),
            found == 3
                && newest_first
                && opened
                && left == "on disk\n"
                && right == restored
                && restored == texts[wanted]
                && label.contains("report.txt")
                && disk == "on disk\n"
                && kept.len() == 3,
            format!("found={found} newest_first={newest_first} left={left:?} right={right:?} restored={restored:?} kept={}", kept.len()),
        );
        // Closed without saving: only what the restored text is proved to contain may go.
        t.now(cx, |s, _, _| {
            s.phase7.doc_ids.clear();
            s.phase7.restored_doc_map.clear();
        });
        t.clear(cx);
    }
}

async fn names(t: &mut Scenes, root: &Path, cx: &mut Acx) {
    let (a, b) = (t.dir.join("a/memo.txt"), t.dir.join("b/memo.txt"));
    std::fs::write(&a, "a\n").expect("file");
    std::fs::write(&b, "b\n").expect("file");
    leave(root, "d_20_1_1", 1, Some(&a), "a\n", "edit in a\n");
    leave(root, "d_20_1_2", 1, Some(&b), "b\n", "edit in b\n");
    leave(
        root,
        "d_20_1_3",
        1,
        None,
        "",
        "\n\n  買い物の一覧\nりんご\n",
    );
    leave(root, "d_20_1_4", 1, None, "", "会議の記録\n");
    let found = t.scan(cx);
    for language in [Language::Japanese, Language::English] {
        let (titles, lines, shown) = t.now(cx, |s, _, cx| {
            let before = std::mem::replace(&mut s.language, language);
            let list = s.phase7.pending_recovery.clone();
            let titles: Vec<String> = list.iter().map(|c| s.recovery_title(c)).collect();
            let lines = s.discard_recovery_lines(&list[0]).join("\n");
            let shown = s.render_recovery_banner(cx).is_some();
            s.language = before;
            (titles, lines, shown)
        });
        let mut different = titles.clone();
        different.sort();
        different.dedup();
        let (lost, stays, untitled) = if language == Language::Japanese {
            ("失われます", "元のファイルは削除も変更もしません", "無題")
        } else {
            ("will be lost", "neither deleted nor changed", "Untitled")
        };
        let ok = found == 4
            && different.len() == 4
            && titles.iter().filter(|x| x.contains("memo.txt")).count() == 2
            && titles.iter().filter(|x| x.contains(untitled)).count() == 2
            && titles.iter().any(|x| x.contains("買い物の一覧"))
            && lines.contains(lost)
            && lines.contains(stays)
            && lines.contains("memo.txt")
            && lines.contains("20")
            && shown;
        t.check(
            &format!("B_NAMES_{language:?}").to_uppercase(),
            ok,
            format!("found={found} different={} banner={shown}", different.len()),
        );
    }
    // An untitled document is compared with nothing and restored as it was.
    let record = t.choose(cx, "会議の記録\n");
    t.now(cx, |s, w, cx| s.compare_recovery_candidate(&record, w, cx));
    let opened = t
        .until(cx, |s, _| {
            compared(s).is_some_and(|(left, right, _)| left.is_empty() && right == "会議の記録\n")
        })
        .await;
    let restored = t.now(cx, |s, w, cx| {
        let index = s.shown_recovery_index();
        s.restore_recovery_candidate(index, w, cx);
        let view = s.tabs[s.active].view;
        text_of(s, cx, view)
    });
    t.check(
        "B_UNTITLED",
        opened && restored == "会議の記録\n",
        format!("compared={opened} restored={restored:?}"),
    );
    t.clear(cx);
}

async fn the_question(t: &mut Scenes, root: &Path, cx: &mut Acx) {
    let file = t.dir.join("keep.txt");
    std::fs::write(&file, "original\n").expect("file");
    leave(root, "d_30_1_1", 1, Some(&file), "original\n", "one\n");
    leave(root, "d_30_1_2", 1, None, "", "two\n");
    t.scan(cx);
    let record = t.choose(cx, "one\n");
    let before = t.now(cx, |s, _, cx| {
        let view = s.editor.read(cx).view;
        text_of(s, cx, view)
    });
    let mut kept = true;
    for keys in [
        &["escape"][..],
        &["enter"],
        &["space"],
        &["x", "enter", "enter", "enter"],
    ] {
        t.now(cx, |s, w, cx| s.ask_discard_recovery(&record, w, cx));
        let asked = t.asking(cx);
        t.pause(cx, 120).await;
        let mut after = String::new();
        for (i, key) in keys.iter().enumerate() {
            // Behind the question nothing takes a key; the further ones find it closed.
            if t.asking(cx) {
                t.key(cx, key).await;
            }
            if i == 0 {
                after = t.now(cx, |s, _, cx| {
                    let view = s.editor.read(cx).view;
                    text_of(s, cx, view)
                });
            }
        }
        kept &= asked && !t.asking(cx) && after == before && t.on_disk(cx).len() == 2;
    }
    t.check("C_KEYS_KEEP_THE_CANDIDATE", kept, format!("kept={kept}"));
    // While the question is open the other actions wait; a discard needs the question.
    let tabs = t.now(cx, |s, _, _| s.tabs.len());
    let waits = t.now(cx, |s, w, cx| {
        s.discard_recovery_confirmed(w, cx);
        s.ask_discard_recovery(&record, w, cx);
        s.compare_recovery_candidate(&record, w, cx);
        s.phase7.pending_recovery.len() == 2
    });
    t.now(cx, |s, w, cx| {
        s.discard_recovery_confirmed(w, cx);
        // The second click of an impatient user.
        s.discard_recovery_confirmed(w, cx);
        s.ask_discard_recovery(&record, w, cx);
    });
    let gone = t
        .until(cx, |s, _| s.phase7.pending_recovery.len() == 1)
        .await;
    let left = t.on_disk(cx);
    let tabs_after = t.now(cx, |s, _, _| s.tabs.len());
    let disk = std::fs::read_to_string(&file).unwrap_or_default();
    t.check(
        "C_ONLY_THE_CONFIRMED_ONE_GOES",
        waits
            && gone
            && left == ["two\n"]
            && disk == "original\n"
            && tabs == tabs_after
            && !t.asking(cx),
        format!(
            "waits={waits} gone={gone} left={left:?} original_kept={}",
            disk == "original\n"
        ),
    );
    // A click that was meant for the record that is gone finds nothing.
    let stale = t.now(cx, |s, w, cx| {
        s.ask_discard_recovery(&record, w, cx);
        s.phase7.recovery_choice.confirm.is_none()
    });
    t.check(
        "C_A_LATE_CLICK_FINDS_NOTHING",
        stale,
        format!("stale={stale}"),
    );
    t.clear(cx);
}

/// Shortcuts, menu commands and a stolen focus while the question is open.
async fn nothing_reaches_the_document(t: &mut Scenes, root: &Path, cx: &mut Acx) {
    leave(root, "d_60_1_1", 1, None, "", "kept\n");
    t.scan(cx);
    let record = t.choose(cx, "kept\n");
    t.now(cx, |s, w, cx| {
        s.new_tab(w, cx);
        s.focus_editor(w, cx);
    });
    t.pause(cx, 120).await;
    t.key(cx, "y").await;
    let state = |s: &mut Shell, cx: &mut Cx| {
        let view = s.editor.read(cx).view;
        (s.tabs.len(), s.active, text_of(s, cx, view))
    };
    let before = t.now(cx, |s, _, cx| state(s, cx));
    t.now(cx, |s, w, cx| s.ask_discard_recovery(&record, w, cx));
    t.pause(cx, 120).await;
    let new_tab = if cfg!(target_os = "macos") {
        "cmd-n"
    } else {
        "ctrl-n"
    };
    let undo = if cfg!(target_os = "macos") {
        "cmd-z"
    } else {
        "ctrl-z"
    };
    for key in [new_tab, undo] {
        t.key(cx, key).await;
    }
    // The way of a menu command.
    for action in [
        Box::new(NewTab) as Box<dyn gpui::Action>,
        Box::new(Undo),
        Box::new(CloseTab),
    ] {
        t.now(cx, |_, w, cx| w.dispatch_action(action, cx));
        t.pause(cx, 60).await;
    }
    // A tab that finished loading takes the focus.
    t.now(cx, |s, w, cx| s.focus_editor(w, cx));
    t.pause(cx, 120).await;
    t.key(cx, "z").await;
    let behind = t.now(cx, |s, _, cx| state(s, cx));
    let asked = t.asking(cx);
    // Another panel that also listens to Esc.
    t.now(cx, |s, _, cx| {
        s.ai.controller.panel_open = true;
        cx.notify();
    });
    t.pause(cx, 60).await;
    t.key(cx, "escape").await;
    let closed = !t.asking(cx);
    let panel = t.now(cx, |s, _, _| {
        std::mem::take(&mut s.ai.controller.panel_open)
    });
    t.check(
        "C_NOTHING_REACHES_THE_DOCUMENT",
        before.2 == "y" && behind == before && asked && closed && panel,
        format!(
            "before={before:?} behind={behind:?} asked={asked} closed={closed} panel_stays={panel}"
        ),
    );
    // After a comparison, whose sides draw no editor, the shortcuts work again.
    t.now(cx, |s, w, cx| s.compare_recovery_candidate(&record, w, cx));
    let opened = t
        .until(cx, |s, _| {
            compared(s).is_some_and(|(_, right, _)| right == "kept\n")
        })
        .await;
    t.now(cx, |s, w, cx| s.ask_discard_recovery(&record, w, cx));
    t.pause(cx, 120).await;
    t.key(cx, "escape").await;
    t.pause(cx, 120).await;
    let tabs = t.now(cx, |s, _, _| s.tabs.len());
    t.key(cx, new_tab).await;
    let more = t.now(cx, |s, _, _| s.tabs.len());
    t.check(
        "C_SHORTCUTS_WORK_AFTER_A_COMPARISON",
        opened && more == tabs + 1,
        format!("opened={opened} tabs={tabs} after={more}"),
    );
    t.clear(cx);
}

/// The original is read in the encoding of the record; a byte order mark is no difference; an
/// original that is gone is compared as nothing.
async fn encodings(t: &mut Scenes, root: &Path, cx: &mut Acx) {
    let (sjis, bom, gone) = (
        t.dir.join("s.txt"),
        t.dir.join("bom.txt"),
        t.dir.join("gone.txt"),
    );
    let sjis_bytes: &[u8] = b"\x82\xa0\n";
    let bom_bytes: &[u8] = b"\xef\xbb\xbfsame\n";
    std::fs::write(&sjis, sjis_bytes).expect("file");
    std::fs::write(&bom, bom_bytes).expect("file");
    let store = RecoveryStore::open(root).expect("store");
    let kept = [
        (
            "d_70_1_1",
            &sjis,
            sjis_bytes,
            Encoding::ShiftJis,
            false,
            "あい\n",
            "あ\n",
        ),
        (
            "d_70_1_2",
            &bom,
            bom_bytes,
            Encoding::Utf8Bom,
            true,
            "same\n",
            "\u{FEFF}same\n",
        ),
        (
            "d_70_1_3",
            &gone,
            b"x\n",
            Encoding::Utf8,
            false,
            "was here\n",
            "",
        ),
    ];
    for (doc, path, base, encoding, mark, text, _) in kept {
        let sha = sha256_hex(base);
        store
            .write_autosave_detailed(
                doc,
                1,
                Some(path),
                Some(&sha),
                encoding,
                mark,
                LineEnding::Lf,
                1,
                text.as_bytes(),
            )
            .expect("record");
    }
    t.scan(cx);
    for (doc, _, _, _, mark, text, original) in kept {
        let record = t.choose(cx, text);
        t.now(cx, |s, w, cx| s.compare_recovery_candidate(&record, w, cx));
        let right = if mark {
            format!("\u{FEFF}{text}")
        } else {
            text.to_owned()
        };
        let opened = t
            .until(cx, |s, _| {
                compared(s).is_some_and(|(l, r, _)| l == original && r == right)
            })
            .await;
        let seen = t.now(cx, |s, _, _| (compared(s), s.notice.clone()));
        t.check(
            &format!("F_COMPARED_{}", &doc[7..]),
            opened,
            format!("{seen:?}"),
        );
    }
    t.clear(cx);
    // A save as UTF-8 that was interrupted before the file was replaced: the file is still what
    // it was, in its own encoding, and not in the one the record names.
    let original: &[u8] = b"\x82\xb1\x82\xea\x82\xcd\x8c\xb3\x82\xcc\x83\x74\x83\x40\x83\x43\x83\x8b\x82\xcc\x93\xe0\x97\x65\x82\xc5\x82\xb7\x81\x42\x0a";
    std::fs::write(&sjis, original).expect("file");
    let new = "これは新しい内容です。\n";
    store
        .begin_normal_save_commit(
            "d_70_1_4",
            1,
            &sjis,
            &sha256_hex(original),
            &sha256_hex(new.as_bytes()),
            Encoding::Utf8,
            LineEnding::Lf,
            new.as_bytes(),
        )
        .expect("record");
    t.scan(cx);
    let record = t.choose(cx, new);
    t.now(cx, |s, w, cx| s.compare_recovery_candidate(&record, w, cx));
    let opened = t
        .until(cx, |s, _| {
            compared(s).is_some_and(|(l, r, _)| l == "これは元のファイルの内容です。\n" && r == new)
        })
        .await;
    let seen = t.now(cx, |s, _, _| (compared(s), s.notice.clone()));
    t.check("F_COMPARED_INTERRUPTED_SAVE", opened, format!("{seen:?}"));
    t.clear(cx);
}

async fn records_that_changed(t: &mut Scenes, root: &Path, cx: &mut Acx) {
    leave(root, "d_40_1_1", 1, None, "", "shown\n");
    t.scan(cx);
    let record = t.choose(cx, "shown\n");
    t.now(cx, |s, w, cx| s.ask_discard_recovery(&record, w, cx));
    let _ = std::fs::remove_file(&record);
    let _ = std::fs::remove_file(record.with_extension("bin"));
    leave(root, "d_40_1_1", 1, None, "", "not shown\n");
    t.now(cx, |s, w, cx| s.discard_recovery_confirmed(w, cx));
    let told = t.until(cx, |s, _| s.notice.is_some()).await;
    let left = t.on_disk(cx);
    t.check(
        "D_CHANGED_AFTER_THE_QUESTION",
        told && left == ["not shown\n"],
        format!("told={told} left={left:?}"),
    );
    t.clear(cx);
    // The text cannot be read again: a folder stands in its place.
    leave(root, "d_40_1_2", 1, None, "", "stays listed\n");
    t.scan(cx);
    let record = t.choose(cx, "stays listed\n");
    let content = record.with_extension("bin");
    t.now(cx, |s, w, cx| s.ask_discard_recovery(&record, w, cx));
    let _ = std::fs::remove_file(&content);
    std::fs::create_dir_all(content.join("x")).expect("folder");
    t.now(cx, |s, w, cx| s.discard_recovery_confirmed(w, cx));
    let told = t.until(cx, |s, _| s.notice.is_some()).await;
    let listed = t.now(cx, |s, _, _| s.phase7.pending_recovery.len());
    let _ = std::fs::remove_dir_all(&content);
    t.check(
        "D_WHAT_CANNOT_BE_CHECKED_STAYS_LISTED",
        told && listed == 1,
        format!("told={told} listed={listed}"),
    );
    t.clear(cx);
    // A record that cannot be read only leaves the list.
    leave(root, "d_40_1_3", 1, None, "", "x\n");
    t.scan(cx);
    let record = t.choose(cx, "x\n");
    std::fs::write(&record, "not a record").expect("record");
    t.scan(cx);
    t.now(cx, |s, w, cx| {
        s.ask_discard_recovery(&record, w, cx);
        s.discard_recovery_confirmed(w, cx);
    });
    let gone = t
        .until(cx, |s, _| s.phase7.pending_recovery.is_empty())
        .await;
    t.check(
        "D_AN_UNREADABLE_RECORD_STAYS_ON_DISK",
        gone && record.exists() && record.with_extension("bin").exists(),
        format!("off_the_list={gone} file={}", record.exists()),
    );
    t.clear(cx);
}

/// Records of a version before Phase 10-1 do not say which start wrote them.
async fn earlier_version(t: &mut Scenes, cx: &mut Acx) {
    let file = t.dir.join("old.txt");
    // A restored document is saved to a place the user chooses.
    let target = t.dir.join("old-saved.txt");
    std::fs::write(&file, "base\n").expect("file");
    for (generation, text) in [(1, "old one\n"), (2, "old two\n")] {
        // Through the store of this window: it numbered the records it found at its start, and
        // these stand for such records.
        t.now(cx, |s, _, _| {
            let store = s.phase7.recovery.clone().expect("store");
            leave_in(&store, "d_50_1_1", generation, Some(&file), "base\n", text);
        });
    }
    t.scan(cx);
    t.now(cx, |s, _, _| {
        for c in &s.phase7.pending_recovery {
            let raw = std::fs::read_to_string(&c.meta_path).expect("record");
            let old: String = raw
                .lines()
                .filter(|l| !l.starts_with("start_id=") && !l.starts_with("covers"))
                .map(|l| format!("{l}\n"))
                .collect();
            std::fs::write(&c.meta_path, old).expect("record");
        }
    });
    let found = t.scan(cx);
    t.choose(cx, "old one\n");
    let (restored, view) = t.now(cx, |s, w, cx| {
        let index = s.shown_recovery_index();
        s.restore_recovery_candidate(index, w, cx);
        let view = s.tabs[s.active].view;
        (text_of(s, cx, view), view)
    });
    let told = t.now(cx, |s, _, _| {
        s.notice.clone().unwrap_or_default().to_string()
    });
    t.now(cx, |s, w, cx| {
        s.begin_save(view, Some(target.clone()), w, cx)
    });
    let saved = t
        .until(cx, |_, _| {
            std::fs::read_to_string(&target).is_ok_and(|x| x == "old one\n")
        })
        .await;
    let notice = t.now(cx, |s, _, _| s.notice.clone());
    t.pause(cx, 500).await;
    let left = t.on_disk(cx);
    t.check(
        "E_THE_UNCHOSEN_ONE_OF_AN_EARLIER_VERSION_STAYS",
        found == 2
            && restored == "old one\n"
            && told.contains('\n')
            && saved
            && left.iter().any(|x| x == "old two\n"),
        format!(
            "found={found} restored={restored:?} saved={saved} left={left:?} notice={notice:?}"
        ),
    );
}
