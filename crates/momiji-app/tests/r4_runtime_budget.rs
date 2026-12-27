// SPDX-License-Identifier: Apache-2.0

//! Phase 8-6-2B-R4 E-02/E-03 regression: the network save admission lease is reserved before the
//! worker starts, then grows with the exact bounded footprint inside the worker; the GUI thread
//! never runs the document-sized length scan.

use std::sync::atomic::AtomicBool;

use momiji_app::mount_runtime::{BoundedNetworkIoCoordinator, NetworkSlotReject};
use momiji_app::{App, CommandArgs, CommandId, Mode};

#[test]
fn r4_network_lease_grows_exactly_and_respects_limits() {
    let coordinator = BoundedNetworkIoCoordinator::new_network_body_save();
    let first = coordinator.try_acquire(0).expect("admission lease");
    assert_eq!(coordinator.snapshot().active, 1);
    assert_eq!(coordinator.snapshot().reserved_bytes, 0);
    first.try_grow(1024 * 1024).expect("grow");
    assert_eq!(coordinator.snapshot().reserved_bytes, 1024 * 1024);
    // R5: the single-save cap is now 256 MiB; growing 1 MiB past it must still fail closed
    // without changing the lease (total budget is also 256 MiB).
    assert!(matches!(
        first.try_grow(256 * 1024 * 1024),
        Err(NetworkSlotReject::BudgetExceeded)
    ));
    drop(first);
    assert_eq!(coordinator.snapshot().reserved_bytes, 0);
}

#[test]
fn r4_network_admission_slots_are_independent_of_memory_growth() {
    let coordinator = BoundedNetworkIoCoordinator::new_network_body_save();
    let a = coordinator.try_acquire(0).expect("a");
    let b = coordinator.try_acquire(0).expect("b");
    assert!(matches!(
        coordinator.try_acquire(0),
        Err(NetworkSlotReject::ActiveLimitReached)
    ));
    a.try_grow(4 * 1024 * 1024).unwrap();
    b.try_grow(4 * 1024 * 1024).unwrap();
    let snapshot = coordinator.snapshot();
    assert_eq!(snapshot.reserved_bytes, 8 * 1024 * 1024);
    drop(a);
    drop(b);
    assert_eq!(coordinator.snapshot().reserved_bytes, 0);
}

#[test]
fn r4_exact_reservation_is_cancellable_and_uses_bounded_fixed_overhead() {
    let mut app = App::new();
    let text = "新規文書😀\n二行目\n";
    let document = app.create_document(text).unwrap();
    let view = app.add_view(document, Mode::Text).unwrap();
    let momiji_app::CommandResult::SaveRequested(job) = app
        .dispatch(
            view,
            CommandId::SaveAs,
            CommandArgs::SaveAs(std::env::temp_dir().join("r4-budget.txt")),
        )
        .unwrap()
    else {
        panic!("expected save job");
    };
    let cancel = AtomicBool::new(false);
    let exact = job.estimated_memory_bytes_cancellable(&cancel).unwrap();
    assert_eq!(exact, text.len() + 256 * 1024);
    assert_eq!(job.estimated_memory_bytes(), exact);
    let cancelled = AtomicBool::new(true);
    assert!(job.estimated_memory_bytes_cancellable(&cancelled).is_err());
}
