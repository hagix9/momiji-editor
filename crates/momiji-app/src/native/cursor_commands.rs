// SPDX-License-Identifier: Apache-2.0
//! Phase 8-8-6: the shell side of the multiple-cursor, rectangle and bulk-edit commands
//! (menus, key bindings and notices). The editing itself lives in `editor/multicursor.rs`.

use gpui::{Context, Window};
use momiji_core::{EditError, SearchQuery, multicursor as mc};

use super::Shell;
use super::editor::multicursor::{BulkOutcome, DiscardReason, RectDirection};
use crate::AppError;
use crate::bulk_gate::BulkKind;
use crate::settings::Language;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CursorCommand {
    AddAbove,
    AddBelow,
    NextOccurrence,
    PrevOccurrence,
    SkipOccurrence,
    UndoLast,
    AllOccurrences,
    MatchesInSelection,
    LineEnds,
    Single,
    Rect(RectDirection),
    RectToCursors,
}

impl Shell {
    /// Runs a multiple-cursor / rectangle command on the body editor. Text fields and the
    /// outline tree keep their own keys; selection commands also work in read-only documents
    /// (they do not edit).
    pub(super) fn run_cursor_command(
        &mut self,
        command: CursorCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_chord_cmd_k();
        if super::text_field_has_focus(window) || self.outline.tree_focus.is_focused(window) {
            return;
        }
        let query = if command == CursorCommand::MatchesInSelection {
            let pattern = self.panels.find_input.read(cx).text();
            if pattern.is_empty() {
                self.notice = Some(
                    self.t(
                        "検索欄に検索する文字列を入力してから実行してください",
                        "Enter a search term in the find field first",
                    )
                    .into(),
                );
                cx.notify();
                return;
            }
            match SearchQuery::compile(&pattern, self.panels.search_options) {
                Ok(query) => Some(query),
                Err(error) => {
                    self.notice = Some(error.to_string().into());
                    cx.notify();
                    return;
                }
            }
        } else {
            None
        };
        let japanese = self.language == Language::Japanese;
        let result: Result<Option<String>, AppError> = self.editor.update(cx, |ed, cx| {
            use CursorCommand as C;
            match command {
                C::AddAbove => ed.add_cursor_vertical(false, cx).map(|()| None),
                C::AddBelow => ed.add_cursor_vertical(true, cx).map(|()| None),
                C::NextOccurrence | C::PrevOccurrence | C::SkipOccurrence => {
                    let outcome = match command {
                        C::SkipOccurrence => ed.skip_occurrence(cx),
                        other => ed.add_occurrence(other == C::NextOccurrence, cx),
                    }?;
                    Ok(match outcome {
                        Some(mc::Occurrence::AllSelected) => Some(if japanese {
                            "すべての一致を選択済みです".to_owned()
                        } else {
                            "All occurrences are already selected".to_owned()
                        }),
                        Some(mc::Occurrence::Nothing) | None => Some(if japanese {
                            "追加する一致がありません（カーソル位置に単語がありません）".to_owned()
                        } else {
                            "No occurrence to add (no word at the cursor)".to_owned()
                        }),
                        Some(mc::Occurrence::Added { .. }) => None,
                    })
                }
                C::UndoLast => ed.undo_last_cursor(cx).map(|()| None),
                C::AllOccurrences => ed.select_all_occurrences(cx).map(|count| {
                    Some(match (count, japanese) {
                        (0, true) => "一致がありません".to_owned(),
                        (0, false) => "No occurrences".to_owned(),
                        (n, true) => format!("{n} か所を選択しました"),
                        (n, false) => format!("Selected {n} occurrences"),
                    })
                }),
                C::MatchesInSelection => {
                    let Some(query) = query.as_ref() else {
                        return Ok(None);
                    };
                    match ed.select_matches_in_selection(query, cx) {
                        Err(AppError::Edit(EditError::InvalidRange)) => Ok(Some(if japanese {
                            "範囲を選択してから実行してください".to_owned()
                        } else {
                            "Select a range first".to_owned()
                        })),
                        other => other.map(|count| {
                            Some(match (count, japanese) {
                                (0, true) => "選択範囲内に一致はありません".to_owned(),
                                (0, false) => "No matches in the selection".to_owned(),
                                (n, true) => format!("選択範囲内の {n} か所を選択しました"),
                                (n, false) => format!("Selected {n} matches in the selection"),
                            })
                        }),
                    }
                }
                C::LineEnds => ed.cursors_at_line_ends(cx).map(|()| None),
                C::Single => ed.single_cursor(cx).map(|_| None),
                C::Rect(direction) => ed.rect_extend(direction, cx).map(|()| None),
                C::RectToCursors => ed.rect_to_cursors(cx).map(|changed| {
                    (!changed).then(|| {
                        if japanese {
                            "矩形選択がありません".to_owned()
                        } else {
                            "There is no rectangle selection".to_owned()
                        }
                    })
                }),
            }
        });
        match result {
            Ok(Some(message)) => self.notice = Some(message.into()),
            Ok(None) => self.notice = None,
            // B-4: the limit on carets / selections, said as such (not as an undo limit).
            Err(AppError::Edit(EditError::SizeLimit)) => {
                self.notice = Some(if japanese {
                    format!(
                        "カーソル・選択の上限（{} か所）を超えるため実行しませんでした",
                        mc::MAX_SELECTIONS
                    )
                    .into()
                } else {
                    format!(
                        "Not run: more than {} cursors / selections",
                        mc::MAX_SELECTIONS
                    )
                    .into()
                });
            }
            Err(error) => self.report(error, cx),
        }
        self.focus_editor(window, cx);
        cx.notify();
    }

    /// ⌘. (or the menu): cancels the running bulk edit.
    pub(super) fn cancel_bulk_edit(&mut self, cx: &mut Context<Self>) {
        let cancelled = self.editor.update(cx, |ed, cx| ed.cancel_bulk_edit(cx));
        if !cancelled {
            self.notice = Some(
                self.t("実行中の一括編集はありません", "No bulk edit is running")
                    .into(),
            );
        }
        cx.notify();
    }

    pub(super) fn describe_bulk_outcome(&self, outcome: BulkOutcome) -> String {
        let japanese = self.language == Language::Japanese;
        // Phase 8-8-6-R1: the job's name (a bulk edit, a large undo or redo).
        let name = |kind: BulkKind| match (kind, japanese) {
            (BulkKind::Undo, true) => "元に戻す操作",
            (BulkKind::Undo, false) => "Undo",
            (BulkKind::Redo, true) => "やり直す操作",
            (BulkKind::Redo, false) => "Redo",
            (BulkKind::Edit | BulkKind::ReplaceAll, true) => "一括編集",
            (BulkKind::Edit | BulkKind::ReplaceAll, false) => "Bulk edit",
        };
        match outcome {
            BulkOutcome::Applied {
                kind: kind @ (BulkKind::Undo | BulkKind::Redo),
                millis,
                ..
            } => match (kind, japanese) {
                (BulkKind::Undo, true) => format!("元に戻しました（{millis} ms）"),
                (BulkKind::Undo, false) => format!("Undone ({millis} ms)"),
                (_, true) => format!("やり直しました（{millis} ms）"),
                (_, false) => format!("Redone ({millis} ms)"),
            },
            BulkOutcome::Applied {
                count,
                changed,
                millis,
                ..
            } => match (count, changed, japanese) {
                (_, false, true) => "変更する箇所はありませんでした".to_owned(),
                (_, false, false) => "Nothing to change".to_owned(),
                (Some(n), true, true) => format!("{n} か所を変更しました（{millis} ms）"),
                (Some(n), true, false) => format!("Changed {n} places ({millis} ms)"),
                (None, true, true) => format!("一括編集を適用しました（{millis} ms）"),
                (None, true, false) => format!("Bulk edit applied ({millis} ms)"),
            },
            BulkOutcome::Cancelled(kind) => {
                if japanese {
                    format!("{}を取り消しました。文書は変更していません", name(kind))
                } else {
                    format!("{} cancelled. The document is unchanged", name(kind))
                }
            }
            BulkOutcome::Discarded(kind, reason) => {
                let (ja, en) = match reason {
                    DiscardReason::TabSwitched => (
                        "タブを切り替えたため{}を適用しませんでした。文書は変更していません",
                        "{} not applied: the tab was switched. The document is unchanged",
                    ),
                    DiscardReason::Edited => (
                        "処理中に文書が変更されたため{}を適用しませんでした",
                        "{} not applied: the document changed meanwhile",
                    ),
                    DiscardReason::ReadOnly => (
                        "文書が読み取り専用になったため{}を適用しませんでした",
                        "{} not applied: the document became read-only",
                    ),
                    DiscardReason::Composing => (
                        "入力中の文字列があるため{}を適用しませんでした",
                        "{} not applied: text is being composed",
                    ),
                };
                if japanese { ja } else { en }.replacen("{}", name(kind), 1)
            }
            BulkOutcome::Failed(kind, error) => {
                let detail = super::files::describe_error(&error, self.language);
                if japanese {
                    format!("{}を完了できませんでした：{detail}", name(kind))
                } else {
                    format!("{} did not complete: {detail}", name(kind))
                }
            }
        }
    }

    /// After a background bulk edit ends, search results and the completion popup are stale.
    pub(super) fn invalidate_search_after_bulk(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.panels.replace_coord.invalidate();
        self.panels.completion = None;
        if self.panels.show_find {
            self.schedule_search_highlights(window, cx);
        }
    }
}
