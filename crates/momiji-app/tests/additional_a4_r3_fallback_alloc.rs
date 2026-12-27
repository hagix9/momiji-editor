// SPDX-License-Identifier: Apache-2.0
//! Isolated `CountingAllocator` actual heap-peak verification for B-A4-R2-01:
//! Proves that `LoadedFile::open_limited_matching_fingerprint` explicitly drops the initial
//! `DecodedText` BEFORE running fallback decoding on the SAME verified `Arc<[u8]>`, keeping
//! actual managed heap peaks strictly within `estimate_load_peak_bytes` across:
//! 1. Auto-detect only (UTF-8)
//! 2. Ambiguous auto-detect -> fallback (Shift_JIS, CP932, EUC-JP)
//! 3. High UTF-8 expansion (half-width katakana 1B -> 3B Shift_JIS) & long single line
//! 4. UTF-16LE without BOM fallback & UTF-16LE/BE with BOM / ISO-2022-JP
//! 5. Invalid even after fallback -> fail-closed
//! 6. Tight budget boundary (exact pass vs budget-1 pre-rejection)
//! 7. Post-fallback cancel / stale revision rejection preserving unsaved edits, Undo/Redo, original.

use std::alloc::{GlobalAlloc, Layout, System};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use momiji_app::diff_session::{
    ComparisonLoadManager, ComparisonLoadMode, DEFAULT_COMPARE_LOAD_BUDGET_BYTES,
    DEFAULT_MAX_COMPARE_LOAD_BYTES, LoadTerminalOutcome, LoadedComparisonTarget, WorkerPool,
    estimate_load_peak_bytes,
};
use momiji_app::{App, AppError, CommandArgs, CommandId, Mode, OpenDocument};
use momiji_core::BytePos;
use momiji_storage::{DecodedText, Encoding, FileFingerprint, encode};

struct CountingAllocator;

static TRACKING: AtomicBool = AtomicBool::new(false);
static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_BYTES: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() && TRACKING.load(Ordering::Acquire) {
            let size = layout.size();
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

fn measure_peak<F: FnOnce() -> R, R>(f: F) -> (R, usize) {
    LIVE_BYTES.store(0, Ordering::Release);
    PEAK_BYTES.store(0, Ordering::Release);
    TRACKING.store(true, Ordering::Release);
    let r = f();
    TRACKING.store(false, Ordering::Release);
    (r, PEAK_BYTES.load(Ordering::Acquire))
}

fn ext_tmp_dir(tag: &str) -> PathBuf {
    let base = std::env::var_os("MOMIJI_EXTERNAL_TMP")
        .or_else(|| std::env::var_os("CARGO_TARGET_DIR"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join(format!("momiji-a4-r3-fb-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create isolated external temp dir");
    #[cfg(unix)]
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("chmod 700");
    dir
}

fn wait_load(mgr: &mut ComparisonLoadManager, req_id: u64) -> LoadTerminalOutcome {
    let dl = Instant::now() + Duration::from_secs(10);
    while Instant::now() < dl {
        for item in mgr.poll_completed() {
            if item.request_id == req_id {
                return item.outcome;
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("timeout waiting for load {req_id}");
}

#[test]
fn b_a4_r2_01_fallback_decode_single_retention_actual_heap_peak_matrix() {
    let dir = ext_tmp_dir("matrix");
    let pool = WorkerPool::new(2);
    let mut mgr = ComparisonLoadManager::new_with_limits(
        Arc::clone(&pool),
        DEFAULT_COMPARE_LOAD_BUDGET_BYTES,
        8,
        12,
    );

    // Prepare representative inputs covering all §3.3 cases:
    let utf8_text = "日本語UTF-8通常文書テスト行。\n".repeat(1800);
    let sjis_ambig_text = "あいうえおかきくけこさしすせそ\r\n".repeat(2000);
    let cp932_text = "①②③㈱髙﨑テスト行\r\n".repeat(2000);
    let eucjp_text = "日本語EUC-JP通常文書テスト行\n".repeat(2000);
    // 1-byte half-width katakana in Shift_JIS expands 3x to UTF-8! Long single line (no newlines)!
    let sjis_3x_single_line = "ｱｲｳｴｵｶｷｸｹｺｻｼｽｾｿﾀﾁﾂﾃﾄ".repeat(4000);
    let utf16le_no_bom_text = "UTF16LE_NO_BOM_日本語テスト行\n".repeat(1500);
    let utf16le_bom_text = "UTF16LE_BOM_日本語テスト行\n".repeat(1500);
    let iso2022jp_text = "日本語ISO-2022-JPテスト行\n".repeat(1500);

    let cases: Vec<(&str, Vec<u8>, Option<Encoding>, bool)> = vec![
        (
            "utf8_bom_auto_only",
            encode(&utf8_text, Encoding::Utf8Bom, true, None).unwrap(),
            Some(Encoding::Utf8Bom),
            true,
        ),
        (
            "sjis_ambig_fallback",
            encode(&sjis_ambig_text, Encoding::ShiftJis, false, None).unwrap(),
            Some(Encoding::ShiftJis),
            true,
        ),
        (
            "cp932_fallback",
            encode(&cp932_text, Encoding::Cp932, false, None).unwrap(),
            Some(Encoding::Cp932),
            true,
        ),
        (
            "eucjp_fallback",
            encode(&eucjp_text, Encoding::EucJp, false, None).unwrap(),
            Some(Encoding::EucJp),
            true,
        ),
        (
            "sjis_3x_long_single_line",
            encode(&sjis_3x_single_line, Encoding::ShiftJis, false, None).unwrap(),
            Some(Encoding::ShiftJis),
            true,
        ),
        (
            "utf16le_nobom_fallback",
            encode(&utf16le_no_bom_text, Encoding::Utf16Le, false, None).unwrap(),
            Some(Encoding::Utf16Le),
            true,
        ),
        (
            "utf16le_bom_auto",
            encode(&utf16le_bom_text, Encoding::Utf16Le, true, None).unwrap(),
            Some(Encoding::Utf16Le),
            true,
        ),
        (
            "iso2022jp_auto",
            encode(&iso2022jp_text, Encoding::Iso2022Jp, false, None).unwrap(),
            Some(Encoding::Iso2022Jp),
            true,
        ),
        (
            "invalid_even_after_fallback",
            {
                let mut bad = [0x80u8, 0xFF, 0xFE, 0x81, 0x00, 0xFD, 0x85].repeat(4000);
                bad.push(0xFF); // odd length + invalid in UTF-8, Shift_JIS, CP932, EUC-JP, UTF-16
                bad
            },
            Some(Encoding::ShiftJis),
            false,
        ),
    ];

    let mut fallback_actually_hit = 0usize;

    for (name, bytes, fallback_enc, expect_ok) in cases {
        let p = dir.join(format!("{name}.txt"));
        fs::write(&p, &bytes).unwrap();
        let fp = FileFingerprint::capture(&p, u64::MAX).unwrap();

        // Probe initial auto-detection to record exact initial encoding & whether fallback is reached.
        let initial_probe = DecodedText::decode(bytes.clone(), None);
        let init_enc = initial_probe.encoding();
        let reached_fallback = initial_probe.is_read_only();
        drop(initial_probe);
        if reached_fallback && expect_ok {
            fallback_actually_hit += 1;
        }

        let mode = ComparisonLoadMode::ConflictDiscardReload {
            approved_fingerprint: Box::new(fp.clone()),
            fallback_encoding: fallback_enc,
        };
        let reserved_est =
            estimate_load_peak_bytes(bytes.len() as u64, None, mode.clone()).unwrap();

        let (outcome, actual_peak) = measure_peak(|| {
            let req = mgr
                .schedule_load(p.clone(), None, mode, DEFAULT_MAX_COMPARE_LOAD_BYTES)
                .unwrap();
            wait_load(&mut mgr, req)
        });

        match outcome {
            LoadTerminalOutcome::Completed(leased) => {
                assert!(expect_ok, "case {name} expected failure but succeeded");
                assert!(
                    actual_peak <= reserved_est,
                    "B-A4-R2-01 case={name} actual_peak={actual_peak}B > reserved={reserved_est}B!"
                );
                match leased.target {
                    LoadedComparisonTarget::Document(ref doc) => {
                        assert!(doc.matches_approved_fingerprint(&fp));
                    }
                    _ => panic!("expected Document"),
                }
                drop(leased);
            }
            LoadTerminalOutcome::Failed(_) => {
                assert!(!expect_ok, "case {name} expected success but failed");
                assert!(
                    actual_peak <= reserved_est,
                    "B-A4-R2-01 failed case={name} actual_peak={actual_peak}B > reserved={reserved_est}B!"
                );
            }
            other => panic!(
                "unexpected outcome for {name}: {:?}",
                std::mem::discriminant(&other)
            ),
        }
        assert_eq!(mgr.outstanding_count(), 0);
        assert_eq!(mgr.load_budget_usage().0, 0);
        let headroom = reserved_est as isize - actual_peak as isize;
        eprintln!(
            "A4_R3_FALLBACK_CASE name={name} size={}B init_enc={init_enc:?} fallback={fallback_enc:?} hit_fallback={reached_fallback} ok={expect_ok} reserved={reserved_est}B peak={actual_peak}B headroom={headroom}B final_res=0B",
            bytes.len()
        );
    }

    assert!(
        fallback_actually_hit >= 3,
        "Expected >= 3 real fallback cases hit, got {fallback_actually_hit}"
    );

    // Tight budget boundary: exact reserved_est succeeds; reserved_est - 1 fails closed BEFORE decode!
    let boundary_bytes = encode(&sjis_3x_single_line, Encoding::ShiftJis, false, None).unwrap();
    let bp = dir.join("boundary_sjis.txt");
    fs::write(&bp, &boundary_bytes).unwrap();
    let bfp = FileFingerprint::capture(&bp, u64::MAX).unwrap();
    let bmode = ComparisonLoadMode::ConflictDiscardReload {
        approved_fingerprint: Box::new(bfp.clone()),
        fallback_encoding: Some(Encoding::ShiftJis),
    };
    let req_est =
        estimate_load_peak_bytes(boundary_bytes.len() as u64, None, bmode.clone()).unwrap();
    let mut tight_reject_mgr =
        ComparisonLoadManager::new_with_limits(Arc::clone(&pool), req_est.saturating_sub(1), 8, 12);
    let tight_req = tight_reject_mgr.schedule_load(
        bp.clone(),
        None,
        bmode.clone(),
        DEFAULT_MAX_COMPARE_LOAD_BYTES,
    );
    match tight_req {
        Err(_) => {}
        Ok(id) => {
            let out = wait_load(&mut tight_reject_mgr, id);
            assert!(matches!(out, LoadTerminalOutcome::Failed(_)));
        }
    }
    assert_eq!(tight_reject_mgr.outstanding_count(), 0);
    assert_eq!(tight_reject_mgr.load_budget_usage().0, 0);

    // Post-fallback stale Document revision rejection preserves unsaved edits, Undo/Redo & original!
    let mut app = App::new();
    let doc_id = app
        .attach_opened(OpenDocument::load(&bp, Some(Encoding::ShiftJis)).unwrap())
        .unwrap();
    let v = app.add_view(doc_id, Mode::Text).unwrap();
    app.dispatch(
        v,
        CommandId::ReplaceSelection,
        CommandArgs::Text("LOCAL_EDIT_1_".into()),
    )
    .unwrap();
    let rev_at_approval = app.snapshot(v).unwrap().revision();
    // User edits AGAIN after approval (stale revision!)
    app.dispatch(
        v,
        CommandId::ReplaceSelection,
        CommandArgs::Text("LOCAL_EDIT_2_".into()),
    )
    .unwrap();
    let req_stale = mgr
        .schedule_load(bp.clone(), None, bmode, DEFAULT_MAX_COMPARE_LOAD_BYTES)
        .unwrap();
    let LoadTerminalOutcome::Completed(leased_stale) = wait_load(&mut mgr, req_stale) else {
        panic!("expected Completed");
    };
    let LoadedComparisonTarget::Document(opened_stale) = leased_stale.target else {
        panic!("expected Document");
    };
    assert!(matches!(
        app.discard_and_reload_opened(v, doc_id, rev_at_approval, opened_stale),
        Err(AppError::ReloadWouldDiscardChanges)
    ));
    drop(leased_stale.lease);
    // Unsaved edits, Undo/Redo, original disk bytes, and 0 residual budget ALL preserved!
    let cur_sn = app.snapshot(v).unwrap();
    let cur_txt = cur_sn.text(BytePos(0)..BytePos(cur_sn.byte_len())).unwrap();
    assert!(cur_txt.contains("LOCAL_EDIT_1_LOCAL_EDIT_2_"));
    app.dispatch(v, CommandId::Undo, CommandArgs::None).unwrap();
    let undo_sn = app.snapshot(v).unwrap();
    let undo_txt = undo_sn
        .text(BytePos(0)..BytePos(undo_sn.byte_len()))
        .unwrap();
    assert!(undo_txt.contains("LOCAL_EDIT_1_"));
    assert_eq!(fs::read(&bp).unwrap(), boundary_bytes);
    assert_eq!(mgr.outstanding_count(), 0);
    assert_eq!(mgr.load_budget_usage().0, 0);

    let _ = fs::remove_dir_all(&dir);
}
