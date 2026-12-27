// SPDX-License-Identifier: Apache-2.0

//! Application-wide single-job export/print coordinator with explicit phase state machine
//! and RAII slot ownership (B-P6-R2-03).
//!
//! Guarantees:
//! - At most one export/print job (HTML, PDF, or Print) runs at a time across the app.
//! - Requesting cancellation transitions `Running -> Cancelling` WITHOUT releasing the
//!   exclusive slot; new export/print requests remain rejected until the old background
//!   job actually terminates and drops its [`ExportJobRunGuard`].
//! - Entering the atomic commit boundary (`Finalizing` — final file save or Preview handoff)
//!   succeeds only if the job has not been cancelled; once in `Finalizing`, subsequent cancel
//!   requests report `AlreadyFinalizing` so committed outputs are never deleted or misreported.
//! - Normal completion, errors, dialog cancellation, and early returns all release the slot
//!   deterministically via `Drop`, and stale job IDs can never mutate a newer job's state.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExportJobPhase {
    Idle,
    Running,
    Cancelling,
    Finalizing,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExportJobBusy {
    pub active_kind: &'static str,
    pub phase: ExportJobPhase,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CancelJobOutcome {
    Requested { id: u64, kind: &'static str },
    AlreadyCancelling { id: u64, kind: &'static str },
    AlreadyFinalizing { id: u64, kind: &'static str },
    NoActiveJob,
}

#[derive(Debug)]
struct ActiveSlot {
    id: u64,
    kind: &'static str,
    phase: ExportJobPhase,
    cancel: Arc<AtomicBool>,
}

#[derive(Debug, Default)]
struct ExportJobState {
    next_id: u64,
    active: Option<ActiveSlot>,
}

#[derive(Clone, Debug, Default)]
pub struct ExportJobManager {
    inner: Arc<Mutex<ExportJobState>>,
}

impl ExportJobManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Acquires the single application-wide export/print slot if currently `Idle`.
    /// Fails closed with [`ExportJobBusy`] if a job is `Running`, `Cancelling`, or `Finalizing`.
    pub fn begin(&self, kind: &'static str) -> Result<ExportJobRunGuard, ExportJobBusy> {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(active) = &state.active {
            return Err(ExportJobBusy {
                active_kind: active.kind,
                phase: active.phase,
            });
        }
        state.next_id = state.next_id.wrapping_add(1).max(1);
        let id = state.next_id;
        let cancel = Arc::new(AtomicBool::new(false));
        state.active = Some(ActiveSlot {
            id,
            kind,
            phase: ExportJobPhase::Running,
            cancel: cancel.clone(),
        });
        Ok(ExportJobRunGuard {
            manager: self.inner.clone(),
            id,
            kind,
            cancel,
            released: false,
        })
    }

    /// Requests cooperative cancellation of the currently active job.
    /// Does NOT release the exclusive slot until the running job's [`ExportJobRunGuard`] drops.
    pub fn request_cancel(&self) -> CancelJobOutcome {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(active) = state.active.as_mut() else {
            return CancelJobOutcome::NoActiveJob;
        };
        match active.phase {
            ExportJobPhase::Running => {
                active.phase = ExportJobPhase::Cancelling;
                active.cancel.store(true, Ordering::Relaxed);
                CancelJobOutcome::Requested {
                    id: active.id,
                    kind: active.kind,
                }
            }
            ExportJobPhase::Cancelling => CancelJobOutcome::AlreadyCancelling {
                id: active.id,
                kind: active.kind,
            },
            ExportJobPhase::Finalizing => CancelJobOutcome::AlreadyFinalizing {
                id: active.id,
                kind: active.kind,
            },
            ExportJobPhase::Idle => CancelJobOutcome::NoActiveJob,
        }
    }

    pub fn phase(&self) -> ExportJobPhase {
        let state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state
            .active
            .as_ref()
            .map_or(ExportJobPhase::Idle, |a| a.phase)
    }

    pub fn active_kind(&self) -> Option<&'static str> {
        let state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.active.as_ref().map(|a| a.kind)
    }

    pub fn active_id(&self) -> Option<u64> {
        let state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.active.as_ref().map(|a| a.id)
    }

    pub fn is_active(&self) -> bool {
        self.phase() != ExportJobPhase::Idle
    }
}

/// RAII ownership guard for an active export/print job.
/// Kept alive across the entire async/background job lifetime so the slot is released
/// ONLY when the background job actually finishes.
#[derive(Debug)]
pub struct ExportJobRunGuard {
    manager: Arc<Mutex<ExportJobState>>,
    id: u64,
    kind: &'static str,
    cancel: Arc<AtomicBool>,
    released: bool,
}

impl ExportJobRunGuard {
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn kind(&self) -> &'static str {
        self.kind
    }

    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        self.cancel.clone()
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// Atomically transitions `Running -> Finalizing` immediately before committing the
    /// output file or handing off to Preview. Returns `false` if cancellation was already
    /// requested, preventing late commits or Preview launches after cancel.
    pub fn try_enter_finalizing(&self) -> bool {
        let mut state = self
            .manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(active) = state.active.as_mut() else {
            return false;
        };
        if active.id != self.id
            || active.phase != ExportJobPhase::Running
            || self.cancel.load(Ordering::Relaxed)
        {
            return false;
        }
        active.phase = ExportJobPhase::Finalizing;
        true
    }

    pub fn phase(&self) -> ExportJobPhase {
        let state = self
            .manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &state.active {
            Some(active) if active.id == self.id => active.phase,
            _ => ExportJobPhase::Idle,
        }
    }

    /// Releases the job slot explicitly and returns whether this guard still owned the active slot.
    pub fn release(&mut self) -> bool {
        if self.released {
            return false;
        }
        self.released = true;
        let mut state = self
            .manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.active.as_ref().is_some_and(|a| a.id == self.id) {
            state.active = None;
            true
        } else {
            false
        }
    }
}

impl Drop for ExportJobRunGuard {
    fn drop(&mut self) {
        let _ = self.release();
    }
}
