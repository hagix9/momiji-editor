// SPDX-License-Identifier: Apache-2.0

//! Phase 6 comprehensive acceptance, security, data-integrity, and performance tests (AT-MD-01).

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use momiji_app::settings::{
    CompatibilityProfile, Issue, MARKDOWN_ALLOW_LOCAL_IMAGES_KEY, MARKDOWN_EXPORT_THEME_KEY,
    MARKDOWN_INITIAL_MODE_KEY, MARKDOWN_PREVIEW_FONT_SIZE_KEY, MARKDOWN_PREVIEW_THEME_KEY,
    MARKDOWN_SPLIT_RATIO_KEY, MARKDOWN_SYNC_SCROLL_KEY, MarkdownInitialMode, MarkdownPreviewTheme,
    OperatingSystem, ResolvedSettings, SETTINGS_SCHEMA_VERSION, SettingsLayer, SettingsLayers,
};
use momiji_app::{App, CommandArgs, CommandId, Mode};
use momiji_core::markdown::{
    ImageSource, LinkTarget, MarkdownBlockKind, MarkdownLimits, TableAlignment, classify_image_url,
    classify_link_url, parse_markdown_with_control, plan_toggle_task_checkbox,
    resolve_safe_local_asset,
};
use momiji_core::markdown_export::{
    ExportOptions, ExportTheme, export_markdown_to_html, export_markdown_to_pdf,
};
use momiji_core::mermaid::{
    MermaidDiagramKind, MermaidLimits, MermaidResult, parse_and_layout_mermaid,
};
use momiji_core::syntax::{FileType, TokenKind, highlight_line};
use momiji_core::{BytePos, Document};

fn temp_dir(tag: &str) -> PathBuf {
    let base = std::env::var_os("MOMIJI_EXTERNAL_TMP")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let unique = format!(
        "momiji-p6-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let dir = base.join(unique);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn p6_01_commonmark_gfm_all_approved_syntax_and_source_mapping() {
    let md = "\
# 見出し1 🍁
## 見出し2
### 見出し3

通常の段落 with **太字**, *斜体*, ~~打ち消し線~~, `inline_code`, 結合文字 e\u{0301}, 絵文字 👩‍💻, 脚注[^1]。

> 引用ブロック
> 2行目

---

- 箇条書き1
  - 入れ子項目
- [ ] タスク未完了
- [x] タスク完了

1. 番号付き1
2. 番号付き2

| 左揃え | 中央 | 右揃え |
| :--- | :---: | ---: |
| A | B | 100 |

```rust
fn hello() -> i32 { 42 }
```

```unknownlang
fallback plain code
```

[^1]: 脚注の説明テキスト
";
    let doc = Document::new(md);
    let snap = doc.snapshot();
    let parsed = parse_markdown_with_control(&snap, MarkdownLimits::default(), None);

    assert!(!parsed.cancelled);
    assert!(!parsed.truncated);
    assert_eq!(parsed.revision, snap.revision());
    assert_eq!(parsed.headings.len(), 3);
    assert_eq!(parsed.headings[0].level, 1);
    assert_eq!(parsed.headings[0].title, "見出し1 🍁");
    assert_eq!(parsed.headings[1].level, 2);
    assert_eq!(parsed.headings[2].level, 3);

    // Source byte/line mapping & anchor lookup
    let h2_byte = md.find("## 見出し2").unwrap();
    let h2_block = parsed.block_index_for_byte(h2_byte).expect("h2 block");
    assert_eq!(h2_block, parsed.headings[1].block_index);
    let range = parsed.source_range_for_block(h2_block).expect("range");
    assert!(range.start <= h2_byte && h2_byte < range.end);
    assert!(parsed.heading_for_anchor("#見出し2").is_some());
    assert!(!parsed.find_blocks_matching("入れ子項目").is_empty());

    // GFM table alignment & cells
    let has_table = parsed.blocks.iter().any(|b| {
        matches!(
            &b.kind,
            MarkdownBlockKind::Table { alignments, headers, rows, .. }
                if alignments == &[TableAlignment::Left, TableAlignment::Center, TableAlignment::Right]
                    && headers.len() == 3
                    && rows.len() == 1
        )
    });
    assert!(has_table);

    // Code block syntax highlighting reused + unknown language fallback
    let rust_highlighted = parsed.blocks.iter().any(|b| {
        matches!(
            &b.kind,
            MarkdownBlockKind::CodeBlock { language: Some(lang), highlighted_lines, .. }
                if lang == "rust" && !highlighted_lines.is_empty()
        )
    });
    assert!(rust_highlighted);
    let fallback_code = parsed.blocks.iter().any(|b| {
        matches!(
            &b.kind,
            MarkdownBlockKind::CodeBlock { language: Some(lang), highlighted_lines, .. }
                if lang == "unknownlang" && highlighted_lines.is_empty()
        )
    });
    assert!(fallback_code);
}

#[test]
fn p6_02_mermaid_native_layout_and_safety_limits() {
    let flow = "flowchart LR\n  A[開始] --> B{条件分岐}\n  B -->|OK| C([完了])\n  B -.->|NG| D((再試行))\n";
    let MermaidResult::Rendered(d) = parse_and_layout_mermaid(flow, MermaidLimits::default())
    else {
        panic!("flowchart LR should render");
    };
    assert_eq!(d.kind, MermaidDiagramKind::Flowchart);
    assert_eq!(d.nodes.len(), 4);
    assert_eq!(d.edges.len(), 3);

    let seq = "sequenceDiagram\n  actor U as ユーザー\n  participant M as Momiji\n  U->>M: 編集\n  M-->>U: プレビュー更新\n";
    let MermaidResult::Rendered(s) = parse_and_layout_mermaid(seq, MermaidLimits::default()) else {
        panic!("sequenceDiagram should render");
    };
    assert_eq!(s.kind, MermaidDiagramKind::Sequence);
    assert_eq!(s.lifelines.len(), 2);

    let st =
        "stateDiagram-v2\n  [*] --> Draft\n  Draft --> Published : 保存\n  Published --> [*]\n";
    let MermaidResult::Rendered(sd) = parse_and_layout_mermaid(st, MermaidLimits::default()) else {
        panic!("stateDiagram-v2 should render");
    };
    assert_eq!(sd.kind, MermaidDiagramKind::State);
    assert_eq!(sd.edges.len(), 3);

    // Malformed / unsupported / oversized definitions MUST fall back without panic
    assert!(matches!(
        parse_and_layout_mermaid("", MermaidLimits::default()),
        MermaidResult::Fallback { .. }
    ));
    assert!(matches!(
        parse_and_layout_mermaid("gantt\n  title X", MermaidLimits::default()),
        MermaidResult::Fallback { .. }
    ));
    let oversized = "flowchart TD\n".to_owned() + &"  A --> B\n".repeat(4000);
    assert!(matches!(
        parse_and_layout_mermaid(&oversized, MermaidLimits::default()),
        MermaidResult::Fallback { .. }
    ));
}

#[test]
fn p6_03_security_xss_html_unsafe_urls_images_and_path_traversal() {
    // Dangerous URL schemes MUST fail closed
    for bad in [
        "javascript:alert(1)",
        "JAVASCRIPT:alert(1)",
        "vbscript:msgbox(1)",
        "data:text/html,<script>alert(1)</script>",
        "file:///etc/passwd",
        "blob:https://example.com/123",
        "//evil.example/payload",
        "   ",
        "https://example.com/\x00bad",
    ] {
        assert!(
            matches!(classify_link_url(bad), LinkTarget::RejectedUnsafe { .. }),
            "expected unsafe link rejection for: {bad:?}"
        );
    }

    // Momiji node link remains strictly distinct from Markdown links
    assert!(matches!(
        classify_link_url("momiji-node://note.md#sec@0123456789abcdef"),
        LinkTarget::MomijiNodeLink(_)
    ));

    // Remote image MUST be blocked from automatic fetch; unsafe image schemes rejected
    assert!(matches!(
        classify_image_url("https://example.com/tracker.png"),
        ImageSource::RemoteBlocked { .. }
    ));
    assert!(matches!(
        classify_image_url("http://example.com/pixel.gif"),
        ImageSource::RemoteBlocked { .. }
    ));
    for bad_img in [
        "data:image/svg+xml,<svg onload=alert(1)>",
        "javascript:alert(1)",
        "file:///etc/passwd",
        "/etc/passwd",
        "//evil.example/a.png",
    ] {
        assert!(
            matches!(
                classify_image_url(bad_img),
                ImageSource::RejectedUnsafe { .. }
            ),
            "expected unsafe image rejection for: {bad_img:?}"
        );
    }

    // Path traversal & symlink escape prevention
    let dir = temp_dir("sec-assets");
    let root = dir.join("workspace");
    let outside = dir.join("secret.txt");
    fs::create_dir_all(root.join("images")).unwrap();
    fs::write(root.join("images/ok.png"), b"png-placeholder").unwrap();
    fs::write(&outside, b"TOP_SECRET").unwrap();

    assert!(resolve_safe_local_asset(&root, "images/ok.png").is_ok());
    assert!(resolve_safe_local_asset(&root, "../secret.txt").is_err());
    assert!(resolve_safe_local_asset(&root, "/etc/passwd").is_err());
    assert!(resolve_safe_local_asset(&root, "images/missing.png").is_err());

    #[cfg(unix)]
    {
        let link = root.join("images/escape.png");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert!(
            resolve_safe_local_asset(&root, "images/escape.png").is_err(),
            "symlink escaping allowed root must be refused"
        );
    }

    // Raw HTML & inline HTML MUST be escaped, never executed
    let xss_md = "<script>alert(1)</script>\n\n<iframe src=\"https://evil.test\"></iframe>\n\nText <img src=x onerror=alert(1)> end\n";
    let doc = Document::new(xss_md);
    let parsed = parse_markdown_with_control(&doc.snapshot(), MarkdownLimits::default(), None);
    let (html, rep) = export_markdown_to_html(&parsed, &ExportOptions::default());
    assert!(!html.contains("<script>"));
    assert!(!html.contains("<iframe"));
    assert!(!html.contains("<img "));
    assert!(html.contains("&lt;img src=x onerror=alert(1)&gt;"));
    assert!(html.contains("Content-Security-Policy"));
    assert!(rep.escaped_html_blocks >= 2);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p6_04_document_integrity_mode_switch_checkbox_undo_redo_and_readonly() {
    // Mixed CRLF + LF + UTF-8 BOM preserved byte-for-byte across mode switches & parsing
    let raw = "\u{feff}# タイトル\r\n\r\n- [ ] チェック項目\n本文行\r\n";
    let mut app = App::new();
    let doc_id = app.create_document(raw).unwrap();
    let view = app.add_view(doc_id, Mode::Text).unwrap();

    let rev0 = app.snapshot(view).unwrap().revision();
    let bytes0 = app
        .snapshot(view)
        .unwrap()
        .text(BytePos(0)..BytePos(app.snapshot(view).unwrap().byte_len()))
        .unwrap();

    // Switch Text -> Markdown -> Outline -> Text without modifying content/revision/dirty
    for mode in [Mode::Markdown, Mode::Outline, Mode::Text, Mode::Markdown] {
        app.dispatch(view, CommandId::SetMode, CommandArgs::Mode(mode))
            .unwrap();
        let snap = app.snapshot(view).unwrap();
        assert_eq!(snap.revision(), rev0);
        assert!(!app.view_state(view).unwrap().dirty);
        assert_eq!(
            snap.text(BytePos(0)..BytePos(snap.byte_len())).unwrap(),
            bytes0
        );
    }

    // Parse & toggle checkbox through shared Document transaction + Undo/Redo
    let snap = app.snapshot(view).unwrap();
    let parsed = parse_markdown_with_control(&snap, MarkdownLimits::default(), None);
    let task_range = parsed
        .blocks
        .iter()
        .find_map(|b| match &b.kind {
            MarkdownBlockKind::List { items, .. } => items[0].task_source_range.clone(),
            _ => None,
        })
        .expect("task checkbox source range");
    let tx = plan_toggle_task_checkbox(&snap, task_range).expect("toggle tx");
    app.apply_checked_transaction(view, rev0, tx).unwrap();
    let after = app
        .snapshot(view)
        .unwrap()
        .text(BytePos(0)..BytePos(app.snapshot(view).unwrap().byte_len()))
        .unwrap();
    assert!(after.contains("- [x] チェック項目"));
    assert!(after.starts_with('\u{feff}'));
    assert!(after.contains("\r\n"));

    // Undo restores exact original bytes
    app.dispatch(view, CommandId::Undo, CommandArgs::None)
        .unwrap();
    let undone = app
        .snapshot(view)
        .unwrap()
        .text(BytePos(0)..BytePos(app.snapshot(view).unwrap().byte_len()))
        .unwrap();
    assert_eq!(undone, bytes0);

    // Read-only document allows preview parsing but rejects checkbox mutation
    let mut ro_doc = Document::new(raw);
    ro_doc.set_read_only(true);
    let snap_ro = ro_doc.snapshot();
    let parsed_ro = parse_markdown_with_control(&snap_ro, MarkdownLimits::default(), None);
    assert_eq!(parsed_ro.headings.len(), 1);
    let task_range_ro = parsed_ro
        .blocks
        .iter()
        .find_map(|b| match &b.kind {
            MarkdownBlockKind::List { items, .. } => items[0].task_source_range.clone(),
            _ => None,
        })
        .unwrap();
    let tx_ro = plan_toggle_task_checkbox(&snap_ro, task_range_ro).unwrap();
    assert!(ro_doc.apply(tx_ro, snap_ro.revision()).is_err());
}

#[test]
fn p6_05_html_and_pdf_export_japanese_pagination_and_themes() {
    let mut long_md = String::from("# 日本語エクスポート総合試験\n\n");
    for i in 1..=45 {
        long_md.push_str(&format!(
            "## セクション {i}\n\n日本語の段落テストです。改ページと文字コード保全を確認します。![欠落](missing_{i}.png)\n\n"
        ));
    }
    long_md.push_str("```mermaid\nflowchart TD\n  Start[開始] --> End[完了]\n```\n");

    let doc = Document::new(&long_md);
    let parsed = parse_markdown_with_control(&doc.snapshot(), MarkdownLimits::default(), None);

    let (html_dark, hrep) = export_markdown_to_html(
        &parsed,
        &ExportOptions {
            title: "ダーク出力".to_owned(),
            theme: ExportTheme::Dark,
            doc_base_dir: None,
            ..Default::default()
        },
    );
    assert!(html_dark.contains("color-scheme: dark"));
    assert!(html_dark.contains("<svg "));
    assert_eq!(hrep.mermaid_diagrams, 1);
    assert_eq!(hrep.missing_assets.len(), 45);

    let (pdf, prep) = export_markdown_to_pdf(
        &parsed,
        &ExportOptions {
            title: "PDF出力".to_owned(),
            theme: ExportTheme::Light,
            doc_base_dir: None,
            ..Default::default()
        },
    );
    assert!(pdf.starts_with(b"%PDF-1.4\n"));
    assert!(pdf.ends_with(b"%%EOF\n"));
    assert!(
        prep.pdf_pages >= 2,
        "expected multi-page PDF pagination, got {} page(s)",
        prep.pdf_pages
    );
    assert_eq!(prep.mermaid_diagrams, 1);
}

#[test]
fn p6_06_settings_shortcuts_conflict_and_persistence_roundtrip() {
    // 1. Default macOS & Windows/Linux shortcuts have zero conflicts
    for os in [
        OperatingSystem::MacOs,
        OperatingSystem::Windows,
        OperatingSystem::Linux,
    ] {
        let resolved =
            ResolvedSettings::resolve(os, CompatibilityProfile::Momiji, SettingsLayers::default());
        assert!(
            resolved.diagnostics.is_empty(),
            "unexpected default diagnostics on {os:?}: {:?}",
            resolved.diagnostics
        );
        let expected_preview = if os == OperatingSystem::MacOs {
            "Cmd+Shift+V"
        } else {
            "Ctrl+Shift+V"
        };
        let expected_split = if os == OperatingSystem::MacOs {
            "Cmd+K V"
        } else {
            "Ctrl+K V"
        };
        assert_eq!(
            resolved.shortcuts[&CommandId::ToggleMarkdownPreview]
                .value
                .as_deref(),
            Some(expected_preview)
        );
        assert_eq!(
            resolved.shortcuts[&CommandId::ToggleMarkdownSplit]
                .value
                .as_deref(),
            Some(expected_split)
        );
    }

    // 2. User customization & conflict detection & reserved shortcut rejection
    let mut entries = BTreeMap::new();
    entries.insert(MARKDOWN_INITIAL_MODE_KEY.into(), "split".into());
    entries.insert(MARKDOWN_PREVIEW_THEME_KEY.into(), "dark".into());
    entries.insert(MARKDOWN_PREVIEW_FONT_SIZE_KEY.into(), "18".into());
    entries.insert(MARKDOWN_SPLIT_RATIO_KEY.into(), "60".into());
    entries.insert(MARKDOWN_SYNC_SCROLL_KEY.into(), "false".into());
    entries.insert(MARKDOWN_ALLOW_LOCAL_IMAGES_KEY.into(), "false".into());
    entries.insert(MARKDOWN_EXPORT_THEME_KEY.into(), "dark".into());
    entries.insert(
        "keys.view.toggle_markdown_preview".into(),
        "Cmd+Alt+P".into(),
    );
    // Conflicting key with Cmd+S (Save) MUST NOT silently overwrite Save
    entries.insert("keys.view.mode_markdown_edit".into(), "Cmd+S".into());
    // OS reserved shortcut MUST be rejected
    entries.insert("keys.view.mode_text".into(), "Cmd+Space".into());
    // Unknown key MUST be preserved across save/load
    entries.insert("custom.future_flag".into(), "keep_me".into());

    let layer = SettingsLayer::new(SETTINGS_SCHEMA_VERSION, entries).unwrap();
    let resolved = ResolvedSettings::resolve(
        OperatingSystem::MacOs,
        CompatibilityProfile::Momiji,
        SettingsLayers {
            user: Some(&layer),
            ..Default::default()
        },
    );
    assert_eq!(
        resolved.markdown_initial_mode.value,
        MarkdownInitialMode::Split
    );
    assert_eq!(
        resolved.markdown_preview_theme.value,
        MarkdownPreviewTheme::Dark
    );
    assert_eq!(resolved.markdown_preview_font_size.value, 18);
    assert_eq!(resolved.markdown_split_ratio.value, 60);
    assert!(!resolved.markdown_sync_scroll.value);
    assert!(!resolved.markdown_allow_local_images.value);
    assert_eq!(
        resolved.markdown_export_theme.value,
        MarkdownPreviewTheme::Dark
    );
    assert_eq!(
        resolved.shortcuts[&CommandId::ToggleMarkdownPreview]
            .value
            .as_deref(),
        Some("Cmd+Alt+P")
    );
    assert!(
        resolved
            .diagnostics
            .iter()
            .any(|d| d.issue == Issue::ConflictingShortcut)
    );
    assert!(
        resolved
            .diagnostics
            .iter()
            .any(|d| d.issue == Issue::ReservedShortcut)
    );

    // 3. Round-trip atomic persistence via checked settings file handle
    let dir = temp_dir("settings-rt");
    let path = dir.join("settings.toml");
    let (_, mut handle) = SettingsLayer::load_checked(&path).unwrap();
    layer.save_checked(&mut handle).unwrap();
    let (reloaded, _) = SettingsLayer::load_checked(&path).unwrap();
    let reloaded = reloaded.expect("reloaded layer");
    assert_eq!(
        reloaded
            .entries()
            .get("custom.future_flag")
            .map(String::as_str),
        Some("keep_me")
    );
    assert_eq!(
        reloaded
            .entries()
            .get(MARKDOWN_PREVIEW_THEME_KEY)
            .map(String::as_str),
        Some("dark")
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p6_07_async_cancel_stale_revision_and_large_markdown_performance() {
    // Cooperative cancellation stops parse immediately
    let medium = "# Heading\n\nParagraph text with **bold**.\n\n".repeat(400);
    let doc = Document::new(&medium);
    let cancel = AtomicBool::new(true);
    let cancelled =
        parse_markdown_with_control(&doc.snapshot(), MarkdownLimits::default(), Some(&cancel));
    assert!(cancelled.cancelled);

    // Large Markdown (~500 KiB) parses well within responsive budget
    let large =
        "# セクション\n\n日本語本文と **強調** と `code` と [link](https://example.com)。\n\n"
            .repeat(6000);
    let large_doc = Document::new(&large);
    let start = Instant::now();
    let parsed_large =
        parse_markdown_with_control(&large_doc.snapshot(), MarkdownLimits::default(), None);
    let elapsed_ms = start.elapsed().as_millis();
    assert!(!parsed_large.cancelled);
    assert!(
        elapsed_ms < 2000,
        "large markdown parse exceeded 2000ms budget: {elapsed_ms}ms"
    );

    // Oversized input (> 2 MiB) truncates safely with explicit warning, preserving source
    let huge = "a".repeat(2 * 1024 * 1024 + 4096);
    let huge_doc = Document::new(&huge);
    let parsed_huge =
        parse_markdown_with_control(&huge_doc.snapshot(), MarkdownLimits::default(), None);
    assert!(parsed_huge.truncated);
    assert!(!parsed_huge.warnings.is_empty());
    assert_eq!(huge_doc.snapshot().byte_len(), huge.len());
}

#[test]
fn p6_08_markdown_syntax_highlighting_for_plain_and_md_files() {
    let lines = [
        ("# 見出し", TokenKind::Keyword),
        ("- [x] タスク", TokenKind::Keyword),
        ("> 引用", TokenKind::String),
        ("```rust", TokenKind::Comment),
        ("| A | B |", TokenKind::Type),
        (
            "本文 [リンク](https://example.com) と **強調**",
            TokenKind::Type,
        ),
    ];
    for (line, expected_kind) in lines {
        let spans = highlight_line(FileType::Markdown, line, None);
        assert!(
            spans.iter().any(|s| s.kind == expected_kind),
            "expected {expected_kind:?} in highlight_line for: {line}"
        );
    }
}
