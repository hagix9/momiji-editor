// SPDX-License-Identifier: Apache-2.0

//! Shared visual theme tokens (Additional Phase B).
//!
//! One source of truth for the editor, comparison views, side panels, dialogs,
//! and single-line inputs. The light "sakura" surface keeps the existing cream
//! editor background (`#FFFBED`); momiji vermilion is an accent only and never
//! replaces diff/error semantics.

use std::sync::atomic::{AtomicU8, Ordering};

use gpui::Hsla;

fn c(value: u32) -> Hsla {
    gpui::rgb(value).into()
}

fn a(value: u32) -> Hsla {
    gpui::rgba(value).into()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ThemeTokens {
    pub dark: bool,
    pub app_bg: Hsla,
    pub paper: Hsla,
    pub chrome: Hsla,
    pub gutter: Hsla,
    pub border: Hsla,
    pub text: Hsla,
    pub secondary: Hsla,
    pub muted: Hsla,
    pub accent: Hsla,
    pub accent_fg: Hsla,
    pub selected: Hsla,
    pub toolbar: Hsla,
    pub sidebar: Hsla,
    pub statusbar: Hsla,
    pub input_bg: Hsla,
    pub tab_inactive: Hsla,
    pub tab_active: Hsla,
    pub hover: Hsla,
    pub focus: Hsla,
    pub disabled: Hsla,
    pub error: Hsla,
    pub error_bg: Hsla,
    pub warning: Hsla,
    pub warning_bg: Hsla,
    pub success: Hsla,
    pub success_bg: Hsla,
    pub info: Hsla,
    pub info_bg: Hsla,
    pub selection: Hsla,
    pub caret: Hsla,
    pub current_line_bg: Hsla,
    pub current_line_underline: Hsla,
    pub ruler_bg: Hsla,
    pub ruler_fg: Hsla,
    pub ruler_border: Hsla,
    pub ruler_caret: Hsla,
    pub search_match: Hsla,
    pub search_current: Hsla,
    pub bracket_match: Hsla,
    pub bookmark: Hsla,
    pub whitespace: Hsla,
    pub eol: Hsla,
    pub syntax_keyword: Hsla,
    pub syntax_comment: Hsla,
    pub syntax_string: Hsla,
    pub syntax_number: Hsla,
    pub syntax_type: Hsla,
    pub diff_added_bg: Hsla,
    pub diff_removed_bg: Hsla,
    pub diff_modified_bg: Hsla,
    pub diff_padding_bg: Hsla,
    pub diff_intra_added_bg: Hsla,
    pub diff_intra_removed_bg: Hsla,
    pub diff_active_border: Hsla,
    pub diff_added_fg: Hsla,
    pub diff_removed_fg: Hsla,
    pub diff_modified_fg: Hsla,
    pub scrollbar: Hsla,
    pub scrollbar_thumb: Hsla,
    pub brand: Hsla,
    pub brand_soft: Hsla,
    // Markdown preview has layout-specific surfaces (code blocks, quotes,
    // diagrams) that have no editor equivalent. They are defined here so the
    // preview never carries a second, duplicated palette.
    pub preview_surface: Hsla,
    pub preview_code_bg: Hsla,
    pub preview_quote_bar: Hsla,
    pub preview_highlight_bg: Hsla,
    pub preview_select_bg: Hsla,
    pub preview_search_bg: Hsla,
    pub preview_diagram_bg: Hsla,
    pub preview_diagram_node_bg: Hsla,
    pub preview_diagram_stroke: Hsla,
}

impl ThemeTokens {
    pub(crate) fn new(dark: bool, sakura: bool) -> Self {
        if dark {
            Self {
                dark,
                app_bg: c(0x15191d),
                paper: c(0x1b2024),
                chrome: c(0x20262b),
                gutter: c(0x1e2429),
                border: c(0x394247),
                text: c(0xe8e2d8),
                secondary: c(0xa39b8e),
                muted: c(0x7f786d),
                accent: c(0xe07052),
                accent_fg: c(0x1a1210),
                selected: a(0xe0705238),
                toolbar: c(0x20262b),
                sidebar: c(0x1d2328),
                statusbar: c(0x1a1f23),
                input_bg: c(0x171c20),
                tab_inactive: c(0x20262b),
                tab_active: c(0x252c31),
                hover: a(0xe0705220),
                focus: a(0xe0705266),
                disabled: c(0x5b625f),
                error: c(0xf28b82),
                error_bg: a(0xf28b8230),
                warning: c(0xf2cc60),
                warning_bg: a(0xf2cc6030),
                success: c(0x7bc495),
                success_bg: a(0x7bc49530),
                info: c(0x82b8e8),
                info_bg: a(0x82b8e82c),
                selection: a(0xe0705238),
                caret: c(0xf0a184),
                current_line_bg: a(0xffffff0f),
                current_line_underline: c(0x4a5d66),
                ruler_bg: c(0x232a2f),
                ruler_fg: c(0x9faeac),
                ruler_border: c(0x37464a),
                ruler_caret: c(0xe07052),
                search_match: a(0xe5a50a66),
                search_current: a(0xe0705270),
                bracket_match: a(0x82b8e844),
                bookmark: c(0xe07052),
                whitespace: c(0x5c6b70),
                eol: c(0x6fa3c8),
                syntax_keyword: c(0xe07a68),
                syntax_comment: c(0x8fa08f),
                syntax_string: c(0xd8a66a),
                syntax_number: c(0xe0b060),
                syntax_type: c(0x84b8c8),
                diff_added_bg: a(0x2ea04330),
                diff_removed_bg: a(0xf8514930),
                diff_modified_bg: a(0xd2992230),
                diff_padding_bg: a(0xffffff0a),
                diff_intra_added_bg: a(0x2ea04370),
                diff_intra_removed_bg: a(0xf8514970),
                diff_active_border: c(0xe07052),
                diff_added_fg: c(0x56d364),
                diff_removed_fg: c(0xff7b72),
                diff_modified_fg: c(0xe3b341),
                scrollbar: c(0x2b3338),
                scrollbar_thumb: c(0x55636a),
                brand: c(0xe07052),
                brand_soft: c(0x3a2721),
                preview_surface: c(0x232a2f),
                preview_code_bg: c(0x262e33),
                preview_quote_bar: c(0x55636a),
                preview_highlight_bg: c(0x3a2d28),
                preview_select_bg: c(0x4a342c),
                preview_search_bg: c(0x4a3b14),
                preview_diagram_bg: c(0x1e2429),
                preview_diagram_node_bg: c(0x26302c),
                preview_diagram_stroke: c(0xe07052),
            }
        } else if sakura {
            Self {
                dark,
                app_bg: c(0xf7f2e6),
                paper: c(0xfffbed),
                chrome: c(0xf1ead9),
                gutter: c(0xf4eed7),
                border: c(0xd8cdb6),
                text: c(0x24211c),
                secondary: c(0x5f5a4f),
                muted: c(0x8a8374),
                accent: c(0xc24a2e),
                accent_fg: c(0xfff8f0),
                selected: a(0xc24a2e26),
                toolbar: c(0xf1ead9),
                sidebar: c(0xf6f1e4),
                statusbar: c(0xefe7d4),
                input_bg: c(0xfffdf6),
                tab_inactive: c(0xf1e9d6),
                tab_active: c(0xfffbed),
                hover: a(0xc24a2e18),
                focus: a(0xc24a2e55),
                disabled: c(0xb3ab9b),
                error: c(0xa83223),
                error_bg: a(0xa8322318),
                warning: c(0x8a5300),
                warning_bg: a(0xb7790020),
                success: c(0x1a7f45),
                success_bg: a(0x1a7f4518),
                info: c(0x1d5fa7),
                info_bg: a(0x1d5fa718),
                selection: a(0x3a82f636),
                caret: c(0x2b241d),
                current_line_bg: a(0xd9c78a22),
                current_line_underline: c(0xcab672),
                ruler_bg: c(0xefe8ce),
                ruler_fg: c(0x4a5568),
                ruler_border: c(0xd4cbb0),
                ruler_caret: c(0xc24a2e),
                search_match: a(0xe5a50a55),
                search_current: a(0xc24a2e50),
                bracket_match: a(0x268bd238),
                bookmark: c(0xc24a2e),
                whitespace: c(0xa8a294),
                eol: c(0x2575d6),
                syntax_keyword: c(0x9b2f1e),
                syntax_comment: c(0x5f6d58),
                syntax_string: c(0x7a3e8a),
                syntax_number: c(0xb05a1a),
                syntax_type: c(0x1d6f8a),
                diff_added_bg: a(0x2da44e22),
                diff_removed_bg: a(0xcf222e22),
                diff_modified_bg: a(0xbf870022),
                diff_padding_bg: a(0x0000000c),
                diff_intra_added_bg: a(0x2da44e55),
                diff_intra_removed_bg: a(0xcf222e50),
                diff_active_border: c(0xc24a2e),
                diff_added_fg: c(0x1a7f37),
                diff_removed_fg: c(0xcf222e),
                diff_modified_fg: c(0x9a6700),
                scrollbar: c(0xe4dac4),
                scrollbar_thumb: c(0xb9ad97),
                brand: c(0xc24a2e),
                brand_soft: c(0xf2d7c8),
                preview_surface: c(0xf7f1e2),
                preview_code_bg: c(0xf4eedb),
                preview_quote_bar: c(0xd2c4a8),
                preview_highlight_bg: c(0xf6e3d6),
                preview_select_bg: c(0xf3d3c4),
                preview_search_bg: c(0xf2c14e),
                preview_diagram_bg: c(0xfffcf2),
                preview_diagram_node_bg: c(0xf4eedb),
                preview_diagram_stroke: c(0x7a3e2a),
            }
        } else {
            Self {
                dark,
                app_bg: c(0xf6f6f1),
                paper: c(0xfcfcf8),
                chrome: c(0xefefe9),
                gutter: c(0xf3f3ed),
                border: c(0xd9d9d2),
                text: c(0x24211c),
                secondary: c(0x5f5a4f),
                muted: c(0x8a8374),
                accent: c(0xc24a2e),
                accent_fg: c(0xfff8f0),
                selected: a(0xc24a2e24),
                toolbar: c(0xefefe9),
                sidebar: c(0xf3f3ed),
                statusbar: c(0xebebe5),
                input_bg: c(0xffffff),
                tab_inactive: c(0xeeeee8),
                tab_active: c(0xfcfcf8),
                hover: a(0xc24a2e16),
                focus: a(0xc24a2e55),
                disabled: c(0xb3ab9b),
                error: c(0xa83223),
                error_bg: a(0xa8322318),
                warning: c(0x8a5300),
                warning_bg: a(0xb7790020),
                success: c(0x1a7f45),
                success_bg: a(0x1a7f4518),
                info: c(0x1d5fa7),
                info_bg: a(0x1d5fa718),
                selection: a(0x3a82f636),
                caret: c(0x2b241d),
                current_line_bg: a(0xd9c78a1c),
                current_line_underline: c(0xcab672),
                ruler_bg: c(0xebede9),
                ruler_fg: c(0x566762),
                ruler_border: c(0xd9d9d2),
                ruler_caret: c(0xc24a2e),
                search_match: a(0xe5a50a55),
                search_current: a(0xc24a2e50),
                bracket_match: a(0x268bd238),
                bookmark: c(0xc24a2e),
                whitespace: c(0x9ca6a1),
                eol: c(0x2575d6),
                syntax_keyword: c(0x9b2f1e),
                syntax_comment: c(0x5f6d58),
                syntax_string: c(0x7a3e8a),
                syntax_number: c(0xb05a1a),
                syntax_type: c(0x1d6f8a),
                diff_added_bg: a(0x2da44e22),
                diff_removed_bg: a(0xcf222e22),
                diff_modified_bg: a(0xbf870022),
                diff_padding_bg: a(0x0000000c),
                diff_intra_added_bg: a(0x2da44e55),
                diff_intra_removed_bg: a(0xcf222e50),
                diff_active_border: c(0xc24a2e),
                diff_added_fg: c(0x1a7f37),
                diff_removed_fg: c(0xcf222e),
                diff_modified_fg: c(0x9a6700),
                scrollbar: c(0xe4e4de),
                scrollbar_thumb: c(0xb9b3a7),
                brand: c(0xc24a2e),
                brand_soft: c(0xf2d7c8),
                preview_surface: c(0xf6f6f1),
                preview_code_bg: c(0xf0f0ea),
                preview_quote_bar: c(0xd2cfc4),
                preview_highlight_bg: c(0xf6e3d6),
                preview_select_bg: c(0xf3d3c4),
                preview_search_bg: c(0xf2c14e),
                preview_diagram_bg: c(0xfcfcf8),
                preview_diagram_node_bg: c(0xf0f0ea),
                preview_diagram_stroke: c(0x7a3e2a),
            }
        }
    }
}

// 0 = classic light, 1 = sakura cream, 2 = dark.
static ACTIVE_KIND: AtomicU8 = AtomicU8::new(1);

pub(crate) fn set_active(dark: bool, sakura: bool) {
    ACTIVE_KIND.store(
        if dark {
            2
        } else if sakura {
            1
        } else {
            0
        },
        Ordering::Relaxed,
    );
}

pub(crate) fn active() -> ThemeTokens {
    match ACTIVE_KIND.load(Ordering::Relaxed) {
        2 => ThemeTokens::new(true, false),
        0 => ThemeTokens::new(false, false),
        _ => ThemeTokens::new(false, true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn light_and_dark_tokens_are_distinct_and_semantics_preserved() {
        let light = ThemeTokens::new(false, true);
        let dark = ThemeTokens::new(true, false);
        assert!(!light.dark && dark.dark);
        assert_ne!(light.paper, dark.paper);
        assert_ne!(light.text, dark.text);
        // Momiji brand accent must not replace diff semantics.
        assert_ne!(light.brand, light.diff_added_fg);
        assert_ne!(light.brand, light.diff_removed_fg);
        assert_ne!(light.error, light.success);
        assert_ne!(light.warning, light.info);
    }

    #[test]
    fn sakura_light_keeps_the_cream_editor_background() {
        assert_eq!(ThemeTokens::new(false, true).paper, c(0xfffbed));
        assert_eq!(ThemeTokens::new(false, true).brand, c(0xc24a2e));
    }

    #[test]
    fn ui_selection_and_editor_selection_are_distinct_roles() {
        // `selected` is the translucent UI-item selection (tabs, lists,
        // toolbar hover); `selection` is the opaque-ish editor text selection.
        // They intentionally differ and must not be documented as one value.
        let light = ThemeTokens::new(false, true);
        let dark = ThemeTokens::new(true, false);
        assert_ne!(light.selected, light.selection);
        assert_eq!(light.selected, a(0xc24a2e26));
        assert_eq!(light.selection, a(0x3a82f636));
        // The dark theme deliberately reuses one vermilion tint for both
        // roles; the roles are still separate fields and separate call sites.
        assert_eq!(dark.selected, a(0xe0705238));
        assert_eq!(dark.selection, a(0xe0705238));
    }

    #[test]
    fn active_kind_round_trips() {
        set_active(false, true);
        assert_eq!(active().paper, ThemeTokens::new(false, true).paper);
        set_active(true, false);
        assert!(active().dark);
        set_active(false, false);
        assert_eq!(active().paper, ThemeTokens::new(false, false).paper);
        set_active(false, true);
    }
}
