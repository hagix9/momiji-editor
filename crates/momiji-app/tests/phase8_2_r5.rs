// SPDX-License-Identifier: Apache-2.0

//! Phase 8-2-R5 boundary & regression tests covering B-P8-2-R4-01, B-P8-2-R4-02, and N-P8-2-R4-01.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use momiji_app::sync_runtime::{
    SYNC_MAX_CONFLICT_HINTS, SYNC_MAX_DOCUMENT_CACHE_ENTRIES, SYNC_MAX_MANAGEMENT_BYTES,
    SubmitOutcome, SyncApplyOutcome, SyncRootStatus, SyncRuntime,
};
use momiji_storage::sync::{DocumentResolution, SyncDirIdentity, SyncService, ValidatedSyncRoot};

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
fn r5_b01_valid_root_is_invalidated_on_protection_change_and_failure() {
    let mut rt = SyncRuntime::default();
    assert!(rt.set_protected_paths(vec![PathBuf::from("/tmp/momiji-r5-priv-a")]));
    let root_id = add_root(&mut rt, "/tmp/momiji-r5-root", 501);
    assert_eq!(rt.root(root_id).unwrap().status, SyncRootStatus::Valid);
    assert!(rt.root(root_id).unwrap().last_checked.is_some());

    // 1. Substantive change in protected paths MUST reset Valid root to Pending & clear last_checked.
    assert!(rt.set_protected_paths(vec![PathBuf::from("/tmp/momiji-r5-priv-b")]));
    assert_eq!(
        rt.root(root_id).unwrap().status,
        SyncRootStatus::Pending,
        "Valid root must not remain Valid after protected paths change"
    );
    assert!(
        rt.root(root_id).unwrap().last_checked.is_none(),
        "last_checked must be cleared after protected paths change"
    );

    // Re-validate under new protection, then trigger fail-closed (17 paths).
    let start = match rt.submit_root_check(root_id) {
        SubmitOutcome::Started(s) => s,
        other => panic!("expected started, got {other:?}"),
    };
    let fin = rt.finish(start.request_id).unwrap();
    assert!(rt.apply_root_result_checked(
        root_id,
        fin.generation,
        fin.protected_generation,
        Ok(ValidatedSyncRoot {
            path: PathBuf::from("/tmp/momiji-r5-root"),
            canonical: PathBuf::from("/tmp/momiji-r5-root"),
            identity: SyncDirIdentity {
                device: 1,
                inode: 501,
            },
        }),
    ));
    assert!(rt.release_finished(start.request_id));
    assert_eq!(rt.root(root_id).unwrap().status, SyncRootStatus::Valid);

    let too_many: Vec<PathBuf> = (0..17)
        .map(|i| PathBuf::from(format!("/tmp/momiji-r5-overflow-{i}")))
        .collect();
    assert!(!rt.set_protected_paths(too_many));
    assert_eq!(
        rt.root(root_id).unwrap().status,
        SyncRootStatus::Pending,
        "Valid root must be reset to Pending on protection failure"
    );
    assert!(rt.root(root_id).unwrap().last_checked.is_none());
}

#[test]
fn r5_b02_case_a_zero_candidates_completion_blocks_older_candidate_revival() {
    let mut rt = SyncRuntime::default();
    assert!(rt.set_protected_paths(Vec::new()));
    let root_id = add_root(&mut rt, "/tmp/momiji-r5-order", 601);
    let target = PathBuf::from("/tmp/momiji-r5-order/doc.txt");

    rt.apply_document_result(
        target.clone(),
        rt.root_generation(),
        Ok(DocumentResolution {
            canonical: target.clone(),
            root: Some((
                root_id,
                SyncDirIdentity {
                    device: 1,
                    inode: 601,
                },
            )),
        }),
    );

    // Start older scan, then start newer scan for the exact same path & generation.
    let old_s = match rt.submit_conflict_scan(&target) {
        SubmitOutcome::Started(s) => s,
        other => panic!("expected old started, got {other:?}"),
    };
    let new_s = match rt.submit_conflict_scan(&target) {
        SubmitOutcome::Started(s) => s,
        other => panic!("expected new started, got {other:?}"),
    };
    assert!(new_s.request_id > old_s.request_id);

    // Newer scan finishes FIRST with 0 candidates (non-truncated) -> removes hint entry.
    let f_new = rt.finish(new_s.request_id).unwrap();
    assert!(rt.apply_conflict_result_with_request(
        target.clone(),
        Vec::new(),
        false,
        f_new.request_id,
        f_new.generation,
        f_new.protected_generation,
    ));
    assert!(rt.release_finished(new_s.request_id));
    assert!(rt.conflict_hint(&target).is_none());

    // Older scan arrives LATE with a stale candidate -> MUST BE REJECTED!
    let f_old = rt.finish(old_s.request_id).unwrap();
    let applied_old = rt.apply_conflict_result_with_request(
        target.clone(),
        vec![PathBuf::from(
            "/tmp/momiji-r5-order/doc (stale conflict).txt",
        )],
        false,
        f_old.request_id,
        f_old.generation,
        f_old.protected_generation,
    );
    assert!(rt.release_finished(old_s.request_id));
    assert!(
        !applied_old,
        "older conflict scan MUST NOT revive candidates after newer 0-candidate completion"
    );
    assert!(rt.conflict_hint(&target).is_none());
    assert_eq!(rt.reserved_bytes(), rt.base_bytes());
}

#[test]
fn r5_b01_disabled_root_preserved_same_protection_keeps_valid_and_stale_cannot_revive() {
    let mut rt = SyncRuntime::default();
    assert!(rt.set_protected_paths(vec![PathBuf::from("/tmp/momiji-r5-p1")]));
    let enabled_id = add_root(&mut rt, "/tmp/momiji-r5-enabled", 511);
    let disabled_id = add_root(&mut rt, "/tmp/momiji-r5-disabled", 512);
    assert!(rt.set_enabled(disabled_id, false));
    assert!(!rt.root(disabled_id).unwrap().root.enabled);

    // Identical logical protected set MUST keep Valid root Valid & last_checked intact.
    assert!(rt.set_protected_paths(vec![
        PathBuf::from("/tmp/momiji-r5-p1"),
        PathBuf::from("/tmp/momiji-r5-p1"),
    ]));
    assert_eq!(rt.root(enabled_id).unwrap().status, SyncRootStatus::Valid);
    assert!(rt.root(enabled_id).unwrap().last_checked.is_some());

    // Start root check under p1, then change protection to p2.
    let old_start = match rt.submit_root_check(enabled_id) {
        SubmitOutcome::Started(s) => s,
        other => panic!("expected started, got {other:?}"),
    };
    assert!(rt.set_protected_paths(vec![PathBuf::from("/tmp/momiji-r5-p2")]));
    assert_eq!(rt.root(enabled_id).unwrap().status, SyncRootStatus::Pending);
    assert!(rt.root(enabled_id).unwrap().last_checked.is_none());
    // Disabled root stays disabled & registration kept.
    assert!(!rt.root(disabled_id).unwrap().root.enabled);
    assert_eq!(rt.roots().len(), 2);

    // Delayed old result from p1 MUST NOT revive Valid status!
    let f_old = rt.finish(old_start.request_id).unwrap();
    let applied = rt.apply_root_result_checked(
        enabled_id,
        f_old.generation,
        f_old.protected_generation,
        Ok(ValidatedSyncRoot {
            path: PathBuf::from("/tmp/momiji-r5-enabled"),
            canonical: PathBuf::from("/tmp/momiji-r5-enabled"),
            identity: SyncDirIdentity {
                device: 1,
                inode: 511,
            },
        }),
    );
    assert!(!applied);
    assert_eq!(rt.root(enabled_id).unwrap().status, SyncRootStatus::Pending);
    assert!(rt.release_finished(old_start.request_id));

    // Fresh check under p2 succeeds and restores Valid.
    let new_start = match rt.submit_root_check(enabled_id) {
        SubmitOutcome::Started(s) => s,
        other => panic!("expected started, got {other:?}"),
    };
    let f_new = rt.finish(new_start.request_id).unwrap();
    assert!(rt.apply_root_result_checked(
        enabled_id,
        f_new.generation,
        f_new.protected_generation,
        Ok(ValidatedSyncRoot {
            path: PathBuf::from("/tmp/momiji-r5-enabled"),
            canonical: PathBuf::from("/tmp/momiji-r5-enabled"),
            identity: SyncDirIdentity {
                device: 1,
                inode: 511,
            },
        }),
    ));
    assert!(rt.release_finished(new_start.request_id));
    assert_eq!(rt.root(enabled_id).unwrap().status, SyncRootStatus::Valid);
    assert_eq!(rt.reserved_bytes(), rt.base_bytes());
}

#[test]
fn r5_b02_cases_b_c_d_f_timeout_eviction_limit_reject_and_error_supersede_old() {
    let mut rt = SyncRuntime::default();
    assert!(rt.set_protected_paths(Vec::new()));
    let root_id = add_root(&mut rt, "/tmp/momiji-r5-cases", 611);
    let target = PathBuf::from("/tmp/momiji-r5-cases/target.txt");
    let seed_doc = |rt: &mut SyncRuntime| {
        rt.apply_document_result(
            target.clone(),
            rt.root_generation(),
            Ok(DocumentResolution {
                canonical: target.clone(),
                root: Some((
                    root_id,
                    SyncDirIdentity {
                        device: 1,
                        inode: 611,
                    },
                )),
            }),
        );
    };
    seed_doc(&mut rt);

    // Case B: Older starts -> newer finishes with 0 candidates -> older times out -> must NOT set truncated hint.
    let old_b = match rt.submit_conflict_scan(&target) {
        SubmitOutcome::Started(s) => s,
        other => panic!("expected old_b, got {other:?}"),
    };
    let new_b = match rt.submit_conflict_scan(&target) {
        SubmitOutcome::Started(s) => s,
        other => panic!("expected new_b, got {other:?}"),
    };
    let f_new_b = rt.finish(new_b.request_id).unwrap();
    assert_eq!(
        rt.apply_conflict_result_outcome(
            target.clone(),
            Vec::new(),
            false,
            f_new_b.request_id,
            f_new_b.generation,
            f_new_b.protected_generation,
        ),
        SyncApplyOutcome::Applied
    );
    assert!(rt.release_finished(new_b.request_id));
    let f_old_b = rt
        .finish_at(old_b.request_id, Instant::now() + Duration::from_secs(10))
        .unwrap();
    assert!(f_old_b.superseded);
    assert!(!f_old_b.timeout_applied);
    assert_eq!(
        rt.apply_conflict_result_outcome(
            target.clone(),
            Vec::new(),
            true,
            f_old_b.request_id,
            f_old_b.generation,
            f_old_b.protected_generation,
        ),
        SyncApplyOutcome::Superseded
    );
    assert!(rt.release_finished(old_b.request_id));
    assert!(!rt.conflict_hint_truncated(&target));

    // Case C: Newer completes with candidate -> hints cleared/evicted -> older arrives -> MUST be Superseded!
    let old_c = match rt.submit_conflict_scan(&target) {
        SubmitOutcome::Started(s) => s,
        other => panic!("expected old_c, got {other:?}"),
    };
    let new_c = match rt.submit_conflict_scan(&target) {
        SubmitOutcome::Started(s) => s,
        other => panic!("expected new_c, got {other:?}"),
    };
    let f_new_c = rt.finish(new_c.request_id).unwrap();
    assert_eq!(
        rt.apply_conflict_result_outcome(
            target.clone(),
            vec![PathBuf::from("/tmp/momiji-r5-cases/target (new).txt")],
            false,
            f_new_c.request_id,
            f_new_c.generation,
            f_new_c.protected_generation,
        ),
        SyncApplyOutcome::Applied
    );
    assert!(rt.release_finished(new_c.request_id));
    rt.clear_conflict_hints();
    assert!(rt.conflict_hint(&target).is_none());

    let f_old_c = rt.finish(old_c.request_id).unwrap();
    assert!(f_old_c.superseded);
    assert_eq!(
        rt.apply_conflict_result_outcome(
            target.clone(),
            vec![PathBuf::from("/tmp/momiji-r5-cases/target (stale).txt")],
            false,
            f_old_c.request_id,
            f_old_c.generation,
            f_old_c.protected_generation,
        ),
        SyncApplyOutcome::Superseded
    );
    assert!(rt.release_finished(old_c.request_id));
    assert!(rt.conflict_hint(&target).is_none());

    // Case D: Newer hits deterministic LimitExceeded (128-hint cap) -> older arrives -> MUST be Superseded!
    for i in 0..SYNC_MAX_CONFLICT_HINTS {
        let p = PathBuf::from(format!("/tmp/momiji-r5-cases/fill-{i}.txt"));
        assert!(rt.set_conflict_hints(
            p,
            vec![PathBuf::from(format!(
                "/tmp/momiji-r5-cases/fill-{i} (c).txt"
            ))],
            false,
        ));
    }
    let old_d = match rt.submit_conflict_scan(&target) {
        SubmitOutcome::Started(s) => s,
        other => panic!("expected old_d, got {other:?}"),
    };
    let new_d = match rt.submit_conflict_scan(&target) {
        SubmitOutcome::Started(s) => s,
        other => panic!("expected new_d, got {other:?}"),
    };
    let f_new_d = rt.finish(new_d.request_id).unwrap();
    assert_eq!(
        rt.apply_conflict_result_outcome(
            target.clone(),
            vec![PathBuf::from("/tmp/momiji-r5-cases/target (overflow).txt")],
            false,
            f_new_d.request_id,
            f_new_d.generation,
            f_new_d.protected_generation,
        ),
        SyncApplyOutcome::LimitExceeded
    );
    assert!(rt.release_finished(new_d.request_id));
    rt.clear_conflict_hints();

    let f_old_d = rt.finish(old_d.request_id).unwrap();
    assert!(f_old_d.superseded);
    assert_eq!(
        rt.apply_conflict_result_outcome(
            target.clone(),
            vec![PathBuf::from("/tmp/momiji-r5-cases/target (old-d).txt")],
            false,
            f_old_d.request_id,
            f_old_d.generation,
            f_old_d.protected_generation,
        ),
        SyncApplyOutcome::Superseded
    );
    assert!(rt.release_finished(old_d.request_id));
    assert!(rt.conflict_hint(&target).is_none());

    // Case F: Newer times out -> older normal result arrives -> MUST be Superseded!
    let old_f = match rt.submit_conflict_scan(&target) {
        SubmitOutcome::Started(s) => s,
        other => panic!("expected old_f, got {other:?}"),
    };
    let new_f = match rt.submit_conflict_scan(&target) {
        SubmitOutcome::Started(s) => s,
        other => panic!("expected new_f, got {other:?}"),
    };
    let f_new_f = rt
        .finish_at(new_f.request_id, Instant::now() + Duration::from_secs(10))
        .unwrap();
    assert!(f_new_f.timed_out && f_new_f.timeout_applied);
    assert!(rt.release_finished(new_f.request_id));
    assert!(rt.conflict_hint_truncated(&target));

    let f_old_f = rt.finish(old_f.request_id).unwrap();
    assert!(f_old_f.superseded);
    assert_eq!(
        rt.apply_conflict_result_outcome(
            target.clone(),
            vec![PathBuf::from("/tmp/momiji-r5-cases/target (old-f).txt")],
            false,
            f_old_f.request_id,
            f_old_f.generation,
            f_old_f.protected_generation,
        ),
        SyncApplyOutcome::Superseded
    );
    assert!(rt.release_finished(old_f.request_id));
    assert!(rt.conflict_hint_truncated(&target));
    assert_eq!(rt.reserved_bytes(), rt.base_bytes());
}

#[test]
fn r5_b02_cases_e_g_h_i_doc_cache_eviction_unrelated_path_and_double_release_safe() {
    let mut rt = SyncRuntime::default();
    assert!(rt.set_protected_paths(Vec::new()));
    let root_id = add_root(&mut rt, "/tmp/momiji-r5-doc", 621);
    let target = PathBuf::from("/tmp/momiji-r5-doc/target.txt");
    let unrelated = PathBuf::from("/tmp/momiji-r5-doc/unrelated.txt");

    // Case E: Older doc check starts -> newer doc check starts & completes -> cache evicted (65+ entries)
    // -> older doc check arrives LATE -> MUST be Superseded (never revives evicted entry)!
    let old_doc = match rt.submit_document_check(&target) {
        SubmitOutcome::Started(s) => s,
        other => panic!("expected old_doc, got {other:?}"),
    };
    let new_doc = match rt.submit_document_check(&target) {
        SubmitOutcome::Started(s) => s,
        other => panic!("expected new_doc, got {other:?}"),
    };
    let f_new = rt.finish(new_doc.request_id).unwrap();
    assert_eq!(
        rt.apply_document_result_outcome(
            target.clone(),
            f_new.request_id,
            f_new.generation,
            f_new.protected_generation,
            Ok(DocumentResolution {
                canonical: target.clone(),
                root: Some((
                    root_id,
                    SyncDirIdentity {
                        device: 1,
                        inode: 621,
                    },
                )),
            }),
        ),
        SyncApplyOutcome::Applied
    );
    assert!(rt.release_finished(new_doc.request_id));
    assert!(rt.document_location(&target).is_some());

    // Evict `target` from the 64-entry bounded document_cache by inserting 65 other entries.
    for i in 0..=SYNC_MAX_DOCUMENT_CACHE_ENTRIES {
        let p = PathBuf::from(format!("/tmp/momiji-r5-doc/evict-{i}.txt"));
        rt.apply_document_result(
            p.clone(),
            rt.root_generation(),
            Ok(DocumentResolution {
                canonical: p,
                root: None,
            }),
        );
    }
    assert!(rt.document_location(&target).is_none());

    // Case G: Unrelated path request starts while `old_doc` is still active -> unrelated MUST NOT be superseded!
    let un_start = match rt.submit_document_check(&unrelated) {
        SubmitOutcome::Started(s) => s,
        other => panic!("expected un_start, got {other:?}"),
    };
    let f_un = rt.finish(un_start.request_id).unwrap();
    assert!(!f_un.superseded);
    assert_eq!(
        rt.apply_document_result_outcome(
            unrelated.clone(),
            f_un.request_id,
            f_un.generation,
            f_un.protected_generation,
            Ok(DocumentResolution {
                canonical: unrelated.clone(),
                root: Some((
                    root_id,
                    SyncDirIdentity {
                        device: 1,
                        inode: 621,
                    },
                )),
            }),
        ),
        SyncApplyOutcome::Applied
    );
    assert!(rt.release_finished(un_start.request_id));
    assert!(rt.document_location(&unrelated).is_some());

    // Now `old_doc` finishes LATE -> MUST be Superseded!
    let f_old = rt.finish(old_doc.request_id).unwrap();
    assert!(f_old.superseded);
    assert_eq!(
        rt.apply_document_result_outcome(
            target.clone(),
            f_old.request_id,
            f_old.generation,
            f_old.protected_generation,
            Ok(DocumentResolution {
                canonical: target.clone(),
                root: Some((
                    root_id,
                    SyncDirIdentity {
                        device: 1,
                        inode: 621,
                    },
                )),
            }),
        ),
        SyncApplyOutcome::Superseded
    );
    assert!(rt.release_finished(old_doc.request_id));
    assert!(!rt.release_finished(old_doc.request_id));
    assert!(rt.document_location(&target).is_none());
    assert!(rt.reserved_bytes() <= SYNC_MAX_MANAGEMENT_BYTES);
    assert_eq!(rt.resources().active, 0);
    assert_eq!(rt.resources().queued, 0);
    assert_eq!(rt.reserved_bytes(), rt.base_bytes());
}

#[test]
fn r5_close_n01_timeout_events_only_for_valid_non_superseded_requests() {
    let mut rt = SyncRuntime::default();
    assert!(rt.set_protected_paths(Vec::new()));
    let _root_id = add_root(&mut rt, "/tmp/momiji-r5-close-to", 701);
    let target = PathBuf::from("/tmp/momiji-r5-close-to/doc.txt");
    let other = PathBuf::from("/tmp/momiji-r5-close-to/other.txt");

    // 1. Superseded active + superseded queued expire -> MUST emit 0 timeout_events!
    let a_old = match rt.submit_document_check(&target) {
        SubmitOutcome::Started(s) => s,
        other => panic!("expected a_old started, got {other:?}"),
    };
    let a_other = match rt.submit_document_check(&other) {
        SubmitOutcome::Started(s) => s,
        other => panic!("expected a_other started, got {other:?}"),
    };
    // Queue an older request for `target`, then supersede BOTH `a_old` and `q_old` with `q_new`.
    assert_eq!(rt.submit_document_check(&target), SubmitOutcome::Queued);
    assert_eq!(rt.submit_document_check(&target), SubmitOutcome::Queued);
    // Complete `a_other` cleanly first so `q_old` (superseded) is skipped and `q_new` starts!
    let f_other = rt.finish(a_other.request_id).unwrap();
    let q_new = f_other
        .next
        .expect("q_new should start after skipping superseded q_old");
    assert!(rt.release_finished(a_other.request_id));
    // Complete `q_new` cleanly BEFORE `a_old` expires.
    let f_qnew = rt.finish(q_new.request_id).unwrap();
    assert!(rt.apply_document_result_checked(
        target.clone(),
        f_qnew.request_id,
        f_qnew.generation,
        f_qnew.protected_generation,
        Ok(DocumentResolution {
            canonical: target.clone(),
            root: None,
        }),
    ));
    assert!(rt.release_finished(q_new.request_id));
    assert_eq!(rt.take_timeout_events(), 0);

    // Expire superseded `a_old` -> active slot & reservation STAY held until real finish,
    // AND `take_timeout_events()` MUST remain 0!
    let past = Instant::now() + Duration::from_secs(10);
    rt.expire_overdue_at(past);
    assert_eq!(
        rt.take_timeout_events(),
        0,
        "superseded active timeout must NOT increment timeout_events"
    );
    assert_eq!(rt.resources().active, 1);
    assert!(rt.reserved_bytes() > rt.base_bytes());
    let f_aold = rt.finish_at(a_old.request_id, past).unwrap();
    assert!(f_aold.superseded);
    assert!(rt.release_finished(a_old.request_id));
    assert_eq!(rt.take_timeout_events(), 0);

    // 2. Protection-invalidated active request expires -> MUST emit 0 timeout_events!
    let stale_p = match rt.submit_document_check(&target) {
        SubmitOutcome::Started(s) => s,
        other => panic!("expected stale_p started, got {other:?}"),
    };
    assert!(rt.set_protected_paths(vec![PathBuf::from("/tmp/momiji-r5-close-priv")]));
    rt.expire_overdue_at(past);
    assert_eq!(
        rt.take_timeout_events(),
        0,
        "protection-invalidated timeout must NOT increment timeout_events"
    );
    let _ = rt.finish_at(stale_p.request_id, past).unwrap();
    assert!(rt.release_finished(stale_p.request_id));
    assert_eq!(rt.take_timeout_events(), 0);

    // 3. Currently valid request expires -> MUST emit exactly 1 timeout_event (and no duplicate on finish)!
    let valid_req = match rt.submit_document_check(&target) {
        SubmitOutcome::Started(s) => s,
        other => panic!("expected valid_req started, got {other:?}"),
    };
    let future_past = Instant::now() + Duration::from_secs(10);
    rt.expire_overdue_at(future_past);
    assert_eq!(
        rt.take_timeout_events(),
        1,
        "valid active timeout must emit exactly 1 timeout_event"
    );
    let f_valid = rt.finish_at(valid_req.request_id, future_past).unwrap();
    assert!(f_valid.timed_out && f_valid.already_timed_out_by_timer);
    assert_eq!(
        rt.take_timeout_events(),
        0,
        "late finish after timer timeout must NOT double-count timeout_events"
    );
    assert!(rt.release_finished(valid_req.request_id));
    assert!(!rt.release_finished(valid_req.request_id));
    assert_eq!(rt.resources().active, 0);
    assert_eq!(rt.resources().queued, 0);
    assert_eq!(rt.reserved_bytes(), rt.base_bytes());
}
