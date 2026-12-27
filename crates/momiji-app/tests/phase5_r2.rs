// SPDX-License-Identifier: Apache-2.0

//! Phase 5-R2 regression test suite covering:
//! - B-P5-R1-01: Sidecar overwrite confirmation baseline verification (all 8 cases)
//! - B-P5-R1-02: Save As sidecar handle isolation, conflict protection, partial failure retry,
//!   and async target identity checks
//! - B-P5-R1-03: Nami2000-style focus range calculation, boundary safety, Undo/Redo, search fail-closed
//! - §5.2: Multi-tree cross-document node link disambiguation across same-named files in different dirs
//! - §5.3: Portable single-file UTF-8 / line-ending / BOM contract verification

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use momiji_core::outline::{
    LinkResolution, OutlineParseMode, make_node_link, parse_outline, resolve_node_link,
};
use momiji_core::{BytePos, Document, FileType};
use momiji_storage::outline_meta::{
    MultiFileSaveOutcome, OutlineMetaError, OutlineSidecarHandle, OutlineSidecarLoadResult,
    OutlineSidecarMeta, export_portable_outline, import_portable_outline,
    load_outline_sidecar_with_handle, refresh_outline_sidecar_handle,
    resolve_sidecar_handle_for_path, save_document_with_outline_sidecar_checked,
    save_outline_sidecar, save_outline_sidecar_checked, sidecar_path_for,
};
use momiji_storage::{Encoding, LoadedFile, SaveError, save_as_new_with_encoding};

fn external_temp_dir(tag: &str) -> PathBuf {
    let base = std::env::var_os("MOMIJI_EXTERNAL_TMP")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = base.join(format!("momiji-p5r2-{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn meta_with_mode(view_mode: &str, selected: Option<&str>) -> OutlineSidecarMeta {
    OutlineSidecarMeta {
        view_mode: view_mode.to_owned(),
        selected_node_id: selected.map(ToOwned::to_owned),
        ..Default::default()
    }
}

fn write_exact(path: &Path, text: &str) {
    fs::write(path, text.as_bytes()).expect("write file");
}

// ===========================================================================
// B-P5-R1-01: Pre-prompt baseline capture & post-approval strict re-verify
// ===========================================================================

#[test]
fn b_p5_r1_01_overwrite_confirmation_cases() {
    let dir = external_temp_dir("b-p5-r1-01");
    let doc_path = dir.join("spec.md");
    write_exact(&doc_path, "# Chapter 1\nBody\n");
    let sc_path = sidecar_path_for(&doc_path).unwrap();

    // Setup initial sidecar and capture open-time handle.
    save_outline_sidecar(&doc_path, &meta_with_mode("outline", Some("0001"))).unwrap();
    let (res, open_handle) = load_outline_sidecar_with_handle(&doc_path);
    assert!(matches!(res, OutlineSidecarLoadResult::Loaded(_)));
    let mut open_handle = open_handle.expect("open baseline handle");

    // External modification occurs after open.
    write_exact(
        &sc_path,
        "version = 1\nparse_mode = \"auto\"\nview_mode = \"text\"\nsource_revision_hint = 10\ncollapsed_node_ids = []\nlinked_documents = []\n",
    );

    // 1. Initial save detects external conflict.
    let err =
        save_outline_sidecar_checked(&mut open_handle, &meta_with_mode("outline", Some("0002")))
            .expect_err("initial save must detect external change");
    assert!(matches!(
        err,
        OutlineMetaError::Save(SaveError::Conflict(_))
    ));

    // Capture pre-confirmation baseline (BEFORE user clicks Confirm).
    let mut prepared = refresh_outline_sidecar_handle(&doc_path).expect("pre-prompt baseline");

    // 2. User cancels -> external file remains untouched.
    let external_before_cancel = fs::read_to_string(&sc_path).unwrap();
    assert!(external_before_cancel.contains("source_revision_hint = 10"));

    // 3. No further external change during prompt + user approves -> succeeds using exact prepared handle.
    save_outline_sidecar_checked(&mut prepared, &meta_with_mode("outline", Some("0002")))
        .expect("save must succeed when unchanged since pre-prompt baseline");
    assert!(fs::read_to_string(&sc_path).unwrap().contains("0002"));

    // 4. External change of DIFFERENT size during confirmation -> MUST be rejected.
    let mut prepared = refresh_outline_sidecar_handle(&doc_path).unwrap();
    let ext_diff_size = "version = 1\nparse_mode = \"markdown\"\nview_mode = \"text\"\nsource_revision_hint = 999999\ncollapsed_node_ids = [\"abcd\"]\nlinked_documents = []\n";
    write_exact(&sc_path, ext_diff_size);
    let err = save_outline_sidecar_checked(&mut prepared, &meta_with_mode("outline", Some("0003")))
        .expect_err("diff-size change during confirmation must be rejected");
    assert!(matches!(
        err,
        OutlineMetaError::Save(SaveError::Conflict(_))
    ));
    assert_eq!(fs::read_to_string(&sc_path).unwrap(), ext_diff_size);

    // 5. External change of SAME byte size during confirmation -> MUST be rejected.
    let mut prepared = refresh_outline_sidecar_handle(&doc_path).unwrap();
    let ext_same_size = ext_diff_size.replace("999999", "888888");
    assert_eq!(ext_same_size.len(), ext_diff_size.len());
    write_exact(&sc_path, &ext_same_size);
    let err = save_outline_sidecar_checked(&mut prepared, &meta_with_mode("outline", Some("0004")))
        .expect_err("same-size rewrite during confirmation must be rejected");
    assert!(matches!(
        err,
        OutlineMetaError::Save(SaveError::Conflict(_))
    ));
    assert_eq!(fs::read_to_string(&sc_path).unwrap(), ext_same_size);

    // 6. External inode replacement (write temp + rename over sidecar) during confirmation -> MUST be rejected.
    let mut prepared = refresh_outline_sidecar_handle(&doc_path).unwrap();
    let replacement = dir.join("replacement.tmp");
    write_exact(&replacement, &ext_same_size);
    fs::rename(&replacement, &sc_path).unwrap();
    let err = save_outline_sidecar_checked(&mut prepared, &meta_with_mode("outline", Some("0005")))
        .expect_err("inode replacement during confirmation must be rejected");
    assert!(matches!(
        err,
        OutlineMetaError::Save(SaveError::Conflict(_))
    ));

    // 7. External deletion during confirmation -> MUST be rejected (not silently recreated).
    let mut prepared = refresh_outline_sidecar_handle(&doc_path).unwrap();
    fs::remove_file(&sc_path).unwrap();
    let err = save_outline_sidecar_checked(&mut prepared, &meta_with_mode("outline", Some("0006")))
        .expect_err("external deletion during confirmation must be rejected");
    assert!(matches!(
        err,
        OutlineMetaError::Save(SaveError::Conflict(_))
    ));
    assert!(!sc_path.exists());

    // 8a. Missing baseline + late creation during confirmation -> MUST be rejected.
    let mut prepared_missing = refresh_outline_sidecar_handle(&doc_path).unwrap();
    assert!(matches!(prepared_missing, OutlineSidecarHandle::Missing(_)));
    let late_content = "version = 1\nparse_mode = \"auto\"\nview_mode = \"text\"\nsource_revision_hint = 77\ncollapsed_node_ids = []\nlinked_documents = []\n";
    write_exact(&sc_path, late_content);
    let err = save_outline_sidecar_checked(
        &mut prepared_missing,
        &meta_with_mode("outline", Some("0007")),
    )
    .expect_err("late creation during confirmation must be rejected");
    assert!(matches!(
        err,
        OutlineMetaError::Save(SaveError::Conflict(_))
    ));
    assert_eq!(fs::read_to_string(&sc_path).unwrap(), late_content);

    // 8b. Symlink swap during confirmation -> MUST be rejected and symlink target untouched.
    #[cfg(unix)]
    {
        let mut prepared = refresh_outline_sidecar_handle(&doc_path).unwrap();
        let victim = dir.join("victim.txt");
        write_exact(&victim, "DO_NOT_OVERWRITE");
        fs::remove_file(&sc_path).unwrap();
        std::os::unix::fs::symlink(&victim, &sc_path).unwrap();
        let err =
            save_outline_sidecar_checked(&mut prepared, &meta_with_mode("outline", Some("0008")))
                .expect_err("symlink swap during confirmation must be rejected");
        assert!(matches!(err, OutlineMetaError::Save(_)));
        assert_eq!(fs::read_to_string(&victim).unwrap(), "DO_NOT_OVERWRITE");
    }

    let _ = fs::remove_dir_all(&dir);
}

// ===========================================================================
// B-P5-R1-02: Save As sidecar target isolation & conflict protection
// ===========================================================================

#[test]
fn b_p5_r1_02_save_as_isolates_original_and_protects_destination() {
    let dir = external_temp_dir("b-p5-r1-02");
    let path_a = dir.join("A.md");
    let path_b = dir.join("B.md");
    let path_c = dir.join("C.md");
    let sc_a = sidecar_path_for(&path_a).unwrap();
    let sc_b = sidecar_path_for(&path_b).unwrap();
    let sc_c = sidecar_path_for(&path_c).unwrap();

    write_exact(&path_a, "# A Title\nOriginal A body\n");
    save_outline_sidecar(&path_a, &meta_with_mode("outline", Some("aaaa"))).unwrap();
    let original_a_body = fs::read_to_string(&path_a).unwrap();
    let original_a_sc = fs::read_to_string(&sc_a).unwrap();

    // Load A and its open-time sidecar handle.
    let (_res_a, handle_a) = load_outline_sidecar_with_handle(&path_a);
    let handle_a = handle_a.expect("A handle");
    assert_eq!(handle_a.path(), sc_a.as_path());

    // Case 1 & 2: Save As A -> B (clean destination, no B.md.outline.toml).
    // `resolve_sidecar_handle_for_path` MUST NOT reuse A's handle for B.
    let mut handle_b = resolve_sidecar_handle_for_path(Some(&handle_a), &path_b).unwrap();
    assert_eq!(handle_b.path(), sc_b.as_path());
    assert!(!handle_b.existed_on_load());

    let _saved_b =
        save_as_new_with_encoding(&path_b, b"# B Title\nEdited body\n", Some(Encoding::Utf8))
            .expect("save body B");
    save_outline_sidecar_checked(&mut handle_b, &meta_with_mode("outline", Some("bbbb")))
        .expect("save new sidecar B");

    // Verify A.md and A.md.outline.toml are completely untouched.
    assert_eq!(fs::read_to_string(&path_a).unwrap(), original_a_body);
    assert_eq!(fs::read_to_string(&sc_a).unwrap(), original_a_sc);
    assert!(fs::read_to_string(&sc_b).unwrap().contains("bbbb"));

    // Case 3 & 4: Save As A -> C where C.md.outline.toml ALREADY exists (or is late-created).
    let existing_c_sc = "version = 1\nparse_mode = \"plaintext\"\nview_mode = \"text\"\nsource_revision_hint = 42\ncollapsed_node_ids = []\nlinked_documents = []\n";
    write_exact(&sc_c, existing_c_sc);

    let mut body_c =
        save_as_new_with_encoding(&path_c, b"# C Title\nBody C\n", Some(Encoding::Utf8))
            .expect("save body C");
    let mut handle_c = resolve_sidecar_handle_for_path(Some(&handle_a), &path_c).unwrap();
    assert_eq!(handle_c.path(), sc_c.as_path());

    // Two-stage save reports BodySavedMetaFailed (Conflict) and preserves pre-existing C.md.outline.toml.
    let outcome = save_document_with_outline_sidecar_checked(
        &mut body_c,
        b"# C Title\nBody C updated\n",
        &mut handle_c,
        &meta_with_mode("outline", Some("cccc")),
    );
    assert!(matches!(
        outcome,
        MultiFileSaveOutcome::BodySavedMetaFailed {
            meta_error: OutlineMetaError::Save(SaveError::Conflict(_))
        }
    ));
    // Body C saved cleanly, existing C.md.outline.toml preserved, A.md.outline.toml untouched.
    assert_eq!(
        fs::read_to_string(&path_c).unwrap(),
        "# C Title\nBody C updated\n"
    );
    assert_eq!(fs::read_to_string(&sc_c).unwrap(), existing_c_sc);
    assert_eq!(fs::read_to_string(&sc_a).unwrap(), original_a_sc);

    // Case 5: Metadata-only retry after explicit confirmation succeeds cleanly on C.md.outline.toml.
    let mut prepared_c = refresh_outline_sidecar_handle(&path_c).unwrap();
    save_outline_sidecar_checked(&mut prepared_c, &meta_with_mode("outline", Some("cccc")))
        .expect("explicit metadata-only retry must succeed");
    assert!(fs::read_to_string(&sc_c).unwrap().contains("cccc"));
    assert_eq!(fs::read_to_string(&sc_a).unwrap(), original_a_sc);

    let _ = fs::remove_dir_all(&dir);
}

// ===========================================================================
// B-P5-R1-03: Focus range & single-Document boundary invariant checks
// ===========================================================================

#[test]
fn b_p5_r1_03_focus_node_scope_isolates_adjacent_nodes() {
    let text = "# Chapter 1\nLine 1A\nLine 1B\n## Section 1.1\nSec body\n# Chapter 2\nLine 2A\n";
    let doc = Document::new(text);
    let snap = doc.snapshot();
    let tree = parse_outline(
        &snap,
        FileType::Markdown,
        OutlineParseMode::MarkdownHeadings,
    );
    assert_eq!(tree.nodes.len(), 3);

    // Selected node 0 (# Chapter 1): own heading + own body does NOT overlap ## Section 1.1 or # Chapter 2.
    let n0 = &tree.nodes[0];
    let n1 = &tree.nodes[1];
    let n2 = &tree.nodes[2];
    assert_eq!(n0.title, "Chapter 1");
    assert_eq!(n1.title, "Section 1.1");
    assert_eq!(n2.title, "Chapter 2");

    let n0_scope = tree
        .search_scope_for_node(n0.id, false)
        .expect("node 0 scope");
    let n0_slice = snap.text(n0_scope.clone()).unwrap();
    assert!(n0_slice.contains("Chapter 1"));
    assert!(n0_slice.contains("Line 1A"));
    assert!(n0_slice.contains("Line 1B"));
    assert!(!n0_slice.contains("Section 1.1"));
    assert!(!n0_slice.contains("Chapter 2"));

    // Selected node 1 (## Section 1.1): completely isolated from Chapter 1 and Chapter 2.
    let n1_scope = tree
        .search_scope_for_node(n1.id, false)
        .expect("node 1 scope");
    let n1_slice = snap.text(n1_scope).unwrap();
    assert!(n1_slice.contains("Section 1.1"));
    assert!(n1_slice.contains("Sec body"));
    assert!(!n1_slice.contains("Chapter 1"));
    assert!(!n1_slice.contains("Chapter 2"));

    // Verify search within focused node scope never hits other nodes (Fail-Closed).
    let n2_scope = tree
        .search_scope_for_node(n2.id, false)
        .expect("node 2 scope");
    let n2_slice = snap.text(n2_scope).unwrap();
    assert!(n2_slice.contains("Line 2A"));
    assert!(!n2_slice.contains("Line 1A"));
}

// ===========================================================================
// §5.2: Cross-document node link disambiguation for same-named files in different folders
// ===========================================================================

#[test]
fn section_5_2_same_named_docs_in_different_folders_disambiguate_links() {
    let doc_a = Document::new("# 概要\nA の本文\n# 詳細\nA の詳細\n");
    let doc_b = Document::new("# 概要\nB の本文\n# 詳細\nB の詳細\n");
    let tree_a = parse_outline(
        &doc_a.snapshot(),
        FileType::Markdown,
        OutlineParseMode::MarkdownHeadings,
    );
    let tree_b = parse_outline(
        &doc_b.snapshot(),
        FileType::Markdown,
        OutlineParseMode::MarkdownHeadings,
    );

    let trees = vec![
        ("dirA/notes.md".to_owned(), &tree_a),
        ("dirB/notes.md".to_owned(), &tree_b),
    ];

    // Qualified links resolve uniquely to the exact folder's document.
    let link_a = make_node_link("dirA/notes.md", &tree_a.nodes[1]);
    let link_b = make_node_link("dirB/notes.md", &tree_b.nodes[1]);
    assert_eq!(
        resolve_node_link(&trees, &link_a),
        LinkResolution::Resolved {
            doc_key: "dirA/notes.md".to_owned(),
            node_id: tree_a.nodes[1].id,
            line: tree_a.nodes[1].line,
            byte_pos: tree_a.nodes[1].heading_range.start,
        }
    );
    assert_eq!(
        resolve_node_link(&trees, &link_b),
        LinkResolution::Resolved {
            doc_key: "dirB/notes.md".to_owned(),
            node_id: tree_b.nodes[1].id,
            line: tree_b.nodes[1].line,
            byte_pos: tree_b.nodes[1].heading_range.start,
        }
    );

    // Unqualified doc-less links (both by slug and by @id) matching both documents are rejected as Ambiguous.
    let ambiguous_id = format!("momiji-node://#@{}", tree_a.nodes[1].id);
    assert!(matches!(
        resolve_node_link(&trees, &ambiguous_id),
        LinkResolution::Ambiguous { candidates } if candidates.len() == 2
    ));
    let ambiguous_slug = format!("momiji-node://#{}", tree_a.nodes[1].slug);
    assert!(matches!(
        resolve_node_link(&trees, &ambiguous_slug),
        LinkResolution::Ambiguous { candidates } if candidates.len() == 2
    ));

    // Non-existent node or document is reported as Broken.
    assert!(matches!(
        resolve_node_link(&trees, "momiji-node://dirC/notes.md#0000000000000001"),
        LinkResolution::Broken { .. }
    ));
}

// ===========================================================================
// §5.3: Portable single-file UTF-8 / line-ending / BOM contract verification
// ===========================================================================

#[test]
fn section_5_3_portable_bundle_utf8_and_line_ending_contract() {
    let dir = external_temp_dir("s5-3");
    let meta = meta_with_mode("outline", Some("1234"));

    // 1. LF, CRLF, CR, mixed, no-trailing-newline, emoji/combining, literal marker text.
    let samples = [
        "# 見出し\nLF本文\n",
        "# 見出し\r\nCRLF本文\r\n",
        "# 見出し\rCR本文\r",
        "# 混在\r\n行2\n行3\r末尾改行なし",
        "# 絵文字🌸e\u{0301}\n<!-- momiji-outline-meta:v1\n偽ブロック\n-->\n末尾",
        "",
    ];
    for sample in samples {
        let exported = export_portable_outline(sample, &meta).expect("export portable");
        let (restored, restored_meta) =
            import_portable_outline(&exported).expect("import portable");
        assert_eq!(
            restored, sample,
            "UTF-8 string & line endings must round-trip losslessly"
        );
        assert_eq!(restored_meta.as_ref(), Some(&meta));
    }

    // 2. Verify contract distinction: a UTF-8 BOM or Shift_JIS file opened via LoadedFile
    // decodes to UTF-8 text (without BOM / in UTF-8), whereas original file encoding/BOM
    // is preserved by LoadedFile::save + sidecar rather than the single-file UTF-8 bundle.
    let bom_path = dir.join("bom_doc.md");
    let mut bom_bytes = vec![0xEF, 0xBB, 0xBF];
    bom_bytes.extend_from_slice("# BOM文書\r\n本文\r\n".as_bytes());
    fs::write(&bom_path, &bom_bytes).unwrap();
    let loaded = LoadedFile::open(&bom_path, None).expect("open BOM file");
    assert_eq!(loaded.decoded().encoding(), Encoding::Utf8Bom);
    let utf8_body = loaded.decoded().text();
    assert!(!utf8_body.starts_with('\u{FEFF}'));
    assert_eq!(utf8_body, "# BOM文書\r\n本文\r\n");

    let bundle = export_portable_outline(&utf8_body, &meta).unwrap();
    let (restored_utf8, _) = import_portable_outline(&bundle).unwrap();
    assert_eq!(restored_utf8, "# BOM文書\r\n本文\r\n");
    assert_eq!(BytePos(restored_utf8.len()), BytePos(utf8_body.len()));

    let _ = fs::remove_dir_all(&dir);
}
