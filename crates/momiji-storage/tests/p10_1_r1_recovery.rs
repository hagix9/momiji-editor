// SPDX-License-Identifier: Apache-2.0
//! Phase 10-1-R1: no text is removed because of a generation, a revision or a number of
//! records, unless it is proved to be in a newer record or in the file. Every order of events is
//! fixed here; nothing depends on timing. Only synthetic texts.

use momiji_storage::{
    AutosaveMeta, DraftSource, Encoding, LineEnding, RecoveryStage, RecoveryStore, sha256_hex,
};
use std::fs;
use std::path::{Path, PathBuf};

const DOC: &str = "d_1_2_3";

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let base = std::env::temp_dir();
        let dir = fs::canonicalize(&base)
            .unwrap_or(base)
            .join(format!("momiji-p101r1-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("test dir");
        Self(dir)
    }
    /// One start of the program.
    fn start(&self) -> RecoveryStore {
        let store = RecoveryStore::open(self.0.join("private")).expect("store");
        store.settle_saved_records();
        store
    }
    fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, bytes).expect("file");
        path
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn draft(store: &RecoveryStore, revision: u64, path: Option<&Path>, text: &str) -> u64 {
    let ticket = store.issue_draft(DOC, revision).expect("ticket");
    let source = DraftSource {
        path,
        sha256: Some("base"),
        encoding: Encoding::Utf8,
        has_bom: false,
        line_ending: LineEnding::Lf,
    };
    store
        .write_draft(&ticket, &source, &|w| w.write_all(text.as_bytes()))
        .expect("draft")
        .expect("wanted")
        .generation
}

fn journal(store: &RecoveryStore, revision: u64, path: &Path, text: &str) -> u64 {
    let generation = store.reserve_generation(DOC).expect("generation");
    let sha = sha256_hex(text.as_bytes());
    store
        .begin_normal_save_commit_streaming(
            DOC,
            generation,
            path,
            "base",
            &sha,
            Encoding::Utf8,
            false,
            LineEnding::Lf,
            revision,
            &mut |w| w.write_all(text.as_bytes()),
        )
        .expect("journal");
    store.note_save_begun(DOC, generation, revision, path);
    generation
}

fn save(store: &RecoveryStore, revision: u64, path: &Path, text: &str) {
    let j = journal(store, revision, path, text);
    fs::write(path, text).expect("save");
    store.note_saved(DOC, j, revision);
    store.sweep_obsolete().expect("sweep");
}

/// The texts of the readable candidates with their records, oldest number first.
fn candidates(store: &RecoveryStore) -> Vec<(AutosaveMeta, String)> {
    let mut found: Vec<_> = store
        .scan_recovery_candidates()
        .expect("scan")
        .into_iter()
        .filter_map(|c| {
            let text = String::from_utf8(c.recovered_content?).expect("text");
            Some((c.meta?, text))
        })
        .collect();
    found.sort_by_key(|(m, _)| m.generation);
    found
}

fn offered(store: &RecoveryStore) -> Vec<String> {
    candidates(store).into_iter().map(|(_, t)| t).collect()
}

/// The user restores the candidate with this text, and its records are noted as the application
/// does it. (Of several candidates of one document the application restores the one with the
/// highest generation; these tests also choose others.)
fn restore(store: &RecoveryStore, text: &str) {
    let all = candidates(store);
    let (chosen, _) = all.iter().find(|(_, t)| t == text).expect("candidate");
    let covered: Vec<_> = all
        .iter()
        .map(|(m, _)| m.clone())
        .filter(|m| m.is_covered_by_the_restored(chosen))
        .collect();
    store.note_restored(DOC, &covered);
}

/// Takes the lines out that an earlier version did not write.
fn as_an_earlier_version(store: &RecoveryStore, generation: u64) {
    let meta = record(store, generation, "meta");
    let text = fs::read_to_string(&meta).expect("meta");
    let old: String = text
        .lines()
        .filter(|l| !l.starts_with("start_id=") && !l.starts_with("covers="))
        .map(|l| format!("{l}\n"))
        .collect();
    assert_ne!(old, text);
    fs::write(&meta, old).expect("meta");
}

fn old_record(store: &RecoveryStore, generation: u64, revision: u64, path: &Path, text: &str) {
    store
        .write_autosave_detailed(
            DOC,
            generation,
            Some(path),
            Some("base"),
            Encoding::Utf8,
            false,
            LineEnding::Lf,
            revision,
            text.as_bytes(),
        )
        .expect("record");
    as_an_earlier_version(store, generation);
}

fn record(store: &RecoveryStore, generation: u64, ext: &str) -> PathBuf {
    store
        .autosave_dir()
        .join(format!("{DOC}.gen{generation:06}.{ext}"))
}

// ---- P101-IA-02: what is proved to be in the restored text

#[test]
fn old_records_in_a_wrong_order_survive_a_second_crash_and_the_save() {
    // The remaining path of Phase 10-1: the newest text of an earlier version has the lowest
    // number. The user restores another one, edits, crashes, restores the edit and saves.
    let dir = Dir::new("inverted");
    let path = dir.file("a", b"a");
    let store = dir.start();
    old_record(&store, 1, 7, &path, "never shown");
    old_record(&store, 2, 6, &path, "restored first");
    drop(store);

    let store = dir.start();
    restore(&store, "restored first");
    // As many edits as the first text had, so that no number can tell the two apart.
    draft(&store, 9, Some(&path), "edited");
    drop(store);

    let store = dir.start();
    restore(&store, "edited");
    save(&store, 1, &path, "edited again");
    drop(store);
    assert_eq!(offered(&dir.start()), ["never shown"]);
}

#[test]
fn records_of_different_starts_are_told_apart() {
    let dir = Dir::new("starts");
    let path = dir.file("a", b"a");
    let store = dir.start();
    draft(&store, 5, Some(&path), "first start, older");
    draft(&store, 9, Some(&path), "first start, newer");
    drop(store);
    // The user takes the older of the two; the newer one is never shown.
    let store = dir.start();
    restore(&store, "first start, older");
    draft(&store, 1, Some(&path), "second start");
    drop(store);
    // A third start: the draft names what it came from, and only that goes with the save.
    let store = dir.start();
    let all = candidates(&store);
    assert_eq!(all[2].0.covers.len(), 1);
    assert_eq!(all[2].0.covers[0].0, all[0].0.generation);
    restore(&store, "second start");
    save(&store, 3, &path, "saved");
    assert_eq!(offered(&store), ["first start, newer"]);
}

#[test]
fn restore_edit_and_kill_again_and_again_leaves_nothing_after_the_save() {
    // The empty read-only tab of Phase 10-1 must not come back.
    for killed_before_the_removal in [false, true] {
        let dir = Dir::new(&format!("chain-{killed_before_the_removal}"));
        let path = dir.file("a", b"a");
        let mut newest = "start 0".to_owned();
        let store = dir.start();
        draft(&store, 40, Some(&path), &newest);
        drop(store);
        for n in 1..5 {
            let store = dir.start();
            restore(&store, &newest);
            for edit in 1..5 {
                newest = format!("start {n}, edit {edit}");
                draft(&store, edit, Some(&path), &newest);
            }
            assert!(offered(&store).len() <= 3, "{:?}", offered(&store));
            drop(store);
        }
        let store = dir.start();
        restore(&store, &newest);
        if killed_before_the_removal {
            journal(&store, 1, &path, "saved");
            fs::write(&path, "saved").expect("save");
        } else {
            save(&store, 1, &path, "saved");
        }
        drop(store);
        assert_eq!(offered(&dir.start()), Vec::<String>::new());
    }
}

#[test]
fn an_unsettled_save_to_another_place_is_not_covered() {
    let dir = Dir::new("other-place");
    let (a, b) = (dir.file("a", b"a"), dir.file("b", b"b"));
    let store = dir.start();
    journal(&store, 1, &b, "for b");
    draft(&store, 2, Some(&a), "for a");
    drop(store);
    let store = dir.start();
    restore(&store, "for a");
    save(&store, 1, &a, "saved to a");
    drop(store);
    assert_eq!(offered(&dir.start()), ["for b"]);
}

#[test]
fn the_same_text_is_covered_whoever_wrote_it() {
    let dir = Dir::new("same-text");
    let (a, b) = (dir.file("a", b"a"), dir.file("b", b"b"));
    let store = dir.start();
    old_record(&store, 1, 7, &a, "same");
    old_record(&store, 2, 3, &b, "same");
    old_record(&store, 3, 6, &a, "same");
    let all = candidates(&store);
    assert!(all[0].0.is_covered_by_the_restored(&all[2].0));
    assert!(!all[1].0.is_covered_by_the_restored(&all[2].0), "of b");
}

#[test]
fn a_record_that_names_nothing_readable_proves_nothing() {
    let dir = Dir::new("covers");
    let path = dir.file("a", b"a");
    let store = dir.start();
    draft(&store, 1, Some(&path), "older");
    drop(store);
    let store = dir.start();
    restore(&store, "older");
    let g = draft(&store, 1, Some(&path), "newer");
    let meta = fs::read_to_string(record(&store, g, "meta")).expect("meta");
    let line = meta
        .lines()
        .find(|l| l.starts_with("covers="))
        .expect("line");
    for damaged in ["covers=", "covers=x:y", "covers=1", "covers=1:other", ",,"] {
        fs::write(
            record(&store, g, "meta"),
            meta.replace(line, &format!("covers={damaged}")),
        )
        .expect("meta");
        let all = candidates(&store);
        assert_eq!(all.len(), 2, "the record itself stays usable");
        assert!(!all[0].0.is_covered_by_the_restored(&all[1].0));
    }
}

// ---- P101-IA-03: the limit of the number of records

#[test]
fn the_limit_takes_only_what_a_newer_draft_contains() {
    let dir = Dir::new("limit");
    let path = dir.file("a", b"a");
    let store = dir.start();
    for n in 1..=20 {
        draft(&store, n, Some(&path), &format!("edit {n}"));
        assert!(offered(&store).len() <= 3);
    }
    assert_eq!(offered(&store), ["edit 18", "edit 19", "edit 20"]);
    assert!(store.draft_is_current(DOC, 20) && !store.draft_is_current(DOC, 1));
}

#[test]
fn the_limit_never_takes_an_unsettled_save_or_a_text_that_was_not_restored() {
    let dir = Dir::new("limit-keeps");
    let (a, b) = (dir.file("a", b"a"), dir.file("b", b"b"));
    let store = dir.start();
    draft(&store, 5, Some(&a), "taken");
    draft(&store, 9, Some(&a), "not restored");
    drop(store);
    let store = dir.start();
    old_record(&store, 3, 2, &a, "earlier version");
    restore(&store, "taken");
    journal(&store, 1, &a, "unsettled a");
    journal(&store, 1, &b, "unsettled b");
    fs::write(record(&store, 90, "meta"), "?").expect("damaged");
    fs::write(record(&store, 91, "bin"), "text only").expect("text only");
    for n in 2..=20 {
        draft(&store, n, Some(&a), &format!("edit {n}"));
        // At most the newest draft and the one before it are added to what must stay.
        assert!(offered(&store).len() <= 4 + 2, "{:?}", offered(&store));
    }
    assert_eq!(
        offered(&store),
        [
            "not restored",
            "earlier version",
            "unsettled a",
            "unsettled b",
            "edit 19",
            "edit 20"
        ]
    );
    assert!(record(&store, 90, "meta").exists() && record(&store, 91, "bin").exists());
    // The save settles what is of it; the rest is offered at the next start.
    save(&store, 21, &a, "saved");
    drop(store);
    let store = dir.start();
    assert_eq!(
        offered(&store),
        ["not restored", "earlier version", "unsettled b"]
    );
    assert!(record(&store, 90, "meta").exists() && record(&store, 91, "bin").exists());
}

#[test]
fn journals_that_say_nothing_new_do_not_pile_up() {
    let dir = Dir::new("journals");
    let path = dir.file("a", b"a");
    let store = dir.start();
    for n in 1..=10 {
        // A save that failed, one whose end is not known, and the same one again.
        let failed = journal(&store, n, &path, &format!("failed {n}"));
        store.note_save_failed(DOC, failed);
        journal(&store, 1, &path, "unsettled");
        draft(&store, n, Some(&path), &format!("edit {n}"));
        let left = candidates(&store);
        assert!(left.len() <= 4, "{n}: {}", left.len());
        assert!(
            left.iter()
                .any(|(m, t)| m.stage == RecoveryStage::PendingCommit && t == "unsettled")
        );
    }
}

#[cfg(unix)]
#[test]
fn a_removal_that_fails_leaves_the_ledger_and_the_disk_in_agreement() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = Dir::new("limit-error");
    let path = dir.file("a", b"a");
    let store = dir.start();
    for n in 1..=3 {
        draft(&store, n, Some(&path), &format!("edit {n}"));
    }
    // The oldest record cannot be removed: its place is a file the system protects.
    let flag = |flag: &str| {
        let status = std::process::Command::new("/usr/bin/chflags")
            .arg(flag)
            .arg(record(&store, 1, "bin"))
            .status();
        assert!(status.expect("chflags").success());
    };
    if cfg!(target_os = "macos") {
        flag("uchg");
        draft(&store, 4, Some(&path), "edit 4");
        assert!(
            store.has_obsolete(),
            "it is known that something is left to do"
        );
        assert!(record(&store, 1, "bin").exists());
        assert!(!store.draft_is_current(DOC, 1), "and it is not relied on");
        assert_eq!(offered(&store).last().map(String::as_str), Some("edit 4"));
        flag("nouchg");
    }
    store.sweep_obsolete().expect("second try");
    assert!(!store.has_obsolete());
    if cfg!(target_os = "macos") {
        assert!(!record(&store, 1, "bin").exists());
    }
    let mode = fs::metadata(store.autosave_dir())
        .expect("dir")
        .permissions();
    assert_eq!(mode.mode() & 0o077, 0, "still private");
}

#[cfg(windows)]
#[test]
fn a_removal_that_fails_leaves_the_ledger_and_the_disk_in_agreement() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = Dir::new("limit-error");
    let path = dir.file("a", b"a");
    let store = dir.start();
    for n in 1..=3 {
        draft(&store, n, Some(&path), &format!("edit {n}"));
    }
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(record(&store, 1, "bin"))
        .expect("held");
    draft(&store, 4, Some(&path), "edit 4");
    assert!(store.has_obsolete());
    assert!(record(&store, 1, "bin").exists());
    assert!(!store.draft_is_current(DOC, 1));
    assert_eq!(offered(&store).last().map(String::as_str), Some("edit 4"));
    drop(held);
    store.sweep_obsolete().expect("second try");
    assert!(!store.has_obsolete());
    assert!(!record(&store, 1, "bin").exists());
}

/// The same for a record of an earlier start, which the ledger did not know.
#[cfg(any(target_os = "macos", windows))]
#[test]
fn a_removal_that_fails_is_tried_again_for_a_record_of_an_earlier_start() {
    let dir = Dir::new("limit-error-old");
    let path = dir.file("a", b"a");
    let store = dir.start();
    for n in 1..=3 {
        draft(&store, n, Some(&path), &format!("edit {n}"));
    }
    drop(store);
    let store = dir.start();
    let bin = record(&store, 1, "bin");
    #[cfg(windows)]
    let held = {
        use std::os::windows::fs::OpenOptionsExt;
        let mut open = fs::OpenOptions::new();
        open.read(true).share_mode(1).open(&bin).expect("held")
    };
    #[cfg(target_os = "macos")]
    let flag = |flag: &str| {
        let mut command = std::process::Command::new("/usr/bin/chflags");
        let status = command.arg(flag).arg(&bin).status();
        assert!(status.expect("chflags").success());
    };
    #[cfg(target_os = "macos")]
    flag("uchg");
    draft(&store, 1, Some(&path), "edit 1");
    draft(&store, 2, Some(&path), "edit 1");
    assert!(bin.exists());
    assert!(store.has_obsolete(), "it is known that it is left to do");
    #[cfg(windows)]
    drop(held);
    #[cfg(target_os = "macos")]
    flag("nouchg");
    store.sweep_obsolete().expect("second try");
    assert!(!store.has_obsolete() && !bin.exists());
    let left = offered(&store);
    assert!(left.contains(&"edit 2".into()) && left.contains(&"edit 3".into()));
}

#[test]
fn a_draft_and_a_save_of_the_same_moment_lose_nothing() {
    let dir = Dir::new("race");
    let path = dir.file("a", b"a");
    let store = dir.start();
    for round in 0..20u64 {
        let (r, text) = (round * 2 + 1, format!("text {round}"));
        let ticket = store.issue_draft(DOC, r).expect("ticket");
        let later = store.issue_draft(DOC, r + 1).expect("ticket");
        let source = || DraftSource {
            path: Some(&path),
            sha256: Some("base"),
            encoding: Encoding::Utf8,
            has_bom: false,
            line_ending: LineEnding::Lf,
        };
        std::thread::scope(|s| {
            s.spawn(|| store.write_draft(&ticket, &source(), &|w| w.write_all(text.as_bytes())));
            s.spawn(|| store.write_draft(&later, &source(), &|w| w.write_all(b"later edit")));
            save(&store, r, &path, &text);
        });
        store.sweep_obsolete().expect("sweep");
        assert_eq!(
            offered(&store).last().map(String::as_str),
            Some("later edit")
        );
        assert!(
            !offered(&store).contains(&text),
            "saved text is not offered"
        );
    }
}

#[test]
fn a_kill_at_every_step_of_the_start_loses_nothing() {
    // The start removes proved records, the oldest first; any part of that may be missing.
    for removed in 0..=2 {
        let dir = Dir::new(&format!("start-{removed}"));
        let (a, b) = (dir.file("a", b"a"), dir.file("b", b"b"));
        let store = dir.start();
        draft(&store, 2, Some(&a), "two");
        journal(&store, 2, &a, "two");
        fs::write(&a, "two").expect("save");
        draft(&store, 3, Some(&b), "unsaved");
        for generation in 1..=removed {
            // Killed between the two files of the last one.
            fs::remove_file(record(&store, generation, "meta")).expect("meta");
            if generation < removed {
                fs::remove_file(record(&store, generation, "bin")).expect("bin");
            }
        }
        drop(store);
        assert_eq!(offered(&dir.start()), ["unsaved"], "after {removed}");
    }
}
