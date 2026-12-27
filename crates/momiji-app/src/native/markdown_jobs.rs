// SPDX-License-Identifier: Apache-2.0
//! Phase 8-9-1 D5: the process-wide limits of Markdown preview background work.
//!
//! - Parses: at most [`MAX_PARSE_JOBS`] run at once in the whole process (every window), a
//!   cancelled one included until its thread returns. A request waits for its turn in FIFO
//!   order ([`Ticket`]); it is never dropped. Each tab has at most one waiting request (a new
//!   one cancels the previous, which leaves the queue), so the queue is bounded by the number
//!   of tabs. A parse is CPU-bound and bounded (`MarkdownLimits`): it never waits on a disk.
//! - Image checks: at most [`MAX_IMAGE_JOBS`] at once. They read files, which may stall, so a
//!   check that finds no free slot does not wait: the preview shows a notice and retries later
//!   (`schedule_markdown_image_retry`), and parses keep running.
//!
//! Slots and tickets are released by `Drop`, so every early return, a cancelled task and a
//! dropped future give them back.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

pub(super) const MAX_PARSE_JOBS: usize = 2;
pub(super) const MAX_IMAGE_JOBS: usize = 2;

static PARSE_LIVE: AtomicUsize = AtomicUsize::new(0);
static IMAGE_LIVE: AtomicUsize = AtomicUsize::new(0);
static PARSE_PEAK: AtomicUsize = AtomicUsize::new(0);
static IMAGE_PEAK: AtomicUsize = AtomicUsize::new(0);
static NEXT_TICKET: AtomicU64 = AtomicU64::new(1);
static WAITERS: Mutex<VecDeque<u64>> = Mutex::new(VecDeque::new());
static LINK_RESOLVING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Phase 8-9-1: at most one local link resolution at a time (process-wide). Released on drop.
pub(super) struct LinkResolution(());

impl LinkResolution {
    pub(super) fn try_start() -> Option<Self> {
        LINK_RESOLVING
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self(()))
    }
}

impl Drop for LinkResolution {
    fn drop(&mut self) {
        LINK_RESOLVING.store(false, Ordering::Release);
    }
}

/// A running job's slot; dropping it frees the slot.
pub(super) struct Slot(&'static AtomicUsize);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_take(live: &'static AtomicUsize, peak: &AtomicUsize, max: usize) -> Option<Slot> {
    let mut current = live.load(Ordering::Acquire);
    loop {
        if current >= max {
            return None;
        }
        match live.compare_exchange_weak(current, current + 1, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => {
                peak.fetch_max(current + 1, Ordering::AcqRel);
                return Some(Slot(live));
            }
            Err(seen) => current = seen,
        }
    }
}

fn waiters() -> std::sync::MutexGuard<'static, VecDeque<u64>> {
    WAITERS.lock().unwrap_or_else(|e| e.into_inner())
}

/// A parse request's place in the queue; dropping it leaves the queue.
pub(super) struct Ticket(u64);

impl Ticket {
    pub(super) fn new() -> Self {
        let id = NEXT_TICKET.fetch_add(1, Ordering::AcqRel);
        waiters().push_back(id);
        Self(id)
    }

    /// A parse slot when this request is first in line and a slot is free; the ticket is then
    /// spent (it left the queue).
    pub(super) fn try_start(&mut self) -> Option<Slot> {
        let mut queue = waiters();
        if queue.front() != Some(&self.0) {
            return None;
        }
        let slot = try_take(&PARSE_LIVE, &PARSE_PEAK, MAX_PARSE_JOBS)?;
        queue.pop_front();
        Some(slot)
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        waiters().retain(|id| *id != self.0);
    }
}

/// An image check slot, without waiting.
pub(super) fn try_image_slot() -> Option<Slot> {
    try_take(&IMAGE_LIVE, &IMAGE_PEAK, MAX_IMAGE_JOBS)
}

/// (parses running, image checks running, parse requests waiting).
#[cfg(any(test, feature = "gui-test"))]
pub(super) fn live() -> (usize, usize, usize) {
    (
        PARSE_LIVE.load(Ordering::Acquire),
        IMAGE_LIVE.load(Ordering::Acquire),
        waiters().len(),
    )
}

/// The highest number of parses and image checks that ran at once since the last reset.
#[cfg(feature = "gui-test")]
pub(super) fn peaks() -> (usize, usize) {
    (
        PARSE_PEAK.load(Ordering::Acquire),
        IMAGE_PEAK.load(Ordering::Acquire),
    )
}

#[cfg(feature = "gui-test")]
pub(super) fn reset_peaks() {
    PARSE_PEAK.store(PARSE_LIVE.load(Ordering::Acquire), Ordering::Release);
    IMAGE_PEAK.store(IMAGE_LIVE.load(Ordering::Acquire), Ordering::Release);
}

/// Phase 8-9-1 D7: the English text of a Markdown preview message. The parser, the link and
/// image checks word their reasons in Japanese; in the English UI each known phrase is
/// replaced (the dynamic parts, such as a file name or a number, are kept). A phrase without
/// a translation is shown as it is, never dropped.
pub(super) fn english(message: &str) -> String {
    const PHRASES: &[(&str, &str)] = &[
        (
            "大容量文書のため先頭 ",
            "Large document: the preview shows the first ",
        ),
        (
            " bytes までをプレビュー描画しています（元文書は変更されません）",
            " bytes (the document itself is not changed)",
        ),
        (
            "ブロック数が上限 (",
            "The preview stopped at the block limit (",
        ),
        (") に達したため以降のプレビュー描画を省略しました", ")"),
        (
            "ネスト深度が安全上限 (",
            "Nesting deeper than the safety limit (",
        ),
        (
            ") を超過したため一部要素を省略しました",
            ") is not shown in full",
        ),
        (
            "文書全体の解析が安全上限に達しました",
            "The preview reached its safety limit",
        ),
        (
            "コードブロックが安全上限を超過し一部省略されています",
            "A code block is longer than the safety limit and is shown in part",
        ),
        (
            "表の行数または列数が安全上限を超過し一部省略されています",
            "A table has more rows or columns than the safety limit and is shown in part",
        ),
        ("空のリンク先です", "The link has no target"),
        (
            "制御文字を含むリンク先を拒否しました",
            "Refused a link target containing control characters",
        ),
        (
            "危険または未許可の URL スキーム (",
            "Refused an unsafe or unsupported URL scheme (",
        ),
        (
            "未許可の画像スキーム (",
            "Refused an unsupported image scheme (",
        ),
        (") を拒否しました", ")"),
        (
            "プロトコル相対 URL (//...) は安全のため拒否しました",
            "Refused a protocol-relative URL (//...)",
        ),
        ("不正な画像パスです", "Invalid image path"),
        (
            "絶対パスまたはネットワークパスからの画像参照を拒否しました",
            "Refused an image from an absolute or network path",
        ),
        ("不正な相対パスです", "Invalid relative path"),
        (
            "絶対パス参照は許可されていません",
            "Absolute paths are not allowed",
        ),
        (
            "親ディレクトリへのパストラバーサルを拒否しました",
            "Refused a path leaving the document folder (..)",
        ),
        (
            "基準ディレクトリを解決できません",
            "The document folder cannot be resolved",
        ),
        ("参照先ファイルが見つかりません", "File not found"),
        (
            "許可ディレクトリ外へのシンボリックリンク参照を拒否しました",
            "Refused a symbolic link leaving the document folder",
        ),
        (
            "参照先が通常ファイルではありません",
            "The target is not a regular file",
        ),
        ("ローカル画像表示無効", "Local images are turned off"),
        (
            "未保存文書のため画像解決不可",
            "Save the document to show its images",
        ),
        ("画像リソース上限超過", "Image resource limit reached"),
        ("画像予算確保に失敗", "Image memory limit reached"),
        (
            "画像サイズ/画素上限超過",
            "Image size or pixel limit exceeded",
        ),
        ("画像が見つかりません", "Image not found"),
        (
            "安全ポリシーにより画像を拒否",
            "Image refused by the safety policy",
        ),
        (
            "画像ファイルサイズ上限超過",
            "Image file size limit exceeded",
        ),
        (
            "ネットワーク上の画像は表示しません（ローカルディスクのみ対応）",
            "Images on network volumes are not shown (local disks only)",
        ),
    ];
    let mut out = message.to_owned();
    for (ja, en) in PHRASES {
        if out.contains(ja) {
            out = out.replace(ja, en);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has_japanese(s: &str) -> bool {
        s.chars().any(|c| {
            matches!(c, '\u{3040}'..='\u{30ff}' | '\u{4e00}'..='\u{9fff}' | '\u{ff08}' | '\u{ff09}')
        })
    }

    #[test]
    fn every_known_message_has_english() {
        let messages = [
            "大容量文書のため先頭 2097152 bytes までをプレビュー描画しています（元文書は変更されません）",
            "ブロック数が上限 (4000) に達したため以降のプレビュー描画を省略しました",
            "ネスト深度が安全上限 (32) を超過したため一部要素を省略しました",
            "文書全体の解析が安全上限に達しました",
            "コードブロックが安全上限を超過し一部省略されています",
            "表の行数または列数が安全上限を超過し一部省略されています",
            "空のリンク先です",
            "制御文字を含むリンク先を拒否しました",
            "危険または未許可の URL スキーム (javascript:) を拒否しました",
            "プロトコル相対 URL (//...) は安全のため拒否しました",
            "不正な画像パスです",
            "未許可の画像スキーム (ftp:) を拒否しました",
            "絶対パスまたはネットワークパスからの画像参照を拒否しました",
            "不正な相対パスです",
            "絶対パス参照は許可されていません",
            "親ディレクトリへのパストラバーサルを拒否しました",
            "基準ディレクトリを解決できません",
            "参照先ファイルが見つかりません: a.md",
            "許可ディレクトリ外へのシンボリックリンク参照を拒否しました",
            "参照先が通常ファイルではありません",
            "ローカル画像表示無効: a.png",
            "未保存文書のため画像解決不可: a.png",
            "画像リソース上限超過: a.png",
            "画像予算確保に失敗: a.png",
            "画像サイズ/画素上限超過: a.png",
            "画像が見つかりません: a.png",
            "安全ポリシーにより画像を拒否: a.png",
            "画像ファイルサイズ上限超過: a.png",
            "ネットワーク上の画像は表示しません（ローカルディスクのみ対応）: a.png",
        ];
        for m in messages {
            let en = english(m);
            assert!(!has_japanese(&en), "{m:?} -> {en:?}");
        }
        assert_eq!(
            english("画像が見つかりません: 図1.png"),
            "Image not found: 図1.png"
        );
        assert_eq!(english("unknown"), "unknown");
    }

    #[test]
    fn slots_and_tickets() {
        // One test so that nothing else touches the statics meanwhile.
        let a = try_image_slot().expect("first");
        let b = try_image_slot().expect("second");
        assert!(try_image_slot().is_none());
        drop(a);
        let c = try_image_slot().expect("freed");
        drop((b, c));
        assert_eq!(live().1, 0);

        let mut t1 = Ticket::new();
        let mut t2 = Ticket::new();
        let mut t3 = Ticket::new();
        // Only the first in line may start.
        assert!(t2.try_start().is_none());
        let s1 = t1.try_start().expect("t1");
        let s2 = t2.try_start().expect("t2");
        assert_eq!(live().0, 2);
        assert!(t3.try_start().is_none(), "limit");
        // A later request cannot overtake t3 when a slot frees.
        let mut t4 = Ticket::new();
        drop(s1);
        assert!(t4.try_start().is_none(), "fifo");
        let s3 = t3.try_start().expect("t3");
        drop((s2, s3));
        // A withdrawn (dropped) ticket does not block the queue.
        let t5 = Ticket::new();
        drop(t4);
        let mut t6 = Ticket::new();
        assert!(t6.try_start().is_none());
        drop(t5);
        let s6 = t6.try_start().expect("t6");
        drop(s6);
        assert_eq!(live(), (0, 0, 0));
        drop((t1, t2, t3, t6));
        assert_eq!(live(), (0, 0, 0));
    }
}
