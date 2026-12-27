// SPDX-License-Identifier: Apache-2.0

//! Phase 6-R4 deterministic security tests:
//! - B-P6-R3-01: Shared AppImageBudget acquisition strictly BEFORE any decompression/decoding
//!   across normal PNG, interlaced PNG, 16-bit PNG, auxiliary-chunk PNG, APNG, JPEG, GIF, WebP.
//! - A-4: `remove_print_pdf_safely` fail-closed manifest & FD-identity verification.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use momiji_core::Document;
use momiji_core::markdown::{MarkdownLimits, parse_markdown_with_control};
use momiji_core::markdown_export::{
    AppImageBudget, AssetLoadError, ExportOptions, ExportTheme, ImageBudgetLimits, ImageFormat,
    ImageSafetyLimits, export_markdown_to_html_checked, export_markdown_to_pdf_checked,
    validate_and_acquire_image, validate_and_acquire_image_with_decode_hook, validate_image_bytes,
};
use momiji_storage::{
    PRINT_MANIFEST_FILENAME, prepare_secure_print_dir, remove_print_pdf_safely,
    write_secure_print_pdf,
};

fn temp_dir(label: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let root = std::env::var_os("MOMIJI_EXTERNAL_TMP")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = root.join(format!(
        "momiji-p6-r4-{label}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).expect("create test temp dir");
    dir
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn push_png_chunk(out: &mut Vec<u8>, ctype: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(ctype);
    out.extend_from_slice(data);
    let mut crc_in = Vec::with_capacity(4 + data.len());
    crc_in.extend_from_slice(ctype);
    crc_in.extend_from_slice(data);
    out.extend_from_slice(&crc32(&crc_in).to_be_bytes());
}

fn zlib_stored(raw: &[u8]) -> Vec<u8> {
    let mut s1 = 1u32;
    let mut s2 = 0u32;
    for &b in raw {
        s1 = (s1 + u32::from(b)) % 65521;
        s2 = (s2 + s1) % 65521;
    }
    let adler = (s2 << 16) | s1;
    let mut out = vec![0x78, 0x01];
    let mut off = 0usize;
    while off < raw.len() || (raw.is_empty() && off == 0) {
        let end = (off + 65535).min(raw.len());
        let is_final = end == raw.len();
        let len = (end - off) as u16;
        let nlen = !len;
        out.push(if is_final { 0x01 } else { 0x00 });
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&nlen.to_le_bytes());
        out.extend_from_slice(&raw[off..end]);
        off = end;
        if raw.is_empty() {
            break;
        }
    }
    out.extend_from_slice(&adler.to_be_bytes());
    out
}

fn make_png(
    width: u32,
    height: u32,
    bit_depth: u8,
    color_type: u8,
    interlace: u8,
    with_aux_chunks: bool,
) -> Vec<u8> {
    let channels: usize = match color_type {
        0 => 1,
        2 => 3,
        6 => 4,
        _ => 3,
    };
    let sample_bytes = if bit_depth == 16 { 2 } else { 1 };
    let row_len = 1 + (width as usize) * channels * sample_bytes;
    let raw = vec![0u8; row_len * (height as usize)];
    let zlib = zlib_stored(&raw);
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[bit_depth, color_type, 0, 0, interlace]);
    push_png_chunk(&mut png, b"IHDR", &ihdr);
    if with_aux_chunks {
        push_png_chunk(&mut png, b"gAMA", &45455u32.to_be_bytes());
        push_png_chunk(&mut png, b"tEXt", b"Comment\0MomijiPhase6R4");
    }
    push_png_chunk(&mut png, b"IDAT", &zlib);
    push_png_chunk(&mut png, b"IEND", &[]);
    png
}

/// Builds a genuine 2-frame APNG (or mutated variant for negative boundary tests).
fn make_apng(
    width: u32,
    height: u32,
    actl_frames: u32,
    actual_fctl_frames: u32,
    frame2_offset_x: u32,
    frame2_width: u32,
) -> Vec<u8> {
    let row_len = 1 + (width as usize) * 3;
    let raw = vec![0u8; row_len * (height as usize)];
    let zlib = zlib_stored(&raw);

    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    push_png_chunk(&mut png, b"IHDR", &ihdr);

    // acTL: num_frames, num_plays=0
    let mut actl = Vec::new();
    actl.extend_from_slice(&actl_frames.to_be_bytes());
    actl.extend_from_slice(&0u32.to_be_bytes());
    push_png_chunk(&mut png, b"acTL", &actl);

    let make_fctl = |seq: u32, fw: u32, fh: u32, fx: u32, fy: u32| -> Vec<u8> {
        let mut d = Vec::with_capacity(26);
        d.extend_from_slice(&seq.to_be_bytes());
        d.extend_from_slice(&fw.to_be_bytes());
        d.extend_from_slice(&fh.to_be_bytes());
        d.extend_from_slice(&fx.to_be_bytes());
        d.extend_from_slice(&fy.to_be_bytes());
        d.extend_from_slice(&1u16.to_be_bytes()); // delay_num
        d.extend_from_slice(&10u16.to_be_bytes()); // delay_den
        d.push(0); // dispose_op
        d.push(0); // blend_op
        d
    };

    let mut seq = 0u32;
    if actual_fctl_frames >= 1 {
        push_png_chunk(&mut png, b"fcTL", &make_fctl(seq, width, height, 0, 0));
        seq += 1;
    }
    push_png_chunk(&mut png, b"IDAT", &zlib);

    for i in 1..actual_fctl_frames {
        let (fx, fw) = if i == 1 {
            (frame2_offset_x, frame2_width)
        } else {
            (0, width)
        };
        push_png_chunk(&mut png, b"fcTL", &make_fctl(seq, fw, height, fx, 0));
        seq += 1;
        let f_row_len = 1 + (fw as usize) * 3;
        let f_raw = vec![0u8; f_row_len * (height as usize)];
        let f_zlib = zlib_stored(&f_raw);
        let mut fdat = Vec::with_capacity(4 + f_zlib.len());
        fdat.extend_from_slice(&seq.to_be_bytes());
        seq += 1;
        fdat.extend_from_slice(&f_zlib);
        push_png_chunk(&mut png, b"fdAT", &fdat);
    }

    push_png_chunk(&mut png, b"IEND", &[]);
    png
}

fn make_genuine_2x2_jpeg() -> Vec<u8> {
    vec![
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46, 0x00, 0x01, 0x01, 0x00, 0x00,
        0x48, 0x00, 0x48, 0x00, 0x00, 0xFF, 0xE1, 0x00, 0x4C, 0x45, 0x78, 0x69, 0x66, 0x00, 0x00,
        0x4D, 0x4D, 0x00, 0x2A, 0x00, 0x00, 0x00, 0x08, 0x00, 0x01, 0x87, 0x69, 0x00, 0x04, 0x00,
        0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x1A, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0xA0, 0x01,
        0x00, 0x03, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0xA0, 0x02, 0x00, 0x04, 0x00,
        0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x02, 0xA0, 0x03, 0x00, 0x04, 0x00, 0x00, 0x00, 0x01,
        0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xED, 0x00, 0x38, 0x50, 0x68, 0x6F,
        0x74, 0x6F, 0x73, 0x68, 0x6F, 0x70, 0x20, 0x33, 0x2E, 0x30, 0x00, 0x38, 0x42, 0x49, 0x4D,
        0x04, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x38, 0x42, 0x49, 0x4D, 0x04, 0x25, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x10, 0xD4, 0x1D, 0x8C, 0xD9, 0x8F, 0x00, 0xB2, 0x04, 0xE9, 0x80,
        0x09, 0x98, 0xEC, 0xF8, 0x42, 0x7E, 0xFF, 0xC0, 0x00, 0x11, 0x08, 0x00, 0x02, 0x00, 0x02,
        0x03, 0x01, 0x22, 0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01, 0xFF, 0xC4, 0x00, 0x1F, 0x00,
        0x00, 0x01, 0x05, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0xFF, 0xC4,
        0x00, 0xB5, 0x10, 0x00, 0x02, 0x01, 0x03, 0x03, 0x02, 0x04, 0x03, 0x05, 0x05, 0x04, 0x04,
        0x00, 0x00, 0x01, 0x7D, 0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41,
        0x06, 0x13, 0x51, 0x61, 0x07, 0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xA1, 0x08, 0x23, 0x42,
        0xB1, 0xC1, 0x15, 0x52, 0xD1, 0xF0, 0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0A, 0x16, 0x17,
        0x18, 0x19, 0x1A, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2A, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39,
        0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58,
        0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6A, 0x73, 0x74, 0x75, 0x76, 0x77,
        0x78, 0x79, 0x7A, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8A, 0x92, 0x93, 0x94, 0x95,
        0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xB2,
        0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3, 0xC4, 0xC5, 0xC6, 0xC7, 0xC8,
        0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA, 0xE1, 0xE2, 0xE3, 0xE4,
        0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF1, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8, 0xF9,
        0xFA, 0xFF, 0xC4, 0x00, 0x1F, 0x01, 0x00, 0x03, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07,
        0x08, 0x09, 0x0A, 0x0B, 0xFF, 0xC4, 0x00, 0xB5, 0x11, 0x00, 0x02, 0x01, 0x02, 0x04, 0x04,
        0x03, 0x04, 0x07, 0x05, 0x04, 0x04, 0x00, 0x01, 0x02, 0x77, 0x00, 0x01, 0x02, 0x03, 0x11,
        0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71, 0x13, 0x22, 0x32, 0x81,
        0x08, 0x14, 0x42, 0x91, 0xA1, 0xB1, 0xC1, 0x09, 0x23, 0x33, 0x52, 0xF0, 0x15, 0x62, 0x72,
        0xD1, 0x0A, 0x16, 0x24, 0x34, 0xE1, 0x25, 0xF1, 0x17, 0x18, 0x19, 0x1A, 0x26, 0x27, 0x28,
        0x29, 0x2A, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49,
        0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68,
        0x69, 0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x82, 0x83, 0x84, 0x85, 0x86,
        0x87, 0x88, 0x89, 0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3,
        0xA4, 0xA5, 0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9,
        0xBA, 0xC2, 0xC3, 0xC4, 0xC5, 0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6,
        0xD7, 0xD8, 0xD9, 0xDA, 0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF2, 0xF3,
        0xF4, 0xF5, 0xF6, 0xF7, 0xF8, 0xF9, 0xFA, 0xFF, 0xDB, 0x00, 0x43, 0x00, 0x02, 0x02, 0x02,
        0x02, 0x02, 0x02, 0x03, 0x02, 0x02, 0x03, 0x05, 0x03, 0x03, 0x03, 0x05, 0x06, 0x05, 0x05,
        0x05, 0x05, 0x06, 0x08, 0x06, 0x06, 0x06, 0x06, 0x06, 0x08, 0x0A, 0x08, 0x08, 0x08, 0x08,
        0x08, 0x08, 0x0A, 0x0A, 0x0A, 0x0A, 0x0A, 0x0A, 0x0A, 0x0A, 0x0C, 0x0C, 0x0C, 0x0C, 0x0C,
        0x0C, 0x0E, 0x0E, 0x0E, 0x0E, 0x0E, 0x0F, 0x0F, 0x0F, 0x0F, 0x0F, 0x0F, 0x0F, 0x0F, 0x0F,
        0x0F, 0xFF, 0xDB, 0x00, 0x43, 0x01, 0x02, 0x02, 0x02, 0x04, 0x04, 0x04, 0x07, 0x04, 0x04,
        0x07, 0x10, 0x0B, 0x09, 0x0B, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10,
        0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10,
        0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10,
        0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0xFF, 0xDD, 0x00, 0x04, 0x00,
        0x01, 0xFF, 0xDA, 0x00, 0x0C, 0x03, 0x01, 0x00, 0x02, 0x11, 0x03, 0x11, 0x00, 0x3F, 0x00,
        0xF2, 0x14, 0xFB, 0x8B, 0xF4, 0x14, 0xEA, 0x6A, 0x7D, 0xC5, 0xFA, 0x0A, 0x75, 0x7D, 0x41,
        0xF6, 0x87, 0xFF, 0xD9,
    ]
}

fn make_genuine_1x1_webp() -> Vec<u8> {
    vec![
        0x52, 0x49, 0x46, 0x46, 0x1E, 0x00, 0x00, 0x00, 0x57, 0x45, 0x42, 0x50, 0x56, 0x50, 0x38,
        0x4C, 0x11, 0x00, 0x00, 0x00, 0x2F, 0x00, 0x00, 0x00, 0x00, 0x07, 0xD0, 0xFF, 0xFE, 0xF7,
        0xBF, 0xFF, 0x81, 0x88, 0xE8, 0x7F, 0x00, 0x00,
    ]
}

fn make_gif_2frame() -> Vec<u8> {
    let mut gif = b"GIF89a".to_vec();
    gif.extend_from_slice(&4u16.to_le_bytes());
    gif.extend_from_slice(&4u16.to_le_bytes());
    gif.push(0x80);
    gif.push(0x00);
    gif.push(0x00);
    gif.extend_from_slice(&[0xFF, 0x00, 0x00, 0x00, 0x00, 0xFF]);
    for _ in 0..2 {
        gif.push(0x2C);
        gif.extend_from_slice(&0u16.to_le_bytes());
        gif.extend_from_slice(&0u16.to_le_bytes());
        gif.extend_from_slice(&1u16.to_le_bytes());
        gif.extend_from_slice(&1u16.to_le_bytes());
        gif.push(0x00);
        gif.push(0x02);
        gif.push(0x02);
        gif.extend_from_slice(&[0x44, 0x01]);
        gif.push(0x00);
    }
    gif.push(0x3B);
    gif
}

// ---------------------------------------------------------------------------
// B-P6-R3-01: Prove Budget Is Acquired Strictly BEFORE Any Decode/Decompression
// ---------------------------------------------------------------------------

#[test]
fn bp6_r3_01_budget_acquired_strictly_before_decode_all_formats() {
    let limits = ImageSafetyLimits::default();

    let cases: Vec<(&str, Vec<u8>, u64, u64)> = vec![
        ("normal_png_8x8", make_png(8, 8, 8, 2, 0, false), 128, 256),
        (
            "png_16bit_rgba_4x4",
            make_png(4, 4, 16, 6, 0, false),
            64,
            128,
        ),
        ("apng_2frame_4x4", make_apng(4, 4, 2, 2, 0, 4), 64, 128),
        ("jpeg_2x2", make_genuine_2x2_jpeg(), 8, 16),
        ("gif_2frame_4x4", make_gif_2frame(), 64, 128),
        ("webp_1x1", make_genuine_1x1_webp(), 2, 4),
    ];

    for (name, bytes, tiny_budget, exact_budget) in cases {
        // 1. When shared budget is insufficient, MUST fail with BudgetExceeded
        //    and MUST NEVER reach real decompression/decoding!
        let budget_low = AppImageBudget::new(tiny_budget);
        let decode_entered = AtomicBool::new(false);
        let res =
            validate_and_acquire_image_with_decode_hook(&bytes, limits, Some(&budget_low), || {
                decode_entered.store(true, Ordering::SeqCst);
            });
        assert!(
            matches!(res, Err(AssetLoadError::BudgetExceeded(_))),
            "{name}: expected BudgetExceeded with tiny_budget={tiny_budget}, got {res:?}"
        );
        assert!(
            !decode_entered.load(Ordering::SeqCst),
            "{name}: MUST NOT enter real decompression/decoding when shared budget is exhausted!"
        );
        assert_eq!(budget_low.used_bytes(), 0);

        // 2. With exact budget, budget is ALREADY reserved when `on_before_decode` runs!
        let budget_ok = AppImageBudget::new(exact_budget);
        let used_at_decode_start = AtomicU64::new(0);
        let (valid, lease) =
            validate_and_acquire_image_with_decode_hook(&bytes, limits, Some(&budget_ok), || {
                used_at_decode_start.store(budget_ok.used_bytes(), Ordering::SeqCst);
            })
            .unwrap_or_else(|e| {
                panic!("{name}: expected Ok with exact_budget={exact_budget}, got {e:?}")
            });
        assert_eq!(
            used_at_decode_start.load(Ordering::SeqCst),
            exact_budget,
            "{name}: shared budget must already be reserved BEFORE decode begins"
        );
        assert_eq!(valid.decoded_bytes, exact_budget);
        assert_eq!(budget_ok.used_bytes(), exact_budget);
        drop(lease);
        assert_eq!(
            budget_ok.used_bytes(),
            0,
            "{name}: lease drop must return budget to 0"
        );
    }
}

#[test]
fn bp6_r3_01_png_variants_and_apng_validation_boundaries() {
    let limits = ImageSafetyLimits {
        max_frames: 2,
        ..ImageSafetyLimits::default()
    };

    // 1. Interlaced PNG (1x1 Adam7, 1 scanline in pass 1)
    let interlaced = make_png(1, 1, 8, 2, 1, false);
    let vi = validate_image_bytes(&interlaced, limits).expect("interlaced 1x1 PNG must pass");
    assert_eq!((vi.format, vi.width, vi.height), (ImageFormat::Png, 1, 1));

    // 2. 16-bit RGBA PNG with auxiliary gAMA & tEXt chunks -> decoded_bytes accounts for 8 bytes/pixel
    let png16 = make_png(4, 4, 16, 6, 0, true);
    let v16 = validate_image_bytes(&png16, limits).expect("16-bit RGBA PNG with aux chunks");
    assert_eq!(v16.decoded_bytes, 4 * 4 * 8);

    // 3. Valid 2-frame APNG
    let apng_ok = make_apng(4, 4, 2, 2, 0, 4);
    let va = validate_image_bytes(&apng_ok, limits).expect("valid 2-frame APNG");
    assert_eq!(
        (va.format, va.frame_count, va.decoded_bytes),
        (ImageFormat::Png, 2, 128)
    );

    // 4. APNG frame-count mismatch (acTL=2, actual fcTL=1) -> rejected BEFORE decode!
    let apng_mismatch = make_apng(4, 4, 2, 1, 0, 4);
    let entered = AtomicBool::new(false);
    let res = validate_and_acquire_image_with_decode_hook(
        &apng_mismatch,
        limits,
        Some(&AppImageBudget::new(1024)),
        || entered.store(true, Ordering::SeqCst),
    );
    assert!(matches!(res, Err(AssetLoadError::Corrupted(_))));
    assert!(!entered.load(Ordering::SeqCst));

    // 5. APNG exceeding max_frames (acTL=3 > max_frames=2) -> rejected BEFORE decode!
    let apng_too_many = make_apng(4, 4, 3, 3, 0, 4);
    let entered2 = AtomicBool::new(false);
    let res2 = validate_and_acquire_image_with_decode_hook(
        &apng_too_many,
        limits,
        Some(&AppImageBudget::new(4096)),
        || entered2.store(true, Ordering::SeqCst),
    );
    assert!(matches!(res2, Err(AssetLoadError::TooLarge)));
    assert!(!entered2.load(Ordering::SeqCst));

    // 6. APNG frame dimension mismatch (fx=2 + fw=4 > canvas 4) -> rejected BEFORE decode!
    let apng_oob = make_apng(4, 4, 2, 2, 2, 4);
    let entered3 = AtomicBool::new(false);
    let res3 = validate_and_acquire_image_with_decode_hook(
        &apng_oob,
        limits,
        Some(&AppImageBudget::new(4096)),
        || entered3.store(true, Ordering::SeqCst),
    );
    assert!(matches!(res3, Err(AssetLoadError::Corrupted(_))));
    assert!(!entered3.load(Ordering::SeqCst));

    // 7. Corrupted zlib payload returns budget to 0 on error
    let mut bad_png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&4u32.to_be_bytes());
    ihdr.extend_from_slice(&4u32.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    push_png_chunk(&mut bad_png, b"IHDR", &ihdr);
    push_png_chunk(&mut bad_png, b"IDAT", &[0x78, 0x9C, 0xFF, 0xFF, 0xFF]);
    push_png_chunk(&mut bad_png, b"IEND", &[]);
    let budget = AppImageBudget::new(1024);
    assert!(matches!(
        validate_and_acquire_image(&bad_png, limits, Some(&budget)),
        Err(AssetLoadError::Corrupted(_))
    ));
    assert_eq!(budget.used_bytes(), 0, "error path must return budget");
}

#[test]
fn bp6_r3_01_concurrent_multitab_preview_and_export_budget_lifecycle() {
    let limits = ImageSafetyLimits::default();
    let png = make_png(8, 8, 8, 2, 0, false); // 256 bytes decoded
    let budget = AppImageBudget::new(512); // allows at most 2 concurrent

    // 1. Preview holds 1 cached image (256 bytes); concurrent HTML + PDF export share the remaining 256 bytes
    let (_v, preview_lease) = validate_and_acquire_image(&png, limits, Some(&budget)).unwrap();
    assert_eq!(budget.used_bytes(), 256);

    let md = "![a](a.png)\n\n![b](b.png)\n";
    let doc = Document::new(md);
    let parsed = parse_markdown_with_control(&doc.snapshot(), MarkdownLimits::for_export(), None);
    let mut preloaded = HashMap::new();
    preloaded.insert("a.png".to_owned(), Ok(png.clone()));
    preloaded.insert("b.png".to_owned(), Ok(png.clone()));

    let opts = ExportOptions {
        title: "R4 Concurrent Budget".to_owned(),
        theme: ExportTheme::Light,
        doc_base_dir: None,
        preloaded_assets: preloaded,
        image_limits: limits,
        image_budget: ImageBudgetLimits::default(),
        app_image_budget: Some(budget.clone()),
        allow_partial_export: false,
        cancel: None,
    };
    let (_html, hrep) = export_markdown_to_html_checked(&parsed, &opts).unwrap();
    assert_eq!(hrep.embedded_images, 1);
    assert_eq!(hrep.rejected_assets, vec!["b.png".to_owned()]);
    assert_eq!(budget.used_bytes(), 256);

    let (_pdf, prep) = export_markdown_to_pdf_checked(&parsed, &opts).unwrap();
    assert_eq!(prep.embedded_images, 1);
    assert_eq!(prep.rejected_assets, vec!["b.png".to_owned()]);
    assert_eq!(budget.used_bytes(), 256);

    // 2. Multi-thread contention with Barrier while preview lease is held (only 1 of 3 workers fits)
    let b_start = Arc::new(Barrier::new(3));
    let b_hold = Arc::new(Barrier::new(3));
    let mut handles = Vec::new();
    for _ in 0..3 {
        let bg = budget.clone();
        let s = b_start.clone();
        let h = b_hold.clone();
        let data = png.clone();
        handles.push(thread::spawn(move || {
            s.wait();
            let res = validate_and_acquire_image(&data, limits, Some(&bg));
            let ok = res.is_ok();
            h.wait();
            drop(res);
            ok
        }));
    }
    let ok_count: usize = handles
        .into_iter()
        .map(|h| usize::from(h.join().unwrap()))
        .sum();
    assert_eq!(ok_count, 1);
    assert!(budget.peak_bytes() <= 512);
    assert_eq!(budget.used_bytes(), 256);

    // 3. Stale/tab-close drop returns everything to 0
    drop(preview_lease);
    assert_eq!(budget.used_bytes(), 0);
}

// ---------------------------------------------------------------------------
// A-4: `remove_print_pdf_safely` Fail-Closed Ownership Verification
// ---------------------------------------------------------------------------

#[test]
fn a4_remove_print_pdf_safely_fail_closed_and_manifest_integrity() {
    let dir = temp_dir("a4-remove-safe");
    let spool = prepare_secure_print_dir(&dir).unwrap();
    let manifest = spool.join(PRINT_MANIFEST_FILENAME);

    // 1. Unowned file with matching `momiji-print-*.pdf` prefix MUST NOT be deleted!
    let unowned = spool.join("momiji-print-unowned-r4.pdf");
    fs::write(&unowned, b"UNOWNED_KEEP").unwrap();
    remove_print_pdf_safely(&unowned).unwrap();
    assert!(
        unowned.exists(),
        "remove_print_pdf_safely must refuse deleting unowned files even with matching prefix"
    );

    // 2. Owned file IS deleted safely when manifest & FD identity match
    let owned = write_secure_print_pdf(&spool, b"%PDF-1.4\nOWNED").unwrap();
    let owned_path = owned.path().to_path_buf();
    assert!(owned_path.exists());
    remove_print_pdf_safely(&owned_path).unwrap();
    assert!(!owned_path.exists());

    // 3. Owned file replaced by a different inode MUST NOT be deleted by remove_print_pdf_safely!
    let owned2 = write_secure_print_pdf(&spool, b"%PDF-1.4\nOWNED2").unwrap();
    let path2 = owned2.path().to_path_buf();
    fs::remove_file(&path2).unwrap();
    fs::write(&path2, b"REPLACED_CONTENT").unwrap();
    remove_print_pdf_safely(&path2).unwrap();
    assert_eq!(fs::read(&path2).unwrap(), b"REPLACED_CONTENT");

    // 4. Corrupted or missing manifest -> fail-closed non-deletion
    let owned3 = write_secure_print_pdf(&spool, b"%PDF-1.4\nOWNED3").unwrap();
    let path3 = owned3.path().to_path_buf();
    fs::write(&manifest, b"CORRUPTED").unwrap();
    remove_print_pdf_safely(&path3).unwrap();
    assert!(path3.exists());
    fs::remove_file(&manifest).unwrap();
    remove_print_pdf_safely(&path3).unwrap();
    assert!(path3.exists());

    let _ = fs::remove_dir_all(&dir);
}
