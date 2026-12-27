//! Phase 8-6-NAS-FREEZE: read-only view of the record of files that saves of
//! the frozen NAS feature may have left on a network share
//! ([`momiji_storage::kept_ledger`], written by R8-FC-R1/R2 builds).
//!
//! Nothing writes records any more. The record folder (local disk, under the
//! user data directory) is read on a background thread; the GUI thread never
//! touches it, and no recorded file (on the share) is opened, checked,
//! moved or deleted. At start-up the user is told when records exist;
//! ［ファイル］>［残したファイルの記録（閲覧のみ）…］ lists them. The records
//! themselves are never changed or removed by Momiji: once the files have
//! been checked in Finder, the user may delete the record folder by hand
//! (its location is shown in the list).

use crate::os_words::file_manager;
use gpui::{Context, PromptLevel, SharedString, Window};
use momiji_storage::KeptKind;
use momiji_storage::kept_ledger::{self, KeptLedgerView, KeptRecord, KeptRecordState};

use super::Shell;
use crate::settings::Language;

/// Folder (under the user data directory) that holds the old records.
pub(super) const LEDGER_DIR_NAME: &str = "nas-kept-files";
/// Records listed in the dialog; the rest are counted.
const SHOWN: usize = 10;

fn label(r: &KeptRecord, language: Language) -> &'static str {
    match (r.state, language) {
        (KeptRecordState::InFlight, Language::Japanese) => {
            "保存の途中で終了（保存結果は不明。内容を確認してください）"
        }
        (KeptRecordState::InFlight, Language::English) => {
            "Momiji ended during the save (result unknown; check the contents)"
        }
        (KeptRecordState::Uncertain, Language::Japanese) => {
            "保存結果を確認できなかったもの（新しい内容か保存前の内容の可能性）"
        }
        (KeptRecordState::Uncertain, Language::English) => {
            "Save result could not be confirmed (may hold the new or the previous content)"
        }
        (KeptRecordState::Kept(KeptKind::Temporary), Language::Japanese) => {
            "完了しなかった保存・コピーの一時ファイル（その保存・コピーは失敗・中止）"
        }
        (KeptRecordState::Kept(KeptKind::Temporary), Language::English) => {
            "Temporary file of a save or copy that did not complete (it failed or stopped)"
        }
        (KeptRecordState::Kept(KeptKind::Probe), Language::Japanese) => {
            "権限確認用の空の一時ファイル（保存の成否とは無関係）"
        }
        (KeptRecordState::Kept(KeptKind::Probe), Language::English) => {
            "Empty permission-check temporary file (unrelated to the save's result)"
        }
        (KeptRecordState::Kept(KeptKind::PreviousContent), Language::Japanese) => {
            "保存前の内容（保存は完了）"
        }
        (KeptRecordState::Kept(KeptKind::PreviousContent), Language::English) => {
            "Content from before the save (the save completed)"
        }
        (KeptRecordState::Kept(KeptKind::Unidentified), Language::Japanese) => {
            "Momijiが作成したと確認できないもの（他の人のものの可能性）"
        }
        (KeptRecordState::Kept(KeptKind::Unidentified), Language::English) => {
            "Not confirmed as created by Momiji (may belong to someone else)"
        }
    }
}

/// The record folder exists but could not be read safely.
pub(super) fn unavailable_notice(language: Language) -> &'static str {
    match language {
        Language::Japanese => {
            concat!(
                "以前のNAS機能で残したファイルの記録を安全に読めませんでした（記録フォルダが安全な状態ではありません）。NASなどに残ったファイルがあるかどうかは",
                crate::os_words::file_manager!(ja),
                "で確認してください"
            )
        }
        Language::English => {
            concat!(
                "The record of files left on shares by the former NAS feature could not be read safely (its folder is not in a safe state). Check the shares in ",
                crate::os_words::file_manager!(en),
                " for files left in place"
            )
        }
    }
}

/// One-line start-up notice, `None` when there is nothing to report.
pub(super) fn startup_notice(view: &KeptLedgerView, language: Language) -> Option<String> {
    if view.unavailable {
        return Some(unavailable_notice(language).to_owned());
    }
    let n = view.records.len() as u64 + view.overflow;
    if n == 0 && view.unreadable == 0 {
        return None;
    }
    Some(match language {
        Language::Japanese if n == 0 => format!(
            "以前のNAS機能で残したファイルの記録のうち読めないものが {} 件あります（共有上のファイルには何もしていません）",
            view.unreadable
        ),
        Language::English if n == 0 => format!(
            "{} record(s) of files left in place by the former NAS feature could not be read (nothing was done to any file on the share)",
            view.unreadable
        ),
        Language::Japanese => format!(
            "以前のNAS機能でNASなどに削除せずに残したファイルの記録が {n} 件あります（［ファイル］>［残したファイルの記録（閲覧のみ）…］で場所を確認できます。Momijiは自動で削除しません）"
        ),
        Language::English => format!(
            "{n} record(s) of files left in place on shares by the former NAS feature (see File > Files Left in Place (View Only)…; Momiji never deletes them)"
        ),
    })
}

/// Text of the records dialog. `folder` is the record folder shown for a
/// manual clean-up.
pub(super) fn records_text(view: &KeptLedgerView, folder: &str, language: Language) -> String {
    if view.unavailable {
        return unavailable_notice(language).to_owned();
    }
    let list: Vec<&KeptRecord> = view.records.iter().collect();
    let mut lines = Vec::new();
    for r in list.iter().take(SHOWN) {
        let name = r
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let dir = r
            .path
            .parent()
            .map(|d| d.display().to_string())
            .unwrap_or_default();
        lines.push(match language {
            Language::Japanese => {
                format!("・{}: 「{name}」（フォルダ: {dir}）", label(r, language))
            }
            Language::English => format!("• {}: \"{name}\" (folder: {dir})", label(r, language)),
        });
    }
    let total = list.len() as u64 + view.overflow;
    let rest = list.len().saturating_sub(SHOWN) as u64 + view.overflow;
    let mut s = match language {
        Language::Japanese if total == 0 => {
            "削除せずに残したファイルの記録はありません。".to_owned()
        }
        Language::English if total == 0 => {
            "There are no records of files left in place.".to_owned()
        }
        Language::Japanese => format!(
            "以前のNAS機能で削除せずに残したファイルの記録: {total} 件\n\n{}",
            lines.join("\n")
        ),
        Language::English => format!(
            "Records of files left in place by the former NAS feature: {total}\n\n{}",
            lines.join("\n")
        ),
    };
    match language {
        Language::Japanese => {
            if rest > 0 {
                s.push_str(&format!("\nほか {rest} 件"));
            }
            if view.unreadable > 0 {
                s.push_str(&format!(
                    "\n読めない記録が {} 件あります（共有上のファイルには何もしていません）。",
                    view.unreadable
                ));
            }
            if total > 0 {
                s.push_str(&format!("\n\nNAS専用機能は開発を凍結しました。Momijiはこれらのファイルを自動で削除・移動せず、記録も変更しません。記録は場所の目安です。ファイルがすでに移動・削除されていることや、同じ名前で別のファイルが置かれていることがあります。{fm}で内容を確認し、必要な内容をローカルに保存してから、不要と確認できたものだけ手動で削除してください。確認が終わったら、記録フォルダ「{folder}」も{fm}で削除できます。", fm = file_manager!(ja)));
            }
        }
        Language::English => {
            if rest > 0 {
                s.push_str(&format!("\nand {rest} more"));
            }
            if view.unreadable > 0 {
                s.push_str(&format!(
                    "\n{} record(s) could not be read (nothing was done to any file on the share).",
                    view.unreadable
                ));
            }
            if total > 0 {
                s.push_str(&format!("\n\nThe NAS feature is frozen. Momiji never deletes or moves these files and never changes the records. A record only tells where to look: the file may already have been moved or deleted, or another file may now have the same name. Check the contents in {fm}, keep anything you need on a local disk, and delete only what you have confirmed is not needed. When you are done, you may delete the record folder \"{folder}\" in {fm}.", fm = file_manager!(en)));
            }
        }
    }
    s
}

impl Shell {
    fn kept_records_dir() -> Option<std::path::PathBuf> {
        super::phase7_runtime::user_data_dir().map(|d| d.join(LEDGER_DIR_NAME))
    }

    /// Reads the old records (local disk, background thread, read-only) and
    /// shows the start-up notice when there are any.
    pub(super) fn start_kept_ledger(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.isolated {
            return;
        }
        let Some(dir) = Self::kept_records_dir() else {
            return;
        };
        let background = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            let view = background
                .spawn(async move { kept_ledger::load_kept_ledger_readonly(&dir) })
                .await;
            let _ = weak.update_in(cx, |s, _, cx| {
                if let Some(text) = startup_notice(&view, s.language) {
                    // Shown after the notice or save status (status bar)
                    // until the record list is opened.
                    s.kept_startup_notice = Some(SharedString::from(text));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// ［ファイル］>［残したファイルの記録（閲覧のみ）…］.
    pub(super) fn show_kept_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.prompting {
            return;
        }
        let Some(dir) = Self::kept_records_dir() else {
            return;
        };
        let folder = dir.display().to_string();
        let background = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            let view = background
                .spawn(async move { kept_ledger::load_kept_ledger_readonly(&dir) })
                .await;
            let _ = weak.update_in(cx, |s, window, cx| {
                if s.prompting {
                    return;
                }
                let text = records_text(&view, &folder, s.language);
                // The user is now looking at the records: the start-up hint
                // has served its purpose (an unsafe folder keeps its notice).
                if !view.unavailable {
                    s.kept_startup_notice = None;
                }
                s.prompting = true;
                let answer = window.prompt(
                    PromptLevel::Info,
                    s.t(
                        "残したファイルの記録（閲覧のみ）",
                        "Files Left in Place (View Only)",
                    ),
                    Some(&text),
                    &[s.t("閉じる", "Close")],
                    cx,
                );
                cx.spawn_in(window, async move |weak, cx| {
                    let _ = answer.await;
                    let _ = weak.update_in(cx, |s, _, _| s.prompting = false);
                })
                .detach();
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_record_at(state: KeptRecordState, path: &str) -> KeptRecord {
        kept_ledger::test_record(std::path::PathBuf::from(path), state, 1)
    }

    #[test]
    fn nas_freeze_texts_are_read_only_bilingual_and_bounded() {
        let view = KeptLedgerView::default();
        assert!(startup_notice(&view, Language::Japanese).is_none());
        assert!(records_text(&view, "/d", Language::English).contains("no records"));
        let states = [
            KeptRecordState::InFlight,
            KeptRecordState::Uncertain,
            KeptRecordState::Kept(KeptKind::Temporary),
            KeptRecordState::Kept(KeptKind::PreviousContent),
            KeptRecordState::Kept(KeptKind::Unidentified),
            KeptRecordState::Kept(KeptKind::Probe),
        ];
        for lang in [Language::Japanese, Language::English] {
            let mut seen = std::collections::BTreeSet::new();
            for s in states {
                assert!(seen.insert(label(&test_record_at(s, "/s/x"), lang)));
            }
        }
        let mut view = KeptLedgerView::default();
        for i in 0..(SHOWN + 5) {
            view.records.push(test_record_at(
                KeptRecordState::Kept(KeptKind::PreviousContent),
                &format!("/Volumes/s/d/.momiji-save-{i}"),
            ));
        }
        view.overflow = 2;
        view.unreadable = 1;
        let ja = records_text(&view, "/data/nas-kept-files", Language::Japanese);
        assert!(ja.contains("ほか 7 件"), "{ja}");
        assert!(ja.contains("読めない記録が 1 件"));
        assert!(ja.contains("自動で削除・移動せず") && ja.contains("/data/nas-kept-files"));
        assert!(!ja.contains("記録を消去"));
        assert_eq!(ja.lines().filter(|l| l.starts_with("・")).count(), SHOWN);
        let en = records_text(&view, "/data/nas-kept-files", Language::English);
        assert!(en.contains("and 7 more") && en.contains("never changes the records"));
        assert!(!en.contains("Forget"));
        let note = startup_notice(&view, Language::English).unwrap();
        assert!(
            note.contains("17 record(s)") && note.contains("View Only"),
            "{note}"
        );
        // An unsafe folder is "unknown", never "none".
        let off = KeptLedgerView {
            unavailable: true,
            ..KeptLedgerView::default()
        };
        for lang in [Language::Japanese, Language::English] {
            let t = records_text(&off, "/d", lang);
            assert!(
                !t.contains("記録はありません") && !t.contains("no records"),
                "{t}"
            );
            assert!(startup_notice(&off, lang).is_some());
        }
        // Only unreadable records: no "0 records" notice.
        let only_bad = KeptLedgerView {
            unreadable: 2,
            ..KeptLedgerView::default()
        };
        let ja = startup_notice(&only_bad, Language::Japanese).unwrap();
        assert!(
            ja.contains("読めないものが 2 件") && !ja.contains("0 件"),
            "{ja}"
        );
    }
}
