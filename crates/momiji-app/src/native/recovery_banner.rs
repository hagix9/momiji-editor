// SPDX-License-Identifier: Apache-2.0
//! Phase 10-3: the recovery candidates found at the start. One candidate is shown at a time, by
//! the name of its document and the time it was kept. Compare and Restore act on that one, and
//! Discard asks first.
//!
//! A candidate is named by the path of its record, never by its place in the list: a click that
//! arrives after the list changed finds its own candidate or nothing.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::{
    ClickEvent, Context, FocusHandle, InteractiveElement, IntoElement, KeyDownEvent, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use momiji_storage::{Encoding, RecoveryCandidate, RecoveryCandidateStatus};

use super::diff_panel::CompareSourceChoice;
use super::{Palette, Shell};

/// How much of the first line tells untitled documents apart.
const EXCERPT_CHARS: usize = 24;
/// The first line is looked for in this much of the text.
const EXCERPT_BYTES: usize = 4096;

#[derive(Default)]
pub(super) struct RecoveryChoice {
    /// The record of the candidate shown; the first one when unset or gone.
    shown: Option<PathBuf>,
    pub(super) confirm: Option<DiscardConfirm>,
    /// A confirmed discard is at work; the banner takes no other action until it ends.
    discarding: bool,
}

pub(super) struct DiscardConfirm {
    /// The candidate as it was shown to the user.
    pub(super) candidate: RecoveryCandidate,
    focus: FocusHandle,
}

fn source(candidate: &RecoveryCandidate) -> Option<&Path> {
    candidate.meta.as_ref()?.source_path.as_deref()
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

/// The first line that is not blank, shortened.
fn excerpt(candidate: &RecoveryCandidate) -> Option<String> {
    let bytes = candidate.recovered_content.as_deref()?;
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(EXCERPT_BYTES)]);
    let line = head.lines().map(str::trim).find(|l| !l.is_empty())?;
    let mut short: String = line
        .chars()
        .filter(|c| !c.is_control())
        .take(EXCERPT_CHARS)
        .collect();
    if line.chars().count() > EXCERPT_CHARS {
        short.push('…');
    }
    (!short.is_empty()).then_some(short)
}

impl Shell {
    pub(super) fn shown_recovery_index(&self) -> usize {
        self.phase7
            .recovery_choice
            .shown
            .as_deref()
            .and_then(|p| self.recovery_index_of(p))
            .unwrap_or(0)
    }

    fn recovery_index_of(&self, record: &Path) -> Option<usize> {
        self.phase7
            .pending_recovery
            .iter()
            .position(|c| c.meta_path == record)
    }

    /// The document of a candidate, told apart from the others in the list.
    pub(super) fn recovery_title(&self, candidate: &RecoveryCandidate) -> String {
        if let Some(path) = source(candidate) {
            let name = file_name(path);
            let twin = self
                .phase7
                .pending_recovery
                .iter()
                .filter_map(source)
                .any(|p| p != path && file_name(p) == name);
            return match path.parent().filter(|_| twin) {
                Some(folder) => format!("{name} ({})", folder.display()),
                None => name,
            };
        }
        if candidate.meta.is_none() {
            return format!(
                "{} ({})",
                self.t("読めない記録", "Unreadable record"),
                file_name(&candidate.meta_path)
            );
        }
        let untitled = self.t("無題の文書", "Untitled document");
        match excerpt(candidate) {
            Some(line) => format!("{untitled}「{line}」"),
            None => untitled.to_owned(),
        }
    }

    pub(super) fn recovery_time(&self, candidate: &RecoveryCandidate) -> String {
        candidate
            .meta
            .as_ref()
            .and_then(|m| momiji_storage::local_time::local_date_time(m.saved_unix_secs))
            .unwrap_or_else(|| self.t("日時不明", "time unknown").to_owned())
    }

    /// What the candidate is, next to its original file.
    fn recovery_relation(&self, candidate: &RecoveryCandidate) -> &'static str {
        match candidate.status {
            RecoveryCandidateStatus::CorruptOrPartial => self.t(
                "壊れているか、途中までしか書かれていないため、復元できません",
                "Damaged or only partly written; it cannot be restored",
            ),
            RecoveryCandidateStatus::AmbiguousSourceChanged => self.t(
                "保存していない編集内容です。元のファイルは、その後に変更されたか、なくなっています",
                "Unsaved edits. The original file has changed since, or is gone",
            ),
            RecoveryCandidateStatus::InterruptedNormalSave => self.t(
                "保存の途中で終わった編集内容です。元のファイルの内容も確かめてください",
                "Edits whose save was interrupted. Check the original file as well",
            ),
            RecoveryCandidateStatus::Valid if source(candidate).is_some() => self.t(
                "保存していない編集内容です。元のファイルは編集前のままです",
                "Unsaved edits. The original file is as it was before them",
            ),
            RecoveryCandidateStatus::Valid => self.t(
                "一度も保存していない文書の内容です",
                "The text of a document that was never saved",
            ),
        }
    }

    pub(super) fn show_recovery_candidate(&mut self, index: usize, cx: &mut Context<Self>) {
        self.phase7.recovery_choice.shown = self
            .phase7
            .pending_recovery
            .get(index)
            .map(|c| c.meta_path.clone());
        cx.notify();
    }

    /// The candidate of `record`, unless a dialog or a discard is under way.
    fn recovery_for_action(&self, record: &Path) -> Option<usize> {
        let choice = &self.phase7.recovery_choice;
        if choice.discarding || choice.confirm.is_some() || self.prompting {
            return None;
        }
        self.recovery_index_of(record)
    }

    /// Shows the candidate next to its original file on disk; both sides are read-only.
    pub(super) fn compare_recovery_candidate(
        &mut self,
        record: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.recovery_for_action(record) else {
            return;
        };
        let candidate = &self.phase7.pending_recovery[index];
        let Some(text) = candidate
            .recovered_content
            .as_deref()
            .and_then(|raw| std::str::from_utf8(raw).ok())
        else {
            self.notice = Some(
                self.t(
                    "破損または読取不能な復旧データは比較表示できません（空文書には置き換えません）",
                    "Cannot compare corrupt or unreadable recovery data (never replaced with empty text)",
                )
                .into(),
            );
            cx.notify();
            return;
        };
        let (encoding, has_bom) = candidate
            .meta
            .as_ref()
            .map_or((Encoding::Utf8, false), |m| (m.encoding, m.has_bom));
        let kept = CompareSourceChoice::ReadOnly {
            label: SharedString::from(format!(
                "{} {} {}",
                self.t("復旧候補", "Recovery candidate"),
                self.recovery_title(candidate),
                self.recovery_time(candidate)
            )),
            // The disk side shows its byte order mark as a character; so does this one.
            text: if has_bom && encoding == Encoding::Utf8Bom && !text.starts_with('\u{FEFF}') {
                Arc::from(format!("\u{FEFF}{text}"))
            } else {
                Arc::from(text)
            },
            encoding,
            has_bom,
        };
        // Only a file that is certainly gone is shown as missing; other troubles are reported
        // by the loading.
        let on_disk = source(candidate).filter(|path| {
            candidate.status == RecoveryCandidateStatus::Valid
                || super::network_guard::is_known_network_path(path)
                || !matches!(path.try_exists(), Ok(false))
        });
        let original = match on_disk {
            // The record tells the encoding of the file only while the file is the one it was
            // made from. After an interrupted save it is the encoding that was to be written.
            Some(path) => CompareSourceChoice::DiskFile(
                path.to_path_buf(),
                (candidate.status == RecoveryCandidateStatus::Valid).then_some(encoding),
            ),
            None => CompareSourceChoice::ReadOnly {
                label: self
                    .t("元のファイルなし", "No original file")
                    .to_owned()
                    .into(),
                text: Arc::from(""),
                encoding,
                has_bom: false,
            },
        };
        self.open_diff_from_choices(
            original,
            kept,
            momiji_core::diff::DiffOptions::default(),
            window,
            cx,
        );
    }

    pub(super) fn ask_discard_recovery(
        &mut self,
        record: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.recovery_for_action(record) else {
            return;
        };
        // The dialog takes the keys; a text being composed would be thrown away.
        if self.refuse_while_composing(cx) {
            return;
        }
        let focus = cx.focus_handle();
        focus.focus(window);
        self.phase7.recovery_choice.confirm = Some(DiscardConfirm {
            candidate: self.phase7.pending_recovery[index].clone(),
            focus,
        });
        cx.notify();
    }

    pub(super) fn close_discard_recovery(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.phase7.recovery_choice.confirm.take().is_some() {
            self.focus_editor(window, cx);
            cx.notify();
        }
    }

    /// The user confirmed. Only the record that was shown goes: it is read again first.
    pub(super) fn discard_recovery_confirmed(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(confirm) = self.phase7.recovery_choice.confirm.take() else {
            return;
        };
        self.focus_editor(window, cx);
        cx.notify();
        let seen = confirm.candidate;
        let Some(store) = self.phase7.recovery.clone() else {
            return;
        };
        let record = seen.meta_path.clone();
        if seen.meta.is_none() {
            if let Some(index) = self.recovery_index_of(&record) {
                self.drop_recovery_candidate(index, cx);
            }
            return;
        }
        self.phase7.recovery_choice.discarding = true;
        // A large record takes a moment to read again.
        let work = cx
            .background_executor()
            .spawn(async move { store.discard_confirmed(&seen) });
        cx.spawn_in(window, async move |weak, cx| {
            let result = work.await;
            let _ = weak.update_in(cx, |s, _, cx| {
                s.phase7.recovery_choice.discarding = false;
                match result {
                    Ok(true) => {
                        if let Some(index) = s.recovery_index_of(&record) {
                            s.drop_recovery_candidate(index, cx);
                        }
                    }
                    Ok(false) => {
                        s.notice = Some(
                            s.t(
                                "確認の後に復旧候補の記録が変わっていたため、破棄していません。次の起動でもう一度確認できます",
                                "The recovery record changed after you were asked, so nothing was discarded. It is offered again at the next start",
                            )
                            .into(),
                        );
                    }
                    Err(err) => {
                        s.notice = Some(SharedString::from(format!(
                            "{}: {err}",
                            s.t(
                                "復旧候補を破棄できませんでした",
                                "Could not discard the recovery candidate"
                            )
                        )));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The lines of the discard dialog: the document, the candidate, what is lost and what stays.
    pub(super) fn discard_recovery_lines(&self, candidate: &RecoveryCandidate) -> Vec<String> {
        let mut lines = vec![
            format!(
                "{}: {}",
                self.t("文書", "Document"),
                source(candidate).map_or_else(
                    || self.recovery_title(candidate),
                    |p| p.display().to_string()
                )
            ),
            format!(
                "{}: {}",
                self.t("復旧候補の日時", "Kept at"),
                self.recovery_time(candidate)
            ),
        ];
        if candidate.meta.is_none() {
            lines.push(
                self.t(
                    "この記録は読み取れません。一覧から外すだけで、記録のファイルは残ります。次の起動でまた表示されます。",
                    "This record cannot be read. It only leaves the list; its file stays and is listed again at the next start.",
                )
                .to_owned(),
            );
            return lines;
        }
        lines.push(
            self.t(
                "この候補にある、保存していない編集内容は失われます。元に戻せません。",
                "The unsaved edits in this candidate will be lost. This cannot be undone.",
            )
            .to_owned(),
        );
        if source(candidate).is_some() {
            lines.push(
                self.t(
                    "元のファイルは削除も変更もしません。",
                    "The original file is neither deleted nor changed.",
                )
                .to_owned(),
            );
        }
        lines
    }

    /// Renders the crash recovery banner when pending recovery candidates exist.
    pub(super) fn render_recovery_banner(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let count = self.phase7.pending_recovery.len();
        let index = self.shown_recovery_index();
        let candidate = self.phase7.pending_recovery.get(index)?;
        let theme = super::theme::active();
        let record = candidate.meta_path.clone();
        let button = |id: &'static str, bg, fg, label: &'static str| {
            div()
                .id(id)
                .flex_none()
                .px_2()
                .py(px(2.0))
                .rounded(px(4.0))
                .bg(bg)
                .text_color(fg)
                .cursor_pointer()
                .child(label)
        };
        let step = |id: &'static str, label: &'static str, to: usize| {
            button(id, theme.sidebar, theme.text, label).on_click(
                cx.listener(move |s, _: &ClickEvent, _, cx| s.show_recovery_candidate(to, cx)),
            )
        };
        let (on_restore, on_compare, on_discard) = (record.clone(), record.clone(), record);
        let banner = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .px_3()
            .py_1()
            .bg(theme.warning_bg)
            .text_color(theme.warning)
            .text_size(px(12.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(div().truncate().child(format!(
                        "{} {}/{count}: {} — {}",
                        self.t("復旧候補", "Recovery candidate"),
                        index + 1,
                        self.recovery_title(candidate),
                        self.recovery_time(candidate)
                    )))
                    .child(
                        div()
                            .truncate()
                            .text_size(px(11.0))
                            .child(self.recovery_relation(candidate)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .gap_2()
                    .children((count > 1).then(|| {
                        step(
                            "p103-recovery-prev",
                            self.t("前の候補", "Previous"),
                            (index + count - 1) % count,
                        )
                    }))
                    .children((count > 1).then(|| {
                        step(
                            "p103-recovery-next",
                            self.t("次の候補", "Next"),
                            (index + 1) % count,
                        )
                    }))
                    .child(
                        button(
                            "p7-compare-recovery-btn",
                            theme.info,
                            theme.accent_fg,
                            self.t("比較", "Compare"),
                        )
                        .on_click(cx.listener(
                            move |s, _: &ClickEvent, w, cx| {
                                s.compare_recovery_candidate(&on_compare, w, cx);
                            },
                        )),
                    )
                    .child(
                        button(
                            "p7-recover-btn",
                            theme.accent,
                            theme.accent_fg,
                            self.t("復元", "Restore"),
                        )
                        .on_click(cx.listener(
                            move |s, _: &ClickEvent, w, cx| {
                                if let Some(index) = s.recovery_for_action(&on_restore) {
                                    s.restore_recovery_candidate(index, w, cx);
                                }
                            },
                        )),
                    )
                    .child(
                        button(
                            "p7-discard-btn",
                            theme.sidebar,
                            theme.text,
                            self.t("破棄…", "Discard…"),
                        )
                        .on_click(cx.listener(
                            move |s, _: &ClickEvent, w, cx| {
                                s.ask_discard_recovery(&on_discard, w, cx);
                            },
                        )),
                    ),
            );
        Some(banner.into_any_element())
    }

    /// Puts the question over the whole window. Actions and keys travel from the focused element
    /// to the root: with the focus here, none of the shell's handlers is on their way. The focus
    /// is taken back when something else, such as a tab that finished loading, took it.
    pub(super) fn with_recovery_confirm(
        &self,
        shell: gpui::Div,
        colors: Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let Some(question) = self.render_recovery_confirm(colors, cx) else {
            return shell.into_any_element();
        };
        if let Some(confirm) = &self.phase7.recovery_choice.confirm {
            confirm.focus.focus(window);
        }
        div()
            .relative()
            .size_full()
            .child(shell)
            .child(question)
            .into_any_element()
    }

    /// The question before a discard. Every key that usually answers a dialog keeps the
    /// candidate; only one click on the button discards it. It stands beside the shell's own
    /// tree (`with_recovery_confirm`), so no key, shortcut or menu command reaches a document.
    pub(super) fn render_recovery_confirm(
        &self,
        colors: Palette,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Stateful<gpui::Div>> {
        let confirm = self.phase7.recovery_choice.confirm.as_ref()?;
        let button = |id: &'static str, bg, fg, label: &'static str| {
            div()
                .id(id)
                .px_3()
                .py_1()
                .rounded_sm()
                .border_1()
                .border_color(colors.border)
                .bg(bg)
                .text_color(fg)
                .cursor_pointer()
                .child(label)
        };
        Some(
            div()
                .id("p103-recovery-confirm")
                .track_focus(&confirm.focus)
                .on_action(cx.listener(|s, _: &super::Quit, w, cx| s.request_quit(w, cx)))
                .on_key_down(cx.listener(|s, ev: &KeyDownEvent, w, cx| {
                    if matches!(ev.keystroke.key.as_str(), "escape" | "enter" | "space") {
                        s.close_discard_recovery(w, cx);
                    }
                    cx.stop_propagation();
                }))
                .occlude()
                .absolute()
                .top_0()
                .left_0()
                .w_full()
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(gpui::rgba(0x00000066))
                .child(
                    div()
                        .w(px(520.))
                        .p_5()
                        .rounded_md()
                        .bg(colors.paper)
                        .border_1()
                        .border_color(colors.border)
                        .shadow_lg()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .text_size(px(12.))
                        .text_color(colors.text)
                        .child(div().text_size(px(15.)).child(self.t(
                            "この復旧候補を破棄しますか？",
                            "Discard this recovery candidate?",
                        )))
                        .children(self.discard_recovery_lines(&confirm.candidate))
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap_2()
                                .child(
                                    button(
                                        "p103-discard-yes",
                                        colors.paper,
                                        colors.tokens.error,
                                        self.t("破棄する", "Discard"),
                                    )
                                    .on_click(cx.listener(
                                        |s, ev: &ClickEvent, w, cx| {
                                            // Not the second click of a double click.
                                            if ev.click_count() == 1 {
                                                s.discard_recovery_confirmed(w, cx);
                                            }
                                        },
                                    )),
                                )
                                .child(
                                    button(
                                        "p103-discard-no",
                                        colors.accent,
                                        colors.paper,
                                        self.t("残しておく", "Keep"),
                                    )
                                    .on_click(cx.listener(
                                        |s, _: &ClickEvent, w, cx| {
                                            s.close_discard_recovery(w, cx);
                                        },
                                    )),
                                ),
                        ),
                ),
        )
    }
}
