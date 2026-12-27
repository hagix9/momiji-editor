// SPDX-License-Identifier: Apache-2.0

//! Phase 9-2 (P91-IA-01): what a save that was cut off can leave behind, and how the user gets
//! out of it. Nothing is removed without an answer, and never a file that holds the only copy of
//! a text.

use std::path::{Path, PathBuf};

use gpui::{Context, PromptLevel, Window};
use momiji_storage::{Conflict, FileError};

use super::Shell;
use crate::AppError;

/// Leftovers opened by one answer.
const SHOWN: usize = 3;

fn name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

impl Shell {
    /// Reports why `path` was not opened. A file that only has the extra name of a save that was
    /// cut off gets a way out instead of a refusal.
    pub(super) fn report_open_failure(
        &mut self,
        error: AppError,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let linked = matches!(
            error,
            AppError::Storage(FileError::Conflict(Conflict::UnsafePath))
        );
        self.report(error, cx);
        self.startup_failure(Some(&path));
        if !cfg!(windows) || !linked {
            return;
        }
        let background = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            let look = path.clone();
            let extra = background
                .spawn(async move { momiji_storage::interrupted_save_name(&look) })
                .await;
            let Ok(Some(extra)) = extra else { return };
            let answer = weak.update_in(cx, |s, w, cx| {
                if s.prompting {
                    return None;
                }
                s.prompting = true;
                s.notice = None;
                let detail = match s.language {
                    super::Language::Japanese => format!(
                        "「{}」は、前回の保存が途中で止まったため、「{}」という余分な名前が付いたままです。\n\n中身は 1 つだけで、失われていません。保存前の内容です。余分な名前だけを取り除いても、ファイルと中身はそのまま残ります。",
                        name(&path), name(&extra)
                    ),
                    super::Language::English => format!(
                        "\"{}\" still has the extra name \"{}\" because the last save was cut off.\n\nThere is only one content and it is not lost: it is the one before that save. Removing the extra name keeps the file and its content.",
                        name(&path), name(&extra)
                    ),
                };
                Some(w.prompt(
                    PromptLevel::Warning,
                    s.t("前回の保存が途中で止まっています", "The last save was cut off"),
                    Some(&detail),
                    &[
                        s.t("余分な名前を取り除いて開く", "Remove the Extra Name and Open"),
                        s.t("中身だけを新しい文書で開く", "Open the Content as a New Document"),
                        s.t("キャンセル", "Cancel"),
                    ],
                    cx,
                ))
            });
            let Ok(Some(answer)) = answer else { return };
            let answer = answer.await;
            let _ = weak.update_in(cx, |s, _, cx| {
                s.prompting = false;
                cx.notify();
            });
            match answer {
                Ok(0) => {
                    let own = path.clone();
                    let removed = background
                        .spawn(async move { momiji_storage::remove_interrupted_save_name(&own) })
                        .await;
                    let _ = weak.update_in(cx, |s, w, cx| {
                        if matches!(removed, Ok(true)) && s.any_ime_composing(cx) {
                            s.open_queue.push_back(path); // Opened when the composition ends.
                        } else if matches!(removed, Ok(true)) {
                            s.open_path_dedup(path, w, cx);
                        } else {
                            s.leftover_failed(cx);
                        }
                    });
                }
                Ok(1) => {
                    let own = path.clone();
                    let text = background.spawn(async move { read_content(&own) }).await;
                    let _ = weak.update_in(cx, |s, w, cx| match text {
                        // A new tab would throw the text being composed away.
                        Ok(_) if s.refuse_while_composing(cx) => {}
                        Ok(content) => {
                            s.add_document(s.t("無題", "Untitled").into(), &content.text, w, cx);
                            s.notice = Some(
                                if content.was_utf8 {
                                    s.t(
                                        "中身を新しい文書に入れました。元のファイルは変更していません",
                                        "The content is in a new document; the file is unchanged",
                                    )
                                } else {
                                    s.t(
                                        "中身を新しい文書に入れました。元のファイルは変更していません。新しい文書は UTF-8 で保存されます",
                                        "The content is in a new document, which is saved as UTF-8; the file is unchanged",
                                    )
                                }
                                .into(),
                            );
                            cx.notify();
                        }
                        Err(NoContent::Changed) => s.leftover_failed(cx),
                        Err(NoContent::Unclear) => {
                            s.notice = Some(
                                s.t(
                                    "文字コードを決められないため、中身を取り出しませんでした。何も変更していません。もう一度開いて「余分な名前を取り除いて開く」を選ぶと、文字コードを選べます",
                                    "The content was not taken: its encoding is not clear. Nothing was changed. Open the file again and choose \"Remove the Extra Name and Open\"; then you can choose the encoding",
                                )
                                .into(),
                            );
                            cx.notify();
                        }
                        Err(NoContent::Refused(error)) => s.report(error, cx),
                    });
                }
                _ => {}
            }
        })
        .detach();
    }

    fn leftover_failed(&mut self, cx: &mut Context<Self>) {
        self.notice = Some(
            self.t(
                "ファイルの状態が変わったか、使用中のため、何も変更しませんでした。もう一度開いてください",
                "Nothing was changed: the file changed meanwhile or is in use. Open it again",
            )
            .into(),
        );
        cx.notify();
    }

    /// Once per folder and run: files that a save which was cut off left beside an opened one.
    pub(super) fn look_for_leftover_saves(
        &mut self,
        opened: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(folder) = opened.parent().filter(|_| cfg!(windows)) else {
            return;
        };
        if self.isolated || !self.leftovers_seen.insert(folder.to_path_buf()) {
            return;
        }
        let folder = folder.to_path_buf();
        let background = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            let look = folder.clone();
            let found = background
                .spawn(async move {
                    let look = || momiji_storage::leftover_saves(&look, 100).unwrap_or_default();
                    let mut found = look();
                    if !found.is_empty() {
                        // Not the last moment of a save that is just finishing.
                        std::thread::sleep(std::time::Duration::from_millis(700));
                        let still = look();
                        found.retain(|path| still.contains(path));
                    }
                    found
                })
                .await;
            if found.is_empty() {
                return;
            }
            let answer = weak.update_in(cx, |s, w, cx| {
                if s.prompting {
                    // Asked again with the next file of this folder.
                    s.leftovers_seen.remove(&folder);
                    return None;
                }
                s.prompting = true;
                let names: Vec<_> = found.iter().take(SHOWN).map(|p| name(p)).collect();
                let (count, names, place) = (found.len(), names.join("\n"), folder.display());
                let detail = match s.language {
                    super::Language::Japanese => format!(
                        "保存の途中で止まった時のファイルが {count} 個あります（フォルダ: {place}）。\n{names}\n\n保存前か保存後の内容が入っています。書きかけのこともあります。Momiji は自動では削除しません。内容を確かめて、必要なら別の名前で保存し、不要なら Explorer で削除してください。"
                    ),
                    super::Language::English => format!(
                        "{count} file(s) are left from a save that was cut off (folder: {place}).\n{names}\n\nThey hold the content before or after that save, possibly incomplete. Momiji never deletes them by itself. Check the content, use Save As if you need it, and delete them in Explorer if you do not."
                    ),
                };
                Some(w.prompt(
                    PromptLevel::Info,
                    s.t("保存の途中で残ったファイルがあります", "Files left from an interrupted save"),
                    Some(&detail),
                    &[s.t("開いて確認する", "Open and Check"), s.t("そのまま残す", "Leave Them")],
                    cx,
                ))
            });
            let Ok(Some(answer)) = answer else { return };
            let open = matches!(answer.await, Ok(0));
            let _ = weak.update_in(cx, |s, _, cx| {
                s.prompting = false;
                if open {
                    s.enqueue_open_paths(found.into_iter().take(SHOWN).collect());
                }
                cx.notify();
            });
        })
        .detach();
    }
}

struct Content {
    text: String,
    was_utf8: bool,
}

enum NoContent {
    /// Not in the state of a cut-off save any more, or exchanged while it was read.
    Changed,
    /// Invalid bytes, or more than one encoding reads them: never guessed.
    Unclear,
    Refused(AppError),
}

/// The content by the way every file is opened: same limits, same checks of the place.
fn read_content(path: &Path) -> Result<Content, NoContent> {
    let most = momiji_storage::DEFAULT_MAX_EDITABLE_BYTES;
    let decoded =
        momiji_storage::read_interrupted_save(path, most).map_err(|error| match error {
            FileError::Conflict(Conflict::NetworkLocation) => NoContent::Refused(error.into()),
            FileError::Conflict(_) => NoContent::Changed,
            error => NoContent::Refused(error.into()),
        })?;
    if decoded.is_read_only() {
        return Err(NoContent::Unclear);
    }
    Ok(Content {
        was_utf8: matches!(
            decoded.encoding(),
            momiji_storage::Encoding::Utf8 | momiji_storage::Encoding::Ascii
        ),
        text: decoded.text().into_owned(),
    })
}
