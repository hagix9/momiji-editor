// SPDX-License-Identifier: Apache-2.0

use std::future::Future;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use gpui::{App, BackgroundExecutor, PathPromptOptions, Task};
use momiji_core::EditError;
use momiji_storage::{Conflict, Encoding, FileError, LineEndings, SaveError};

use crate::settings::Language;
use crate::{AppError, CompletedSave, OpenDocument, SaveJob};

#[derive(Debug)]
pub(super) struct DialogError;

pub(super) fn pick_open_path(
    cx: &App,
    language: Language,
) -> impl Future<Output = Result<Option<PathBuf>, DialogError>> + use<> {
    let selection = cx.prompt_for_paths(PathPromptOptions {
        files: true,
        directories: false,
        multiple: false,
        prompt: Some(label(language, "開く", "Open").into()),
    });
    async move {
        match selection
            .await
            .map_err(|_| DialogError)?
            .map_err(|_| DialogError)?
        {
            Some(mut paths) if paths.len() == 1 => Ok(paths.pop()),
            None => Ok(None),
            Some(_) => Err(DialogError),
        }
    }
}

pub(super) fn pick_directory(
    cx: &App,
    language: Language,
) -> impl Future<Output = Result<Option<PathBuf>, DialogError>> + use<> {
    let selection = cx.prompt_for_paths(PathPromptOptions {
        files: false,
        directories: true,
        multiple: false,
        prompt: Some(label(language, "検索フォルダを選択", "Choose Folder to Grep").into()),
    });
    async move {
        match selection
            .await
            .map_err(|_| DialogError)?
            .map_err(|_| DialogError)?
        {
            Some(mut paths) if paths.len() == 1 => Ok(paths.pop()),
            None => Ok(None),
            Some(_) => Err(DialogError),
        }
    }
}

pub(super) fn pick_save_path(
    cx: &App,
    previous: Option<&Path>,
    language: Language,
) -> impl Future<Output = Result<Option<PathBuf>, DialogError>> + use<> {
    let home = super::user_dirs::home_dir();
    let initial_directory = previous
        .and_then(Path::parent)
        .or(home.as_deref())
        .filter(|path| path.is_absolute())
        .unwrap_or(Path::new("/"));
    let filename = previous
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .unwrap_or(label(language, "名称未設定.txt", "Untitled.txt"));
    let selection = cx.prompt_for_new_path(initial_directory, Some(filename));
    async move {
        selection
            .await
            .map_err(|_| DialogError)?
            .map_err(|_| DialogError)
    }
}

pub(super) fn load(
    executor: &BackgroundExecutor,
    path: PathBuf,
    encoding: Option<Encoding>,
) -> Task<Result<OpenDocument, AppError>> {
    executor.spawn(async move {
        #[cfg(feature = "gui-test")]
        super::p10_4_harness::wait_at_read_gate(&path);
        OpenDocument::load(path, encoding).map(OpenDocument::prepared)
    })
}

#[allow(dead_code)]
pub(super) fn save(executor: &BackgroundExecutor, job: SaveJob) -> Task<CompletedSave> {
    executor.spawn(async move { job.run() })
}

pub(super) fn dialog_error(language: Language) -> &'static str {
    label(
        language,
        "ファイル選択の結果を取得できませんでした。選択をやり直してください。",
        "The file selection could not be read. Choose the file again.",
    )
}

/// R8-FC FC-01: text for temporaries Momiji left in place because it could
/// not remove them safely (network volumes and file systems without a safe
/// removal). Drains the storage report; `None` when there is nothing.
pub(super) fn kept_temporaries_text(language: Language) -> Option<String> {
    let (paths, more) = momiji_storage::take_kept_temporaries();
    kept_temporaries_message(&paths, more, language)
}

pub(super) fn kept_temporaries_message(
    paths: &[(std::path::PathBuf, momiji_storage::KeptKind)],
    more: usize,
    language: Language,
) -> Option<String> {
    use momiji_storage::KeptKind;
    if paths.is_empty() && more == 0 {
        return None;
    }
    const SHOWN: usize = 3;
    let names: Vec<String> = paths
        .iter()
        .take(SHOWN)
        .map(|(p, _)| {
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let dir = p
                .parent()
                .map(|d| d.display().to_string())
                .unwrap_or_default();
            match language {
                Language::Japanese => format!("「{name}」（フォルダ: {dir}）"),
                Language::English => format!("\"{name}\" (folder: {dir})"),
            }
        })
        .collect();
    let rest = paths.len().saturating_sub(SHOWN) + more;
    let previous = paths.iter().any(|(_, k)| *k == KeptKind::PreviousContent);
    let unidentified = paths.iter().any(|(_, k)| *k == KeptKind::Unidentified);
    let probe = paths.iter().any(|(_, k)| *k == KeptKind::Probe);
    Some(match language {
        Language::Japanese => {
            let mut s = format!(
                "安全に削除できなかったため、削除せずに残したものがあります: {}",
                names.join("、")
            );
            if rest > 0 {
                s.push_str(&format!(" ほか {rest} 件"));
            }
            s.push('。');
            if previous {
                s.push_str("保存前の内容が入っているものがあります（保存は完了しています）。");
            }
            if unidentified {
                s.push_str("Momijiが作成したものと確認できなかった項目があります。他の人のものの可能性があるため、確認せずに削除しないでください。");
            }
            if probe {
                s.push_str("権限確認用の空の一時ファイルがあります（保存の成否とは無関係です）。");
            }
            s.push_str("内容を確認し、不要と確認できたものだけ手動で削除してください。");
            s
        }
        Language::English => {
            let mut s = format!(
                "Some items could not be removed safely and were left in place: {}",
                names.join(", ")
            );
            if rest > 0 {
                s.push_str(&format!(" and {rest} more"));
            }
            s.push('.');
            if previous {
                s.push_str(
                    " Some hold the content from before the save (the save itself completed).",
                );
            }
            if unidentified {
                s.push_str(" Some could not be confirmed as created by Momiji and may belong to someone else; do not delete them without checking.");
            }
            if probe {
                s.push_str(" One is an empty permission-check temporary file (unrelated to whether the save succeeded).");
            }
            s.push_str(
                " Check their contents and delete only what you have confirmed is not needed.",
            );
            s
        }
    })
}

/// Phase 8-6-NAS-FREEZE: Momiji supports documents on local disks only.
pub(super) const NETWORK_LOCATION_JA: &str = concat!(
    "ネットワーク上の場所（NAS など）にある文書は開いたり保存したりできません。",
    crate::os_words::file_manager!(ja),
    " でローカルのフォルダにコピーしてから開いてください。編集中の内容は保持しています。必要ならローカルのフォルダに別名で保存してください。"
);
pub(super) const NETWORK_LOCATION_EN: &str = concat!(
    "Documents on a network location (such as a NAS) cannot be opened or saved. Copy the file to a local folder in ",
    crate::os_words::file_manager!(en),
    " and open it from there. Your edits are preserved; use Save As to a local folder if needed."
);

pub(super) fn describe_error(error: &AppError, language: Language) -> &'static str {
    let (ja, en) = match error {
        AppError::Storage(FileError::Io(error))
        | AppError::Save(SaveError::Failed { error, .. })
            if error.kind() == ErrorKind::PermissionDenied =>
        {
            (
                "アクセスが許可されていません。場所を選び直してください。",
                "Access was denied. Choose the location again.",
            )
        }
        // Phase 8-6-NAS-FREEZE: documents on network shares are not supported.
        AppError::Storage(FileError::Conflict(Conflict::NetworkLocation))
        | AppError::Save(SaveError::Conflict(Conflict::NetworkLocation)) => {
            (NETWORK_LOCATION_JA, NETWORK_LOCATION_EN)
        }
        AppError::Storage(FileError::TooLarge { .. }) => (
            "編集可能なファイルサイズの上限を超えています。",
            "This file is too large for editable mode.",
        ),
        AppError::Save(SaveError::Conflict(Conflict::ExistingTarget)) => (
            "その名前はすでに使われています。別の名前を選んでください。",
            "That name is already in use. Choose a new name.",
        ),
        // Phase 9-2: what is behind these errors on Windows, and what to do.
        AppError::Storage(FileError::Conflict(Conflict::UnsafePath))
        | AppError::Save(SaveError::Conflict(Conflict::UnsafePath))
            if cfg!(windows) =>
        {
            (
                "リンク（シンボリックリンク・ジャンクション・ハードリンク）を通るファイルは、安全に保存できないため開きません。リンク先の実ファイルを選んでください。",
                "Files reached through a link (symbolic link, junction or hard link) are not opened because they cannot be saved safely. Choose the actual file.",
            )
        }
        AppError::Save(SaveError::UnsupportedReplacement) if cfg!(windows) => (
            "保存しませんでした。NTFS のドライブに保存してください（FAT32・exFAT などでは元の内容を守れません）。",
            "Not saved. Save to an NTFS drive (FAT32, exFAT and so on cannot keep the old content safe).",
        ),
        AppError::Save(SaveError::Conflict(Conflict::UnsupportedAttributes)) if cfg!(windows) => (
            "保存しませんでした。別の名前で保存してください（読み取り専用・暗号化などの属性を保てません）。",
            "Not saved. Use Save As (read-only, encryption or access rights cannot be kept).",
        ),
        AppError::Storage(FileError::Io(error))
        | AppError::Save(SaveError::Failed { error, .. })
            if cfg!(windows) && matches!(error.raw_os_error(), Some(32 | 33)) =>
        {
            (
                "ほかのプログラムが使用中です。そちらで閉じてから、もう一度実行してください。",
                "Another program is using this file. Close it there and try again.",
            )
        }
        AppError::Storage(FileError::Io(error))
            if cfg!(windows)
                && matches!(
                    error.raw_os_error(),
                    Some(362 | 389 | 390 | 395 | 396 | 397 | 398 | 404)
                ) =>
        {
            (
                "オンライン上にだけあるファイルを取得できませんでした。Explorer で「常にこのデバイス上に保持する」を選んでから開いてください。",
                "The file exists only online and could not be fetched. Choose \"Always keep on this device\" in Explorer, then open it.",
            )
        }
        AppError::Storage(FileError::Conflict(Conflict::UnsafePath))
        | AppError::Save(SaveError::Conflict(Conflict::UnsafePath)) => (
            "リンクを含む安全でないパスです。実ファイルを選び直してください。",
            "This path cannot be opened safely. Select the actual file.",
        ),
        AppError::Storage(FileError::Conflict(Conflict::MountChanged))
        | AppError::Save(SaveError::Conflict(Conflict::MountChanged)) => (
            "保存先のマウント状態が変化しました。編集中の内容は保持しています。ローカルへの別名保存を推奨します。",
            "Destination mount changed. Your edits are preserved; Save As to a local path is recommended.",
        ),
        AppError::Storage(FileError::Conflict(
            Conflict::ParentChanged | Conflict::FileChanged | Conflict::MissingTarget,
        ))
        | AppError::Save(SaveError::Conflict(
            Conflict::ParentChanged | Conflict::FileChanged | Conflict::MissingTarget,
        )) => (
            "ディスク上のファイルが変更または移動されました。編集中の内容は保持しています。",
            "The file changed or moved on disk. Your edits are preserved.",
        ),
        AppError::Save(SaveError::Conflict(Conflict::UnsupportedAttributes))
        | AppError::Save(SaveError::UnsupportedReplacement) => (
            "ファイルを安全に置換できません。別の名前で保存してください。",
            "The file cannot be replaced safely. Save under a new name.",
        ),
        AppError::Save(SaveError::Uncertain { .. }) => (
            "保存結果を確認できません。ディスク上のファイルと復旧用のコピーを確認してください。",
            "The save result is uncertain. Inspect the disk file and any recovery copy.",
        ),
        AppError::Edit(EditError::SizeLimit) => (
            "変更が大きすぎて元に戻せなくなるため、実行しませんでした。文書は変更していません。",
            "Not run: the change is too large to undo. The document is unchanged.",
        ),
        AppError::Edit(EditError::ReadOnly) => (
            "この文書は読み取り専用です。元ファイルを保全しています。",
            "This document is read-only. The original file is preserved.",
        ),
        AppError::Codec(_) => (
            "選択した文字コードではこの変更を保存できません。編集中の内容は保持しています。",
            "This change cannot be saved with the selected encoding. Your edits are preserved.",
        ),
        AppError::ReloadWouldDiscardChanges => (
            "編集中の変更があるため読み直せません。先に保存してください。",
            "This document has pending edits. Save them before reopening.",
        ),
        AppError::ReloadTargetMismatch => (
            "選んだファイルが現在の文書と一致しません。",
            "The chosen file does not match the current document.",
        ),
        AppError::SaveInProgress => ("保存中です。", "A save is already in progress."),
        AppError::CopyCommitInProgress => (
            "安全コピーのコミット処理中のためこのファイルへの操作を一時的に保護しました。完了後に再試行してください。",
            "Operation temporarily blocked while safe folder copy is committing to this file; retry shortly.",
        ),
        AppError::FilesOpening => (super::startup_input::WAIT_JA, super::startup_input::WAIT_EN),
        AppError::BulkEditBusy => (
            concat!(
                "別の大きな編集（一括編集・すべて置換・大きな取り消し／やり直し）を実行中です。完了するか、取り消し（",
                crate::os_words::main_key!(),
                ". または「置換中止」）が終わってから実行してください。"
            ),
            concat!(
                "Another large edit (bulk edit, Replace All, large undo or redo) is running. Wait until it finishes or its cancellation (",
                crate::os_words::main_key!(),
                ". or Cancel Replace) completes."
            ),
        ),
        AppError::Edit(EditError::Cancelled) => (
            "取り消しました。文書は変更していません。",
            "Cancelled. The document is unchanged.",
        ),
        AppError::CompositionInProgress => (
            "入力中の文字列を確定または取り消してください。",
            "Confirm or cancel the composing text first.",
        ),
        AppError::SavePathRequired => ("保存先を選択してください。", "Choose a save location."),
        AppError::Storage(_) => (
            "ファイルを開けませんでした。",
            "The file could not be opened.",
        ),
        AppError::Save(_) => (
            "保存できませんでした。編集中の内容は保持しています。",
            "The file could not be saved. Your edits are preserved.",
        ),
        _ => (
            "ファイル操作を完了できませんでした。",
            "The file operation did not complete.",
        ),
    };
    label(language, ja, en)
}

pub(super) const ENCODINGS: [Encoding; 9] = [
    Encoding::Utf8,
    Encoding::Utf8Bom,
    Encoding::Utf16Le,
    Encoding::Utf16Be,
    Encoding::ShiftJis,
    Encoding::Cp932,
    Encoding::EucJp,
    Encoding::Iso2022Jp,
    Encoding::Ascii,
];

/// Phase 8-8-1: the encodings offered by "Save with Encoding", with the BOM
/// choice made explicit for UTF-16 (UTF-8 has its own BOM entry).
pub(super) const SAVE_ENCODINGS: [(Encoding, bool); 11] = [
    (Encoding::Utf8, false),
    (Encoding::Utf8Bom, true),
    (Encoding::Utf16Le, true),
    (Encoding::Utf16Le, false),
    (Encoding::Utf16Be, true),
    (Encoding::Utf16Be, false),
    (Encoding::ShiftJis, false),
    (Encoding::Cp932, false),
    (Encoding::EucJp, false),
    (Encoding::Iso2022Jp, false),
    (Encoding::Ascii, false),
];

/// Phase 8-8-1: the encoding choosers ask in two steps (a group, then the
/// encoding), because a macOS alert lays its buttons out in one row and
/// eleven encodings made the sheet wider than the screen, so the outer
/// buttons, Cancel among them, could not be clicked. A group with a single
/// member is chosen directly.
pub(super) const fn encoding_group(encoding: Encoding) -> usize {
    match encoding {
        Encoding::Utf8 | Encoding::Utf8Bom => 0,
        Encoding::Utf16Le | Encoding::Utf16Be => 1,
        Encoding::ShiftJis | Encoding::Cp932 | Encoding::EucJp | Encoding::Iso2022Jp => 2,
        Encoding::Ascii => 3,
    }
}

/// Phase 8-8-1: the first step of the encoding choosers, in group order.
pub(super) fn encoding_group_labels(language: Language) -> [&'static str; 4] {
    [
        "UTF-8…",
        "UTF-16…",
        label(language, "日本語の文字コード…", "Japanese Encodings…"),
        "ASCII",
    ]
}

/// Phase 8-8-1: an encoding together with its BOM, as written on disk.
pub(super) fn encoding_with_bom_label(
    encoding: Encoding,
    bom: bool,
    language: Language,
) -> &'static str {
    match (encoding, bom) {
        (Encoding::Utf16Le, true) => "UTF-16 LE (BOM)",
        (Encoding::Utf16Le, false) => label(language, "UTF-16 LE (BOMなし)", "UTF-16 LE (no BOM)"),
        (Encoding::Utf16Be, true) => "UTF-16 BE (BOM)",
        (Encoding::Utf16Be, false) => label(language, "UTF-16 BE (BOMなし)", "UTF-16 BE (no BOM)"),
        (other, _) => encoding_label(other),
    }
}

/// Phase 8-8-1: an unconvertible character, named with its position, for a
/// refused save in a chosen encoding. `text` is the document being saved.
pub(super) fn describe_unconvertible(
    error: &AppError,
    text: Option<&momiji_core::Snapshot>,
    language: Language,
) -> Option<String> {
    let (encoding, byte, character, changed) = match error {
        AppError::Codec(momiji_storage::CodecError::Unrepresentable {
            encoding,
            byte,
            character,
        }) => (*encoding, *byte, *character, false),
        AppError::Codec(momiji_storage::CodecError::RoundTripMismatch {
            encoding,
            byte,
            character,
            ..
        }) => (*encoding, *byte, *character, true),
        _ => return None,
    };
    let position = text.and_then(|snapshot| {
        let mut line = 1usize;
        let mut column = 1usize;
        let mut offset = 0usize;
        for chunk in snapshot.chunks() {
            for ch in chunk.chars() {
                if offset == byte {
                    return Some((line, column));
                }
                if ch == '\n' {
                    line += 1;
                    column = 1;
                } else {
                    column += 1;
                }
                offset += ch.len_utf8();
            }
        }
        None
    });
    // Control, format (bidi, zero-width), separator and BOM code points are
    // named by code only, so the notice text is never reordered or hidden.
    let visible = !(character.is_control()
        || matches!(
            character,
            '\u{00ad}'
                | '\u{061c}'
                | '\u{180e}'
                | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{206f}'
                | '\u{feff}'
                | '\u{fff9}'..='\u{fffb}'
                | '\u{fffe}'
        ));
    let code = format!("U+{:04X}", u32::from(character));
    let name = encoding_label(encoding);
    Some(match language {
        Language::Japanese => {
            let shown = if visible {
                format!("「{character}」")
            } else {
                String::new()
            };
            let at = position.map_or(String::new(), |(l, c)| format!("{l} 行 {c} 桁の"));
            let why = if changed {
                "は保存しても同じ文字として読み戻せない"
            } else {
                "は表せない"
            };
            format!(
                "{at}文字{shown}（{code}）{why}ため、{name} で保存できません。ファイルは変更していません。編集中の内容は保持しています。"
            )
        }
        Language::English => {
            let shown = if visible {
                format!("\"{character}\" ")
            } else {
                String::new()
            };
            let at = position.map_or(String::new(), |(l, c)| format!(" at line {l}, column {c}"));
            let why = if changed {
                "would not read back as the same character"
            } else {
                "cannot be written"
            };
            format!(
                "The character {shown}({code}){at} {why} in {name}, so the document was not saved in {name}. The file is unchanged and your edits are preserved."
            )
        }
    })
}

pub(super) const fn encoding_label(encoding: Encoding) -> &'static str {
    match encoding {
        Encoding::Utf8 => "UTF-8",
        Encoding::Utf8Bom => "UTF-8 BOM",
        Encoding::Utf16Le => "UTF-16 LE",
        Encoding::Utf16Be => "UTF-16 BE",
        Encoding::ShiftJis => "Shift_JIS",
        Encoding::Cp932 => "CP932",
        Encoding::EucJp => "EUC-JP",
        Encoding::Iso2022Jp => "ISO-2022-JP",
        Encoding::Ascii => "ASCII",
    }
}

pub(super) fn newline_label(endings: LineEndings, language: Language) -> &'static str {
    if endings.is_mixed() {
        label(language, "混在", "Mixed")
    } else if endings.lf > 0 {
        "LF"
    } else if endings.crlf > 0 {
        "CRLF"
    } else if endings.cr > 0 {
        "CR"
    } else {
        label(language, "なし", "None")
    }
}

fn label(language: Language, ja: &'static str, en: &'static str) -> &'static str {
    match language {
        Language::Japanese => ja,
        Language::English => en,
    }
}

#[cfg(test)]
mod r6c_hint_tests {
    use super::*;

    #[test]
    fn nas_freeze_network_location_message_is_bilingual() {
        let open = AppError::Storage(FileError::Conflict(Conflict::NetworkLocation));
        let save = AppError::Save(SaveError::Conflict(Conflict::NetworkLocation));
        for e in [&open, &save] {
            let ja = describe_error(e, Language::Japanese);
            let en = describe_error(e, Language::English);
            assert!(ja.contains("ネットワーク") && ja.contains("ローカル"));
            assert!(en.contains("network location") && en.contains("local folder"));
            assert!(!ja.contains("NAS専用接続") && !en.contains("direct NAS"));
        }
    }

    #[test]
    fn fc01_kept_temporaries_message_is_bilingual_and_bounded() {
        use momiji_storage::KeptKind;
        assert!(kept_temporaries_message(&[], 0, Language::Japanese).is_none());
        let paths: Vec<(std::path::PathBuf, KeptKind)> = (0..5)
            .map(|i| {
                (
                    std::path::PathBuf::from(format!("/share/dir/.momiji-save-{i}")),
                    KeptKind::Temporary,
                )
            })
            .collect();
        let ja = kept_temporaries_message(&paths, 2, Language::Japanese).unwrap();
        assert!(ja.contains("削除せずに残した"));
        assert!(ja.contains(".momiji-save-0") && ja.contains("/share/dir"));
        assert!(!ja.contains(".momiji-save-3"));
        assert!(ja.contains("ほか 4 件"));
        assert!(!ja.contains("保存前の内容") && !ja.contains("他の人のもの"));
        let en = kept_temporaries_message(&paths[..1], 0, Language::English).unwrap();
        assert!(en.contains("left in place") && en.contains(".momiji-save-0"));
        assert!(!en.contains("more") && !en.contains("before the save"));
        let mixed = vec![
            (
                std::path::PathBuf::from("/s/.momiji-save-a"),
                KeptKind::PreviousContent,
            ),
            (
                std::path::PathBuf::from("/s/.momiji-rm-b"),
                KeptKind::Unidentified,
            ),
        ];
        let ja = kept_temporaries_message(&mixed, 0, Language::Japanese).unwrap();
        assert!(ja.contains("保存前の内容") && ja.contains("他の人のもの"));
        let en = kept_temporaries_message(&mixed, 0, Language::English).unwrap();
        assert!(en.contains("before the save") && en.contains("someone else"));
    }
}

#[cfg(test)]
mod p8_8_1_save_encoding_message_tests {
    use super::*;

    #[test]
    fn unconvertible_character_is_named_with_line_and_column() {
        let document = momiji_core::Document::new("一行目\n二行😀目\n");
        let snapshot = document.snapshot();
        let byte = "一行目\n二行".len();
        let error = AppError::Codec(momiji_storage::CodecError::Unrepresentable {
            encoding: Encoding::ShiftJis,
            byte,
            character: '😀',
        });
        let ja = describe_unconvertible(&error, Some(&snapshot), Language::Japanese).unwrap();
        assert!(ja.contains("2 行 3 桁") && ja.contains("U+1F600") && ja.contains("Shift_JIS"));
        assert!(ja.contains("変更していません") && ja.contains("保持"));
        let en = describe_unconvertible(&error, Some(&snapshot), Language::English).unwrap();
        assert!(en.contains("line 2, column 3") && en.contains("U+1F600"));
        // English text quotes the character with English quotation marks.
        assert!(en.contains("\"😀\" (U+1F600)") && !en.contains('「'));
        assert!(en.contains("unchanged") && en.contains("preserved"));
        // Without the saved revision, no position is claimed.
        let ja = describe_unconvertible(&error, None, Language::Japanese).unwrap();
        assert!(!ja.contains("行 ") && ja.contains("U+1F600"));
    }

    #[test]
    fn round_trip_mismatch_and_other_errors() {
        let error = AppError::Codec(momiji_storage::CodecError::RoundTripMismatch {
            encoding: Encoding::Utf16Le,
            byte: 0,
            character: '\u{feff}',
            decoded: None,
        });
        let ja = describe_unconvertible(&error, None, Language::Japanese).unwrap();
        assert!(ja.contains("U+FEFF") && ja.contains("読み戻せない") && !ja.contains('「'));
        let en = describe_unconvertible(&error, None, Language::English).unwrap();
        assert!(en.contains("would not read back"));
        // A bidi override is named by code only, never embedded in the text.
        let error = AppError::Codec(momiji_storage::CodecError::Unrepresentable {
            encoding: Encoding::Ascii,
            byte: 0,
            character: '\u{202e}',
        });
        for language in [Language::Japanese, Language::English] {
            let text = describe_unconvertible(&error, None, language).unwrap();
            assert!(text.contains("U+202E") && !text.contains('\u{202e}'));
        }
        assert!(
            describe_unconvertible(&AppError::SaveInProgress, None, Language::English).is_none()
        );
    }

    #[test]
    fn encoding_groups_cover_every_choice_with_few_buttons() {
        // Every group is reachable and small enough for one alert row.
        for language in [Language::Japanese, Language::English] {
            assert_eq!(encoding_group_labels(language).len(), 4);
        }
        for group in 0..4 {
            let save = SAVE_ENCODINGS
                .iter()
                .filter(|(e, _)| encoding_group(*e) == group)
                .count();
            let reopen = ENCODINGS
                .iter()
                .filter(|e| encoding_group(**e) == group)
                .count();
            assert!((1..=4).contains(&save), "group {group}: {save}");
            assert!((1..=4).contains(&reopen), "group {group}: {reopen}");
        }
    }

    #[test]
    fn save_encoding_labels_distinguish_utf16_bom() {
        let labels: Vec<_> = SAVE_ENCODINGS
            .iter()
            .map(|&(e, b)| encoding_with_bom_label(e, b, Language::Japanese))
            .collect();
        let unique: std::collections::BTreeSet<_> = labels.iter().collect();
        assert_eq!(unique.len(), SAVE_ENCODINGS.len());
        assert!(labels.contains(&"UTF-16 LE (BOMなし)"));
        for &(e, b) in &SAVE_ENCODINGS {
            assert_eq!(crate::SaveEncoding::new(e, b).bom, b);
        }
    }
}
