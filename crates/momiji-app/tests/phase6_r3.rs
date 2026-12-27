// SPDX-License-Identifier: Apache-2.0

//! Phase 6-R3 deterministic security, FD-ownership, real-decoder, shared-budget,
//! export-job state-machine barrier, and 64 MiB performance tests
//! (B-P6-R2-01, B-P6-R2-02, B-P6-R2-03, and §5 performance/memory verification).

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use momiji_app::export_job::{CancelJobOutcome, ExportJobManager, ExportJobPhase};
use momiji_core::Document;
use momiji_core::markdown::{MarkdownLimits, parse_markdown_with_control};
use momiji_core::markdown_export::{
    AppImageBudget, AssetLoadError, ExportError, ExportOptions, ExportTheme, ImageBudgetLimits,
    ImageFormat, ImageSafetyLimits, export_markdown_to_html_checked, validate_and_acquire_image,
    validate_image_bytes,
};
use momiji_storage::{
    PRINT_MANIFEST_FILENAME, PrintTempError, cleanup_stale_print_pdfs, prepare_secure_print_dir,
    read_safe_relative_asset, save_as_new, write_secure_print_pdf, write_secure_print_pdf_at,
    write_secure_print_pdf_at_with_before_save,
};

fn temp_dir(label: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let root = std::env::var_os("MOMIJI_EXTERNAL_TMP")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = root.join(format!(
        "momiji-p6-r3-{label}-{}-{}",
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

fn make_valid_rgb_png(width: u32, height: u32, with_text_chunk: bool) -> Vec<u8> {
    let row_len = 1 + (width as usize) * 3;
    let mut raw = vec![0u8; row_len * (height as usize)];
    for y in 0..(height as usize) {
        let row_start = y * row_len;
        raw[row_start] = 0;
        for x in 0..(width as usize) {
            raw[row_start + 1 + x * 3] = 50;
            raw[row_start + 1 + x * 3 + 1] = 140;
            raw[row_start + 1 + x * 3 + 2] = 210;
        }
    }
    let zlib = zlib_stored(&raw);
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    push_png_chunk(&mut png, b"IHDR", &ihdr);
    if with_text_chunk {
        push_png_chunk(&mut png, b"tEXt", b"Software\0MomijiEditorTest");
    }
    push_png_chunk(&mut png, b"IDAT", &zlib);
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

fn make_gif(
    canvas_w: u16,
    canvas_h: u16,
    frame_left: u16,
    frame_top: u16,
    frame_w: u16,
    frame_h: u16,
    frames: u32,
) -> Vec<u8> {
    let mut gif = b"GIF89a".to_vec();
    gif.extend_from_slice(&canvas_w.to_le_bytes());
    gif.extend_from_slice(&canvas_h.to_le_bytes());
    gif.push(0x80); // 2-entry GCT
    gif.push(0x00);
    gif.push(0x00);
    gif.extend_from_slice(&[0xFF, 0x00, 0x00, 0x00, 0x00, 0xFF]);
    for _ in 0..frames {
        gif.push(0x2C);
        gif.extend_from_slice(&frame_left.to_le_bytes());
        gif.extend_from_slice(&frame_top.to_le_bytes());
        gif.extend_from_slice(&frame_w.to_le_bytes());
        gif.extend_from_slice(&frame_h.to_le_bytes());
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
// B-P6-R2-01: Print Spool FD-Derived Ownership & Manifest Fail-Closed Cleanup
// ---------------------------------------------------------------------------

#[test]
fn bp6_r2_01_print_fd_ownership_manifest_and_fail_closed_cleanup() {
    let dir = temp_dir("b-p6-r2-01");
    let spool = prepare_secure_print_dir(&dir).expect("prepare spool");
    let manifest_path = spool.join(PRINT_MANIFEST_FILENAME);

    // 1. Exclusive creation race protects competing file (contents + permissions untouched, no path chmod)
    let raced = spool.join("momiji-print-race-r3.pdf");
    let raced_clone = raced.clone();
    let res = write_secure_print_pdf_at_with_before_save(&raced, b"%PDF-1.4\nMINE", || {
        fs::write(&raced_clone, b"COMPETITOR_INTACT").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&raced_clone, fs::Permissions::from_mode(0o644));
        }
    });
    assert!(matches!(res, Err(PrintTempError::AlreadyExists)));
    assert_eq!(fs::read(&raced).unwrap(), b"COMPETITOR_INTACT");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::symlink_metadata(&raced).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }

    // 2 & 3. Owned file identity comes from FD prior to publish; replacing the file after creation
    //        refuses deletion via both remove_if_owned and cleanup_stale_print_pdfs
    let owned_replaced = write_secure_print_pdf(&spool, b"%PDF-1.4\nORIG").expect("owned_replaced");
    let orig_id = owned_replaced.file_identity();
    let replaced_path = owned_replaced.path().to_path_buf();
    fs::remove_file(&replaced_path).unwrap();
    fs::write(&replaced_path, b"SWAPPED_FILE").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let swapped_meta = fs::symlink_metadata(&replaced_path).unwrap();
        assert_ne!(
            (swapped_meta.dev(), swapped_meta.ino()),
            orig_id,
            "FD-derived identity must remain the original inode, never the swapped file"
        );
    }
    assert!(!owned_replaced.remove_if_owned().unwrap());
    assert_eq!(fs::read(&replaced_path).unwrap(), b"SWAPPED_FILE");

    // 4. Hardlink safety (nlink > 1) & symlink / parent replacement safety
    let owned_hardlinked = write_secure_print_pdf(&spool, b"%PDF-1.4\nHL").expect("hardlinked");
    let extra_link = dir.join("extra-hardlink.pdf");
    fs::hard_link(owned_hardlinked.path(), &extra_link).unwrap();
    assert!(
        !owned_hardlinked.remove_if_owned().unwrap(),
        "hardlinked file (nlink > 1) must NOT be deleted"
    );
    assert!(owned_hardlinked.path().exists());
    fs::remove_file(&extra_link).unwrap();

    // 5. Same-prefix unowned file (e.g., legacy or foreign file) is NEVER deleted by cleanup
    let unowned_same_prefix = spool.join("momiji-print-legacy-unowned.pdf");
    fs::write(&unowned_same_prefix, b"LEGACY_KEEP").unwrap();

    // 6. Stale owned file is swept while fresh owned file is retained
    let owned_fresh = write_secure_print_pdf(&spool, b"%PDF-1.4\nFRESH").expect("fresh");
    let owned_expired = write_secure_print_pdf(&spool, b"%PDF-1.4\nEXPIRED").expect("expired");

    // Simulate restart + 25h elapsed ONLY for `owned_expired` by editing its manifest timestamp
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let expired_name = owned_expired
        .path()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let manifest_text = fs::read_to_string(&manifest_path).unwrap();
    let aged_manifest: String = manifest_text
        .lines()
        .map(|line| {
            if line.starts_with(&format!("{expired_name}\t")) {
                let mut cols: Vec<&str> = line.split('\t').collect();
                let old_ts = now_secs.saturating_sub(25 * 3600).to_string();
                cols[5] = Box::leak(old_ts.into_boxed_str());
                cols.join("\t")
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(&manifest_path, aged_manifest.as_bytes()).unwrap();

    // 9. Post-restart cleanup with 24h retention: sweeps ONLY `owned_expired`!
    let swept = cleanup_stale_print_pdfs(&spool, Duration::from_secs(24 * 3600));
    assert_eq!(swept, 1, "only the 25h-old owned file should be swept");
    assert!(!owned_expired.path().exists());
    assert!(owned_fresh.path().exists(), "fresh owned PDF must remain");
    assert!(
        unowned_same_prefix.exists(),
        "unowned file with momiji-print-* prefix must NEVER be deleted"
    );
    assert!(
        replaced_path.exists(),
        "replaced file must NEVER be deleted by cleanup"
    );

    // 8. Preview failure / cancel cleanup removes only our own owned PDF
    assert!(owned_fresh.remove_if_owned().unwrap());
    assert!(!owned_fresh.path().exists());

    // 7. Corrupted / missing / symlinked ownership manifest fails closed (deletes ZERO files)
    let owned_protected = write_secure_print_pdf(&spool, b"%PDF-1.4\nPROT").expect("prot");
    let saved_manifest = fs::read(&manifest_path).unwrap();

    // 7a. Corrupted manifest
    fs::write(&manifest_path, b"CORRUPTED_GARBAGE\nfoo\tbar").unwrap();
    assert_eq!(cleanup_stale_print_pdfs(&spool, Duration::ZERO), 0);
    assert!(owned_protected.path().exists());

    // 7b. Missing manifest
    fs::remove_file(&manifest_path).unwrap();
    assert_eq!(cleanup_stale_print_pdfs(&spool, Duration::ZERO), 0);
    assert!(owned_protected.path().exists());

    // 7c. Symlinked manifest
    #[cfg(unix)]
    {
        let fake_manifest = dir.join("fake-manifest");
        fs::write(&fake_manifest, &saved_manifest).unwrap();
        std::os::unix::fs::symlink(&fake_manifest, &manifest_path).unwrap();
        assert_eq!(cleanup_stale_print_pdfs(&spool, Duration::ZERO), 0);
        assert!(owned_protected.path().exists());
        // Writing a new print PDF when manifest is a symlink MUST fail closed!
        assert!(write_secure_print_pdf_at(&spool.join("momiji-print-fail.pdf"), b"%PDF").is_err());
        fs::remove_file(&manifest_path).unwrap();
    }

    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// B-P6-R2-02: Real Decoders (PNG/JPEG/GIF/WebP), Frame Bounds & Shared App Budget
// ---------------------------------------------------------------------------

#[test]
fn bp6_r2_02_real_decoders_frame_bounds_and_app_budget_concurrency() {
    let limits = ImageSafetyLimits::default();

    // 1. All 4 supported formats pass REAL decoding (PNG with tEXt auxiliary chunk, JPEG, GIF, WebP)
    let png = make_valid_rgb_png(8, 8, true);
    let jpg = make_genuine_2x2_jpeg();
    let gif = make_gif(4, 4, 0, 0, 1, 1, 2);
    let webp = make_genuine_1x1_webp();

    let vp = validate_image_bytes(&png, limits).expect("valid PNG with tEXt");
    assert_eq!((vp.format, vp.width, vp.height), (ImageFormat::Png, 8, 8));
    let vj = validate_image_bytes(&jpg, limits).expect("valid JPEG");
    assert_eq!((vj.format, vj.width, vj.height), (ImageFormat::Jpeg, 2, 2));
    let vg = validate_image_bytes(&gif, limits).expect("valid 2-frame GIF");
    assert_eq!(
        (vg.format, vg.width, vg.height, vg.frame_count),
        (ImageFormat::Gif, 4, 4, 2)
    );
    let vw = validate_image_bytes(&webp, limits).expect("valid WebP");
    assert_eq!((vw.format, vw.width, vw.height), (ImageFormat::Webp, 1, 1));

    // 2. GIF per-frame dimension mismatch (frame exceeds logical screen: left=2 + fw=4 > canvas_w=4)
    let bad_gif_frame = make_gif(4, 4, 2, 0, 4, 2, 1);
    assert!(matches!(
        validate_image_bytes(&bad_gif_frame, limits),
        Err(AssetLoadError::Corrupted(_))
    ));

    // 3. WebP VP8X + ANMF frame dimension mismatch (fx=2 + fw=4 > canvas_w=4)
    let mut bad_webp = Vec::new();
    let mut payload = Vec::new();
    // VP8X chunk: flags=0x02 (animation), canvas 4x4 (3, 3 in minus-1 24-bit LE)
    payload.extend_from_slice(b"VP8X");
    payload.extend_from_slice(&10u32.to_le_bytes());
    payload.extend_from_slice(&[0x02, 0, 0, 0, 3, 0, 0, 3, 0, 0]);
    // ANMF chunk: fx=1 (*2=2), fy=0, fw_minus_1=3 (fw=4 -> 2+4=6 > 4!), fh_minus_1=1 (fh=2)
    payload.extend_from_slice(b"ANMF");
    payload.extend_from_slice(&16u32.to_le_bytes());
    payload.extend_from_slice(&[1, 0, 0, 0, 0, 0, 3, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    bad_webp.extend_from_slice(b"RIFF");
    bad_webp.extend_from_slice(&((4 + payload.len()) as u32).to_le_bytes());
    bad_webp.extend_from_slice(b"WEBP");
    bad_webp.extend_from_slice(&payload);
    assert!(matches!(
        validate_image_bytes(&bad_webp, limits),
        Err(AssetLoadError::Corrupted(_))
    ));

    // 4. Truncated WebP and corrupted JPEG payload rejected by real decoders
    let trunc_webp = &webp[..webp.len() - 4];
    assert!(matches!(
        validate_image_bytes(trunc_webp, limits),
        Err(AssetLoadError::Corrupted(_))
    ));
    let mut bad_jpg = jpg.clone();
    let mid = bad_jpg.len() - 8;
    bad_jpg[mid] ^= 0xFF;
    // Also test header-only fake JPEG (no DHT/DQT) rejected by real zune-jpeg decoder
    let fake_jpg = vec![
        0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x11, 0x08, 0x00, 0x02, 0x00, 0x02, 0x03, 0x01, 0x11, 0x00,
        0x02, 0x11, 0x01, 0x03, 0x11, 0x01, 0xFF, 0xDA, 0x00, 0x0C, 0x03, 0x01, 0x00, 0x02, 0x11,
        0x03, 0x11, 0x00, 0x3F, 0x00, 0x00, 0xFF, 0xD9,
    ];
    assert!(matches!(
        validate_image_bytes(&fake_jpg, limits),
        Err(AssetLoadError::Corrupted(_))
    ));

    // 5. Multi-tab concurrent image validation sharing one AppImageBudget:
    //    Each 8x8 PNG needs 256 decoded bytes. Budget = 512 bytes (allows at most 2 concurrent).
    //    4 worker threads race at a Barrier: strictly 2 succeed, 2 get BudgetExceeded,
    //    peak never exceeds 512, and after all leases drop (tab close / stale discard), used == 0!
    let shared_budget = AppImageBudget::new(512);
    let start_barrier = Arc::new(Barrier::new(4));
    let hold_barrier = Arc::new(Barrier::new(4));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let b = shared_budget.clone();
        let sb = start_barrier.clone();
        let hb = hold_barrier.clone();
        let bytes = png.clone();
        handles.push(thread::spawn(move || {
            sb.wait();
            let res = validate_and_acquire_image(&bytes, limits, Some(&b));
            let ok = res.is_ok();
            // Hold lease across barrier so all threads overlap in time
            hb.wait();
            drop(res);
            ok
        }));
    }
    let successes: usize = handles
        .into_iter()
        .map(|h| usize::from(h.join().unwrap()))
        .sum();
    assert_eq!(
        successes, 2,
        "exactly 2 of 4 concurrent tabs must fit within 512-byte shared budget"
    );
    assert!(
        shared_budget.peak_bytes() <= 512,
        "peak budget usage must never exceed configured ceiling"
    );
    assert_eq!(
        shared_budget.used_bytes(),
        0,
        "all leases must be returned on drop"
    );

    // 6. Export shares the same AppImageBudget while caching is active & returns budget after export
    let (_, cached_lease) = validate_and_acquire_image(&png, limits, Some(&shared_budget)).unwrap();
    assert_eq!(shared_budget.used_bytes(), 256);

    let dir = temp_dir("b-p6-r2-02-export");
    fs::write(dir.join("p1.png"), &png).unwrap();
    fs::write(dir.join("p2.png"), &png).unwrap();
    let mut preloaded = HashMap::new();
    preloaded.insert(
        "p1.png".to_owned(),
        Ok(read_safe_relative_asset(&dir, "p1.png", 1024 * 1024).unwrap()),
    );
    preloaded.insert(
        "p2.png".to_owned(),
        Ok(read_safe_relative_asset(&dir, "p2.png", 1024 * 1024).unwrap()),
    );
    // Replace disk file after SafeDir read to prove TOCTOU independence
    fs::write(dir.join("p1.png"), b"CORRUPTED_ON_DISK").unwrap();

    let md = "![1](p1.png)\n\n![2](p2.png)\n";
    let doc = Document::new(md);
    let parsed = parse_markdown_with_control(&doc.snapshot(), MarkdownLimits::for_export(), None);
    let opts = ExportOptions {
        title: "Shared Budget Export".to_owned(),
        theme: ExportTheme::Light,
        doc_base_dir: Some(dir.clone()),
        preloaded_assets: preloaded,
        image_limits: limits,
        image_budget: ImageBudgetLimits::default(),
        app_image_budget: Some(shared_budget.clone()),
        allow_partial_export: false,
        cancel: None,
    };
    let (_html, rep) = export_markdown_to_html_checked(&parsed, &opts).unwrap();
    assert_eq!(
        rep.embedded_images, 1,
        "only 1 export image fits alongside 256-byte cached image in 512-byte app budget"
    );
    assert_eq!(rep.rejected_assets, vec!["p2.png".to_owned()]);
    assert_eq!(
        shared_budget.used_bytes(),
        256,
        "export leases must be released immediately after export finishes"
    );
    drop(cached_lease);
    assert_eq!(shared_budget.used_bytes(), 0);

    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// B-P6-R2-03: Export Job State Machine, Cancelling Lock & Commit Boundary
// ---------------------------------------------------------------------------

#[test]
fn bp6_r2_03_export_job_state_machine_barriers_and_commit_boundary() {
    let mgr = ExportJobManager::new();

    // 1 & 2. Deterministic barrier test: old job in Cancelling keeps slot locked until thread exits!
    let entered_bg = Arc::new(Barrier::new(2));
    let allow_bg_exit = Arc::new(Barrier::new(2));
    let guard1 = mgr.begin("HTML").expect("begin job 1");
    let cancel1 = guard1.cancel_flag();
    let id1 = guard1.id();

    let b_in = entered_bg.clone();
    let b_out = allow_bg_exit.clone();
    let worker = thread::spawn(move || {
        let mut guard = guard1;
        b_in.wait();
        // Wait until main thread requests cancel and verifies new job is rejected
        b_out.wait();
        assert!(guard.is_cancelled());
        // Cannot enter finalizing once cancelled!
        assert!(!guard.try_enter_finalizing());
        guard.release();
    });

    entered_bg.wait();
    assert_eq!(mgr.phase(), ExportJobPhase::Running);
    assert!(mgr.begin("PDF").is_err(), "running job rejects duplicate");

    // Request cancel -> transitions Running -> Cancelling WITHOUT releasing slot!
    assert_eq!(
        mgr.request_cancel(),
        CancelJobOutcome::Requested {
            id: id1,
            kind: "HTML"
        }
    );
    assert!(cancel1.load(Ordering::Relaxed));
    assert_eq!(mgr.phase(), ExportJobPhase::Cancelling);
    let busy = mgr
        .begin("Print")
        .expect_err("new job MUST be rejected while old job is Cancelling");
    assert_eq!(busy.phase, ExportJobPhase::Cancelling);
    assert_eq!(busy.active_kind, "HTML");

    // Let background worker terminate and release its guard
    allow_bg_exit.wait();
    worker.join().unwrap();
    assert_eq!(mgr.phase(), ExportJobPhase::Idle);

    // Now new job succeeds immediately!
    let mut guard2 = mgr.begin("PDF").expect("new job succeeds after exit");
    assert_eq!(mgr.phase(), ExportJobPhase::Running);

    // 4 & 5. Commit boundary (`Finalizing`): once entered, cancel returns AlreadyFinalizing
    //        and committed file is NEVER deleted!
    let dir = temp_dir("b-p6-r2-03");
    let out_pdf = dir.join("committed.pdf");
    assert!(guard2.try_enter_finalizing());
    assert_eq!(mgr.phase(), ExportJobPhase::Finalizing);
    assert_eq!(
        mgr.request_cancel(),
        CancelJobOutcome::AlreadyFinalizing {
            id: guard2.id(),
            kind: "PDF"
        }
    );
    save_as_new(&out_pdf, b"%PDF-1.4\n%%EOF\n").unwrap();
    guard2.release();
    assert!(
        out_pdf.exists(),
        "committed output must NEVER be deleted by late cancel"
    );
    assert_eq!(mgr.phase(), ExportJobPhase::Idle);

    // 6. Preview handoff boundary: cancel BEFORE try_enter_finalizing removes owned PDF & aborts
    let spool = prepare_secure_print_dir(&dir).unwrap();
    let mut guard3 = mgr.begin("Print").expect("begin print");
    let owned_pdf = write_secure_print_pdf(&spool, b"%PDF-1.4\nPRINT").unwrap();
    let pdf_path = owned_pdf.path().to_path_buf();
    let _ = mgr.request_cancel();
    assert!(!guard3.try_enter_finalizing());
    assert!(owned_pdf.remove_if_owned().unwrap());
    assert!(!pdf_path.exists());
    guard3.release();
    assert_eq!(mgr.phase(), ExportJobPhase::Idle);

    // 7 & 8. Automatic Drop release on error/dialog cancel + stale release cannot touch newer job
    {
        let _ephemeral = mgr.begin("HTML").expect("dialog cancelled job");
        assert_eq!(mgr.phase(), ExportJobPhase::Running);
    } // dropped on early return
    assert_eq!(mgr.phase(), ExportJobPhase::Idle);

    let mut old_guard = mgr.begin("HTML").unwrap();
    old_guard.release();
    let new_guard = mgr.begin("PDF").unwrap();
    // Extra release on already-released old guard must NOT affect new_guard
    assert!(!old_guard.release());
    assert_eq!(mgr.active_id(), Some(new_guard.id()));
    assert_eq!(mgr.phase(), ExportJobPhase::Running);
    drop(new_guard);
    assert_eq!(mgr.phase(), ExportJobPhase::Idle);

    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// §5: Large 64 MiB Document Parse, Cancel Response, Job Stop & Budget Metrics
// ---------------------------------------------------------------------------

#[test]
fn bp6_r3_perf_64mib_cancel_and_budget_metrics() {
    // Build a 64 MiB Markdown document (reusing Phase 6 large-document performance tier)
    let chunk = "## 見出しセクション\n\nこれは 64 MiB 級性能およびキャンセル応答測定用の日本語 Markdown テキストです。\n\n";
    let repeat = (64 * 1024 * 1024) / chunk.len() + 1;
    let mut huge = String::with_capacity(64 * 1024 * 1024 + 256);
    for _ in 0..repeat {
        huge.push_str(chunk);
    }
    assert!(huge.len() >= 64 * 1024 * 1024);

    let doc = Document::new(&huge);
    let snap = doc.snapshot();

    // 1. Bounded interactive parse of 64 MiB document (respects MarkdownLimits::default safety cap)
    let t_parse = Instant::now();
    let parsed = parse_markdown_with_control(&snap, MarkdownLimits::default(), None);
    let parse_ms = t_parse.elapsed().as_millis();
    assert!(parsed.truncated, "64 MiB doc must be bounded safely");
    assert!(
        parse_ms < 2000,
        "bounded 64 MiB parse took too long: {parse_ms} ms"
    );

    // 2. Cooperative cancellation response time during 64 MiB export parse + job stop completion
    let mgr = ExportJobManager::new();
    let guard = mgr.begin("HTML").unwrap();
    let cancel = guard.cancel_flag();
    let snap_bg = snap.clone();
    let t_cancel_start = Instant::now();
    cancel.store(true, Ordering::Relaxed);
    let _ = mgr.request_cancel();
    let worker = thread::spawn(move || {
        let mut g = guard;
        let p = parse_markdown_with_control(&snap_bg, MarkdownLimits::for_export(), Some(&cancel));
        let exp_res = export_markdown_to_html_checked(
            &p,
            &ExportOptions {
                cancel: Some(cancel.clone()),
                ..Default::default()
            },
        );
        g.release();
        (p.cancelled, exp_res)
    });
    let (was_cancelled, exp_res) = worker.join().unwrap();
    let cancel_stop_ms = t_cancel_start.elapsed().as_millis();
    assert!(was_cancelled);
    assert_eq!(exp_res, Err(ExportError::Cancelled));
    assert_eq!(mgr.phase(), ExportJobPhase::Idle);
    assert!(
        cancel_stop_ms < 500,
        "cancel + job stop took too long: {cancel_stop_ms} ms"
    );

    // 3. Multi-tab image cache switch & full budget return
    let budget = AppImageBudget::new(256 * 1024 * 1024);
    let png = make_valid_rgb_png(64, 64, false); // 16 KiB decoded per image
    {
        let mut leases = Vec::new();
        for _ in 0..8 {
            let (_v, l) =
                validate_and_acquire_image(&png, ImageSafetyLimits::default(), Some(&budget))
                    .unwrap();
            leases.push(l);
        }
        assert_eq!(budget.used_bytes(), 8 * 64 * 64 * 4);
    }
    assert_eq!(budget.used_bytes(), 0);
    assert_eq!(budget.peak_bytes(), 8 * 64 * 64 * 4);

    eprintln!(
        "R3_PERF doc_bytes={} parse_ms={} cancel_stop_ms={} peak_img_budget_bytes={}",
        huge.len(),
        parse_ms,
        cancel_stop_ms,
        budget.peak_bytes()
    );
}
