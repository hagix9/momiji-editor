// SPDX-License-Identifier: Apache-2.0

//! Phase 8-2-R4 boundary & regression tests covering B-P8-2-R3-01, B-P8-2-R3-02, and B-P8-2-R3-03.

use std::path::PathBuf;

use momiji_app::sync_runtime::{SYNC_MAX_MANAGEMENT_BYTES, SubmitOutcome, SyncRuntime};
use momiji_storage::sync::{SyncDirIdentity, SyncService, ValidatedSyncRoot};

fn ready_runtime() -> SyncRuntime {
    let mut rt = SyncRuntime::default();
    assert!(rt.set_protected_paths(Vec::new()));
    rt
}

#[test]
fn r4_b01_protected_paths_oversized_capacity_is_normalized_and_bounded() {
    let mut rt = ready_runtime();
    // Short path (len < 64) backed by a huge 2 MiB capacity buffer (exceeds 1 MiB protected cap).
    let mut huge_path_str = String::with_capacity(2 * 1024 * 1024);
    huge_path_str.push_str("/tmp/momiji-private-short");
    let huge_path = PathBuf::from(huge_path_str);
    assert!(huge_path.as_os_str().len() < 64);

    let mut huge_vec = Vec::with_capacity(4096);
    huge_vec.push(huge_path);

    assert!(rt.set_protected_paths(huge_vec));
    // Must normalize both the PathBuf and Vec so retained actual bytes never inherit huge capacity.
    assert!(
        rt.actual_bytes() < 512 * 1024,
        "oversized input PathBuf/Vec capacity leaked into actual_bytes={}",
        rt.actual_bytes()
    );
    assert!(rt.reserved_bytes() <= SYNC_MAX_MANAGEMENT_BYTES);
}

fn add_root(rt: &mut SyncRuntime, path: &str, inode: u64) -> u64 {
    rt.add_validated(
        ValidatedSyncRoot {
            path: PathBuf::from(path),
            canonical: PathBuf::from(path),
            identity: SyncDirIdentity { device: 1, inode },
        },
        path,
        SyncService::Other,
    )
    .expect("add_validated")
}

#[test]
fn r4_b01_set_conflict_hints_recheck_must_respect_active_and_queued_reservations() {
    let mut rt = ready_runtime();
    for i in 0..8u64 {
        let _ = add_root(&mut rt, &format!("/tmp/momiji-r4-hint-{i}"), i + 1);
    }
    // Fill active (2) + queued (4) so reserved_bytes is close to 16 MiB.
    let mut started = Vec::new();
    let mut queued = 0usize;
    for i in 0..6 {
        let p = PathBuf::from(format!("/tmp/momiji-r4-hint-0/doc{i}.txt"));
        match rt.submit_document_check(&p) {
            SubmitOutcome::Started(s) => started.push(s.request_id),
            SubmitOutcome::Queued => queued += 1,
            SubmitOutcome::Full => {}
        }
    }
    assert_eq!(started.len(), 2);
    assert!(queued >= 1);

    // Seed an existing valid hint first.
    let seed_path = PathBuf::from("/tmp/momiji-r4-hint-0/seed.txt");
    let seed_ok = rt.set_conflict_hints(
        seed_path.clone(),
        vec![PathBuf::from("/tmp/momiji-r4-hint-0/seed (conflicted).txt")],
        false,
    );
    assert!(seed_ok, "initial small hint should fit");

    // Attempt to insert a huge oversized-capacity candidate while active+queued hold reservations.
    let mut huge = String::with_capacity(1024 * 1024);
    huge.push_str("/tmp/momiji-r4-hint-0/big.txt");
    let mut candidates = Vec::new();
    for i in 0..16 {
        let mut s = String::with_capacity(1024 * 1024);
        s.push_str(&format!("/tmp/momiji-r4-hint-0/big-{i}.txt"));
        candidates.push(PathBuf::from(s));
    }
    let stored = rt.set_conflict_hints(PathBuf::from(huge), candidates, false);
    assert!(
        rt.reserved_bytes() <= SYNC_MAX_MANAGEMENT_BYTES,
        "set_conflict_hints exceeded 16 MiB budget: reserved={}",
        rt.reserved_bytes()
    );
    if !stored {
        // On budget rejection, existing valid hint MUST NOT be unconditionally wiped.
        assert!(
            rt.conflict_hint(&seed_path).is_some(),
            "existing valid hint was wiped despite budget rejection"
        );
    }

    for id in started {
        let _ = rt.finish(id);
        let _ = rt.release_finished(id);
    }
}

#[test]
fn r4_b02_protected_paths_change_cancels_queued_and_blocks_start_next_when_unavailable() {
    let mut rt = ready_runtime();
    for i in 0..4u64 {
        let _ = add_root(&mut rt, &format!("/tmp/momiji-r4-prot-{i}"), i + 100);
    }
    let mut active_ids = Vec::new();
    let mut queued_count = 0usize;
    for i in 0..6 {
        let p = PathBuf::from(format!("/tmp/momiji-r4-prot-0/f{i}.txt"));
        match rt.submit_document_check(&p) {
            SubmitOutcome::Started(s) => active_ids.push(s.request_id),
            SubmitOutcome::Queued => queued_count += 1,
            SubmitOutcome::Full => panic!("expected slot for request {i}"),
        }
    }
    assert_eq!(active_ids.len(), 2);
    assert_eq!(queued_count, 4);

    // 17 protected paths -> fail-closed!
    let too_many: Vec<PathBuf> = (0..17)
        .map(|i| PathBuf::from(format!("/tmp/momiji-private-{i}")))
        .collect();
    assert!(!rt.set_protected_paths(too_many));
    assert!(!rt.sync_available());
    assert_eq!(
        rt.resources().queued,
        0,
        "queued requests MUST be cancelled on protection failure"
    );

    // Finishing an active task while sync is unavailable MUST NOT start any queued task.
    let first = rt.finish(active_ids[0]).expect("finish active 0");
    assert!(
        first.next.is_none(),
        "start_next MUST NOT start queued request while sync_available is false"
    );
    assert!(rt.release_finished(active_ids[0]));

    let second = rt.finish(active_ids[1]).expect("finish active 1");
    assert!(second.next.is_none());
    assert!(rt.release_finished(active_ids[1]));

    assert_eq!(rt.resources().active, 0);
    assert_eq!(rt.resources().queued, 0);
    assert_eq!(rt.reserved_bytes(), rt.base_bytes());
}

#[test]
fn r4_b02_identical_protected_paths_do_not_cancel_valid_requests() {
    let mut rt = SyncRuntime::default();
    let initial = vec![
        PathBuf::from("/tmp/momiji-priv-b"),
        PathBuf::from("/tmp/momiji-priv-a"),
    ];
    assert!(rt.set_protected_paths(initial));
    let id = rt
        .add_validated(
            ValidatedSyncRoot {
                path: PathBuf::from("/tmp/momiji-sync-same-prot"),
                canonical: PathBuf::from("/tmp/momiji-sync-same-prot"),
                identity: SyncDirIdentity {
                    device: 1,
                    inode: 10,
                },
            },
            "Sync",
            SyncService::Other,
        )
        .unwrap();
    let gen_before = rt.root_generation();
    let out = rt.submit_root_check(id);
    assert!(matches!(out, SubmitOutcome::Started(_)));

    // Re-setting the exact same logical set (different order / duplicates) MUST NOT bump generation or cancel!
    let same = vec![
        PathBuf::from("/tmp/momiji-priv-a"),
        PathBuf::from("/tmp/momiji-priv-b"),
        PathBuf::from("/tmp/momiji-priv-a"),
    ];
    assert!(rt.set_protected_paths(same));
    assert_eq!(
        rt.root_generation(),
        gen_before,
        "identical protected paths must not bump root_generation"
    );
}

#[test]
fn r4_b01_finish_and_queued_timeout_preserve_charge_and_unknown_duplicate_safe() {
    use std::time::{Duration, Instant};

    let mut rt = ready_runtime();
    let root_id = add_root(&mut rt, "/tmp/momiji-r4-charge", 201);
    let p0 = PathBuf::from("/tmp/momiji-r4-charge/a.txt");
    let p1 = PathBuf::from("/tmp/momiji-r4-charge/b.txt");
    let p2 = PathBuf::from("/tmp/momiji-r4-charge/c.txt");

    let s0 = match rt.submit_document_check(&p0) {
        SubmitOutcome::Started(s) => s,
        other => panic!("expected started 0, got {other:?}"),
    };
    let s1 = match rt.submit_document_check(&p1) {
        SubmitOutcome::Started(s) => s,
        other => panic!("expected started 1, got {other:?}"),
    };
    assert_eq!(rt.submit_document_check(&p2), SubmitOutcome::Queued);
    let reserved_before = rt.reserved_bytes();
    assert!(reserved_before > rt.base_bytes());
    assert!(reserved_before <= SYNC_MAX_MANAGEMENT_BYTES);

    // Unknown / duplicate finish & release MUST NOT drop any active/finishing slot.
    assert!(rt.finish(999_999).is_none());
    assert!(!rt.release_finished(999_999));
    assert_eq!(rt.resources().active, 2);
    assert_eq!(rt.resources().queued, 1);

    // Finish s0 PAST its deadline -> charge MUST stay in `finishing` (reserved_bytes never dips
    // below finishing+active charge while finishing result is unreleased).
    let past = Instant::now() + Duration::from_secs(10);
    let out0 = rt.finish_at(s0.request_id, past).expect("finish s0");
    assert!(out0.timed_out);
    assert!(!out0.already_timed_out_by_timer);
    // p2 was queued and also past deadline at `past`, so `start_next_at` MUST NOT start it!
    assert!(out0.next.is_none());
    assert_eq!(rt.resources().queued, 0);
    assert!(
        rt.reserved_bytes() > rt.base_bytes(),
        "finishing charge for s0 and active charge for s1 must remain held"
    );
    assert!(rt.actual_bytes() <= rt.reserved_bytes());
    assert!(rt.peak_reserved() <= SYNC_MAX_MANAGEMENT_BYTES);

    // Release s0 once -> second release is a no-op.
    assert!(rt.release_finished(s0.request_id));
    assert!(!rt.release_finished(s0.request_id));

    // Finish & release s1 -> final request charge MUST be 0 (reserved == base_bytes).
    let out1 = rt.finish_at(s1.request_id, past).expect("finish s1");
    assert!(out1.timed_out);
    assert!(rt.release_finished(s1.request_id));
    assert_eq!(rt.resources().active, 0);
    assert_eq!(rt.resources().queued, 0);
    assert_eq!(rt.reserved_bytes(), rt.base_bytes());
    let _ = root_id;
}

#[test]
fn r4_b02_protection_content_change_invalidates_old_results_and_restores_cleanly() {
    use momiji_storage::sync::DocumentResolution;

    let mut rt = SyncRuntime::default();
    assert!(rt.set_protected_paths(vec![PathBuf::from("/tmp/momiji-priv-v1")]));
    let root_id = add_root(&mut rt, "/tmp/momiji-r4-prot-change", 301);
    let doc_path = PathBuf::from("/tmp/momiji-r4-prot-change/note.txt");

    // Start root check & document check under protection v1
    let root_start = match rt.submit_root_check(root_id) {
        SubmitOutcome::Started(s) => s,
        other => panic!("expected root started, got {other:?}"),
    };
    let doc_start = match rt.submit_document_check(&doc_path) {
        SubmitOutcome::Started(s) => s,
        other => panic!("expected doc started, got {other:?}"),
    };
    let old_prot_gen = rt.protected_generation();

    // Change protected path content -> bumps protected_generation & cancels queued/caches.
    assert!(rt.set_protected_paths(vec![PathBuf::from("/tmp/momiji-priv-v2")]));
    assert_ne!(rt.protected_generation(), old_prot_gen);

    // Delayed old root validation result MUST be rejected.
    let f_root = rt.finish(root_start.request_id).expect("finish old root");
    let applied_root = rt.apply_root_result_checked(
        root_id,
        f_root.generation,
        f_root.protected_generation,
        Ok(ValidatedSyncRoot {
            path: PathBuf::from("/tmp/momiji-r4-prot-change"),
            canonical: PathBuf::from("/tmp/momiji-r4-prot-change"),
            identity: SyncDirIdentity {
                device: 1,
                inode: 301,
            },
        }),
    );
    assert!(
        !applied_root,
        "stale root result from old protection generation must be discarded"
    );
    assert!(rt.release_finished(root_start.request_id));

    // Delayed old document result MUST be rejected.
    let f_doc = rt.finish(doc_start.request_id).expect("finish old doc");
    let applied_doc = rt.apply_document_result_checked(
        doc_path.clone(),
        f_doc.request_id,
        f_doc.generation,
        f_doc.protected_generation,
        Ok(DocumentResolution {
            canonical: doc_path.clone(),
            root: Some((
                root_id,
                SyncDirIdentity {
                    device: 1,
                    inode: 301,
                },
            )),
        }),
    );
    assert!(
        !applied_doc,
        "stale document result from old protection generation must be discarded"
    );
    assert!(rt.document_location(&doc_path).is_none());
    assert!(rt.release_finished(doc_start.request_id));

    // Delayed old conflict hint MUST be rejected.
    let applied_hint = rt.apply_conflict_result_with_request(
        doc_path.clone(),
        vec![PathBuf::from(
            "/tmp/momiji-r4-prot-change/note (conflict).txt",
        )],
        false,
        doc_start.request_id,
        doc_start.generation,
        doc_start.protected_generation,
    );
    assert!(!applied_hint);
    assert!(rt.conflict_hint(&doc_path).is_none());

    // After protection restore, a fresh request under new protection generation succeeds.
    let fresh_doc = match rt.submit_document_check(&doc_path) {
        SubmitOutcome::Started(s) => s,
        other => panic!("expected fresh doc started, got {other:?}"),
    };
    let f_fresh = rt.finish(fresh_doc.request_id).expect("finish fresh");
    assert!(rt.apply_document_result_checked(
        doc_path.clone(),
        f_fresh.request_id,
        f_fresh.generation,
        f_fresh.protected_generation,
        Ok(DocumentResolution {
            canonical: doc_path.clone(),
            root: Some((
                root_id,
                SyncDirIdentity {
                    device: 1,
                    inode: 301,
                },
            )),
        }),
    ));
    assert!(rt.document_location(&doc_path).is_some());
    assert!(rt.release_finished(fresh_doc.request_id));
    assert_eq!(rt.reserved_bytes(), rt.base_bytes());
}

#[test]
fn r4_b03_start_next_skips_expired_queued_and_same_gen_newer_request_wins() {
    use std::time::{Duration, Instant};

    let mut rt = ready_runtime();
    let root_id = add_root(&mut rt, "/tmp/momiji-r4-deadline", 401);
    let p_active0 = PathBuf::from("/tmp/momiji-r4-deadline/active0.txt");
    let p_active1 = PathBuf::from("/tmp/momiji-r4-deadline/active1.txt");
    let p_expired = PathBuf::from("/tmp/momiji-r4-deadline/expired_q.txt");
    let p_fresh = PathBuf::from("/tmp/momiji-r4-deadline/fresh_q.txt");

    let s0 = match rt.submit_document_check(&p_active0) {
        SubmitOutcome::Started(s) => s,
        other => panic!("expected s0, got {other:?}"),
    };
    let s1 = match rt.submit_document_check(&p_active1) {
        SubmitOutcome::Started(s) => s,
        other => panic!("expected s1, got {other:?}"),
    };
    assert_eq!(rt.submit_document_check(&p_expired), SubmitOutcome::Queued);
    // Sleep 20ms so p_fresh has a strictly later deadline than p_expired.
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(rt.submit_document_check(&p_fresh), SubmitOutcome::Queued);

    // Finish s0 at a time AFTER p_expired's deadline but BEFORE p_fresh's deadline
    // (approximated cleanly by using `Instant::now() + 5s - 10ms`? Better: verify with exact
    // boundary where all queued past deadline are skipped, and also verify same-generation
    // newer conflict request completing before older request!).
    let past_all = Instant::now() + Duration::from_secs(10);
    let out0 = rt.finish_at(s0.request_id, past_all).expect("finish s0");
    assert!(
        out0.next.is_none(),
        "expired queued tasks MUST NOT be started by start_next_at"
    );
    assert_eq!(rt.resources().queued, 0);
    assert!(rt.release_finished(s0.request_id));

    // Expire s1 via timer first, then finish s1 -> `already_timed_out_by_timer` must be true
    // and no double timeout application!
    rt.expire_overdue_at(past_all);
    let out1 = rt.finish_at(s1.request_id, past_all).expect("finish s1");
    assert!(out1.timed_out);
    assert!(out1.already_timed_out_by_timer);
    assert!(!out1.timeout_applied);
    assert!(rt.release_finished(s1.request_id));

    // Same generation, same path: newer conflict request completes FIRST (and leaves active/queue),
    // then older conflict request completes LATE -> older result MUST NOT overwrite newer hint!
    let target = PathBuf::from("/tmp/momiji-r4-deadline/conflict.txt");
    rt.apply_document_result(
        target.clone(),
        rt.root_generation(),
        Ok(momiji_storage::sync::DocumentResolution {
            canonical: target.clone(),
            root: Some((
                root_id,
                SyncDirIdentity {
                    device: 1,
                    inode: 401,
                },
            )),
        }),
    );
    let old_scan = match rt.submit_conflict_scan(&target) {
        SubmitOutcome::Started(s) => s,
        other => panic!("expected old_scan started, got {other:?}"),
    };
    let new_scan = match rt.submit_conflict_scan(&target) {
        SubmitOutcome::Started(s) => s,
        other => panic!("expected new_scan started, got {other:?}"),
    };
    assert!(new_scan.request_id > old_scan.request_id);

    // Newer scan completes FIRST with concrete candidate!
    let new_cand = PathBuf::from("/tmp/momiji-r4-deadline/conflict (newer).txt");
    let f_new = rt.finish(new_scan.request_id).expect("finish new_scan");
    assert!(rt.apply_conflict_result_with_request(
        target.clone(),
        vec![new_cand.clone()],
        false,
        f_new.request_id,
        f_new.generation,
        f_new.protected_generation,
    ));
    assert!(rt.release_finished(new_scan.request_id));
    assert_eq!(rt.conflict_hint(&target), Some(&[new_cand.clone()][..]));

    // Now older scan times out / finishes LATE -> MUST NOT overwrite newer hint!
    let f_old = rt
        .finish_at(
            old_scan.request_id,
            Instant::now() + Duration::from_secs(10),
        )
        .expect("finish old_scan");
    assert!(f_old.timed_out);
    assert!(
        !f_old.timeout_applied,
        "older timed-out scan must not overwrite newer completed hint"
    );
    assert!(!rt.apply_conflict_result_with_request(
        target.clone(),
        vec![],
        true,
        f_old.request_id,
        f_old.generation,
        f_old.protected_generation,
    ));
    assert!(rt.release_finished(old_scan.request_id));
    assert_eq!(
        rt.conflict_hint(&target),
        Some(&[new_cand][..]),
        "newer conflict hint must remain intact after stale older scan completes"
    );
    assert_eq!(rt.resources().active, 0);
    assert_eq!(rt.resources().queued, 0);
    assert_eq!(rt.reserved_bytes(), rt.base_bytes());
}
