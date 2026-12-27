// SPDX-License-Identifier: Apache-2.0
//! Phase 8-6-2B-R5 R4-01 regression: the network body-save runtime uses the Owner-approved
//! 256 MiB single-save cap / 256 MiB total budget, a fixed 256 KiB initial reservation taken at
//! admission, and a worker-side grow by the exact difference only (no double-counting).

use momiji_app::mount_runtime::{
    BoundedNetworkIoCoordinator, NETWORK_BODY_SAVE_MAX_ACTIVE, NETWORK_BODY_SAVE_MAX_FINISHING,
    NETWORK_BODY_SAVE_SINGLE_CAP_BYTES, NETWORK_BODY_SAVE_TOTAL_BUDGET_BYTES,
    NETWORK_SAVE_INITIAL_RESERVATION_BYTES, NetworkSlotReject,
};

const MIB: usize = 1024 * 1024;

#[test]
fn r5_network_budget_constants_match_owner_contract() {
    assert_eq!(NETWORK_BODY_SAVE_SINGLE_CAP_BYTES, 256 * MIB);
    assert_eq!(NETWORK_BODY_SAVE_TOTAL_BUDGET_BYTES, 256 * MIB);
    assert_eq!(NETWORK_BODY_SAVE_MAX_ACTIVE, 2);
    assert_eq!(NETWORK_BODY_SAVE_MAX_FINISHING, 8);
    assert_eq!(NETWORK_SAVE_INITIAL_RESERVATION_BYTES, 256 * 1024);
    let coordinator = BoundedNetworkIoCoordinator::new_network_body_save();
    let snap = coordinator.snapshot();
    assert_eq!(snap.budget_bytes, 256 * MIB);
    assert_eq!(snap.single_cap_bytes, 256 * MIB);
}

#[test]
fn r5_initial_reservation_then_exact_delta_grow_without_double_count() {
    let coordinator = BoundedNetworkIoCoordinator::new_network_body_save();
    // Admission reserves the fixed 256 KiB before any worker-side length computation.
    let lease = coordinator
        .try_acquire(NETWORK_SAVE_INITIAL_RESERVATION_BYTES)
        .expect("admission lease");
    assert_eq!(lease.reserved_bytes(), 256 * 1024);
    assert_eq!(coordinator.snapshot().reserved_bytes, 256 * 1024);
    // The worker's exact reservation already includes the same fixed 256 KiB; growing to it
    // must reserve only the difference, never the fixed amount twice.
    let exact = 64 * MIB + 256 * 1024;
    lease.try_grow_to(exact).expect("exact grow");
    assert_eq!(lease.reserved_bytes(), exact);
    assert_eq!(coordinator.snapshot().reserved_bytes, exact);
    // Growing to a smaller-or-equal total is a no-op, never a shrink that could hide usage.
    lease.try_grow_to(1024).expect("no-op grow");
    assert_eq!(lease.reserved_bytes(), exact);
    drop(lease);
    assert_eq!(coordinator.snapshot().reserved_bytes, 0);
    assert_eq!(coordinator.snapshot().active, 0);
}

#[test]
fn r5_single_save_over_cap_is_rejected_without_changing_reservation() {
    let coordinator = BoundedNetworkIoCoordinator::new_network_body_save();
    let lease = coordinator
        .try_acquire(NETWORK_SAVE_INITIAL_RESERVATION_BYTES)
        .expect("admission lease");
    assert!(matches!(
        lease.try_grow_to(256 * MIB + 1),
        Err(NetworkSlotReject::BudgetExceeded)
    ));
    // The failed grow must not have partially reserved anything.
    assert_eq!(
        lease.reserved_bytes(),
        NETWORK_SAVE_INITIAL_RESERVATION_BYTES
    );
    assert_eq!(
        coordinator.snapshot().reserved_bytes,
        NETWORK_SAVE_INITIAL_RESERVATION_BYTES
    );
    drop(lease);
    assert_eq!(coordinator.snapshot().reserved_bytes, 0);
}

#[test]
fn r5_total_budget_competition_between_large_saves() {
    let coordinator = BoundedNetworkIoCoordinator::new_network_body_save();
    let a = coordinator
        .try_acquire(NETWORK_SAVE_INITIAL_RESERVATION_BYTES)
        .expect("a");
    let b = coordinator
        .try_acquire(NETWORK_SAVE_INITIAL_RESERVATION_BYTES)
        .expect("b");
    a.try_grow_to(200 * MIB).expect("a grows within total");
    // A second large save that would exceed the shared 256 MiB total is refused before
    // publication, and the first save's reservation is untouched.
    assert!(matches!(
        b.try_grow_to(100 * MIB),
        Err(NetworkSlotReject::BudgetExceeded)
    ));
    assert_eq!(b.reserved_bytes(), NETWORK_SAVE_INITIAL_RESERVATION_BYTES);
    assert_eq!(
        coordinator.snapshot().reserved_bytes,
        200 * MIB + NETWORK_SAVE_INITIAL_RESERVATION_BYTES
    );
    // A small grow that still fits the total remains possible for the second save.
    b.try_grow_to(16 * MIB).expect("small grow fits");
    assert_eq!(coordinator.snapshot().reserved_bytes, 216 * MIB);
    drop(a);
    drop(b);
    // Real worker exit (lease drop) releases everything: balance returns to exactly 0 B.
    assert_eq!(coordinator.snapshot().reserved_bytes, 0);
}

#[test]
fn r5_two_small_saves_run_in_parallel() {
    let coordinator = BoundedNetworkIoCoordinator::new_network_body_save();
    let a = coordinator
        .try_acquire(NETWORK_SAVE_INITIAL_RESERVATION_BYTES)
        .expect("a");
    let b = coordinator
        .try_acquire(NETWORK_SAVE_INITIAL_RESERVATION_BYTES)
        .expect("b");
    a.try_grow_to(4 * MIB + 256 * 1024).unwrap();
    b.try_grow_to(4 * MIB + 256 * 1024).unwrap();
    let snap = coordinator.snapshot();
    assert_eq!(snap.active, 2);
    assert_eq!(snap.reserved_bytes, 8 * MIB + 512 * 1024);
    // The third concurrent save is still refused by the active slot limit.
    assert!(matches!(
        coordinator.try_acquire(NETWORK_SAVE_INITIAL_RESERVATION_BYTES),
        Err(NetworkSlotReject::ActiveLimitReached)
    ));
    drop(a);
    drop(b);
    assert_eq!(coordinator.snapshot().reserved_bytes, 0);
}

#[test]
fn r5_timed_out_lease_cannot_grow_but_keeps_reservation_until_drop() {
    let coordinator = BoundedNetworkIoCoordinator::new_network_body_save();
    let lease = coordinator
        .try_acquire(NETWORK_SAVE_INITIAL_RESERVATION_BYTES)
        .expect("lease");
    lease.try_grow_to(32 * MIB).expect("grow before timeout");
    assert!(coordinator.mark_logical_timeout(lease.id()));
    // Logical timeout must not free the reservation early, and further growth is refused.
    assert!(matches!(
        lease.try_grow_to(48 * MIB),
        Err(NetworkSlotReject::BudgetExceeded)
    ));
    let snap = coordinator.snapshot();
    assert_eq!(snap.active, 0);
    assert_eq!(snap.finishing, 1);
    assert_eq!(snap.reserved_bytes, 32 * MIB);
    drop(lease);
    assert_eq!(coordinator.snapshot().reserved_bytes, 0);
    assert_eq!(coordinator.snapshot().finishing, 0);
}
