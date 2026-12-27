// SPDX-License-Identifier: Apache-2.0

//! Phase 6-R2 deterministic security, race-safety, decompression-bomb,
//! truncation-completeness, and cancellation tests (B-P6-R1-01 through B-P6-R1-04).

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use momiji_core::Document;
use momiji_core::markdown::{MarkdownLimits, parse_markdown_with_control};
use momiji_core::markdown_export::{
    AssetLoadError, ExportError, ExportOptions, ExportTheme, ImageBudgetLimits, ImageFormat,
    ImageSafetyLimits, export_markdown_to_html_checked, export_markdown_to_pdf_checked,
    validate_image_bytes,
};
use momiji_storage::{
    PrintTempError, cleanup_stale_print_pdfs, prepare_secure_print_dir, read_safe_relative_asset,
    save_as_new, write_secure_print_pdf, write_secure_print_pdf_at_with_before_save,
};

fn temp_dir(label: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let root = std::env::var_os("MOMIJI_EXTERNAL_TMP")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = root.join(format!(
        "momiji-p6-r2-{label}-{}-{}",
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

fn make_valid_rgb_png(width: u32, height: u32) -> Vec<u8> {
    let row_len = 1 + (width as usize) * 3;
    let mut raw = vec![0u8; row_len * (height as usize)];
    for y in 0..(height as usize) {
        let row_start = y * row_len;
        raw[row_start] = 0; // filter None
        for x in 0..(width as usize) {
            raw[row_start + 1 + x * 3] = 40;
            raw[row_start + 1 + x * 3 + 1] = 120;
            raw[row_start + 1 + x * 3 + 2] = 200;
        }
    }
    let zlib = zlib_stored(&raw);
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    push_png_chunk(&mut png, b"IHDR", &ihdr);
    push_png_chunk(&mut png, b"IDAT", &zlib);
    push_png_chunk(&mut png, b"IEND", &[]);
    png
}

/// Builds a PNG whose IHDR claims 1x1 RGB (4 bytes raw) but whose valid zlib IDAT
/// inflates to `payload_bytes` (decompression bomb disguised under small dimensions).
fn make_small_header_png_bomb(payload_bytes: usize) -> Vec<u8> {
    let huge_raw = vec![0u8; payload_bytes];
    let zlib = zlib_stored(&huge_raw);
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&1u32.to_be_bytes());
    ihdr.extend_from_slice(&1u32.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    push_png_chunk(&mut png, b"IHDR", &ihdr);
    push_png_chunk(&mut png, b"IDAT", &zlib);
    push_png_chunk(&mut png, b"IEND", &[]);
    png
}

fn make_gif_with_frames(width: u16, height: u16, frames: u32, with_trailer: bool) -> Vec<u8> {
    let mut gif = b"GIF89a".to_vec();
    gif.extend_from_slice(&width.to_le_bytes());
    gif.extend_from_slice(&height.to_le_bytes());
    gif.push(0x80); // GCT flag=1, 2 entries (6 bytes)
    gif.push(0x00); // bg
    gif.push(0x00); // aspect
    gif.extend_from_slice(&[0xFF, 0x00, 0x00, 0x00, 0x00, 0xFF]); // 2-color GCT
    for _ in 0..frames {
        gif.push(0x2C); // Image Descriptor
        gif.extend_from_slice(&0u16.to_le_bytes()); // left
        gif.extend_from_slice(&0u16.to_le_bytes()); // top
        gif.extend_from_slice(&1u16.to_le_bytes()); // frame width=1 (fits within canvas)
        gif.extend_from_slice(&1u16.to_le_bytes()); // frame height=1 (fits within canvas)
        gif.push(0x00); // no LCT
        gif.push(0x02); // LZW min code size
        gif.push(0x02); // sub-block len=2
        gif.extend_from_slice(&[0x44, 0x01]); // valid LZW for 1x1 pixel (clear=4, px=0, eoi=5)
        gif.push(0x00); // block terminator
    }
    if with_trailer {
        gif.push(0x3B);
    }
    gif
}

// ---------------------------------------------------------------------------
// B-P6-R1-01: Print Spool Race Safety & Inode Ownership
// ---------------------------------------------------------------------------

#[test]
fn bp6_r1_01_print_race_preserves_competing_file_and_inode_ownership() {
    let dir = temp_dir("print-race");
    let spool = prepare_secure_print_dir(&dir).expect("create secure spool dir");

    // 1. Deterministic race: competing file appears right before exclusive save_as_new.
    //    `write_secure_print_pdf_at_with_before_save` MUST fail with AlreadyExists
    //    and MUST NOT delete, overwrite, or chmod the competing file!
    let raced_target = spool.join("momiji-print-raced.pdf");
    let raced_clone = raced_target.clone();
    let res = write_secure_print_pdf_at_with_before_save(&raced_target, b"%PDF-1.4\nMINE", || {
        fs::write(&raced_clone, b"COMPETING_OWNER_DATA").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&raced_clone, fs::Permissions::from_mode(0o644));
        }
    });
    assert!(
        matches!(res, Err(PrintTempError::AlreadyExists)),
        "race must fail with AlreadyExists, got: {res:?}"
    );
    assert!(
        raced_target.exists(),
        "competing file MUST NOT be deleted on exclusive creation failure"
    );
    assert_eq!(
        fs::read(&raced_target).unwrap(),
        b"COMPETING_OWNER_DATA",
        "competing file contents MUST remain intact"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::symlink_metadata(&raced_target)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o644,
            "competing file permissions MUST NOT be modified"
        );
    }

    // 2. OwnedPrintPdf::remove_if_owned deletes our own file...
    let owned1 = write_secure_print_pdf(&spool, b"%PDF-1.4\nOWN1").expect("owned 1");
    let owned1_path = owned1.path().to_path_buf();
    assert!(owned1_path.exists());
    assert!(owned1.remove_if_owned().expect("remove owned1"));
    assert!(!owned1_path.exists());

    // 3. ...but if the path is replaced by a different file (different inode),
    //    remove_if_owned MUST refuse to delete the competing replacement!
    let owned2 = write_secure_print_pdf(&spool, b"%PDF-1.4\nOWN2").expect("owned 2");
    let owned2_path = owned2.path().to_path_buf();
    fs::remove_file(&owned2_path).unwrap();
    fs::write(&owned2_path, b"REPLACED_BY_COMPETITOR").unwrap();
    let removed = owned2.remove_if_owned().expect("ownership check");
    assert!(
        !removed,
        "remove_if_owned must NOT remove a file with a different inode"
    );
    assert_eq!(
        fs::read(&owned2_path).unwrap(),
        b"REPLACED_BY_COMPETITOR",
        "competitor replacement must stay untouched"
    );

    // 4. Fresh files are NOT removed by age-based cleanup (24h retention)
    let owned3 = write_secure_print_pdf(&spool, b"%PDF-1.4\nFRESH").expect("owned 3");
    let swept = cleanup_stale_print_pdfs(&spool, Duration::from_secs(24 * 3600));
    assert_eq!(
        swept, 0,
        "fresh print PDFs must remain available for Preview"
    );
    assert!(owned3.path().exists());

    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// B-P6-R1-02: Real Decompression Bomb, Truncation, Animation, Budget & TOCTOU
// ---------------------------------------------------------------------------

#[test]
fn bp6_r1_02_real_image_decode_bombs_truncation_animation_and_budget_limits() {
    let limits = ImageSafetyLimits::default();

    // 1. Valid 4x4 PNG passes real zlib decompression verification
    let valid_png = make_valid_rgb_png(4, 4);
    let v = validate_image_bytes(&valid_png, limits).expect("valid 4x4 PNG must pass");
    assert_eq!(v.format, ImageFormat::Png);
    assert_eq!(v.width, 4);
    assert_eq!(v.height, 4);
    assert_eq!(v.decoded_bytes, 4 * 4 * 4);

    // 2. Small-header PNG decompression bomb (1x1 IHDR, 256 KiB inflated payload) MUST be rejected!
    let bomb_png = make_small_header_png_bomb(256 * 1024);
    assert!(
        matches!(
            validate_image_bytes(&bomb_png, limits),
            Err(AssetLoadError::TooLarge)
        ),
        "small-header PNG decompression bomb must be rejected as TooLarge"
    );

    // 3. Corrupted zlib stream in PNG MUST be rejected
    let mut bad_zlib_png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&1u32.to_be_bytes());
    ihdr.extend_from_slice(&1u32.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    push_png_chunk(&mut bad_zlib_png, b"IHDR", &ihdr);
    push_png_chunk(&mut bad_zlib_png, b"IDAT", &[0x78, 0x9C, 0xFF, 0xFF, 0xFF]);
    push_png_chunk(&mut bad_zlib_png, b"IEND", &[]);
    assert!(matches!(
        validate_image_bytes(&bad_zlib_png, limits),
        Err(AssetLoadError::Corrupted(_))
    ));

    // 4. Truncated JPEG (missing EOI) MUST be rejected
    let truncated_jpg = vec![
        0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x11, 0x08, 0x00, 0x02, 0x00, 0x02, 0x03, 0x01, 0x11, 0x00,
        0x02, 0x11, 0x01, 0x03, 0x11, 0x01, 0xFF, 0xDA, 0x00, 0x0C, 0x03, 0x01, 0x00, 0x02, 0x11,
        0x03, 0x11, 0x00, 0x3F, 0x00, 0x00, // NO 0xFF 0xD9 EOI!
    ];
    assert!(matches!(
        validate_image_bytes(&truncated_jpg, limits),
        Err(AssetLoadError::Corrupted(_))
    ));

    // 5. GIF animation frame-count ceiling & truncation checks
    let gif_limits = ImageSafetyLimits {
        max_frames: 4,
        ..limits
    };
    let ok_gif = make_gif_with_frames(8, 8, 4, true);
    let gv = validate_image_bytes(&ok_gif, gif_limits).expect("4-frame GIF at exact limit");
    assert_eq!(gv.frame_count, 4);
    assert_eq!(gv.decoded_bytes, 8 * 8 * 4 * 4);

    let too_many_frames_gif = make_gif_with_frames(8, 8, 5, true);
    assert!(matches!(
        validate_image_bytes(&too_many_frames_gif, gif_limits),
        Err(AssetLoadError::TooLarge)
    ));

    let truncated_gif = make_gif_with_frames(8, 8, 1, false);
    assert!(matches!(
        validate_image_bytes(&truncated_gif, gif_limits),
        Err(AssetLoadError::Corrupted(_))
    ));

    // 6. Per-document cumulative ImageBudgetLimits (image count & decoded bytes)
    let dir = temp_dir("img-budget");
    let png_a = make_valid_rgb_png(8, 8); // decoded = 256 bytes
    let png_b = make_valid_rgb_png(8, 8); // decoded = 256 bytes
    let png_c = make_valid_rgb_png(8, 8); // 3rd image exceeds max_images_per_doc = 2
    fs::write(dir.join("a.png"), &png_a).unwrap();
    fs::write(dir.join("b.png"), &png_b).unwrap();
    fs::write(dir.join("c.png"), &png_c).unwrap();

    // Load via SafeDir ONCE, then mutate disk file to verify TOCTOU independence
    let mut preloaded = HashMap::new();
    for name in ["a.png", "b.png", "c.png"] {
        let bytes = read_safe_relative_asset(&dir, name, 1024 * 1024).unwrap();
        preloaded.insert(name.to_owned(), Ok(bytes));
    }
    fs::write(dir.join("a.png"), b"CORRUPTED_AFTER_LOAD").unwrap();

    let md = "![a](a.png)\n\n![b](b.png)\n\n![c](c.png)\n";
    let doc = Document::new(md);
    let parsed = parse_markdown_with_control(&doc.snapshot(), MarkdownLimits::for_export(), None);
    let opts = ExportOptions {
        title: "Budget Test".to_owned(),
        theme: ExportTheme::Light,
        doc_base_dir: Some(dir.clone()),
        preloaded_assets: preloaded,
        image_limits: limits,
        image_budget: ImageBudgetLimits {
            max_images_per_doc: 2,
            max_total_compressed_bytes: 1024 * 1024,
            max_total_decoded_bytes: 512,
            max_app_decoded_bytes: 1024,
        },
        allow_partial_export: false,
        cancel: None,
        app_image_budget: None,
    };

    let (html, hrep) = export_markdown_to_html_checked(&parsed, &opts).unwrap();
    assert_eq!(hrep.embedded_images, 2, "a.png and b.png fit budget");
    assert_eq!(
        hrep.rejected_assets,
        vec!["c.png".to_owned()],
        "c.png must be rejected by cumulative budget"
    );
    assert!(html.contains("data:image/png;base64,"));

    let (pdf, prep) = export_markdown_to_pdf_checked(&parsed, &opts).unwrap();
    assert!(pdf.starts_with(b"%PDF-1.4\n"));
    assert_eq!(prep.embedded_images, 2);
    assert_eq!(prep.pdf_images, 2);
    assert_eq!(prep.rejected_assets, vec!["c.png".to_owned()]);

    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// B-P6-R1-03: Fail-Closed Complete Export for ALL Partial Truncation Paths
// ---------------------------------------------------------------------------

#[test]
fn bp6_r1_03_partial_truncation_fail_closed_html_and_pdf() {
    let base_limits = MarkdownLimits {
        max_source_bytes: 1024 * 1024,
        max_blocks: 1000,
        max_code_block_bytes: 64,
        max_table_rows: 3,
        max_table_cols: 3,
        max_nesting_depth: 3,
        ..MarkdownLimits::default()
    };

    // Case A: Code block exceeds max_code_block_bytes while whole doc is tiny (doc.truncated == false)
    let code_over = format!("```rust\n{}\n```\n", "x".repeat(120));
    let doc_a = Document::new(&code_over);
    let parsed_a = parse_markdown_with_control(&doc_a.snapshot(), base_limits, None);
    assert!(!parsed_a.truncated, "whole-doc limit not hit");
    assert!(
        parsed_a.has_any_truncation().is_some(),
        "code block truncation must be detected"
    );

    // Case B: Table rows exceed max_table_rows
    let table_rows_over = "| A | B |\n| - | - |\n| 1 | 2 |\n| 3 | 4 |\n| 5 | 6 |\n| 7 | 8 |\n";
    let doc_b = Document::new(table_rows_over);
    let parsed_b = parse_markdown_with_control(&doc_b.snapshot(), base_limits, None);
    assert!(!parsed_b.truncated);
    assert!(
        parsed_b.has_any_truncation().is_some(),
        "table row truncation must be detected"
    );

    // Case C: Table columns exceed max_table_cols
    let table_cols_over = "| C1 | C2 | C3 | C4 |\n| - | - | - | - |\n| 1 | 2 | 3 | 4 |\n";
    let doc_c = Document::new(table_cols_over);
    let parsed_c = parse_markdown_with_control(&doc_c.snapshot(), base_limits, None);
    assert!(
        parsed_c.has_any_truncation().is_some(),
        "table column truncation must be detected"
    );

    // Case D: Nested code block inside blockquote exceeds max_code_block_bytes
    let nested_over = format!("> ```txt\n> {}\n> ```\n", "z".repeat(120));
    let doc_d = Document::new(&nested_over);
    let parsed_d = parse_markdown_with_control(&doc_d.snapshot(), base_limits, None);
    assert!(!parsed_d.truncated);
    assert!(
        parsed_d.has_any_truncation().is_some(),
        "nested code block truncation must be detected"
    );

    // Case E: Nesting depth exceeds max_nesting_depth
    let deep_quotes = "> > > > > deeply nested\n";
    let doc_e = Document::new(deep_quotes);
    let parsed_e = parse_markdown_with_control(&doc_e.snapshot(), base_limits, None);
    assert!(
        parsed_e.has_any_truncation().is_some(),
        "nesting depth truncation must be detected"
    );

    let opts = ExportOptions::default();
    let dir = temp_dir("partial-trunc");
    let out_html = dir.join("should-not-exist.html");
    let out_pdf = dir.join("should-not-exist.pdf");
    for (name, parsed) in [
        ("code_over", &parsed_a),
        ("table_rows_over", &parsed_b),
        ("table_cols_over", &parsed_c),
        ("nested_over", &parsed_d),
        ("deep_quotes", &parsed_e),
    ] {
        assert!(
            matches!(
                export_markdown_to_html_checked(parsed, &opts),
                Err(ExportError::TruncatedDocument { .. })
            ),
            "{name}: HTML export must refuse partial truncation"
        );
        assert!(
            matches!(
                export_markdown_to_pdf_checked(parsed, &opts),
                Err(ExportError::TruncatedDocument { .. })
            ),
            "{name}: PDF export must refuse partial truncation"
        );
    }
    assert!(!out_html.exists());
    assert!(!out_pdf.exists());

    // Boundary exact match: 3 rows, 3 cols, 64-byte code block -> MUST SUCCEED
    let exact_ok = format!(
        "| C1 | C2 | C3 |\n| - | - | - |\n| 1 | 2 | 3 |\n| 4 | 5 | 6 |\n| 7 | 8 | 9 |\n\n```txt\n{}\n```\n",
        "a".repeat(60)
    );
    let doc_ok = Document::new(&exact_ok);
    let parsed_ok = parse_markdown_with_control(&doc_ok.snapshot(), base_limits, None);
    assert!(
        parsed_ok.has_any_truncation().is_none(),
        "exact boundary within limits must not be marked truncated"
    );
    let (html, _) = export_markdown_to_html_checked(&parsed_ok, &opts).unwrap();
    let (pdf, _) = export_markdown_to_pdf_checked(&parsed_ok, &opts).unwrap();
    save_as_new(&out_html, html.as_bytes()).unwrap();
    save_as_new(&out_pdf, &pdf).unwrap();
    assert!(out_html.exists());
    assert!(out_pdf.exists());

    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// B-P6-R1-04: Export Cooperative Cancellation & Snapshot Isolation
// ---------------------------------------------------------------------------

#[test]
fn bp6_r1_04_export_cancellation_and_snapshot_isolation() {
    let mut doc = Document::new("# 開始時点タイトル\n\n本文スナップショット固定テスト。\n");
    let snap = doc.snapshot();

    // Edit document AFTER snapshot capture: export must reflect start-time snapshot only
    let tx = momiji_core::Transaction {
        edits: vec![momiji_core::Edit {
            range: momiji_core::BytePos(0)..momiji_core::BytePos(snap.byte_len()),
            replacement: "# 後続編集タイトル\n".to_owned(),
        }],
        selections: Some(vec![momiji_core::Selection::caret(momiji_core::BytePos(0))]),
    };
    doc.apply(tx, snap.revision()).unwrap();

    let parsed = parse_markdown_with_control(&snap, MarkdownLimits::for_export(), None);
    let (html, _) = export_markdown_to_html_checked(&parsed, &ExportOptions::default()).unwrap();
    assert!(html.contains("開始時点タイトル"));
    assert!(!html.contains("後続編集タイトル"));

    // Cooperative cancellation stops parse, HTML export, and PDF export immediately
    let cancel = Arc::new(AtomicBool::new(true));
    let cancelled_parse =
        parse_markdown_with_control(&snap, MarkdownLimits::for_export(), Some(&cancel));
    assert!(cancelled_parse.cancelled);

    let cancel_opts = ExportOptions {
        cancel: Some(cancel.clone()),
        ..Default::default()
    };
    assert_eq!(
        export_markdown_to_html_checked(&parsed, &cancel_opts),
        Err(ExportError::Cancelled)
    );
    assert_eq!(
        export_markdown_to_pdf_checked(&parsed, &cancel_opts),
        Err(ExportError::Cancelled)
    );
}

// ---------------------------------------------------------------------------
// §6.1 & §6.7: Real HTML/PDF Output Generation (Light/Dark, Multipage, Images) & Perf
// ---------------------------------------------------------------------------

#[test]
fn bp6_r2_real_export_multipage_themes_and_perf() {
    let dir = std::env::var_os("MOMIJI_RENDER_EVIDENCE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| temp_dir("real-export"));
    fs::create_dir_all(&dir).unwrap();

    // Create a clearly visible 160x60 RGB PNG (gradient banner)
    let png = make_valid_rgb_png(160, 60);
    let mut preloaded = HashMap::new();
    preloaded.insert("banner.png".to_owned(), Ok(png));

    let mut md = String::from(
        "# Momiji Editor Phase 6-R2 実出力検証\n\n\
         日本語本文と **強調**・`inline_code`・実画像・GFM 表・コードブロック・Mermaid 図の実出力テストです。\n\n\
         ![検証バナー](banner.png)\n\n\
         | 項目 | 状態 | 備考 |\n\
         | :--- | :---: | ---: |\n\
         | 日本語組版 | PASS | ヒラギノ / HeiseiKakuGo |\n\
         | 実画像埋め込み | PASS | PNG 160x60 RGB |\n\
         | 複数ページ改ページ | PASS | A4 ページ番号付き |\n\n\
         ```rust\n\
         fn verify_export(ok: bool) -> &'static str {\n\
             if ok { \"PASS\" } else { \"FAIL\" }\n\
         }\n\
         ```\n\n\
         ```mermaid\n\
         flowchart TD\n\
           A[Markdown入力] --> B[安全検証]\n\
           B --> C[HTML/PDF出力]\n\
         ```\n\n",
    );
    // Add enough sections to verify multi-page pagination (>= 2 pages)
    for i in 1..=22 {
        md.push_str(&format!(
            "## セクション {i}\n\nこれは複数ページ改ページ確認用の日本語段落（第 {i} 節）です。PDF 1.4 出力において A4 ページ境界で適切に改ページされることを確認します。\n\n"
        ));
    }

    let t0 = std::time::Instant::now();
    let doc = Document::new(&md);
    let parsed = parse_markdown_with_control(&doc.snapshot(), MarkdownLimits::for_export(), None);
    let parse_ms = t0.elapsed().as_millis();

    let opts_light = ExportOptions {
        title: "Momiji Phase 6-R2 Light".to_owned(),
        theme: ExportTheme::Light,
        doc_base_dir: Some(dir.clone()),
        preloaded_assets: preloaded.clone(),
        image_limits: ImageSafetyLimits::default(),
        image_budget: ImageBudgetLimits::default(),
        allow_partial_export: false,
        cancel: None,
        app_image_budget: None,
    };
    let t_html = std::time::Instant::now();
    let (html_light, hrep) = export_markdown_to_html_checked(&parsed, &opts_light).unwrap();
    let html_ms = t_html.elapsed().as_millis();

    let t_pdf = std::time::Instant::now();
    let (pdf_light, prep_light) = export_markdown_to_pdf_checked(&parsed, &opts_light).unwrap();
    let pdf_ms = t_pdf.elapsed().as_millis();

    let opts_dark = ExportOptions {
        title: "Momiji Phase 6-R2 Dark".to_owned(),
        theme: ExportTheme::Dark,
        ..opts_light
    };
    let (html_dark, _) = export_markdown_to_html_checked(&parsed, &opts_dark).unwrap();
    let (pdf_dark, prep_dark) = export_markdown_to_pdf_checked(&parsed, &opts_dark).unwrap();

    assert_eq!(hrep.embedded_images, 1);
    assert_eq!(prep_light.embedded_images, 1);
    assert_eq!(prep_light.pdf_images, 1);
    assert!(
        prep_light.pdf_pages >= 2,
        "expected >= 2 pages, got {}",
        prep_light.pdf_pages
    );
    assert_eq!(prep_dark.pdf_pages, prep_light.pdf_pages);
    assert!(html_light.contains("color-scheme: light"));
    assert!(html_dark.contains("color-scheme: dark"));
    assert!(parse_ms < 2000 && html_ms < 2000 && pdf_ms < 2000);

    if std::env::var_os("MOMIJI_RENDER_EVIDENCE_DIR").is_some() {
        fs::write(dir.join("sample-light.html"), html_light.as_bytes()).unwrap();
        fs::write(dir.join("sample-dark.html"), html_dark.as_bytes()).unwrap();
        fs::write(dir.join("sample-light.pdf"), &pdf_light).unwrap();
        fs::write(dir.join("sample-dark.pdf"), &pdf_dark).unwrap();
        eprintln!(
            "PERF parse_ms={parse_ms} html_ms={html_ms} pdf_ms={pdf_ms} pages={} pdf_bytes={}",
            prep_light.pdf_pages,
            pdf_light.len()
        );
    } else {
        let _ = fs::remove_dir_all(&dir);
    }
}
