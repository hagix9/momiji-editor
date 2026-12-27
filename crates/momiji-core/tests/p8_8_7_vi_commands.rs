// SPDX-License-Identifier: Apache-2.0
//! Phase 8-8-7: Vi parser and command plans, run on a document model (no GUI).

use momiji_core::vi_parse::{
    Cancel, MAX_COUNT, MAX_PENDING_KEYS, Motion, Operator, Parsed, Parser, ViCommand, ViKey, ViMode,
};
use momiji_core::vi_plan::{
    Context, CursorTarget, Effect, FindSpec, MAX_REGISTER_BYTES, Notice, Plan, Register,
    RegisterKind, plan, resolve_cursor, visual_selection,
};
use momiji_core::{BytePos, Document};

fn keys(text: &str) -> Vec<ViKey> {
    use unicode_segmentation_free::graphemes;
    graphemes(text)
        .into_iter()
        .map(|g| match g.as_str() {
            "\u{1b}" => ViKey::Escape,
            "\u{16}" => ViKey::Ctrl('v'),
            "\u{12}" => ViKey::Ctrl('r'),
            "\u{6}" => ViKey::Ctrl('f'),
            "\u{2}" => ViKey::Ctrl('b'),
            "\u{4}" => ViKey::Ctrl('d'),
            "\u{15}" => ViKey::Ctrl('u'),
            "\n" => ViKey::Enter,
            _ => ViKey::Char(g),
        })
        .collect()
}

/// A tiny grapheme splitter for the test inputs (the inputs are ASCII, Japanese and one
/// emoji sequence given as a single `Char` by `key`).
mod unicode_segmentation_free {
    pub fn graphemes(text: &str) -> Vec<String> {
        text.chars().map(String::from).collect()
    }
}

struct Vi {
    text: String,
    cursor: BytePos,
    anchor: BytePos,
    mode: ViMode,
    parser: Parser,
    register: Option<Register>,
    want: Option<usize>,
    find: Option<FindSpec>,
    effects: Vec<Effect>,
    line_ending: &'static str,
}

impl Vi {
    fn new(text: &str, cursor: usize) -> Self {
        Self {
            text: text.to_owned(),
            cursor: BytePos(cursor),
            anchor: BytePos(cursor),
            mode: ViMode::Normal,
            parser: Parser::default(),
            register: None,
            want: None,
            find: None,
            effects: Vec::new(),
            line_ending: "\n",
        }
    }

    fn feed(&mut self, input: &str) -> &mut Self {
        for key in keys(input) {
            self.key(key);
        }
        self
    }

    fn key(&mut self, key: ViKey) -> Option<Plan> {
        if self.mode == ViMode::Insert {
            if key == ViKey::Escape {
                self.mode = ViMode::Normal;
            }
            return None;
        }
        match self.parser.feed(&key, self.mode) {
            Parsed::Command(command) => Some(self.run(&command)),
            _ => None,
        }
    }

    fn run(&mut self, command: &ViCommand) -> Plan {
        let document = Document::new(&self.text);
        let snapshot = document.snapshot();
        let ctx = Context {
            snapshot: &snapshot,
            cursor: self.cursor,
            anchor: self.anchor,
            mode: self.mode,
            tab_width: 4,
            page_rows: 10,
            want_column: self.want,
            last_find: self.find.as_ref(),
            register: self.register.as_ref(),
            line_ending: self.line_ending,
        };
        let plan = plan(&ctx, command).unwrap();
        let mut text = self.text.clone();
        let mut previous_start = usize::MAX;
        for (range, replacement) in plan.edits.iter().rev() {
            assert!(
                range.end.0 <= previous_start,
                "edits overlap or are unsorted"
            );
            previous_start = range.start.0;
            text.replace_range(range.start.0..range.end.0, replacement);
        }
        self.text = text;
        let after = Document::new(&self.text).snapshot();
        self.cursor = resolve_cursor(&after, plan.cursor, plan.mode).unwrap();
        self.anchor = plan.anchor.min(BytePos(after.byte_len()));
        self.mode = plan.mode;
        if let Some(register) = &plan.register {
            self.register = Some(register.clone());
        }
        self.want = plan.want_column;
        self.find = plan.last_find.clone();
        self.effects.push(plan.effect.clone());
        plan
    }
}

// ---- parser --------------------------------------------------------------------------

fn parse(input: &str, mode: ViMode) -> Vec<Parsed> {
    let mut parser = Parser::default();
    keys(input)
        .iter()
        .map(|key| parser.feed(key, mode))
        .collect()
}

fn last(input: &str) -> Parsed {
    parse(input, ViMode::Normal).pop().unwrap()
}

#[test]
fn counts_and_operators_combine() {
    assert_eq!(
        last("5j"),
        Parsed::Command(ViCommand::Move {
            motion: Motion::Down,
            count: Some(5)
        })
    );
    assert_eq!(
        last("2d3w"),
        Parsed::Command(ViCommand::Operate {
            op: Operator::Delete,
            motion: Motion::WordForward(false),
            count: Some(6)
        })
    );
    assert_eq!(
        last("3dd"),
        Parsed::Command(ViCommand::OperateLines {
            op: Operator::Delete,
            count: Some(3)
        })
    );
    assert_eq!(
        last("10G"),
        Parsed::Command(ViCommand::Move {
            motion: Motion::LastLine,
            count: Some(10)
        })
    );
    assert_eq!(
        last("gg"),
        Parsed::Command(ViCommand::Move {
            motion: Motion::FirstLine,
            count: None
        })
    );
    // A leading 0 is the line start, a later 0 is part of the count.
    assert_eq!(
        last("0"),
        Parsed::Command(ViCommand::Move {
            motion: Motion::LineStart,
            count: None
        })
    );
    assert_eq!(
        last("20l"),
        Parsed::Command(ViCommand::Move {
            motion: Motion::Right,
            count: Some(20)
        })
    );
    assert_eq!(
        last("dta"),
        Parsed::Command(ViCommand::Operate {
            op: Operator::Delete,
            motion: Motion::Find {
                target: "a".into(),
                forward: true,
                till: true
            },
            count: None
        })
    );
}

#[test]
fn counts_are_capped_and_overflow_is_refused() {
    assert_eq!(
        last("99999j"),
        Parsed::Command(ViCommand::Move {
            motion: Motion::Down,
            count: Some(MAX_COUNT)
        })
    );
    assert_eq!(last("100000"), Parsed::Cancelled(Cancel::CountTooLarge));
    // Each count is in range, their product is not.
    assert_eq!(last("999d999w"), Parsed::Cancelled(Cancel::CountTooLarge));
    // After a cancel the parser starts over.
    let results = parse("100000j", ViMode::Normal);
    assert_eq!(results[5], Parsed::Cancelled(Cancel::CountTooLarge));
    assert_eq!(
        results[6],
        Parsed::Command(ViCommand::Move {
            motion: Motion::Down,
            count: None
        })
    );
}

#[test]
fn a_long_pending_command_is_cancelled() {
    // g g g ... never completes into anything valid beyond `gg`; use "d" + digits.
    let input = format!("d{}", "1".repeat(MAX_PENDING_KEYS));
    let results = parse(&input, ViMode::Normal);
    assert!(
        results.contains(&Parsed::Cancelled(Cancel::CountTooLarge))
            || results.contains(&Parsed::Cancelled(Cancel::TooLong))
    );
    let mut parser = Parser::default();
    for _ in 0..MAX_PENDING_KEYS {
        // `>` then an invalid key cancels; feed many `"g"`/"x"? Use f-prefix chains.
        assert_ne!(
            parser.feed(&ViKey::Char("d".into()), ViMode::Normal),
            Parsed::Cancelled(Cancel::TooLong)
        );
        parser.feed(&ViKey::Char("d".into()), ViMode::Normal);
    }
    assert!(!parser.is_pending());
}

#[test]
fn escape_and_invalid_keys_clear_the_pending_command() {
    let mut parser = Parser::default();
    assert_eq!(
        parser.feed(&ViKey::Char("d".into()), ViMode::Normal),
        Parsed::Pending
    );
    assert!(parser.is_pending());
    assert_eq!(parser.pending_label(), "d");
    assert_eq!(
        parser.feed(&ViKey::Escape, ViMode::Normal),
        Parsed::Command(ViCommand::Escape)
    );
    assert!(!parser.is_pending());
    assert_eq!(
        parser.feed(&ViKey::Char("d".into()), ViMode::Normal),
        Parsed::Pending
    );
    assert_eq!(
        parser.feed(&ViKey::Char("c".into()), ViMode::Normal),
        Parsed::Cancelled(Cancel::Invalid)
    );
    assert!(!parser.is_pending());
    // Unknown keys never produce a command.
    for key in ["Q", "&", "U"] {
        assert!(matches!(
            last(key),
            Parsed::Command(ViCommand::Unsupported(_))
        ));
    }
    for key in ["Z", "!", "|", "\\", "=", "あ"] {
        let parsed = last(key);
        assert!(
            matches!(
                parsed,
                Parsed::Ignored | Parsed::Command(ViCommand::Unsupported(_))
            ) || parsed == Parsed::Pending,
            "{key}: {parsed:?}"
        );
    }
    assert_eq!(last("あ"), Parsed::Ignored);
}

#[test]
fn modifying_commands_are_classified_before_they_run() {
    let modifies = |input: &str, mode| match parse(input, mode).pop().unwrap() {
        Parsed::Command(command) => command.modifies(),
        other => panic!("{input}: {other:?}"),
    };
    for input in [
        "x", "dd", "dw", "cc", "i", "a", "o", "O", "p", "P", "rx", "J", "~", "u", ">>",
    ] {
        assert!(modifies(input, ViMode::Normal), "{input}");
    }
    for input in ["j", "w", "yy", "yw", "v", "V", "/", "n", "*", "gg", ":"] {
        assert!(!modifies(input, ViMode::Normal), "{input}");
    }
    assert!(modifies("d", ViMode::Visual));
    assert!(!modifies("y", ViMode::Visual));
    assert!(!modifies("o", ViMode::Visual));
}

// ---- plans ----------------------------------------------------------------------------

#[test]
fn x_and_dd_and_p_work_on_clusters_and_lines() {
    let mut vi = Vi::new("日本語\nabc\n", 0);
    vi.feed("x");
    assert_eq!(vi.text, "本語\nabc\n");
    assert_eq!(vi.register.as_ref().unwrap().text, "日");
    vi.feed("p");
    assert_eq!(vi.text, "本日語\nabc\n");
    assert_eq!(vi.cursor, BytePos(3)); // on the put 日
    vi.feed("dd");
    assert_eq!(vi.text, "abc\n");
    assert_eq!(vi.register.as_ref().unwrap().kind, RegisterKind::Lines);
    vi.feed("p");
    assert_eq!(vi.text, "abc\n本日語\n");
    assert_eq!(vi.cursor, BytePos(4));
    vi.feed("kP");
    assert_eq!(vi.text, "本日語\nabc\n本日語\n");
}

#[test]
fn x_on_combining_marks_and_emoji_removes_the_whole_cluster() {
    let text = "e\u{301}👨‍👩‍👧z\n";
    let mut vi = Vi::new(text, 0);
    vi.feed("x");
    assert_eq!(vi.text, "👨‍👩‍👧z\n");
    vi.feed("x");
    assert_eq!(vi.text, "z\n");
}

#[test]
fn dd_on_the_last_line_without_a_line_ending_takes_the_previous_ending() {
    let mut vi = Vi::new("one\ntwo", 4);
    vi.feed("dd");
    assert_eq!(vi.text, "one");
    assert_eq!(vi.register.as_ref().unwrap().text, "two\n");
    assert_eq!(vi.cursor, BytePos(0));
    vi.feed("p");
    assert_eq!(vi.text, "one\ntwo");
    let mut only = Vi::new("alone", 2);
    only.feed("dd");
    assert_eq!(only.text, "");
    assert_eq!(only.cursor, BytePos(0));
}

#[test]
fn counts_past_the_end_stop_at_the_document_end() {
    let mut vi = Vi::new("a\nb\nc\n", 2);
    vi.feed("99999dd");
    assert_eq!(vi.text, "a\n");
    let mut vi = Vi::new("a\nb\nc\n", 0);
    vi.feed("99999j");
    assert_eq!(vi.cursor, BytePos(4));
    vi.feed("99999k");
    assert_eq!(vi.cursor, BytePos(0));
    vi.feed("99999G");
    assert_eq!(vi.cursor, BytePos(4)); // the last line, not the empty one after it
    vi.feed("G");
    assert_eq!(vi.cursor, BytePos(4));
    vi.feed("2G");
    assert_eq!(vi.cursor, BytePos(2));
}

#[test]
fn crlf_lines_keep_their_line_endings() {
    let mut vi = Vi::new("a\r\nb\r\nc\r\n", 3);
    vi.line_ending = "\r\n";
    vi.feed("yy");
    assert_eq!(vi.register.as_ref().unwrap().text, "b\r\n");
    vi.feed("dd");
    assert_eq!(vi.text, "a\r\nc\r\n");
    vi.feed("P");
    assert_eq!(vi.text, "a\r\nb\r\nc\r\n");
    vi.feed("J");
    assert_eq!(vi.text, "a\r\nb c\r\n");
    // `$` stops on the last character, never between \r and \n.
    let mut vi = Vi::new("ab\r\n", 0);
    vi.feed("$");
    assert_eq!(vi.cursor, BytePos(1));
}

#[test]
fn word_operators_follow_vi_rules() {
    let mut vi = Vi::new("foo bar\nbaz\n", 4);
    vi.feed("dw"); // the last word of a line: the line ending stays
    assert_eq!(vi.text, "foo \nbaz\n");
    let mut vi = Vi::new("foo bar baz\n", 0);
    vi.feed("2dw");
    assert_eq!(vi.text, "baz\n");
    let mut vi = Vi::new("foo bar baz\n", 0);
    vi.feed("d2w");
    assert_eq!(vi.text, "baz\n");
    let mut vi = Vi::new("foo bar\n", 0);
    vi.feed("cw");
    assert_eq!(vi.text, " bar\n"); // like ce
    assert_eq!(vi.mode, ViMode::Insert);
    let mut vi = Vi::new("a bar\n", 0);
    vi.feed("cw"); // on a one-letter word only that letter
    assert_eq!(vi.text, " bar\n");
    let mut vi = Vi::new("foo bar\n", 0);
    vi.feed("de");
    assert_eq!(vi.text, " bar\n");
    let mut vi = Vi::new("foo bar\n", 4);
    vi.feed("db");
    assert_eq!(vi.text, "bar\n");
    let mut vi = Vi::new("これはテスト\n", 0);
    vi.feed("dw");
    assert_eq!(vi.text, "テスト\n");
}

#[test]
fn change_and_delete_to_line_end_and_cc_keep_the_indentation() {
    let mut vi = Vi::new("    foo bar\nnext\n", 8);
    vi.feed("D");
    assert_eq!(vi.text, "    foo \nnext\n");
    assert_eq!(vi.cursor, BytePos(7)); // clamped onto the last character
    let mut vi = Vi::new("    foo bar\nnext\n", 8);
    vi.feed("C");
    assert_eq!(vi.text, "    foo \nnext\n");
    assert_eq!(vi.mode, ViMode::Insert);
    assert_eq!(vi.cursor, BytePos(8));
    let mut vi = Vi::new("    foo bar\nnext\n", 8);
    vi.feed("cc");
    assert_eq!(vi.text, "    \nnext\n");
    assert_eq!(vi.cursor, BytePos(4));
    assert_eq!(vi.register.as_ref().unwrap().text, "    foo bar\n");
}

#[test]
fn find_till_and_repeat() {
    let mut vi = Vi::new("a-b-c-d\n", 0);
    vi.feed("f-");
    assert_eq!(vi.cursor, BytePos(1));
    vi.feed(";");
    assert_eq!(vi.cursor, BytePos(3));
    vi.feed(",");
    assert_eq!(vi.cursor, BytePos(1));
    let mut vi = Vi::new("a-b-c-d\n", 0);
    vi.feed("t-");
    assert_eq!(vi.cursor, BytePos(0));
    vi.feed(";"); // a repeated t moves on to before the next -
    assert_eq!(vi.cursor, BytePos(2));
    let mut vi = Vi::new("a-b-c-d\n", 0);
    vi.feed("dt-");
    assert_eq!(vi.text, "-b-c-d\n");
    let mut vi = Vi::new("a-b-c-d\n", 0);
    vi.feed("df-");
    assert_eq!(vi.text, "b-c-d\n");
    // Not found: nothing moves and nothing is deleted.
    let mut vi = Vi::new("abc\n", 0);
    vi.feed("dfz");
    assert_eq!(vi.text, "abc\n");
}

#[test]
fn replace_join_toggle_case() {
    let mut vi = Vi::new("abc\n", 0);
    vi.feed("2rx");
    assert_eq!(vi.text, "xxc\n");
    assert_eq!(vi.cursor, BytePos(1));
    vi.feed("5ry"); // not enough characters: nothing happens
    assert_eq!(vi.text, "xxc\n");
    let mut vi = Vi::new("abc\n", 0);
    vi.feed("r日");
    assert_eq!(vi.text, "日bc\n");
    let mut vi = Vi::new("one\n   two\n\nthree\n", 0);
    vi.feed("J");
    assert_eq!(vi.text, "one two\n\nthree\n");
    assert_eq!(vi.cursor, BytePos(3));
    vi.feed("3J");
    assert_eq!(
        vi.text,
        "one twothree\n".replace("twothree", "two three").as_str()
    );
    let mut vi = Vi::new("aBc\n", 0);
    vi.feed("3~");
    assert_eq!(vi.text, "AbC\n");
}

#[test]
fn insert_entries_and_open_lines() {
    let mut vi = Vi::new("  abc\n", 3);
    vi.feed("i");
    assert_eq!((vi.mode, vi.cursor), (ViMode::Insert, BytePos(3)));
    vi.feed("\u{1b}a");
    assert_eq!(vi.cursor, BytePos(4));
    vi.feed("\u{1b}I");
    assert_eq!(vi.cursor, BytePos(2));
    vi.feed("\u{1b}A");
    assert_eq!(vi.cursor, BytePos(5));
    vi.feed("\u{1b}o");
    assert_eq!(vi.effects.last(), Some(&Effect::OpenLine { below: true }));
    vi.feed("\u{1b}O");
    assert_eq!(vi.effects.last(), Some(&Effect::OpenLine { below: false }));
    assert_eq!(vi.text, "  abc\n"); // the newline itself is the editor's own command
}

#[test]
fn indent_undo_search_are_left_to_the_editor() {
    let mut vi = Vi::new("a\nb\nc\n", 0);
    vi.feed("2>>");
    assert!(matches!(
        vi.effects.last(),
        Some(Effect::Indent { lines, unindent: false }) if lines.start.0 == 0 && lines.end.0 == 2
    ));
    vi.feed("3u");
    assert_eq!(vi.effects.last(), Some(&Effect::Undo(3)));
    vi.feed("\u{12}");
    assert_eq!(vi.effects.last(), Some(&Effect::Redo(1)));
    vi.feed("?");
    assert_eq!(vi.effects.last(), Some(&Effect::Search { backward: true }));
    vi.feed("N");
    assert_eq!(
        vi.effects.last(),
        Some(&Effect::SearchNext { reverse: true })
    );
    vi.feed("*");
    assert_eq!(
        vi.effects.last(),
        Some(&Effect::SearchWord {
            word: "a".into(),
            backward: false
        })
    );
    vi.feed(":");
    assert_eq!(vi.effects.last(), Some(&Effect::Notice(Notice::Ex)));
    assert_eq!(vi.text, "a\nb\nc\n");
}

#[test]
fn visual_modes_delete_yank_and_change_case() {
    let mut vi = Vi::new("hello world\n", 0);
    vi.feed("vlll");
    assert_eq!(vi.mode, ViMode::Visual);
    let snapshot = Document::new(&vi.text).snapshot();
    assert_eq!(
        visual_selection(&snapshot, vi.mode, vi.anchor, vi.cursor).unwrap(),
        (BytePos(0), BytePos(4))
    );
    vi.feed("d");
    assert_eq!(vi.text, "o world\n");
    assert_eq!(vi.mode, ViMode::Normal);
    let mut vi = Vi::new("a\nb\nc\n", 0);
    vi.feed("Vjy");
    assert_eq!(vi.register.as_ref().unwrap().text, "a\nb\n");
    assert_eq!(vi.text, "a\nb\nc\n");
    vi.feed("Vjd");
    assert_eq!(vi.text, "c\n");
    let mut vi = Vi::new("abc def\n", 0);
    vi.feed("veU");
    assert_eq!(vi.text, "ABC def\n");
    vi.feed("wv$u");
    assert_eq!(vi.text, "ABC def\n");
    vi.feed("0v$~");
    assert_eq!(vi.text, "abc DEF\n");
    // v twice leaves VISUAL; Esc too.
    let mut vi = Vi::new("abc\n", 0);
    vi.feed("vv");
    assert_eq!(vi.mode, ViMode::Normal);
    vi.feed("vl\u{1b}");
    assert_eq!(vi.mode, ViMode::Normal);
    assert_eq!(vi.text, "abc\n");
}

#[test]
fn visual_block_uses_the_rectangle_engine() {
    // Wide characters: the block covers whole cells.
    let mut vi = Vi::new("ab日本\ncd漢字\nef\n", 0);
    vi.feed("\u{16}jly");
    let register = vi.register.clone().unwrap();
    assert_eq!(register.kind, RegisterKind::Block);
    assert_eq!(register.text, "ab\ncd");
    vi.feed("\u{16}jld");
    assert_eq!(vi.text, "日本\n漢字\nef\n");
    vi.feed("$p");
    assert_eq!(vi.text, "日本ab\n漢字cd\nef\n");
    // A block put past the document end is refused, nothing changes.
    let mut vi = Vi::new("x\n", 0);
    vi.register = Some(Register {
        text: "1\n2\n3".into(),
        kind: RegisterKind::Block,
    });
    vi.feed("p");
    assert_eq!(vi.text, "x\n");
    assert_eq!(vi.effects.last(), Some(&Effect::Notice(Notice::PutPastEnd)));
    // I in a block: a caret on every row at the left column.
    let mut vi = Vi::new("abc\nabc\n", 1);
    vi.feed("\u{16}jI");
    assert_eq!(vi.mode, ViMode::Insert);
    assert!(matches!(
        vi.effects.last(),
        Some(Effect::BlockInsert { rows, column: 1 }) if rows.start.0 == 0 && rows.end.0 == 2
    ));
}

#[test]
fn register_size_is_capped_and_nothing_is_deleted_past_it() {
    let line = "a".repeat(1024);
    let text = format!("{line}\n").repeat(MAX_REGISTER_BYTES / 1024 + 2);
    let mut vi = Vi::new(&text, 0);
    vi.feed("99999dd");
    assert_eq!(vi.text.len(), text.len());
    assert_eq!(vi.effects.last(), Some(&Effect::Notice(Notice::TooLarge)));
    // A put whose repetition would pass the cap is refused.
    let mut vi = Vi::new("x\n", 0);
    vi.register = Some(Register {
        text: "y".repeat(1024),
        kind: RegisterKind::Chars,
    });
    vi.feed("99999p");
    assert_eq!(vi.text, "x\n");
    assert_eq!(vi.effects.last(), Some(&Effect::Notice(Notice::TooLarge)));
}

#[test]
fn motions_in_normal_never_rest_past_the_last_character() {
    let mut vi = Vi::new("abc\nxy\n", 0);
    vi.feed("$");
    assert_eq!(vi.cursor, BytePos(2));
    vi.feed("j"); // $ is sticky: the end of the next line
    assert_eq!(vi.cursor, BytePos(5));
    vi.feed("l");
    assert_eq!(vi.cursor, BytePos(5));
    let mut vi = Vi::new("abcdef\nxy\nabcdef\n", 4);
    vi.feed("jj"); // the column is kept across a shorter line
    assert_eq!(vi.cursor, BytePos(14));
    assert_eq!(
        resolve_cursor(
            &Document::new("abc\n").snapshot(),
            CursorTarget::At(BytePos(3)),
            ViMode::Normal
        )
        .unwrap(),
        BytePos(2)
    );
}

#[test]
fn brackets_line_starts_pages_big_words_and_more_visual_operations() {
    // % jumps to the matching bracket and back.
    let mut vi = Vi::new("f(a[b]c) x\n", 1);
    vi.feed("%");
    assert_eq!(vi.cursor, BytePos(7));
    vi.feed("%");
    assert_eq!(vi.cursor, BytePos(1));
    // + and Enter: first non-blank of the next line; -: of the previous one.
    let mut vi = Vi::new("a\n   b\n  c\n", 0);
    vi.feed("+");
    assert_eq!(vi.cursor, BytePos(5));
    vi.feed("\n");
    assert_eq!(vi.cursor, BytePos(9));
    vi.feed("-");
    assert_eq!(vi.cursor, BytePos(5));
    // Pages: page_rows (the app passes the visible rows minus 2) is 10 in this simulator;
    // a full page moves page_rows lines, half a page half of it.
    let text: String = (0..40).map(|i| format!("{i}\n")).collect();
    let line_start = |n: usize| -> usize { (0..n).map(|i| format!("{i}\n").len()).sum() };
    let mut vi = Vi::new(&text, 0);
    vi.feed("\u{6}");
    assert_eq!(vi.cursor, BytePos(line_start(10)));
    vi.feed("\u{4}");
    assert_eq!(vi.cursor, BytePos(line_start(15)));
    vi.feed("\u{15}");
    assert_eq!(vi.cursor, BytePos(line_start(10)));
    vi.feed("\u{2}");
    assert_eq!(vi.cursor, BytePos(0));
    // W B E: blank-separated words (punctuation is part of the word).
    let mut vi = Vi::new("a.b c,d e\n", 0);
    vi.feed("W");
    assert_eq!(vi.cursor, BytePos(4));
    vi.feed("E");
    assert_eq!(vi.cursor, BytePos(6));
    vi.feed("B");
    assert_eq!(vi.cursor, BytePos(4));
    vi.feed("w");
    assert_eq!(vi.cursor, BytePos(5), "w stops at punctuation");
    // << unindents through the editor; S changes the line keeping the indentation.
    let mut vi = Vi::new("    a\n", 4);
    vi.feed("<<");
    assert!(matches!(
        vi.effects.last(),
        Some(Effect::Indent { lines, unindent: true }) if lines.start.0 == 0 && lines.end.0 == 1
    ));
    vi.feed("S");
    assert_eq!(vi.text, "    \n");
    assert_eq!(vi.mode, ViMode::Insert);
    // VISUAL: o swaps the ends, > indents the selected lines, J joins them.
    let mut vi = Vi::new("ab\ncd\nef\n", 0);
    vi.feed("vjo");
    assert_eq!((vi.anchor, vi.cursor), (BytePos(3), BytePos(0)));
    vi.feed("\u{1b}Vj>");
    assert!(matches!(
        vi.effects.last(),
        Some(Effect::Indent { lines, unindent: false }) if lines.start.0 == 0 && lines.end.0 == 2
    ));
    let mut vi = Vi::new("ab\ncd\nef\n", 0);
    vi.feed("VjJ");
    assert_eq!(vi.text, "ab cd\nef\n");
    assert_eq!(vi.mode, ViMode::Normal);
}

/// Phase 8-8-7-R1 (IA-05): the size check before a block is copied never refuses a block that
/// fits (tabs are one byte over several cells), and a block surely over the limit is refused
/// with nothing changed.
#[test]
fn block_copy_size_precheck_is_a_true_lower_bound() {
    // 1000 rows of 100 tabs (400 cells, 100 bytes each): yanked in full.
    let row = "\t".repeat(100);
    let text = format!("{row}\n").repeat(1000);
    let mut vi = Vi::new(&text, 0);
    vi.feed("\u{16}999j$y");
    let register = vi
        .register
        .as_ref()
        .map(|r| r.text.clone())
        .unwrap_or_default();
    assert_eq!(register.len(), 1000 * 101 - 1);
    assert!(register.split('\n').all(|r| r == row));
    // 9000 rows of 4000 cells: at least 9000 * 1001 bytes even with tabs: over the limit.
    let wide = "a".repeat(4000);
    let text = format!("{wide}\n").repeat(9000);
    let mut vi = Vi::new(&text, 0);
    vi.feed("\u{16}8999j$d");
    assert_eq!(vi.text.len(), text.len());
    assert_eq!(vi.effects.last(), Some(&Effect::Notice(Notice::TooLarge)));
}
