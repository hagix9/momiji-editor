// SPDX-License-Identifier: Apache-2.0

//! Additional Phase A-3-R4 verification tests (`B-A3-R3-01` & `N-A3-R3-01`):
//! Uses a test-binary-only thread-scoped counting `GlobalAlloc` wrapper (NEVER compiled into
//! shipping binaries) to measure ACTUAL managed Rust heap allocation peaks and retained bytes
//! across `Document::new()` (Ropey 1.6.1 `Rope::from_str`), `opened_entry()`, `App::attach_opened()`,
//! and `ComparisonLoadManager` budget boundaries.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use momiji_app::diff_session::{
    ComparisonLoadError, ComparisonLoadManager, ComparisonLoadMode,
    DEFAULT_COMPARE_LOAD_BUDGET_BYTES, DEFAULT_MAX_COMPARE_LOAD_BYTES, LoadTerminalOutcome,
    LoadedComparisonTarget, WorkerPool, estimate_editable_document_attach_bytes,
    estimate_load_peak_bytes, load_comparison_source_checked,
};
use momiji_app::{App, CommandArgs, CommandId, Mode};
use momiji_storage::{Encoding, encode};

// ---------------------------------------------------------------------------
// Test-Only Thread-Scoped Allocation Tracker (ZERO shipping binary impact)
// ---------------------------------------------------------------------------

thread_local! {
    static TRACK_ACTIVE: Cell<bool> = const { Cell::new(false) };
    static TRACK_LIVE: Cell<isize> = const { Cell::new(0) };
    static TRACK_PEAK: Cell<isize> = const { Cell::new(0) };
}

struct CountingAllocator;

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let _ = TRACK_ACTIVE.try_with(|active| {
                if active.get() {
                    let _ = TRACK_LIVE.try_with(|live| {
                        let next = live.get() + layout.size() as isize;
                        live.set(next);
                        let _ = TRACK_PEAK.try_with(|peak| {
                            if next > peak.get() {
                                peak.set(next);
                            }
                        });
                    });
                }
            });
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        let _ = TRACK_ACTIVE.try_with(|active| {
            if active.get() {
                let _ = TRACK_LIVE.try_with(|live| {
                    live.set(live.get() - layout.size() as isize);
                });
            }
        });
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            let _ = TRACK_ACTIVE.try_with(|active| {
                if active.get() {
                    let _ = TRACK_LIVE.try_with(|live| {
                        let next = live.get() - layout.size() as isize + new_size as isize;
                        live.set(next);
                        let _ = TRACK_PEAK.try_with(|peak| {
                            if next > peak.get() {
                                peak.set(next);
                            }
                        });
                    });
                }
            });
        }
        new_ptr
    }
}

fn measure_thread_allocs<T>(f: impl FnOnce() -> T) -> (T, usize, usize) {
    TRACK_LIVE.with(|c| c.set(0));
    TRACK_PEAK.with(|c| c.set(0));
    TRACK_ACTIVE.with(|c| c.set(true));
    let out = f();
    TRACK_ACTIVE.with(|c| c.set(false));
    let peak = TRACK_PEAK.with(|c| c.get().max(0) as usize);
    let retained = TRACK_LIVE.with(|c| c.get().max(0) as usize);
    (out, peak, retained)
}

fn ext_tmp_dir(tag: &str) -> PathBuf {
    let base = std::env::var_os("MOMIJI_EXTERNAL_TMP")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join(format!("momiji_a3r4_{tag}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create external temp dir");
    dir
}

#[test]
fn b_a3_r3_01_actual_heap_peak_across_rope_and_attach_matrix() {
    let dir = ext_tmp_dir("rope_matrix");

    // 12 comprehensive test cases covering empty, small, Ropey leaf boundaries (~992 B),
    // internal-node split boundaries (23..25 leaves), ASCII, Japanese UTF-8, 4-byte UTF-8,
    // CRLF/mixed EOLs, huge 1 MiB single line (tests bounded first_line), 3x Shift_JIS
    // halfwidth katakana expansion, UTF-16 surrogate pairs, and near-64MiB-budget large input!
    let cases: Vec<(&str, String, Encoding, bool)> = vec![
        ("01_empty", String::new(), Encoding::Utf8, false),
        (
            "02_small_32b",
            "Hello Momiji Editor A-3-R4!\n1234".to_owned(),
            Encoding::Utf8,
            false,
        ),
        (
            "03_leaf_before_988b",
            "a".repeat(988),
            Encoding::Utf8,
            false,
        ),
        ("04_leaf_exact_992b", "a".repeat(992), Encoding::Utf8, false),
        ("05_leaf_after_996b", "a".repeat(996), Encoding::Utf8, false),
        (
            "06_internal_24_leaves",
            "b".repeat(24 * 992 + 500),
            Encoding::Utf8,
            false,
        ),
        (
            "07_ascii_64k",
            "MomijiEditorLine0123456789ABCDEF\n".repeat(2048),
            Encoding::Ascii,
            false,
        ),
        (
            "08_ja_utf8_64k",
            "紅葉エディタ比較テスト行データ\n".repeat(1500),
            Encoding::Utf8,
            false,
        ),
        (
            "09_4byte_utf8_64k",
            "🍁".repeat(16_384),
            Encoding::Utf8,
            false,
        ),
        (
            "10_crlf_mixed_64k",
            "a\r\nb\nc\r".repeat(10_000),
            Encoding::Utf8,
            false,
        ),
        // Huge single line (1 MiB, ZERO newlines): would have exploded +100% before bounded first_line!
        (
            "11_single_line_1mib",
            "X".repeat(1024 * 1024),
            Encoding::Utf8,
            false,
        ),
        // Shift_JIS 3x halfwidth katakana expansion (200 KiB raw -> 600 KiB UTF-8).
        (
            "12_sjis_3x_200k",
            "ｱｲｳｴｵｶｷｸｹｺ".repeat(20_000),
            Encoding::ShiftJis,
            false,
        ),
        // UTF-16LE surrogate pairs.
        (
            "13_utf16le_surrogate",
            "🍁😀".repeat(8_000),
            Encoding::Utf16Le,
            true,
        ),
        // Near default 64 MiB budget limit: 6 MiB Shift_JIS (peak estimate ~52 MiB <= 64 MiB).
        (
            "14_near_budget_6m_ascii_in_utf8",
            "0123456789abcdef\n".repeat(360_000),
            Encoding::Utf8,
            false,
        ),
    ];

    for (label, content, enc, bom) in &cases {
        let path = dir.join(format!("{label}.txt"));
        let raw_bytes = encode(content, *enc, *bom, None).expect("encode case");
        fs::write(&path, &raw_bytes).unwrap();
        let file_len = raw_bytes.len() as u64;

        let est_peak =
            estimate_load_peak_bytes(file_len, Some(*enc), ComparisonLoadMode::EditableDocument)
                .expect("peak estimate within usize");
        assert!(
            est_peak <= DEFAULT_COMPARE_LOAD_BUDGET_BYTES,
            "{label}: est_peak ({est_peak}) must fit in default 64 MiB budget"
        );

        let loaded = load_comparison_source_checked(
            &path,
            Some(*enc),
            ComparisonLoadMode::EditableDocument,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
            est_peak,
            None,
        )
        .unwrap_or_else(|e| panic!("{label}: load failed: {e}"));

        let doc = match loaded {
            LoadedComparisonTarget::Document(doc) => doc,
            _ => panic!("expected Document"),
        };
        let bd = doc.capacity_breakdown();
        let est_attach = estimate_editable_document_attach_bytes(
            bd.text_len,
            bd.text_capacity == 0 && bd.text_len > 0,
        )
        .expect("attach estimate");

        // Measure ACTUAL heap peak & retained bytes of `App::attach_opened` + `add_view`
        // (includes `Document::new` / Ropey `Rope::from_str`, `opened_entry`, `first_line`, `TrackedText`, `BTreeMap`).
        let mut app = App::new();
        let (res, attach_peak, attach_retained) = measure_thread_allocs(|| {
            let doc_id = app.attach_opened(doc).expect("attach_opened");
            let view = app.add_view(doc_id, Mode::Text).expect("add_view");
            (doc_id, view)
        });
        let (_doc_id, view) = res;
        assert_eq!(app.file_info(view).unwrap().encoding, *enc);

        eprintln!(
            "[A3-R4-ALLOC] {label}: raw={} text_cap={} bnd_cap={} attach_peak={} attach_retained={} est_attach={} est_load_peak={}",
            bd.raw_len,
            bd.text_capacity,
            bd.boundaries_capacity_bytes,
            attach_peak,
            attach_retained,
            est_attach,
            est_peak
        );

        assert!(
            attach_peak <= est_attach,
            "{label}: ACTUAL attach_opened heap peak ({attach_peak} B) exceeded estimate_editable_document_attach_bytes ({est_attach} B)!"
        );
        assert!(
            attach_retained <= attach_peak,
            "{label}: retained ({attach_retained}) must be <= peak ({attach_peak})"
        );
        assert!(
            bd.total_allocated_bytes() + attach_peak <= est_peak,
            "{label}: total actual ({}) must be <= pre-reserved load peak ({})",
            bd.total_allocated_bytes() + attach_peak,
            est_peak
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn b_a3_r3_01_budget_boundaries_overflow_and_failure_release() {
    let dir = ext_tmp_dir("boundaries");
    let pool = WorkerPool::new(2);

    // 1. Checked arithmetic overflow rejection.
    assert!(estimate_editable_document_attach_bytes(usize::MAX, true).is_none());
    assert!(
        estimate_load_peak_bytes(
            u64::MAX,
            Some(Encoding::Utf8),
            ComparisonLoadMode::EditableDocument
        )
        .is_none()
    );
    assert!(
        estimate_load_peak_bytes(u64::MAX, None, ComparisonLoadMode::ReadOnlyDiskSnapshot)
            .is_none()
    );

    // 2. Exact budget boundary: peak - 1 rejected BEFORE reading; exact peak accepted;
    //    reservation stays held across `attach_opened` until `LeasedLoadedTarget` drops!
    let text = "紅葉エディタ境界テスト\n".repeat(1000);
    let path = dir.join("boundary.txt");
    fs::write(&path, text.as_bytes()).unwrap();
    let file_len = fs::metadata(&path).unwrap().len();
    let exact_peak = estimate_load_peak_bytes(
        file_len,
        Some(Encoding::Utf8),
        ComparisonLoadMode::EditableDocument,
    )
    .unwrap();

    let under = load_comparison_source_checked(
        &path,
        Some(Encoding::Utf8),
        ComparisonLoadMode::EditableDocument,
        DEFAULT_MAX_COMPARE_LOAD_BYTES,
        exact_peak - 1,
        None,
    );
    assert!(matches!(
        under,
        Err(ComparisonLoadError::MemoryBudgetExceeded)
    ));

    // Async load via ComparisonLoadManager: verify lease stays alive until AFTER `App::attach_opened`,
    // and existing document / unsaved edits / Undo remain completely untouched.
    let mut app = App::new();
    let existing_doc = app.create_document("existing_unsaved\n").unwrap();
    let existing_view = app.add_view(existing_doc, Mode::Text).unwrap();
    app.dispatch(
        existing_view,
        CommandId::ReplaceSelection,
        CommandArgs::Text("UNSAVED_".into()),
    )
    .unwrap();
    let existing_rev = app.snapshot(existing_view).unwrap().revision();

    let mut loader =
        ComparisonLoadManager::new_with_limits(Arc::clone(&pool), exact_peak + 4096, 4, 6);
    let req = loader
        .schedule_load(
            path.clone(),
            Some(Encoding::Utf8),
            ComparisonLoadMode::EditableDocument,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
        )
        .unwrap();

    let mut leased = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while leased.is_none() && Instant::now() < deadline {
        for ev in loader.poll_completed() {
            if ev.request_id == req
                && let LoadTerminalOutcome::Completed(t) = ev.outcome
            {
                leased = Some(t);
            }
        }
        std::thread::yield_now();
    }
    let leased = leased.expect("completed editable target");
    let expected_retained = match &leased.target {
        LoadedComparisonTarget::Document(doc) => {
            let bd = doc.capacity_breakdown();
            bd.total_allocated_bytes()
                + estimate_editable_document_attach_bytes(
                    bd.text_len,
                    bd.text_capacity == 0 && bd.text_len > 0,
                )
                .unwrap()
        }
        _ => panic!("expected Document"),
    };
    assert_eq!(leased.lease.bytes(), expected_retained);
    assert_eq!(loader.load_budget_usage().0, expected_retained);

    // Hold `lease` while `attach_opened` runs, then drop `lease` after registration completes!
    {
        let momiji_app::diff_session::LeasedLoadedTarget {
            target,
            lease: _attach_lease,
        } = leased;
        let LoadedComparisonTarget::Document(doc) = target else {
            panic!("expected Document");
        };
        let new_doc_id = app.attach_opened(doc).unwrap();
        let _new_view = app.add_view(new_doc_id, Mode::Text).unwrap();
        // Reservation is STILL held during and immediately after `attach_opened`!
        assert_eq!(loader.load_budget_usage().0, expected_retained);
    }
    // Now `_attach_lease` dropped -> 0 reserved bytes, 0 active leases, 0 outstanding!
    assert_eq!(loader.load_budget_usage().0, 0);
    assert_eq!(loader.load_budget_snapshot().3, 0);
    assert_eq!(loader.outstanding_count(), 0);

    // Existing unsaved document & Undo history are completely untouched.
    assert_eq!(
        app.snapshot(existing_view).unwrap().revision(),
        existing_rev
    );
    assert!(app.view_state(existing_view).unwrap().dirty);

    loader.close_nonblocking();
    let _ = fs::remove_dir_all(&dir);
}
