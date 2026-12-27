// SPDX-License-Identifier: Apache-2.0
#![allow(unsafe_code)]

//! Minimal macOS native trackpad pinch (`NSEventTypeMagnify`) monitor (Phase 5-FINAL §10).
//!
//! GPUI 0.2.2 does not expose magnification/pinch gesture events. This module attaches a
//! single AppKit local event monitor (`NSEventMaskMagnify = 1 << 30`) via the standard
//! macOS Objective-C runtime ABI with zero additional crate dependencies and zero GPUI forks.
//!
//! Safety guarantees:
//! - Only listens to `NSEventMaskMagnify` (never intercepts scroll wheels or OS accessibility zoom).
//! - Returns the `NSEvent` unmodified to AppKit.
//! - Accumulates magnification deltas lock-free in fixed-point `AtomicI64` for consumption on
//!   GPUI's main window thread.

#[cfg(target_os = "macos")]
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

const SCALE: f64 = 10_000.0;
/// 0.05 of a size step, below which `Shell::set_font_size` changes nothing.
const SMALLEST_STEP: i64 = (0.05 / 14.0 * SCALE) as i64 + 1;
static PENDING_MAGNIFICATION: AtomicI64 = AtomicI64::new(0);
static INSTALLED: AtomicBool = AtomicBool::new(false);

/// Consumes and resets accumulated magnification delta (positive = pinch-out / zoom in,
/// negative = pinch-in / zoom out).
pub(crate) fn take_pending_magnification() -> f64 {
    // A slow pinch on Windows sends turns too small to change the size: they wait for more.
    if cfg!(windows) && PENDING_MAGNIFICATION.load(Ordering::Acquire).abs() < SMALLEST_STEP {
        return 0.0;
    }
    let raw = PENDING_MAGNIFICATION.swap(0, Ordering::AcqRel);
    if raw == 0 { 0.0 } else { (raw as f64) / SCALE }
}

/// Adds wheel turns with Ctrl (Windows, `wheel_zoom`): one notch is one step of the size, as
/// the commands of the View menu. `Shell::apply_magnification_delta` takes 14 steps for 1.0.
#[cfg(windows)]
pub(super) fn add_wheel_turns(turns: f64) {
    PENDING_MAGNIFICATION.fetch_add((turns / 14.0 * SCALE).round() as i64, Ordering::AcqRel);
}

/// Injects a synthetic magnification delta (used for automated verification of the common
/// magnification -> font-size pipeline).
#[cfg(feature = "gui-test")]
pub(crate) fn inject_synthetic_magnification(delta: f64) {
    if delta.is_finite() {
        let fixed = (delta * SCALE).round() as i64;
        PENDING_MAGNIFICATION.fetch_add(fixed, Ordering::AcqRel);
    }
}

#[cfg(target_os = "macos")]
#[repr(C)]
struct BlockDescriptor {
    reserved: usize,
    size: usize,
}

#[cfg(target_os = "macos")]
#[repr(C)]
struct GlobalBlock {
    isa: *const c_void,
    flags: i32,
    reserved: i32,
    invoke: unsafe extern "C" fn(*const c_void, *mut c_void) -> *mut c_void,
    descriptor: *const BlockDescriptor,
}

#[cfg(target_os = "macos")]
unsafe impl Sync for GlobalBlock {}

#[cfg(target_os = "macos")]
#[link(name = "objc")]
#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {
    static _NSConcreteGlobalBlock: c_void;
    fn objc_getClass(name: *const std::ffi::c_char) -> *mut c_void;
    fn sel_registerName(name: *const std::ffi::c_char) -> *mut c_void;
    fn objc_msgSend();
}

#[cfg(target_os = "macos")]
unsafe extern "C" fn handle_magnify_event(
    _block: *const c_void,
    event: *mut c_void,
) -> *mut c_void {
    if !event.is_null() {
        // Call `-[NSEvent magnification]` -> CGFloat (f64 on 64-bit macOS).
        let sel = unsafe { sel_registerName(c"magnification".as_ptr()) };
        let msg_send: unsafe extern "C" fn(*mut c_void, *mut c_void) -> f64 =
            unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        let delta = unsafe { msg_send(event, sel) };
        if delta.is_finite() && delta.abs() > 1e-6 {
            let fixed = (delta * SCALE).round() as i64;
            PENDING_MAGNIFICATION.fetch_add(fixed, Ordering::AcqRel);
        }
    }
    event
}

#[cfg(target_os = "macos")]
static BLOCK_DESCRIPTOR: BlockDescriptor = BlockDescriptor {
    reserved: 0,
    size: std::mem::size_of::<GlobalBlock>(),
};

/// Installs the process-wide AppKit local monitor for `NSEventMaskMagnify` (idempotent).
/// Must be called on the main AppKit thread after `Application` starts.
#[cfg(target_os = "macos")]
pub(crate) fn install_magnify_monitor() {
    if INSTALLED.swap(true, Ordering::AcqRel) {
        return;
    }
    // NSEventMaskMagnify = 1 << NSEventTypeMagnify (30)
    const NS_EVENT_MASK_MAGNIFY: u64 = 1u64 << 30;
    // BLOCK_IS_GLOBAL = (1 << 28)
    const BLOCK_IS_GLOBAL: i32 = 1 << 28;

    static mut MAGNIFY_BLOCK: GlobalBlock = GlobalBlock {
        isa: std::ptr::null(),
        flags: BLOCK_IS_GLOBAL,
        reserved: 0,
        invoke: handle_magnify_event,
        descriptor: &BLOCK_DESCRIPTOR,
    };

    unsafe {
        MAGNIFY_BLOCK.isa = std::ptr::addr_of!(_NSConcreteGlobalBlock);
        let ns_event_cls = objc_getClass(c"NSEvent".as_ptr());
        if ns_event_cls.is_null() {
            return;
        }
        let sel = sel_registerName(c"addLocalMonitorForEventsMatchingMask:handler:".as_ptr());
        let msg_send: unsafe extern "C" fn(
            *mut c_void,
            *mut c_void,
            u64,
            *const GlobalBlock,
        ) -> *mut c_void = std::mem::transmute(objc_msgSend as *const ());
        let _monitor = msg_send(
            ns_event_cls,
            sel,
            NS_EVENT_MASK_MAGNIFY,
            std::ptr::addr_of!(MAGNIFY_BLOCK),
        );
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn install_magnify_monitor() {}
