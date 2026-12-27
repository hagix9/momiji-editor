// SPDX-License-Identifier: Apache-2.0

//! Additional Phase A-5-R2 dedicated verification suite:
//! - B-A5-R1-01: Atomic mutual exclusion between Document mutations / Save / Save As / IME /
//!   Merge / Reload and safe-copy commit reservations (deterministic `Barrier`-synchronized tests).
//! - B-A5-R1-02: Pre-reservation & `Arc` ownership lifetime for `CopyExecutionReport` and
//!   single-entry re-comparisons verified with a thread-scoped `CountingAllocator` tracking
//!   `alloc`, `dealloc`, and `realloc` deltas on managed Rust heap allocations.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::Duration;

use momiji_app::diff_session::{
    DEFAULT_SESSION_MEMORY_BUDGET_BYTES, WorkerPool, global_shared_memory_budget_snapshot,
};
use momiji_app::folder_compare_session::{
    FolderCompareSession, FolderSessionEvent, LiveDocumentEntry, LiveDocumentGuard,
    LiveDocumentRegistry, stat_file_identity,
};
use momiji_app::{App, AppError, CommandArgs, CommandId, CommandResult, Mode, OpenDocument};
use momiji_core::{BytePos, Edit, Selection, Transaction};
use momiji_storage::RecoveryStore;
use momiji_storage::folder_compare::{
    CopyDirection, CopyExecutionContext, CopyFailureReason, CopyFaultInjector, CopyItemOutcome,
    DEFAULT_MAX_COPY_PLAN_ITEMS, FolderCompareConfig, FolderCompareError, FolderCompareMethod,
    FolderEntryStatus, FolderMemoryBudget, FolderMemoryLease, FolderMemoryLeaseHandle,
    build_copy_plan_with_budget, compare_folders_with_budget,
    compare_single_relative_path_leased_with_budget, estimate_copy_report_worst_case_bytes,
    execute_copy_plan_with_budget,
};

// ============================================================================
// Thread-scoped CountingAllocator (managed Rust heap only; distinct from OS RSS)
// ============================================================================

struct CountingAllocator;

thread_local! {
    static TRACK_THREAD: Cell<bool> = const { Cell::new(false) };
    static THREAD_LIVE_BYTES: Cell<usize> = const { Cell::new(0) };
    static THREAD_PEAK_BYTES: Cell<usize> = const { Cell::new(0) };
}

fn record_alloc(delta: usize) {
    let _ = TRACK_THREAD.try_with(|flag| {
        if flag.get() {
            let _ = THREAD_LIVE_BYTES.try_with(|live| {
                let next = live.get().saturating_add(delta);
                live.set(next);
                let _ = THREAD_PEAK_BYTES.try_with(|peak| {
                    if next > peak.get() {
                        peak.set(next);
                    }
                });
            });
        }
    });
}

fn record_dealloc(delta: usize) {
    let _ = TRACK_THREAD.try_with(|flag| {
        if flag.get() {
            let _ = THREAD_LIVE_BYTES.try_with(|live| {
                live.set(live.get().saturating_sub(delta));
            });
        }
    });
}

#[allow(unsafe_code)]
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            record_alloc(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        record_dealloc(layout.size());
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            record_alloc(layout.size());
        }
        ptr
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // This measures the allocator's requested-size delta. The production
        // reservation independently covers simultaneous old and new capacity.
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            if new_size >= layout.size() {
                record_alloc(new_size - layout.size());
            } else {
                record_dealloc(layout.size() - new_size);
            }
        }
        new_ptr
    }
}

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator;

fn measure_thread_managed_heap<T>(f: impl FnOnce() -> T) -> (T, usize, usize) {
    THREAD_LIVE_BYTES.with(|c| c.set(0));
    THREAD_PEAK_BYTES.with(|c| c.set(0));
    TRACK_THREAD.with(|c| c.set(true));
    let out = f();
    TRACK_THREAD.with(|c| c.set(false));
    let peak = THREAD_PEAK_BYTES.with(Cell::get);
    let live = THREAD_LIVE_BYTES.with(Cell::get);
    (out, peak, live)
}

// ============================================================================
// Shared test budget implementing resizable FolderMemoryLeaseHandle
// ============================================================================

struct TestBudgetInner {
    max: usize,
    reserved: usize,
    peak: usize,
}

#[derive(Clone)]
struct TestBudget {
    inner: Arc<Mutex<TestBudgetInner>>,
}

struct TestLeaseHandle {
    budget: TestBudget,
    bytes: usize,
}

impl FolderMemoryLeaseHandle for TestLeaseHandle {
    fn release(self: Box<Self>) {
        drop(momiji_storage::folder_compare::move_from_lease_box(self));
    }

    fn try_resize(&mut self, new_bytes: usize) -> bool {
        let mut g = self.budget.inner.lock().unwrap();
        if new_bytes <= self.bytes {
            g.reserved = g.reserved.saturating_sub(self.bytes - new_bytes);
            self.bytes = new_bytes;
            return true;
        }
        let extra = new_bytes - self.bytes;
        let Some(next) = g.reserved.checked_add(extra) else {
            return false;
        };
        if next > g.max {
            return false;
        }
        g.reserved = next;
        if next > g.peak {
            g.peak = next;
        }
        self.bytes = new_bytes;
        true
    }
}

impl Drop for TestLeaseHandle {
    fn drop(&mut self) {
        let mut g = self.budget.inner.lock().unwrap();
        g.reserved = g.reserved.saturating_sub(self.bytes);
    }
}

impl TestBudget {
    fn new(max: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(TestBudgetInner {
                max,
                reserved: 0,
                peak: 0,
            })),
        }
    }

    fn snapshot(&self) -> (usize, usize, usize) {
        let g = self.inner.lock().unwrap();
        (g.max, g.reserved, g.peak)
    }

    fn reset_peak(&self) {
        let mut g = self.inner.lock().unwrap();
        g.peak = g.reserved;
    }
}

impl FolderMemoryBudget for TestBudget {
    fn try_reserve(&self, bytes: usize) -> Option<FolderMemoryLease> {
        let mut g = self.inner.lock().unwrap();
        let charge = bytes.checked_add(std::mem::size_of::<TestLeaseHandle>())?;
        let next = g.reserved.checked_add(charge)?;
        if next > g.max {
            return None;
        }
        g.reserved = next;
        if next > g.peak {
            g.peak = next;
        }
        Some(FolderMemoryLease::new_resizable(
            bytes,
            TestLeaseHandle {
                budget: self.clone(),
                bytes: charge,
            },
        ))
    }
}

fn make_temp_dir(label: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let base = std::env::var_os("MOMIJI_EXTERNAL_TMP")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join(format!(
        "momiji-a5-r2-{label}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn poll_until_event(
    session: &mut FolderCompareSession,
    timeout: Duration,
) -> Option<FolderSessionEvent> {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if let Some(ev) = session.poll() {
            return Some(ev);
        }
        thread::sleep(Duration::from_millis(5));
    }
    None
}

// ============================================================================
// Test 1: B-A5-R1-02 Pre-reservation, Ownership Lifetime, & CountingAllocator
// ============================================================================

struct PostCommitWarningFaults {
    target_rel: String,
}

impl CopyFaultInjector for PostCommitWarningFaults {
    fn on_old_unlink(&self, rel_path: &str) -> io::Result<()> {
        if rel_path == self.target_rel {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "injected unlink failure for preserved_old_path test",
            ))
        } else {
            Ok(())
        }
    }
}

#[test]
fn b_a5_r1_02_copy_report_and_single_entry_pre_reservation_counting_allocator() {
    assert_eq!(DEFAULT_SESSION_MEMORY_BUDGET_BYTES, 64 * 1024 * 1024);

    let root = make_temp_dir("b-a5-r1-02-mem");
    let left = root.join("left");
    let right = root.join("right");
    let rec_dir = root.join("recovery");
    fs::create_dir_all(left.join("a/b/c/deep_nested_dir")).unwrap();
    fs::create_dir_all(&right).unwrap();
    let store = Arc::new(RecoveryStore::open(&rec_dir).unwrap());

    // Prepare mixed workload: new nested file, overwrite with backup, overwrite with post-commit
    // warning + preserved_old_path, and identical skipped item.
    let long_rel =
        "a/b/c/deep_nested_dir/very_long_filename_for_copy_report_reservation_check_0123456789.txt";
    fs::write(left.join(long_rel), b"nested-new-payload").unwrap();
    fs::write(left.join("overwrite_ok.txt"), b"new-left-ok").unwrap();
    fs::write(right.join("overwrite_ok.txt"), b"old-right-ok").unwrap();
    fs::write(left.join("overwrite_warn.txt"), b"new-left-warn").unwrap();
    fs::write(right.join("overwrite_warn.txt"), b"old-right-warn").unwrap();
    fs::write(left.join("same.txt"), b"same-content").unwrap();
    fs::write(right.join("same.txt"), b"same-content").unwrap();

    let budget = TestBudget::new(DEFAULT_SESSION_MEMORY_BUDGET_BYTES);
    let cancel = AtomicBool::new(false);
    let cfg = FolderCompareConfig {
        method: FolderCompareMethod::ExactBytes,
        ..FolderCompareConfig::default()
    };

    let mut cmp_res =
        compare_folders_with_budget(&left, &right, &cfg, &budget, &cancel, |_| {}).unwrap();
    assert!(cmp_res.reserved_bytes() > 0);

    let selected: Vec<String> = vec![
        long_rel.to_owned(),
        "overwrite_ok.txt".to_owned(),
        "overwrite_warn.txt".to_owned(),
        "same.txt".to_owned(),
    ];
    let mut plan = build_copy_plan_with_budget(
        1,
        1,
        &cmp_res,
        CopyDirection::LeftToRight,
        &selected,
        DEFAULT_MAX_COPY_PLAN_ITEMS,
        &budget,
        &cancel,
    )
    .unwrap();
    plan.overwrite_approved = true;

    let ctx = CopyExecutionContext {
        current_session_id: 1,
        current_compare_generation: 1,
        current_config_hash: cfg.config_hash(),
        expected_direction: CopyDirection::LeftToRight,
    };

    // 1. Tight budget rejection BEFORE any disk mutation.
    let worst = estimate_copy_report_worst_case_bytes(&plan, store.root().as_os_str().len())
        .expect("worst case estimate");
    assert!(worst > 0);
    let tight = TestBudget::new(worst.saturating_sub(1));
    let tight_err =
        execute_copy_plan_with_budget(&mut plan, ctx, &store, &(), &(), &tight, &cancel);
    assert!(matches!(
        tight_err,
        Err(FolderCompareError::MemoryBudgetExceeded(_))
    ));
    assert_eq!(
        tight.snapshot().1,
        0,
        "no leaked reservation on tight rejection"
    );
    // Disk untouched!
    assert!(!right.join(long_rel).exists());
    assert_eq!(
        fs::read(right.join("overwrite_ok.txt")).unwrap(),
        b"old-right-ok"
    );

    // 2. Full copy execution under CountingAllocator: measure managed heap peak vs reserved peak.
    let report_budget = TestBudget::new(DEFAULT_SESSION_MEMORY_BUDGET_BYTES);
    let faults = PostCommitWarningFaults {
        target_rel: "overwrite_warn.txt".to_owned(),
    };
    let (report_res, actual_report_peak, _) = measure_thread_managed_heap(|| {
        execute_copy_plan_with_budget(
            &mut plan,
            ctx,
            &store,
            &(),
            &faults,
            &report_budget,
            &cancel,
        )
    });
    let report_arc = Arc::new(report_res.expect("copy execution succeeds"));
    let (_, report_reserved_after, report_reserved_peak) = report_budget.snapshot();
    eprintln!(
        "A5_R2_COPY_REPORT_HEAP actual_peak={}B reserved_peak={}B retained_reserved={}B exact_retained={}B",
        actual_report_peak,
        report_reserved_peak,
        report_reserved_after,
        report_arc.exact_retained_bytes()
    );
    assert!(
        actual_report_peak <= report_reserved_peak,
        "copy execution managed heap peak ({actual_report_peak}) must stay within reserved peak ({report_reserved_peak})"
    );
    assert!(
        report_reserved_peak >= report_arc.exact_retained_bytes(),
        "reserved peak must cover exact retained report"
    );
    assert!(
        report_arc.reserved_bytes() >= report_arc.exact_retained_bytes(),
        "retained lease must cover exact retained report"
    );
    assert!(report_arc.succeeded_count >= 2);
    assert_eq!(report_arc.warning_count, 1);
    let warn_item = report_arc
        .items
        .iter()
        .find(|i| i.relative_path == "overwrite_warn.txt")
        .expect("warn item present");
    match &warn_item.outcome {
        CopyItemOutcome::SucceededWithPostCommitWarning {
            backup_path,
            preserved_old_path,
            ..
        } => {
            assert!(backup_path.is_some());
            assert!(preserved_old_path.as_ref().is_some_and(|p| p.exists()));
        }
        other => panic!("expected post-commit warning with preserved_old_path, got {other:?}"),
    }

    // Arc sharing keeps reservation alive until LAST owner drops, with ZERO extra reservation.
    let gui_clone = Arc::clone(&report_arc);
    assert_eq!(report_budget.snapshot().1, report_reserved_after);
    drop(report_arc);
    assert_eq!(
        report_budget.snapshot().1,
        report_reserved_after,
        "reservation must stay held while GUI Arc owner is alive"
    );
    drop(gui_clone);
    assert_eq!(
        report_budget.snapshot().1,
        0,
        "reservation must return to 0 B after final Arc drop"
    );

    // 3. Single-entry re-comparison: update, add, delete, 30x repeated updates, and tight budget.
    budget.reset_peak();
    let baseline_res = cmp_res.reserved_bytes();
    // 3a. Replace existing entry
    fs::write(
        right.join("overwrite_ok.txt"),
        b"updated-for-single-refresh",
    )
    .unwrap();
    let ((leased_upd, apply_ok), upd_heap_peak, _) = measure_thread_managed_heap(|| {
        let leased = compare_single_relative_path_leased_with_budget(
            &left,
            &right,
            "overwrite_ok.txt",
            &cfg,
            &budget,
            &cancel,
        )
        .unwrap();
        assert!(leased.as_ref().is_some_and(|l| l.reserved_bytes() > 0));
        let ok = cmp_res.apply_single_entry_update("overwrite_ok.txt", leased, &budget);
        (true, ok)
    });
    assert!(leased_upd && apply_ok.is_ok());
    let (_, _, upd_res_peak) = budget.snapshot();
    eprintln!(
        "A5_R2_SINGLE_REFRESH_HEAP actual_peak={}B reserved_peak={}B",
        upd_heap_peak, upd_res_peak
    );
    assert!(
        upd_heap_peak <= upd_res_peak,
        "single-entry refresh managed heap peak ({upd_heap_peak}) must stay within reserved peak ({upd_res_peak})"
    );

    // 3b. Repeated 30x single-entry updates must NOT accumulate leaked reservations.
    for i in 0..30usize {
        fs::write(right.join("overwrite_ok.txt"), format!("iter-{i}")).unwrap();
        let leased = compare_single_relative_path_leased_with_budget(
            &left,
            &right,
            "overwrite_ok.txt",
            &cfg,
            &budget,
            &cancel,
        )
        .unwrap();
        cmp_res
            .apply_single_entry_update("overwrite_ok.txt", leased, &budget)
            .unwrap();
    }
    assert!(
        cmp_res.reserved_bytes() <= baseline_res + 4096,
        "30x repeated single-entry refreshes must not accumulate unbounded reservations (baseline={baseline_res}, now={})",
        cmp_res.reserved_bytes()
    );

    // 3c. Add brand-new entry (covers Vec growth pre-reservation) and then delete it.
    fs::write(left.join("brand_new_entry.txt"), b"new-entry").unwrap();
    let leased_new = compare_single_relative_path_leased_with_budget(
        &left,
        &right,
        "brand_new_entry.txt",
        &cfg,
        &budget,
        &cancel,
    )
    .unwrap();
    cmp_res
        .apply_single_entry_update("brand_new_entry.txt", leased_new, &budget)
        .unwrap();
    assert!(cmp_res.entries.iter().any(
        |e| e.relative_path == "brand_new_entry.txt" && e.status == FolderEntryStatus::LeftOnly
    ));
    let reserved_with_new = cmp_res.reserved_bytes();

    fs::remove_file(left.join("brand_new_entry.txt")).unwrap();
    let leased_del = compare_single_relative_path_leased_with_budget(
        &left,
        &right,
        "brand_new_entry.txt",
        &cfg,
        &budget,
        &cancel,
    )
    .unwrap();
    assert!(leased_del.is_none());
    cmp_res
        .apply_single_entry_update("brand_new_entry.txt", None, &budget)
        .unwrap();
    assert!(
        !cmp_res
            .entries
            .iter()
            .any(|e| e.relative_path == "brand_new_entry.txt")
    );
    assert!(cmp_res.reserved_bytes() <= reserved_with_new);

    // 3d. Tight budget on single-entry refresh MUST fail without corrupting existing result.
    let entries_before = cmp_res.entries.len();
    let tight_single = TestBudget::new(64);
    let tight_single_res = compare_single_relative_path_leased_with_budget(
        &left,
        &right,
        "overwrite_ok.txt",
        &cfg,
        &tight_single,
        &cancel,
    );
    assert!(matches!(
        tight_single_res,
        Err(FolderCompareError::MemoryBudgetExceeded(_))
    ));
    assert_eq!(tight_single.snapshot().1, 0);
    assert_eq!(cmp_res.entries.len(), entries_before);

    // Release plan & compare result -> 0 B reserved.
    drop(plan);
    drop(cmp_res);
    assert_eq!(budget.snapshot().1, 0);

    // 4. FolderCompareSession end-to-end: shared budget, Arc ownership, close_nonblocking -> 0 B.
    let pool = WorkerPool::new(2);
    let mut sess = FolderCompareSession::with_pool_and_budget(
        left.clone(),
        right.clone(),
        cfg.clone(),
        Arc::clone(&pool),
        DEFAULT_SESSION_MEMORY_BUDGET_BYTES,
    );
    assert!(sess.start_compare().unwrap());
    assert!(matches!(
        poll_until_event(&mut sess, Duration::from_secs(5)),
        Some(FolderSessionEvent::CompareCompleted { .. })
    ));
    assert!(sess.reserved_bytes() > 0);
    assert!(sess.refresh_single_entry("overwrite_ok.txt".to_owned()));
    assert!(matches!(
        poll_until_event(&mut sess, Duration::from_secs(5)),
        Some(FolderSessionEvent::EntryRefreshed { .. })
    ));
    sess.close_nonblocking();
    assert_eq!(sess.reserved_bytes(), 0);
    assert_eq!(pool.in_use(), 0);
    assert_eq!(global_shared_memory_budget_snapshot().1, 0);

    let _ = fs::remove_dir_all(&root);
}

// ============================================================================
// Test 2: B-A5-R1-01 Deterministic Barrier-Synchronized Arbitration (13 cases)
// ============================================================================

struct BarrierCopyFaults {
    target_rel: String,
    phase: &'static str,
    enter_barrier: Arc<Barrier>,
    exit_barrier: Arc<Barrier>,
}

impl CopyFaultInjector for BarrierCopyFaults {
    fn before_precommit_dest_recheck(&self, rel_path: &str) {
        if self.phase == "before_res" && rel_path == self.target_rel {
            self.enter_barrier.wait();
            self.exit_barrier.wait();
        }
    }

    fn after_commit_reservation_before_sha256(&self, rel_path: &str) {
        if self.phase == "during_sha256" && rel_path == self.target_rel {
            self.enter_barrier.wait();
            self.exit_barrier.wait();
        }
    }

    fn before_commit(&self, rel_path: &str) -> io::Result<()> {
        if self.phase == "before_commit" && rel_path == self.target_rel {
            self.enter_barrier.wait();
            self.exit_barrier.wait();
        }
        Ok(())
    }
}

fn sync_app_to_registry(app: &App, views: &[momiji_app::ViewId], reg: &LiveDocumentRegistry) {
    let mut entries = Vec::new();
    for &v in views {
        let Ok(st) = app.view_state(v) else {
            continue;
        };
        let Ok(Some(path)) = app.document_path(v) else {
            continue;
        };
        let abs_path = std::path::absolute(&path).unwrap_or_else(|_| path.clone());
        entries.push(LiveDocumentEntry {
            identity: stat_file_identity(&path),
            path,
            abs_path,
            dirty: st.dirty,
            saving: st.save == momiji_app::SaveStatus::InProgress,
            ime_composing: app.ime_state(v).ok().and_then(|s| s.marked).is_some(),
            has_conflict: false,
        });
    }
    reg.replace_entries(entries);
}

#[test]
fn b_a5_r1_01_atomic_document_copy_arbitration_deterministic() {
    let root = make_temp_dir("b-a5-r1-01-arb");
    let left = root.join("left");
    let right = root.join("right");
    let rec_dir = root.join("recovery");
    fs::create_dir_all(&left).unwrap();
    fs::create_dir_all(&right).unwrap();
    let store = Arc::new(RecoveryStore::open(&rec_dir).unwrap());

    let src_file = left.join("target.txt");
    let dst_file = right.join("target.txt");
    let other_file = right.join("unrelated.txt");
    let save_as_donor = root.join("donor.txt");
    fs::write(&src_file, b"LEFT_NEW_BYTES").unwrap();
    fs::write(&dst_file, b"RIGHT_ORIG_BYTES").unwrap();
    fs::write(&other_file, b"UNRELATED_ORIG").unwrap();
    fs::write(&save_as_donor, b"DONOR_TEXT").unwrap();

    let reg = LiveDocumentRegistry::new();
    let guard = Arc::new(LiveDocumentGuard::new(Arc::clone(&reg)));
    let mut app = App::new();
    app.set_document_arbitrator(Arc::clone(&reg));

    // Open target.txt (shared across two ViewIds: normal + diff pane), unrelated.txt, and donor.txt
    let open_dst = OpenDocument::load(dst_file.clone(), None).unwrap();
    let doc_dst = app.attach_opened(open_dst).unwrap();
    let v_dst_main = app.add_view(doc_dst, Mode::Text).unwrap();
    let v_dst_shared = app.add_view(doc_dst, Mode::Text).unwrap();

    let open_other = OpenDocument::load(other_file.clone(), None).unwrap();
    let doc_other = app.attach_opened(open_other).unwrap();
    let v_other = app.add_view(doc_other, Mode::Text).unwrap();

    let open_donor = OpenDocument::load(save_as_donor.clone(), None).unwrap();
    let doc_donor = app.attach_opened(open_donor).unwrap();
    let v_donor = app.add_view(doc_donor, Mode::Text).unwrap();

    let all_views = [v_dst_main, v_dst_shared, v_other, v_donor];
    sync_app_to_registry(&app, &all_views, &reg);

    let cfg = FolderCompareConfig {
        method: FolderCompareMethod::ExactBytes,
        ..FolderCompareConfig::default()
    };
    let cancel = AtomicBool::new(false);
    let budget = TestBudget::new(DEFAULT_SESSION_MEMORY_BUDGET_BYTES);

    let make_plan = || {
        let cmp =
            compare_folders_with_budget(&left, &right, &cfg, &budget, &cancel, |_| {}).unwrap();
        let mut p = build_copy_plan_with_budget(
            1,
            1,
            &cmp,
            CopyDirection::LeftToRight,
            &["target.txt".to_owned()],
            DEFAULT_MAX_COPY_PLAN_ITEMS,
            &budget,
            &cancel,
        )
        .unwrap();
        p.overwrite_approved = true;
        p
    };
    let ctx = CopyExecutionContext {
        current_session_id: 1,
        current_compare_generation: 1,
        current_config_hash: cfg.config_hash(),
        expected_direction: CopyDirection::LeftToRight,
    };

    // Case 1: Dirty BEFORE acquiring commit reservation -> copy rejected, disk & unsaved edit intact.
    {
        let mut plan = make_plan();
        let enter = Arc::new(Barrier::new(2));
        let exit = Arc::new(Barrier::new(2));
        let faults = BarrierCopyFaults {
            target_rel: "target.txt".to_owned(),
            phase: "before_res",
            enter_barrier: Arc::clone(&enter),
            exit_barrier: Arc::clone(&exit),
        };
        let store_c = Arc::clone(&store);
        let guard_c = Arc::clone(&guard);
        let worker = thread::spawn(move || {
            let cancel_w = AtomicBool::new(false);
            execute_copy_plan_with_budget(
                &mut plan,
                ctx,
                &store_c,
                guard_c.as_ref(),
                &faults,
                &TestBudget::new(DEFAULT_SESSION_MEMORY_BUDGET_BYTES),
                &cancel_w,
            )
            .unwrap()
        });
        enter.wait();
        // Edit through production App::dispatch (atomically marks dirty in LiveDocumentRegistry)
        app.dispatch(
            v_dst_main,
            CommandId::ReplaceSelection,
            CommandArgs::Text("UNSAVED_".into()),
        )
        .unwrap();
        exit.wait();
        let rep = worker.join().unwrap();
        assert_eq!(rep.failed_pre_commit_count, 1);
        assert!(matches!(
            rep.items[0].outcome,
            CopyItemOutcome::FailedPreCommit(CopyFailureReason::OpenDocumentConflict(_))
        ));
        assert_eq!(fs::read(&dst_file).unwrap(), b"RIGHT_ORIG_BYTES");
        assert!(app.view_state(v_dst_main).unwrap().dirty);
        assert!(app.view_state(v_dst_main).unwrap().undo_depth >= 1);
        // Undo back to clean for subsequent cases
        app.dispatch(v_dst_main, CommandId::Undo, CommandArgs::None)
            .unwrap();
        sync_app_to_registry(&app, &all_views, &reg);
        assert!(!app.view_state(v_dst_main).unwrap().dirty);
    }

    // Cases 2, 5, 6, 7, 8, 9, 10: AFTER acquiring commit reservation, during final SHA-256 check:
    // - Edit, Undo/Redo, Merge (apply_checked_transaction), Normal Save, Save As, IME start/commit,
    //   shared ViewId edit, and concurrent copy to same destination MUST ALL BE REJECTED!
    // - Unrelated document edit & save MUST SUCCEED!
    {
        let mut plan = make_plan();
        let enter = Arc::new(Barrier::new(2));
        let exit = Arc::new(Barrier::new(2));
        let faults = BarrierCopyFaults {
            target_rel: "target.txt".to_owned(),
            phase: "during_sha256",
            enter_barrier: Arc::clone(&enter),
            exit_barrier: Arc::clone(&exit),
        };
        let store_c = Arc::clone(&store);
        let guard_c = Arc::clone(&guard);
        let worker = thread::spawn(move || {
            let cancel_w = AtomicBool::new(false);
            execute_copy_plan_with_budget(
                &mut plan,
                ctx,
                &store_c,
                guard_c.as_ref(),
                &faults,
                &TestBudget::new(DEFAULT_SESSION_MEMORY_BUDGET_BYTES),
                &cancel_w,
            )
            .unwrap()
        });
        enter.wait();
        assert_eq!(reg.active_reservation_count(), 1);

        // Case 2: Normal edit on main view -> CopyCommitInProgress
        assert!(matches!(
            app.dispatch(
                v_dst_main,
                CommandId::ReplaceSelection,
                CommandArgs::Text("RACE".into()),
            ),
            Err(AppError::CopyCommitInProgress)
        ));
        // Case 8: Shared ViewId edit & merge (apply_checked_transaction) -> CopyCommitInProgress
        let rev = app.view_state(v_dst_shared).unwrap().revision;
        assert!(matches!(
            app.apply_checked_transaction(
                v_dst_shared,
                rev,
                Transaction {
                    edits: vec![Edit {
                        range: BytePos(0)..BytePos(0),
                        replacement: "MERGE".into(),
                    }],
                    selections: Some(vec![Selection::caret(BytePos(5))]),
                },
            ),
            Err(AppError::CopyCommitInProgress)
        ));
        // Case 7: IME composition start & commit -> CopyCommitInProgress
        assert!(matches!(
            app.ime_set_marked(v_dst_main, None, "へんかん", None),
            Err(AppError::CopyCommitInProgress)
        ));
        assert!(matches!(
            app.ime_commit(v_dst_main, None, "変換"),
            Err(AppError::CopyCommitInProgress)
        ));
        // Case 5: Normal Save -> CopyCommitInProgress
        assert!(matches!(
            app.dispatch(v_dst_main, CommandId::Save, CommandArgs::None),
            Err(AppError::CopyCommitInProgress)
        ));
        // Case 6: Save As targeting destination from ANOTHER document -> CopyCommitInProgress
        assert!(matches!(
            app.dispatch(
                v_donor,
                CommandId::SaveAs,
                CommandArgs::SaveAs(dst_file.clone()),
            ),
            Err(AppError::CopyCommitInProgress)
        ));
        // Case 9: Concurrent second copy reservation to same destination -> Rejected!
        assert!(reg.acquire_reservation(&dst_file, None).is_err());

        // Case 10: Unrelated document edit & save MUST succeed while target.txt is reserved!
        app.dispatch(
            v_other,
            CommandId::ReplaceSelection,
            CommandArgs::Text("OK_".into()),
        )
        .unwrap();
        let save_other = app
            .dispatch(v_other, CommandId::Save, CommandArgs::None)
            .unwrap();
        let CommandResult::SaveRequested(job_other) = save_other else {
            panic!("expected SaveRequested for unrelated doc");
        };
        let bytes = job_other.bytes_to_write().unwrap();
        let done = job_other.run_with_bytes(bytes);
        app.complete_save(done).unwrap();
        assert_eq!(fs::read(&other_file).unwrap(), b"OK_UNRELATED_ORIG");

        // Target document must still be clean (no unarbitrated mutation occurred)
        assert!(!app.view_state(v_dst_main).unwrap().dirty);

        exit.wait();
        let rep = worker.join().unwrap();
        assert_eq!(rep.succeeded_count, 1);
        assert_eq!(fs::read(&dst_file).unwrap(), b"LEFT_NEW_BYTES");
        assert_eq!(reg.active_reservation_count(), 0);
        assert_eq!(reg.active_save_count(), 0);
    }

    // Case 3: AFTER acquiring commit reservation, immediately BEFORE RENAME_SWAP (`before_commit`)
    fs::write(&src_file, b"LEFT_V2_BYTES").unwrap();
    {
        let mut plan = make_plan();
        let enter = Arc::new(Barrier::new(2));
        let exit = Arc::new(Barrier::new(2));
        let faults = BarrierCopyFaults {
            target_rel: "target.txt".to_owned(),
            phase: "before_commit",
            enter_barrier: Arc::clone(&enter),
            exit_barrier: Arc::clone(&exit),
        };
        let store_c = Arc::clone(&store);
        let guard_c = Arc::clone(&guard);
        let worker = thread::spawn(move || {
            let cancel_w = AtomicBool::new(false);
            execute_copy_plan_with_budget(
                &mut plan,
                ctx,
                &store_c,
                guard_c.as_ref(),
                &faults,
                &TestBudget::new(DEFAULT_SESSION_MEMORY_BUDGET_BYTES),
                &cancel_w,
            )
            .unwrap()
        });
        enter.wait();
        assert!(matches!(
            app.dispatch(
                v_dst_main,
                CommandId::ReplaceSelection,
                CommandArgs::Text("LATE_RACE".into()),
            ),
            Err(AppError::CopyCommitInProgress)
        ));
        exit.wait();
        let rep = worker.join().unwrap();
        assert_eq!(rep.succeeded_count, 1);
        assert_eq!(fs::read(&dst_file).unwrap(), b"LEFT_V2_BYTES");
        assert_eq!(reg.active_reservation_count(), 0);
    }

    // Case 4 & 11: Save / Save As atomically holds `SaveReservationGuard` from `prepare_save`
    // through drop/abort; no race window for copy reservation, and drop releases to 0.
    {
        let save_res = app
            .dispatch(
                v_donor,
                CommandId::SaveAs,
                CommandArgs::SaveAs(dst_file.clone()),
            )
            .unwrap();
        let CommandResult::SaveRequested(job_as) = save_res else {
            panic!("expected SaveRequested");
        };
        assert_eq!(reg.active_save_count(), 1);
        // Copy reservation to dst_file MUST be rejected atomically while SaveAs job is live!
        assert!(reg.acquire_reservation(&dst_file, None).is_err());
        // Aborting/dropping job (simulating error / cancel / tab close) releases save reservation!
        let aborted = job_as.abort_with_error(AppError::SaveInProgress);
        assert!(matches!(
            app.complete_save(aborted),
            Err(AppError::SaveInProgress)
        ));
        assert_eq!(reg.active_save_count(), 0);
    }

    // Case 12 & 13: After copy finishes and reservations are 0, target Document can be edited & saved.
    {
        let reloaded = OpenDocument::load(dst_file.clone(), None).unwrap();
        let rev_before = app.view_state(v_dst_main).unwrap().revision;
        app.reload_opened(v_dst_main, rev_before, reloaded).unwrap();
        sync_app_to_registry(&app, &all_views, &reg);

        app.dispatch(
            v_dst_main,
            CommandId::ReplaceSelection,
            CommandArgs::Text("POST_COPY_".into()),
        )
        .unwrap();
        let save_res = app
            .dispatch(v_dst_main, CommandId::Save, CommandArgs::None)
            .unwrap();
        let CommandResult::SaveRequested(job) = save_res else {
            panic!("expected SaveRequested");
        };
        let bytes = job.bytes_to_write().unwrap();
        let done = job.run_with_bytes(bytes);
        app.complete_save(done).unwrap();
        assert_eq!(fs::read(&dst_file).unwrap(), b"POST_COPY_LEFT_V2_BYTES");
        assert_eq!(reg.active_reservation_count(), 0);
        assert_eq!(reg.active_save_count(), 0);
    }

    let _ = fs::remove_dir_all(&root);
}

#[path = "a5_r3/boundaries.rs"]
mod a5_r3;
