// SPDX-License-Identifier: Apache-2.0

//! Phase 5-FINAL regression test suite covering:
//! - NV-R2-01: Per-node body editing safety (empty body nodes, boundary guards, single Undo/Redo,
//!   Japanese/emoji/combining/mixed EOL preservation, adjacent node immutability)
//! - NV-R2-02: Cross-document & intra-document node link resolution, ambiguity/broken rejection,
//!   and `linked_documents` relative path persistence round-trip
//! - §8: Sakura-compatible mouse double-click word selection (`word_range_at`) & triple-click line selection
//! - §5-§10: Sakura cream theme, ruler/line-number/visible-character/font-size settings resolution
//!   and atomic file persistence round-trip (preserving unknown keys)

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use momiji_app::settings::{
    CompatibilityProfile, DEFAULT_FONT_SIZE, FONT_SIZE_KEY, MAX_FONT_SIZE, MIN_FONT_SIZE,
    OperatingSystem, ResolvedSettings, SETTINGS_SCHEMA_VERSION, SHOW_EOF_KEY,
    SHOW_FULLWIDTH_SPACES_KEY, SHOW_LINE_NUMBERS_KEY, SHOW_NEWLINES_KEY, SHOW_RULER_KEY,
    SHOW_SPACES_KEY, SHOW_TABS_KEY, SettingsLayer, SettingsLayers, THEME_KEY, Theme,
};
use momiji_core::ops::word_range_at;
use momiji_core::outline::{
    LinkResolution, OutlineParseMode, make_node_link, parse_outline, resolve_node_link,
};
use momiji_core::{BytePos, Document, Edit, FileType, LineIndex, Selection, Transaction};
use momiji_storage::outline_meta::{
    OutlineSidecarLoadResult, OutlineSidecarMeta, load_outline_sidecar, save_outline_sidecar,
    validate_relative_doc_ref,
};

fn external_temp_dir(tag: &str) -> PathBuf {
    let base = std::env::var_os("MOMIJI_EXTERNAL_TMP")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = base.join(format!("momiji-p5fin-{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn nv_r2_01_empty_body_node_editing_preserves_headings_and_adjacent_nodes() {
    // Mixed EOL (LF + CRLF), empty body node between headings, Japanese + emoji + combining.
    let initial = "# 第1章\n# 第2章\r\n本文2🌸e\u{0301}\r\n# 第3章";
    let mut doc = Document::new(initial);
    let snap = doc.snapshot();
    let tree = parse_outline(
        &snap,
        FileType::Markdown,
        OutlineParseMode::MarkdownHeadings,
    );
    assert_eq!(tree.nodes.len(), 3);

    // Node 0 ("# 第1章") has an empty body right before "# 第2章".
    let n0 = &tree.nodes[0];
    assert_eq!(n0.body_range.start, n0.body_range.end);

    // Inserting into empty body node 0 with trailing newline guard preserves "# 第2章" untouched
    // in a single atomic transaction (single Undo restores exact original document).
    let insert_pos = n0.body_range.start;
    let payload = "新規本文1\n".to_owned();
    let caret = BytePos(insert_pos.0 + "新規本文1".len());
    doc.apply(
        Transaction {
            edits: vec![Edit {
                range: insert_pos..insert_pos,
                replacement: payload,
            }],
            selections: Some(vec![Selection::caret(caret)]),
        },
        snap.revision(),
    )
    .expect("apply empty-body edit");

    let after = doc.snapshot();
    let after_text = after.text(BytePos(0)..BytePos(after.byte_len())).unwrap();
    assert_eq!(
        after_text,
        "# 第1章\n新規本文1\n# 第2章\r\n本文2🌸e\u{0301}\r\n# 第3章"
    );

    // Reparse verifies node 0 now owns "新規本文1\n" and node 1 & 2 are intact.
    let tree2 = parse_outline(
        &after,
        FileType::Markdown,
        OutlineParseMode::MarkdownHeadings,
    );
    assert_eq!(tree2.nodes.len(), 3);
    assert_eq!(
        after.text(tree2.nodes[0].body_range.clone()).unwrap(),
        "新規本文1\n"
    );
    assert_eq!(
        after.text(tree2.nodes[1].body_range.clone()).unwrap(),
        "本文2🌸e\u{0301}\r\n"
    );

    // Single Undo restores exact byte-for-byte initial document.
    assert!(doc.undo().expect("undo").is_some());
    let undone = doc.snapshot();
    assert_eq!(
        undone.text(BytePos(0)..BytePos(undone.byte_len())).unwrap(),
        initial
    );
    assert!(doc.redo().expect("redo").is_some());
    let redone = doc.snapshot();
    assert_eq!(
        redone.text(BytePos(0)..BytePos(redone.byte_len())).unwrap(),
        after_text
    );
}

#[test]
fn nv_r2_02_node_links_and_linked_documents_persistence_roundtrip() {
    let dir = external_temp_dir("nv-r2-02");
    let doc_a = dir.join("spec.md");
    fs::write(&doc_a, "# 概要\n本文A\n## 詳細\n詳細A\n").unwrap();

    // Save linked_documents in sidecar and verify round-trip restoration.
    let meta = OutlineSidecarMeta {
        view_mode: "outline".into(),
        parse_mode: "markdown".into(),
        linked_documents: vec!["sub/ref.md".into(), "notes.md".into()],
        ..Default::default()
    };
    save_outline_sidecar(&doc_a, &meta).expect("save sidecar with linked_documents");
    match load_outline_sidecar(&doc_a) {
        OutlineSidecarLoadResult::Loaded(loaded) => {
            assert_eq!(loaded.linked_documents, vec!["sub/ref.md", "notes.md"]);
        }
        other => panic!("expected Loaded sidecar, got {other:?}"),
    }

    // Unsafe relative paths are strictly rejected.
    assert!(validate_relative_doc_ref("../escape.md").is_err());
    assert!(validate_relative_doc_ref("/etc/passwd").is_err());
    assert!(validate_relative_doc_ref("").is_err());

    // Intra-document, cross-document, ambiguous, and broken link resolution.
    let d1 = Document::new("# 概要\n本文1\n## 実装\n実装1\n");
    let d2 = Document::new("# 概要\n本文2\n## 実装\n実装2\n");
    let t1 = parse_outline(
        &d1.snapshot(),
        FileType::Markdown,
        OutlineParseMode::MarkdownHeadings,
    );
    let t2 = parse_outline(
        &d2.snapshot(),
        FileType::Markdown,
        OutlineParseMode::MarkdownHeadings,
    );
    let docs = vec![
        ("alpha/doc.md".to_owned(), &t1),
        ("beta/doc.md".to_owned(), &t2),
    ];
    let link_self = make_node_link("alpha/doc.md", &t1.nodes[1]);
    let link_other = make_node_link("beta/doc.md", &t2.nodes[1]);
    assert!(matches!(
        resolve_node_link(&docs, &link_self),
        LinkResolution::Resolved { ref doc_key, node_id, .. }
            if doc_key == "alpha/doc.md" && node_id == t1.nodes[1].id
    ));
    assert!(matches!(
        resolve_node_link(&docs, &link_other),
        LinkResolution::Resolved { ref doc_key, node_id, .. }
            if doc_key == "beta/doc.md" && node_id == t2.nodes[1].id
    ));
    assert!(matches!(
        resolve_node_link(&docs, &format!("momiji-node://#@{}", t1.nodes[1].id)),
        LinkResolution::Ambiguous { candidates } if candidates.len() == 2
    ));
    assert!(matches!(
        resolve_node_link(&docs, "momiji-node://missing/doc.md#none"),
        LinkResolution::Broken { .. }
    ));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn section_8_sakura_word_and_line_selection_boundaries() {
    let text = "fn my_func_42(arg: &str) { /* 漢字ひらがなカタカナｶﾀｶﾅ ＡＢＣ１２３ 🌸e\u{0301} */ }\r\n\nlast";
    let doc = Document::new(text);
    let snap = doc.snapshot();

    // Rust identifier with underscore & digits.
    let id_pos = BytePos(text.find("func").unwrap());
    let id_range = word_range_at(&snap, id_pos).unwrap();
    assert_eq!(snap.text(id_range).unwrap(), "my_func_42");

    // Kanji run.
    let kanji_pos = BytePos(text.find("漢字").unwrap());
    assert_eq!(
        snap.text(word_range_at(&snap, kanji_pos).unwrap()).unwrap(),
        "漢字"
    );

    // Hiragana run.
    let hira_pos = BytePos(text.find("ひらがな").unwrap());
    assert_eq!(
        snap.text(word_range_at(&snap, hira_pos).unwrap()).unwrap(),
        "ひらがな"
    );

    // Katakana (fullwidth + halfwidth contiguous run).
    let kata_pos = BytePos(text.find("カタカナ").unwrap());
    assert_eq!(
        snap.text(word_range_at(&snap, kata_pos).unwrap()).unwrap(),
        "カタカナｶﾀｶﾅ"
    );

    // Fullwidth alphanumeric run.
    let fw_pos = BytePos(text.find("ＡＢＣ").unwrap());
    assert_eq!(
        snap.text(word_range_at(&snap, fw_pos).unwrap()).unwrap(),
        "ＡＢＣ１２３"
    );

    // Emoji & combining cluster never split mid-grapheme.
    let emoji_pos = BytePos(text.find('🌸').unwrap());
    let emoji_range = word_range_at(&snap, emoji_pos).unwrap();
    assert!(snap.text(emoji_range).unwrap().contains('🌸'));

    // Empty line & final line without trailing newline.
    let empty_line_start = snap.line_range(LineIndex(1), false).unwrap().start;
    assert_eq!(
        word_range_at(&snap, empty_line_start).unwrap(),
        empty_line_start..empty_line_start
    );
    let last_line_start = snap.line_range(LineIndex(2), false).unwrap().start;
    assert_eq!(
        snap.text(word_range_at(&snap, last_line_start).unwrap())
            .unwrap(),
        "last"
    );

    // Triple-click logical line selection never splits CRLF.
    let l0 = snap.line_selection(LineIndex(0)).unwrap();
    let l0_text = snap.text(l0.range()).unwrap();
    assert!(l0_text.ends_with("\r\n"));
}

#[test]
fn section_5_to_10_settings_theme_ruler_visible_chars_and_persistence() {
    let dir = external_temp_dir("settings");
    let path = dir.join("settings.toml");

    let mut entries = BTreeMap::new();
    entries.insert(THEME_KEY.into(), "sakura".into());
    entries.insert(FONT_SIZE_KEY.into(), "19".into());
    entries.insert(SHOW_RULER_KEY.into(), "false".into());
    entries.insert(SHOW_LINE_NUMBERS_KEY.into(), "true".into());
    entries.insert(SHOW_SPACES_KEY.into(), "false".into());
    entries.insert(SHOW_FULLWIDTH_SPACES_KEY.into(), "true".into());
    entries.insert(SHOW_TABS_KEY.into(), "true".into());
    entries.insert(SHOW_NEWLINES_KEY.into(), "false".into());
    entries.insert(SHOW_EOF_KEY.into(), "true".into());
    entries.insert("custom.unknown_key".into(), "preserved_value".into());

    let layer = SettingsLayer::new(SETTINGS_SCHEMA_VERSION, entries).unwrap();
    layer.save_to_file(&path).expect("save settings");

    let reloaded = SettingsLayer::load_from_file(&path)
        .expect("load settings")
        .expect("settings file exists");
    assert_eq!(
        reloaded
            .entries()
            .get("custom.unknown_key")
            .map(String::as_str),
        Some("preserved_value")
    );

    let resolved = ResolvedSettings::resolve(
        OperatingSystem::MacOs,
        CompatibilityProfile::Momiji,
        SettingsLayers {
            user: Some(&reloaded),
            ..Default::default()
        },
    );
    assert_eq!(resolved.theme.value, Theme::Sakura);
    assert_eq!(resolved.font_size.value, 19);
    assert!(!resolved.show_ruler.value);
    assert!(resolved.show_line_numbers.value);
    assert!(!resolved.show_spaces.value);
    assert!(resolved.show_fullwidth_spaces.value);
    assert!(resolved.show_tabs.value);
    assert!(!resolved.show_newlines.value);
    assert!(resolved.show_eof.value);

    // Out-of-bounds font size is rejected and default (15) is preserved.
    let mut bad = BTreeMap::new();
    bad.insert(FONT_SIZE_KEY.into(), "999".into());
    let bad_layer = SettingsLayer::new(SETTINGS_SCHEMA_VERSION, bad).unwrap();
    let bad_resolved = ResolvedSettings::resolve(
        OperatingSystem::MacOs,
        CompatibilityProfile::Momiji,
        SettingsLayers {
            user: Some(&bad_layer),
            ..Default::default()
        },
    );
    assert_eq!(bad_resolved.font_size.value, DEFAULT_FONT_SIZE);
    const {
        assert!(MIN_FONT_SIZE <= DEFAULT_FONT_SIZE && DEFAULT_FONT_SIZE <= MAX_FONT_SIZE);
    }

    let _ = fs::remove_dir_all(&dir);
}
