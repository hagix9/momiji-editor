// SPDX-License-Identifier: Apache-2.0

//! Phase 5-R1 regression suite covering independent audit findings:
//! - B-P5-02: Open-time baseline sidecar external conflict detection & lossless portable single-file
//! - B-P5-03: Strict max-depth enforcement without clamping across all formats & operations
//! - NB-P5-01: Reliable post-edit selection tracking via `target_byte_hint`
//! - NB-P5-02: Trailing-newline, mixed-EOL, emoji, and empty-body preservation + exact Undo

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use momiji_core::outline::{
    OutlineDropTarget, OutlineError, OutlineParseMode, extract_subtree_text, parse_outline,
    plan_add_child, plan_add_sibling, plan_demote_node, plan_move_down, plan_move_node,
    plan_move_up, plan_paste_subtree, plan_promote_node, plan_rename_node,
};
use momiji_core::{BytePos, Document, FileType};
use momiji_storage::outline_meta::{
    MultiFileSaveOutcome, OutlineMetaError, OutlineSidecarLoadResult, OutlineSidecarMeta,
    export_portable_outline, import_portable_outline, load_outline_sidecar_with_handle,
    refresh_outline_sidecar_handle, save_document_with_outline_sidecar_checked,
    save_outline_sidecar_checked, sidecar_path_for,
};
use momiji_storage::{Encoding, LoadedFile, SaveError};

struct TempTestDir {
    path: PathBuf,
}

impl TempTestDir {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "momiji-phase5-r1-{prefix}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self { path: dir }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

// ---------------------------------------------------------------------------
// B-P5-03: Strict Max-Depth Enforcement (No Clamping / No Structural Corruption)
// ---------------------------------------------------------------------------

#[test]
fn b_p5_03_refuses_max_depth_child_add_and_preserves_document() {
    let initial = "###### Level6\nleaf body\n";
    let mut doc = Document::new(initial);
    let rev = doc.revision();
    let snap = doc.snapshot();
    let tree = parse_outline(&snap, FileType::Markdown, OutlineParseMode::Auto);
    assert_eq!(tree.nodes.len(), 1);
    assert_eq!(tree.nodes[0].level, 6);

    let err = plan_add_child(&snap, &tree, 0, "ShouldNotBecomeSibling").unwrap_err();
    assert_eq!(err, OutlineError::LevelOverflow);

    // Document, revision, and Undo history must be completely untouched.
    assert_eq!(doc.revision(), rev);
    assert_eq!(
        doc.snapshot()
            .text(BytePos(0)..BytePos(doc.snapshot().byte_len()))
            .unwrap(),
        initial
    );
    assert!(doc.undo().unwrap().is_none());
}

#[test]
fn b_p5_03_refuses_demote_when_descendant_at_max_depth() {
    let initial = "#### Parent4\np4\n##### Child5\nc5\n###### Grand6\ng6\n";
    let mut doc = Document::new(initial);
    let rev = doc.revision();
    let snap = doc.snapshot();
    let tree = parse_outline(&snap, FileType::Markdown, OutlineParseMode::Auto);
    assert_eq!(tree.nodes.len(), 3);

    // Demoting Parent4 by 1 would push Grand6 to level 7 -> MUST be rejected.
    let err = plan_demote_node(&snap, &tree, 0).unwrap_err();
    assert_eq!(err, OutlineError::LevelOverflow);

    assert_eq!(doc.revision(), rev);
    assert_eq!(
        doc.snapshot()
            .text(BytePos(0)..BytePos(doc.snapshot().byte_len()))
            .unwrap(),
        initial
    );
    assert!(doc.undo().unwrap().is_none());
}

#[test]
fn b_p5_03_refuses_deep_subtree_move_and_paste_overflow_and_allows_valid() {
    // Subtree A has depth 3 (levels 1 -> 2 -> 3).
    // Moving A as child of Target5 (level 5) would put Child at 7, Grand at 8 -> MUST fail.
    // Moving A as child of Target3 (level 3) puts A at 4, Child at 5, Grand at 6 -> MUST succeed.
    let initial =
        "# A\na\n## A_Child\nac\n### A_Grand\nag\n# B\nb\n### Target3\nt3\n##### Target5\nt5\n";
    let mut doc = Document::new(initial);
    let snap = doc.snapshot();
    let tree = parse_outline(&snap, FileType::Markdown, OutlineParseMode::Auto);
    let t3_idx = tree
        .nodes
        .iter()
        .position(|n| n.title == "Target3")
        .unwrap();
    let t5_idx = tree
        .nodes
        .iter()
        .position(|n| n.title == "Target5")
        .unwrap();

    // Overflow move rejected
    assert_eq!(
        plan_move_node(&snap, &tree, 0, OutlineDropTarget::IntoChild(t5_idx)).unwrap_err(),
        OutlineError::LevelOverflow
    );

    // Overflow paste rejected
    let (raw_a, lvl_a) = extract_subtree_text(&snap, &tree, 0).unwrap();
    assert_eq!(
        plan_paste_subtree(&snap, &tree, Some(t5_idx), true, &raw_a, lvl_a).unwrap_err(),
        OutlineError::LevelOverflow
    );

    // Valid move within max depth succeeds and restores in single Undo/Redo
    let planned = plan_move_node(&snap, &tree, 0, OutlineDropTarget::IntoChild(t3_idx)).unwrap();
    doc.apply(planned.transaction, snap.revision()).unwrap();
    let moved_text = doc
        .snapshot()
        .text(BytePos(0)..BytePos(doc.snapshot().byte_len()))
        .unwrap();
    assert!(moved_text.contains("#### A\na\n##### A_Child\nac\n###### A_Grand\nag\n"));

    assert!(doc.undo().unwrap().is_some());
    assert_eq!(
        doc.snapshot()
            .text(BytePos(0)..BytePos(doc.snapshot().byte_len()))
            .unwrap(),
        initial
    );
    assert!(doc.redo().unwrap().is_some());
    assert_eq!(
        doc.snapshot()
            .text(BytePos(0)..BytePos(doc.snapshot().byte_len()))
            .unwrap(),
        moved_text
    );
}

#[test]
fn b_p5_03_refuses_overflow_across_plaintext_formats() {
    // Dot hierarchy at level 6
    let dot = Document::new("..... L5\n...... L6\n");
    let snap = dot.snapshot();
    let tree = parse_outline(
        &snap,
        FileType::PlainText,
        OutlineParseMode::PlainTextHierarchy,
    );
    assert_eq!(
        plan_add_child(&snap, &tree, 1, "TooDeep").unwrap_err(),
        OutlineError::LevelOverflow
    );
    assert_eq!(
        plan_demote_node(&snap, &tree, 0).unwrap_err(),
        OutlineError::LevelOverflow
    );

    // Symbol hierarchy at level 6 (□)
    let sym = Document::new("◇ L5\n□ L6\n");
    let snap = sym.snapshot();
    let tree = parse_outline(
        &snap,
        FileType::PlainText,
        OutlineParseMode::PlainTextHierarchy,
    );
    assert_eq!(
        plan_add_child(&snap, &tree, 1, "TooDeep").unwrap_err(),
        OutlineError::LevelOverflow
    );
    assert_eq!(
        plan_demote_node(&snap, &tree, 0).unwrap_err(),
        OutlineError::LevelOverflow
    );
}

// ---------------------------------------------------------------------------
// B-P5-02: Open-Time Baseline Sidecar External Conflict Detection
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn b_p5_02_sidecar_checked_save_detects_all_external_conflicts_and_allows_retry() {
    use std::os::unix::fs::symlink;

    let dir = TempTestDir::new("sidecar-conflict");
    let doc_path = dir.path().join("doc.md");
    fs::write(&doc_path, b"# Title\nbody\n").unwrap();
    let sidecar = sidecar_path_for(&doc_path).unwrap();

    // 1. Late creation conflict when sidecar was Missing at load time
    let (res, handle_opt) = load_outline_sidecar_with_handle(&doc_path);
    assert_eq!(res, OutlineSidecarLoadResult::Missing);
    let mut handle = handle_opt.unwrap();
    fs::write(
        &sidecar,
        b"version = 1\nparse_mode = \"auto\"\nview_mode = \"text\"\n",
    )
    .unwrap();
    let meta = OutlineSidecarMeta {
        view_mode: "outline".into(),
        ..Default::default()
    };
    let err = save_outline_sidecar_checked(&mut handle, &meta).unwrap_err();
    assert!(matches!(
        err,
        OutlineMetaError::Save(SaveError::Conflict(_))
    ));

    // 2. Load existing baseline, then test external modification (different size)
    let (res, handle_opt) = load_outline_sidecar_with_handle(&doc_path);
    assert!(matches!(res, OutlineSidecarLoadResult::Loaded(_)));
    let mut handle = handle_opt.unwrap();
    let ext_diff = b"version = 1\nparse_mode = \"markdown\"\nview_mode = \"outline\"\n";
    fs::write(&sidecar, ext_diff).unwrap();
    assert!(matches!(
        save_outline_sidecar_checked(&mut handle, &meta),
        Err(OutlineMetaError::Save(SaveError::Conflict(_)))
    ));
    assert_eq!(fs::read(&sidecar).unwrap(), ext_diff);

    // 3. Same-size external modification
    let (_, handle_opt) = load_outline_sidecar_with_handle(&doc_path);
    let mut handle = handle_opt.unwrap();
    let orig_bytes = fs::read(&sidecar).unwrap();
    let mut same_size = orig_bytes.clone();
    // Flip a character inside the quoted string without changing byte length
    let pos = same_size.windows(7).position(|w| w == b"outline").unwrap();
    same_size[pos..pos + 7].copy_from_slice(b"OUTLINE");
    assert_eq!(same_size.len(), orig_bytes.len());
    fs::write(&sidecar, &same_size).unwrap();
    assert!(matches!(
        save_outline_sidecar_checked(&mut handle, &meta),
        Err(OutlineMetaError::Save(SaveError::Conflict(_)))
    ));
    assert_eq!(fs::read(&sidecar).unwrap(), same_size);

    // 4. Atomic rename replacement (inode change)
    let (_, handle_opt) = load_outline_sidecar_with_handle(&doc_path);
    let mut handle = handle_opt.unwrap();
    let repl = dir.path().join("repl.toml");
    fs::write(
        &repl,
        b"version = 1\nparse_mode = \"auto\"\nview_mode = \"text\"\n",
    )
    .unwrap();
    fs::rename(&repl, &sidecar).unwrap();
    assert!(matches!(
        save_outline_sidecar_checked(&mut handle, &meta),
        Err(OutlineMetaError::Save(SaveError::Conflict(_)))
    ));

    // 5. Deletion during session
    let (_, handle_opt) = load_outline_sidecar_with_handle(&doc_path);
    let mut handle = handle_opt.unwrap();
    fs::remove_file(&sidecar).unwrap();
    assert!(matches!(
        save_outline_sidecar_checked(&mut handle, &meta),
        Err(OutlineMetaError::Save(SaveError::Conflict(_)))
    ));
    assert!(!sidecar.exists());

    // 6. Explicit refresh + retry succeeds, and subsequent checked two-stage save succeeds
    let mut refreshed = refresh_outline_sidecar_handle(&doc_path).unwrap();
    save_outline_sidecar_checked(&mut refreshed, &meta).unwrap();
    let mut loaded_body = LoadedFile::open(&doc_path, Some(Encoding::Utf8)).unwrap();
    assert!(matches!(
        save_document_with_outline_sidecar_checked(
            &mut loaded_body,
            b"# Title\nbody2\n",
            &mut refreshed,
            &meta
        ),
        MultiFileSaveOutcome::BothSaved
    ));

    // 7. Symlink swap conflict during two-stage save -> BodySavedMetaFailed, victim untouched
    let victim = dir.path().join("victim.txt");
    fs::write(&victim, b"PROTECTED").unwrap();
    fs::remove_file(&sidecar).unwrap();
    symlink(&victim, &sidecar).unwrap();
    assert!(matches!(
        save_document_with_outline_sidecar_checked(
            &mut loaded_body,
            b"# Title\nbody3\n",
            &mut refreshed,
            &meta
        ),
        MultiFileSaveOutcome::BodySavedMetaFailed { .. }
    ));
    assert_eq!(fs::read(&victim).unwrap(), b"PROTECTED");
}

// ---------------------------------------------------------------------------
// B-P5-02: Lossless Portable Single-File Roundtrip & Corruption Rejection
// ---------------------------------------------------------------------------

#[test]
fn b_p5_02_portable_single_file_lossless_roundtrip_and_corruption_rejection() {
    let meta = OutlineSidecarMeta {
        version: 1,
        parse_mode: "markdown".into(),
        view_mode: "outline".into(),
        selected_node_id: Some("0000000000000042".into()),
        collapsed_node_ids: vec!["0000000000000001".into()],
        linked_documents: vec!["chapter2.md".into()],
        source_revision_hint: 3,
        ..OutlineSidecarMeta::default()
    };

    let corpora = [
        "",                                     // empty document
        "# No Trailing Newline",                // no trailing LF
        "# With Trailing LF\nbody\n",           // LF
        "# CRLF\r\nline1\r\nline2",             // CRLF without trailing EOL
        "# Mixed\r\nLF\nCR\r日本語😀 e\u{301}", // mixed EOL + emoji + combining
        "# Fake Marker Inside Body\n<!-- momiji-outline-meta:v1\nversion = 1\n-->\nafter fake", // literal marker inside body
    ];

    for body in corpora {
        let exported = export_portable_outline(body, &meta).unwrap();
        let (imported_body, imported_meta) = import_portable_outline(&exported).unwrap();
        assert_eq!(
            imported_body, body,
            "portable roundtrip MUST preserve exact body bytes for: {body:?}"
        );
        assert_eq!(imported_meta.as_ref(), Some(&meta));
    }

    // Trailing content after end marker MUST be rejected (never silently truncated!)
    let valid = export_portable_outline("# Body\ntext", &meta).unwrap();
    let with_trailing = format!("{valid}\nextra user paragraph that must not be lost");
    assert!(matches!(
        import_portable_outline(&with_trailing),
        Err(OutlineMetaError::CorruptedMetadata(_))
    ));

    // Truncated metadata block MUST be rejected
    let truncated = &valid[..valid.len() - 2];
    assert!(matches!(
        import_portable_outline(truncated),
        Err(OutlineMetaError::CorruptedMetadata(_))
    ));

    // Tampered body_bytes MUST be rejected
    let tampered = valid.replacen("body_bytes = 11", "body_bytes = 999", 1);
    assert!(matches!(
        import_portable_outline(&tampered),
        Err(OutlineMetaError::CorruptedMetadata(_))
    ));
}

// ---------------------------------------------------------------------------
// NB-P5-01 & NB-P5-02: Selection Tracking & Newline Preservation
// ---------------------------------------------------------------------------

#[test]
fn nb_p5_01_and_nb_p5_02_selection_tracking_and_newline_preservation() {
    // No trailing newline, mixed EOL, emoji at line end, empty-body node
    let initial = "# First 😀\r\n## EmptyChild\n# Second\r# Duplicate\nbody\n# Duplicate";
    let mut doc = Document::new(initial);

    // 1. Rename First -> target_byte_hint points exactly to renamed First
    let snap = doc.snapshot();
    let tree = parse_outline(&snap, FileType::Markdown, OutlineParseMode::Auto);
    let planned = plan_rename_node(&snap, &tree, 0, "First Renamed 😀").unwrap();
    let hint = planned.target_byte_hint.unwrap();
    doc.apply(planned.transaction, snap.revision()).unwrap();
    let tree2 = parse_outline(&doc.snapshot(), FileType::Markdown, OutlineParseMode::Auto);
    let tracked = tree2.node_at_byte(hint).unwrap();
    assert_eq!(tree2.nodes[tracked].title, "First Renamed 😀");

    // 2. Move First Renamed down after Second -> target_byte_hint tracks moved node
    let snap2 = doc.snapshot();
    let planned = plan_move_down(&snap2, &tree2, 0).unwrap();
    let hint = planned.target_byte_hint.unwrap();
    doc.apply(planned.transaction, snap2.revision()).unwrap();
    let tree3 = parse_outline(&doc.snapshot(), FileType::Markdown, OutlineParseMode::Auto);
    let tracked = tree3.node_at_byte(hint).unwrap();
    assert_eq!(tree3.nodes[tracked].title, "First Renamed 😀");

    // 3. Move back up -> target_byte_hint tracks it at top again
    let snap3 = doc.snapshot();
    let planned = plan_move_up(&snap3, &tree3, tracked).unwrap();
    let hint = planned.target_byte_hint.unwrap();
    doc.apply(planned.transaction, snap3.revision()).unwrap();
    let tree4 = parse_outline(&doc.snapshot(), FileType::Markdown, OutlineParseMode::Auto);
    assert_eq!(
        tree4.nodes[tree4.node_at_byte(hint).unwrap()].title,
        "First Renamed 😀"
    );

    // 4. Add sibling with duplicate title -> target_byte_hint points to the newly added node
    let snap4 = doc.snapshot();
    let last_idx = tree4.nodes.len() - 1;
    let planned = plan_add_sibling(&snap4, &tree4, Some(last_idx), "Duplicate").unwrap();
    let hint = planned.target_byte_hint.unwrap();
    doc.apply(planned.transaction, snap4.revision()).unwrap();
    let tree5 = parse_outline(&doc.snapshot(), FileType::Markdown, OutlineParseMode::Auto);
    assert_eq!(tree5.node_at_byte(hint).unwrap(), tree5.nodes.len() - 1);

    // 5. Promote & Demote EmptyChild
    let snap5 = doc.snapshot();
    let planned = plan_promote_node(&snap5, &tree5, 1).unwrap();
    let hint = planned.target_byte_hint.unwrap();
    doc.apply(planned.transaction, snap5.revision()).unwrap();
    let tree6 = parse_outline(&doc.snapshot(), FileType::Markdown, OutlineParseMode::Auto);
    assert_eq!(
        tree6.nodes[tree6.node_at_byte(hint).unwrap()].title,
        "EmptyChild"
    );

    // 6. Undo all 5 edits -> exact byte-for-byte restoration of mixed-EOL no-trailing-LF document
    for _ in 0..5 {
        assert!(doc.undo().unwrap().is_some());
    }
    assert_eq!(
        doc.snapshot()
            .text(BytePos(0)..BytePos(doc.snapshot().byte_len()))
            .unwrap(),
        initial
    );
}
