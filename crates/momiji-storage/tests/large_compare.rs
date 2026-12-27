// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::io::{Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use momiji_storage::folder_compare::{FolderMemoryBudget, FolderMemoryLease};
use momiji_storage::large_compare::{LargeCompareError, LargeComparison, compare_large_files};
use momiji_storage::{LargeFileLimits, LargeFileView};

fn with_pair(test: impl FnOnce(&std::path::Path, &std::path::Path)) {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let root = std::env::var_os("MOMIJI_EXTERNAL_TMP")
        .map_or_else(std::env::temp_dir, std::path::PathBuf::from)
        .join(format!(
            "momiji-large-diff-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
    fs::create_dir(&root).unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let left = root.join("left");
        let right = root.join("right");
        let data = "行😀\t合成\r\n".as_bytes().repeat(76_000);
        fs::write(&left, &data).unwrap();
        fs::write(&right, &data).unwrap();
        test(&left, &right);
    }));
    fs::remove_dir_all(root).unwrap();
    if let Err(payload) = result {
        std::panic::resume_unwind(payload);
    }
}

struct UnlimitedFolderBudget;

impl FolderMemoryBudget for UnlimitedFolderBudget {
    fn try_reserve(&self, bytes: usize) -> Option<FolderMemoryLease> {
        Some(FolderMemoryLease::new(bytes, ()))
    }
}

struct DenyBudget;

impl FolderMemoryBudget for DenyBudget {
    fn try_reserve(&self, _: usize) -> Option<FolderMemoryLease> {
        None
    }
}

#[test]
fn a6_raw_comparison_finds_boundary_offsets_and_denies_budget_before_scanning() {
    with_pair(|left, right| {
        let size = fs::metadata(left).unwrap().len();
        let cancel = AtomicBool::new(false);
        let scan = || {
            compare_large_files(left, right, &UnlimitedFolderBudget, &cancel, |_, _| {}).unwrap()
        };
        assert_eq!(scan(), LargeComparison::Identical);
        assert!(matches!(
            compare_large_files(left, right, &DenyBudget, &cancel, |_, _| panic!(
                "scanned without lease"
            )),
            Err(LargeCompareError::Budget)
        ));
        for offset in [0, 128 * 1024, size / 2, size - 1] {
            fs::copy(left, right).unwrap();
            let mut f = fs::OpenOptions::new().write(true).open(right).unwrap();
            f.seek(SeekFrom::Start(offset)).unwrap();
            f.write_all(&[0]).unwrap();
            assert_eq!(scan(), LargeComparison::Different { first_byte: offset });
        }
        fs::copy(left, right).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(right)
            .unwrap()
            .set_len(size - 1)
            .unwrap();
        assert_eq!(
            scan(),
            LargeComparison::Different {
                first_byte: size - 1
            }
        );
    });
}

#[test]
fn a6_raw_comparison_detects_cancellation_and_path_replacement() {
    with_pair(|left, right| {
        let cancel = AtomicBool::new(false);
        let aborted =
            compare_large_files(left, right, &UnlimitedFolderBudget, &cancel, |offset, _| {
                if offset > 0 {
                    cancel.store(true, Ordering::Relaxed);
                }
            })
            .unwrap();
        assert_eq!(aborted, LargeComparison::Cancelled);
        cancel.store(false, Ordering::Relaxed);
        let mut viewer = LargeFileView::open_comparison(right, LargeFileLimits::default()).unwrap();
        assert!(
            !viewer
                .read_comparison_viewport(0, 3)
                .unwrap()
                .lines
                .is_empty()
        );
        let moved = right.with_extension("old");
        let result =
            compare_large_files(left, right, &UnlimitedFolderBudget, &cancel, |offset, _| {
                if offset == 0 {
                    fs::rename(right, &moved).unwrap();
                    fs::copy(&moved, right).unwrap();
                }
            });
        assert!(matches!(result, Err(LargeCompareError::Changed)));
        assert!(matches!(
            viewer.read_comparison_viewport(0, 3),
            Err(LargeCompareError::Changed)
        ));
    });
}

#[test]
fn a6_session_validates_both_paths_before_lazy_large_compare_restore() {
    use momiji_storage::{
        RestoredDiffTabStatus, SessionDiffSide, SessionDiffTab, SessionState, SessionStore,
        WindowRect,
    };
    with_pair(|left, right| {
        let root = left.parent().unwrap();
        let store = SessionStore::new(root.join("session")).unwrap();
        let window = WindowRect {
            x: 0,
            y: 0,
            width: 900,
            height: 670,
        };
        let side = |path: &std::path::Path| SessionDiffSide {
            path: Some(path.to_path_buf()),
            read_only: true,
            ..SessionDiffSide::default()
        };
        store
            .save(&SessionState {
                clean_exit: true,
                active_tab: 0,
                window,
                tabs: Vec::new(),
                folder_compare_tabs: Vec::new(),
                diff_tabs: vec![SessionDiffTab {
                    tab_index: 0,
                    left: side(left),
                    right: side(right),
                    options_bits: SessionDiffTab::LARGE_BYTE_COMPARISON,
                    swapped: false,
                    active_pane_right: false,
                    sync_scroll: false,
                    split_ratio_pct: 50,
                    visual_top_row: 0,
                }],
            })
            .unwrap();
        let restored = store.restore(window, 64 * 1024).unwrap().unwrap();
        assert_eq!(restored.diff_tabs[0].status, RestoredDiffTabStatus::Ready);
        assert!(restored.diff_tabs[0].tab.is_large_byte_comparison());
        fs::remove_file(right).unwrap();
        let missing = store.restore(window, 64 * 1024).unwrap().unwrap();
        assert_eq!(
            missing.diff_tabs[0].status,
            RestoredDiffTabStatus::MissingOrUnreadable
        );
        assert!(!right.exists());
    });
}

#[test]
#[ignore = "explicit A-6 non-sparse size-matrix acceptance"]
fn a6_non_sparse_size_matrix() {
    with_pair(|left, right| {
        const MIB: u64 = 1024 * 1024;
        let block = vec![b'A'; MIB as usize];
        let cancel = AtomicBool::new(false);
        for size in [
            MIB,
            10 * MIB,
            64 * MIB - 1,
            64 * MIB,
            64 * MIB + 1,
            256 * MIB,
        ] {
            for path in [left, right] {
                let mut file = fs::File::create(path).unwrap();
                let mut remaining = size;
                while remaining > 0 {
                    let n = remaining.min(MIB);
                    file.write_all(&block[..n as usize]).unwrap();
                    remaining -= n;
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    assert!(file.metadata().unwrap().blocks() * 512 >= size);
                }
            }
            let mut reader =
                LargeFileView::open_comparison(left, LargeFileLimits::default()).unwrap();
            for offset in [0, size / 2, size - 16] {
                let view = reader.read_comparison_viewport(offset, 60).unwrap();
                assert_eq!(view.lines.len(), 1);
                assert!(view.lines[0].text.len() <= momiji_storage::DEFAULT_MAX_LINE_SEGMENT_BYTES);
            }
            assert_eq!(
                compare_large_files(left, right, &UnlimitedFolderBudget, &cancel, |_, _| {})
                    .unwrap(),
                LargeComparison::Identical
            );
            let mut file = fs::OpenOptions::new().write(true).open(right).unwrap();
            file.seek(SeekFrom::Start(size - 1)).unwrap();
            file.write_all(b"B").unwrap();
            assert_eq!(
                compare_large_files(left, right, &UnlimitedFolderBudget, &cancel, |_, _| {})
                    .unwrap(),
                LargeComparison::Different {
                    first_byte: size - 1
                }
            );
            eprintln!("A6_SIZE bytes={size} exact_and_tail=PASS bounded_single_line=PASS");
        }
    });
}
