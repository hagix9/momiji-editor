// SPDX-License-Identifier: Apache-2.0

//! Compile-time isolated native fixtures. There is no IPC or document-path input.

use std::fs;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui::{Context, EntityInputHandler, Window, px};
use momiji_core::{BytePos, Column, LineIndex, Rectangle, Selection};

use super::Shell;
use super::editor::{Editor, EditorAction};
use crate::settings::{Language, Theme};
use crate::{CommandArgs, CommandId};

const IME_TITLE: &str = "Momiji Phase 3 IME Fixture";
const FIXTURE_TITLE: &str = "Momiji Phase 3 GUI Fixture";
const IME_TEXT: &str = "前😀後";
const DISPLAY_TEXT: &str = "Momiji Editor\n\n日本語テキストの編集\n前😀後\n\n    全角ＡＢＣ  半角ABC\n    結合文字 e\u{301}  絵文字 👩‍💻\n    タブ\t次の列\n\n行番号、選択範囲、Undo／Redo を確認できます。\n";
const CAPTURE_BYTES: usize = 4096;

enum Kind {
    Ime,
    Display,
    Script,
    Performance,
    Phase7(String),
    A3Diff,
    A4R2CrashChild,
    A4R2RestartVerify,
    A4R3RecrashMid,
    A4R3RecrashFinalVerify,
    A5Folder,
    A6Compare,
    A6Soak,
    /// Short deterministic diagnostic variant of `A6Soak` (never used for acceptance).
    A6SoakProbe,
    A6EditPerf,
    A6R1Verify,
    A6R2Verify,
    A6R3Verify,
    BVerify,
    BR1Verify(String),
    P82Verify(String),
    P82R1Verify,
    P82R2Verify,
    P82R3Verify,
    P82R4Verify,
    P82R5Verify,
    P83Verify,
    P83R2Verify(String),
    P83R3Verify,
    P85Verify,
    P93Verify,
    P862BR1Verify(String),
    P872Verify,
    P881Verify,
    P882Verify,
    P882Perf(PathBuf),
    P883Verify,
    P883Perf(PathBuf),
    P884Verify,
    P884Perf(PathBuf),
    P885Verify,
    P95Panels,
    P886Verify,
    P887Verify,
    P887R1Verify,
    P887R2Verify,
    P891Verify,
    P891R1Verify,
    P892Verify,
    P8101Verify,
    P8101R1Verify(bool),
    P8102Verify(bool),
    P886Perf(PathBuf),
    P885Perf(PathBuf),
    BShow(String),
}

/// Phase 8-8-1 (IA-04): writes the report and ends the process with a status
/// that reflects it: 0 only when every check passed, 1 when any failed, 3 when
/// the report could not be written. A harness that never reaches this point
/// (a hang) is ended by its runner and counted as a timeout, never a pass.
pub(super) fn finish(
    weak: &gpui::WeakEntity<Shell>,
    cx: &mut gpui::AsyncWindowContext,
    state_path: &std::path::Path,
    report: &str,
    pass: bool,
) {
    if fs::write(state_path, report).is_err() {
        std::process::exit(3);
    }
    if pass {
        let _ = weak.update_in(cx, |_, _, cx| cx.quit());
    } else {
        std::process::exit(1);
    }
}

pub(super) struct Options {
    kind: Kind,
    state: Option<PathBuf>,
    started: Instant,
}

impl Options {
    pub(super) fn from_args() -> Option<Self> {
        let kind = match std::env::args().nth(1)?.as_str() {
            "--ime-fixture" => Kind::Ime,
            "--fixture" => Kind::Display,
            "--script" => Kind::Script,
            "--perf-fixture" => Kind::Performance,
            "--phase7-verify" => Kind::Phase7(std::env::args().nth(2)?),
            "--a3-verify" => Kind::A3Diff,
            "--a4-r2-crash-child" => Kind::A4R2CrashChild,
            "--a4-r2-restart-verify" => Kind::A4R2RestartVerify,
            "--a4-r3-recrash-mid" => Kind::A4R3RecrashMid,
            "--a4-r3-recrash-final-verify" => Kind::A4R3RecrashFinalVerify,
            "--a5-verify" => Kind::A5Folder,
            "--a6-verify" => Kind::A6Compare,
            "--a6-soak" => Kind::A6Soak,
            "--a6-soak-probe" => Kind::A6SoakProbe,
            "--a6-edit-perf" => Kind::A6EditPerf,
            "--a6-r1-verify" => Kind::A6R1Verify,
            "--a6-r2-verify" => Kind::A6R2Verify,
            "--a6-r3-verify" => Kind::A6R3Verify,
            "--b-verify" => Kind::BVerify,
            "--b-r1-verify" => {
                Kind::BR1Verify(std::env::args().nth(2).unwrap_or_else(|| "all".to_owned()))
            }
            "--p8-2-verify" => {
                Kind::P82Verify(std::env::args().nth(2).unwrap_or_else(|| "all".to_owned()))
            }
            "--p8-2-r1-verify" => Kind::P82R1Verify,
            "--p8-2-r2-verify" => Kind::P82R2Verify,
            "--p8-2-r3-verify" => Kind::P82R3Verify,
            "--p8-2-r4-verify" => Kind::P82R4Verify,
            "--p8-2-r5-verify" => Kind::P82R5Verify,
            "--p8-3-verify" => Kind::P83Verify,
            "--p8-3-r2-verify" => {
                Kind::P83R2Verify(std::env::args().nth(2).unwrap_or_else(|| "all".to_owned()))
            }
            "--p8-3-r3-verify" => Kind::P83R3Verify,
            "--p8-5-verify" => Kind::P85Verify,
            "--p9-3-verify" => Kind::P93Verify,
            "--p8-6-2b-r1-verify" => {
                Kind::P862BR1Verify(std::env::args().nth(2).unwrap_or_else(|| "all".to_owned()))
            }
            "--p8-7-2-verify" => Kind::P872Verify,
            "--p8-8-1-verify" => Kind::P881Verify,
            "--p8-8-2-verify" => Kind::P882Verify,
            "--p8-8-3-verify" => Kind::P883Verify,
            "--p8-8-4-verify" => Kind::P884Verify,
            "--p8-8-4-perf" => Kind::P884Perf(PathBuf::from(std::env::args().nth(2)?)),
            "--p8-8-5-verify" => Kind::P885Verify,
            "--p9-5-panels" => Kind::P95Panels,
            "--p8-8-6-verify" => Kind::P886Verify,
            "--p8-8-7-verify" => Kind::P887Verify,
            "--p8-8-7-r1-verify" => Kind::P887R1Verify,
            "--p8-8-7-r2-verify" => Kind::P887R2Verify,
            "--p8-9-1-verify" => Kind::P891Verify,
            "--p8-9-1-r1-verify" => Kind::P891R1Verify,
            "--p8-9-2-verify" => Kind::P892Verify,
            "--p8-10-1-verify" => Kind::P8101Verify,
            "--p8-10-1-r1-verify" => Kind::P8101R1Verify(false),
            "--p8-10-1-r1-memory" => Kind::P8101R1Verify(true),
            "--p8-10-2-verify" => Kind::P8102Verify(false),
            "--p8-10-2-memory" => Kind::P8102Verify(true),
            "--p8-8-6-perf" => Kind::P886Perf(PathBuf::from(std::env::args().nth(2)?)),
            "--p8-8-5-perf" => Kind::P885Perf(PathBuf::from(std::env::args().nth(2)?)),
            "--p8-8-3-perf" => Kind::P883Perf(PathBuf::from(std::env::args().nth(2)?)),
            "--p8-8-2-perf" => Kind::P882Perf(PathBuf::from(std::env::args().nth(2)?)),
            "--b-show" => Kind::BShow(std::env::args().nth(2)?),
            _ => return None,
        };
        let state = std::env::var_os("MOMIJI_IME_FIXTURE_STATE").and_then(|path| {
            let path: PathBuf = path.into();
            let parent = path.parent()?;
            let meta = fs::symlink_metadata(parent).ok()?;
            #[cfg(unix)]
            let private = parent.canonicalize().ok()? == parent
                && meta.permissions().mode() & 0o777 == 0o700
                && meta.uid() == fs::metadata(std::env::current_exe().ok()?).ok()?.uid();
            #[cfg(windows)]
            let private = !meta.file_type().is_symlink();
            (path.is_absolute()
                && path.file_name()? == "fixture.state"
                && meta.is_dir()
                && private
                && !path.exists()
                && fs::symlink_metadata(&path).is_err())
            .then_some(path)
        });
        if matches!(
            kind,
            Kind::Ime
                | Kind::Script
                | Kind::Performance
                | Kind::Phase7(_)
                | Kind::A3Diff
                | Kind::A4R2CrashChild
                | Kind::A4R2RestartVerify
                | Kind::A4R3RecrashMid
                | Kind::A4R3RecrashFinalVerify
                | Kind::A6Compare
                | Kind::A6Soak
                | Kind::A6SoakProbe
                | Kind::A6EditPerf
                | Kind::A6R1Verify
                | Kind::A6R2Verify
                | Kind::A6R3Verify
                | Kind::BVerify
                | Kind::BR1Verify(_)
                | Kind::P82Verify(_)
                | Kind::P82R1Verify
                | Kind::P82R2Verify
                | Kind::P82R3Verify
                | Kind::P82R4Verify
                | Kind::P82R5Verify
                | Kind::P83Verify
                | Kind::P83R2Verify(_)
                | Kind::P83R3Verify
                | Kind::P85Verify
                | Kind::P93Verify
                | Kind::P862BR1Verify(_)
                | Kind::P872Verify
                | Kind::P881Verify
                | Kind::P882Verify
                | Kind::P882Perf(_)
                | Kind::P883Verify
                | Kind::P883Perf(_)
                | Kind::P884Verify
                | Kind::P884Perf(_)
                | Kind::P885Verify
                | Kind::P95Panels
                | Kind::P886Verify
                | Kind::P887Verify
                | Kind::P887R1Verify
                | Kind::P887R2Verify
                | Kind::P891Verify
                | Kind::P891R1Verify
                | Kind::P892Verify
                | Kind::P8101Verify
                | Kind::P8101R1Verify(_)
                | Kind::P8102Verify(_)
                | Kind::P886Perf(_)
                | Kind::P885Perf(_)
                | Kind::A5Folder
        ) && state.is_none()
        {
            eprintln!("Use a new fixture.state in a private external temporary directory.");
            std::process::exit(2);
        }
        Some(Self {
            kind,
            state,
            started: Instant::now(),
        })
    }

    pub(super) fn title(&self) -> &'static str {
        if matches!(self.kind, Kind::Ime) {
            IME_TITLE
        } else {
            FIXTURE_TITLE
        }
    }
}

pub(super) struct Fixture {
    ime: bool,
    state: Option<PathBuf>,
    started: Instant,
    first: Option<Duration>,
    result: &'static str,
    details: String,
    last: String,
}

impl Fixture {
    pub(super) fn record(&mut self, editor: &Editor, window: &Window) {
        let Some(path) = &self.state else { return };
        let Ok(status) = editor.app.view_state(editor.view) else {
            return;
        };
        let Ok(ime) = editor.app.ime_state(editor.view) else {
            return;
        };
        let Ok(snapshot) = editor.app.snapshot(editor.view) else {
            return;
        };
        let ready =
            u8::from(self.ime && window.is_window_active() && editor.focus.is_focused(window));
        let first = self
            .first
            .get_or_insert_with(|| self.started.elapsed())
            .as_micros();
        let body = if snapshot.byte_len() <= CAPTURE_BYTES {
            snapshot
                .chunks()
                .collect::<String>()
                .escape_debug()
                .to_string()
        } else {
            String::new()
        };
        let visible = editor
            .app
            .visible_snapshot(editor.view)
            .ok()
            .and_then(|s| {
                (s.byte_len() <= CAPTURE_BYTES)
                    .then(|| s.chunks().collect::<String>().escape_debug().to_string())
            })
            .unwrap_or_default();
        let mark = ime.marked.map_or_else(
            || "-".to_owned(),
            |span| format!("{}..{}", span.start.0, span.end.0),
        );
        let fixture = if self.ime {
            "emoji-replace"
        } else {
            "synthetic-gui"
        };
        let state = format!(
            "version=1\npid={}\nready={ready}\nselection={}..{}\nfixture={fixture}\nmarked={mark}\nrevision={}\nundo={}\nredo={}\ndirty={}\nbytes={}\nfirst_layout_us={first}\nresult={}\n{}body={body}\nvisible={visible}\n",
            std::process::id(),
            ime.selected.start.0,
            ime.selected.end.0,
            status.revision.generation(),
            status.undo_depth,
            status.redo_depth,
            status.dirty,
            snapshot.byte_len(),
            self.result,
            self.details,
        );
        if state == self.last {
            return;
        }
        let temp = path.with_extension("next");
        let update = super::test_os::new_private_file()
            .open(&temp)
            .and_then(|mut file| {
                let result = file
                    .write_all(state.as_bytes())
                    .and_then(|_| fs::rename(&temp, path));
                if result.is_err() {
                    let _ = fs::remove_file(&temp);
                }
                result
            });
        if update.is_ok() {
            self.last = state;
        }
    }
}

pub(super) fn install(
    options: Options,
    shell: &mut Shell,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    // GUI-test fixtures need a rendered window so editor/comparison frames are
    // available. Activating the fixture window is test-only and does not change
    // the normal product path.
    window.activate_window();
    // Phase 8-9-2-R1 (P892-IA-03): keystrokes that reach this window's dispatch from the
    // operating system (the `script` harness types none itself: it calls the input methods
    // directly), counted from here on and written as `os_keystrokes=` by the `script` check, so a
    // failure caused by outside typing can be told from a product defect.
    cx.intercept_keystrokes(|_, _, _| {
        OS_KEYSTROKES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    })
    .detach();
    if let Kind::A3Diff = options.kind {
        if let Some(state_path) = options.state {
            super::a3_harness::run_a3_scenario(state_path, shell, window, cx);
        }
        return;
    }
    if let Kind::A4R2CrashChild = options.kind {
        if let Some(state_path) = options.state {
            super::a3_harness::run_a4_r2_crash_child(state_path, shell, window, cx);
        }
        return;
    }
    if let Kind::A4R2RestartVerify = options.kind {
        if let Some(state_path) = options.state {
            super::a3_harness::run_a4_r2_restart_verify(state_path, shell, window, cx);
        }
        return;
    }
    if let Kind::A4R3RecrashMid = options.kind {
        if let Some(state_path) = options.state {
            super::a3_harness::run_a4_r3_recrash_mid(state_path, shell, window, cx);
        }
        return;
    }
    if let Kind::A4R3RecrashFinalVerify = options.kind {
        if let Some(state_path) = options.state {
            super::a3_harness::run_a4_r3_recrash_final_verify(state_path, shell, window, cx);
        }
        return;
    }
    if let Kind::A6EditPerf = options.kind {
        if let Some(state_path) = options.state {
            super::a6_harness::run_edit_perf(state_path, window, cx);
        }
        return;
    }
    if let Kind::A6Soak = options.kind {
        if let Some(state_path) = options.state {
            super::a6_harness::run_soak(state_path, window, cx);
        }
        return;
    }
    if let Kind::A6SoakProbe = options.kind {
        if let Some(state_path) = options.state {
            super::a6_harness::run_soak_probe(state_path, window, cx);
        }
        return;
    }
    if let Kind::A6Compare = options.kind {
        if let Some(state_path) = options.state {
            super::a6_harness::run(state_path, window, cx);
        }
        return;
    }
    if let Kind::A6R1Verify = options.kind {
        if let Some(state_path) = options.state {
            super::a6_harness::run_r1(state_path, window, cx);
        }
        return;
    }
    if let Kind::A6R2Verify = options.kind {
        if let Some(state_path) = options.state {
            super::a6_r2_harness::run(state_path, window, cx);
        }
        return;
    }
    if let Kind::A6R3Verify = options.kind {
        if let Some(state_path) = options.state {
            super::a6_r3_harness::run(state_path, window, cx);
        }
        return;
    }
    if let Kind::BVerify = options.kind {
        if let Some(state_path) = options.state {
            super::b_harness::run(state_path, window, cx);
        }
        return;
    }
    if let Kind::BR1Verify(phase) = &options.kind {
        if let Some(state_path) = options.state {
            super::b_r1_harness::run(state_path, phase.clone(), window, cx);
        }
        return;
    }
    if let Kind::P82Verify(phase) = &options.kind {
        if let Some(state_path) = options.state {
            super::p8_2_harness::run(state_path, phase.clone(), window, cx);
        }
        return;
    }
    if let Kind::P82R1Verify = &options.kind {
        if let Some(state_path) = options.state {
            super::p8_2_r1_harness::run(state_path, "all".to_owned(), window, cx);
        }
        return;
    }
    if let Kind::P82R2Verify = &options.kind {
        if let Some(state_path) = options.state {
            super::p8_2_r2_harness::run(state_path, "all".to_owned(), window, cx);
        }
        return;
    }
    if let Kind::P82R3Verify = &options.kind {
        if let Some(state_path) = options.state {
            super::p8_2_r3_harness::run(state_path, "all".to_owned(), window, cx);
        }
        return;
    }
    if let Kind::P82R4Verify = &options.kind {
        if let Some(state_path) = options.state {
            super::p8_2_r4_harness::run(state_path, "all".to_owned(), window, cx);
        }
        return;
    }
    if let Kind::P82R5Verify = &options.kind {
        if let Some(state_path) = options.state {
            super::p8_2_r5_harness::run(state_path, "all".to_owned(), window, cx);
        }
        return;
    }
    if let Kind::P83Verify = &options.kind {
        if let Some(state_path) = options.state {
            super::p8_3_harness::run(state_path, "all".to_owned(), window, cx);
        }
        return;
    }
    if let Kind::P83R2Verify(phase) = &options.kind {
        if let Some(state_path) = options.state {
            super::p8_3_r2_harness::run(state_path, phase.clone(), window, cx);
        }
        return;
    }
    if let Kind::P83R3Verify = &options.kind {
        if let Some(state_path) = options.state {
            super::p8_3_r3_harness::run(state_path, window, cx);
        }
        return;
    }
    if let Kind::P85Verify = &options.kind {
        if let Some(state_path) = options.state {
            super::p8_5_harness::run(state_path, window, cx);
        }
        return;
    }
    if let Kind::P93Verify = &options.kind {
        if let Some(state_path) = options.state {
            super::p8_5_harness::run_credentials(state_path, window, cx);
        }
        return;
    }
    if let Kind::P862BR1Verify(phase) = &options.kind {
        if let Some(state_path) = options.state {
            super::p8_6_2b_r1_harness::run(phase.clone(), state_path, window, cx);
        }
        return;
    }
    if let Kind::P872Verify = &options.kind {
        if let Some(state_path) = options.state {
            super::p8_7_2_harness::run(state_path, window, cx);
        }
        return;
    }
    if let Kind::P881Verify = &options.kind {
        if let Some(state_path) = options.state {
            super::p8_8_1_harness::run(state_path, window, cx);
        }
        return;
    }
    if let Kind::P883Verify = &options.kind {
        if let Some(state_path) = options.state {
            super::p8_8_3_harness::run(state_path, window, cx);
        }
        return;
    }
    if let Kind::P884Verify = &options.kind {
        if let Some(state_path) = options.state {
            super::p8_8_4_harness::run(state_path, window, cx);
        }
        return;
    }
    if let Kind::P886Perf(fixtures) = &options.kind {
        if let Some(state_path) = options.state.clone() {
            super::p8_8_6_perf::run_perf(state_path, fixtures.clone(), window, cx);
        }
        return;
    }
    if let Kind::P886Verify = &options.kind {
        if let Some(state_path) = options.state {
            super::p8_8_6_harness::run(state_path, window, cx);
        }
        return;
    }
    if let Kind::P887Verify = &options.kind {
        if let Some(state_path) = options.state {
            super::p8_8_7_harness::run(state_path, window, cx);
        }
        return;
    }
    if let Kind::P887R1Verify = &options.kind {
        if let Some(state_path) = options.state {
            super::p8_8_7_r1_harness::run(state_path, window, cx);
        }
        return;
    }
    if let Kind::P887R2Verify = &options.kind {
        if let Some(state_path) = options.state {
            super::p8_8_7_r2_harness::run(state_path, window, cx);
        }
        return;
    }
    if let Kind::P891Verify = &options.kind {
        if let Some(state_path) = options.state {
            super::p8_9_1_harness::run(state_path, window, cx);
        }
        return;
    }
    if let Kind::P891R1Verify = &options.kind {
        if let Some(state_path) = options.state {
            super::p8_9_1_r1_harness::run(state_path, window, cx);
        }
        return;
    }
    if let Kind::P8102Verify(memory) = &options.kind {
        if let Some(state_path) = options.state {
            if *memory {
                super::p8_10_2_memory::run(state_path, window, cx);
            } else {
                super::p8_10_2_harness::run(state_path, window, cx);
            }
        }
        return;
    }
    if let Kind::P8101R1Verify(memory) = &options.kind {
        if let Some(state_path) = options.state {
            super::p8_10_1_r1_harness::run(state_path, *memory, window, cx);
        }
        return;
    }
    if let Kind::P8101Verify = &options.kind {
        if let Some(state_path) = options.state {
            super::p8_10_1_harness::run(state_path, window, cx);
        }
        return;
    }
    if let Kind::P892Verify = &options.kind {
        if let Some(state_path) = options.state {
            super::p8_9_2_harness::run(state_path, window, cx);
        }
        return;
    }
    if let Kind::P95Panels = &options.kind {
        #[cfg(target_os = "macos")]
        if let Some(state_path) = options.state {
            super::p9_5_panel_harness::run(state_path, window, cx);
        }
        return;
    }
    if let Kind::P885Verify = &options.kind {
        if let Some(state_path) = options.state {
            super::p8_8_5_harness::run(state_path, window, cx);
        }
        return;
    }
    if let Kind::P885Perf(fixtures) = &options.kind {
        if let Some(state_path) = options.state.clone() {
            super::p8_8_5_perf::run_perf(state_path, fixtures.clone(), window, cx);
        }
        return;
    }
    if let Kind::P884Perf(fixtures) = &options.kind {
        if let Some(state_path) = options.state.clone() {
            super::p8_8_4_perf::run_perf(state_path, fixtures.clone(), window, cx);
        }
        return;
    }
    if let Kind::P883Perf(fixtures) = &options.kind {
        if let Some(state_path) = options.state.clone() {
            super::p8_8_3_harness::run_perf(state_path, fixtures.clone(), window, cx);
        }
        return;
    }
    if let Kind::P882Verify = &options.kind {
        if let Some(state_path) = options.state {
            super::p8_8_2_harness::run(state_path, window, cx);
        }
        return;
    }
    if let Kind::P882Perf(fixtures) = &options.kind {
        if let Some(state_path) = options.state.clone() {
            super::p8_8_2_harness::run_perf(state_path, fixtures.clone(), window, cx);
        }
        return;
    }
    if let Kind::BShow(mode) = &options.kind {
        let text = "# 第一章 紅葉\n\n本文のサンプルです。長時間の編集でも読みやすい情報密度を維持します。\n\n## 1.1 章立て\n\n- 箇条書き\n- もう一つの項目\n\n> 引用のサンプル\n\n```rust\nfn main() { println!(\"momiji\"); }\n```\n";
        shell.add_document("デザイン確認".into(), text, window, cx);
        let requested = mode.clone();
        let mode = match mode.as_str() {
            "outline" => super::outline_panel::TabViewMode::Outline,
            "markdown-split" => super::outline_panel::TabViewMode::MarkdownSplit,
            _ => super::outline_panel::TabViewMode::Text,
        };
        shell.set_tab_view_mode(mode, window, cx);
        if requested == "about" {
            shell.open_about(cx);
        }
        return;
    }
    if let Kind::A5Folder = options.kind {
        if let Some(state_path) = options.state {
            super::a3_harness::run_a5_folder_scenario(state_path, shell, window, cx);
        }
        return;
    }
    if let Kind::Phase7(scenario) = options.kind {
        if let Some(state_path) = options.state {
            super::phase7_harness::run_phase7_scenario(scenario, state_path, shell, window, cx);
        }
        return;
    }
    let performance;
    let contents = match options.kind {
        Kind::Ime | Kind::Script => IME_TEXT,
        Kind::Display => DISPLAY_TEXT,
        Kind::A6R1Verify => IME_TEXT,
        Kind::A6R2Verify => IME_TEXT,
        Kind::A6R3Verify => IME_TEXT,
        Kind::BVerify => IME_TEXT,
        Kind::BR1Verify(_) => IME_TEXT,
        Kind::P82Verify(_) => IME_TEXT,
        Kind::P82R1Verify => IME_TEXT,
        Kind::P82R2Verify => IME_TEXT,
        Kind::P82R3Verify
        | Kind::P82R4Verify
        | Kind::P82R5Verify
        | Kind::P83Verify
        | Kind::P83R2Verify(_)
        | Kind::P83R3Verify
        | Kind::P85Verify
        | Kind::P93Verify
        | Kind::P862BR1Verify(_)
        | Kind::P872Verify
        | Kind::P881Verify
        | Kind::P882Verify
        | Kind::P882Perf(_)
        | Kind::P883Verify
        | Kind::P883Perf(_)
        | Kind::P884Verify
        | Kind::P884Perf(_)
        | Kind::P885Verify
        | Kind::P95Panels
        | Kind::P886Verify
        | Kind::P887Verify
        | Kind::P887R1Verify
        | Kind::P887R2Verify
        | Kind::P891Verify
        | Kind::P891R1Verify
        | Kind::P892Verify
        | Kind::P8101Verify
        | Kind::P8101R1Verify(_)
        | Kind::P8102Verify(_)
        | Kind::P886Perf(_)
        | Kind::P885Perf(_) => IME_TEXT,
        Kind::BShow(_) => IME_TEXT,
        Kind::Performance => {
            const SIZE: usize = 64 * 1024 * 1024;
            const ROW: &str = "日本語😀abc\tもう一行\r\n";
            let mut value = ROW.repeat(SIZE / ROW.len());
            value.extend(std::iter::repeat_n('x', SIZE - value.len()));
            performance = value;
            &performance
        }
        Kind::Phase7(_)
        | Kind::A3Diff
        | Kind::A4R2CrashChild
        | Kind::A4R2RestartVerify
        | Kind::A4R3RecrashMid
        | Kind::A4R3RecrashFinalVerify
        | Kind::A5Folder
        | Kind::A6Compare
        | Kind::A6Soak
        | Kind::A6SoakProbe
        | Kind::A6EditPerf => {
            unreachable!()
        }
    };
    shell.add_document("合成文書".into(), contents, window, cx);
    let _ = shell.editor.update(cx, |editor, cx| {
        editor.isolated = true;
        if matches!(options.kind, Kind::Ime | Kind::Script) {
            editor.app.dispatch(
                editor.view,
                CommandId::SetSelection,
                CommandArgs::Selections(vec![Selection {
                    anchor: BytePos(3),
                    head: BytePos(7),
                }]),
            )?;
        }
        cx.notify();
        Ok::<_, crate::AppError>(())
    });
    shell.remove_tab(0, window, cx);
    shell.isolated = true;
    shell.fixture = Some(Fixture {
        ime: matches!(options.kind, Kind::Ime),
        state: options.state,
        started: options.started,
        first: None,
        result: "ready",
        details: String::new(),
        last: String::new(),
    });
    if matches!(options.kind, Kind::Script | Kind::Performance) {
        let is_script = matches!(options.kind, Kind::Script);
        cx.spawn_in(window, async move |weak, cx| {
            for _ in 0..100 {
                cx.background_executor()
                    .timer(Duration::from_millis(50))
                    .await;
                let ready = weak
                    .update_in(cx, |shell, _, cx| {
                        shell.editor.read(cx).frame_bounds().is_some()
                    })
                    .unwrap_or(false);
                if ready {
                    break;
                }
            }
            let mut panel_paint_ok = true;
            let mut gpui_perf_extra = String::new();
            let mut gpui_perf_ok = true;
            if is_script {
                // B-R3-02 regression check: actually open Find/Replace and Folder Grep panels
                // and let real GPUI prepaint + paint frames run so any `debug_assert_paint`
                // violation in `PanelTextInput::render` panics and fails this test.
                let _ = weak.update_in(cx, |shell, window, cx| {
                    shell.toggle_find(window, cx);
                    shell.toggle_grep(window, cx);
                });
                let mut painted = false;
                for _ in 0..40 {
                    cx.background_executor()
                        .timer(Duration::from_millis(50))
                        .await;
                    painted = weak
                        .update_in(cx, |shell, _, cx| {
                            shell.panels.find_input.read(cx).has_painted_bounds()
                                && shell.panels.replace_input.read(cx).has_painted_bounds()
                                && shell.panels.grep_query_input.read(cx).has_painted_bounds()
                        })
                        .unwrap_or(false);
                    if painted {
                        break;
                    }
                }
                // Close and re-open Find panel across a second frame to test hide/show lifecycle.
                let _ = weak.update_in(cx, |shell, window, cx| {
                    shell.toggle_find(window, cx);
                    shell.toggle_grep(window, cx);
                });
                cx.background_executor()
                    .timer(Duration::from_millis(60))
                    .await;
                let _ = weak.update_in(cx, |shell, window, cx| {
                    shell.toggle_find(window, cx);
                });
                cx.background_executor()
                    .timer(Duration::from_millis(80))
                    .await;
                let reopened_ok = weak
                    .update_in(cx, |shell, window, cx| {
                        let ok = shell.panels.show_find
                            && shell.panels.find_input.read(cx).has_painted_bounds();
                        shell.close_find_panel(window, cx);
                        ok
                    })
                    .unwrap_or(false);
                panel_paint_ok = painted && reopened_ok;

                // Phase 5 real-frame outline verification on a dedicated temporary tab.
                let _ = weak.update_in(cx, |shell, window, cx| {
                    shell.add_document(
                        "OutlineTest.md".into(),
                        "# 第1章\n本文1\n## 節A\n本文A\n# 第2章\n本文2\n",
                        window,
                        cx,
                    );
                    shell.set_tab_view_mode(
                        super::outline_panel::TabViewMode::Outline,
                        window,
                        cx,
                    );
                });
                cx.background_executor()
                    .timer(Duration::from_millis(80))
                    .await;
                let rename_started = weak
                    .update_in(cx, |shell, window, cx| {
                        let parsed_ok = shell.outline.tree.nodes.len() == 3;
                        if let Some(first_id) = shell.outline.tree.nodes.first().map(|n| n.id) {
                            shell.start_outline_rename(first_id, window, cx);
                        }
                        parsed_ok
                    })
                    .unwrap_or(false);
                cx.background_executor()
                    .timer(Duration::from_millis(80))
                    .await;
                let phase5_ok = weak
                    .update_in(cx, |shell, window, cx| {
                        let rename_painted = shell
                            .outline
                            .rename_input
                            .read(cx)
                            .has_painted_bounds();
                        shell.outline.rename_input.update(cx, |inp, cx| {
                            inp.set_text("第1章改", cx);
                        });
                        shell.commit_outline_rename(window, cx);
                        let renamed_ok = shell
                            .outline
                            .tree
                            .nodes
                            .first()
                            .is_some_and(|n| n.title == "第1章改");
                        shell.outline_move_down(window, cx);
                        let moved_ok = shell
                            .outline
                            .tree
                            .nodes
                            .first()
                            .is_some_and(|n| n.title == "第2章");
                        // Single Undo restores move; second Undo restores rename.
                        shell.route(EditorAction::Undo, window, cx);
                        shell.route(EditorAction::Undo, window, cx);
                        let body_before_mode = shell
                            .editor
                            .read(cx)
                            .app
                            .snapshot(shell.editor.read(cx).view)
                            .ok()
                            .and_then(|s| s.text(BytePos(0)..BytePos(s.byte_len())).ok());
                        let dirty_before = shell
                            .editor
                            .read(cx)
                            .app
                            .view_state(shell.editor.read(cx).view)
                            .ok()
                            .map(|s| s.dirty);
                        shell.set_tab_view_mode(
                            super::outline_panel::TabViewMode::Text,
                            window,
                            cx,
                        );
                        let body_after_mode = shell
                            .editor
                            .read(cx)
                            .app
                            .snapshot(shell.editor.read(cx).view)
                            .ok()
                            .and_then(|s| s.text(BytePos(0)..BytePos(s.byte_len())).ok());
                        let dirty_after = shell
                            .editor
                            .read(cx)
                            .app
                            .view_state(shell.editor.read(cx).view)
                            .ok()
                            .map(|s| s.dirty);
                        let mode_switch_clean = body_before_mode == body_after_mode
                            && dirty_before == dirty_after
                            && body_after_mode.as_deref()
                                == Some("# 第1章\n本文1\n## 節A\n本文A\n# 第2章\n本文2\n");

                        // B-P5-R1-03 + Owner Nami2000 default behavior:
                        // Switching to Outline mode automatically shows ONLY the selected node's
                        // own body (no structural heading marker, no other nodes).
                        shell.set_tab_view_mode(
                            super::outline_panel::TabViewMode::Outline,
                            window,
                            cx,
                        );
                        let n0_id = shell.outline.tree.nodes.first().map(|n| n.id);
                        let n1_id = shell.outline.tree.nodes.get(1).map(|n| n.id);
                        let mut focus_ok = false;
                        if let (Some(id0), Some(id1)) = (n0_id, n1_id) {
                            // Default Outline mode: node 0 ("# 第1章\n本文1\n") -> ONLY line 1 ("本文1") rendered!
                            shell.select_outline_node(id0, true, window, cx);
                            let focus_r0 = shell.editor.read(cx).focus_range();
                            let bounds = shell
                                .editor
                                .read(cx)
                                .frame_bounds()
                                .unwrap_or_else(|| gpui::Bounds::new(
                                    gpui::point(px(0.), px(0.)),
                                    gpui::size(px(640.), px(420.)),
                                ));
                            let rows0 = shell
                                .editor
                                .update(cx, |ed, _| ed.layout_now(bounds, window));
                            let range0 = shell.editor.read(cx).rendered_line_range();

                            // Boundary check: Backspace at focus.start must NOT cross into heading;
                            // SelectAll must select only node 0's body ("本文1").
                            shell.editor.update(cx, |ed, cx| {
                                ed.action(EditorAction::Backspace, window, cx);
                                ed.action(EditorAction::SelectAll, window, cx);
                            });
                            let sel_after_all = shell
                                .editor
                                .read(cx)
                                .app
                                .view_state(shell.editor.read(cx).view)
                                .ok()
                                .and_then(|st| st.selections.first().map(|s| s.range()));

                            // Switch to node 1 ("## 節A\n本文A\n") -> ONLY line 3 ("本文A") rendered!
                            shell.select_outline_node(id1, true, window, cx);
                            let rows1 = shell
                                .editor
                                .update(cx, |ed, _| ed.layout_now(bounds, window));
                            let range1 = shell.editor.read(cx).rendered_line_range();

                            // Search scope fail-closed in node-body mode: must equal node 1's body range.
                            let scope_in_focus = shell.resolve_active_scope(cx).ok().flatten();
                            let focus_r1 = shell.editor.read(cx).focus_range();

                            // Return to Text mode -> full 6 lines rendered again (headings preserved!).
                            shell.set_tab_view_mode(
                                super::outline_panel::TabViewMode::Text,
                                window,
                                cx,
                            );
                            shell.editor.update(cx, |ed, _| {
                                let _ = ed.app.set_viewport(ed.view, BytePos(0));
                            });
                            let rows_full = shell
                                .editor
                                .update(cx, |ed, _| ed.layout_now(bounds, window));
                            let range_full = shell.editor.read(cx).rendered_line_range();

                            // Nami2000-style: node 0 renders line 0 (title, `# ` hidden) + line 1 (body),
                            // node 1 renders line 2 (title, `## ` hidden) + line 3 (body),
                            // Backspace at focus.start never deletes `# `, SelectAll/Search stay strictly
                            // isolated to the selected node, and Text mode restores all 6 lines.
                            focus_ok = rows0 == 2
                                && range0 == Some((LineIndex(0), LineIndex(1)))
                                && focus_r0.as_ref().is_some_and(|r| r.start.0 == 2)
                                && sel_after_all == focus_r0
                                && rows1 == 2
                                && range1 == Some((LineIndex(2), LineIndex(3)))
                                && scope_in_focus == focus_r1
                                && rows_full >= 6
                                && range_full.is_some_and(|(s, e)| s == LineIndex(0) && e.0 >= 5);
                        }

                        let tab_idx = shell.active;
                        shell.remove_tab(tab_idx, window, cx);
                        rename_started
                            && rename_painted
                            && renamed_ok
                            && moved_ok
                            && mode_switch_clean
                            && focus_ok
                    })
                    .unwrap_or(false);
                // B-R1-02: Real GPUI background watcher auto-detects external file creation without
                // manual refresh while leaving open tabs' unsaved edits intact.
                let watch_dir = std::env::temp_dir().join(format!(
                    "momiji-p5r2-guiwatch-{}",
                    std::process::id()
                ));
                let _ = std::fs::remove_dir_all(&watch_dir);
                let _ = std::fs::create_dir_all(&watch_dir);
                let _ = std::fs::write(watch_dir.join("initial.txt"), "init");
                let watch_dir_clone = watch_dir.clone();
                let _ = weak.update_in(cx, |shell, window, cx| {
                    shell.file_tree_set_root(watch_dir_clone, window, cx);
                });
                cx.background_executor()
                    .timer(Duration::from_millis(350))
                    .await;
                let _ = std::fs::write(watch_dir.join("external_auto.txt"), "auto");
                let mut auto_detected = false;
                for _ in 0..16 {
                    cx.background_executor()
                        .timer(Duration::from_millis(120))
                        .await;
                    auto_detected = weak
                        .update_in(cx, |shell, _, _| {
                            shell
                                .file_tree
                                .model
                                .visible_rows()
                                .iter()
                                .any(|r| r.name == "external_auto.txt")
                        })
                        .unwrap_or(false);
                    if auto_detected {
                        break;
                    }
                }
                let _ = weak.update_in(cx, |shell, _, cx| {
                    shell.stop_file_tree_watcher();
                    shell.file_tree.visible = false;
                    shell.file_tree.model.set_root(None);
                    cx.notify();
                });
                let _ = std::fs::remove_dir_all(&watch_dir);

                // Allow the restored tab 0 to repaint its frame metrics before `run_script`.
                cx.background_executor()
                    .timer(Duration::from_millis(80))
                    .await;
                panel_paint_ok = panel_paint_ok && phase5_ok && auto_detected;
            } else {
                // Phase 4-ACCEPTANCE (6.1): Verify real GPUI main-thread event loop responsiveness
                // while 64 MiB search and bulk-replace preparation run on GPUI's background executor.
                let snap_opt = weak
                    .update_in(cx, |shell, _, cx| {
                        let ed = shell.editor.read(cx);
                        ed.app.snapshot(ed.view).ok()
                    })
                    .ok()
                    .flatten();
                if let Some(snap_64m) = snap_opt {
                    let bg_done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                    let bg_done_w = std::sync::Arc::clone(&bg_done);
                    let bg_task = cx.background_executor().spawn(async move {
                        // 1. Full 64 MiB scan on GPUI background executor.
                        let search_start = Instant::now();
                        let q_full = momiji_core::SearchQuery::compile(
                            "NO_MATCH_64MIB_FULL_SCAN_SENTINEL",
                            momiji_core::SearchOptions::default(),
                        )
                        .expect("compile 64 MiB full-scan query");
                        let scan = q_full
                            .find_all_with_control(
                                &snap_64m,
                                None,
                                momiji_core::search::DEFAULT_DISPLAY_MAX_MATCHES,
                                None,
                            )
                            .expect("64 MiB find_all");
                        let search_ms = search_start.elapsed().as_secs_f64() * 1000.0;

                        // 2. Prepare a 20,000-match replace transaction on the 64 MiB snapshot.
                        let prep_start = Instant::now();
                        let q_rep = momiji_core::SearchQuery::compile(
                            "もう一行",
                            momiji_core::SearchOptions::default(),
                        )
                        .expect("compile 64 MiB replace query");
                        let scope_end = snap_64m
                            .line_range(LineIndex(20_000), false)
                            .map(|r| r.start)
                            .unwrap_or(BytePos(snap_64m.byte_len()));
                        let (tx, count) = q_rep
                            .replace_all_with_control(
                                &snap_64m,
                                Some(BytePos(0)..scope_end),
                                "置換後行",
                                momiji_core::search::DEFAULT_REPLACE_MAX_EDITS,
                                None,
                            )
                            .expect("64 MiB replace prepare");
                        let prep_ms = prep_start.elapsed().as_secs_f64() * 1000.0;
                        bg_done_w.store(true, std::sync::atomic::Ordering::Release);
                        (
                            search_ms,
                            scan.matches.len(),
                            prep_ms,
                            tx.edits.len(),
                            count,
                        )
                    });

                    // Pump real GPUI main-thread timer + window update events while background task runs.
                    let mut gpui_events = 0usize;
                    let mut max_event_gap_ms = 0.0f64;
                    let mut last_tick = Instant::now();
                    while !bg_done.load(std::sync::atomic::Ordering::Acquire) {
                        cx.background_executor()
                            .timer(Duration::from_millis(10))
                            .await;
                        let gap_ms = last_tick.elapsed().as_secs_f64() * 1000.0;
                        if gap_ms > max_event_gap_ms {
                            max_event_gap_ms = gap_ms;
                        }
                        last_tick = Instant::now();
                        let updated = weak
                            .update_in(cx, |shell, _window, cx| {
                                gpui_events += 1;
                                // Exercise real GPUI entity notification on the main window thread.
                                shell.editor.update(cx, |_, cx| cx.notify());
                            })
                            .is_ok();
                        if !updated {
                            break;
                        }
                    }
                    let (search_ms, scan_hits, prep_ms, tx_edits, count) = bg_task.await;
                    gpui_perf_ok = scan_hits == 0
                        && tx_edits == count
                        && count == 20_000
                        && gpui_events > 0;
                    gpui_perf_extra = format!(
                        "perf_64m_gpui_bg_search_ms={search_ms:.3}\nperf_64m_gpui_bg_search_hits={scan_hits}\nperf_64m_gpui_bg_replace_prepare_ms={prep_ms:.3}\nperf_64m_gpui_bg_replace_edits={count}\nperf_64m_gpui_main_events_during_bg={gpui_events}\nperf_64m_gpui_max_event_gap_ms={max_event_gap_ms:.3}\nperf_64m_gpui_responsive_ok={gpui_perf_ok}\n"
                    );
                } else {
                    gpui_perf_ok = false;
                }
            }
            let _ = weak.update_in(cx, |shell, window, cx| {
                let (mut passed, mut details) = if is_script {
                    run_script(shell, window, cx)
                } else {
                    run_performance(shell, window, cx)
                };
                if is_script {
                    passed = passed && panel_paint_ok;
                    details.push_str(&format!("check_panel_real_paint={panel_paint_ok}\n"));
                } else {
                    passed = passed && gpui_perf_ok;
                    details.push_str(&gpui_perf_extra);
                }
                if let Some(fixture) = &mut shell.fixture {
                    fixture.details = details;
                    fixture.result = if passed { "PASS" } else { "FAIL" };
                    fixture.record(shell.editor.read(cx), window);
                }
                cx.notify();
            });
        })
        .detach();
    }
}

/// Phase 8-9-2-R1 (P892-IA-03): see `install`.
static OS_KEYSTROKES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn read_body(editor: &Editor) -> Option<String> {
    editor
        .app
        .snapshot(editor.view)
        .ok()
        .map(|s| s.chunks().collect::<String>())
}

fn run_script(shell: &mut Shell, window: &mut Window, cx: &mut Context<Shell>) -> (bool, String) {
    // 1. Verify real font shaping / glyph rendering (catches missing font-kit regression).
    let (rows, glyphs, max_width, bounds) = shell.editor.read_with(cx, |editor, _| {
        let (r, g, w) = editor.frame_metrics();
        (r, g, w, editor.frame_bounds())
    });
    let font_ok = rows > 0 && glyphs > 0 && max_width > 0.0 && bounds.is_some();

    // 2. Verify synthetic IME handler flow on "前😀後" (UTF-16 1..3 selected).
    // Phase 8-9-2-R1 (P892-IA-03): what the check starts from is recorded with its result.
    let keys_before_ime = OS_KEYSTROKES.load(std::sync::atomic::Ordering::SeqCst);
    let (ime_start_body, ime_start_marked) = shell.editor.update(cx, |editor, cx| {
        (
            read_body(editor).unwrap_or_default(),
            editor.marked_text_range(window, cx).is_some(),
        )
    });
    let ime_ok = shell.editor.update(cx, |editor, cx| {
        let initial = read_body(editor).as_deref() == Some(IME_TEXT);
        editor.replace_and_mark_text_in_range(None, "とうきょう", Some(5..5), window, cx);
        let marked = editor.marked_text_range(window, cx) == Some(1..6);
        let selected_end = editor
            .selected_text_range(true, window, cx)
            .is_some_and(|s| s.range == (6..6));
        let candidate_rect = bounds.and_then(|b| editor.bounds_for_range(1..6, b, window, cx));
        let rect_ok =
            candidate_rect.is_some_and(|r| r.size.width > px(0.) && r.size.height > px(0.));
        // Cursor move left during composition (offset 2 within "とうきょう" -> document UTF-16 3..3)
        editor.replace_and_mark_text_in_range(Some(1..6), "とうきょう", Some(2..2), window, cx);
        let moved_left = editor
            .selected_text_range(true, window, cx)
            .is_some_and(|s| s.range == (3..3));
        // Empty marked text update (OS IME Escape) restores pre-composition visible text & selection
        editor.replace_and_mark_text_in_range(None, "", Some(0..0), window, cx);
        let empty_mark_cancelled = editor.marked_text_range(window, cx).is_none()
            && editor
                .selected_text_range(true, window, cx)
                .is_some_and(|s| s.range == (1..3))
            && read_body(editor).as_deref() == Some(IME_TEXT)
            && editor
                .app
                .visible_snapshot(editor.view)
                .ok()
                .map(|s| s.chunks().collect::<String>())
                .as_deref()
                == Some(IME_TEXT);
        // Cancel restores pre-composition state
        editor.replace_and_mark_text_in_range(None, "とうきょう", Some(5..5), window, cx);
        let cancelled = empty_mark_cancelled
            && editor.app.ime_cancel(editor.view).is_ok()
            && editor.marked_text_range(window, cx).is_none()
            && read_body(editor).as_deref() == Some(IME_TEXT);
        // Re-enter composition and commit "東京"
        editor.replace_and_mark_text_in_range(None, "とうきょう", Some(5..5), window, cx);
        editor.replace_text_in_range(Some(1..6), "東京", window, cx);
        let committed = editor.marked_text_range(window, cx).is_none()
            && read_body(editor).as_deref() == Some("前東京後");
        editor.action(EditorAction::Undo, window, cx);
        let undone = read_body(editor).as_deref() == Some(IME_TEXT);
        editor.action(EditorAction::Redo, window, cx);
        let redone = read_body(editor).as_deref() == Some("前東京後");
        initial
            && marked
            && selected_end
            && rect_ok
            && moved_left
            && cancelled
            && committed
            && undone
            && redone
    });

    // 3. Verify shell controls: tabs, switching, CRLF newline preservation, multi-selection,
    //    rectangle edit, combining/ZWJ clusters, theme, language, wrap, split, font size.
    shell.add_document("二番目".into(), "ab\r\ncd\r\nef", window, cx);
    let tab_count_two = shell.tabs.len() == 2 && shell.active == 1;
    let edit_features_ok = shell.editor.update(cx, |editor, cx| {
        // CRLF preservation on Enter
        let _ = editor.app.dispatch(
            editor.view,
            CommandId::SetSelection,
            CommandArgs::Selections(vec![Selection::caret(BytePos(2))]),
        );
        editor.action(EditorAction::Newline, window, cx);
        let crlf_ok = read_body(editor).as_deref() == Some("ab\r\n\r\ncd\r\nef");
        editor.action(EditorAction::Undo, window, cx);

        // Multi-selection insert
        let _ = editor.app.dispatch(
            editor.view,
            CommandId::SetSelection,
            CommandArgs::Selections(vec![
                Selection::caret(BytePos(0)),
                Selection::caret(BytePos(4)),
            ]),
        );
        editor.replace_text_in_range(None, "!", window, cx);
        let multi_ok = read_body(editor).as_deref() == Some("!ab\r\n!cd\r\nef");
        editor.action(EditorAction::Undo, window, cx);

        // Rectangle selection replace across rows 0..2, columns 0..1
        editor.set_rectangle_for_test(Some(Rectangle {
            rows: LineIndex(0)..LineIndex(2),
            columns: Column(0)..Column(1),
        }));
        editor.replace_text_in_range(None, "X", window, cx);
        let rect_edit_ok = read_body(editor).as_deref() == Some("Xb\r\nXd\r\nef");
        editor.action(EditorAction::Undo, window, cx);

        // Combining char + ZWJ emoji + tab + SelectLine + SelectAll
        editor.action(EditorAction::SelectAll, window, cx);
        editor.replace_text_in_range(None, "e\u{301}\t👩\u{200d}💻\n次行", window, cx);
        editor.action(EditorAction::SelectLine, window, cx);
        let line_sel_ok = editor.app.view_state(editor.view).is_ok_and(|s| {
            s.selections
                .first()
                .is_some_and(|sel| !sel.range().is_empty())
        });
        crlf_ok && multi_ok && rect_edit_ok && line_sel_ok
    });

    // 4. Verify Phase 4 commands & UI panels: line duplicate, transform, search/replace,
    //    bookmark, file type syntax highlighting, whitespace visibility, settings panel.
    let phase4_ok = {
        shell.add_document("phase4.py".into(), "def f(x):\n    return x\n", window, cx);
        let p4_edit_ok = shell.editor.update(cx, |editor, cx| {
            let _ = editor.dispatch_command(CommandId::GotoLine, CommandArgs::Line(1), cx);
            let _ = editor.dispatch_command(CommandId::ToggleBookmark, CommandArgs::None, cx);
            let bm_ok = editor.app.bookmarks(editor.view).ok() == Some(vec![LineIndex(0)]);
            let _ = editor.dispatch_command(CommandId::DuplicateLines, CommandArgs::None, cx);
            let dup_ok =
                read_body(editor).as_deref() == Some("def f(x):\ndef f(x):\n    return x\n");
            let _ = editor.dispatch_command(CommandId::Undo, CommandArgs::None, cx);
            let _ = editor.dispatch_command(
                CommandId::ReplaceAll,
                CommandArgs::Replace {
                    pattern: "return".into(),
                    replacement: "yield".into(),
                    options: momiji_core::SearchOptions::default(),
                },
                cx,
            );
            let rep_ok = read_body(editor).as_deref() == Some("def f(x):\n    yield x\n");
            let _ = editor.dispatch_command(CommandId::Undo, CommandArgs::None, cx);
            let _ = editor.dispatch_command(CommandId::CycleFileType, CommandArgs::None, cx);
            let ft_ok = editor.app.file_type(editor.view).ok() == Some(momiji_core::FileType::Rust);
            bm_ok && dup_ok && rep_ok && ft_ok
        });
        shell.toggle_find(window, cx);
        let find_open = shell.panels.show_find;
        // NV-01 synthetic IME check on PanelTextInput without mutating main editor body.
        let body_before_panel_ime = read_body(shell.editor.read(cx));
        let panel_ime_ok = shell.panels.find_input.update(cx, |inp, cx| {
            use gpui::EntityInputHandler;
            inp.set_text("", cx);
            inp.replace_and_mark_text_in_range(None, "にほんご", Some(0..4), window, cx);
            let marked_ok = inp.composing() && inp.visible_text() == "にほんご";
            inp.replace_text_in_range(None, "日本語", window, cx);
            let commit_ok = !inp.composing() && inp.text() == "日本語";
            marked_ok && commit_ok
        });
        let body_unchanged_ok = read_body(shell.editor.read(cx)) == body_before_panel_ime;
        // NV-02 locked selection scope check.
        shell.panels.search_options.in_selection = true;
        shell.editor.update(cx, |ed, cx| {
            let _ = ed.dispatch_command(
                CommandId::SetSelection,
                CommandArgs::Selections(vec![momiji_core::Selection {
                    anchor: BytePos(0),
                    head: BytePos(9),
                }]),
                cx,
            );
        });
        shell.capture_selection_scope(cx);
        let locked_before = shell.panels.locked_selection_scope.clone();
        shell
            .panels
            .find_input
            .update(cx, |inp, cx| inp.set_text("def", cx));
        shell.do_find(true, window, cx);
        let scope_preserved_ok =
            locked_before.is_some() && shell.panels.locked_selection_scope == locked_before;
        // B-R1-04 fail-closed check: clearing locked scope while in_selection=true MUST fail closed.
        shell.panels.locked_selection_scope = None;
        let fail_closed_ok = shell.resolve_active_scope(cx).is_err();
        shell.panels.search_options.in_selection = false;
        // B-R2-01 GUI event path check: search criteria / replace text change invalidates in-flight ReplaceAll.
        let r2_01_ok = {
            let (v, d, rev) = {
                let ed = shell.editor.read(cx);
                let st = ed.app.view_state(ed.view).unwrap();
                (ed.view, st.document, st.revision)
            };
            let cond = shell.current_search_condition(cx);
            let _t = shell.panels.replace_coord.begin(v, d, rev, cond);
            let was_running = shell.panels.replace_coord.is_running();
            shell.on_search_criteria_changed(window, cx);
            let inv_after_search = !shell.panels.replace_coord.is_running();
            let cond2 = shell.current_search_condition(cx);
            let _t2 = shell.panels.replace_coord.begin(v, d, rev, cond2);
            shell.on_replace_text_changed(cx);
            let inv_after_replace = !shell.panels.replace_coord.is_running();
            was_running && inv_after_search && inv_after_replace
        };
        // B-R2-02 GUI completion with local dictionary & stale caret guard.
        let r2_02_ok = {
            shell.panels.user_dict = crate::extras::LocalDictionary::from_words(vec![
                "return_from_dict".into(),
                "日本語補完語".into(),
            ]);
            shell.editor.update(cx, |ed, cx| {
                let _ = ed.dispatch_command(
                    CommandId::SetSelection,
                    CommandArgs::Selections(vec![momiji_core::Selection::caret(BytePos(17))]),
                    cx,
                );
            });
            shell.trigger_completion(cx);
            let has_dict_cand = shell
                .panels
                .completion
                .as_ref()
                .is_some_and(|p| p.candidates.iter().any(|c| c == "return_from_dict"));
            shell.panels.completion = None;
            has_dict_cand
        };
        // Phase 4-EXT Simple Grep extraction check (sync API on current view; source unchanged).
        let simple_grep_ok = {
            let ed = shell.editor.read(cx);
            let matched = ed.app.extract_lines_for_view(
                ed.view,
                "return",
                momiji_core::SearchOptions::default(),
                momiji_core::ExtractMode::MatchingLines,
                None,
            );
            let unmatched = ed.app.extract_lines_for_view(
                ed.view,
                "return",
                momiji_core::SearchOptions::default(),
                momiji_core::ExtractMode::NonMatchingLines,
                None,
            );
            matched
                .is_ok_and(|r| r.total_matched_lines == 1 && r.to_output_text() == "    return x\n")
                && unmatched.is_ok_and(|r| {
                    r.total_matched_lines == 2 && r.to_output_text() == "def f(x):\n"
                })
        };
        shell.toggle_find(window, cx);
        shell.panels.show_settings = true;
        shell.panels.text_display.show_whitespace = true;
        shell.apply_style(window, cx);
        let panel_ok = find_open
            && panel_ime_ok
            && body_unchanged_ok
            && scope_preserved_ok
            && fail_closed_ok
            && r2_01_ok
            && r2_02_ok
            && simple_grep_ok
            && shell.panels.show_settings
            && shell.panels.text_display.show_whitespace;
        shell.panels.show_settings = false;
        shell.panels.text_display.show_whitespace = false;
        shell.apply_style(window, cx);
        shell.remove_tab(2, window, cx);
        p4_edit_ok && panel_ok
    };

    // B-FINAL-01: Independent Outline display settings (never force-hidden by !is_outline)
    let bfinal01_ok = {
        let orig_text = shell.panels.text_display;
        let orig_outline = shell.panels.outline_display;
        shell.set_tab_view_mode(super::outline_panel::TabViewMode::Outline, window, cx);
        shell.panels.outline_display.show_ruler = false;
        shell.panels.outline_display.show_newlines = false;
        shell.apply_style(window, cx);
        let default_off_ok = shell
            .editor
            .read_with(cx, |ed, _| !ed.style.show_ruler && !ed.style.show_newlines);
        shell.panels.outline_display.show_ruler = true;
        shell.panels.outline_display.show_newlines = true;
        shell.panels.outline_display.show_eof = true;
        shell.outline.focus_selected_node = true;
        shell.apply_style(window, cx);
        let explicit_on_ok = shell.editor.read_with(cx, |ed, _| {
            ed.style.show_ruler && ed.style.show_newlines && !ed.style.show_eof
        });
        shell.set_tab_view_mode(super::outline_panel::TabViewMode::Text, window, cx);
        let text_independent_ok = shell.panels.text_display == orig_text;
        shell.panels.text_display = orig_text;
        shell.panels.outline_display = orig_outline;
        shell.apply_style(window, cx);
        default_off_ok && explicit_on_ok && text_independent_ok
    };

    // B-FINAL-03: Synthetic pinch via pinch::inject_synthetic_magnification -> production Shell
    // path + multi-step accumulation & ordering during main editor & find-panel IME composition.
    let bfinal03_ok = {
        shell.reset_font_size(window, cx);
        let start_size = shell.font_size;
        super::pinch::inject_synthetic_magnification(0.25);
        shell.drain_pending_magnification(window, cx);
        let zoomed_in = shell.font_size > start_size + 2.0;

        super::pinch::inject_synthetic_magnification(-0.25);
        shell.drain_pending_magnification(window, cx);
        let zoomed_back = (shell.font_size - start_size).abs() < 0.2;

        // Clamp upper & lower bounds
        super::pinch::inject_synthetic_magnification(10.0);
        shell.drain_pending_magnification(window, cx);
        let clamped_max = (shell.font_size - 36.0).abs() < 0.05;
        super::pinch::inject_synthetic_magnification(-10.0);
        shell.drain_pending_magnification(window, cx);
        let clamped_min = (shell.font_size - 10.0).abs() < 0.05;

        shell.reset_font_size(window, cx);
        let reset_ok = (shell.font_size - 15.0).abs() < 0.05;

        // IME composition in main editor: accumulate two pinch-outs without mutating live font_size
        shell.editor.update(cx, |ed, cx| {
            ed.replace_and_mark_text_in_range(None, "かな", None, window, cx);
        });
        super::pinch::inject_synthetic_magnification(0.2);
        shell.drain_pending_magnification(window, cx);
        super::pinch::inject_synthetic_magnification(0.2);
        shell.drain_pending_magnification(window, cx);
        let deferred_during_ime = (shell.font_size - 15.0).abs() < 0.05
            && shell.pending_font_size.is_some_and(|p| p > 20.0);
        shell.editor.update(cx, |ed, cx| {
            ed.unmark_text(window, cx);
        });
        shell.flush_pending_font_size(window, cx);
        let applied_after_ime = shell.font_size > 20.0 && shell.pending_font_size.is_none();

        // IME composition in Find panel input: zoom in then reset order preserved
        shell.reset_font_size(window, cx);
        shell.panels.find_input.update(cx, |inp, cx| {
            inp.replace_and_mark_text_in_range(None, "けんさく", None, window, cx);
        });
        shell.adjust_font_size(4.0, false, window, cx);
        shell.reset_font_size(window, cx);
        let panel_ime_deferred = (shell.font_size - 15.0).abs() < 0.05
            && shell
                .pending_font_size
                .is_some_and(|p| (p - 15.0).abs() < 0.05);
        shell.panels.find_input.update(cx, |inp, cx| {
            inp.unmark_text(window, cx);
        });
        shell.flush_pending_font_size(window, cx);
        let panel_ime_applied = (shell.font_size - 15.0).abs() < 0.05;

        shell.reset_font_size(window, cx);
        zoomed_in
            && zoomed_back
            && clamped_max
            && clamped_min
            && reset_ok
            && deferred_during_ime
            && applied_after_ime
            && panel_ime_deferred
            && panel_ime_applied
    };

    // B-FINAL-04 + Nami2000-style title+body editing:
    // 1. Plain text -> Outline mode keeps revision/dirty unchanged, creates implicit root item
    //    with line 0 as title and full text on the right.
    // 2. Right-side line-0 title edit (ASCII + Japanese IME + Enter -> body + Backspace +
    //    Undo/Redo) updates left tree automatically while hiding `# ` and keeping neighbor intact.
    // 3. Cross-tab outline_resolve_and_jump_link & broken link verification.
    let (bfinal04_ok, bfinal04_detail) = {
        let base_tabs = shell.tabs.len();
        // (1) Plain text -> Outline mode without modifying document/revision/dirty
        shell.add_document(
            "plain-nami.txt".into(),
            "最初の表題\n2行目の本文\n",
            window,
            cx,
        );
        let (rev_before, dirty_before) = shell.editor.read_with(cx, |ed, _| {
            let rev = ed.app.snapshot(ed.view).ok().map(|s| s.revision());
            let dirty = ed.app.view_state(ed.view).is_ok_and(|s| s.dirty);
            (rev, dirty)
        });
        shell.set_tab_view_mode(super::outline_panel::TabViewMode::Outline, window, cx);
        let (rev_after, dirty_after) = shell.editor.read_with(cx, |ed, _| {
            let rev = ed.app.snapshot(ed.view).ok().map(|s| s.revision());
            let dirty = ed.app.view_state(ed.view).is_ok_and(|s| s.dirty);
            (rev, dirty)
        });
        let plain_implicit_ok = rev_before == rev_after
            && dirty_before == dirty_after
            && shell.outline.tree.nodes.len() == 1
            && shell.outline.tree.nodes[0].title == "最初の表題"
            && shell.outline.selected_id == Some(shell.outline.tree.nodes[0].id);

        // (2) Structured outline: select node 1, verify `# ` hidden (focus_range starts at title),
        //     edit title + IME + Enter + body + Backspace + Undo/Redo, verify neighbor intact
        shell.add_document(
            "outline-empty.md".into(),
            "# 章1\n\n# 章2\n本文2\n",
            window,
            cx,
        );
        let tab_a = shell.active;
        shell.tabs[tab_a].outline.parse_mode =
            momiji_core::outline::OutlineParseMode::MarkdownHeadings;
        shell.set_tab_view_mode(super::outline_panel::TabViewMode::Outline, window, cx);
        shell.outline.focus_selected_node = true;
        let snap = shell
            .editor
            .read_with(cx, |ed, _| ed.app.snapshot(ed.view).ok());
        let empty_node_edit_ok = if let Some(snap) = snap {
            let tree = momiji_core::outline::parse_outline_with_control(
                &snap,
                momiji_core::FileType::Markdown,
                momiji_core::outline::OutlineParseMode::MarkdownHeadings,
                None,
            );
            let first_id = tree
                .roots
                .first()
                .and_then(|&idx| tree.nodes.get(idx))
                .map(|n| n.id);
            shell.outline.tree = tree;
            if let Some(id) = first_id {
                shell.select_outline_node(id, true, window, cx);
                // Marker `# ` (bytes 0..2) must be hidden; focus_range starts at byte 2 (title)
                let marker_hidden = shell
                    .editor
                    .read_with(cx, |ed, _| ed.focus_range().is_some_and(|r| r.start.0 == 2));
                // Edit line 0 title via real Editor + Japanese IME + Enter -> body
                shell.editor.update(cx, |ed, cx| {
                    ed.replace_text_in_range(None, "新", window, cx);
                    ed.replace_and_mark_text_in_range(None, "にほんご", None, window, cx);
                    ed.replace_text_in_range(None, "日本語", window, cx);
                    ed.replace_text_in_range(None, "\n本文追記", window, cx);
                });
                shell.route(EditorAction::Backspace, window, cx);
                let after_edit = shell.editor.read_with(cx, |ed, _| read_body(ed));
                let neighbor_intact = after_edit.as_deref().is_some_and(|t| {
                    t.starts_with("# 新日本語")
                        && t.contains("\n本文追")
                        && t.ends_with("# 章2\n本文2\n")
                });
                shell.route(EditorAction::Undo, window, cx);
                shell.route(EditorAction::Redo, window, cx);
                let after_redo = shell.editor.read_with(cx, |ed, _| read_body(ed));
                marker_hidden && neighbor_intact && after_redo == after_edit
            } else {
                false
            }
        } else {
            false
        };

        // (3) B-R1-03: Cross-tab link, same-doc duplicate title link, title-edit alias link
        //     retention, strict focus_range mismatch rejection, and broken link failure.
        shell.add_document(
            "outline-target.md".into(),
            "# 目標章\n目標本文\n# 同名章\n同名1\n# 同名章\n同名2\n",
            window,
            cx,
        );
        let tab_b = shell.active;
        let view_b = shell.tabs[tab_b].view;
        shell.tabs[tab_b].outline.parse_mode =
            momiji_core::outline::OutlineParseMode::MarkdownHeadings;
        shell.set_tab_view_mode(super::outline_panel::TabViewMode::Outline, window, cx);
        let doc_key_b = shell.outline_doc_key_for_tab(tab_b, cx);
        let snap_b = shell
            .editor
            .read_with(cx, |ed, _| ed.app.snapshot(ed.view).ok());
        let (target_link, dup2_link, dup2_id) = snap_b
            .map(|s| {
                let t = momiji_core::outline::parse_outline_with_control(
                    &s,
                    momiji_core::FileType::Markdown,
                    momiji_core::outline::OutlineParseMode::MarkdownHeadings,
                    None,
                );
                let l0 = t
                    .nodes
                    .first()
                    .map(|n| momiji_core::outline::make_node_link(&doc_key_b, n))
                    .unwrap_or_default();
                let l2 = t
                    .nodes
                    .get(2)
                    .map(|n| (momiji_core::outline::make_node_link(&doc_key_b, n), n.id));
                (
                    l0,
                    l2.as_ref().map(|x| x.0.clone()).unwrap_or_default(),
                    l2.map(|x| x.1),
                )
            })
            .unwrap_or_default();

        // Cross-tab jump from tab_a -> tab_b node 0
        shell.activate_tab(tab_a, window, cx);
        shell.outline_resolve_and_jump_link(&target_link, window, cx);
        let link_jump_ok = shell.active == tab_b
            && shell.outline.selected_id.is_some()
            && shell
                .notice
                .as_ref()
                .is_some_and(|n| n.contains("移動しました") || n.contains("Jumped"));

        // Same-document jump to second duplicate-title node ("同名章" #2)
        shell.outline_resolve_and_jump_link(&dup2_link, window, cx);
        let dup_link_ok = shell.active == tab_b && shell.outline.selected_id == dup2_id;

        // Nami2000 title edit on node 0 ("目標章" -> "改題章") -> old `target_link` must still resolve!
        shell.outline_resolve_and_jump_link(&target_link, window, cx);
        shell.editor.update(cx, |ed, cx| {
            ed.replace_text_in_range(None, "改題", window, cx);
        });
        shell.schedule_outline_reparse(window, cx);
        shell.activate_tab(tab_a, window, cx);
        shell.outline_resolve_and_jump_link(&target_link, window, cx);
        let title_edit_link_ok = shell.active == tab_b
            && shell
                .notice
                .as_ref()
                .is_some_and(|n| n.contains("移動しました") || n.contains("Jumped"))
            && shell
                .outline
                .tree
                .nodes
                .first()
                .is_some_and(|n| n.title.starts_with("改題"));

        // Strict range mismatch rejection: forcing mismatched focus_range must make verify_outline_link_jump false
        let mismatch_rejected_ok = if let Some(sel_id) = shell.outline.selected_id {
            let orig = shell.editor.read(cx).focus_range();
            shell.editor.update(cx, |ed, cx| {
                ed.set_focus_range(Some(BytePos(0)..BytePos(1)), cx);
            });
            let rejected = !shell.verify_outline_link_jump(tab_b, view_b, sel_id, cx);
            shell
                .editor
                .update(cx, |ed, cx| ed.set_focus_range(orig, cx));
            rejected
        } else {
            false
        };

        // Broken link must report failure (never false success)
        shell.outline_resolve_and_jump_link("momiji-node://nonexistent#missing", window, cx);
        let broken_link_ok = shell
            .notice
            .as_ref()
            .is_some_and(|n| n.contains("見つかりません") || n.contains("Broken"));

        // B-R2-01 negative GUI check: deleting dup2 node must make dup2_link Broken (never jump to neighbor)
        shell.outline_resolve_and_jump_link(&dup2_link, window, cx);
        shell.outline_delete_selected(window, cx);
        shell.outline_resolve_and_jump_link(&dup2_link, window, cx);
        let deleted_link_broken_ok = shell
            .notice
            .as_ref()
            .is_some_and(|n| n.contains("見つかりません") || n.contains("Broken"));

        while shell.tabs.len() > base_tabs {
            let last = shell.tabs.len() - 1;
            shell.remove_tab(last, window, cx);
        }
        (
            plain_implicit_ok
                && empty_node_edit_ok
                && link_jump_ok
                && dup_link_ok
                && title_edit_link_ok
                && mismatch_rejected_ok
                && broken_link_ok
                && deleted_link_broken_ok,
            format!(
                "bfinal04_plain={plain_implicit_ok},nami={empty_node_edit_ok},link={link_jump_ok},dup={dup_link_ok},renamed_link={title_edit_link_ok},mismatch_rej={mismatch_rejected_ok},broken={broken_link_ok},del_broken={deleted_link_broken_ok}"
            ),
        )
    };

    // Phase 6: Native Markdown 5-mode switching, split ratio, preview toggle return,
    // Mermaid/GFM/XSS safe parsing, and zero revision/dirty mutation on mode switches.
    let (phase6_md_ok, phase6_md_detail) = {
        let base_tabs = shell.tabs.len();
        let sample_md = "# Phase 6 テスト 🍁\n\n- [ ] 未完了\n\n| A | B |\n|---|---|\n| 1 | 2 |\n\n```mermaid\nflowchart TD\n  S[開始] --> E[終了]\n```\n\n<script>alert(1)</script>\n";
        shell.add_document("phase6-md.txt".into(), sample_md, window, cx);
        let md_tab = shell.active;
        let md_view = shell.tabs[md_tab].view;
        let rev_before = shell
            .editor
            .read(cx)
            .app
            .snapshot(md_view)
            .ok()
            .map(|s| s.revision());
        let dirty_before = shell
            .editor
            .read(cx)
            .app
            .view_state(md_view)
            .ok()
            .map(|s| s.dirty);

        shell.set_tab_view_mode(super::outline_panel::TabViewMode::MarkdownEdit, window, cx);
        let edit_ok = shell.active_view_mode() == super::outline_panel::TabViewMode::MarkdownEdit;
        shell.toggle_markdown_split(window, cx);
        shell.refresh_markdown_sync_now(cx);
        let split_ok = shell.active_view_mode() == super::outline_panel::TabViewMode::MarkdownSplit
            && shell.tabs[md_tab].markdown.doc.as_ref().is_some_and(|d| {
                d.headings.len() == 1
                    && d.blocks.iter().any(|b| {
                        matches!(
                            b.kind,
                            momiji_core::markdown::MarkdownBlockKind::CodeBlock {
                                mermaid: Some(momiji_core::mermaid::MermaidResult::Rendered(_)),
                                ..
                            }
                        )
                    })
                    && d.blocks.iter().any(|b| {
                        matches!(
                            b.kind,
                            momiji_core::markdown::MarkdownBlockKind::RawHtmlEscaped { .. }
                        )
                    })
            });
        shell.set_markdown_split_ratio(0.62, false);
        let ratio_ok = (shell.markdown_cfg.split_ratio - 0.62).abs() < 0.01;
        shell.toggle_markdown_preview(window, cx);
        let preview_ok =
            shell.active_view_mode() == super::outline_panel::TabViewMode::MarkdownPreview;

        // B-P6-04: Preview search + selection copy in Preview-only mode
        shell.update_preview_search_query("未完了".to_owned(), cx);
        let find_ok = !shell.tabs[md_tab].markdown.search_matches.is_empty();
        shell.close_preview_search(window, cx);
        shell.tabs[md_tab].markdown.select_anchor_block = Some(0);
        shell.tabs[md_tab].markdown.select_head_block = Some(1);
        let copy_ok = shell.copy_markdown_preview_selection_if_active(window, cx);
        shell.tabs[md_tab].markdown.clear_selection();

        shell.toggle_markdown_preview(window, cx);
        let return_split_ok =
            shell.active_view_mode() == super::outline_panel::TabViewMode::MarkdownSplit;
        shell.set_tab_view_mode(super::outline_panel::TabViewMode::Text, window, cx);

        let rev_after = shell
            .editor
            .read(cx)
            .app
            .snapshot(md_view)
            .ok()
            .map(|s| s.revision());
        let dirty_after = shell
            .editor
            .read(cx)
            .app
            .view_state(md_view)
            .ok()
            .map(|s| s.dirty);
        let unchanged_ok = rev_before == rev_after && dirty_before == dirty_after;

        // B-P6-02: Real Shell checkbox path: stale revision rejected, fresh revision toggles + Undo restores
        shell.toggle_markdown_split(window, cx);
        shell.refresh_markdown_sync_now(cx);
        let (stale_cb_rejected, fresh_cb_ok) = {
            let doc_opt = shell.tabs[md_tab].markdown.doc.clone();
            let cb_info = doc_opt.and_then(|d| {
                let rev = d.revision;
                let range = d.blocks.iter().find_map(|b| match &b.kind {
                    momiji_core::markdown::MarkdownBlockKind::List { items, .. } => {
                        items[0].task_source_range.clone()
                    }
                    _ => None,
                })?;
                Some((rev, range))
            });
            if let Some((orig_rev, orig_range)) = cb_info {
                // Prepend a line at byte 0 so document revision & offsets advance
                shell.editor.update(cx, |ed, cx| {
                    let _ = ed.app.dispatch(
                        md_view,
                        CommandId::SetSelection,
                        CommandArgs::Selections(vec![Selection::caret(BytePos(0))]),
                    );
                    let _ = ed.app.dispatch(
                        md_view,
                        CommandId::ReplaceSelection,
                        CommandArgs::Text("先頭追加行\n".to_owned()),
                    );
                    cx.notify();
                });
                let stale_target = super::markdown_panel::CheckboxTarget {
                    view: md_view,
                    doc_id: orig_rev.document_id(),
                    revision: orig_rev,
                    task_range: orig_range,
                    expected_checked: false,
                };
                let rejected = !shell.handle_markdown_checkbox_click(stale_target, cx);

                // Now refresh preview and toggle with fresh revision
                shell.refresh_markdown_sync_now(cx);
                let fresh_ok = if let Some(d2) = shell.tabs[md_tab].markdown.doc.clone() {
                    let rev2 = d2.revision;
                    if let Some(r2) = d2.blocks.iter().find_map(|b| match &b.kind {
                        momiji_core::markdown::MarkdownBlockKind::List { items, .. } => {
                            items[0].task_source_range.clone()
                        }
                        _ => None,
                    }) {
                        let fresh_target = super::markdown_panel::CheckboxTarget {
                            view: md_view,
                            doc_id: rev2.document_id(),
                            revision: rev2,
                            task_range: r2,
                            expected_checked: false,
                        };
                        shell.handle_markdown_checkbox_click(fresh_target, cx)
                            && shell
                                .editor
                                .read(cx)
                                .app
                                .snapshot(md_view)
                                .ok()
                                .and_then(|s| s.text(BytePos(0)..BytePos(s.byte_len())).ok())
                                .is_some_and(|t| t.contains("- [x] 未完了"))
                    } else {
                        false
                    }
                } else {
                    false
                };
                (rejected, fresh_ok)
            } else {
                (false, false)
            }
        };

        // Phase 6-R2 §6.5/§6.6: Split-mode focus isolation for copy & zoom/pinch
        shell.tabs[md_tab].markdown.select_anchor_block = Some(0);
        shell.tabs[md_tab].markdown.select_head_block = Some(1);
        shell.focus_editor(window, cx);
        let split_editor_no_hijack = !shell.copy_markdown_preview_selection_if_active(window, cx)
            && !shell.is_markdown_preview_zoom_target(window);
        shell.markdown_cfg.preview_focus.focus(window);
        let split_preview_targeted = shell.copy_markdown_preview_selection_if_active(window, cx)
            && shell.is_markdown_preview_zoom_target(window);
        shell.tabs[md_tab].markdown.clear_selection();

        // Phase 6-R3 B-P6-R2-03: Single export job exclusion, Cancelling lock, and release
        let job_control_ok = if let Some(mut g1) = shell.begin_export_job("HTML", cx) {
            let dup_running_rejected = shell.begin_export_job("PDF", cx).is_none();
            let cancel_requested = shell.cancel_active_export_job(cx) && g1.is_cancelled();
            let dup_cancelling_rejected = shell.begin_export_job("PDF", cx).is_none()
                && shell.markdown_cfg.export_jobs.phase()
                    == crate::export_job::ExportJobPhase::Cancelling
                && !g1.try_enter_finalizing();
            g1.release();
            let retry_ok = if let Some(mut g2) = shell.begin_export_job("Print", cx) {
                let fin_ok = g2.try_enter_finalizing();
                g2.release();
                fin_ok
            } else {
                false
            };
            dup_running_rejected && cancel_requested && dup_cancelling_rejected && retry_ok
        } else {
            false
        };

        shell.set_markdown_split_ratio(0.50, false);

        while shell.tabs.len() > base_tabs {
            let last = shell.tabs.len() - 1;
            shell.remove_tab(last, window, cx);
        }
        (
            edit_ok
                && split_ok
                && ratio_ok
                && preview_ok
                && find_ok
                && copy_ok
                && return_split_ok
                && unchanged_ok
                && stale_cb_rejected
                && fresh_cb_ok
                && split_editor_no_hijack
                && split_preview_targeted
                && job_control_ok,
            format!(
                "p6_edit={edit_ok},split={split_ok},ratio={ratio_ok},preview={preview_ok},find={find_ok},copy={copy_ok},ret={return_split_ok},unchanged={unchanged_ok},stale_cb_rej={stale_cb_rejected},fresh_cb={fresh_cb_ok},split_ed={split_editor_no_hijack},split_pv={split_preview_targeted},job={job_control_ok}"
            ),
        )
    };

    // Toggle UI states (language, theme, wrap, split, font) and restore.
    shell.language = Language::English;
    shell.theme = Theme::Dark;
    shell.wrap = true;
    shell.split = true;
    shell.font_size = 18.;
    shell.apply_style(window, cx);
    let toggled_ok = shell.language == Language::English
        && shell.theme == Theme::Dark
        && shell.wrap
        && shell.split;
    shell.language = Language::Japanese;
    shell.theme = Theme::System;
    shell.wrap = false;
    shell.split = false;
    shell.font_size = 15.;
    shell.apply_style(window, cx);

    // Close second tab and verify primary tab still holds "前東京後".
    shell.remove_tab(1, window, cx);
    let restored_tab_ok = shell.tabs.len() == 1
        && shell.active == 0
        && shell.editor.read_with(cx, |editor, _| {
            read_body(editor).as_deref() == Some("前東京後")
        });

    let passed = font_ok
        && ime_ok
        && tab_count_two
        && edit_features_ok
        && phase4_ok
        && bfinal01_ok
        && bfinal03_ok
        && bfinal04_ok
        && phase6_md_ok
        && toggled_ok
        && restored_tab_ok;
    let os_keys = OS_KEYSTROKES.load(std::sync::atomic::Ordering::SeqCst);
    let ime_start = format!(
        "ime_start_body_ok={} ime_start_marked={ime_start_marked} os_keystrokes_before_ime={keys_before_ime} os_keystrokes={os_keys}",
        ime_start_body == IME_TEXT
    );
    let details = format!(
        "{ime_start}\ncheck_font={font_ok}\nframe_rows={rows}\nframe_glyphs={glyphs}\nframe_max_width={max_width:.1}\ncheck_ime_synthetic={ime_ok}\ncheck_tabs={tab_count_two}\ncheck_edit_features={edit_features_ok}\ncheck_phase4={phase4_ok}\ncheck_bfinal01_outline_display={bfinal01_ok}\ncheck_bfinal03_synthetic_pinch_ime={bfinal03_ok}\ncheck_bfinal04_real_editor_outline_links={bfinal04_ok}\n{bfinal04_detail}\ncheck_phase6_markdown={phase6_md_ok}\n{phase6_md_detail}\ncheck_ui_toggles={toggled_ok}\ncheck_tab_restore={restored_tab_ok}\n"
    );
    (passed, details)
}

fn run_performance(
    shell: &mut Shell,
    window: &mut Window,
    cx: &mut Context<Shell>,
) -> (bool, String) {
    let bounds = shell
        .editor
        .read_with(cx, |editor, _| editor.frame_bounds());
    let Some(bounds) = bounds else {
        return (false, "perf_error=missing_bounds\n".to_owned());
    };

    let (edit_us, undo_us, redo_us, scroll_us, rows_64m, ops_64m_ok) =
        shell.editor.update(cx, |editor, cx| {
            let initial_bytes = editor.app.snapshot(editor.view).map_or(0, |s| s.byte_len());
            let start = Instant::now();
            let inserted = editor
                .app
                .dispatch(
                    editor.view,
                    CommandId::ReplaceSelection,
                    CommandArgs::Text("桜😀".into()),
                )
                .is_ok();
            let rows = editor.layout_now(bounds, window);
            let edit_us = start.elapsed().as_micros();
            let after_edit_bytes = editor.app.snapshot(editor.view).map_or(0, |s| s.byte_len());
            let edit_ok = inserted && after_edit_bytes == initial_bytes + "桜😀".len();

            let start = Instant::now();
            editor.action(EditorAction::Undo, window, cx);
            let _ = editor.layout_now(bounds, window);
            let undo_us = start.elapsed().as_micros();
            let undo_ok = editor.last_error.is_none()
                && editor.app.snapshot(editor.view).map_or(0, |s| s.byte_len()) == initial_bytes;

            let start = Instant::now();
            editor.action(EditorAction::Redo, window, cx);
            let _ = editor.layout_now(bounds, window);
            let redo_us = start.elapsed().as_micros();
            let redo_ok = editor.last_error.is_none()
                && editor.app.snapshot(editor.view).map_or(0, |s| s.byte_len()) == after_edit_bytes;

            // Scroll to the midpoint of the 64 MiB document and re-layout visible rows only.
            let mid_byte = editor
                .app
                .snapshot(editor.view)
                .ok()
                .and_then(|snap| {
                    let mid = LineIndex(snap.line_count() / 2);
                    snap.line_range(mid, false).ok().map(|r| r.start)
                })
                .unwrap_or(BytePos(0));
            let start = Instant::now();
            let viewport_ok = editor.app.set_viewport(editor.view, mid_byte).is_ok();
            let scrolled_rows = editor.layout_now(bounds, window);
            let scroll_us = start.elapsed().as_micros();
            let scroll_ok = viewport_ok && mid_byte.0 > 0 && scrolled_rows > 0;
            (
                edit_us,
                undo_us,
                redo_us,
                scroll_us,
                rows.min(scrolled_rows),
                edit_ok && undo_ok && redo_ok && scroll_ok,
            )
        });

    // Long single line (1 MiB) internal layout & command latency.
    let long_line = "あ😀abc\t".repeat(1024 * 1024 / "あ😀abc\t".len());
    let long_initial_bytes = long_line.len();
    shell.add_document("長大行".into(), &long_line, window, cx);
    let (long_line_layout_us, long_line_edit_us, long_rows, long_ok) =
        shell.editor.update(cx, |editor, _| {
            let start = Instant::now();
            let rows = editor.layout_now(bounds, window);
            let layout_us = start.elapsed().as_micros();

            let start = Instant::now();
            let inserted = editor
                .app
                .dispatch(
                    editor.view,
                    CommandId::ReplaceSelection,
                    CommandArgs::Text("Z".into()),
                )
                .is_ok();
            let rows_after = editor.layout_now(bounds, window);
            let edit_us = start.elapsed().as_micros();
            let edited_ok = inserted
                && editor.app.snapshot(editor.view).map_or(0, |s| s.byte_len())
                    == long_initial_bytes + 1
                && rows_after > 0;
            (layout_us, edit_us, rows, rows > 0 && edited_ok)
        });
    shell.remove_tab(1, window, cx);

    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let passed = rows_64m > 0 && ops_64m_ok && long_rows > 0 && long_ok;
    let details = format!(
        "perf_build_profile={profile}\nperf_scope=internal_command_and_visible_layout_only\nperf_64m_rows={rows_64m}\nperf_64m_ops_ok={ops_64m_ok}\nperf_64m_cmd_and_layout_edit_us={edit_us}\nperf_64m_cmd_and_layout_undo_us={undo_us}\nperf_64m_cmd_and_layout_redo_us={redo_us}\nperf_64m_viewport_and_layout_scroll_us={scroll_us}\nperf_long_line_bytes={long_initial_bytes}\nperf_long_line_ops_ok={long_ok}\nperf_long_line_layout_us={long_line_layout_us}\nperf_long_line_cmd_and_layout_edit_us={long_line_edit_us}\n",
    );
    (passed, details)
}
