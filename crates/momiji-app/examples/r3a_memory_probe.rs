// SPDX-License-Identifier: Apache-2.0

//! Phase 8-6-2B-R3A independent document-memory probe.
//!
//! This is an EXAMPLE binary, not product code: it is never linked into the editor and
//! changes no product module. It measures the real `momiji-storage` / `momiji-core`
//! document-load and strict-save structures:
//!
//! - current RSS (one-shot `ps` at checkpoints) and peak RSS (`getrusage` high-water mark),
//! - managed allocation capacities per structure (`DecodedText::capacity_breakdown`,
//!   `Document::history_usage`, snapshot bytes),
//! - the current representation (original `Arc<[u8]>` + decoded UTF-8 `String` + `Rope`)
//!   versus a shared-UTF-8 candidate (`Arc<[u8]>` only, `&str` view, `Rope`),
//! - the strict save pipeline stages with bounded streaming rechecks.
//!
//! Fixtures are generated deterministically in an external work directory; the fixture
//! SHA-256 is printed so every measurement is reproducible.

use std::io::Write;
use std::path::{Path, PathBuf};

use momiji_core::Document;
use momiji_storage::{
    DecodedText, LoadedFile, OsMountProbe, SaveStage, SaveSteps, Sha256, encode, encode_hex,
    process_peak_rss_bytes,
};

fn current_rss_kib() -> Option<u64> {
    std::process::Command::new("/bin/ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
}

fn rss_text(v: Option<u64>) -> String {
    v.map(|v| v.to_string())
        .unwrap_or_else(|| "unavailable".to_owned())
}

fn peak_rss_kib() -> u64 {
    process_peak_rss_bytes() / 1024
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    Ascii,
    Japanese,
    Utf8Bom,
    Utf16Le,
    ShiftJis,
    ManyShortLines,
    FewLongLines,
    Crlf,
    MixedEol,
}

impl Kind {
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "ascii" => Self::Ascii,
            "japanese" => Self::Japanese,
            "utf8bom" => Self::Utf8Bom,
            "utf16le" => Self::Utf16Le,
            "shiftjis" => Self::ShiftJis,
            "many-short" => Self::ManyShortLines,
            "few-long" => Self::FewLongLines,
            "crlf" => Self::Crlf,
            "mixed" => Self::MixedEol,
            _ => return None,
        })
    }

    fn row(self) -> &'static str {
        match self {
            Self::Ascii => "abcdefghij0123456789\n",
            Self::Japanese => "日本語😀abc\tもう一行\n",
            Self::Utf8Bom => "日本語😀abc\tもう一行\n",
            Self::Utf16Le => "日本語😀abc\tもう一行\n",
            Self::ShiftJis => "日本語abcもう一行\n",
            Self::ManyShortLines => "a\n",
            Self::FewLongLines => "あ",
            Self::Crlf => "abcdefghij0123456789\r\n",
            Self::MixedEol => "abcdefghij\nklmnopqrst\r\nuvwxyz0123\r",
        }
    }

    fn is_utf8(self) -> bool {
        matches!(
            self,
            Self::Ascii
                | Self::Japanese
                | Self::Utf8Bom
                | Self::ManyShortLines
                | Self::FewLongLines
                | Self::Crlf
                | Self::MixedEol
        )
    }
}

/// Builds exactly `size` bytes (or the closest larger whole-row multiple) and returns the
/// fixture path plus its SHA-256 and byte length.
fn generate_fixture(dir: &Path, kind: Kind, size: usize) -> (PathBuf, String, usize) {
    let path = dir.join(format!("r3a_{kind:?}_{size}.fixture"));
    if path.exists() {
        // Measurement runs must not include fixture generation memory: hash the existing file.
        let mut file = std::fs::File::open(&path).unwrap();
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        let mut len = 0usize;
        loop {
            let n = std::io::Read::read(&mut file, &mut buf).unwrap();
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            len += n;
        }
        return (path, encode_hex(&hasher.finalize()), len);
    }
    let mut file = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
    let mut hasher = Sha256::new();
    let mut written = 0usize;
    let mut write = |bytes: &[u8], hasher: &mut Sha256, written: &mut usize| {
        file.write_all(bytes).unwrap();
        hasher.update(bytes);
        *written += bytes.len();
    };
    match kind {
        Kind::Utf16Le => {
            let mut text = String::new();
            while text.len() < size {
                text.push_str(kind.row());
            }
            let out = encode(&text, momiji_storage::Encoding::Utf16Le, true, None).unwrap();
            while written < size {
                let take = out.len().min(size - written);
                let mut end = take;
                while end > 0 && !end.is_multiple_of(2) {
                    end -= 1;
                }
                write(&out[..end], &mut hasher, &mut written);
            }
        }
        Kind::ShiftJis => {
            let out = encode(kind.row(), momiji_storage::Encoding::ShiftJis, false, None).unwrap();
            while written + out.len() <= size {
                write(&out, &mut hasher, &mut written);
            }
        }
        _ => {
            if matches!(kind, Kind::Utf8Bom) {
                write(&[0xEF, 0xBB, 0xBF], &mut hasher, &mut written);
            }
            let row = kind.row().as_bytes();
            while written + row.len() <= size {
                write(row, &mut hasher, &mut written);
            }
            while written < size {
                write(b"x", &mut hasher, &mut written);
            }
        }
    }
    drop(file);
    (path, encode_hex(&hasher.finalize()), written)
}

struct Measured {
    stage: &'static str,
    current_rss_kib: Option<u64>,
    peak_rss_kib: u64,
}

fn checkpoint(out: &mut Vec<Measured>, stage: &'static str) {
    out.push(Measured {
        stage,
        current_rss_kib: current_rss_kib(),
        peak_rss_kib: peak_rss_kib(),
    });
}

/// Real strict-save steps that record RSS at every production save stage.
struct ProbeSteps {
    stages: Vec<(String, Option<u64>, u64)>,
    written: usize,
}

impl SaveSteps for ProbeSteps {
    fn stage(&mut self, stage: SaveStage) -> std::io::Result<()> {
        self.stages
            .push((format!("{stage:?}"), current_rss_kib(), peak_rss_kib()));
        Ok(())
    }

    fn write(&mut self, file: &mut std::fs::File, bytes: &[u8]) -> std::io::Result<()> {
        self.written = self.written.saturating_add(bytes.len());
        self.stages.push((
            format!("Write({})", bytes.len()),
            current_rss_kib(),
            peak_rss_kib(),
        ));
        file.write_all(bytes)
    }
}

/// Independent chunked-encoding equivalence check: whole-text `encode()` versus encoding
/// char-boundary chunks and concatenating them. Encodings whose conversion state can cross a
/// chunk boundary (ISO-2022-JP, newline conversion across CR|LF) are reported explicitly.
fn encode_compare() {
    const SAMPLE_FULL: &str =
        "先頭行 日本語😀 abc\r\n中間 CRLF\n次 LF\r最終 CR\n末尾 サロゲート😀 なし改行";
    // Legacy Japanese encodings cannot represent the emoji; use the existing error contract
    // for them and verify chunk equivalence on a representable Japanese sample.
    const SAMPLE_JA: &str =
        "先頭行 日本語 abc\r\n中間 CRLF\n次 LF\r最終 CR\n末尾 サロゲートなし改行";
    let encodings = [
        ("Utf8", momiji_storage::Encoding::Utf8),
        ("Utf8Bom", momiji_storage::Encoding::Utf8Bom),
        ("Utf16Le", momiji_storage::Encoding::Utf16Le),
        ("Utf16Be", momiji_storage::Encoding::Utf16Be),
        ("ShiftJis", momiji_storage::Encoding::ShiftJis),
        ("Cp932", momiji_storage::Encoding::Cp932),
        ("EucJp", momiji_storage::Encoding::EucJp),
        ("Iso2022Jp", momiji_storage::Encoding::Iso2022Jp),
        ("Ascii", momiji_storage::Encoding::Ascii),
    ];
    let chunk_sizes = [1usize, 2, 3, 5, 7, 11, 13, 17];
    for (name, enc) in encodings {
        let sample = match enc {
            momiji_storage::Encoding::ShiftJis
            | momiji_storage::Encoding::Cp932
            | momiji_storage::Encoding::EucJp
            | momiji_storage::Encoding::Iso2022Jp
            | momiji_storage::Encoding::Ascii => SAMPLE_JA,
            _ => SAMPLE_FULL,
        };
        let whole = match encode(sample, enc, true, None) {
            Ok(v) => v,
            Err(_) => {
                println!("encode_compare={name};result=UNREPRESENTABLE (existing error contract)");
                continue;
            }
        };
        let mut chunked: Vec<u8> = Vec::new();
        let mut first = true;
        let mut pos = 0usize;
        let mut k = 0usize;
        let mut ok = true;
        while pos < sample.len() {
            let mut end = (pos + chunk_sizes[k % chunk_sizes.len()]).min(sample.len());
            while end < sample.len() && !sample.is_char_boundary(end) {
                end += 1;
            }
            match encode(&sample[pos..end], enc, first, None) {
                Ok(mut part) => {
                    if first
                        && matches!(
                            enc,
                            momiji_storage::Encoding::Utf16Le
                                | momiji_storage::Encoding::Utf16Be
                                | momiji_storage::Encoding::Utf8Bom
                        )
                    {
                        // encode() adds the BOM itself on the first chunk.
                    }
                    if !first && part.len() >= 3 && part.starts_with(&[0xEF, 0xBB, 0xBF]) {
                        part.drain(0..3);
                    }
                    chunked.extend_from_slice(&part);
                }
                Err(_) => ok = false,
            }
            first = false;
            pos = end;
            k += 1;
        }
        let same = ok && chunked == whole;
        println!(
            "encode_compare={name};whole_len={};chunked_len={};result={}",
            whole.len(),
            chunked.len(),
            if same { "EQUAL" } else { "DIFFER" }
        );
    }
    // Newline conversion across chunk boundaries (CR at the end of one chunk + LF in the next).
    let crlf = "a\rb\nc\r\nd";
    let whole = encode(
        crlf,
        momiji_storage::Encoding::Utf8,
        false,
        Some(momiji_storage::LineEnding::Lf),
    )
    .unwrap();
    let mut chunked = Vec::new();
    for part in ["a\r", "b\nc\r", "\n", "d"] {
        chunked.extend_from_slice(
            &encode(
                part,
                momiji_storage::Encoding::Utf8,
                false,
                Some(momiji_storage::LineEnding::Lf),
            )
            .unwrap(),
        );
    }
    println!(
        "encode_compare=NewlineConversionAcrossChunks;whole_len={};chunked_len={};result={}",
        whole.len(),
        chunked.len(),
        if chunked == whole {
            "EQUAL"
        } else {
            "DIFFER (chunk-boundary CR|LF state required)"
        }
    );
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let get = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let Some(work_dir) = get("--work-dir").map(PathBuf::from) else {
        eprintln!("usage: --work-dir DIR --size BYTES --kind KIND --mode current|candidate");
        std::process::exit(2);
    };
    let size: usize = get("--size")
        .and_then(|s| s.parse().ok())
        .unwrap_or(16 * 1024 * 1024);
    let kind = get("--kind")
        .and_then(|s| Kind::parse(&s))
        .unwrap_or(Kind::Japanese);
    let mode = get("--mode").unwrap_or_else(|| "current".to_owned());
    if mode == "encode-compare" {
        encode_compare();
        return;
    }
    if mode == "generate-only" {
        let _ = std::fs::create_dir_all(&work_dir);
        let (path, sha, len) = generate_fixture(&work_dir, kind, size);
        println!(
            "generated={} len={} sha256={}",
            path.file_name().unwrap().to_string_lossy(),
            len,
            sha
        );
        return;
    }
    let _ = std::fs::create_dir_all(&work_dir);

    let mut stages: Vec<Measured> = Vec::new();
    checkpoint(&mut stages, "idle");
    let (fixture, fixture_sha256, fixture_len) = generate_fixture(&work_dir, kind, size);
    checkpoint(&mut stages, "after_fixture");

    // 1. Read the file (one Vec buffer), then convert to the shared original Arc.
    let raw_vec = std::fs::read(&fixture).unwrap();
    checkpoint(&mut stages, "after_read");
    let raw: std::sync::Arc<[u8]> = raw_vec.into();

    let mut managed = String::new();
    let mut save_stages: Vec<(String, Option<u64>, u64)> = Vec::new();
    if mode == "candidate" && kind.is_utf8() {
        // C-01 candidate: no second decoded String; the text is a validated view of the
        // original Arc<[u8]>.
        let text = std::str::from_utf8(&raw).unwrap();
        managed.push_str(&format!("shared_text_bytes={}\n", text.len()));
        let doc = Document::new(text);
        checkpoint(&mut stages, "after_rope");
        let snap = doc.snapshot();
        managed.push_str(&format!("snapshot_bytes={}\n", snap.byte_len()));
        checkpoint(&mut stages, "after_snapshot");
        drop(snap);
        drop(doc);
        checkpoint(&mut stages, "after_close");
    } else if mode == "candidate" {
        // Sharing is only lossless when the original bytes already are valid UTF-8.
        managed.push_str("shared_text_bytes=not-applicable\n");
    } else {
        let decoded = if mode == "shared" {
            // Product open path: Vec moved into the shared original representation.
            let mut f = std::fs::File::open(&fixture).unwrap();
            let mut bytes = Vec::new();
            std::io::Read::read_to_end(&mut f, &mut bytes).unwrap();
            DecodedText::decode(momiji_storage::OriginalBytes::from_vec(bytes), None)
        } else {
            DecodedText::decode(raw.clone(), None)
        };
        checkpoint(&mut stages, "after_decode");
        let breakdown = decoded.capacity_breakdown();
        managed.push_str(&format!(
            "is_read_only={} encoding={:?}\n",
            decoded.is_read_only(),
            decoded.encoding()
        ));
        managed.push_str(&format!(
            "raw_len={} text_len={} text_capacity={} boundaries_len={} boundaries_capacity_bytes={} decoded_total_allocated={}\n",
            breakdown.raw_len,
            breakdown.text_len,
            breakdown.text_capacity,
            breakdown.boundaries_len,
            breakdown.boundaries_capacity_bytes,
            breakdown.total_allocated_bytes()
        ));
        let doc = Document::new(&decoded.text());
        checkpoint(&mut stages, "after_rope");
        let tracked = decoded.track();
        let snap = doc.snapshot();
        managed.push_str(&format!(
            "snapshot_bytes={} tracked_bytes={} history={:?}\n",
            snap.byte_len(),
            tracked.byte_len(),
            doc.history_usage()
        ));
        checkpoint(&mut stages, "after_snapshot");

        // Strict save of the ORIGINAL-encoded bytes through the real storage path.
        let target = work_dir.join("r3a_save_target.txt");
        std::fs::write(&target, b"baseline\n").unwrap();
        let mut loaded = LoadedFile::open(&target, None).unwrap();
        match tracked.bytes_for_save() {
            Ok(bytes) => {
                let mut steps = ProbeSteps {
                    stages: Vec::new(),
                    written: 0,
                };
                let save_result =
                    loaded.save_with_mount_probe_and_steps(&bytes, &OsMountProbe, &mut steps);
                save_stages = steps.stages;
                // Full-content verification of the saved file in 64 KiB chunks
                // (no second full-text comparison buffer).
                let mut file = std::fs::File::open(&target).unwrap();
                let mut buf = [0u8; 64 * 1024];
                let mut offset = 0usize;
                let mut disk_ok = true;
                loop {
                    let n = std::io::Read::read(&mut file, &mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    if offset + n > bytes.len() || buf[..n] != bytes[offset..offset + n] {
                        disk_ok = false;
                        break;
                    }
                    offset += n;
                }
                managed.push_str(&format!(
                    "save_result={:?}\nsave_disk_full_match={}\nsaved_len={}\nexpected_len={}\n",
                    save_result.map(|()| "ok".to_owned()),
                    disk_ok && offset == bytes.len(),
                    offset,
                    bytes.len()
                ));
            }
            Err(err) => {
                managed.push_str(&format!("save_expected_error={err:?}\n"));
            }
        }
        let unrepresentable = encode("😀", momiji_storage::Encoding::ShiftJis, false, None);
        managed.push_str(&format!(
            "unrepresentable_rejected={}\n",
            unrepresentable.is_err()
        ));
        checkpoint(&mut stages, "after_save");
        drop(loaded);
        drop(snap);
        drop(tracked);
        drop(doc);
        drop(decoded);
        checkpoint(&mut stages, "after_close");
        let _ = std::fs::remove_file(&target);
    }

    println!("mode={mode}");
    println!("kind={kind:?}");
    println!("requested_size={size}");
    println!("fixture_len={fixture_len}");
    println!("fixture_sha256={fixture_sha256}");
    println!("os={}", std::env::consts::OS);
    println!("arch={}", std::env::consts::ARCH);
    println!("pid={}", std::process::id());
    for stage in &stages {
        println!(
            "stage={};current_rss_kib={};peak_rss_kib={}",
            stage.stage,
            rss_text(stage.current_rss_kib),
            stage.peak_rss_kib
        );
    }
    for (stage, current, peak) in &save_stages {
        println!(
            "save_stage={stage};current_rss_kib={};peak_rss_kib={peak}",
            rss_text(*current)
        );
    }
    print!("{managed}");
    let peak = stages.iter().map(|s| s.peak_rss_kib).max().unwrap_or(0);
    println!("final_peak_rss_kib={peak}");
    let _ = std::fs::remove_file(&fixture);
}
