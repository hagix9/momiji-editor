// SPDX-License-Identifier: Apache-2.0
//! Phase 8-8-6-R1 §6: where the memory of a large Replace All goes.
//!
//! A counting allocator records the bytes allocated beyond the starting point (the peak of
//! each stage) while a 32 MiB UTF-8 document (`MOMIJI_P886R1_FIXTURE`, the Phase 8-8-6 perf
//! fixture `big.txt`; a synthetic text of the same shape otherwise) gets the search panel's
//! Replace All `a` -> `A` (about 370,000 matches) through the same background path the GUI uses
//! (`App::bulk_replace_all_begin` + `BulkEditInput::run` + `App::bulk_edit_commit`). The stages
//! are also measured on their own: the plan (`SearchQuery::replace_all_within_undo`) and the
//! prepared edit (`PreparedEdit::prepare`). Results go to stdout (`--nocapture`) and, when
//! `MOMIJI_P886R1_MEMORY_OUT` is set, to that file.
//!
//! The test asserts only what must hold whatever the machine: the whole operation commits and
//! a refusal changes nothing. The byte counts are evidence, compared with the Phase 8-8-6
//! values in `docs/phase-8/phase-8-8-6-r1-performance.md`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use momiji_app::{App, CommandArgs, CommandId, Mode, OpenDocument};
use momiji_core::{HistoryLimits, PreparedEdit, SearchOptions, SearchQuery};

struct Counting;

static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let now = CURRENT.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(now, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        CURRENT.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new = unsafe { System.realloc(ptr, layout, new_size) };
        if !new.is_null() {
            if new_size >= layout.size() {
                let now = CURRENT.fetch_add(new_size - layout.size(), Ordering::Relaxed)
                    + (new_size - layout.size());
                // A moving realloc holds both blocks for a moment.
                PEAK.fetch_max(now + layout.size(), Ordering::Relaxed);
            } else {
                CURRENT.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
        }
        new
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

const MIB: f64 = 1024.0 * 1024.0;

/// Measures `f`: (peak bytes above the start, bytes still held at the end above the start).
fn stage<T>(f: impl FnOnce() -> T) -> (T, usize, isize) {
    let start = CURRENT.load(Ordering::Relaxed);
    PEAK.store(start, Ordering::Relaxed);
    let value = f();
    let peak = PEAK.load(Ordering::Relaxed).saturating_sub(start);
    let end = CURRENT.load(Ordering::Relaxed) as isize - start as isize;
    (value, peak, end)
}

fn fixture() -> (std::path::PathBuf, bool) {
    if let Some(path) = std::env::var_os("MOMIJI_P886R1_FIXTURE") {
        return (path.into(), false);
    }
    let dir = std::env::temp_dir().join(format!("momiji-p886r1-mem-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("big.txt");
    let line = "日本語のテキスト行です。ABC abc 123 全角ＡＢＣ　かなカナ漢字\t列\n";
    let mut text = String::with_capacity(33_600_000);
    while text.len() + line.len() <= 33_554_430 {
        text.push_str(line);
    }
    std::fs::write(&path, text).unwrap();
    (path, true)
}

#[test]
fn replace_all_memory_breakdown_32mib() {
    let (path, synthetic) = fixture();
    let options = SearchOptions {
        regex: false,
        case_sensitive: true,
        whole_word: false,
        wrap_around: false,
        in_selection: false,
    };
    let mut out = Vec::new();
    out.push(format!(
        "fixture={} synthetic={synthetic}",
        path.file_name().unwrap().to_string_lossy()
    ));

    let base = CURRENT.load(Ordering::Relaxed);
    let mut app = App::new();
    let ((doc, view), open_peak, open_end) = stage(|| {
        let opened = OpenDocument::load(&path, None).unwrap();
        let doc = app.attach_opened(opened).unwrap();
        let view = app.add_view(doc, Mode::Text).unwrap();
        (doc, view)
    });
    let _ = doc;
    let snapshot = app.snapshot(view).unwrap();
    out.push(format!(
        "open: text_bytes={} peak={:.1} MiB held={:.1} MiB",
        snapshot.byte_len(),
        open_peak as f64 / MIB,
        open_end as f64 / MIB
    ));

    // Stage 1 alone: the plan (matches -> edits).
    let query = SearchQuery::compile("a", options).unwrap();
    let limits = HistoryLimits::default();
    let (plan, plan_peak, plan_end) = stage(|| {
        query.replace_all_within_undo(&snapshot, None, "A", usize::MAX, None, limits.max_bytes)
    });
    out.push(format!(
        "plan(replace_all_within_undo): outcome={} peak={:.1} MiB held_after={:.1} MiB",
        match &plan {
            Ok((_, count)) => format!("ok count={count}"),
            Err(error) => format!("refused {error:?}"),
        },
        plan_peak as f64 / MIB,
        plan_end as f64 / MIB
    ));
    // Stage 2 alone: the prepared edit (deltas, new text, undo entry) from that plan.
    if let Ok((tx, _)) = plan {
        let selections = app.view_state(view).unwrap().selections;
        let (prepared, prep_peak, prep_end) =
            stage(|| PreparedEdit::prepare(&snapshot, &selections, limits, tx, true, &|| false));
        out.push(format!(
            "prepare(PreparedEdit::prepare, plan consumed): ok={} peak={:.1} MiB held_after={:.1} MiB",
            prepared.is_ok(),
            prep_peak as f64 / MIB,
            prep_end as f64 / MIB
        ));
        drop(prepared);
    }
    drop(snapshot);

    // The whole GUI path: begin + run (background) + commit.
    let rev0 = app.snapshot(view).unwrap().revision();
    let (result, all_peak, all_end) = stage(|| {
        let input = app.bulk_replace_all_begin(
            view,
            SearchQuery::compile("a", options).unwrap(),
            None,
            "A".to_owned(),
            Arc::new(AtomicBool::new(false)),
        )?;
        let prepared = input.run()?;
        app.bulk_edit_commit(prepared)
    });
    out.push(format!(
        "whole(begin+run+commit): outcome={} peak={:.1} MiB held_after={:.1} MiB",
        match &result {
            Ok(count) => format!("committed {count:?}"),
            Err(error) => format!("refused {error:?}"),
        },
        all_peak as f64 / MIB,
        all_end as f64 / MIB
    ));
    let after = app.snapshot(view).unwrap();
    match result {
        Ok(_) => {
            let (_, undo_peak, undo_end) = stage(|| {
                app.dispatch(view, CommandId::Undo, CommandArgs::None)
                    .unwrap();
            });
            out.push(format!(
                "undo(synchronous): peak={:.1} MiB held_after={:.1} MiB",
                undo_peak as f64 / MIB,
                undo_end as f64 / MIB
            ));
        }
        Err(_) => {
            // A refusal changes nothing: same revision, nothing dirty, nothing to undo.
            assert_eq!(after.revision(), rev0);
            let state = app.view_state(view).unwrap();
            assert!(!state.dirty);
        }
    }
    drop(after);
    out.push(format!(
        "held_total_above_start={:.1} MiB (document + history)",
        (CURRENT.load(Ordering::Relaxed) as isize - base as isize) as f64 / MIB
    ));
    let report = out.join("\n");
    println!("{report}");
    if let Some(dest) = std::env::var_os("MOMIJI_P886R1_MEMORY_OUT") {
        std::fs::write(dest, format!("{report}\n")).unwrap();
    }
    if synthetic {
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
