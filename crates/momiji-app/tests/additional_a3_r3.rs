// SPDX-License-Identifier: Apache-2.0

//! Additional Phase A-3-R3 verification tests:
//! - B-A3-R2-01: Strict stage-peak memory budget accounting for async comparison loading across
//!   all 9 encodings (both ReadOnlyDiskSnapshot and EditableDocument paths), auto-detection,
//!   large Boundary tables (> 4,096 bytes), high-expansion Shift_JIS/CP932 halfwidth katakana,
//!   UTF-16 surrogate pairs, ISO-2022-JP state transitions, UTF-8 BOM addition, invalid byte
//!   expansion, exact String/Vec capacity verification, post-drop reservation shrink, Document
//!   attachment boundary, and leak-free recovery.
//! - B-A3-R2-02: Bounded total outstanding requests (active + queued + uncollected terminal
//!   events) with deterministic Barrier tests proving zero unbounded accumulation, zero silent
//!   eviction, exact-once terminal event delivery, active-cancel real-exit permit/lease holding,
//!   explicit close vs Drop semantics, and 3-way WorkerPool contention under cap 2.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use momiji_app::diff_session::{
    ComparisonLoadError, ComparisonLoadManager, ComparisonLoadMode,
    DEFAULT_COMPARE_LOAD_BUDGET_BYTES, DEFAULT_MAX_COMPARE_LOAD_BYTES, DiffSession, DiffSideSource,
    LoadScheduleError, LoadTerminalOutcome, LoadedComparisonTarget, WorkerKind, WorkerPool,
    estimate_load_peak_bytes, load_comparison_source_checked,
};
use momiji_app::{App, Mode};
use momiji_core::diff::{DiffOptions, MergeDirection, MergeSelection};
use momiji_storage::{Encoding, boundary_entry_size_bytes, encode, max_boundary_table_bytes};

fn ext_tmp_dir(tag: &str) -> PathBuf {
    let base = std::env::var_os("MOMIJI_EXTERNAL_TMP")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join(format!("momiji_a3r3_{tag}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create external temp dir");
    dir
}

#[test]
fn b_a3_r2_01_all_nine_encodings_exact_capacity_large_boundary_table_and_bom() {
    let dir = ext_tmp_dir("b_a3_r2_01_enc");

    // 1. All 9 encodings across BOTH ReadOnlyDiskSnapshot AND EditableDocument, including:
    //    - UTF-8 BOM prefix preservation
    //    - UTF-16 surrogate pairs (🍁😀)
    //    - Shift_JIS / CP932 halfwidth katakana (3x UTF-8 expansion)
    //    - ISO-2022-JP repeated ASCII <-> JIS X 0208 state transitions
    let sample_ja_bom = "紅葉エディタA3R3検証\r\n半角ｶﾅｱｲｳｴｵ\n2行目\n";
    let sample_utf16_surrogate = "🍁Momiji😀サロゲートペア検証\nLine2\r\n";
    let sample_iso = "ASCII_1紅葉漢字ASCII_2比較検証ASCII_3\n";
    let sample_euc = "紅葉エディタEUC検証\n日本語テスト\n";
    let sample_ascii = "Momiji Editor ASCII-only test\nSecond line\n";

    let cases: Vec<(&str, &str, Encoding, bool)> = vec![
        ("utf8.txt", sample_ja_bom, Encoding::Utf8, false),
        ("utf8_bom.txt", sample_ja_bom, Encoding::Utf8Bom, true),
        (
            "utf16le.txt",
            sample_utf16_surrogate,
            Encoding::Utf16Le,
            true,
        ),
        (
            "utf16be.txt",
            sample_utf16_surrogate,
            Encoding::Utf16Be,
            true,
        ),
        ("sjis.txt", sample_ja_bom, Encoding::ShiftJis, false),
        ("cp932.txt", sample_ja_bom, Encoding::Cp932, false),
        ("eucjp.txt", sample_euc, Encoding::EucJp, false),
        ("iso2022jp.txt", sample_iso, Encoding::Iso2022Jp, false),
        ("ascii.txt", sample_ascii, Encoding::Ascii, false),
    ];

    let mut app = App::new();
    for (name, expected, enc, bom) in &cases {
        let path = dir.join(name);
        let bytes = encode(expected, *enc, *bom, None).expect("encode fixture");
        fs::write(&path, &bytes).unwrap();
        let file_len = bytes.len() as u64;

        // (a) ReadOnlyDiskSnapshot path: exact capacity == len, BOM preserved for UTF-8 BOM.
        let ro_peak = estimate_load_peak_bytes(
            file_len,
            Some(*enc),
            ComparisonLoadMode::ReadOnlyDiskSnapshot,
        )
        .expect("ro peak");
        let ro = load_comparison_source_checked(
            &path,
            Some(*enc),
            ComparisonLoadMode::ReadOnlyDiskSnapshot,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
            ro_peak,
            None,
        )
        .unwrap_or_else(|e| panic!("RO load failed for {name}: {e}"));
        match ro {
            LoadedComparisonTarget::ReadOnlyDecoded(d) => {
                assert_eq!(
                    d.text.capacity(),
                    d.text.len(),
                    "RO String must use exact capacity without doubling waste ({name})"
                );
                if *enc == Encoding::Utf8Bom {
                    assert!(
                        d.text.starts_with('\u{FEFF}'),
                        "UTF-8 BOM must be preserved"
                    );
                    assert_eq!(d.text.strip_prefix('\u{FEFF}').unwrap(), *expected);
                } else {
                    assert_eq!(d.text, *expected);
                }
                assert_eq!(d.encoding, *enc);
                assert!(d.text.capacity() * 2 <= ro_peak);
            }
            _ => panic!("expected ReadOnlyDecoded"),
        }

        // (b) EditableDocument path: verify exact capacity breakdown & formal App::attach_opened handoff!
        let ed_peak =
            estimate_load_peak_bytes(file_len, Some(*enc), ComparisonLoadMode::EditableDocument)
                .expect("ed peak");
        let ed = load_comparison_source_checked(
            &path,
            Some(*enc),
            ComparisonLoadMode::EditableDocument,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
            ed_peak,
            None,
        )
        .unwrap_or_else(|e| panic!("Editable load failed for {name}: {e}"));
        match ed {
            LoadedComparisonTarget::Document(doc) => {
                let bd = doc.capacity_breakdown();
                assert_eq!(bd.raw_len, bytes.len());
                // R6 cycle 2: non-UTF-8/lossy sources are Lazy — no retained decoded
                // String (capacity 0) with exact recorded length; materialization on
                // demand must still be exact-capacity. Shared/Owned retained forms keep
                // the exact-capacity invariant directly.
                assert_eq!(
                    bd.text_len,
                    expected.len(),
                    "DecodedText length must be exact ({name})"
                );
                assert!(
                    bd.text_capacity == 0 || bd.text_capacity == bd.text_len,
                    "retained DecodedText capacity must be absent (Lazy) or exact ({name})"
                );
                if let std::borrow::Cow::Owned(materialized) = doc.text() {
                    assert_eq!(
                        materialized.capacity(),
                        materialized.len(),
                        "materialized DecodedText String must be exact-capacity ({name})"
                    );
                }
                assert!(
                    bd.total_allocated_bytes() <= ed_peak,
                    "actual allocated {} must stay <= peak estimate {} ({name})",
                    bd.total_allocated_bytes(),
                    ed_peak
                );
                assert_eq!(doc.text(), *expected);
                let doc_id = app.attach_opened(doc).expect("attach_opened succeeds");
                let view = app.add_view(doc_id, Mode::Text).expect("add_view succeeds");
                assert_eq!(app.file_info(view).unwrap().encoding, *enc);
            }
            _ => panic!("expected Document"),
        }
    }

    // 2. Auto-detection path (None encoding) on UTF-8 BOM and ISO-2022-JP.
    let auto_ro = load_comparison_source_checked(
        &dir.join("utf8_bom.txt"),
        None,
        ComparisonLoadMode::ReadOnlyDiskSnapshot,
        DEFAULT_MAX_COMPARE_LOAD_BYTES,
        DEFAULT_COMPARE_LOAD_BUDGET_BYTES,
        None,
    )
    .expect("UTF-8 BOM auto-detection succeeds");
    assert!(
        matches!(auto_ro, LoadedComparisonTarget::ReadOnlyDecoded(d) if d.encoding == Encoding::Utf8Bom)
    );

    // 3. Large Boundary table exceeding the old fixed 4,096-byte assumption!
    //    260 KiB Shift_JIS halfwidth katakana -> ~260 boundary entries * 24 bytes = > 6,200 bytes > 4,096!
    let big_hw: String = "ｱｲｳｴｵｶｷｸｹｺ".repeat(26_000); // 260,000 SJIS bytes -> 780,000 UTF-8 bytes
    let big_sjis_bytes = encode(&big_hw, Encoding::ShiftJis, false, None).unwrap();
    assert_eq!(big_sjis_bytes.len(), 260_000);
    let big_sjis_path = dir.join("big_boundary_sjis.txt");
    fs::write(&big_sjis_path, &big_sjis_bytes).unwrap();

    let est_boundary_bytes = max_boundary_table_bytes(big_sjis_bytes.len()).unwrap();
    assert!(
        est_boundary_bytes > 4096,
        "boundary table estimate ({est_boundary_bytes}) must exceed old 4096 constant"
    );

    let ed_big_peak = estimate_load_peak_bytes(
        big_sjis_bytes.len() as u64,
        Some(Encoding::ShiftJis),
        ComparisonLoadMode::EditableDocument,
    )
    .unwrap();
    // Tight budget 1 byte below peak -> rejected BEFORE reading!
    let rej = load_comparison_source_checked(
        &big_sjis_path,
        Some(Encoding::ShiftJis),
        ComparisonLoadMode::EditableDocument,
        DEFAULT_MAX_COMPARE_LOAD_BYTES,
        ed_big_peak - 1,
        None,
    );
    assert!(matches!(
        rej,
        Err(ComparisonLoadError::MemoryBudgetExceeded)
    ));

    // Exact peak budget -> succeeds and actual boundary capacity > 4096 is strictly accounted!
    let ok_big = load_comparison_source_checked(
        &big_sjis_path,
        Some(Encoding::ShiftJis),
        ComparisonLoadMode::EditableDocument,
        DEFAULT_MAX_COMPARE_LOAD_BYTES,
        ed_big_peak,
        None,
    )
    .expect("exact peak budget succeeds for large boundary table input");
    match ok_big {
        LoadedComparisonTarget::Document(doc) => {
            let bd = doc.capacity_breakdown();
            assert!(
                bd.boundaries_capacity_bytes > 4096,
                "actual boundary table ({}) must exceed 4096 bytes",
                bd.boundaries_capacity_bytes
            );
            assert_eq!(
                bd.boundaries_capacity_bytes,
                bd.boundaries_len * boundary_entry_size_bytes(),
                "boundaries Vec must use exact capacity with zero doubling overhead"
            );
            // R6 cycle 2: Shift_JIS sources are Lazy (no retained text capacity);
            // the recorded decoded length remains exact.
            assert_eq!(bd.text_len, 780_000);
            assert!(
                bd.text_capacity == 0 || bd.text_capacity == 780_000,
                "retained text capacity must be absent (Lazy) or exact"
            );
            assert!(bd.boundaries_capacity_bytes <= est_boundary_bytes);
            assert!(bd.total_allocated_bytes() <= ed_big_peak);
        }
        _ => panic!("expected Document"),
    }

    // 4. Invalid UTF-8 bytes expansion (U+FFFD = 3 bytes/byte): exact capacity still <= peak estimate!
    let bad_utf8 = vec![0xFFu8; 4096];
    let bad_path = dir.join("bad_utf8.txt");
    fs::write(&bad_path, &bad_utf8).unwrap();
    let bad_peak = estimate_load_peak_bytes(
        bad_utf8.len() as u64,
        Some(Encoding::Utf8),
        ComparisonLoadMode::EditableDocument,
    )
    .unwrap();
    let bad_loaded = load_comparison_source_checked(
        &bad_path,
        Some(Encoding::Utf8),
        ComparisonLoadMode::EditableDocument,
        DEFAULT_MAX_COMPARE_LOAD_BYTES,
        bad_peak,
        None,
    )
    .expect("invalid UTF-8 loads as read-only Document within strict 3x U+FFFD budget");
    match bad_loaded {
        LoadedComparisonTarget::Document(doc) => {
            assert!(doc.is_read_only_invalid());
            let bd = doc.capacity_breakdown();
            assert_eq!(bd.text_len, 4096 * 3);
            // R6 cycle 2: lossy UTF-8 sources are Lazy (no retained capacity).
            assert!(
                bd.text_capacity == 0 || bd.text_capacity == 4096 * 3,
                "retained text capacity must be absent (Lazy) or exact"
            );
            assert!(bd.total_allocated_bytes() <= bad_peak);
        }
        _ => panic!("expected Document"),
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn b_a3_r2_01_peak_reservation_held_during_clone_and_budget_recovery() {
    let dir = ext_tmp_dir("b_a3_r2_01_peak");
    let pool = WorkerPool::new(2);

    let payload = "紅葉エディタ予算検証行データ\n".repeat(400); // ~17.6 KiB UTF-8
    let p_bom = dir.join("bom_target.txt");
    let bytes = encode(&payload, Encoding::Utf8Bom, true, None).unwrap();
    fs::write(&p_bom, &bytes).unwrap();

    let expected_peak = estimate_load_peak_bytes(
        bytes.len() as u64,
        Some(Encoding::Utf8Bom),
        ComparisonLoadMode::ReadOnlyDiskSnapshot,
    )
    .unwrap();

    // Budget sized for exactly this file + request slot metadata.
    let mut loader =
        ComparisonLoadManager::new_with_limits(Arc::clone(&pool), expected_peak + 4096, 4, 6);
    let req = loader
        .schedule_load(
            p_bom.clone(),
            Some(Encoding::Utf8Bom),
            ComparisonLoadMode::ReadOnlyDiskSnapshot,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
        )
        .expect("schedule within budget");

    let mut leased_target = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while leased_target.is_none() && Instant::now() < deadline {
        for item in loader.poll_completed() {
            if item.request_id == req {
                match item.outcome {
                    LoadTerminalOutcome::Completed(t) => leased_target = Some(t),
                    _ => panic!("expected Completed"),
                }
            }
        }
        std::thread::yield_now();
    }
    let leased = leased_target.expect("completed target");
    let (_, reserved_now, peak_observed, active_leases) = loader.load_budget_snapshot();

    // Peak observed MUST have reached at least `expected_peak` (proving peak was held through
    // decode + clone BEFORE shrinking after `drop(loaded)`!).
    assert!(
        peak_observed >= expected_peak,
        "peak_observed ({peak_observed}) must be >= expected_peak ({expected_peak})"
    );
    // Retained reservation after drop(loaded) MUST cover String capacity + Arc<str> handoff + sha256.
    match &leased.target {
        LoadedComparisonTarget::ReadOnlyDecoded(d) => {
            let expected_retained = d.text.capacity() + d.text.len() + d.raw_sha256.capacity();
            assert_eq!(leased.lease.bytes(), expected_retained);
            assert_eq!(reserved_now, expected_retained);
            assert_eq!(active_leases, 1);
            assert!(reserved_now < peak_observed);
        }
        _ => panic!("expected ReadOnlyDecoded"),
    }

    // Dropping the target releases 100% of reserved budget.
    drop(leased);
    let (_, reserved_after, _, leases_after) = loader.load_budget_snapshot();
    assert_eq!(reserved_after, 0);
    assert_eq!(leases_after, 0);
    assert_eq!(loader.outstanding_count(), 0);

    // Symlink rejection releases 100% of leases cleanly.
    #[cfg(unix)]
    {
        let sym = dir.join("sym.txt");
        std::os::unix::fs::symlink(&p_bom, &sym).unwrap();
        let req_sym = loader
            .schedule_load(
                sym,
                Some(Encoding::Utf8Bom),
                ComparisonLoadMode::ReadOnlyDiskSnapshot,
                DEFAULT_MAX_COMPARE_LOAD_BYTES,
            )
            .unwrap();
        let mut got_sym_err = false;
        let deadline2 = Instant::now() + Duration::from_secs(5);
        while !got_sym_err && Instant::now() < deadline2 {
            for item in loader.poll_completed() {
                if item.request_id == req_sym {
                    assert!(matches!(
                        item.outcome,
                        LoadTerminalOutcome::Failed(ComparisonLoadError::File(_))
                    ));
                    got_sym_err = true;
                }
            }
            std::thread::yield_now();
        }
        assert!(got_sym_err);
    }
    assert_eq!(loader.load_budget_usage().0, 0);
    assert_eq!(loader.load_budget_snapshot().3, 0);
    assert_eq!(loader.outstanding_count(), 0);

    loader.close_nonblocking();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn b_a3_r2_02_uncollected_terminal_events_bounded_by_outstanding_cap_with_barrier() {
    let dir = ext_tmp_dir("b_a3_r2_02_term");
    let pool = WorkerPool::new(2);
    let max_queued = 4;
    let max_outstanding = 6;
    let mut loader = ComparisonLoadManager::new_with_limits(
        Arc::clone(&pool),
        DEFAULT_COMPARE_LOAD_BUDGET_BYTES,
        max_queued,
        max_outstanding,
    );

    let f = dir.join("sample.txt");
    fs::write(&f, "hello A-3-R3\n").unwrap();

    // Hold BOTH WorkerPool permits with Barriers so every scheduled request queues.
    let enter_b = Arc::new(Barrier::new(3));
    let release_b = Arc::new(Barrier::new(3));
    let mut blockers = Vec::new();
    for _ in 0..2 {
        let p = Arc::clone(&pool);
        let eb = Arc::clone(&enter_b);
        let rb = Arc::clone(&release_b);
        blockers.push(std::thread::spawn(move || {
            let _permit = p
                .try_acquire_typed(WorkerKind::Compare)
                .expect("acquire blocker permit");
            eb.wait();
            rb.wait();
        }));
    }
    enter_b.wait();
    assert_eq!(pool.in_use(), 2);

    // Reproduce the exact B-A3-R2-02 audit attack:
    // Repeatedly schedule -> cancel/supersede WITHOUT polling terminal events!
    let mut expected_outcomes: BTreeMap<u64, &'static str> = BTreeMap::new();
    for i in 0..max_outstanding {
        let id = loader
            .schedule_load(
                f.clone(),
                Some(Encoding::Utf8),
                ComparisonLoadMode::ReadOnlyDiskSnapshot,
                DEFAULT_MAX_COMPARE_LOAD_BYTES,
            )
            .expect("within max_outstanding");
        if i % 2 == 0 {
            loader.cancel_request(id);
            expected_outcomes.insert(id, "cancelled");
        } else {
            loader.supersede_request(id);
            expected_outcomes.insert(id, "superseded");
        }
        assert_eq!(loader.pending_count(), 0);
        assert_eq!(loader.terminal_events_count(), i + 1);
        assert_eq!(loader.outstanding_count(), i + 1);
    }

    // Even though pending_count == 0, outstanding_count == max_outstanding (6),
    // and all 6 slot leases are held in load_budget!
    assert!(loader.load_budget_usage().0 > 0);
    assert_eq!(loader.load_budget_snapshot().3, max_outstanding);

    // 7th request MUST be rejected explicitly with QueueFull — ZERO unbounded accumulation,
    // ZERO silent eviction of older terminal events!
    let overflow = loader.schedule_load(
        f.clone(),
        Some(Encoding::Utf8),
        ComparisonLoadMode::ReadOnlyDiskSnapshot,
        DEFAULT_MAX_COMPARE_LOAD_BYTES,
    );
    assert_eq!(overflow, Err(LoadScheduleError::QueueFull));
    assert_eq!(loader.terminal_events_count(), max_outstanding);
    assert_eq!(loader.outstanding_count(), max_outstanding);
    assert_eq!(loader.peak_outstanding(), max_outstanding);
    assert_eq!(loader.peak_terminal_events(), max_outstanding);

    // Poll terminal events: every single accepted request_id arrives EXACTLY ONCE!
    let drained = loader.poll_completed();
    assert_eq!(drained.len(), max_outstanding);
    let mut seen: BTreeMap<u64, &'static str> = BTreeMap::new();
    for ev in drained {
        let tag = match ev.outcome {
            LoadTerminalOutcome::Cancelled => "cancelled",
            LoadTerminalOutcome::Superseded => "superseded",
            _ => "other",
        };
        assert!(
            seen.insert(ev.request_id, tag).is_none(),
            "no duplicate terminal events"
        );
    }
    assert_eq!(seen, expected_outcomes);
    assert_eq!(loader.outstanding_count(), 0);
    assert_eq!(loader.terminal_events_count(), 0);
    assert_eq!(loader.load_budget_usage().0, 0);
    assert_eq!(loader.load_budget_snapshot().3, 0);

    // After draining terminal events, new requests are accepted again and complete once permits free!
    let r_next = loader
        .schedule_load(
            f.clone(),
            Some(Encoding::Utf8),
            ComparisonLoadMode::ReadOnlyDiskSnapshot,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
        )
        .expect("accepted after terminal drain");
    release_b.wait();
    for b in blockers {
        b.join().unwrap();
    }

    let mut completed_next = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !completed_next && Instant::now() < deadline {
        for ev in loader.poll_completed() {
            if ev.request_id == r_next {
                assert!(matches!(ev.outcome, LoadTerminalOutcome::Completed(_)));
                completed_next = true;
            }
        }
        std::thread::yield_now();
    }
    assert!(completed_next);
    assert_eq!(loader.outstanding_count(), 0);
    assert_eq!(loader.load_budget_usage().0, 0);
    assert_eq!(pool.in_use(), 0);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn b_a3_r2_02_active_cancel_close_drop_and_three_way_contention_bounds() {
    let dir = ext_tmp_dir("b_a3_r2_02_drop");
    let pool = WorkerPool::new(2);

    let left_txt: String = (0..2500).map(|i| format!("line_{i:04}_left\n")).collect();
    let right_txt: String = (0..2500)
        .map(|i| {
            if i % 5 == 0 {
                format!("line_{i:04}_right_diff\n")
            } else {
                format!("line_{i:04}_left\n")
            }
        })
        .collect();
    let load_file = dir.join("load.txt");
    fs::write(&load_file, &left_txt).unwrap();

    let mut app = App::new();
    let dl = app.create_document(&left_txt).unwrap();
    let dr = app.create_document(&right_txt).unwrap();
    let vl = app.add_view(dl, Mode::Text).unwrap();
    let vr = app.add_view(dr, Mode::Text).unwrap();

    let mut session = DiffSession::new_with_worker_pool(
        DiffSideSource::AppView {
            view: vl,
            read_only: false,
        },
        DiffSideSource::AppView {
            view: vr,
            read_only: false,
        },
        DiffOptions::default(),
        Arc::clone(&pool),
    );
    session.schedule_compare(&app).unwrap();
    let dl_ready = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl_ready {
        if session.poll_results(&app).unwrap_or(false) && session.latest_result().is_some() {
            break;
        }
        std::thread::yield_now();
    }
    assert!(session.latest_result().is_some());

    // 3-way contention: MergePrepare + Compare + LoadSource on the same WorkerPool(2).
    let mut loader = ComparisonLoadManager::new(Arc::clone(&pool));
    session
        .schedule_merge_prepare(&app, MergeDirection::LeftToRight, MergeSelection::AllHunks)
        .unwrap();
    let r1 = loader
        .schedule_load(
            load_file.clone(),
            Some(Encoding::Utf8),
            ComparisonLoadMode::ReadOnlyDiskSnapshot,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
        )
        .unwrap();
    let r2 = loader
        .schedule_load(
            load_file.clone(),
            Some(Encoding::Utf8),
            ComparisonLoadMode::EditableDocument,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
        )
        .unwrap();

    assert!(pool.peak_in_use() <= 2);
    assert!(loader.peak_outstanding() <= loader.max_outstanding());

    // Explicit close_nonblocking() produces SessionClosed events collectible via poll_completed().
    loader.close_nonblocking();
    let closed_events = loader.poll_completed();
    let closed_ids: Vec<u64> = closed_events.iter().map(|e| e.request_id).collect();
    assert!(closed_ids.contains(&r1));
    assert!(closed_ids.contains(&r2));
    assert!(
        closed_events
            .iter()
            .all(|e| matches!(e.outcome, LoadTerminalOutcome::SessionClosed))
    );
    assert_eq!(loader.outstanding_count(), 0);

    // Drop without polling terminal events MUST still release all slot leases cleanly.
    {
        let mut loader_drop = ComparisonLoadManager::new(Arc::clone(&pool));
        let _ = loader_drop.schedule_load(
            load_file.clone(),
            Some(Encoding::Utf8),
            ComparisonLoadMode::ReadOnlyDiskSnapshot,
            DEFAULT_MAX_COMPARE_LOAD_BYTES,
        );
        // Dropped here with uncollected events/workers.
    }

    session.close_nonblocking();
    let wait_end = Instant::now() + Duration::from_secs(5);
    while pool.in_use() > 0 && Instant::now() < wait_end {
        std::thread::yield_now();
    }
    assert_eq!(pool.in_use(), 0);
    assert!(pool.peak_in_use() <= 2);
    let _ = fs::remove_dir_all(&dir);
}
