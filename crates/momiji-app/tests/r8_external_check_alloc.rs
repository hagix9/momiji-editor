// SPDX-License-Identifier: Apache-2.0
//! R8-A: the window-activation external check (`ExternalCheck::run`) must not
//! materialize a second document-sized buffer. It runs on every activation, so
//! a whole-file read put a 64 MiB document over its RSS contract. The check
//! still detects a same-size content change and a replacement.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use momiji_app::{App, AppError, Mode, OpenDocument};
use momiji_storage::{Conflict, Encoding, FileError};

struct PeakAllocator;

static TRACKING: AtomicBool = AtomicBool::new(false);
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static GLOBAL: PeakAllocator = PeakAllocator;

fn grow(size: usize) {
    if TRACKING.load(Ordering::Acquire) {
        let now = LIVE.fetch_add(size, Ordering::AcqRel) + size;
        PEAK.fetch_max(now, Ordering::AcqRel);
    }
}

fn shrink(size: usize) {
    if TRACKING.load(Ordering::Acquire) {
        // Frees of blocks allocated before tracking started must not underflow.
        let _ = LIVE.try_update(Ordering::AcqRel, Ordering::Acquire, |v| {
            Some(v.saturating_sub(size))
        });
    }
}

unsafe impl GlobalAlloc for PeakAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            grow(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        shrink(layout.size());
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let out = unsafe { System.realloc(ptr, layout, new_size) };
        if !out.is_null() {
            shrink(layout.size());
            grow(new_size);
        }
        out
    }
}

const DOC_BYTES: usize = 16 * 1024 * 1024;

fn peak_of(run: impl FnOnce()) -> usize {
    LIVE.store(0, Ordering::Release);
    PEAK.store(0, Ordering::Release);
    TRACKING.store(true, Ordering::Release);
    run();
    TRACKING.store(false, Ordering::Release);
    PEAK.load(Ordering::Acquire)
}

#[test]
fn r8a_activation_external_check_is_bounded_and_still_detects_changes() {
    let root = std::env::var_os("TMPDIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = root.join(format!("momiji-r8a-extcheck-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join("doc.txt");
    let line = "R8-A external check 試験 abcdefghijklmnopqrstuvwxyz 0123456789\n";
    let mut text = String::with_capacity(DOC_BYTES);
    while text.len() + line.len() <= DOC_BYTES {
        text.push_str(line);
    }
    std::fs::write(&path, text.as_bytes()).expect("write");

    let mut app = App::new();
    let opened = OpenDocument::load(&path, Some(Encoding::Utf8)).expect("open");
    let doc = app.attach_opened(opened).expect("attach");
    let view = app.add_view(doc, Mode::Text).expect("view");

    // Unchanged file: passes, with a peak far below the document size.
    let job = app.external_check(view).expect("check").expect("job");
    let mut result = None;
    let peak = peak_of(|| result = Some(job.run()));
    result.expect("ran").expect("unchanged file verifies");
    assert!(
        peak < 1024 * 1024,
        "external check allocated {peak} bytes for a {DOC_BYTES}-byte document"
    );

    // Same size, one byte different: still an external change.
    let mut changed = text.clone().into_bytes();
    changed[0] = b'X';
    std::fs::write(&path, &changed).expect("rewrite");
    let job = app.external_check(view).expect("check").expect("job");
    assert!(matches!(
        job.run(),
        Err(AppError::Storage(FileError::Conflict(
            Conflict::FileChanged
        )))
    ));

    // Same content, replaced object: still an external change (strict stamp).
    std::fs::write(&path, text.as_bytes()).expect("restore");
    let replacement = dir.join("replacement.txt");
    std::fs::write(&replacement, text.as_bytes()).expect("replacement");
    std::fs::rename(&replacement, &path).expect("replace");
    let job = app.external_check(view).expect("check").expect("job");
    assert!(matches!(
        job.run(),
        Err(AppError::Storage(FileError::Conflict(
            Conflict::FileChanged
        )))
    ));

    std::fs::remove_dir_all(&dir).expect("cleanup");
}
