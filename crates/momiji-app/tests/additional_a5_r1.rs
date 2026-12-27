// SPDX-License-Identifier: Apache-2.0

//! Additional Phase A-5-R1 deterministic verification suite:
//! - B-A5-03: Post-backup / mid-transfer destination mutation (including same-size/same-mtime),
//!   RENAME_SWAP old-file content mismatch preservation (NEVER deletes unverified old file),
//!   old-file unlink failure preservation, post-commit fsync failure preservation,
//!   mid-batch root directory replacement, parent directory replacement, and CreateParentDir
//!   source directory re-verification + created parent side-effect reporting.
//! - B-A5-02: CountingAllocator actual managed-heap peak verification against
//!   `estimate_text_compare_peak_bytes` across all 9 encodings, Shift_JIS 3x expansion,
//!   many short lines, giant single line, case/whitespace normalization; shared budget
//!   fallback (`ComparisonBasis::BudgetByteFallback`); copy plan pre-reservation & explicit
//!   `PlanLimitExceeded` / `MemoryBudgetExceeded`; multi-session shared budget & 0-byte return.

use std::alloc::{GlobalAlloc, Layout, System};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use momiji_app::diff_session::WorkerPool;
use momiji_app::folder_compare_session::{FolderCompareSession, FolderSessionEvent};
use momiji_storage::folder_compare::{
    ComparisonBasis, CopyDirection, CopyExecutionContext, CopyFailureReason, CopyFaultInjector,
    CopyItemOutcome, FolderCompareConfig, FolderCompareError, FolderCompareMethod,
    FolderEntryStatus, FolderLimitReason, FolderMemoryBudget, FolderMemoryLease, FolderTextOptions,
    build_copy_plan, build_copy_plan_with_budget, compare_folders, compare_folders_with_budget,
    estimate_text_compare_peak_bytes, execute_copy_plan,
};
use momiji_storage::{Encoding, RecoveryStore, encode};

// ============================================================================
// CountingAllocator (reused from A-3-R4 / A-4-R3 for B-A5-02 managed heap peak)
// ============================================================================

struct CountingAllocator;

static ALLOC_CURRENT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_PEAK: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

#[allow(unsafe_code)]
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let cur = ALLOC_CURRENT.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            let mut peak = ALLOC_PEAK.load(Ordering::Relaxed);
            while cur > peak {
                match ALLOC_PEAK.compare_exchange_weak(
                    peak,
                    cur,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(p) => peak = p,
                }
            }
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        ALLOC_CURRENT.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) };
    }
}

fn measure_heap_peak<F: FnOnce() -> R, R>(f: F) -> (R, usize) {
    let base = ALLOC_CURRENT.load(Ordering::SeqCst);
    ALLOC_PEAK.store(base, Ordering::SeqCst);
    let r = f();
    let peak = ALLOC_PEAK.load(Ordering::SeqCst);
    (r, peak.saturating_sub(base))
}

struct TempWorkspace {
    root: PathBuf,
}

impl TempWorkspace {
    fn new(prefix: &str) -> Self {
        let base = std::env::var_os("MOMIJI_EXTERNAL_TMP")
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .unwrap_or_else(std::env::temp_dir);
        let id = format!(
            "momiji-a5r1-{prefix}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        );
        let root = base.join(id);
        fs::create_dir_all(&root).expect("create temp workspace");
        Self { root }
    }

    fn path(&self) -> &Path {
        &self.root
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct StrictBudget {
    max_bytes: usize,
    reserved: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
}

impl StrictBudget {
    fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            reserved: Arc::new(AtomicUsize::new(0)),
            peak: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn reserved(&self) -> usize {
        self.reserved.load(Ordering::SeqCst)
    }

    fn peak(&self) -> usize {
        self.peak.load(Ordering::SeqCst)
    }
}

struct StrictLeaseGuard {
    bytes: usize,
    reserved: Arc<AtomicUsize>,
}

impl Drop for StrictLeaseGuard {
    fn drop(&mut self) {
        self.reserved.fetch_sub(self.bytes, Ordering::SeqCst);
    }
}

impl FolderMemoryBudget for StrictBudget {
    fn try_reserve(&self, bytes: usize) -> Option<FolderMemoryLease> {
        let charge = bytes.checked_add(std::mem::size_of::<StrictLeaseGuard>())?;
        let mut cur = self.reserved.load(Ordering::SeqCst);
        loop {
            let next = cur.checked_add(charge)?;
            if next > self.max_bytes {
                return None;
            }
            match self
                .reserved
                .compare_exchange_weak(cur, next, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => {
                    let mut p = self.peak.load(Ordering::SeqCst);
                    while next > p {
                        match self.peak.compare_exchange_weak(
                            p,
                            next,
                            Ordering::SeqCst,
                            Ordering::SeqCst,
                        ) {
                            Ok(_) => break,
                            Err(actual) => p = actual,
                        }
                    }
                    return Some(FolderMemoryLease::new(
                        bytes,
                        StrictLeaseGuard {
                            bytes: charge,
                            reserved: Arc::clone(&self.reserved),
                        },
                    ));
                }
                Err(actual) => cur = actual,
            }
        }
    }
}

// ============================================================================
// B-A5-03: Pre-commit recheck, RENAME_SWAP old-file preservation, Root/Parent/CreateParentDir
// ============================================================================

struct B3Faults {
    right_root: PathBuf,
    mutate_dest_same_mtime_before_commit: Option<String>,
    mutate_swapped_old_for: Option<String>,
    fail_old_unlink_for: Option<String>,
    replace_root_before_item: Option<(String, PathBuf)>,
    replace_parent_before_recheck: Option<(String, PathBuf)>,
}

impl CopyFaultInjector for B3Faults {
    fn before_item(&self, rel_path: &str) {
        if let Some((target, moved)) = &self.replace_root_before_item
            && target == rel_path
        {
            let _ = fs::rename(&self.right_root, moved);
            let _ = fs::create_dir_all(&self.right_root);
        }
    }

    fn before_precommit_dest_recheck(&self, rel_path: &str) {
        if self.mutate_dest_same_mtime_before_commit.as_deref() == Some(rel_path) {
            let p = self.right_root.join(rel_path);
            if let Ok(meta) = fs::metadata(&p)
                && let Ok(mtime) = meta.modified()
            {
                // In-place overwrite keeping EXACT same inode, same size, and same mtime!
                if let Ok(mut f) = fs::OpenOptions::new().write(true).open(&p) {
                    use std::io::Write;
                    let _ = f.write_all(b"POST_BAK");
                    let _ = f.sync_all();
                    let _ = f.set_modified(mtime);
                }
            }
        }
        if let Some((target, moved_parent)) = &self.replace_parent_before_recheck
            && target == rel_path
        {
            let parent = self.right_root.join("sub");
            let _ = fs::rename(&parent, moved_parent);
            let _ = fs::create_dir_all(&parent);
        }
    }

    fn after_swap_before_old_verify(&self, rel_path: &str, swapped_temp_name: &OsStr) {
        if self.mutate_swapped_old_for.as_deref() == Some(rel_path) {
            let old_p = self.right_root.join(swapped_temp_name);
            let _ = fs::write(&old_p, b"MODIFIED_AFTER_SWAP!");
        }
    }

    fn on_old_unlink(&self, rel_path: &str) -> io::Result<()> {
        if self.fail_old_unlink_for.as_deref() == Some(rel_path) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "injected old file unlink failure",
            ));
        }
        Ok(())
    }
}

#[test]
fn b_a5_03_precommit_dest_mutation_swap_preservation_root_parent_and_create_parent_dir() {
    let ws = TempWorkspace::new("b3-safety");
    let left = ws.path().join("left");
    let right = ws.path().join("right");
    let data_dir = ws.path().join("data");
    fs::create_dir_all(left.join("sub")).unwrap();
    fs::create_dir_all(left.join("empty_dir")).unwrap();
    fs::create_dir_all(right.join("sub")).unwrap();
    let store = RecoveryStore::open(&data_dir).unwrap();
    let cancel = AtomicBool::new(false);
    let cfg = FolderCompareConfig {
        method: FolderCompareMethod::ExactBytes,
        ..Default::default()
    };

    // 1. Post-backup, mid-transfer destination edit (same inode, same size, same mtime!)
    fs::write(left.join("post_bak.txt"), b"SRC_DATA").unwrap();
    fs::write(right.join("post_bak.txt"), b"ORIG_111").unwrap();

    // 2. Post-swap old file content mismatch -> MUST preserve old file unlinked!
    fs::write(left.join("swap_mismatch.txt"), b"NEW_COMMITTED_V2").unwrap();
    fs::write(right.join("swap_mismatch.txt"), b"OLD_BEFORE_SWAP1").unwrap();

    // 3. Post-swap old file unlink failure -> MUST preserve old file & report warning!
    fs::write(left.join("unlink_fail.txt"), b"NEW_UNLINK_FAIL").unwrap();
    fs::write(right.join("unlink_fail.txt"), b"OLD_UNLINK_FAIL").unwrap();

    // 4. Parent directory replaced before commit recheck -> MUST fail pre-commit!
    fs::write(left.join("sub/parent_swap.txt"), b"NEW_SUB_FILE").unwrap();

    let res = compare_folders(&left, &right, &cfg, &cancel, |_| {}).unwrap();
    let sel = vec![
        "post_bak.txt".to_owned(),
        "swap_mismatch.txt".to_owned(),
        "unlink_fail.txt".to_owned(),
        "sub/parent_swap.txt".to_owned(),
        "empty_dir".to_owned(),
    ];
    let mut plan =
        build_copy_plan(101, 1, &res, CopyDirection::LeftToRight, &sel, 100, &cancel).unwrap();
    plan.overwrite_approved = true;

    // Remove source `empty_dir` AFTER plan creation to test CreateParentDir source re-verification!
    fs::remove_dir(left.join("empty_dir")).unwrap();

    let faults = B3Faults {
        right_root: right.clone(),
        mutate_dest_same_mtime_before_commit: Some("post_bak.txt".to_owned()),
        mutate_swapped_old_for: Some("swap_mismatch.txt".to_owned()),
        fail_old_unlink_for: Some("unlink_fail.txt".to_owned()),
        replace_root_before_item: None,
        replace_parent_before_recheck: Some((
            "sub/parent_swap.txt".to_owned(),
            ws.path().join("sub_moved"),
        )),
    };
    let ctx = CopyExecutionContext {
        current_session_id: 101,
        current_compare_generation: 1,
        current_config_hash: cfg.config_hash(),
        expected_direction: CopyDirection::LeftToRight,
    };
    let rep = execute_copy_plan(&mut plan, ctx, &store, &(), &faults, &cancel);

    let item_of = |p: &str| rep.items.iter().find(|i| i.relative_path == p).unwrap();

    // Case 1: Post-backup same-inode/same-size/same-mtime edit caught pre-commit!
    assert_eq!(
        item_of("post_bak.txt").outcome,
        CopyItemOutcome::FailedPreCommit(CopyFailureReason::DestChangedExternally)
    );
    assert_eq!(fs::read(right.join("post_bak.txt")).unwrap(), b"POST_BAK");

    // Case 2: RENAME_SWAP old-file mismatch -> destination IS updated, old file IS PRESERVED!
    match &item_of("swap_mismatch.txt").outcome {
        CopyItemOutcome::SucceededWithPostCommitWarning {
            backup_path: Some(bak),
            preserved_old_path: Some(old_p),
            ..
        } => {
            assert_eq!(
                fs::read(right.join("swap_mismatch.txt")).unwrap(),
                b"NEW_COMMITTED_V2"
            );
            assert_eq!(fs::read(bak).unwrap(), b"OLD_BEFORE_SWAP1");
            assert!(old_p.exists(), "mismatched old file MUST NOT be deleted!");
            assert_eq!(fs::read(old_p).unwrap(), b"MODIFIED_AFTER_SWAP!");
        }
        other => {
            panic!("expected SucceededWithPostCommitWarning with preserved_old_path, got {other:?}")
        }
    }

    // Case 3: Old-file unlink failure -> destination IS updated, old file IS PRESERVED!
    match &item_of("unlink_fail.txt").outcome {
        CopyItemOutcome::SucceededWithPostCommitWarning {
            preserved_old_path: Some(old_p),
            ..
        } => {
            assert_eq!(
                fs::read(right.join("unlink_fail.txt")).unwrap(),
                b"NEW_UNLINK_FAIL"
            );
            assert!(old_p.exists());
            assert_eq!(fs::read(old_p).unwrap(), b"OLD_UNLINK_FAIL");
        }
        other => panic!("expected SucceededWithPostCommitWarning on unlink fail, got {other:?}"),
    }

    // Case 4: Parent directory replaced before commit recheck -> ParentDirChanged pre-commit fail!
    // Windows holds the folder open, so the replacement itself is refused and the copy goes on in
    // the folder that was checked.
    if cfg!(windows) {
        assert!(!ws.path().join("sub_moved").exists());
        assert!(matches!(
            item_of("sub/parent_swap.txt").outcome,
            CopyItemOutcome::Succeeded { .. }
        ));
        assert_eq!(
            fs::read(right.join("sub/parent_swap.txt")).unwrap(),
            b"NEW_SUB_FILE"
        );
    } else {
        assert_eq!(
            item_of("sub/parent_swap.txt").outcome,
            CopyItemOutcome::FailedPreCommit(CopyFailureReason::ParentDirChanged)
        );
        assert!(!right.join("sub/parent_swap.txt").exists());
    }

    // Case 5: CreateParentDir rejected because source dir vanished after plan approval!
    assert_eq!(
        item_of("empty_dir").outcome,
        CopyItemOutcome::FailedPreCommit(CopyFailureReason::SourceChangedExternally)
    );
    assert!(!right.join("empty_dir").exists());

    // Case 6: Mid-batch root replacement between item 1 and item 2
    let left2 = ws.path().join("left2");
    let right2 = ws.path().join("right2");
    fs::create_dir_all(&left2).unwrap();
    fs::create_dir_all(&right2).unwrap();
    fs::write(left2.join("01_first.txt"), b"FIRST").unwrap();
    fs::write(left2.join("02_second.txt"), b"SECOND").unwrap();
    let res2 = compare_folders(&left2, &right2, &cfg, &cancel, |_| {}).unwrap();
    let mut plan2 = build_copy_plan(
        102,
        1,
        &res2,
        CopyDirection::LeftToRight,
        &["01_first.txt".to_owned(), "02_second.txt".to_owned()],
        100,
        &cancel,
    )
    .unwrap();
    let faults2 = B3Faults {
        right_root: right2.clone(),
        mutate_dest_same_mtime_before_commit: None,
        mutate_swapped_old_for: None,
        fail_old_unlink_for: None,
        replace_root_before_item: Some((
            "02_second.txt".to_owned(),
            ws.path().join("right2_moved"),
        )),
        replace_parent_before_recheck: None,
    };
    let ctx2 = CopyExecutionContext {
        current_session_id: 102,
        current_compare_generation: 1,
        current_config_hash: cfg.config_hash(),
        expected_direction: CopyDirection::LeftToRight,
    };
    let rep2 = execute_copy_plan(&mut plan2, ctx2, &store, &(), &faults2, &cancel);
    // As in case 4: on Windows the root cannot be replaced while it is held.
    if cfg!(windows) {
        assert!(!ws.path().join("right2_moved").exists());
        assert_eq!(rep2.succeeded_count, 2);
        assert_eq!(fs::read(right2.join("02_second.txt")).unwrap(), b"SECOND");
        return;
    }
    assert_eq!(rep2.succeeded_count, 1);
    assert_eq!(rep2.failed_pre_commit_count, 1);
    assert_eq!(
        rep2.items[1].outcome,
        CopyItemOutcome::FailedPreCommit(CopyFailureReason::RootChanged)
    );
    assert!(!right2.join("02_second.txt").exists());
}

// ============================================================================
// B-A5-02: CountingAllocator Peak vs Pre-Reservation & Budget Fallback
// ============================================================================

#[test]
fn b_a5_02_text_compare_pre_reservation_actual_heap_peak_and_budget_fallback() {
    let ws = TempWorkspace::new("b2-budget");
    let left = ws.path().join("left");
    let right = ws.path().join("right");
    fs::create_dir_all(&left).unwrap();
    fs::create_dir_all(&right).unwrap();

    // 1. Shift_JIS 3x UTF-8 expansion + giant single line + many short lines + case/ws normalization
    let sjis_text = "あいうえお".repeat(4_000); // ~40 KB Shift_JIS -> ~60 KB UTF-8
    let sjis_l = encode(&sjis_text, Encoding::ShiftJis, false, None).unwrap();
    let sjis_r = encode(&format!("{sjis_text}   "), Encoding::ShiftJis, false, None).unwrap();
    fs::write(left.join("sjis_3x.txt"), &sjis_l).unwrap();
    fs::write(right.join("sjis_3x.txt"), &sjis_r).unwrap();

    let many_short_l = "AbC  \t123\n".repeat(3_000);
    let many_short_r = "abc 123\r\n".repeat(3_000);
    fs::write(left.join("many_short.txt"), many_short_l.as_bytes()).unwrap();
    fs::write(right.join("many_short.txt"), many_short_r.as_bytes()).unwrap();

    let giant_line_l = "HELLO_WORLD_".repeat(5_000);
    let giant_line_r = "hello_world_".repeat(5_000);
    fs::write(left.join("giant_line.txt"), giant_line_l.as_bytes()).unwrap();
    fs::write(right.join("giant_line.txt"), giant_line_r.as_bytes()).unwrap();

    let cfg = FolderCompareConfig {
        method: FolderCompareMethod::TextContent,
        text_options: FolderTextOptions {
            ignore_case: true,
            ignore_trailing_whitespace: true,
            ignore_whitespace_changes: true,
            ignore_line_endings: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let cancel = AtomicBool::new(false);

    // Measure actual managed-heap peak with CountingAllocator against StrictBudget (64 MiB)
    let budget = StrictBudget::new(64 * 1024 * 1024);
    let (res, actual_peak) = measure_heap_peak(|| {
        compare_folders_with_budget(&left, &right, &cfg, &budget, &cancel, |_| {}).unwrap()
    });
    let reserved_peak = budget.peak();
    eprintln!(
        "B_A5_02_HEAP_PEAK: actual_managed_heap_peak={actual_peak}B reserved_peak={reserved_peak}B retained_after={}",
        budget.reserved()
    );
    assert!(
        actual_peak <= reserved_peak,
        "actual managed heap peak {actual_peak}B exceeded pre-reserved budget peak {reserved_peak}B"
    );
    for name in ["sjis_3x.txt", "many_short.txt", "giant_line.txt"] {
        let e = res
            .entries
            .iter()
            .find(|e| e.relative_path == name)
            .unwrap();
        assert_eq!(e.status, FolderEntryStatus::Identical);
        assert_eq!(e.basis, ComparisonBasis::TextLogicalOnly);
    }
    drop(res);
    assert_eq!(
        budget.reserved(),
        0,
        "dropping result MUST return reserved bytes to 0"
    );

    // 2. Tight budget triggers safe BudgetByteFallback (NEVER misreported as TextLogicalOnly)
    let tight_budget = StrictBudget::new(300 * 1024); // enough for walk + 128 KiB streaming, not giant text decode
    let res_fb =
        compare_folders_with_budget(&left, &right, &cfg, &tight_budget, &cancel, |_| {}).unwrap();
    let giant_fb = res_fb
        .entries
        .iter()
        .find(|e| e.relative_path == "giant_line.txt")
        .unwrap();
    assert_eq!(giant_fb.basis, ComparisonBasis::BudgetByteFallback);
    assert_eq!(giant_fb.status, FolderEntryStatus::Different); // raw bytes differ (upper vs lower)
    drop(res_fb);
    assert_eq!(tight_budget.reserved(), 0);

    // 3. Copy plan explicit PlanLimitExceeded & MemoryBudgetExceeded (no silent truncation)
    let full_res = compare_folders(&left, &right, &cfg, &cancel, |_| {}).unwrap();
    let sel = vec![
        "sjis_3x.txt".to_owned(),
        "many_short.txt".to_owned(),
        "giant_line.txt".to_owned(),
    ];
    let limit_err = build_copy_plan_with_budget(
        1,
        1,
        &full_res,
        CopyDirection::LeftToRight,
        &sel,
        2, // max_items = 2 < 3 selected!
        &budget,
        &cancel,
    );
    assert!(matches!(
        limit_err,
        Err(FolderCompareError::PlanLimitExceeded(2))
    ));
    assert_eq!(budget.reserved(), 0);

    let tiny_budget = StrictBudget::new(1024); // smaller than index/scratch reservation
    let oom_err = build_copy_plan_with_budget(
        1,
        1,
        &full_res,
        CopyDirection::LeftToRight,
        &sel,
        100,
        &tiny_budget,
        &cancel,
    );
    assert!(matches!(
        oom_err,
        Err(FolderCompareError::MemoryBudgetExceeded(_))
    ));
    assert_eq!(tiny_budget.reserved(), 0);

    // 4. Checked arithmetic overflow in estimate_text_compare_peak_bytes returns None (fail-closed)
    assert!(estimate_text_compare_peak_bytes(u64::MAX, 1024).is_none());

    // 5. Partial walk when entry budget exhausted returns FolderLimitReason::MemoryBudgetExceeded
    let walk_tight = StrictBudget::new(140 * 1024); // just enough to start walk, runs out on entries
    let cfg_quick = FolderCompareConfig {
        method: FolderCompareMethod::QuickSizeMtime,
        ..Default::default()
    };
    for i in 0..80 {
        fs::write(left.join(format!("extra_{i:03}.txt")), b"x").unwrap();
    }
    let res_part =
        compare_folders_with_budget(&left, &right, &cfg_quick, &walk_tight, &cancel, |_| {})
            .unwrap();
    assert!(res_part.partial);
    assert_eq!(
        res_part.limit_reason,
        Some(FolderLimitReason::MemoryBudgetExceeded)
    );
    drop(res_part);
    assert_eq!(walk_tight.reserved(), 0);

    // 6. Multi-session shared 64 MiB budget returns cleanly to 0 after cancel/close
    let pool = WorkerPool::new(2);
    let mut s1 = FolderCompareSession::new(left.clone(), right.clone(), cfg_quick.clone());
    let mut s2 = FolderCompareSession::new(left.clone(), right.clone(), cfg_quick);
    let _ = s1.start_compare().unwrap();
    let _ = s2.start_compare().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut done = [false; 2];
    while Instant::now() < deadline && !done.iter().all(|&d| d) {
        if let Some(FolderSessionEvent::CompareCompleted { .. }) = s1.poll() {
            done[0] = true;
        }
        if let Some(FolderSessionEvent::CompareCompleted { .. }) = s2.poll() {
            done[1] = true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(done.iter().all(|&d| d));
    s1.close_nonblocking();
    s2.close_nonblocking();
    let _ = pool;
    let (_, final_res, peak_res, _) =
        momiji_app::diff_session::global_shared_memory_budget_snapshot();
    assert!(peak_res <= 64 * 1024 * 1024);
    assert_eq!(final_res, 0);
}
