// SPDX-License-Identifier: Apache-2.0

//! Phase 4-CLOSE deterministic acceptance tests:
//! - B-R3-01: Simple Grep overwrite confirmation external modification detection
//! - 5.1: True mid-scan cancellation on a 64 MiB document (synchronized via progress counter)
//! - 5.2: 64 MiB bulk replace preparation, atomic apply, Undo/Redo, and main-thread responsiveness

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use momiji_app::search_session::{
    ExtractLineEndingMode, ExtractSaveError, commit_prepared_extract_save,
    prepare_extract_save_target,
};
use momiji_core::search::{
    DEFAULT_EXTRACT_MAX_BYTES, DEFAULT_EXTRACT_MAX_LINES, DEFAULT_REPLACE_MAX_EDITS,
};
use momiji_core::{Document, ExtractMode, SearchError, SearchOptions, SearchQuery};
use momiji_storage::{Encoding, SaveError};

struct TempTestDir {
    path: PathBuf,
}

impl TempTestDir {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "momiji-phase4-close-{prefix}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp test dir");
        Self { path: dir }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn sample_extract_result() -> momiji_core::LineExtractResult {
    let doc = Document::new("alpha one\nbeta two\nalpha three\n");
    let snap = doc.snapshot();
    let query = SearchQuery::compile("alpha", SearchOptions::default()).unwrap();
    query
        .extract_lines(
            &snap,
            None,
            ExtractMode::MatchingLines,
            DEFAULT_EXTRACT_MAX_LINES,
            DEFAULT_EXTRACT_MAX_BYTES,
            None,
        )
        .unwrap()
}

// ---------------------------------------------------------------------------
// B-R3-01: Simple Grep overwrite confirmation external modification detection
// ---------------------------------------------------------------------------

#[test]
fn b_r3_01_prepare_captures_baseline_and_normal_overwrite_succeeds() {
    let dir = TempTestDir::new("normal-overwrite");
    let source = dir.path().join("source.txt");
    let target = dir.path().join("out.txt");
    let source_bytes = b"alpha one\nbeta two\nalpha three\n";
    fs::write(&source, source_bytes).unwrap();
    fs::write(&target, b"previous content\n").unwrap();

    let result = sample_extract_result();
    let prepared = prepare_extract_save_target(Some(&source), &target).unwrap();
    assert!(prepared.requires_overwrite_confirmation());

    commit_prepared_extract_save(
        prepared,
        &result,
        Encoding::Utf8,
        false,
        ExtractLineEndingMode::PreserveOriginal,
        false,
    )
    .unwrap();

    assert_eq!(fs::read(&target).unwrap(), b"alpha one\nalpha three\n");
    assert_eq!(fs::read(&source).unwrap(), source_bytes);
}

#[test]
fn b_r3_01_detects_external_modification_during_overwrite_confirmation() {
    let dir = TempTestDir::new("ext-mod");
    let source = dir.path().join("source.txt");
    let target = dir.path().join("out.txt");
    let source_bytes = b"source untouched\n";
    fs::write(&source, source_bytes).unwrap();
    fs::write(&target, b"before confirm\n").unwrap();

    let result = sample_extract_result();
    let prepared = prepare_extract_save_target(Some(&source), &target).unwrap();
    assert!(prepared.requires_overwrite_confirmation());

    // Simulate external modification while confirmation prompt is open.
    let external = b"externally modified with different length!\n";
    fs::write(&target, external).unwrap();

    let err = commit_prepared_extract_save(
        prepared,
        &result,
        Encoding::Utf8,
        false,
        ExtractLineEndingMode::PreserveOriginal,
        false,
    )
    .expect_err("must detect external modification during confirmation");
    assert!(
        matches!(err, ExtractSaveError::Save(SaveError::Conflict(_))),
        "expected SaveError::Conflict, got: {err:?}"
    );
    assert_eq!(fs::read(&target).unwrap(), external);
    assert_eq!(fs::read(&source).unwrap(), source_bytes);
    assert_eq!(result.total_matched_lines, 2);
}

#[test]
fn b_r3_01_detects_same_size_external_modification_during_confirmation() {
    let dir = TempTestDir::new("same-size");
    let target = dir.path().join("out.txt");
    fs::write(&target, b"AAAA-1111-BBBB\n").unwrap();

    let result = sample_extract_result();
    let prepared = prepare_extract_save_target(None, &target).unwrap();
    assert!(prepared.requires_overwrite_confirmation());

    // Overwrite with exact same byte length while confirmation dialog is open.
    let same_size_external = b"ZZZZ-9999-YYYY\n";
    assert_eq!(same_size_external.len(), b"AAAA-1111-BBBB\n".len());
    fs::write(&target, same_size_external).unwrap();

    let err = commit_prepared_extract_save(
        prepared,
        &result,
        Encoding::Utf8,
        false,
        ExtractLineEndingMode::PreserveOriginal,
        false,
    )
    .expect_err("must detect same-size external modification");
    assert!(
        matches!(err, ExtractSaveError::Save(SaveError::Conflict(_))),
        "expected SaveError::Conflict, got: {err:?}"
    );
    assert_eq!(fs::read(&target).unwrap(), same_size_external);
}

#[test]
fn b_r3_01_detects_file_replacement_during_confirmation() {
    let dir = TempTestDir::new("replace");
    let target = dir.path().join("out.txt");
    let replacement = dir.path().join("replacement.txt");
    fs::write(&target, b"original inode\n").unwrap();

    let result = sample_extract_result();
    let prepared = prepare_extract_save_target(None, &target).unwrap();
    assert!(prepared.requires_overwrite_confirmation());

    // Atomic rename replacement with a different inode.
    fs::write(&replacement, b"replaced inode\n").unwrap();
    fs::rename(&replacement, &target).unwrap();

    let err = commit_prepared_extract_save(
        prepared,
        &result,
        Encoding::Utf8,
        false,
        ExtractLineEndingMode::PreserveOriginal,
        false,
    )
    .expect_err("must detect inode replacement during confirmation");
    assert!(
        matches!(err, ExtractSaveError::Save(SaveError::Conflict(_))),
        "expected SaveError::Conflict, got: {err:?}"
    );
    assert_eq!(fs::read(&target).unwrap(), b"replaced inode\n");
}

#[test]
fn b_r3_01_detects_file_deletion_during_confirmation() {
    let dir = TempTestDir::new("delete");
    let target = dir.path().join("out.txt");
    fs::write(&target, b"will be deleted\n").unwrap();

    let result = sample_extract_result();
    let prepared = prepare_extract_save_target(None, &target).unwrap();
    assert!(prepared.requires_overwrite_confirmation());

    fs::remove_file(&target).unwrap();

    let err = commit_prepared_extract_save(
        prepared,
        &result,
        Encoding::Utf8,
        false,
        ExtractLineEndingMode::PreserveOriginal,
        false,
    )
    .expect_err("must detect target deletion during confirmation");
    assert!(
        matches!(err, ExtractSaveError::Save(SaveError::Conflict(_))),
        "expected SaveError::Conflict, got: {err:?}"
    );
    assert!(
        !target.exists(),
        "deleted target must not be recreated silently"
    );
}

#[cfg(unix)]
#[test]
fn b_r3_01_detects_symlink_swap_during_confirmation() {
    use std::os::unix::fs::symlink;

    let dir = TempTestDir::new("symlink-swap");
    let target = dir.path().join("out.txt");
    let victim = dir.path().join("victim.txt");
    fs::write(&target, b"regular target\n").unwrap();
    fs::write(&victim, b"sensitive victim content\n").unwrap();

    let result = sample_extract_result();
    let prepared = prepare_extract_save_target(None, &target).unwrap();
    assert!(prepared.requires_overwrite_confirmation());

    // Replace regular file with symlink to victim while confirmation prompt is open.
    fs::remove_file(&target).unwrap();
    symlink(&victim, &target).unwrap();

    let err = commit_prepared_extract_save(
        prepared,
        &result,
        Encoding::Utf8,
        false,
        ExtractLineEndingMode::PreserveOriginal,
        false,
    )
    .expect_err("must refuse symlink swap during confirmation");
    assert!(
        matches!(err, ExtractSaveError::Save(SaveError::Conflict(_))),
        "expected SaveError::Conflict, got: {err:?}"
    );
    assert_eq!(fs::read(&victim).unwrap(), b"sensitive victim content\n");
}

#[test]
fn b_r3_01_detects_new_path_race_and_rejects_preexisting_symlink() {
    let dir = TempTestDir::new("new-race");
    let target = dir.path().join("brand-new.txt");
    let result = sample_extract_result();

    // Target did not exist during prepare -> CreateNew.
    let prepared = prepare_extract_save_target(None, &target).unwrap();
    assert!(!prepared.requires_overwrite_confirmation());

    // External process creates a file at the same path before commit.
    fs::write(&target, b"created concurrently\n").unwrap();

    let err = commit_prepared_extract_save(
        prepared,
        &result,
        Encoding::Utf8,
        false,
        ExtractLineEndingMode::PreserveOriginal,
        false,
    )
    .expect_err("must detect concurrent creation at new path");
    assert!(
        matches!(err, ExtractSaveError::Save(SaveError::Conflict(_))),
        "expected SaveError::Conflict, got: {err:?}"
    );
    assert_eq!(fs::read(&target).unwrap(), b"created concurrently\n");

    #[cfg(unix)]
    {
        // Pre-existing symlink must be rejected at prepare time (before confirmation).
        let link_path = dir.path().join("existing-link.txt");
        std::os::unix::fs::symlink(&target, &link_path).unwrap();
        let err = prepare_extract_save_target(None, &link_path)
            .expect_err("pre-existing symlink must be rejected at prepare");
        assert!(
            matches!(
                err,
                ExtractSaveError::OpenExisting(momiji_storage::FileError::Conflict(_))
            ),
            "expected FileError::Conflict for symlink, got: {err:?}"
        );
    }
}

#[test]
fn b_r3_01_overwrite_cancel_preserves_target_and_result() {
    let dir = TempTestDir::new("cancel");
    let target = dir.path().join("existing.txt");
    fs::write(&target, b"keep me intact\n").unwrap();

    let result = sample_extract_result();
    let prepared = prepare_extract_save_target(None, &target).unwrap();
    assert!(prepared.requires_overwrite_confirmation());

    // User cancels the confirmation dialog: prepared target is dropped without commit.
    drop(prepared);

    assert_eq!(fs::read(&target).unwrap(), b"keep me intact\n");
    assert_eq!(result.total_matched_lines, 2);
}

// ---------------------------------------------------------------------------
// 5.1 & 5.2: 64 MiB true mid-scan cancellation & bulk replace responsiveness
// ---------------------------------------------------------------------------

fn build_64mib_document(match_every_n_lines: usize) -> (Document, usize) {
    // Each line is 64 bytes; 1,048,576 lines = exactly 64 MiB (67,108,864 bytes).
    let line_count = 1_048_576usize;
    let filler_line = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde\n";
    let match_line = "0123456789abcdef_TARGET_TOKEN_ALPHA_0123456789abcdef0123456789a\n";
    assert_eq!(filler_line.len(), 64);
    assert_eq!(match_line.len(), 64);

    let mut text = String::with_capacity(line_count * 64);
    let mut expected_matches = 0usize;
    for i in 0..line_count {
        if i % match_every_n_lines == 0 {
            text.push_str(match_line);
            expected_matches += 1;
        } else {
            text.push_str(filler_line);
        }
    }
    assert_eq!(text.len(), 64 * 1024 * 1024);
    (Document::new(&text), expected_matches)
}

#[test]
fn perf_5_1_true_mid_scan_cancellation_64mib() {
    // 1 match every 16 lines => 65,536 matches across 1,048,576 lines (64 MiB).
    let (mut doc, expected_matches) = build_64mib_document(16);
    let rev_before = doc.revision();
    let len_before = doc.snapshot().byte_len();
    let snap = doc.snapshot();

    // 1. Simple Grep line extraction mid-scan cancellation.
    let extract_query =
        SearchQuery::compile("TARGET_TOKEN_ALPHA", SearchOptions::default()).unwrap();
    let cancel_extract = Arc::new(AtomicBool::new(false));
    let progress_extract = Arc::new(AtomicUsize::new(0));
    let snap_extract = snap.clone();
    let c_flag = Arc::clone(&cancel_extract);
    let p_cnt = Arc::clone(&progress_extract);

    let worker = thread::spawn(move || {
        extract_query
            .extract_lines_with_progress(
                &snap_extract,
                None,
                ExtractMode::MatchingLines,
                DEFAULT_EXTRACT_MAX_LINES,
                DEFAULT_EXTRACT_MAX_BYTES,
                Some(&c_flag),
                Some(&p_cnt),
            )
            .unwrap()
    });

    // Synchronize on actual scan progress (no sleep, no pre-start cancel).
    let mut observed_lines = 0usize;
    while observed_lines == 0 {
        observed_lines = progress_extract.load(Ordering::Acquire);
        if observed_lines == 0 {
            thread::yield_now();
        }
    }
    let cancel_issued = Instant::now();
    cancel_extract.store(true, Ordering::Release);
    let extract_res = worker.join().unwrap();
    let extract_stop_ms = cancel_issued.elapsed().as_secs_f64() * 1000.0;

    assert!(extract_res.cancelled, "extract must stop as cancelled");
    assert!(
        extract_res.total_matched_lines < expected_matches,
        "extract must stop mid-scan (got {} of {})",
        extract_res.total_matched_lines,
        expected_matches
    );

    // 2. Bulk Replace-All preparation mid-scan cancellation.
    let replace_query =
        SearchQuery::compile("TARGET_TOKEN_ALPHA", SearchOptions::default()).unwrap();
    let cancel_replace = Arc::new(AtomicBool::new(false));
    let progress_replace = Arc::new(AtomicUsize::new(0));
    let snap_replace = snap.clone();
    let c_flag = Arc::clone(&cancel_replace);
    let p_cnt = Arc::clone(&progress_replace);

    let worker = thread::spawn(move || {
        replace_query.replace_all_with_progress(
            &snap_replace,
            None,
            "REPLACED_TOKEN_BETA",
            DEFAULT_REPLACE_MAX_EDITS,
            Some(&c_flag),
            Some(&p_cnt),
        )
    });

    let mut observed_steps = 0usize;
    while observed_steps == 0 {
        observed_steps = progress_replace.load(Ordering::Acquire);
        if observed_steps == 0 {
            thread::yield_now();
        }
    }
    let cancel_issued = Instant::now();
    cancel_replace.store(true, Ordering::Release);
    let replace_res = worker.join().unwrap();
    let replace_stop_ms = cancel_issued.elapsed().as_secs_f64() * 1000.0;

    assert!(
        matches!(replace_res, Err(SearchError::Cancelled)),
        "replace_all must stop with Cancelled, got: {replace_res:?}"
    );

    // 3. Find-all scan mid-scan cancellation.
    let find_query = SearchQuery::compile("TARGET_TOKEN_ALPHA", SearchOptions::default()).unwrap();
    let cancel_find = Arc::new(AtomicBool::new(false));
    let progress_find = Arc::new(AtomicUsize::new(0));
    let snap_find = snap.clone();
    let c_flag = Arc::clone(&cancel_find);
    let p_cnt = Arc::clone(&progress_find);

    let worker = thread::spawn(move || {
        find_query
            .find_all_with_progress(
                &snap_find,
                None,
                expected_matches,
                Some(&c_flag),
                Some(&p_cnt),
            )
            .unwrap()
    });

    let mut observed_find_steps = 0usize;
    while observed_find_steps == 0 {
        observed_find_steps = progress_find.load(Ordering::Acquire);
        if observed_find_steps == 0 {
            thread::yield_now();
        }
    }
    let cancel_issued = Instant::now();
    cancel_find.store(true, Ordering::Release);
    let find_res = worker.join().unwrap();
    let find_stop_ms = cancel_issued.elapsed().as_secs_f64() * 1000.0;

    assert!(find_res.cancelled, "find_all must stop as cancelled");
    assert!(find_res.matches.len() < expected_matches);

    // Verify document and Undo/Redo state remained completely unchanged.
    assert_eq!(doc.revision(), rev_before);
    assert_eq!(doc.snapshot().byte_len(), len_before);
    assert!(
        doc.undo().unwrap().is_none(),
        "no partial undo entry should exist"
    );
    assert!(
        doc.redo().unwrap().is_none(),
        "no partial redo entry should exist"
    );

    println!(
        "PERF_5_1_MID_SCAN_CANCEL bytes={} expected_matches={} extract_observed_lines={} extract_stop_ms={:.3} extract_partial_matches={} replace_observed_steps={} replace_stop_ms={:.3} find_observed_steps={} find_stop_ms={:.3}",
        len_before,
        expected_matches,
        observed_lines,
        extract_stop_ms,
        extract_res.total_matched_lines,
        observed_steps,
        replace_stop_ms,
        observed_find_steps,
        find_stop_ms
    );
}

/// Streaming 128-bit content digest over `Snapshot::chunks()` with zero extra
/// document-sized allocations, used to verify full-document Undo/Redo equivalence.
fn streaming_snapshot_digest(snap: &momiji_core::Snapshot) -> (u64, u64, usize) {
    let mut h1: u64 = 0xcbf29ce484222325;
    let mut h2: u64 = 0x84222325cbf29ce4;
    let mut total_bytes: usize = 0;
    for chunk in snap.chunks() {
        for &b in chunk.as_bytes() {
            h1 ^= u64::from(b);
            h1 = h1.wrapping_mul(0x00000100000001b3);
            h2 =
                h2.wrapping_mul(0x9e3779b97f4a7c15) ^ u64::from(b).wrapping_add(0x517cc1b727220a95);
        }
        total_bytes += chunk.len();
    }
    (h1, h2, total_bytes)
}

#[test]
fn perf_5_2_large_64mib_bulk_replace_apply_undo_redo_and_responsiveness() {
    // 1 match every 50 lines => 20,972 matches across 1,048,576 lines (64 MiB).
    let (mut doc, expected_matches) = build_64mib_document(50);
    let original_len = doc.snapshot().byte_len();
    let base_rev = doc.revision();
    let original_digest = streaming_snapshot_digest(&doc.snapshot());
    assert_eq!(original_digest.2, original_len);

    let query = SearchQuery::compile("TARGET_TOKEN_ALPHA", SearchOptions::default()).unwrap();
    let snap = doc.snapshot();
    let done = Arc::new(AtomicBool::new(false));
    let done_bg = Arc::clone(&done);

    // Run replace-all preparation on a background thread while the main thread
    // services simulated event ticks continuously (non-blocking responsiveness check).
    let prepare_start = Instant::now();
    let bg = thread::spawn(move || {
        let res = query
            .replace_all_transaction(
                &snap,
                None,
                "REPLACED_TOKEN_BETA_1234",
                DEFAULT_REPLACE_MAX_EDITS,
            )
            .unwrap();
        done_bg.store(true, Ordering::Release);
        res
    });

    let mut main_ticks = 0usize;
    let mut max_tick_gap = Duration::ZERO;
    let mut last_tick = Instant::now();
    while !done.load(Ordering::Acquire) {
        let now = Instant::now();
        let gap = now.duration_since(last_tick);
        if gap > max_tick_gap {
            max_tick_gap = gap;
        }
        last_tick = now;
        main_ticks += 1;
        thread::yield_now();
    }
    let (tx, count) = bg.join().unwrap();
    let prepare_ms = prepare_start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(count, expected_matches);
    assert!(
        main_ticks > 0,
        "main thread must remain responsive during background replace preparation"
    );

    // Atomic apply on the document (non-cancellable critical section once started).
    let apply_start = Instant::now();
    doc.apply(tx, base_rev).unwrap();
    let apply_ms = apply_start.elapsed().as_secs_f64() * 1000.0;

    let delta_per_match = "REPLACED_TOKEN_BETA_1234".len() - "TARGET_TOKEN_ALPHA".len();
    let replaced_len = original_len + expected_matches * delta_per_match;
    assert_eq!(doc.snapshot().byte_len(), replaced_len);
    let replaced_digest = streaming_snapshot_digest(&doc.snapshot());
    assert_eq!(replaced_digest.2, replaced_len);
    assert_ne!(
        replaced_digest, original_digest,
        "replaced 64 MiB content must differ from original"
    );

    // Single Undo restores the entire 64 MiB document (verified by full streaming digest).
    let undo_start = Instant::now();
    assert!(doc.undo().unwrap().is_some());
    let undo_ms = undo_start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(doc.snapshot().byte_len(), original_len);
    let after_undo_digest = streaming_snapshot_digest(&doc.snapshot());
    assert_eq!(
        after_undo_digest, original_digest,
        "full 64 MiB streaming digest after Undo must match pre-replace original"
    );

    // Single Redo reapplies all replacements (verified by full streaming digest).
    let redo_start = Instant::now();
    assert!(doc.redo().unwrap().is_some());
    let redo_ms = redo_start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(doc.snapshot().byte_len(), replaced_len);
    let after_redo_digest = streaming_snapshot_digest(&doc.snapshot());
    assert_eq!(
        after_redo_digest, replaced_digest,
        "full 64 MiB streaming digest after Redo must match post-replace content"
    );

    println!(
        "PERF_5_2_BULK_REPLACE bytes={} matches={} prepare_ms={:.3} main_ticks={} max_tick_gap_ms={:.3} apply_ms={:.3} undo_ms={:.3} redo_ms={:.3} orig_hash={:016x}:{:016x} replaced_hash={:016x}:{:016x} full_digest_verified=true",
        original_len,
        count,
        prepare_ms,
        main_ticks,
        max_tick_gap.as_secs_f64() * 1000.0,
        apply_ms,
        undo_ms,
        redo_ms,
        original_digest.0,
        original_digest.1,
        replaced_digest.0,
        replaced_digest.1
    );
}
