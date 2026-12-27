// SPDX-License-Identifier: Apache-2.0

//! Phase 10-4 (P103R1-IA-01): text typed before the files given at start are open.
//!
//! The window takes keys before a file named on the command line, or opened from Finder, has
//! been read. Until then nothing typed changes a document: the editor holds the text, and it
//! goes into the shown file once every named file is open. When it cannot go there (the file
//! could not be read, is shown read-only, or takes very long) it goes into an untitled tab,
//! with a notice, and that tab is shown when typing would otherwise go on in a third
//! document. Every other edit is refused meanwhile (`App::files_opening`). The held text is never dropped: quitting puts it into a document first, so
//! the usual question about unsaved changes follows.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gpui::{AsyncWindowContext, Context, SharedString, WeakEntity, Window};

use super::Shell;
use crate::{Mode, ViewId};

/// Longest time text is held, from its first character. It is shorter than the interval of the private drafts (30 s), so
/// the held text is never kept from them for long.
const LONGEST_HOLD: Duration = Duration::from_secs(10);

/// Requests that Finder delivers this soon after the start belong to the start.
const START: Duration = Duration::from_secs(2);

pub(super) const WAIT_JA: &str = "ファイルを開いています。開いた後にもう一度実行してください";
pub(super) const WAIT_EN: &str = "Opening the file; try again once it is open";

pub(super) struct StartupOpen {
    paths: Vec<PathBuf>,
    /// When the first of the held characters was seen.
    since: Option<Instant>,
    told: bool,
    /// Shown again at the end: showing the next file clears the notice.
    failures: Vec<String>,
}

#[cfg(feature = "gui-test")]
impl StartupOpen {
    pub(super) fn long_ago(&mut self) {
        self.since = Instant::now().checked_sub(LONGEST_HOLD);
    }
}

impl Shell {
    /// Opens the files named at start and holds typed text until they are open.
    pub(super) fn open_startup_paths(
        &mut self,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.hold_input_for(&paths, cx);
        for path in paths {
            // Phase 8-8-3 (source review LOW): command-line paths go through the same
            // duplicate check as every other open; one the session restores is shown.
            self.open_path_dedup(path, window, cx);
        }
    }

    /// Finder delivers the files of a start as an event, not on the command line.
    pub(super) fn hold_input_for_finder(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        if self.started.elapsed() < START {
            self.hold_input_for(paths, cx);
        }
    }

    pub(super) fn hold_input_for(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        if paths.is_empty() {
            return;
        }
        let paths: Vec<_> = paths
            .iter()
            .map(|p| std::path::absolute(p).unwrap_or_else(|_| p.clone()))
            .collect();
        self.startup_named.extend(paths.iter().cloned());
        match &mut self.startup_open {
            Some(open) => open.paths.extend(paths),
            None => {
                self.startup_open = Some(StartupOpen {
                    paths,
                    since: None,
                    told: false,
                    failures: Vec::new(),
                });
                self.editor
                    .update(cx, |ed, _| ed.hold_input(Some(String::new())));
            }
        }
    }

    fn still_opening(&self, path: &Path) -> bool {
        self.opening_paths.contains(path)
            || self.open_queue.iter().any(|p| p == path)
            || self.tabs.iter().any(|t| {
                t.pending_session_path.as_deref() == Some(path)
                    && t.lazy_large_file.is_none()
                    && !self.waits_for_recovery_choice(t)
            })
    }

    /// A tab that waits for the user's choice about a recovery candidate does not open by
    /// itself.
    fn waits_for_recovery_choice(&self, tab: &super::Tab) -> bool {
        (self.phase7.pending_recovery_normal_slots.values())
            .any(|(slot, _, _)| tab.restore_slot_id == Some(*slot))
    }

    /// A restored tab whose file is one of those named at start could not be read. Returns
    /// whether the failure is to be reported.
    pub(super) fn startup_path_failed(&mut self, path: &Path) -> bool {
        if let Some(open) = &mut self.startup_open {
            open.paths.retain(|p| p != path);
        }
        let before = self.startup_named.len();
        self.startup_named.retain(|p| p != path);
        self.startup_named.len() < before
    }

    /// Keeps the failure just reported until every file named at start has been dealt with.
    pub(super) fn startup_failure(&mut self, path: Option<&Path>) {
        let (Some(open), Some(notice)) = (&mut self.startup_open, &self.notice) else {
            return;
        };
        let failure = match path.and_then(Path::file_name) {
            Some(name) => format!("「{}」：{notice}", name.to_string_lossy()),
            None => notice.to_string(),
        };
        self.notice = Some(failure.clone().into());
        open.failures.push(failure);
    }

    /// Runs every few milliseconds while files named at start are opening.
    pub(super) fn settle_startup_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = &self.startup_open else {
            return;
        };
        let typing = {
            let editor = self.editor.read(cx);
            if editor.composing() {
                Some(true)
            } else {
                (editor.held_input.as_ref()).and_then(|t| (!t.is_empty()).then_some(false))
            }
        };
        let waiting = open.paths.iter().any(|p| self.still_opening(p));
        if waiting && typing.is_some() && !open.told {
            self.notice = Some(self.opening_notice().into());
            if let Some(open) = &mut self.startup_open {
                open.told = true;
            }
            cx.notify();
        }
        // Text being composed is held as soon as it is committed.
        let late = typing == Some(false)
            && (self.startup_open.as_mut()).is_some_and(|o| {
                o.since.get_or_insert_with(Instant::now).elapsed() >= LONGEST_HOLD
            });
        if typing == Some(true) || (waiting && !late) {
            return;
        }
        self.enter_held_input(window, cx);
    }

    /// Ends the hold and puts the held text into a document.
    pub(super) fn enter_held_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = self.startup_open.take() else {
            return;
        };
        self.place_held_input(&open.paths, window, cx);
        self.vi_follow_held_input(cx);
        if (self.notice.as_ref()).is_some_and(|n| n.as_ref() == self.opening_notice()) {
            self.notice = None;
            cx.notify();
        }
        let shown = self.notice.clone().unwrap_or_default();
        let mut lines: Vec<&str> = (open.failures.iter().map(String::as_str))
            .filter(|f| !shown.contains(*f))
            .collect();
        if !lines.is_empty() {
            lines.extend((!shown.is_empty()).then_some(shown.as_ref()));
            self.notice = Some(lines.join("\n").into());
            cx.notify();
        }
    }

    fn place_held_input(&mut self, named: &[PathBuf], window: &mut Window, cx: &mut Context<Self>) {
        let held = self.editor.update(cx, |ed, _| ed.hold_input(None));
        let Some(text) = held.filter(|t| !t.is_empty()) else {
            return;
        };
        let editable = self.document_edit_refusal(cx).is_none();
        // A restored tab that is still loading becomes editable by itself.
        let loading = self.tabs.get(self.active).is_some_and(|t| {
            t.pending_session_path.is_some()
                && t.lazy_large_file.is_none()
                && !self.waits_for_recovery_choice(t)
        });
        let shown = self.tabs.get(self.active).map(|t| t.view).filter(|view| {
            editable
                && (self.editor.read(cx).app.document_path(*view).ok().flatten())
                    .is_some_and(|p| names(named, &p))
        });
        if let Some(view) = shown
            && self.enter_text(view, &text, cx).is_ok()
        {
            return;
        }
        let entered = match self.untouched_untitled_view(cx) {
            Some(view) => self.enter_text(view, &text, cx).map(|()| view),
            None => self
                .editor
                .update(cx, |ed, _| {
                    let doc = ed.app.create_document("")?;
                    ed.app.add_view(doc, Mode::Text)
                })
                .and_then(|view| {
                    let label = self.t("無題", "Untitled");
                    self.tabs.push(super::Tab::new(view, label.into()));
                    self.enter_text(view, &text, cx).map(|()| view)
                }),
        };
        match entered {
            Ok(view) => {
                // Why the file is not open stays on the screen.
                let opening = self.opening_notice();
                let why = self.notice.take().filter(|n| n.as_ref() != opening);
                // The next key must not land in a third document.
                if (editable || loading)
                    && let Some(at) = self.tabs.iter().position(|t| t.view == view)
                {
                    self.activate_tab(at, window, cx);
                }
                let told = self.t(
                    "開く前に打った文字は「無題」のタブに入れました",
                    "What you typed before the file was open is in the Untitled tab",
                );
                self.notice = Some(match why {
                    Some(why) => format!("{why}\n{told}").into(),
                    None => SharedString::from(told),
                });
                cx.notify();
            }
            Err(error) => self.report(error, cx),
        }
    }

    fn opening_notice(&self) -> &'static str {
        self.t(
            "ファイルを開いています。打った文字は、開いた後に入ります",
            "Opening the file. What you type is entered once it is open",
        )
    }

    fn enter_text(
        &mut self,
        view: ViewId,
        text: &str,
        cx: &mut Context<Self>,
    ) -> Result<(), crate::AppError> {
        self.editor
            .update(cx, |ed, cx| ed.enter_held(view, text, cx))
    }

    /// An empty untitled document that was never changed.
    fn untouched_untitled_view(&self, cx: &gpui::App) -> Option<ViewId> {
        let app = &self.editor.read(cx).app;
        self.tabs
            .iter()
            .filter(|t| {
                t.diff_tab.is_none()
                    && t.folder_compare_tab.is_none()
                    && t.large_file.is_none()
                    && t.lazy_large_file.is_none()
                    && t.restore_slot_id.is_none()
                    && t.pending_session_path.is_none()
            })
            .map(|t| t.view)
            .find(|view| {
                app.view_state(*view)
                    .is_ok_and(|s| !s.dirty && !s.read_only)
                    && app.document_path(*view).is_ok_and(|p| p.is_none())
                    && app.snapshot(*view).is_ok_and(|s| s.byte_len() == 0)
            })
    }
}

/// Whether `path` is one of `named`. On Windows the spelling can differ (letter case, short
/// names): the file system is asked, but only about a name that can be the same file.
fn names(named: &[PathBuf], path: &Path) -> bool {
    let lower = |p: &Path| p.file_name().map(|n| n.to_string_lossy().to_lowercase());
    let same = |p: &PathBuf| {
        let name = lower(p);
        (name == lower(path) || name.is_some_and(|n| n.contains('~')))
            && !super::network_guard::is_known_network_path(p)
            && std::fs::canonicalize(p)
                .is_ok_and(|p| std::fs::canonicalize(path).is_ok_and(|q| p == q))
    };
    named.iter().any(|p| p == path) || named.iter().any(same)
}

/// Showing another tab ends a composition without its text. While the files named at start are
/// opening, they wait for its end, also when the hold ended before a slow file was read.
/// In a window that was started with files, files opened later wait as well.
pub(super) async fn wait_for_composition(weak: &WeakEntity<Shell>, cx: &mut AsyncWindowContext) {
    while weak
        .update(cx, |s, cx| {
            let at_start = s.startup_open.is_some() || !s.startup_named.is_empty();
            at_start && s.editor.read(cx).composing()
        })
        .unwrap_or(false)
    {
        (cx.background_executor())
            .timer(Duration::from_millis(16))
            .await;
    }
}
