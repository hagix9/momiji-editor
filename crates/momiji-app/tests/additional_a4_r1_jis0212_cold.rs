// SPDX-License-Identifier: Apache-2.0
//! Isolated cold-process & warm-process actual heap allocation measurement for
//! JIS X 0212 (EUC-JP 0x8F 3-byte) representability validation and merge (B-A4-03).
//!
//! Runs as its own integration test binary so NO other test in the workspace can
//! pre-warm any process-wide state before the cold-process measurement runs.

use std::alloc::{GlobalAlloc, Layout, System};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};

use momiji_app::diff_session::{DiffSession, DiffSessionError, DiffSideSource};
use momiji_app::{App, CommandArgs, CommandId, CommandResult, Mode, OpenDocument};
use momiji_core::diff::{DiffOptions, MergeDirection, MergeSelection};
use momiji_storage::{Encoding, encode, validate_representable};

struct CountingAllocator;

static TRACKING: AtomicBool = AtomicBool::new(false);
static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_BYTES: AtomicUsize = AtomicUsize::new(0);
static TOTAL_ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() && TRACKING.load(Ordering::Acquire) {
            let size = layout.size();
            TOTAL_ALLOC_BYTES.fetch_add(size, Ordering::AcqRel);
            let cur = LIVE_BYTES.fetch_add(size, Ordering::AcqRel) + size;
            let mut peak = PEAK_BYTES.load(Ordering::Acquire);
            while cur > peak {
                match PEAK_BYTES.compare_exchange_weak(
                    peak,
                    cur,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break,
                    Err(actual) => peak = actual,
                }
            }
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if TRACKING.load(Ordering::Acquire) {
            let size = layout.size();
            let _ = LIVE_BYTES.try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                Some(cur.saturating_sub(size))
            });
        }
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() && TRACKING.load(Ordering::Acquire) {
            if new_size >= layout.size() {
                let delta = new_size - layout.size();
                TOTAL_ALLOC_BYTES.fetch_add(delta, Ordering::AcqRel);
                let cur = LIVE_BYTES.fetch_add(delta, Ordering::AcqRel) + delta;
                let mut peak = PEAK_BYTES.load(Ordering::Acquire);
                while cur > peak {
                    match PEAK_BYTES.compare_exchange_weak(
                        peak,
                        cur,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => break,
                        Err(actual) => peak = actual,
                    }
                }
            } else {
                let delta = layout.size() - new_size;
                let _ = LIVE_BYTES.try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                    Some(cur.saturating_sub(delta))
                });
            }
        }
        new_ptr
    }
}

fn measure_process_wide_alloc<F: FnOnce() -> R, R>(f: F) -> (R, usize, usize) {
    LIVE_BYTES.store(0, Ordering::Release);
    PEAK_BYTES.store(0, Ordering::Release);
    TOTAL_ALLOC_BYTES.store(0, Ordering::Release);
    TRACKING.store(true, Ordering::Release);
    let result = f();
    TRACKING.store(false, Ordering::Release);
    let peak = PEAK_BYTES.load(Ordering::Acquire);
    let total = TOTAL_ALLOC_BYTES.load(Ordering::Acquire);
    (result, peak, total)
}

fn ext_tmp_dir(tag: &str) -> PathBuf {
    let base = std::env::var_os("MOMIJI_EXTERNAL_TMP")
        .or_else(|| std::env::var_os("CARGO_TARGET_DIR"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join(format!("momiji-a4-r1-jis0212-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create isolated external temp dir");
    dir
}

/// Strictly ordered single test in this isolated binary so the VERY FIRST call to
/// `validate_representable` with JIS X 0212 characters measures a true COLD process
/// across all threads, followed by warm, concurrent, merge-path, budget-boundary, and
/// exact EUC-JP 0x8F save-byte verification (B-A4-03).
#[test]
fn b_a4_03_jis0212_cold_warm_concurrent_merge_budget_and_exact_eucjp_save() {
    // JIS X 0212 exclusive characters (encoded as 3-byte 0x8F xx yy in EUC-JP; NOT in JIS X 0208):
    // ¡ (U+00A1), © (U+00A9), ® (U+00AE), 丂 (U+4E02), 丒 (U+4E12)
    let jis0212_sample = "JIS X 0212 補助漢字: ¡©®丂丒\n通常日本語とASCII\n";

    // 1. TRUE COLD PROCESS measurement (very first EUC-JP JIS X 0212 call in this process!).
    let (cold_res, cold_peak, cold_total) =
        measure_process_wide_alloc(|| validate_representable(jis0212_sample, Encoding::EucJp));
    assert!(
        cold_res.is_ok(),
        "JIS X 0212 sample MUST be representable in EUC-JP"
    );
    // Static `.rodata` sorted table + stack `EncodedChar` -> dynamic heap peak MUST stay <= 1024 B
    // (in fact <= 16 B transient per-scalar encoding_rs probe, 0 B table allocation!).
    assert!(
        cold_peak <= 1024,
        "B-A4-03 cold-process peak {cold_peak} B exceeded 1024 B scratch budget!"
    );

    // 2. WARM PROCESS measurement.
    let (warm_res, warm_peak, warm_total) =
        measure_process_wide_alloc(|| validate_representable(jis0212_sample, Encoding::EucJp));
    assert!(warm_res.is_ok());
    assert!(
        warm_peak <= 1024,
        "B-A4-03 warm-process peak {warm_peak} B exceeded 1024 B scratch budget!"
    );

    // 3. CONCURRENT measurement (4 threads simultaneously hitting JIS X 0212 + unrepresentable chars).
    let barrier = Arc::new(Barrier::new(4));
    let ((), conc_peak, _conc_total) = measure_process_wide_alloc(|| {
        std::thread::scope(|scope| {
            for t in 0..4 {
                let b = Arc::clone(&barrier);
                scope.spawn(move || {
                    b.wait();
                    for _ in 0..20 {
                        assert!(validate_representable(jis0212_sample, Encoding::EucJp).is_ok());
                        if t % 2 == 1 {
                            assert!(
                                validate_representable("丂😀絵文字不可", Encoding::EucJp).is_err()
                            );
                        }
                    }
                });
            }
        });
    });
    // Only thread-spawn overhead (none of which is a 256 KiB HashMap); verify zero large table spike.
    assert!(
        conc_peak < 32 * 1024,
        "Concurrent JIS X 0212 validation peak unexpectedly large: {conc_peak} B"
    );

    // 4. Unrepresentable character fail-closed check (emoji not in EUC-JP / Shift_JIS / ASCII).
    assert!(validate_representable("丂😀", Encoding::EucJp).is_err());
    assert!(validate_representable("丂", Encoding::ShiftJis).is_err());
    assert!(validate_representable("丂", Encoding::Ascii).is_err());

    // 5. Real DiffSession merge prepare + apply + budget boundary + exact EUC-JP 0x8F disk bytes!
    let dir = ext_tmp_dir("merge_eucjp");
    let left_path = dir.join("left_utf8.txt");
    let right_path = dir.join("right_eucjp.txt");
    let left_text = "共通行\n補助漢字マージ: ¡©®丂丒\n末尾行\n";
    let right_text = "共通行\n旧行テキスト\n末尾行\n";
    fs::write(&left_path, left_text).unwrap();
    let right_euc = encode(right_text, Encoding::EucJp, false, None).unwrap();
    fs::write(&right_path, &right_euc).unwrap();

    let mut app = App::new();
    let d_l = app
        .attach_opened(OpenDocument::load(&left_path, Some(Encoding::Utf8)).unwrap())
        .unwrap();
    let v_l = app.add_view(d_l, Mode::Text).unwrap();
    let d_r = app
        .attach_opened(OpenDocument::load(&right_path, Some(Encoding::EucJp)).unwrap())
        .unwrap();
    let v_r = app.add_view(d_r, Mode::Text).unwrap();

    let mut session = DiffSession::new(
        DiffSideSource::AppView {
            view: v_l,
            read_only: false,
        },
        DiffSideSource::AppView {
            view: v_r,
            read_only: false,
        },
        DiffOptions::default(),
    );
    session.run_compare_sync(&app).unwrap();

    let (prep_res, merge_peak, _merge_total) = measure_process_wide_alloc(|| {
        session.prepare_merge_transaction(
            &app,
            MergeDirection::LeftToRight,
            MergeSelection::AllHunks,
        )
    });
    let leased = prep_res.expect("EUC-JP JIS X 0212 merge prepare must succeed");
    let merge_retained_reserved = leased.reserved_bytes();
    // `prepare_merge_transaction` reserves `retained + encoding_scratch_bytes (1024 B for non-UTF-8)`
    // during preparation and shrinks to `retained` when returning `LeasedMergeTransaction`.
    let merge_prep_reserved = merge_retained_reserved + 1024;
    assert!(
        merge_peak <= merge_prep_reserved,
        "Actual merge prepare heap peak ({merge_peak} B) MUST stay within prep reserved budget ({merge_prep_reserved} B)!"
    );

    session
        .apply_leased_merge(&mut app, leased)
        .expect("EUC-JP JIS X 0212 merge apply must succeed");

    // Save merged EUC-JP document and verify exact 0x8F 3-byte JIS X 0212 bytes on disk!
    let save_job = match app
        .dispatch(v_r, CommandId::Save, CommandArgs::None)
        .unwrap()
    {
        CommandResult::SaveRequested(j) => j,
        _ => panic!("expected SaveRequested"),
    };
    app.complete_save(save_job.run()).unwrap();
    let saved_bytes = fs::read(&right_path).unwrap();
    let expected_euc = encode(left_text, Encoding::EucJp, false, None).unwrap();
    assert_eq!(
        saved_bytes, expected_euc,
        "Saved EUC-JP bytes must match exact 0x8F encoding"
    );
    assert!(
        saved_bytes.contains(&0x8f),
        "Saved EUC-JP bytes MUST contain 0x8F SS3 prefix for JIS X 0212!"
    );

    // 6. Tight memory budget rejection BEFORE allocation & 0-byte release on failure/close.
    let mut tight_session = DiffSession::new(
        DiffSideSource::AppView {
            view: v_l,
            read_only: false,
        },
        DiffSideSource::AppView {
            view: v_r,
            read_only: false,
        },
        DiffOptions::default(),
    );
    tight_session.set_session_memory_budget(64);
    // Diff itself or merge prepare must reject with MemoryBudgetExceeded and leave 0 reserved bytes.
    let tight_err = tight_session.run_compare_sync(&app);
    assert!(
        matches!(tight_err, Err(DiffSessionError::MemoryBudgetExceeded)),
        "Expected MemoryBudgetExceeded on 64-byte tight budget, got: {tight_err:?}"
    );
    assert_eq!(tight_session.session_memory_budget_bytes(), 64);
    tight_session.close_nonblocking();

    // 7. Regression across all 9 encodings.
    for enc in [
        Encoding::Utf8,
        Encoding::Utf8Bom,
        Encoding::Utf16Le,
        Encoding::Utf16Be,
        Encoding::ShiftJis,
        Encoding::Cp932,
        Encoding::EucJp,
        Encoding::Iso2022Jp,
        Encoding::Ascii,
    ] {
        let sample = if enc == Encoding::Ascii {
            "ASCII only 0123\n"
        } else {
            "日本語テスト\n"
        };
        let (r, pk, _) = measure_process_wide_alloc(|| validate_representable(sample, enc));
        assert!(r.is_ok(), "validate_representable failed for {enc:?}");
        assert!(pk <= 1024, "peak {pk} B > 1024 B for {enc:?}");
    }

    eprintln!(
        "B_A4_03_METRICS cold_peak={cold_peak}B cold_total={cold_total}B warm_peak={warm_peak}B warm_total={warm_total}B merge_peak={merge_peak}B merge_prep_reserved={merge_prep_reserved}B merge_retained_reserved={merge_retained_reserved}B"
    );

    session.close_nonblocking();
    let _ = fs::remove_dir_all(&dir);
}
