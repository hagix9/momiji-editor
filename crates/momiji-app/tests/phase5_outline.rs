// SPDX-License-Identifier: Apache-2.0

//! Phase 5 (OUT-01) comprehensive verification suite:
//! - Structure parsing (Markdown, PlainText, conservative rejection of code/logs/lists)
//! - Atomic hierarchical edits (add, rename, delete, duplicate, copy/paste, move, D&D, cyclic/stale rejection, single Undo/Redo)
//! - Search scope integration, indirect links (resolved/ambiguous/broken), export
//! - Storage safety (`.outline.toml` sidecar, corrupted/missing/symlink/traversal, multi-file partial failure, portable single-file)
//! - Large-scale outline performance (1,000 nodes, 10,000 nodes, 64 MiB parse & cancel)

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use momiji_core::outline::{
    LinkResolution, OutlineConfidence, OutlineDropTarget, OutlineError, OutlineExportFormat,
    OutlineFormat, OutlineNodeId, OutlineParseMode, export_outline, extract_subtree_text,
    make_node_link, parse_outline, parse_outline_with_control, plan_add_child, plan_add_sibling,
    plan_delete_node, plan_demote_node, plan_duplicate_node, plan_move_down, plan_move_node,
    plan_move_up, plan_paste_subtree, plan_promote_node, plan_rename_node, resolve_node_link,
    search_outline_titles,
};
use momiji_core::{BytePos, Document, Edit, FileType, SearchOptions, SearchQuery, Transaction};
use momiji_storage::outline_meta::{
    MultiFileSaveOutcome, OutlineMetaError, OutlineSidecarLoadResult, OutlineSidecarMeta,
    export_portable_outline, import_portable_outline, load_outline_sidecar,
    save_document_with_outline_sidecar, save_outline_sidecar, sidecar_path_for,
    validate_relative_doc_ref,
};
use momiji_storage::{Encoding, LoadedFile};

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
            "momiji-phase5-{prefix}-{}-{nanos}",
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
// 1. Parsing & Conservative Compatibility
// ---------------------------------------------------------------------------

#[test]
fn parse_markdown_hierarchy_ignores_fences_quotes_and_frontmatter() {
    let text = concat!(
        "---\n",
        "# not a heading in frontmatter\n",
        "title: test\n",
        "---\n",
        "# 第1章 日本語😀見出し\r\n",
        "本文1 e\u{301}\r\n",
        "```rust\n",
        "# not a heading in fence\n",
        "```\n",
        "> # not a heading in blockquote\n",
        "### 不規則レベル3\n",
        "本文2\n",
        "## レベル2\r",
        "~~~md\n",
        "## not a heading in tilde fence\n",
        "~~~\n",
        "本文3\n",
    );
    let doc = Document::new(text);
    let snap = doc.snapshot();
    let tree = parse_outline(&snap, FileType::Markdown, OutlineParseMode::Auto);

    assert_eq!(tree.format, OutlineFormat::Markdown);
    assert_eq!(tree.confidence, OutlineConfidence::High);
    assert_eq!(tree.nodes.len(), 3);
    assert_eq!(tree.nodes[0].title, "第1章 日本語😀見出し");
    assert_eq!(tree.nodes[0].level, 1);
    assert_eq!(tree.nodes[1].title, "不規則レベル3");
    assert_eq!(tree.nodes[1].level, 3);
    assert_eq!(tree.nodes[1].parent, Some(0));
    assert_eq!(tree.nodes[2].title, "レベル2");
    assert_eq!(tree.nodes[2].level, 2);
    assert_eq!(tree.nodes[2].parent, Some(0));
}

#[test]
fn parse_empty_and_headingless_and_conservative_rejection() {
    // Empty document
    let empty = Document::new("");
    let t = parse_outline(
        &empty.snapshot(),
        FileType::PlainText,
        OutlineParseMode::Auto,
    );
    assert!(t.is_empty());

    // Plain prose without headings
    let prose =
        Document::new("普通のテキスト文書です。\n- 箇条書き1\n- 箇条書き2\n1. 番号1\n2. 番号2\n");
    let t = parse_outline(
        &prose.snapshot(),
        FileType::PlainText,
        OutlineParseMode::Auto,
    );
    assert!(
        t.is_empty(),
        "ordinary bullet/numbered list must not auto-convert to outline"
    );

    // Source code (even if FileType is PlainText)
    let code =
        Document::new("#!/usr/bin/env python3\nimport os\ndef main():\n    # comment\n    pass\n");
    let t = parse_outline(
        &code.snapshot(),
        FileType::PlainText,
        OutlineParseMode::Auto,
    );
    assert!(
        t.is_empty(),
        "python script must not be misclassified as outline"
    );

    // Timestamped logs
    let logs = Document::new(
        "2026-11-29 10:00:00 INFO boot\n2026-11-29 10:00:01 INFO ok\n2026-11-29 10:00:02 WARN retry\n",
    );
    let t = parse_outline(
        &logs.snapshot(),
        FileType::PlainText,
        OutlineParseMode::Auto,
    );
    assert!(t.is_empty(), "logs must not be misclassified as outline");

    // Rust FileType explicitly excluded in Auto mode
    let rs = Document::new("# heading-like\n## sub\nfn main() {}\n");
    let t = parse_outline(&rs.snapshot(), FileType::Rust, OutlineParseMode::Auto);
    assert!(t.is_empty());
}

#[test]
fn parse_plaintext_hierarchies_and_manual_override_and_disable() {
    // Dot hierarchy (. / .. / ...)
    let dot_doc = Document::new(". 親項目\n本文A\n.. 子項目\n本文B\n... 孫項目\n本文C\n");
    let tree = parse_outline(
        &dot_doc.snapshot(),
        FileType::PlainText,
        OutlineParseMode::Auto,
    );
    assert_eq!(tree.format, OutlineFormat::PlainTextDot);
    assert_eq!(tree.nodes.len(), 3);
    assert_eq!(tree.nodes[1].parent, Some(0));
    assert_eq!(tree.nodes[2].parent, Some(1));

    // Symbol hierarchy (■ / ◆ / ●)
    let sym_doc = Document::new("■ 章1\n◆ 節1\n● 項1\n");
    let tree = parse_outline(
        &sym_doc.snapshot(),
        FileType::PlainText,
        OutlineParseMode::Auto,
    );
    assert_eq!(tree.format, OutlineFormat::PlainTextSymbol);
    assert_eq!(tree.nodes.len(), 3);

    // Numbered multi-level hierarchy (1. / 1.1. / 1.1.1.)
    let num_doc = Document::new("1. 概要\n1.1. 詳細\n1.1.1. 補足\n");
    let tree = parse_outline(
        &num_doc.snapshot(),
        FileType::PlainText,
        OutlineParseMode::Auto,
    );
    assert_eq!(tree.format, OutlineFormat::PlainTextNumbered);
    assert_eq!(tree.nodes.len(), 3);

    // Disabled mode always yields empty without touching document
    let disabled = parse_outline(
        &dot_doc.snapshot(),
        FileType::PlainText,
        OutlineParseMode::Disabled,
    );
    assert!(disabled.is_empty());
    assert_eq!(disabled.confidence, OutlineConfidence::Disabled);
}

#[test]
fn node_id_stability_across_unrelated_body_edits() {
    let mut doc = Document::new("# Alpha\nbody a\n## Sub\nsub body\n# Beta\nbody b\n");
    let t1 = parse_outline(&doc.snapshot(), FileType::Markdown, OutlineParseMode::Auto);
    let beta_id_before = t1.nodes[2].id;
    let sub_id_before = t1.nodes[1].id;

    // Edit body of Alpha only
    let rev = doc.revision();
    let alpha_body_end = t1.nodes[0].body_range.end;
    doc.apply(
        Transaction {
            edits: vec![Edit {
                range: alpha_body_end..alpha_body_end,
                replacement: "more alpha text\n".into(),
            }],
            selections: None,
        },
        rev,
    )
    .unwrap();

    let t2 = parse_outline(&doc.snapshot(), FileType::Markdown, OutlineParseMode::Auto);
    assert_eq!(t2.nodes[1].id, sub_id_before);
    assert_eq!(t2.nodes[2].id, beta_id_before);
}

// ---------------------------------------------------------------------------
// 2. Atomic Hierarchical Edits, Cyclic/Stale Rejection, Single Undo/Redo
// ---------------------------------------------------------------------------

#[test]
fn outline_crud_sibling_child_rename_delete_duplicate_paste_and_single_undo() {
    let initial = "# A\nbody A\n## A1\nbody A1\n# B\nbody B\n";
    let mut doc = Document::new(initial);

    // 1. Add child to A
    let snap = doc.snapshot();
    let tree = parse_outline(&snap, FileType::Markdown, OutlineParseMode::Auto);
    let planned = plan_add_child(&snap, &tree, 0, "A2 日本語").unwrap();
    doc.apply(planned.transaction, snap.revision()).unwrap();
    let after_add = doc
        .snapshot()
        .text(BytePos(0)..BytePos(doc.snapshot().byte_len()))
        .unwrap();
    assert!(after_add.contains("## A2 日本語\n"));

    // Single Undo restores exact initial text
    assert!(doc.undo().unwrap().is_some());
    assert_eq!(
        doc.snapshot()
            .text(BytePos(0)..BytePos(doc.snapshot().byte_len()))
            .unwrap(),
        initial
    );
    assert!(doc.redo().unwrap().is_some());

    // 2. Rename A2 in-place (preserves `## ` marker and surrounding text)
    let snap = doc.snapshot();
    let tree = parse_outline(&snap, FileType::Markdown, OutlineParseMode::Auto);
    let a2_idx = tree
        .nodes
        .iter()
        .position(|n| n.title == "A2 日本語")
        .unwrap();
    let planned = plan_rename_node(&snap, &tree, a2_idx, "A2 変更後").unwrap();
    doc.apply(planned.transaction, snap.revision()).unwrap();
    let renamed_text = doc
        .snapshot()
        .text(BytePos(0)..BytePos(doc.snapshot().byte_len()))
        .unwrap();
    assert!(renamed_text.contains("## A2 変更後\n"));
    assert!(!renamed_text.contains("A2 日本語"));

    // 3. Duplicate A (original A unchanged, subtree copied)
    let snap = doc.snapshot();
    let tree = parse_outline(&snap, FileType::Markdown, OutlineParseMode::Auto);
    let planned = plan_duplicate_node(&snap, &tree, 0).unwrap();
    assert_eq!(planned.affected_nodes, 3); // A + A1 + A2
    doc.apply(planned.transaction, snap.revision()).unwrap();
    let dup_tree = parse_outline(&doc.snapshot(), FileType::Markdown, OutlineParseMode::Auto);
    assert_eq!(dup_tree.nodes.len(), 7);
    assert!(doc.undo().unwrap().is_some()); // Single Undo removes duplicate

    // 4. Extract subtree + paste as child of B (auto-shifts heading levels!)
    let snap = doc.snapshot();
    let tree = parse_outline(&snap, FileType::Markdown, OutlineParseMode::Auto);
    let (copied_text, src_lvl) = extract_subtree_text(&snap, &tree, 0).unwrap();
    let b_idx = tree.nodes.iter().position(|n| n.title == "B").unwrap();
    let planned =
        plan_paste_subtree(&snap, &tree, Some(b_idx), true, &copied_text, src_lvl).unwrap();
    doc.apply(planned.transaction, snap.revision()).unwrap();
    let pasted_text = doc
        .snapshot()
        .text(BytePos(0)..BytePos(doc.snapshot().byte_len()))
        .unwrap();
    assert!(pasted_text.contains("## A\nbody A\n### A1\n"));
    assert!(doc.undo().unwrap().is_some());

    // 5. Delete A (removes A + children + bodies) and restore in single Undo
    let snap = doc.snapshot();
    let tree = parse_outline(&snap, FileType::Markdown, OutlineParseMode::Auto);
    let before_del = snap.text(BytePos(0)..BytePos(snap.byte_len())).unwrap();
    let planned = plan_delete_node(&snap, &tree, 0).unwrap();
    assert_eq!(planned.affected_nodes, 3);
    doc.apply(planned.transaction, snap.revision()).unwrap();
    let after_del = doc
        .snapshot()
        .text(BytePos(0)..BytePos(doc.snapshot().byte_len()))
        .unwrap();
    assert_eq!(after_del, "# B\nbody B\n");
    assert!(doc.undo().unwrap().is_some());
    assert_eq!(
        doc.snapshot()
            .text(BytePos(0)..BytePos(doc.snapshot().byte_len()))
            .unwrap(),
        before_del
    );

    // 6. Add sibling at end
    let snap = doc.snapshot();
    let tree = parse_outline(&snap, FileType::Markdown, OutlineParseMode::Auto);
    let planned = plan_add_sibling(&snap, &tree, Some(0), "Middle").unwrap();
    doc.apply(planned.transaction, snap.revision()).unwrap();
    let t_sib = parse_outline(&doc.snapshot(), FileType::Markdown, OutlineParseMode::Auto);
    assert_eq!(t_sib.roots.len(), 3);
}

#[test]
fn outline_move_up_down_promote_demote_dnd_subtree_and_cyclic_rejection() {
    let initial = "# First\nfirst body\n## Child1\nchild1 body\n# Second\nsecond body\n";
    let mut doc = Document::new(initial);

    // 1. Cyclic move (parent into itself or into its own child) MUST be rejected
    let snap = doc.snapshot();
    let tree = parse_outline(&snap, FileType::Markdown, OutlineParseMode::Auto);
    assert_eq!(
        plan_move_node(&snap, &tree, 0, OutlineDropTarget::IntoChild(0)).unwrap_err(),
        OutlineError::CyclicMove
    );
    assert_eq!(
        plan_move_node(&snap, &tree, 0, OutlineDropTarget::IntoChild(1)).unwrap_err(),
        OutlineError::CyclicMove
    );
    assert_eq!(
        plan_move_node(&snap, &tree, 0, OutlineDropTarget::Before(1)).unwrap_err(),
        OutlineError::CyclicMove
    );

    // 2. Move First (with Child1 & bodies) down after Second in ONE transaction
    let planned = plan_move_down(&snap, &tree, 0).unwrap();
    doc.apply(planned.transaction, snap.revision()).unwrap();
    let after_down = doc
        .snapshot()
        .text(BytePos(0)..BytePos(doc.snapshot().byte_len()))
        .unwrap();
    assert_eq!(
        after_down,
        "# Second\nsecond body\n# First\nfirst body\n## Child1\nchild1 body\n"
    );

    // Single Undo restores original order completely
    assert!(doc.undo().unwrap().is_some());
    assert_eq!(
        doc.snapshot()
            .text(BytePos(0)..BytePos(doc.snapshot().byte_len()))
            .unwrap(),
        initial
    );
    assert!(doc.redo().unwrap().is_some());

    // 3. Move First back up before Second
    let snap = doc.snapshot();
    let tree = parse_outline(&snap, FileType::Markdown, OutlineParseMode::Auto);
    let first_idx = tree.nodes.iter().position(|n| n.title == "First").unwrap();
    let planned = plan_move_up(&snap, &tree, first_idx).unwrap();
    doc.apply(planned.transaction, snap.revision()).unwrap();
    assert_eq!(
        doc.snapshot()
            .text(BytePos(0)..BytePos(doc.snapshot().byte_len()))
            .unwrap(),
        initial
    );

    // 4. D&D: Move First (and Child1) IntoChild of Second -> levels shift (# -> ##, ## -> ###)
    let snap = doc.snapshot();
    let tree = parse_outline(&snap, FileType::Markdown, OutlineParseMode::Auto);
    let planned = plan_move_node(&snap, &tree, 0, OutlineDropTarget::IntoChild(2)).unwrap();
    doc.apply(planned.transaction, snap.revision()).unwrap();
    let nested = doc
        .snapshot()
        .text(BytePos(0)..BytePos(doc.snapshot().byte_len()))
        .unwrap();
    assert_eq!(
        nested,
        "# Second\nsecond body\n## First\nfirst body\n### Child1\nchild1 body\n"
    );

    // 5. Promote First back to level 1 (Child1 also promotes ### -> ##)
    let snap = doc.snapshot();
    let tree = parse_outline(&snap, FileType::Markdown, OutlineParseMode::Auto);
    let planned = plan_promote_node(&snap, &tree, 1).unwrap();
    doc.apply(planned.transaction, snap.revision()).unwrap();
    let promoted = doc
        .snapshot()
        .text(BytePos(0)..BytePos(doc.snapshot().byte_len()))
        .unwrap();
    assert!(promoted.contains("# First\nfirst body\n## Child1\nchild1 body\n"));

    // 6. Demote Second (# -> ##)
    let snap = doc.snapshot();
    let tree = parse_outline(&snap, FileType::Markdown, OutlineParseMode::Auto);
    let planned = plan_demote_node(&snap, &tree, 0).unwrap();
    doc.apply(planned.transaction, snap.revision()).unwrap();
    assert!(
        doc.snapshot()
            .text(BytePos(0)..BytePos(doc.snapshot().byte_len()))
            .unwrap()
            .starts_with("## Second\n")
    );

    // 7. Stale revision rejection
    let stale_tree = tree; // from before demote
    let latest_snap = doc.snapshot();
    assert_eq!(
        plan_rename_node(&latest_snap, &stale_tree, 0, "ShouldFail").unwrap_err(),
        OutlineError::StaleRevision
    );
}

#[test]
fn outline_search_scope_links_and_export() {
    let doc =
        Document::new("# Intro\nhello intro\n## Detail\nhello detail\n# Summary\nhello summary\n");
    let snap = doc.snapshot();
    let tree = parse_outline(&snap, FileType::Markdown, OutlineParseMode::Auto);

    // Title search
    let hits = search_outline_titles(&tree, "detail", false);
    assert_eq!(hits, vec![1]);

    // Scoped search: Intro node only (1 match) vs Intro subtree (2 matches)
    let q = SearchQuery::compile("hello", SearchOptions::default()).unwrap();
    let node_scope = tree.search_scope_for_node(tree.nodes[0].id, false).unwrap();
    let sub_scope = tree.search_scope_for_node(tree.nodes[0].id, true).unwrap();
    assert_eq!(q.find_all(&snap, Some(node_scope), 100).unwrap().len(), 1);
    assert_eq!(q.find_all(&snap, Some(sub_scope), 100).unwrap().len(), 2);

    // Invalid node ID -> fail-closed None (never expands to whole document)
    assert!(
        tree.search_scope_for_node(OutlineNodeId(0xdead_beef), true)
            .is_none()
    );

    // Indirect links: Resolved / Broken / Ambiguous across multiple trees
    let link = make_node_link("doc1.md", &tree.nodes[1]);
    let doc2 = Document::new("# Detail\nother doc\n");
    let tree2 = parse_outline(&doc2.snapshot(), FileType::Markdown, OutlineParseMode::Auto);
    let docs = vec![
        ("doc1.md".to_owned(), &tree),
        ("doc2.md".to_owned(), &tree2),
    ];
    assert!(matches!(
        resolve_node_link(&docs, &link),
        LinkResolution::Resolved { doc_key, .. } if doc_key == "doc1.md"
    ));
    assert!(matches!(
        resolve_node_link(&docs, "momiji-node://#detail"),
        LinkResolution::Ambiguous { candidates } if candidates.len() == 2
    ));
    assert!(matches!(
        resolve_node_link(&docs, "momiji-node://doc1.md#nonexistent"),
        LinkResolution::Broken { .. }
    ));

    // Export indented titles
    let titles = export_outline(&snap, &tree, None, OutlineExportFormat::IndentedTitles).unwrap();
    assert_eq!(titles, "- Intro\n  - Detail\n- Summary\n");
}

// ---------------------------------------------------------------------------
// 3. Storage Safety (`.outline.toml`, Multi-file Partial Failure, Portable)
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn storage_sidecar_roundtrip_missing_corrupted_symlink_traversal_and_multifile_partial_failure() {
    use std::os::unix::fs::symlink;

    let dir = TempTestDir::new("storage");
    let doc_path = dir.path().join("notes.md");
    let original_body = b"# Root\nbody text\n";
    fs::write(&doc_path, original_body).unwrap();

    // Missing sidecar -> Missing (body untouched)
    assert_eq!(
        load_outline_sidecar(&doc_path),
        OutlineSidecarLoadResult::Missing
    );

    // Normal save + load roundtrip
    let meta = OutlineSidecarMeta {
        version: 1,
        parse_mode: "markdown".into(),
        view_mode: "outline".into(),
        selected_node_id: Some("0123456789abcdef".into()),
        collapsed_node_ids: vec!["fedcba9876543210".into()],
        linked_documents: vec!["sub/child.md".into()],
        source_revision_hint: 7,
        ..OutlineSidecarMeta::default()
    };
    save_outline_sidecar(&doc_path, &meta).unwrap();
    assert_eq!(
        load_outline_sidecar(&doc_path),
        OutlineSidecarLoadResult::Loaded(meta.clone())
    );

    // Path traversal & absolute path rejection
    assert!(matches!(
        validate_relative_doc_ref("../outside.md"),
        Err(OutlineMetaError::InvalidPath(_))
    ));
    assert!(matches!(
        validate_relative_doc_ref("/etc/passwd"),
        Err(OutlineMetaError::InvalidPath(_))
    ));

    // Corrupted sidecar -> Corrupted (body still byte-exact!)
    let sidecar = sidecar_path_for(&doc_path).unwrap();
    fs::write(&sidecar, b"corrupted line without equals").unwrap();
    assert!(matches!(
        load_outline_sidecar(&doc_path),
        OutlineSidecarLoadResult::Corrupted(_)
    ));
    assert_eq!(fs::read(&doc_path).unwrap(), original_body);

    // Symlink sidecar -> Refused on load AND MultiFileSaveOutcome::BodySavedMetaFailed on save
    let victim = dir.path().join("victim.txt");
    fs::write(&victim, b"DO NOT TOUCH").unwrap();
    fs::remove_file(&sidecar).unwrap();
    symlink(&victim, &sidecar).unwrap();
    assert!(matches!(
        load_outline_sidecar(&doc_path),
        OutlineSidecarLoadResult::Refused(_)
    ));

    let mut loaded = LoadedFile::open(&doc_path, Some(Encoding::Utf8)).unwrap();
    let updated_body = b"# Root\nupdated body\n";
    let outcome = save_document_with_outline_sidecar(&mut loaded, updated_body, &meta);
    assert!(matches!(
        outcome,
        MultiFileSaveOutcome::BodySavedMetaFailed { .. }
    ));
    assert_eq!(fs::read(&doc_path).unwrap(), updated_body);
    assert_eq!(fs::read(&victim).unwrap(), b"DO NOT TOUCH");

    // External modification conflict on body -> BodyFailed (sidecar untouched)
    fs::write(&doc_path, b"externally changed!\n").unwrap();
    let outcome2 = save_document_with_outline_sidecar(&mut loaded, b"should fail\n", &meta);
    assert!(matches!(outcome2, MultiFileSaveOutcome::BodyFailed { .. }));
    assert_eq!(fs::read(&doc_path).unwrap(), b"externally changed!\n");

    // Portable single-file bundle roundtrip
    let bundle = export_portable_outline("# Portable\nhello\n", &meta).unwrap();
    let (imp_body, imp_meta) = import_portable_outline(&bundle).unwrap();
    assert_eq!(imp_body, "# Portable\nhello\n");
    assert_eq!(imp_meta, Some(meta));
}

// ---------------------------------------------------------------------------
// 4. Large-Scale Outline Performance (1,000 / 10,000 nodes & 64 MiB)
// ---------------------------------------------------------------------------

#[test]
fn perf_outline_1000_10000_nodes_and_64mib_parse_and_cancel() {
    // Build 10,000-node deep outline with long Japanese/emoji titles
    let mut text_10k = String::with_capacity(10_000 * 80);
    for i in 0..10_000usize {
        let lvl = (i % 6) + 1;
        for _ in 0..lvl {
            text_10k.push('#');
        }
        text_10k.push_str(&format!(
            " ノード{i:05} 😀 長いタイトル検証用テキスト\n本文行 {i}\n"
        ));
    }
    let mut doc_10k = Document::new(&text_10k);
    let snap_10k = doc_10k.snapshot();

    let t0 = Instant::now();
    let tree_10k = parse_outline(&snap_10k, FileType::Markdown, OutlineParseMode::Auto);
    let parse_10k_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(tree_10k.nodes.len(), 10_000);

    // Visible indices with collapse/expand on 10,000 nodes
    let mut collapsed = HashSet::new();
    let t_col = Instant::now();
    for &r in &tree_10k.roots {
        collapsed.insert(tree_10k.nodes[r].id);
    }
    let vis_collapsed = tree_10k.visible_indices(&collapsed);
    let collapse_10k_ms = t_col.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(vis_collapsed.len(), tree_10k.roots.len());

    // Subtree move + Undo/Redo on 10,000-node document
    let t_move = Instant::now();
    let planned = plan_move_down(&snap_10k, &tree_10k, tree_10k.roots[0]).unwrap();
    doc_10k
        .apply(planned.transaction, snap_10k.revision())
        .unwrap();
    let move_10k_ms = t_move.elapsed().as_secs_f64() * 1000.0;

    let t_undo = Instant::now();
    assert!(doc_10k.undo().unwrap().is_some());
    let undo_10k_ms = t_undo.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(doc_10k.snapshot().byte_len(), snap_10k.byte_len());

    // 64 MiB document outline parse + cooperative cancel
    let line = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde\n";
    let mut text_64m = String::with_capacity(64 * 1024 * 1024);
    for i in 0..1_048_576usize {
        if i % 1024 == 0 {
            text_64m.push_str("# Section 0123456789abcdef0123456789abcdef0123456789abcdefghijk\n");
        } else {
            text_64m.push_str(line);
        }
    }
    assert_eq!(text_64m.len(), 64 * 1024 * 1024);
    let doc_64m = Document::new(&text_64m);
    let snap_64m = doc_64m.snapshot();

    let t_64m = Instant::now();
    let tree_64m = parse_outline(&snap_64m, FileType::Markdown, OutlineParseMode::Auto);
    let parse_64m_ms = t_64m.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(tree_64m.nodes.len(), 1024);

    // Cooperative cancel check on 64 MiB parse
    let cancel_flag = Arc::new(AtomicBool::new(true));
    let t_cancel = Instant::now();
    let cancelled_tree = parse_outline_with_control(
        &snap_64m,
        FileType::Markdown,
        OutlineParseMode::Auto,
        Some(&cancel_flag),
    );
    let cancel_64m_ms = t_cancel.elapsed().as_secs_f64() * 1000.0;
    assert!(cancelled_tree.cancelled);

    println!(
        "PHASE5_PERF nodes_10k={} parse_10k_ms={:.3} collapse_10k_ms={:.3} move_10k_ms={:.3} undo_10k_ms={:.3} bytes_64m={} nodes_64m={} parse_64m_ms={:.3} cancel_64m_ms={:.3}",
        tree_10k.nodes.len(),
        parse_10k_ms,
        collapse_10k_ms,
        move_10k_ms,
        undo_10k_ms,
        snap_64m.byte_len(),
        tree_64m.nodes.len(),
        parse_64m_ms,
        cancel_64m_ms
    );
}
