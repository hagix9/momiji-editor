// SPDX-License-Identifier: Apache-2.0

use momiji_core::{BytePos, Document, Edit, Transaction};
use std::hint::black_box;
use std::time::{Duration, Instant};

const BYTES: usize = 64 * 1024 * 1024;
const SAMPLES: usize = 31;
const LINE: &str = "日本語😀e\u{301}\t0123456789\r\n";

fn percentile(mut values: Vec<Duration>, percentile: usize) -> Duration {
    values.sort_unstable();
    let index = (values.len() * percentile).div_ceil(100) - 1;
    values[index]
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let init = Instant::now();
    let mut input = String::with_capacity(BYTES);
    input.extend(std::iter::repeat_n(LINE, BYTES / LINE.len()));
    input.extend(std::iter::repeat_n('x', BYTES % LINE.len()));
    let mut document = Document::new(&input);
    drop(input);
    let snapshot = document.snapshot();
    assert_eq!(snapshot.byte_len(), BYTES);
    let build = init.elapsed();

    let mut edit_times = Vec::with_capacity(SAMPLES);
    let mut undo_times = Vec::with_capacity(SAMPLES);
    let mut convert_times = Vec::with_capacity(SAMPLES);
    for sample in 0..SAMPLES {
        let offset = BytePos((sample + 1) * (BYTES / LINE.len() / (SAMPLES + 1)) * LINE.len());
        let started = Instant::now();
        let units = snapshot.byte_to_utf16(black_box(offset))?;
        assert_eq!(snapshot.utf16_to_byte(black_box(units))?, offset);
        convert_times.push(started.elapsed());

        let transaction = Transaction {
            edits: vec![Edit {
                range: offset..offset,
                replacement: "編😀".to_owned(),
            }],
            selections: None,
        };
        let started = Instant::now();
        document.apply(transaction, document.revision())?;
        edit_times.push(started.elapsed());

        let started = Instant::now();
        assert!(document.undo()?.is_some());
        undo_times.push(started.elapsed());
    }
    assert!(!document.is_dirty());
    assert_eq!(document.snapshot().byte_len(), BYTES);
    for _ in 0..SAMPLES {
        document.apply(
            Transaction {
                edits: vec![Edit {
                    range: BytePos(0)..BytePos(0),
                    replacement: "編😀".to_owned(),
                }],
                selections: None,
            },
            document.revision(),
        )?;
    }
    let history_bytes = document.history_bytes();
    for _ in 0..SAMPLES {
        assert!(document.undo()?.is_some());
    }
    assert!(!document.is_dirty());

    let long_line = Document::new(&"😀a".repeat(1024 * 1024 / 5)).snapshot();
    let long_line_end = BytePos(long_line.byte_len());
    let started = Instant::now();
    let units = long_line.byte_to_utf16(long_line_end)?;
    assert_eq!(long_line.utf16_to_byte(units)?, long_line_end);
    let long_line_roundtrip = started.elapsed();

    println!("size_bytes={BYTES} samples={SAMPLES}");
    println!("history_bytes_after_{SAMPLES}_inserts={history_bytes}");
    println!(
        "long_line_bytes={} long_line_utf16_roundtrip_us={:.3}",
        long_line.byte_len(),
        long_line_roundtrip.as_secs_f64() * 1e6
    );
    println!("fixture_and_build_ms={:.3}", build.as_secs_f64() * 1000.0);
    for (label, times) in [
        ("utf16_roundtrip_p95_us", convert_times),
        ("insert_p95_us", edit_times),
        ("undo_p95_us", undo_times),
    ] {
        println!("{label}={:.3}", percentile(times, 95).as_secs_f64() * 1e6);
    }
    Ok(())
}
