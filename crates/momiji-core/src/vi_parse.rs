//! Phase 8-8-7: Vi key parser (NORMAL and VISUAL keys to commands).
//!
//! Pure state machine: no document, no GUI. Counts are capped at [`MAX_COUNT`] (a larger
//! number, or a product of two counts over it, cancels the command), and one command may
//! take at most [`MAX_PENDING_KEYS`] keys, so no input can overflow an integer or grow a
//! buffer. Unknown keys never produce an editing command.

/// Largest count accepted (`99999j`).
pub const MAX_COUNT: usize = 99_999;
/// Keys one command may take before it is cancelled (`99999d99999w` is 13).
pub const MAX_PENDING_KEYS: usize = 16;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ViMode {
    #[default]
    Normal,
    Insert,
    Visual,
    VisualLine,
    VisualBlock,
}

impl ViMode {
    pub fn is_visual(self) -> bool {
        matches!(self, Self::Visual | Self::VisualLine | Self::VisualBlock)
    }
}

/// One keystroke, as the GUI hands it over.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ViKey {
    /// A typed character (one grapheme cluster), without Ctrl.
    Char(String),
    /// Ctrl with a letter (`Ctrl+f` is `Ctrl('f')`).
    Ctrl(char),
    Escape,
    Enter,
    Backspace,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Motion {
    Left,
    Right,
    Up,
    Down,
    /// `w` / `W` (`true`: WORD).
    WordForward(bool),
    WordBackward(bool),
    WordEnd(bool),
    /// `0`, Home.
    LineStart,
    /// `^`.
    FirstNonBlank,
    /// `$`, End.
    LineEnd,
    /// `gg` (count: that line, else the first line).
    FirstLine,
    /// `G` (count: that line, else the last line).
    LastLine,
    /// Enter, `+`: first non-blank of the next line.
    NextLineStart,
    /// `-`: first non-blank of the previous line.
    PrevLineStart,
    Find {
        target: String,
        forward: bool,
        till: bool,
    },
    /// `;` (`false`) and `,` (`true`).
    RepeatFind {
        reverse: bool,
    },
    /// `%`.
    MatchingBracket,
    PageDown,
    PageUp,
    HalfPageDown,
    HalfPageUp,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Operator {
    Delete,
    Change,
    Yank,
    Indent,
    Unindent,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InsertAt {
    /// `i`
    Before,
    /// `a`
    After,
    /// `I`
    LineStart,
    /// `A`
    LineEnd,
    /// `o`
    LineBelow,
    /// `O`
    LineAbove,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VisualOp {
    Delete,
    Change,
    Yank,
    Indent,
    Unindent,
    Upper,
    Lower,
    ToggleCase,
    Join,
    /// `o`: swap the cursor and the other end.
    SwapEnds,
    /// `I` (`false`) / `A` (`true`) in VISUAL BLOCK: insert on every row.
    BlockInsert(bool),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ViCommand {
    Move {
        motion: Motion,
        count: Option<usize>,
    },
    Operate {
        op: Operator,
        motion: Motion,
        count: Option<usize>,
    },
    /// `dd` `cc` `yy` `>>` `<<` (and `S`, `Y`).
    OperateLines {
        op: Operator,
        count: Option<usize>,
    },
    Insert(InsertAt),
    /// `x` (`false`) / `X` (`true`).
    DeleteChars {
        count: Option<usize>,
        before: bool,
    },
    /// `s`.
    Substitute {
        count: Option<usize>,
    },
    /// `p` (`false`) / `P` (`true`).
    Put {
        before: bool,
        count: Option<usize>,
    },
    /// `r{char}`.
    Replace {
        with: String,
        count: Option<usize>,
    },
    /// `J`.
    Join {
        count: Option<usize>,
    },
    /// `~`.
    ToggleCase {
        count: Option<usize>,
    },
    Undo {
        count: Option<usize>,
    },
    Redo {
        count: Option<usize>,
    },
    /// `/` (`false`) and `?` (`true`).
    Search {
        backward: bool,
    },
    /// `n` (`false`) and `N` (`true`).
    SearchNext {
        reverse: bool,
    },
    /// `*` (`false`) and `#` (`true`).
    SearchWord {
        backward: bool,
    },
    /// `v` `V` `Ctrl+v`: enter (or leave, or switch) a VISUAL mode.
    Visual(ViMode),
    VisualOp(VisualOp),
    Escape,
    /// `:` (Ex commands are not implemented; the GUI says what to use instead).
    Ex,
    /// A Vim key this editor does not implement (the GUI says so; nothing changes).
    Unsupported(String),
}

impl ViCommand {
    /// Whether the command may change the text (checked against read-only and other
    /// refusals before it runs). Entering INSERT counts: typing would change the text.
    pub fn modifies(&self) -> bool {
        match self {
            Self::Move { .. }
            | Self::Search { .. }
            | Self::SearchNext { .. }
            | Self::SearchWord { .. }
            | Self::Visual(_)
            | Self::Escape
            | Self::Ex
            | Self::Unsupported(_) => false,
            Self::Operate { op, .. } | Self::OperateLines { op, .. } => *op != Operator::Yank,
            Self::VisualOp(op) => !matches!(op, VisualOp::Yank | VisualOp::SwapEnds),
            Self::Insert(_)
            | Self::DeleteChars { .. }
            | Self::Substitute { .. }
            | Self::Put { .. }
            | Self::Replace { .. }
            | Self::Join { .. }
            | Self::ToggleCase { .. }
            | Self::Undo { .. }
            | Self::Redo { .. } => true,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Cancel {
    /// A count over [`MAX_COUNT`].
    CountTooLarge,
    /// More than [`MAX_PENDING_KEYS`] keys.
    TooLong,
    /// A key that does not complete the pending command (nothing changes).
    Invalid,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Parsed {
    /// More keys are needed.
    Pending,
    Command(ViCommand),
    /// The pending keys were dropped.
    Cancelled(Cancel),
    /// A key with no meaning here, with nothing pending (nothing changes).
    Ignored,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Prefix {
    G,
    Find { forward: bool, till: bool },
    Replace,
}

#[derive(Clone, Debug, Default)]
pub struct Parser {
    keys: usize,
    count: Option<usize>,
    operator: Option<(Operator, Option<usize>)>,
    prefix: Option<Prefix>,
}

impl Parser {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Whether some keys of an unfinished command are held.
    pub fn is_pending(&self) -> bool {
        self.keys > 0
    }

    /// The pending keys as shown in the status bar (`2d`, `g`, `f`), at most a few chars.
    pub fn pending_label(&self) -> String {
        let mut label = String::new();
        if let Some((op, count)) = self.operator {
            if let Some(count) = count {
                label.push_str(&count.to_string());
            }
            label.push(match op {
                Operator::Delete => 'd',
                Operator::Change => 'c',
                Operator::Yank => 'y',
                Operator::Indent => '>',
                Operator::Unindent => '<',
            });
        }
        if let Some(count) = self.count {
            label.push_str(&count.to_string());
        }
        match self.prefix {
            Some(Prefix::G) => label.push('g'),
            Some(Prefix::Find { forward, till }) => label.push(match (forward, till) {
                (true, false) => 'f',
                (false, false) => 'F',
                (true, true) => 't',
                (false, true) => 'T',
            }),
            Some(Prefix::Replace) => label.push('r'),
            None => {}
        }
        label
    }

    pub fn feed(&mut self, key: &ViKey, mode: ViMode) -> Parsed {
        if *key == ViKey::Escape {
            self.reset();
            return Parsed::Command(ViCommand::Escape);
        }
        self.keys += 1;
        if self.keys > MAX_PENDING_KEYS {
            self.reset();
            return Parsed::Cancelled(Cancel::TooLong);
        }
        let result = self.step(key, mode);
        match result {
            Parsed::Pending => {}
            _ => self.reset(),
        }
        result
    }

    fn total_count(&self) -> Result<Option<usize>, Cancel> {
        let outer = self.operator.and_then(|(_, count)| count);
        match (outer, self.count) {
            (None, None) => Ok(None),
            (Some(a), None) | (None, Some(a)) => Ok(Some(a)),
            (Some(a), Some(b)) => match a.checked_mul(b) {
                Some(total) if total <= MAX_COUNT => Ok(Some(total)),
                _ => Err(Cancel::CountTooLarge),
            },
        }
    }

    fn step(&mut self, key: &ViKey, mode: ViMode) -> Parsed {
        if let Some(prefix) = self.prefix {
            return self.after_prefix(prefix, key);
        }
        let text = match key {
            ViKey::Char(text) => Some(text.as_str()),
            _ => None,
        };
        // Counts: 1-9 start one, 0 continues it (a leading 0 is the line-start motion).
        if let Some(digit) = text.and_then(single_digit)
            && (digit != 0 || self.count.is_some())
        {
            let next = self
                .count
                .unwrap_or(0)
                .checked_mul(10)
                .and_then(|n| n.checked_add(digit));
            return match next {
                Some(n) if n <= MAX_COUNT => {
                    self.count = Some(n);
                    Parsed::Pending
                }
                _ => Parsed::Cancelled(Cancel::CountTooLarge),
            };
        }
        if let Some(motion) = self.motion_key(key) {
            return self.with_motion(motion);
        }
        match text {
            Some("g") => {
                self.prefix = Some(Prefix::G);
                return Parsed::Pending;
            }
            Some(c @ ("f" | "F" | "t" | "T")) => {
                self.prefix = Some(Prefix::Find {
                    forward: c == "f" || c == "t",
                    till: c == "t" || c == "T",
                });
                return Parsed::Pending;
            }
            _ => {}
        }
        if let Some((op, _)) = self.operator {
            // `dd`, `cc`, `yy`, `>>`, `<<`: the operator key again works on whole lines.
            if text == Some(operator_key(op)) {
                return self.finish(|count| ViCommand::OperateLines { op, count });
            }
            return Parsed::Cancelled(Cancel::Invalid);
        }
        if mode.is_visual() {
            return self.visual_key(key, text, mode);
        }
        self.normal_key(key, text)
    }

    fn after_prefix(&mut self, prefix: Prefix, key: &ViKey) -> Parsed {
        self.prefix = None;
        match prefix {
            Prefix::G => match key {
                ViKey::Char(c) if c == "g" => self.with_motion(Motion::FirstLine),
                _ => Parsed::Cancelled(Cancel::Invalid),
            },
            Prefix::Find { forward, till } => match key {
                ViKey::Char(c) => self.with_motion(Motion::Find {
                    target: c.clone(),
                    forward,
                    till,
                }),
                _ => Parsed::Cancelled(Cancel::Invalid),
            },
            Prefix::Replace => match key {
                ViKey::Char(c) => self.finish(|count| ViCommand::Replace {
                    with: c.clone(),
                    count,
                }),
                _ => Parsed::Cancelled(Cancel::Invalid),
            },
        }
    }

    fn motion_key(&self, key: &ViKey) -> Option<Motion> {
        Some(match key {
            ViKey::Left | ViKey::Backspace => Motion::Left,
            ViKey::Right => Motion::Right,
            ViKey::Up => Motion::Up,
            ViKey::Down => Motion::Down,
            ViKey::Home => Motion::LineStart,
            ViKey::End => Motion::LineEnd,
            ViKey::Enter => Motion::NextLineStart,
            ViKey::PageDown | ViKey::Ctrl('f') => Motion::PageDown,
            ViKey::PageUp | ViKey::Ctrl('b') => Motion::PageUp,
            ViKey::Ctrl('d') => Motion::HalfPageDown,
            ViKey::Ctrl('u') => Motion::HalfPageUp,
            ViKey::Char(c) => match c.as_str() {
                "h" => Motion::Left,
                "l" | " " => Motion::Right,
                "j" => Motion::Down,
                "k" => Motion::Up,
                "w" => Motion::WordForward(false),
                "W" => Motion::WordForward(true),
                "b" => Motion::WordBackward(false),
                "B" => Motion::WordBackward(true),
                "e" => Motion::WordEnd(false),
                "E" => Motion::WordEnd(true),
                "0" => Motion::LineStart,
                "^" => Motion::FirstNonBlank,
                "$" => Motion::LineEnd,
                "G" => Motion::LastLine,
                "+" => Motion::NextLineStart,
                "-" => Motion::PrevLineStart,
                ";" => Motion::RepeatFind { reverse: false },
                "," => Motion::RepeatFind { reverse: true },
                "%" => Motion::MatchingBracket,
                _ => return None,
            },
            _ => return None,
        })
    }

    fn with_motion(&mut self, motion: Motion) -> Parsed {
        match self.operator {
            Some((op, _)) => self.finish(|count| ViCommand::Operate { op, motion, count }),
            None => self.finish(|count| ViCommand::Move { motion, count }),
        }
    }

    fn finish(&mut self, make: impl FnOnce(Option<usize>) -> ViCommand) -> Parsed {
        match self.total_count() {
            Ok(count) => Parsed::Command(make(count)),
            Err(cancel) => Parsed::Cancelled(cancel),
        }
    }

    fn start_operator(&mut self, op: Operator) -> Parsed {
        self.operator = Some((op, self.count.take()));
        Parsed::Pending
    }

    fn normal_key(&mut self, key: &ViKey, text: Option<&str>) -> Parsed {
        if let ViKey::Ctrl(c) = key {
            return match c {
                'r' => self.finish(|count| ViCommand::Redo { count }),
                'v' => Parsed::Command(ViCommand::Visual(ViMode::VisualBlock)),
                _ => Parsed::Ignored,
            };
        }
        let Some(text) = text else {
            return Parsed::Ignored;
        };
        let simple = |command: ViCommand| Parsed::Command(command);
        match text {
            "d" => self.start_operator(Operator::Delete),
            "c" => self.start_operator(Operator::Change),
            "y" => self.start_operator(Operator::Yank),
            ">" => self.start_operator(Operator::Indent),
            "<" => self.start_operator(Operator::Unindent),
            "D" => self.finish(|count| ViCommand::Operate {
                op: Operator::Delete,
                motion: Motion::LineEnd,
                count,
            }),
            "C" => self.finish(|count| ViCommand::Operate {
                op: Operator::Change,
                motion: Motion::LineEnd,
                count,
            }),
            "S" => self.finish(|count| ViCommand::OperateLines {
                op: Operator::Change,
                count,
            }),
            "Y" => self.finish(|count| ViCommand::OperateLines {
                op: Operator::Yank,
                count,
            }),
            "i" => simple(ViCommand::Insert(InsertAt::Before)),
            "a" => simple(ViCommand::Insert(InsertAt::After)),
            "I" => simple(ViCommand::Insert(InsertAt::LineStart)),
            "A" => simple(ViCommand::Insert(InsertAt::LineEnd)),
            "o" => simple(ViCommand::Insert(InsertAt::LineBelow)),
            "O" => simple(ViCommand::Insert(InsertAt::LineAbove)),
            "x" => self.finish(|count| ViCommand::DeleteChars {
                count,
                before: false,
            }),
            "X" => self.finish(|count| ViCommand::DeleteChars {
                count,
                before: true,
            }),
            "s" => self.finish(|count| ViCommand::Substitute { count }),
            "p" => self.finish(|count| ViCommand::Put {
                before: false,
                count,
            }),
            "P" => self.finish(|count| ViCommand::Put {
                before: true,
                count,
            }),
            "r" => {
                self.prefix = Some(Prefix::Replace);
                Parsed::Pending
            }
            "J" => self.finish(|count| ViCommand::Join { count }),
            "~" => self.finish(|count| ViCommand::ToggleCase { count }),
            "u" => self.finish(|count| ViCommand::Undo { count }),
            "/" => simple(ViCommand::Search { backward: false }),
            "?" => simple(ViCommand::Search { backward: true }),
            "n" => simple(ViCommand::SearchNext { reverse: false }),
            "N" => simple(ViCommand::SearchNext { reverse: true }),
            "*" => simple(ViCommand::SearchWord { backward: false }),
            "#" => simple(ViCommand::SearchWord { backward: true }),
            "v" => simple(ViCommand::Visual(ViMode::Visual)),
            "V" => simple(ViCommand::Visual(ViMode::VisualLine)),
            ":" => simple(ViCommand::Ex),
            "." | "q" | "@" | "\"" | "m" | "'" | "`" | "R" | "H" | "M" | "L" | "{" | "}" | "("
            | ")" | "z" | "Z" | "&" | "U" | "K" | "Q" => {
                simple(ViCommand::Unsupported(text.to_owned()))
            }
            _ => Parsed::Ignored,
        }
    }

    fn visual_key(&mut self, key: &ViKey, text: Option<&str>, mode: ViMode) -> Parsed {
        if let ViKey::Ctrl(c) = key {
            return match c {
                'v' => Parsed::Command(ViCommand::Visual(ViMode::VisualBlock)),
                _ => Parsed::Ignored,
            };
        }
        let Some(text) = text else {
            return Parsed::Ignored;
        };
        let op = |op: VisualOp| Parsed::Command(ViCommand::VisualOp(op));
        match text {
            "d" | "x" | "X" | "D" => op(VisualOp::Delete),
            "c" | "s" | "C" | "S" | "R" => op(VisualOp::Change),
            "y" | "Y" => op(VisualOp::Yank),
            ">" => op(VisualOp::Indent),
            "<" => op(VisualOp::Unindent),
            "U" => op(VisualOp::Upper),
            "u" => op(VisualOp::Lower),
            "~" => op(VisualOp::ToggleCase),
            "J" => op(VisualOp::Join),
            "o" | "O" => op(VisualOp::SwapEnds),
            "I" if mode == ViMode::VisualBlock => op(VisualOp::BlockInsert(false)),
            "A" if mode == ViMode::VisualBlock => op(VisualOp::BlockInsert(true)),
            "v" => Parsed::Command(ViCommand::Visual(ViMode::Visual)),
            "V" => Parsed::Command(ViCommand::Visual(ViMode::VisualLine)),
            ":" => Parsed::Command(ViCommand::Ex),
            "p" | "P" | "r" | "I" | "A" | "i" | "a" | "." | "\"" | "=" | "!" | "g?" => {
                Parsed::Command(ViCommand::Unsupported(text.to_owned()))
            }
            _ => Parsed::Ignored,
        }
    }
}

fn single_digit(text: &str) -> Option<usize> {
    let mut chars = text.chars();
    match (chars.next(), chars.next()) {
        (Some(c @ '0'..='9'), None) => Some(c as usize - '0' as usize),
        _ => None,
    }
}

fn operator_key(op: Operator) -> &'static str {
    match op {
        Operator::Delete => "d",
        Operator::Change => "c",
        Operator::Yank => "y",
        Operator::Indent => ">",
        Operator::Unindent => "<",
    }
}
