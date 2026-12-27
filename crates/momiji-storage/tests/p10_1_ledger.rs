// SPDX-License-Identifier: Apache-2.0
//! Phase 10-1: a saved text does not come back as a recovery candidate, and a text that may
//! still be needed stays. Every order of events is fixed here; nothing depends on timing.

use momiji_storage::{
    AutosaveMeta, DraftSource, DraftTicket, Encoding, LineEnding, RecoveryCandidateStatus,
    RecoveryStage, RecoveryStore, encode, sha256_hex,
};
use std::cell::Cell;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

const DOC: &str = "d_1_2_3";

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let base = std::env::temp_dir();
        let dir = fs::canonicalize(&base)
            .unwrap_or(base)
            .join(format!("momiji-p101-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("test dir");
        Self(dir)
    }
    fn store(&self) -> RecoveryStore {
        RecoveryStore::open(self.0.join("private")).expect("store")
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

/// While it lives, the file cannot be removed.
struct Unremovable {
    #[cfg(unix)]
    path: PathBuf,
    #[cfg(windows)]
    _open: fs::File,
}

#[cfg(unix)]
impl Unremovable {
    fn new(path: &Path) -> Self {
        Self::flag("uchg", path);
        Self { path: path.into() }
    }
    fn flag(flag: &str, path: &Path) {
        let status = std::process::Command::new("/usr/bin/chflags")
            .arg(flag)
            .arg(path)
            .status();
        assert!(status.expect("chflags").success());
    }
}

#[cfg(unix)]
impl Drop for Unremovable {
    fn drop(&mut self) {
        Self::flag("nouchg", &self.path);
    }
}

#[cfg(windows)]
impl Unremovable {
    fn new(path: &Path) -> Self {
        use std::os::windows::fs::OpenOptionsExt;
        // Others may read, not delete.
        let open = fs::OpenOptions::new().read(true).share_mode(1).open(path);
        Self {
            _open: open.expect("open"),
        }
    }
}

fn source<'a>(path: Option<&'a Path>, sha: Option<&'a str>) -> DraftSource<'a> {
    DraftSource {
        path,
        sha256: sha,
        encoding: Encoding::Utf8,
        has_bom: false,
        line_ending: LineEnding::Lf,
    }
}

fn write(
    store: &RecoveryStore,
    ticket: &DraftTicket,
    path: Option<&Path>,
    text: &str,
) -> Option<u64> {
    store
        .write_draft(ticket, &source(path, Some("base")), &|w| {
            w.write_all(text.as_bytes())
        })
        .expect("draft")
        .map(|m| m.generation)
}

fn draft(store: &RecoveryStore, revision: u64, path: Option<&Path>, text: &str) -> u64 {
    write(
        store,
        &store.issue_draft(DOC, revision).expect("ticket"),
        path,
        text,
    )
    .expect("wanted")
}

/// Writes the journal of a save of `text` to `path`; the file itself is not changed.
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

/// The texts the next start would offer, oldest first.
fn offered(store: &RecoveryStore) -> Vec<String> {
    let mut found: Vec<(u64, String)> = store
        .scan_recovery_candidates()
        .expect("scan")
        .into_iter()
        .map(|c| {
            (
                c.meta.map_or(0, |m| m.generation),
                c.recovered_content.map_or("damaged".to_owned(), |b| {
                    String::from_utf8_lossy(&b).into_owned()
                }),
            )
        })
        .collect();
    found.sort();
    found.into_iter().map(|(_, t)| t).collect()
}

fn metas(store: &RecoveryStore, generations: &[u64]) -> Vec<AutosaveMeta> {
    let found = store.scan_recovery_candidates().expect("scan");
    let mut metas: Vec<_> = found.into_iter().filter_map(|c| c.meta).collect();
    metas.retain(|m| generations.contains(&m.generation));
    assert_eq!(metas.len(), generations.len());
    metas
}

fn files(store: &RecoveryStore) -> usize {
    fs::read_dir(store.autosave_dir()).expect("dir").count()
}

// ---- while the program runs

#[test]
fn a_draft_still_waiting_is_never_written_after_the_save() {
    let dir = Dir::new("waiting");
    let (store, path) = (dir.store(), dir.file("a", b"a"));
    let ticket = store.issue_draft(DOC, 5).expect("ticket");
    let j = journal(&store, 5, &path, "five");
    store.note_saved(DOC, j, 5);
    assert_eq!(write(&store, &ticket, Some(&path), "five"), None);
    store.sweep_obsolete().expect("sweep");
    assert_eq!(files(&store), 0);
    assert!(!store.has_obsolete());
}

#[test]
fn a_draft_overtaken_by_the_save_leaves_nothing() {
    // The save ends after the first piece, and after the last piece, of the draft.
    for save_after in [1, 3] {
        let dir = Dir::new(&format!("overtaken{save_after}"));
        let (store, path) = (dir.store(), dir.file("a", b"a"));
        let ticket = store.issue_draft(DOC, 5).expect("ticket");
        let pieces = Cell::new(0);
        let done = store
            .write_draft(&ticket, &source(Some(&path), Some("base")), &|w| {
                for piece in ["fi", "v", "e"] {
                    w.write_all(piece.as_bytes())?;
                    pieces.set(pieces.get() + 1);
                    if pieces.get() == save_after {
                        let j = journal(&store, 5, &path, "five");
                        assert!(j > 1, "the draft being written has generation 1");
                        store.note_saved(DOC, j, 5);
                        assert!(!store.wait_for_obsolete_writers(Duration::ZERO));
                    }
                }
                Ok(())
            })
            .expect("not an error");
        assert_eq!(done, None);
        assert!(store.wait_for_obsolete_writers(Duration::ZERO));
        store.sweep_obsolete().expect("sweep");
        assert_eq!(files(&store), 0, "save after piece {save_after}");
    }
}

#[test]
fn an_edit_made_during_the_save_keeps_its_draft() {
    let dir = Dir::new("later-edit");
    let (store, path) = (dir.store(), dir.file("a", b"a"));
    draft(&store, 5, Some(&path), "five");
    let j = journal(&store, 5, &path, "five");
    let g = draft(&store, 6, Some(&path), "six");
    let waiting = store.issue_draft(DOC, 7).expect("ticket");
    store.note_saved(DOC, j, 5);
    store.sweep_obsolete().expect("sweep");
    assert_eq!(offered(&store), ["six"]);
    assert!(store.draft_is_current(DOC, g));
    assert!(write(&store, &waiting, Some(&path), "seven").is_some());
    assert_eq!(offered(&store), ["six", "seven"]);
}

#[test]
fn the_same_revision_can_be_drafted_again_after_its_save() {
    // The file of a saved document is deleted outside: the document is unsaved again.
    let dir = Dir::new("again");
    let (store, path) = (dir.store(), dir.file("a", b"a"));
    let first = draft(&store, 5, Some(&path), "five");
    let j = journal(&store, 5, &path, "five");
    store.note_saved(DOC, j, 5);
    assert!(
        !store.draft_is_current(DOC, first),
        "a late completion must not count it"
    );
    let again = draft(&store, 5, Some(&path), "five");
    store.sweep_obsolete().expect("sweep");
    assert_eq!(offered(&store), ["five"]);
    assert!(store.draft_is_current(DOC, again));
}

#[test]
fn an_uncertain_save_keeps_everything_and_a_failed_one_does_not_block() {
    let dir = Dir::new("outcomes");
    let (store, p, q) = (dir.store(), dir.file("p", b"p"), dir.0.join("q"));
    draft(&store, 5, Some(&p), "five");
    let uncertain = journal(&store, 5, &p, "five");
    store.note_unneeded(DOC, true);
    store.sweep_obsolete().expect("sweep");
    assert_eq!(offered(&store), ["five", "five"], "outcome not known");
    // Saved elsewhere: the first place is still not settled.
    let j = journal(&store, 5, &q, "five");
    fs::write(&q, "five").expect("q");
    store.note_saved(DOC, j, 5);
    store.sweep_obsolete().expect("sweep");
    let left = store.scan_recovery_candidates().expect("scan");
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].meta.as_ref().map(|m| m.generation), Some(uncertain));
    assert_eq!(
        left[0].status,
        RecoveryCandidateStatus::InterruptedNormalSave
    );
    // It turns out that the first one failed: then giving the text up removes it.
    store.note_save_failed(DOC, uncertain);
    store.note_unneeded(DOC, false);
    store.sweep_obsolete().expect("sweep");
    assert_eq!(files(&store), 0);
}

#[test]
fn a_failed_save_keeps_the_text_until_a_later_save_has_it() {
    let dir = Dir::new("failed");
    let (store, p, q) = (dir.store(), dir.file("p", b"p"), dir.0.join("q"));
    let failed = journal(&store, 7, &p, "seven");
    store.note_save_failed(DOC, failed);
    store.sweep_obsolete().expect("sweep");
    assert_eq!(offered(&store), ["seven"]);
    // A save of an older revision does not have the text.
    let older = journal(&store, 6, &q, "six");
    store.note_saved(DOC, older, 6);
    store.sweep_obsolete().expect("sweep");
    assert_eq!(offered(&store), ["seven"]);
    let j = journal(&store, 8, &q, "eight");
    store.note_saved(DOC, j, 8);
    store.sweep_obsolete().expect("sweep");
    assert_eq!(files(&store), 0);
}

#[test]
fn drafts_of_another_place_go_with_the_save_but_not_those_of_another_document() {
    let dir = Dir::new("save-as");
    let (store, p, q) = (dir.store(), dir.file("p", b"p"), dir.0.join("q"));
    draft(&store, 1, None, "one");
    draft(&store, 2, Some(&p), "two");
    let other = store.issue_draft("d_9_9_9", 1).expect("ticket");
    write(&store, &other, Some(&q), "other").expect("other");
    let j = journal(&store, 2, &q, "two");
    store.note_saved(DOC, j, 2);
    store.sweep_obsolete().expect("sweep");
    assert_eq!(offered(&store), ["other"]);
}

#[test]
fn restored_records_go_with_the_save_only_and_damaged_ones_never() {
    let dir = Dir::new("restored");
    let path = dir.file("a", b"a");
    {
        let earlier = dir.store();
        for (revision, text) in [(40, "older"), (50, "newer"), (60, "damaged")] {
            draft(&earlier, revision, Some(&path), text);
        }
        fs::write(
            earlier.autosave_dir().join(format!("{DOC}.gen000003.bin")),
            "x",
        )
        .expect("damage");
    }
    let store = dir.store();
    store.note_restored(DOC, &metas(&store, &[1, 2]));
    draft(&store, 1, Some(&path), "edited");
    store.note_unneeded(DOC, false);
    store.sweep_obsolete().expect("sweep");
    assert_eq!(
        offered(&store),
        ["newer", "damaged"],
        "only the oldest was pruned"
    );
    let j = journal(&store, 2, &path, "edited");
    store.note_saved(DOC, j, 2);
    store.sweep_obsolete().expect("sweep");
    assert_eq!(offered(&store), ["damaged"]);
}

#[test]
fn generations_are_never_given_twice() {
    let dir = Dir::new("generations");
    let (store, path) = (dir.store(), dir.file("a", b"a"));
    let ticket = store.issue_draft(DOC, 1).expect("ticket");
    let inside = Cell::new(0);
    let g = store
        .write_draft(&ticket, &source(Some(&path), Some("base")), &|w| {
            inside.set(journal(&store, 1, &path, "one"));
            w.write_all(b"one")
        })
        .expect("draft")
        .expect("wanted")
        .generation;
    assert_eq!((g, inside.get()), (1, 2));
    assert_eq!(store.reserve_generation(DOC).expect("next"), 3);
    assert_eq!(store.reserve_generation(DOC).expect("next"), 4);
    assert_eq!(dir.store().reserve_generation(DOC).expect("new process"), 3);
}

#[test]
fn the_draft_of_the_quit_is_the_newest() {
    let dir = Dir::new("quit");
    let (store, path) = (dir.store(), dir.file("a", b"a"));
    let older = store.issue_draft(DOC, 1).expect("ticket");
    draft(&store, 2, Some(&path), "two");
    store.note_newer_draft(DOC);
    assert_eq!(write(&store, &older, Some(&path), "one"), None);
    assert_eq!(offered(&store), ["two"]);
}

#[test]
fn a_draft_given_up_does_not_push_out_an_older_one() {
    let dir = Dir::new("prune");
    let path = dir.file("a", b"a");
    let store = dir.store().with_limits(1, 1, 1024);
    draft(&store, 1, Some(&path), "one");
    let ticket = store.issue_draft(DOC, 2).expect("ticket");
    let done = store
        .write_draft(&ticket, &source(Some(&path), None), &|w| {
            store.note_newer_draft(DOC);
            w.write_all(b"two")
        })
        .expect("no error");
    assert!(done.is_none());
    assert_eq!(offered(&store), ["one"]);
}

#[test]
fn a_failing_writer_leaves_no_trace_in_the_ledger() {
    let dir = Dir::new("error");
    let (store, path) = (dir.store(), dir.file("a", b"a"));
    let ticket = store.issue_draft(DOC, 1).expect("ticket");
    let result = store.write_draft(&ticket, &source(Some(&path), None), &|_| {
        Err(std::io::Error::other("disk full"))
    });
    assert!(result.is_err());
    assert!(store.documents_with_drafts().is_empty());
    assert_eq!(files(&store), 0);
}

// ---- the next start

/// `(revision, path, baseline, text)` as drafts of an earlier process, then `settle`.
fn settled(dir: &Dir) -> (usize, Vec<String>) {
    let store = dir.store();
    (store.settle_saved_records(), offered(&store))
}

#[test]
fn a_kill_between_the_save_and_the_removal_leaves_no_candidate() {
    // Also a first save (the drafts had no file) and Save As (they had another one).
    for from in ["same", "none", "other"] {
        let dir = Dir::new(&format!("kill-{from}"));
        let (target, other) = (dir.file("a", b"a"), dir.file("b", b"b"));
        let path = match from {
            "same" => Some(target.as_path()),
            "none" => None,
            _ => Some(other.as_path()),
        };
        let store = dir.store();
        draft(&store, 4, path, "four");
        draft(&store, 5, path, "five");
        journal(&store, 5, &target, "five");
        // A draft of the same text that was still being written.
        draft(&store, 5, path, "five");
        fs::write(&target, "five").expect("save");
        drop(store);
        assert_eq!(settled(&dir), (4 - 1, vec![]), "{from}");
        assert_eq!(files(&dir.store()), 0);
    }
}

#[test]
fn a_newer_text_with_a_lower_number_is_not_lost_with_a_restore() {
    // Written by an earlier version: there the number did not follow the order of the texts.
    let dir = Dir::new("order");
    let path = dir.file("a", b"a");
    let store = dir.store();
    for (generation, revision, text) in [(1, 7, "seven"), (2, 6, "six"), (3, 5, "five")] {
        store
            .write_autosave_detailed(
                DOC,
                generation,
                Some(&path),
                Some("base"),
                Encoding::Utf8,
                false,
                LineEnding::Lf,
                revision,
                text.as_bytes(),
            )
            .expect("draft");
    }
    let old = |g: u64| {
        let meta = store.autosave_dir().join(format!("{DOC}.gen{g:06}.meta"));
        let text = fs::read_to_string(&meta).expect("meta");
        let kept: String = text
            .lines()
            .filter(|l| !l.starts_with("start_id="))
            .map(|l| format!("{l}\n"))
            .collect();
        assert_ne!(kept, text);
        fs::write(&meta, kept).expect("meta");
    };
    for with_start in [true, false] {
        if !with_start {
            (1..=3).for_each(old);
        }
        let found = store.scan_recovery_candidates().expect("scan");
        let meta = |g: u64| {
            found
                .iter()
                .filter_map(|c| c.meta.clone())
                .find(|m| m.generation == g)
                .expect("meta")
        };
        assert!(
            !meta(1).is_covered_by_the_restored(&meta(2)),
            "newer revision"
        );
        assert!(
            !meta(3).is_covered_by_the_restored(&meta(2)),
            "later number"
        );
        assert!(meta(2).is_covered_by_the_restored(&meta(2)));
        assert_eq!(meta(1).start_id.is_some(), with_start);
        let mut earlier = meta(1);
        earlier.start_id = Some("another start".into());
        assert!(
            !earlier.is_covered_by_the_restored(&meta(2)),
            "another start"
        );
    }
    // Saved after the restore and killed: the text never shown is still there at the next start.
    let store = dir.store();
    store.note_restored(DOC, &metas(&store, &[2]));
    journal(&store, 9, &path, "edited");
    fs::write(&path, "edited").expect("save");
    drop(store);
    assert!(settled(&dir).1.contains(&"seven".to_owned()));
}

#[test]
fn the_number_follows_the_order_in_which_the_texts_were_taken() {
    let dir = Dir::new("numbers");
    let (store, path) = (dir.store(), dir.file("a", b"a"));
    let five = store.issue_draft(DOC, 5).expect("ticket");
    let six = journal(&store, 6, &path, "six");
    let seven = draft(&store, 7, Some(&path), "seven");
    let five = write(&store, &five, Some(&path), "five").expect("wanted");
    assert!(five < six && six < seven);
    assert_eq!(offered(&store).last().map(String::as_str), Some("seven"));
}

#[test]
fn a_removal_that_fails_stops_there_and_is_tried_again() {
    let dir = Dir::new("retry");
    let (store, path) = (dir.store(), dir.file("a", b"a"));
    draft(&store, 1, Some(&path), "one");
    draft(&store, 2, Some(&path), "two");
    let j = journal(&store, 2, &path, "two");
    fs::write(&path, "two").expect("save");
    store.note_saved(DOC, j, 2);
    let there = |g: u64| {
        store
            .autosave_dir()
            .join(format!("{DOC}.gen{g:06}.meta"))
            .exists()
    };
    {
        let _held = Unremovable::new(&store.autosave_dir().join(format!("{DOC}.gen000002.meta")));
        assert!(store.sweep_obsolete().is_err());
        assert!(store.has_obsolete());
        assert!(!there(1), "the oldest went first");
        assert!(there(2) && there(3), "the journal still proves the save");
    }
    store.sweep_obsolete().expect("second try");
    assert_eq!(files(&store), 0);
}

#[test]
fn a_kill_at_every_step_of_the_removal_offers_nothing_older() {
    // The oldest go first and the journal last, so any part of the work may be missing.
    for removed in 0..=3 {
        let dir = Dir::new(&format!("steps{removed}"));
        let path = dir.file("a", b"a");
        let store = dir.store();
        for (revision, text) in [(3, "three"), (4, "four")] {
            draft(&store, revision, Some(&path), text);
        }
        journal(&store, 5, &path, "five");
        fs::write(&path, "five").expect("save");
        for generation in 1..=removed {
            store.discard_candidate(DOC, generation).expect("removed");
        }
        drop(store);
        assert_eq!(settled(&dir).1, Vec::<String>::new(), "after {removed}");
    }
}

#[test]
fn an_unfinished_save_and_later_edits_stay() {
    let dir = Dir::new("unfinished");
    let path = dir.file("a", b"a");
    let store = dir.store();
    draft(&store, 4, Some(&path), "four");
    journal(&store, 5, &path, "five");
    drop(store);
    assert_eq!(settled(&dir), (0, vec!["four".into(), "five".into()]));
    // The save was complete, and an edit after it was drafted.
    fs::write(&path, "five").expect("save");
    let store = dir.store();
    draft(&store, 6, Some(&path), "six");
    drop(store);
    let (_, left) = settled(&dir);
    assert_eq!(left, ["six"]);
}

#[test]
fn a_draft_equal_to_its_file_is_settled_in_every_encoding() {
    let text = "編集 あいう\r\nabc\r\n";
    for (n, (encoding, bom)) in [
        (Encoding::Utf8, false),
        (Encoding::Utf8Bom, true),
        (Encoding::Cp932, false),
        (Encoding::ShiftJis, false),
        (Encoding::EucJp, false),
        (Encoding::Iso2022Jp, false),
        (Encoding::Utf16Le, true),
        (Encoding::Utf16Be, true),
    ]
    .into_iter()
    .enumerate()
    {
        let dir = Dir::new(&format!("equal{n}"));
        let bytes = encode(text, encoding, bom, None).expect("encode");
        let path = dir.file("a", &bytes);
        let write_one = |body: &str| {
            let store = dir.store();
            let ticket = store.issue_draft(DOC, 1).expect("ticket");
            let source = DraftSource {
                path: Some(&path),
                sha256: None,
                encoding,
                has_bom: bom,
                line_ending: LineEnding::CrLf,
            };
            store
                .write_draft(&ticket, &source, &|w| w.write_all(body.as_bytes()))
                .expect("draft");
        };
        write_one(text);
        assert_eq!(settled(&dir), (1, vec![]), "{encoding:?}");
        // One line end differs: the draft is another text.
        let other = text.replacen("\r\n", "\n", 1);
        write_one(&other);
        assert_eq!(settled(&dir), (0, vec![other]), "{encoding:?}");
    }
}

#[test]
fn what_cannot_be_proved_stops_the_removal() {
    let dir = Dir::new("proof");
    let path = dir.file("a", b"new");
    let store = dir.store();
    // An older text stays, so the newest must stay too: otherwise the older would be offered.
    draft(&store, 9, Some(&path), "old");
    draft(&store, 10, Some(&path), "new");
    drop(store);
    assert_eq!(settled(&dir), (0, vec!["old".into(), "new".into()]));

    // Restored and saved, then killed: the revisions of the earlier start say nothing.
    let dir = Dir::new("proof-restored");
    let path = dir.file("a", b"saved");
    let store = dir.store();
    draft(&store, 40, Some(&path), "older");
    journal(&store, 1, &path, "saved");
    drop(store);
    assert_eq!(settled(&dir), (0, vec!["older".into()]));

    // A damaged record is not touched, and neither is what came after it.
    let dir = Dir::new("proof-damaged");
    let path = dir.file("a", b"saved");
    let store = dir.store();
    draft(&store, 1, Some(&path), "x");
    fs::write(
        store.autosave_dir().join(format!("{DOC}.gen000001.meta")),
        "?",
    )
    .expect("damage");
    journal(&store, 2, &path, "saved");
    drop(store);
    assert_eq!(settled(&dir), (0, vec!["damaged".into()]));

    // The file is gone, or was changed after the save.
    for change in ["gone", "changed"] {
        let dir = Dir::new(&format!("proof-{change}"));
        let path = dir.file("a", b"saved");
        let store = dir.store();
        draft(&store, 1, Some(&path), "saved");
        journal(&store, 1, &path, "saved");
        drop(store);
        if change == "gone" {
            fs::remove_file(&path).expect("gone");
        } else {
            fs::write(&path, "other").expect("changed");
        }
        assert_eq!(settled(&dir).0, 0, "{change}");
        assert_eq!(settled(&dir).1.len(), 2, "{change}");
    }
}

#[test]
fn two_documents_of_one_file_and_untitled_drafts_are_independent() {
    let dir = Dir::new("two");
    let path = dir.file("a", b"saved");
    let store = dir.store();
    let other = store.issue_draft("d_9_9_9", 1).expect("ticket");
    write(&store, &other, Some(&path), "unsaved in the other").expect("other");
    draft(&store, 1, Some(&path), "saved");
    let untitled = store.issue_draft("d_8_8_8", 1).expect("ticket");
    write(&store, &untitled, None, "untitled").expect("untitled");
    drop(store);
    let (removed, mut left) = settled(&dir);
    left.sort();
    assert_eq!(
        (removed, left),
        (1, vec!["unsaved in the other".into(), "untitled".into()])
    );
}

#[test]
fn records_of_the_earlier_functions_are_understood() {
    // Written as the versions before Phase 10-1 wrote them.
    let dir = Dir::new("compatible");
    let path = dir.file("a", b"five");
    let store = dir.store();
    store
        .write_autosave_detailed(
            DOC,
            1,
            Some(&path),
            Some("base"),
            Encoding::Utf8,
            false,
            LineEnding::Lf,
            4,
            b"four",
        )
        .expect("draft");
    store
        .begin_normal_save_commit(
            DOC,
            2,
            &path,
            "base",
            &sha256_hex(b"five"),
            Encoding::Utf8,
            LineEnding::Lf,
            b"five",
        )
        .expect("journal");
    let meta = store.autosave_dir().join(format!("{DOC}.gen000001.meta"));
    let text = fs::read_to_string(&meta).expect("meta");
    let old = text.split("start_id=").next().expect("before").to_owned();
    fs::write(&meta, old).expect("as an earlier version wrote it");
    // Without the start of the program nothing older is proved by the save.
    assert_eq!(settled(&dir), (0, vec!["four".into()]));
    let found = store.scan_recovery_candidates().expect("scan");
    assert_eq!(
        found[0].meta.as_ref().map(|m| m.stage),
        Some(RecoveryStage::Draft)
    );
}
