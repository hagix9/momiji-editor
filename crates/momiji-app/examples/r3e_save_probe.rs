// SPDX-License-Identifier: Apache-2.0

//! Phase 8-6-2B-R3E independent save-boundary probe (example, never linked into the product).
//!
//! This probe is separate from the product GUI harness. It verifies on the real storage/app APIs:
//! - bounded streamed output (max chunk, exact length),
//! - Save As / new / recovered bounded saves and the actual on-disk bytes,
//! - unrepresentable encoding refusal without publishing,
//! - shared original bytes across an explicit encoding reinterpretation.
//!
//! Any failed check exits non-zero.

use std::io::Write;
use std::path::PathBuf;

use momiji_app::{App, CommandArgs, CommandId, Mode, OpenDocument};
use momiji_core::Document;
use momiji_storage::{
    DecodedText, Encoding, LoadedFile, OriginalBytes, OsMountProbe, SaveByteSource,
    SnapshotSaveSource, TrackedText, encode,
};

struct MaxChunkWriter {
    max: usize,
    total: usize,
}

impl Write for MaxChunkWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.max = self.max.max(buf.len());
        self.total += buf.len();
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn check_stream(source: &dyn SaveByteSource, label: &str) -> Result<(), String> {
    let len = source.len().map_err(|e| format!("{label} len: {e}"))?;
    let mut sink = MaxChunkWriter { max: 0, total: 0 };
    source
        .write_to(&mut sink)
        .map_err(|e| format!("{label} write: {e}"))?;
    if sink.max > 64 * 1024 {
        return Err(format!("{label} chunk {} > 64 KiB", sink.max));
    }
    if sink.total != len {
        return Err(format!("{label} len {} != written {}", len, sink.total));
    }
    println!("{label}=PASS (bytes={len},max_chunk={})", sink.max);
    Ok(())
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "momiji-r3e-probe-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn save_recovered(tag: &str, text: &str, encoding: Encoding, bom: bool) -> Result<PathBuf, String> {
    let dir = temp_dir(tag);
    let path = dir.join("out.txt");
    let mut app = App::new();
    let doc = app
        .attach_recovered(text, encoding, bom, None)
        .map_err(|e| format!("{tag} attach: {e}"))?;
    let view = app
        .add_view(doc, Mode::Text)
        .map_err(|e| format!("{tag} view: {e}"))?;
    let momiji_app::CommandResult::SaveRequested(job) = app
        .dispatch(view, CommandId::SaveAs, CommandArgs::SaveAs(path.clone()))
        .map_err(|e| format!("{tag} prepare: {e}"))?
    else {
        return Err(format!("{tag} no save job"));
    };
    app.complete_save(job.run_streaming())
        .map_err(|e| format!("{tag} save: {e}"))?;
    let actual = std::fs::read(&path).map_err(|e| format!("{tag} read: {e}"))?;
    let expected = encode(text, encoding, bom, None).map_err(|e| format!("{tag} encode: {e}"))?;
    if actual != expected {
        return Err(format!(
            "{tag} on-disk bytes differ from independent expectation"
        ));
    }
    println!("{tag}=PASS (bytes={})", actual.len());
    Ok(path)
}

fn run() -> Result<(), String> {
    let text = "先頭😀\r\n中間 ASCII\n末尾𠮷";
    // Bounded output for tracked text.
    let decoded = DecodedText::decode(
        OriginalBytes::from_vec(encode(text, Encoding::Utf8, false, None).unwrap()),
        Some(Encoding::Utf8),
    );
    let mut tracked: TrackedText = decoded.track();
    tracked
        .edit(&[momiji_storage::TextEdit {
            range: momiji_core::BytePos(0)..momiji_core::BytePos(0),
            replacement: "[E] ",
        }])
        .map_err(|e| format!("tracked edit: {e}"))?;
    check_stream(&tracked, "tracked_stream")?;

    // Bounded output for an untracked snapshot.
    let doc = Document::new(text);
    let snapshot = SnapshotSaveSource::new(doc.snapshot(), Encoding::Utf16Le, true);
    check_stream(&snapshot, "snapshot_stream")?;

    // New untracked, recovered legacy and BOM saves.
    let dir = temp_dir("new");
    let new_path = dir.join("new.txt");
    let mut app = App::new();
    let doc = app.create_document(text).unwrap();
    let view = app.add_view(doc, Mode::Text).unwrap();
    let momiji_app::CommandResult::SaveRequested(job) = app
        .dispatch(
            view,
            CommandId::SaveAs,
            CommandArgs::SaveAs(new_path.clone()),
        )
        .unwrap()
    else {
        return Err("new save job missing".into());
    };
    app.complete_save(job.run_streaming())
        .map_err(|e| format!("new save: {e}"))?;
    let actual = std::fs::read(&new_path).map_err(|e| e.to_string())?;
    if actual != text.as_bytes() {
        return Err("new untracked on-disk bytes differ".into());
    }
    println!("new_untracked=PASS (bytes={})", actual.len());

    save_recovered(
        "recovered_sjis",
        "先頭\r\n中間 ASCII\n末尾",
        Encoding::ShiftJis,
        false,
    )?;
    save_recovered("recovered_utf16le_bom", text, Encoding::Utf16Le, true)?;

    // Unrepresentable text must fail closed and leave no destination.
    let dir = temp_dir("unrepresentable");
    let bad = dir.join("bad.txt");
    let mut app = App::new();
    let doc = app
        .attach_recovered("日本語😀", Encoding::ShiftJis, false, None)
        .unwrap();
    let view = app.add_view(doc, Mode::Text).unwrap();
    let momiji_app::CommandResult::SaveRequested(job) = app
        .dispatch(view, CommandId::SaveAs, CommandArgs::SaveAs(bad.clone()))
        .unwrap()
    else {
        return Err("unrepresentable save job missing".into());
    };
    if app.complete_save(job.run_streaming()).is_ok() {
        return Err("unrepresentable Shift_JIS must fail".into());
    }
    if bad.exists() {
        return Err("unrepresentable save published a file".into());
    }
    println!("unrepresentable_refusal=PASS");

    // Shared original bytes across explicit reinterpretation.
    let dir = temp_dir("share");
    let path = dir.join("ambiguous.txt");
    let ambiguous = "日本語😀abcdefghij\tもう一行\r\n日本語😀abcdefghij\tもう一行\r\n";
    std::fs::write(&path, ambiguous).unwrap();
    let loaded = LoadedFile::open(&path, None).map_err(|e| format!("open: {e}"))?;
    let reinterpreted = loaded
        .reinterpret_encoding(Some(Encoding::Utf8), &OsMountProbe)
        .map_err(|e| format!("reinterpret: {e}"))?;
    if !loaded.shares_original_with(&reinterpreted) {
        return Err("reinterpretation did not share OriginalBytes".into());
    }
    if reinterpreted.decoded().text() != ambiguous {
        return Err("reinterpreted text differs".into());
    }
    println!(
        "original_bytes_shared=PASS (raw_bytes={})",
        loaded.decoded().capacity_breakdown().raw_len
    );

    // The public App path also reuses the Rope for an identical reinterpretation.
    let mut app = App::new();
    let opened = OpenDocument::load(&path, None).unwrap();
    let doc = app.attach_opened(opened).unwrap();
    let view = app.add_view(doc, Mode::Text).unwrap();
    let before = app.view_state(view).unwrap();
    let existing = app.document_loaded_file(view).unwrap().unwrap();
    let reloaded = OpenDocument::reinterpret_from(&existing, Some(Encoding::Utf8)).unwrap();
    app.reload_opened(view, before.revision, reloaded).unwrap();
    let after = app.view_state(view).unwrap();
    if after.read_only {
        return Err("explicit UTF-8 still read-only".into());
    }
    if after.revision.document_id() != before.revision.document_id()
        || after.revision.generation() != before.revision.generation()
    {
        return Err("identical reinterpretation rebuilt the Rope".into());
    }
    println!("rope_reused=PASS");

    Ok(())
}

fn main() {
    match run() {
        Ok(()) => println!("P8_6_2B_R3E_PROBE=PASS"),
        Err(error) => {
            eprintln!("P8_6_2B_R3E_PROBE=FAIL reason={error}");
            std::process::exit(1);
        }
    }
}
