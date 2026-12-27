// SPDX-License-Identifier: Apache-2.0

use super::*;
use momiji_storage::{Encoding, folder_compare::FolderCompareEntry};
use std::mem::size_of;

fn roots(label: &str) -> (PathBuf, PathBuf, PathBuf) {
    let root = make_temp_dir(label);
    let left = root.join("left");
    let right = root.join("right");
    fs::create_dir_all(&left).unwrap();
    fs::create_dir_all(&right).unwrap();
    (root, left, right)
}

#[test]
fn a5_r3_management_capacity_and_overlap_precede_entry_mutation() {
    let (root, left, right) = roots("r3-capacity");
    let cfg = FolderCompareConfig::default();
    let cancel = AtomicBool::new(false);
    let budget = TestBudget::new(DEFAULT_SESSION_MEMORY_BUDGET_BYTES);
    let mut compare =
        compare_folders_with_budget(&left, &right, &cfg, &budget, &cancel, |_| {}).unwrap();
    assert!(compare.entries.is_empty());
    assert_eq!(compare.lease_storage_capacity(), 0);
    assert!(compare.lease_handle_heap_bytes() > 0);
    assert_eq!(budget.snapshot().1, compare.exact_entries_retained_bytes());
    fs::write(left.join("entry.txt"), b"synthetic").unwrap();
    let load = || {
        compare_single_relative_path_leased_with_budget(
            &left,
            &right,
            "entry.txt",
            &cfg,
            &budget,
            &cancel,
        )
        .unwrap()
    };
    let entry = load();
    let before = compare.reserved_bytes();
    let handles = size_of::<TestLeaseHandle>();
    let new_array = 4 * size_of::<FolderCompareEntry>();
    let bookkeeping = 4 * size_of::<FolderMemoryLease>() + handles;
    let short_bound = budget.snapshot().1 + new_array + handles + bookkeeping - 1;
    budget.inner.lock().unwrap().max = short_bound;
    assert!(matches!(
        compare.apply_single_entry_update("entry.txt", entry, &budget),
        Err(FolderCompareError::MemoryBudgetExceeded(_))
    ));
    assert!(compare.entries.is_empty());
    assert_eq!(compare.lease_storage_capacity(), 0);
    assert_eq!(compare.reserved_bytes(), before);
    assert_eq!(budget.snapshot().1, before);
    budget.inner.lock().unwrap().max = DEFAULT_SESSION_MEMORY_BUDGET_BYTES;
    let entry = load();
    assert!(entry.is_some());
    let exact_peak = budget.snapshot().1 + new_array + handles + bookkeeping;
    budget.reset_peak();
    budget.inner.lock().unwrap().max = exact_peak;
    compare
        .apply_single_entry_update("entry.txt", entry, &budget)
        .unwrap();
    assert_eq!(budget.snapshot().2, exact_peak);
    assert_eq!(compare.lease_storage_capacity(), 4);
    assert_eq!(
        compare.reserved_bytes(),
        compare.exact_entries_retained_bytes()
    );
    budget.inner.lock().unwrap().max = DEFAULT_SESSION_MEMORY_BUDGET_BYTES;

    for index in 0..18 {
        let name = format!("{}-{index}.txt", "long-relative-name".repeat(8));
        fs::write(left.join(&name), b"content").unwrap();
        let update = compare_single_relative_path_leased_with_budget(
            &left, &right, &name, &cfg, &budget, &cancel,
        )
        .unwrap();
        compare
            .apply_single_entry_update(&name, update, &budget)
            .unwrap();
    }
    for name in compare
        .entries
        .iter()
        .map(|e| e.relative_path.clone())
        .collect::<Vec<_>>()
    {
        compare
            .apply_single_entry_update(&name, None, &budget)
            .unwrap();
    }
    assert!(compare.entries.is_empty());
    assert!(compare.entries.capacity() > 0);
    assert!(compare.lease_storage_capacity() > 0);
    assert_eq!(budget.snapshot().1, compare.reserved_bytes());
    assert_eq!(
        compare.reserved_bytes(),
        compare.exact_entries_retained_bytes()
    );
    eprintln!(
        "A5_R3_AFTER_DELETE entry_capacity={} lease_capacity={} handle_heap={} reserved={}",
        compare.entries.capacity(),
        compare.lease_storage_capacity(),
        compare.lease_handle_heap_bytes(),
        compare.reserved_bytes()
    );
    let shared = Arc::new(compare);
    let gui = Arc::clone(&shared);
    drop(shared);
    assert!(budget.snapshot().1 > 0);
    drop(gui);
    assert_eq!(budget.snapshot().1, 0);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a5_r3_report_handle_budget_denial_and_managed_lifetime() {
    let (root, left, right) = roots("r3-report");
    let rec = RecoveryStore::open(root.join("recovery")).unwrap();
    let relative = "path-a/path-b/path-c/synthetic.txt";
    fs::create_dir_all(left.join("path-a/path-b/path-c")).unwrap();
    fs::write(left.join(relative), b"only source").unwrap();
    let plan_budget = TestBudget::new(DEFAULT_SESSION_MEMORY_BUDGET_BYTES);
    let cancel = AtomicBool::new(false);
    let comparison = compare_folders_with_budget(
        &left,
        &right,
        &FolderCompareConfig::default(),
        &plan_budget,
        &cancel,
        |_| {},
    )
    .unwrap();
    let mut plan = build_copy_plan_with_budget(
        1,
        2,
        &comparison,
        CopyDirection::LeftToRight,
        &[relative.to_owned()],
        8,
        &plan_budget,
        &cancel,
    )
    .unwrap();
    let setup = CopyExecutionContext {
        current_session_id: 1,
        current_compare_generation: 2,
        current_config_hash: plan.config_hash,
        expected_direction: CopyDirection::LeftToRight,
    };
    let payload =
        estimate_copy_report_worst_case_bytes(&plan, rec.root().as_os_str().len()).unwrap();
    assert!(estimate_copy_report_worst_case_bytes(&plan, usize::MAX).is_none());
    let bound = 3 * momiji_storage::folder_compare::STREAM_BUFFER_BYTES
        + 2 * size_of::<TestLeaseHandle>()
        + payload;
    let short = TestBudget::new(bound - 1);
    assert!(matches!(
        execute_copy_plan_with_budget(&mut plan, setup, &rec, &(), &(), &short, &cancel,),
        Err(FolderCompareError::MemoryBudgetExceeded(_))
    ));
    assert!(!right.join("path-a").exists());
    assert!(!plan.items[0].already_succeeded);
    assert_eq!(short.snapshot().1, 0);

    let exact = TestBudget::new(bound);
    // Darwin lazily allocates the pthread Mutex backing for the test budget
    // itself. Initialize it before tracing per-report allocations.
    assert_eq!(exact.snapshot().1, 0);
    let (metrics, heap_peak, residual) = measure_thread_managed_heap(|| {
        let report =
            execute_copy_plan_with_budget(&mut plan, setup, &rec, &(), &(), &exact, &cancel)
                .unwrap();
        assert_eq!(report.succeeded_count, 1);
        assert_eq!(report.items[0].created_parent_dirs.len(), 3);
        assert_eq!(
            report.lease_handle_heap_bytes(),
            size_of::<TestLeaseHandle>()
        );
        let owner = Arc::new(report);
        let other = Arc::clone(&owner);
        let retained = THREAD_LIVE_BYTES.with(Cell::get);
        let reserved = exact.snapshot().1;
        let peak = exact.snapshot().2;
        assert_eq!(reserved, owner.exact_retained_bytes());
        drop(owner);
        assert_eq!(exact.snapshot().1, reserved);
        drop(other);
        assert_eq!(exact.snapshot().1, 0);
        (retained, reserved, peak)
    });
    assert_eq!(metrics.2, bound);
    assert!(heap_peak <= metrics.2);
    eprintln!(
        "A5_R3_REPORT actual_peak={heap_peak} reserved_peak={} actual_retained={} reserved_retained={} lease_capacity=0 handle_heap={} final_heap={residual} final_reserved=0",
        metrics.2,
        metrics.0,
        metrics.1,
        size_of::<TestLeaseHandle>()
    );
    assert!(metrics.0 <= metrics.1);
    assert_eq!(residual, 0);
    assert_eq!(fs::read(right.join(relative)).unwrap(), b"only source");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a5_r3_registration_restore_and_conflict_respect_copy_and_save_guards() {
    let (root, _, right) = roots("r3-registration");
    let destination = right.join("protected.txt");
    let unrelated = right.join("unrelated.txt");
    fs::write(&destination, b"disk version").unwrap();
    fs::write(&unrelated, b"unrelated").unwrap();
    let registry = LiveDocumentRegistry::new();
    let acquired = Barrier::new(2);
    let finish = Barrier::new(2);
    let mut app = App::new();
    app.set_document_arbitrator(Arc::clone(&registry));

    let outcome = thread::scope(|scope| {
        scope.spawn(|| {
            let guard = registry.acquire_reservation(&destination, None).unwrap();
            acquired.wait();
            finish.wait();
            drop(guard);
        });
        acquired.wait();
        // Always release the worker, including when an assertion fails.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let clean = app
                .attach_opened(OpenDocument::load(destination.clone(), None).unwrap())
                .unwrap();
            let primary = app.add_view(clean, Mode::Text).unwrap();
            let shared = app.add_view(clean, Mode::Text).unwrap();
            sync_app_to_registry(&app, &[primary, shared], &registry);
            assert_eq!(registry.active_reservation_count(), 1);
            assert!(!app.view_state(primary).unwrap().dirty);
            assert!(matches!(
                app.attach_recovered("unsaved", Encoding::Utf8, false, Some(destination.clone())),
                Err(AppError::CopyCommitInProgress)
            ));
            assert!(matches!(
                app.dispatch(
                    shared,
                    CommandId::ReplaceSelection,
                    CommandArgs::Text("denied".into())
                ),
                Err(AppError::CopyCommitInProgress)
            ));
            let other = app
                .attach_recovered("unrelated draft", Encoding::Utf8, false, Some(unrelated))
                .unwrap();
            let other_view = app.add_view(other, Mode::Text).unwrap();
            assert!(app.view_state(other_view).unwrap().dirty);
            registry.record_observed_conflict(&destination);
            assert!(registry.is_path_reserved_for_copy(&destination));
            assert!(!app.view_state(primary).unwrap().dirty);
            let path = right.join("save-target.txt");
            let save = registry.try_begin_save(None, &path).unwrap();
            registry.replace_entries(vec![]);
            assert_eq!(registry.active_save_count(), 1);
            assert!(registry.acquire_reservation(&path, None).is_err());
            assert_eq!(registry.active_reservation_count(), 1);
            drop(save);
        }));
        finish.wait();
        result
    });
    if let Err(payload) = outcome {
        std::panic::resume_unwind(payload);
    }
    assert_eq!(registry.active_reservation_count(), 0);
    assert_eq!(registry.active_save_count(), 0);
    let recovered = app
        .attach_recovered("unsaved", Encoding::Utf8, false, Some(destination.clone()))
        .unwrap();
    let view = app.add_view(recovered, Mode::Text).unwrap();
    assert!(app.view_state(view).unwrap().dirty);
    assert!(registry.acquire_reservation(&destination, None).is_err());
    assert_eq!(fs::read(destination).unwrap(), b"disk version");
    fs::remove_dir_all(root).unwrap();
}
