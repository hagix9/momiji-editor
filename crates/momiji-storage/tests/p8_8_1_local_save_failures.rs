// SPDX-License-Identifier: Apache-2.0
//! Phase 8-8-1 Stage E-1 (IA-03): failures in the middle of a local save,
//! independent of the retired NAS harnesses. Every case goes through the real
//! local save pipeline (`LoadedFile::save_stream_with_mount_probe_and_steps`
//! with the OS mount probe) on the local file system; the failures are injected
//! by `SaveSteps` / `SaveByteSource` implementations that exist only in this
//! test file, so no failure-injection code is part of the product.
//!
//! For each case: the error names the failed stage, the original file keeps
//! its exact bytes, no temporary file is left next to it, the `LoadedFile` is
//! still the one describing the untouched file, and a retry succeeds.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use momiji_storage::{
    Encoding, FixedByteSource, LoadedFile, OsMountProbe, SaveByteSource, SaveError, SaveStage,
    SaveSteps, SaveStreamError, SnapshotSaveSource,
};

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "momiji-p881-fail-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const ORIGINAL: &[u8] = "元の内容です。\r\n二行目\r\n".as_bytes();
const NEW_TEXT: &str = "新しい内容です。\r\n二行目\r\n三行目\r\n";

fn setup() -> (Temp, PathBuf, LoadedFile) {
    let temp = Temp::new();
    let path = temp.0.join("document.txt");
    std::fs::write(&path, ORIGINAL).unwrap();
    let file = LoadedFile::open(&path, Some(Encoding::Utf8)).unwrap();
    (temp, path, file)
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// The original file is exactly as before, alone in its folder, and the same
/// `LoadedFile` can save again.
fn assert_untouched_then_retry(temp: &Temp, path: &Path, file: &mut LoadedFile) {
    assert_eq!(std::fs::read(path).unwrap(), ORIGINAL);
    assert_eq!(entries(&temp.0), vec!["document.txt".to_owned()]);
    let (kept, dropped) = momiji_storage::take_kept_temporaries();
    assert!(
        kept.iter().all(|(p, _)| !p.starts_with(&temp.0)) && dropped == 0,
        "no temporary of this folder may be left in place: {kept:?}"
    );
    let encoded = NEW_TEXT.as_bytes();
    file.save_stream_with_mount_probe_and_steps(&FixedByteSource(encoded), &OsMountProbe, &mut ())
        .expect("the retry after a failed save succeeds");
    assert_eq!(std::fs::read(path).unwrap(), encoded);
    assert_eq!(entries(&temp.0), vec!["document.txt".to_owned()]);
}

fn failed_stage(result: Result<(), SaveError>) -> SaveStage {
    match result {
        Err(SaveError::Failed { stage, .. }) => stage,
        other => panic!("expected a failed save, got {other:?}"),
    }
}

/// Fails when the pipeline reaches `at`.
struct FailAtStage(SaveStage);

impl SaveSteps for FailAtStage {
    fn stage(&mut self, stage: SaveStage) -> io::Result<()> {
        if stage == self.0 {
            Err(io::Error::other("injected stage failure"))
        } else {
            Ok(())
        }
    }
}

#[test]
fn failure_before_the_temporary_file_is_created() {
    let (temp, path, mut file) = setup();
    let result = file.save_stream_with_mount_probe_and_steps(
        &FixedByteSource(NEW_TEXT.as_bytes()),
        &OsMountProbe,
        &mut FailAtStage(SaveStage::CreateTemporary),
    );
    assert_eq!(failed_stage(result), SaveStage::CreateTemporary);
    assert_untouched_then_retry(&temp, &path, &mut file);
}

#[test]
fn failure_before_writing() {
    let (temp, path, mut file) = setup();
    let result = file.save_stream_with_mount_probe_and_steps(
        &FixedByteSource(NEW_TEXT.as_bytes()),
        &OsMountProbe,
        &mut FailAtStage(SaveStage::Write),
    );
    assert_eq!(failed_stage(result), SaveStage::Write);
    assert_untouched_then_retry(&temp, &path, &mut file);
}

/// Writes part of the bytes into the temporary file, then fails.
struct FailMidWrite {
    after: usize,
}

impl SaveSteps for FailMidWrite {
    fn write_stream(
        &mut self,
        out: &mut std::fs::File,
        source: &dyn SaveByteSource,
    ) -> io::Result<()> {
        let mut all = Vec::new();
        source.write_to(&mut all)?;
        out.write_all(&all[..self.after.min(all.len())])?;
        out.flush()?;
        Err(io::Error::other(
            "injected failure in the middle of the write",
        ))
    }
}

#[test]
fn failure_in_the_middle_of_the_write() {
    let (temp, path, mut file) = setup();
    let result = file.save_stream_with_mount_probe_and_steps(
        &FixedByteSource(NEW_TEXT.as_bytes()),
        &OsMountProbe,
        &mut FailMidWrite { after: 7 },
    );
    assert_eq!(failed_stage(result), SaveStage::Write);
    assert_untouched_then_retry(&temp, &path, &mut file);
}

/// A byte source that fails after emitting some bytes (the streaming encoder
/// failing part-way, e.g. while reading the document generation).
struct FailingSource {
    bytes: Vec<u8>,
    after: usize,
}

impl SaveByteSource for FailingSource {
    fn len(&self) -> Result<usize, SaveStreamError> {
        Ok(self.bytes.len())
    }

    fn write_to(&self, out: &mut dyn Write) -> io::Result<()> {
        out.write_all(&self.bytes[..self.after])?;
        Err(io::Error::other("injected streaming source failure"))
    }
}

#[test]
fn streaming_source_failure_part_way() {
    let (temp, path, mut file) = setup();
    let source = FailingSource {
        bytes: NEW_TEXT.repeat(10_000).into_bytes(),
        after: 65_536 + 13,
    };
    let result = file.save_stream_with_mount_probe_and_steps(&source, &OsMountProbe, &mut ());
    assert_eq!(failed_stage(result), SaveStage::Write);
    assert_untouched_then_retry(&temp, &path, &mut file);
}

#[test]
fn conversion_failure_part_way_through_the_stream() {
    // The encoder meets a character Shift_JIS cannot hold after more than one
    // output buffer has been written.
    let (temp, path, mut file) = setup();
    let text = format!("{}絵文字😀\n", "日本語の行です。\n".repeat(20_000));
    let snapshot = momiji_core::Document::new(&text).snapshot();
    let source = SnapshotSaveSource::new(snapshot, Encoding::ShiftJis, false);
    let result = file.save_stream_with_mount_probe_and_steps(&source, &OsMountProbe, &mut ());
    assert!(
        matches!(
            result,
            Err(SaveError::Failed {
                stage: SaveStage::Write,
                ..
            })
        ),
        "{result:?}"
    );
    assert_untouched_then_retry(&temp, &path, &mut file);
}

/// Completes the write and fails right before the atomic replacement.
struct FailBeforeReplace;

impl SaveSteps for FailBeforeReplace {
    fn before_replace(&mut self) -> io::Result<()> {
        Err(io::Error::other("injected failure before the replacement"))
    }
}

#[test]
fn failure_right_before_the_replacement() {
    let (temp, path, mut file) = setup();
    let result = file.save_stream_with_mount_probe_and_steps(
        &FixedByteSource(NEW_TEXT.as_bytes()),
        &OsMountProbe,
        &mut FailBeforeReplace,
    );
    assert!(
        matches!(result, Err(SaveError::Failed { .. })),
        "{result:?}"
    );
    assert_untouched_then_retry(&temp, &path, &mut file);
}

#[test]
fn failure_at_the_recheck_and_at_sync() {
    for stage in [
        SaveStage::SyncFile,
        SaveStage::Recheck,
        SaveStage::ApplyAttributes,
    ] {
        let (temp, path, mut file) = setup();
        let result = file.save_stream_with_mount_probe_and_steps(
            &FixedByteSource(NEW_TEXT.as_bytes()),
            &OsMountProbe,
            &mut FailAtStage(stage),
        );
        assert_eq!(failed_stage(result), stage);
        assert_untouched_then_retry(&temp, &path, &mut file);
    }
}

#[test]
fn reencoded_save_failure_keeps_the_old_description() {
    // A failed save in another encoding leaves the LoadedFile describing the
    // original UTF-8 file (the encoding changes only on success).
    let (temp, path, mut file) = setup();
    let bytes = momiji_storage::encode(NEW_TEXT, Encoding::ShiftJis, false, None).unwrap();
    let result = file.save_stream_reencoded_with_mount_probe_and_steps(
        &FixedByteSource(&bytes),
        Encoding::ShiftJis,
        &OsMountProbe,
        &mut FailMidWrite { after: 3 },
    );
    assert_eq!(failed_stage(result), SaveStage::Write);
    assert_eq!(file.decoded().encoding(), Encoding::Utf8);
    assert_untouched_then_retry(&temp, &path, &mut file);
}
