// SPDX-License-Identifier: Apache-2.0

//! Phase 5-FINAL-R3 deterministic regression tests (B-R2-01 & B-R2-02):
//! - B-R2-01: Verified title-rename aliasing, descendant propagation, `.outline.toml` persistence
//!   and backward compatibility, deletion tombstoning (never aliases to neighbor or reused title),
//!   Undo/Redo restoration, corrupted/cyclic metadata fail-closed, external-change preservation.
//! - B-R2-02: Strict flat TOML v1.0.0 subset parser rejecting duplicates, leading zeros, dotted
//!   hierarchical keys, string concatenation, invalid escapes/controls, and unsupported syntax
//!   while preserving original bytes untouched.

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use momiji_app::settings::{SettingsFileError, SettingsLayer};
use momiji_core::outline::{
    LinkResolution, OutlineLinkTracker, OutlineParseMode, make_node_link, parse_outline,
    plan_add_sibling, plan_delete_node, plan_rename_node, resolve_node_link_with_trackers,
};
use momiji_core::{Document, FileType};
use momiji_storage::outline_meta::{
    OutlineMetaError, OutlineSidecarLoadResult, OutlineSidecarMeta,
    load_outline_sidecar_with_handle, parse_outline_meta, save_outline_sidecar_checked,
    serialize_outline_meta, sidecar_path_for,
};

fn temp_dir(label: &str) -> PathBuf {
    let base = std::env::var_os("TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = base.join(format!(
        "momiji-p5r3-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

// ---------------------------------------------------------------------------
// B-R2-01: Verified link aliasing, persistence, and negative mis-link prevention
// ---------------------------------------------------------------------------

#[test]
fn br2_01_rename_chained_parent_descendants_and_sidecar_persistence() {
    let dir = temp_dir("br2-01-persist");
    let doc_path = dir.join("book.md");
    let initial = "# 第1章\n親本文\n## 第1節\n子本文\n### 第1項\n孫本文\n# 第2章\n次章\n";
    fs::write(&doc_path, initial).expect("write doc");

    let mut doc = Document::new(initial);
    let snap0 = doc.snapshot();
    let tree0 = parse_outline(
        &snap0,
        FileType::Markdown,
        OutlineParseMode::MarkdownHeadings,
    );
    let mut tracker = OutlineLinkTracker::default();

    let parent_link_orig = make_node_link("book.md", &tree0.nodes[0]);
    let child_link_orig = make_node_link("book.md", &tree0.nodes[1]);
    let grand_link_orig = make_node_link("book.md", &tree0.nodes[2]);

    // 1. Rename parent once ("第1章" -> "序章") -> parent, child, and grandchild IDs all change
    let p1 = plan_rename_node(&snap0, &tree0, 0, "序章").expect("rename 1");
    doc.apply(p1.transaction, snap0.revision())
        .expect("apply 1");
    let snap1 = doc.snapshot();
    let tree1 = parse_outline(
        &snap1,
        FileType::Markdown,
        OutlineParseMode::MarkdownHeadings,
    );
    tracker.reconcile_trees(&tree0, &tree1);

    // 2. Rename parent a second time ("序章" -> "導入") -> chained rename
    let p2 = plan_rename_node(&snap1, &tree1, 0, "導入").expect("rename 2");
    doc.apply(p2.transaction, snap1.revision())
        .expect("apply 2");
    let snap2 = doc.snapshot();
    let tree2 = parse_outline(
        &snap2,
        FileType::Markdown,
        OutlineParseMode::MarkdownHeadings,
    );
    tracker.reconcile_trees(&tree1, &tree2);

    // 3. Rename child directly ("第1節" -> "背景")
    let p3 = plan_rename_node(&snap2, &tree2, 1, "背景").expect("rename child");
    doc.apply(p3.transaction, snap2.revision())
        .expect("apply 3");
    let snap3 = doc.snapshot();
    let tree3 = parse_outline(
        &snap3,
        FileType::Markdown,
        OutlineParseMode::MarkdownHeadings,
    );
    tracker.reconcile_trees(&tree2, &tree3);

    // Verify all 3 original links resolve to exact renamed nodes in memory
    let docs = vec![("book.md".to_owned(), &tree3, &tracker)];
    assert!(matches!(
        resolve_node_link_with_trackers(&docs, &parent_link_orig),
        LinkResolution::Resolved { node_id, .. } if node_id == tree3.nodes[0].id
    ));
    assert!(matches!(
        resolve_node_link_with_trackers(&docs, &child_link_orig),
        LinkResolution::Resolved { node_id, .. } if node_id == tree3.nodes[1].id
    ));
    assert!(matches!(
        resolve_node_link_with_trackers(&docs, &grand_link_orig),
        LinkResolution::Resolved { node_id, .. } if node_id == tree3.nodes[2].id
    ));

    // 4. Persist to `.outline.toml` and reload in a completely fresh session (simulating restart)
    let (aliases, deleted) = tracker.to_meta_pairs();
    let meta = OutlineSidecarMeta {
        view_mode: "outline".to_owned(),
        selected_node_id: Some(tree3.nodes[1].id.to_string()),
        node_id_aliases: aliases,
        deleted_node_ids: deleted,
        ..OutlineSidecarMeta::default()
    };
    let (_, handle_opt) = load_outline_sidecar_with_handle(&doc_path);
    let mut handle = handle_opt.expect("missing handle");
    save_outline_sidecar_checked(&mut handle, &meta).expect("save sidecar");

    let (reloaded_res, _) = load_outline_sidecar_with_handle(&doc_path);
    let reloaded_meta = match reloaded_res {
        OutlineSidecarLoadResult::Loaded(m) => m,
        other => panic!("expected Loaded sidecar, got {other:?}"),
    };
    let restored_tracker = OutlineLinkTracker::from_meta_pairs(
        &reloaded_meta.node_id_aliases,
        &reloaded_meta.deleted_node_ids,
    )
    .expect("restore tracker");

    let restored_docs = vec![("book.md".to_owned(), &tree3, &restored_tracker)];
    assert!(matches!(
        resolve_node_link_with_trackers(&restored_docs, &parent_link_orig),
        LinkResolution::Resolved { node_id, .. } if node_id == tree3.nodes[0].id
    ));
    assert!(matches!(
        resolve_node_link_with_trackers(&restored_docs, &child_link_orig),
        LinkResolution::Resolved { node_id, .. } if node_id == tree3.nodes[1].id
    ));
    assert!(matches!(
        resolve_node_link_with_trackers(&restored_docs, &grand_link_orig),
        LinkResolution::Resolved { node_id, .. } if node_id == tree3.nodes[2].id
    ));

    // 5. Backward compatibility: legacy `.outline.toml` without alias/deleted keys loads cleanly
    let legacy_toml = "version = 1\nparse_mode = \"auto\"\nview_mode = \"outline\"\nsource_revision_hint = 1\ncollapsed_node_ids = []\nlinked_documents = []\n";
    let legacy_meta = parse_outline_meta(legacy_toml).expect("parse legacy sidecar");
    assert!(legacy_meta.node_id_aliases.is_empty());
    assert!(legacy_meta.deleted_node_ids.is_empty());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn br2_01_deleted_node_and_reused_title_never_misresolve() {
    let initial = "# 章A\n本文A\n# 章B\n本文B\n# 章C\n本文C\n";
    let mut doc = Document::new(initial);
    let snap0 = doc.snapshot();
    let tree0 = parse_outline(
        &snap0,
        FileType::Markdown,
        OutlineParseMode::MarkdownHeadings,
    );
    let mut tracker = OutlineLinkTracker::default();
    let link_b = make_node_link("doc.md", &tree0.nodes[1]);

    // 1. Delete "章B" -> link_b MUST be Broken (never alias to 章A or 章C!)
    let del = plan_delete_node(&snap0, &tree0, 1).expect("plan delete");
    doc.apply(del.transaction, snap0.revision())
        .expect("apply delete");
    let snap1 = doc.snapshot();
    let tree1 = parse_outline(
        &snap1,
        FileType::Markdown,
        OutlineParseMode::MarkdownHeadings,
    );
    tracker.reconcile_trees(&tree0, &tree1);

    let docs1 = vec![("doc.md".to_owned(), &tree1, &tracker)];
    assert!(
        matches!(
            resolve_node_link_with_trackers(&docs1, &link_b),
            LinkResolution::Broken { .. }
        ),
        "deleted node link must be Broken, never jump to neighbor"
    );

    // 2. Add a brand new node reusing the exact title "章B" -> old link_b MUST STILL be Broken!
    let add = plan_add_sibling(&snap1, &tree1, Some(0), "章B").expect("re-add 章B");
    doc.apply(add.transaction, snap1.revision())
        .expect("apply add");
    let snap2 = doc.snapshot();
    let tree2 = parse_outline(
        &snap2,
        FileType::Markdown,
        OutlineParseMode::MarkdownHeadings,
    );
    tracker.reconcile_trees(&tree1, &tree2);

    let docs2 = vec![("doc.md".to_owned(), &tree2, &tracker)];
    assert!(
        matches!(
            resolve_node_link_with_trackers(&docs2, &link_b),
            LinkResolution::Broken { .. }
        ),
        "new node reusing deleted title must NOT hijack old link"
    );

    // 3. Rename "章A" -> "改題A", then add a new node reusing old title "章A":
    //    old link_a MUST still resolve to "改題A", NOT the newly added "章A"!
    let mut doc2 = Document::new("# 章A\n元A\n# 章Z\n元Z\n");
    let s0 = doc2.snapshot();
    let t0 = parse_outline(&s0, FileType::Markdown, OutlineParseMode::MarkdownHeadings);
    let mut tr2 = OutlineLinkTracker::default();
    let link_a = make_node_link("d2.md", &t0.nodes[0]);

    let ren = plan_rename_node(&s0, &t0, 0, "改題A").expect("rename A");
    doc2.apply(ren.transaction, s0.revision()).expect("apply");
    let s1 = doc2.snapshot();
    let t1 = parse_outline(&s1, FileType::Markdown, OutlineParseMode::MarkdownHeadings);
    tr2.reconcile_trees(&t0, &t1);

    let add_dup = plan_add_sibling(&s1, &t1, Some(1), "章A").expect("add new 章A");
    doc2.apply(add_dup.transaction, s1.revision())
        .expect("apply");
    let s2 = doc2.snapshot();
    let t2 = parse_outline(&s2, FileType::Markdown, OutlineParseMode::MarkdownHeadings);
    tr2.reconcile_trees(&t1, &t2);

    let docs_reuse = vec![("d2.md".to_owned(), &t2, &tr2)];
    assert!(
        matches!(
            resolve_node_link_with_trackers(&docs_reuse, &link_a),
            LinkResolution::Resolved { node_id, .. } if node_id == t2.nodes[0].id
        ),
        "old link must resolve to renamed node '改題A', never to newly added '章A'"
    );
}

#[test]
fn br2_01_undo_redo_and_corrupted_cyclic_metadata_fail_closed() {
    let mut doc = Document::new("# 元章\n本文\n# 他章\n他本文\n");
    let s0 = doc.snapshot();
    let t0 = parse_outline(&s0, FileType::Markdown, OutlineParseMode::MarkdownHeadings);
    let mut tracker = OutlineLinkTracker::default();
    let orig_link = make_node_link("u.md", &t0.nodes[0]);

    // Delete node 0 -> Broken; Undo -> restored and Resolved; Redo -> Broken again
    let del = plan_delete_node(&s0, &t0, 0).expect("del");
    doc.apply(del.transaction, s0.revision()).expect("apply");
    let s1 = doc.snapshot();
    let t1 = parse_outline(&s1, FileType::Markdown, OutlineParseMode::MarkdownHeadings);
    tracker.reconcile_trees(&t0, &t1);
    assert!(matches!(
        resolve_node_link_with_trackers(&[("u.md".to_owned(), &t1, &tracker)], &orig_link),
        LinkResolution::Broken { .. }
    ));

    doc.undo().expect("undo delete");
    let s2 = doc.snapshot();
    let t2 = parse_outline(&s2, FileType::Markdown, OutlineParseMode::MarkdownHeadings);
    tracker.reconcile_trees(&t1, &t2);
    assert!(matches!(
        resolve_node_link_with_trackers(&[("u.md".to_owned(), &t2, &tracker)], &orig_link),
        LinkResolution::Resolved { node_id, .. } if node_id == t0.nodes[0].id
    ));

    doc.redo().expect("redo delete");
    let s3 = doc.snapshot();
    let t3 = parse_outline(&s3, FileType::Markdown, OutlineParseMode::MarkdownHeadings);
    tracker.reconcile_trees(&t2, &t3);
    assert!(matches!(
        resolve_node_link_with_trackers(&[("u.md".to_owned(), &t3, &tracker)], &orig_link),
        LinkResolution::Broken { .. }
    ));

    // Corrupted / cyclic / self-referential `.outline.toml` aliases MUST fail closed
    let cyclic_toml = "version = 1\nnode_id_aliases = [\"0000000000000001:0000000000000002\", \"0000000000000002:0000000000000001\"]\n";
    assert!(matches!(
        parse_outline_meta(cyclic_toml),
        Err(OutlineMetaError::CorruptedMetadata(_))
    ));
    let self_loop = "version = 1\nnode_id_aliases = [\"0000000000000001:0000000000000001\"]\n";
    assert!(matches!(
        parse_outline_meta(self_loop),
        Err(OutlineMetaError::CorruptedMetadata(_))
    ));
    let bad_hex = "version = 1\nnode_id_aliases = [\"not-hex:0000000000000001\"]\n";
    assert!(matches!(
        parse_outline_meta(bad_hex),
        Err(OutlineMetaError::CorruptedMetadata(_))
    ));

    // External modification of sidecar preserves external file on save failure
    let dir = temp_dir("br2-01-ext");
    let doc_path = dir.join("note.md");
    fs::write(&doc_path, "# A\n").expect("write doc");
    let sc_path = sidecar_path_for(&doc_path).expect("sidecar path");
    let initial_sc = serialize_outline_meta(&OutlineSidecarMeta::default()).expect("ser");
    fs::write(&sc_path, &initial_sc).expect("seed sidecar");
    let (_, handle_opt) = load_outline_sidecar_with_handle(&doc_path);
    let mut handle = handle_opt.expect("handle");
    let external_sc = "version = 1\nparse_mode = \"markdown\"\nview_mode = \"outline\"\nsource_revision_hint = 99\ncollapsed_node_ids = []\nlinked_documents = []\n";
    fs::write(&sc_path, external_sc).expect("external modify sidecar");
    let err = save_outline_sidecar_checked(&mut handle, &OutlineSidecarMeta::default())
        .expect_err("must detect external modification");
    assert!(matches!(err, OutlineMetaError::Save(_)));
    assert_eq!(fs::read_to_string(&sc_path).expect("read"), external_sc);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn br2_01_duplicate_titles_multi_doc_and_ambiguous_links() {
    let d1 = Document::new("# 共通\nA1\n# 共通\nA2\n");
    let d2 = Document::new("# 共通\nB1\n");
    let s1 = d1.snapshot();
    let s2 = d2.snapshot();
    let t1 = parse_outline(&s1, FileType::Markdown, OutlineParseMode::MarkdownHeadings);
    let t2 = parse_outline(&s2, FileType::Markdown, OutlineParseMode::MarkdownHeadings);
    let tr1 = OutlineLinkTracker::default();
    let tr2 = OutlineLinkTracker::default();
    let docs = vec![
        ("d1.md".to_owned(), &t1, &tr1),
        ("d2.md".to_owned(), &t2, &tr2),
    ];

    // Exact ID links distinguish duplicate titles in same doc and across docs
    let l1_second = make_node_link("d1.md", &t1.nodes[1]);
    assert!(matches!(
        resolve_node_link_with_trackers(&docs, &l1_second),
        LinkResolution::Resolved { doc_key, node_id, .. }
            if doc_key == "d1.md" && node_id == t1.nodes[1].id
    ));
    let l2_first = make_node_link("d2.md", &t2.nodes[0]);
    assert!(matches!(
        resolve_node_link_with_trackers(&docs, &l2_first),
        LinkResolution::Resolved { doc_key, node_id, .. }
            if doc_key == "d2.md" && node_id == t2.nodes[0].id
    ));

    // Unqualified link matching identical ID/slug across both documents -> Ambiguous (fail-closed)
    let unqualified = format!("momiji-node://#共通@{}", t1.nodes[0].id);
    assert!(matches!(
        resolve_node_link_with_trackers(&docs, &unqualified),
        LinkResolution::Ambiguous { candidates } if candidates.len() == 2
    ));
}

// ---------------------------------------------------------------------------
// B-R2-02: Strict TOML parsing & original file preservation
// ---------------------------------------------------------------------------

#[test]
fn br2_02_toml_rejects_all_invalid_syntax_and_preserves_original_bytes() {
    let dir = temp_dir("br2-02-invalid");
    let cases: [(&str, &str); 18] = [
        (
            "dup_key",
            "schema_version = 1\n\"editor.font_size\" = 15\n\"editor.font_size\" = 18\n",
        ),
        (
            "dup_schema",
            "schema_version = 1\nschema_version = 1\n\"editor.font_size\" = 15\n",
        ),
        ("leading_zero_int", "schema_version = 1\nfoo = 01\n"),
        ("leading_zero_neg", "schema_version = 1\nfoo = -01\n"),
        ("leading_zero_schema", "schema_version = 01\n"),
        ("bad_float_dot_start", "schema_version = 1\nfoo = .5\n"),
        ("bad_float_dot_end", "schema_version = 1\nfoo = 1.\n"),
        ("bad_float_lead_zero", "schema_version = 1\nfoo = 01.5\n"),
        ("bad_float_nan", "schema_version = 1\nfoo = nan\n"),
        (
            "dotted_bare_key",
            "schema_version = 1\neditor.font_size = 15\n",
        ),
        (
            "dotted_quoted_key",
            "schema_version = 1\n\"editor\".font_size = 15\n",
        ),
        ("string_concat", "schema_version = 1\nfoo = \"a\" \"b\"\n"),
        ("trailing_token", "schema_version = 1\nfoo = \"a\" bar\n"),
        ("invalid_escape", "schema_version = 1\nfoo = \"\\x20\"\n"),
        ("unterminated_quote", "schema_version = 1\nfoo = \"abc\n"),
        (
            "raw_control_char",
            "schema_version = 1\nfoo = \"a\u{0007}b\"\n",
        ),
        (
            "datetime_unsupported",
            "schema_version = 1\nd = 2026-11-29T00:00:00Z\n",
        ),
        (
            "multiline_unsupported",
            "schema_version = 1\nfoo = \"\"\"abc\"\"\"\n",
        ),
    ];

    for (name, body) in cases {
        let path = dir.join(format!("{name}.toml"));
        fs::write(&path, body).expect("write case");
        let err = SettingsLayer::load_checked(&path)
            .expect_err(&format!("case '{name}' must be rejected"));
        assert!(
            matches!(err, SettingsFileError::Corrupted(_)),
            "case '{name}' returned unexpected error: {err}"
        );
        // Original file bytes must remain completely untouched
        assert_eq!(
            fs::read(&path).expect("read original"),
            body.as_bytes(),
            "case '{name}' modified original file"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn br2_02_toml_preserves_valid_momiji_settings_unicode_escapes_and_types() {
    let dir = temp_dir("br2-02-valid");
    let path = dir.join("settings.toml");
    let seed = concat!(
        "schema_version = 1\n",
        "\"ui.language\" = \"ja\"\n",
        "\"editor.font_size\" = 15\n",
        "\"editor.show_ruler\" = true\n",
        "\"outline.show_ruler\" = false\n",
        "\"custom.unicode\" = \"日本語🍁\\n2行目\\t\\\"引用\\\"\\\\バックスラッシュ\"\n",
        "\"custom.str_int\" = \"123\"\n",
        "\"custom.num_int\" = 123\n",
        "\"custom.str_bool\" = \"true\"\n",
        "\"custom.val_bool\" = true\n",
        "\"custom.neg_int\" = -7\n",
        "\"custom.float_ok\" = 1.5\n",
        "\"custom.exp_ok\" = 1e3\n",
        "'custom.literal.key' = 'raw\\path'\n",
    );
    fs::write(&path, seed).expect("seed");

    let (loaded, mut handle) = SettingsLayer::load_checked(&path).expect("load valid");
    let mut layer = loaded.expect("layer");
    layer
        .entries_mut()
        .insert("editor.font_size".into(), "17".into());
    layer.save_checked(&mut handle).expect("save valid");

    let saved = fs::read_to_string(&path).expect("read saved");
    assert!(saved.contains("\"custom.str_int\" = \"123\"\n"));
    assert!(saved.contains("\"custom.num_int\" = 123\n"));
    assert!(saved.contains("\"custom.str_bool\" = \"true\"\n"));
    assert!(saved.contains("\"custom.val_bool\" = true\n"));
    assert!(saved.contains("\"custom.neg_int\" = -7\n"));
    assert!(saved.contains("\"custom.float_ok\" = 1.5\n"));
    assert!(saved.contains("\"custom.exp_ok\" = 1e3\n"));
    assert!(saved.contains("\"custom.literal.key\" = \"raw\\\\path\"\n"));

    let (reloaded, _) = SettingsLayer::load_checked(&path).expect("reload");
    let reloaded = reloaded.expect("reloaded");
    assert_eq!(
        reloaded.entries().get("custom.unicode").map(String::as_str),
        Some("日本語🍁\n2行目\t\"引用\"\\バックスラッシュ")
    );
    assert_eq!(
        reloaded
            .entries()
            .get("custom.literal.key")
            .map(String::as_str),
        Some("raw\\path")
    );

    let _ = fs::remove_dir_all(&dir);
}
