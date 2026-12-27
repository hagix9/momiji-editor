// SPDX-License-Identifier: Apache-2.0
//! Phase 8-8-7: Vi mode in the plain-text editor (shell side).
//!
//! One application keystroke interceptor (it runs before key bindings, menus and the input
//! method) takes Vi keys only when every condition of `vi_applies` holds: Vi on, the keyboard
//! focus in the text editor (the innermost key context is `MomijiEditor`, so find fields,
//! settings, dialogs and the outline tree never see Vi), a plain-text tab (no Markdown,
//! outline, comparison or read-only large-file view), no composition, no completion popup.
//! Otherwise the keystroke goes on exactly as without Vi.
//!
//! Commands are parsed and planned in `momiji_core::vi_parse` / `vi_plan` (pure, tested
//! there). Here they run through the editor's own paths: edits through
//! `App::replace_ranges_at` (one undo step, revision checked, read-only and undo capacity
//! refused), undo/redo through `route` (large steps in the background, R1), indentation
//! through the editor's indent command, new lines through its newline (auto indent), search
//! through the find panel. A command that changes text is checked with `edit_refusal`
//! first. The Vi register is kept here, in memory; the system clipboard is never read or
//! written by Vi.

use gpui::{Context, Focusable, KeystrokeEvent, Subscription, Window};
use momiji_core::multicursor::MAX_SELECTIONS;
use momiji_core::vi_parse::{Cancel, InsertAt, Parsed, Parser, ViCommand, ViKey, ViMode, VisualOp};
use momiji_core::vi_plan::{
    self, CursorTarget, Effect, FindSpec, Notice, Register, block_rectangle, resolve_cursor,
    visual_selection,
};
use momiji_core::{BytePos, LineIndex, Revision, Selection};

use super::Shell;
use super::editor::EditorAction;
use super::outline_panel::TabViewMode;
use crate::{CommandArgs, CommandId, DocumentId, ViewId};

/// Phase 8-8-7-R1 (IA-02): how long a counted undo or redo may run on the GUI thread before it
/// lets the window handle input and paint again (it goes on at the next turn of the event
/// loop). Well under the 100 ms GUI-return contract.
const REPLAY_SLICE: std::time::Duration = std::time::Duration::from_millis(8);

/// gui-test only (Phase 8-8-7-R1, IA-02): one step per slice, so that a key or an edit can
/// reliably arrive between two slices of a counted undo or redo (small steps are fast enough
/// that a whole history fits in one slice).
#[cfg(feature = "gui-test")]
pub(super) static ONE_STEP_SLICES: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// gui-test only (Phase 8-8-7-R1, IA-03): the next VISUAL BLOCK insert finds no carets to
/// place, to verify that it neither enters INSERT nor leaves a partial change.
#[cfg(feature = "gui-test")]
pub(super) static FAIL_NEXT_BLOCK_PLACEMENT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// gui-test only (Phase 8-8-7-R2, R1-IA-01): the next VISUAL BLOCK insert or change plans no
/// caret for its first row (one row of the block fails), to verify that the whole command is
/// refused rather than run on the other rows.
#[cfg(feature = "gui-test")]
pub(super) static DROP_ONE_BLOCK_CARET: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// gui-test only (Phase 8-8-7-R2, R1-IA-02): background block plans started and not yet ended
/// (queued or running, cancelled or not), and the most seen at once.
#[cfg(feature = "gui-test")]
pub(super) static BLOCK_PLANS_LIVE: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
#[cfg(feature = "gui-test")]
pub(super) static BLOCK_PLANS_PEAK: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// gui-test only (Phase 8-8-7-R1, IA-05): delays the background copy of a block yank, so that
/// an Esc, an edit or another tab reliably arrives before it ends.
#[cfg(feature = "gui-test")]
pub(super) static BLOCK_YANK_TEST_DELAY_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// gui-test only (Phase 8-8-7-R1, IA-05): how long the GUI thread took to apply the last
/// background block plan, in microseconds.
#[cfg(feature = "gui-test")]
pub(super) static LAST_BLOCK_APPLY_US: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// The key context of the text editor element.
const EDITOR_CONTEXT: &str = "MomijiEditor";

#[derive(Default)]
pub(super) struct ViState {
    /// The persisted setting (`editor.vi_mode`).
    pub(super) enabled: bool,
    pub(super) mode: ViMode,
    parser: Parser,
    anchor: BytePos,
    cursor: BytePos,
    want_column: Option<usize>,
    last_find: Option<FindSpec>,
    register: Option<Register>,
    search_backward: bool,
    /// The view the transient state belongs to; another view starts over in NORMAL.
    view: Option<ViewId>,
    /// The selections the last Vi command left (a click or another command changes them).
    shown: Option<Vec<Selection>>,
    /// Phase 8-8-7-R1 (IA-02): a counted undo or redo that is still running.
    replay: Option<ViReplay>,
    /// Bumped for every counted undo or redo and every stop: a continuation scheduled for an
    /// older one does nothing.
    replay_generation: u64,
    /// IA-05: a large block yank being copied in the background.
    yank: Option<PendingYank>,
    yank_generation: u64,
    /// IA-02: the notice of a counted undo or redo that ended while one of its steps was still
    /// in the background; shown after the editor's own notice for that step.
    replay_notice: Option<String>,
    /// IA-05: the rest of a large block delete or change, waiting for its edits' commit.
    block_edit: Option<PendingBlockEdit>,
    /// R2 (R1-IA-01): background block plans whose task has not ended yet, cancelled ones
    /// included (a cancel drops the result, not the work). At most one at a time: a new one
    /// is refused until it ends, so cancelled plans never pile up.
    block_plans: usize,
    interceptor: Option<Subscription>,
}

/// Phase 8-8-7-R1 (IA-02): `count u` / `count Ctrl+r`. Small steps run a few milliseconds at a
/// time; a large step runs in the editor's background replay (R1) and the count goes on when
/// it has been committed. Every step checks that it is still the same view, document,
/// revision and selections that the previous step left; otherwise the rest is not run.
struct ViReplay {
    forward: bool,
    total: usize,
    done: usize,
    view: ViewId,
    document: DocumentId,
    revision: Revision,
    selections: Vec<Selection>,
    /// A large step is running in the editor's background replay.
    waiting: bool,
}

/// IA-05: a VISUAL BLOCK yank, delete or change of at least this many rows is planned (the
/// block copied and its edits computed) in the background.
const BLOCK_YANK_BACKGROUND_ROWS: usize = 2_000;

/// IA-05: what a background block yank plans from (owned copies of the plan's context).
struct BlockYankInput {
    snapshot: momiji_core::Snapshot,
    cursor: BytePos,
    anchor: BytePos,
    tab_width: usize,
    page_rows: usize,
    want_column: Option<usize>,
    line_ending: String,
    op: VisualOp,
}

/// IA-05: a plan whose edits run as a background bulk edit.
struct PendingBlockEdit {
    plan: vi_plan::Plan,
    tab_width: usize,
}

/// IA-05: the target a background block yank was started for. Its result is used only while
/// this is still the pending yank (same generation) and the view, document and revision are
/// unchanged.
struct PendingYank {
    generation: u64,
    view: ViewId,
    document: DocumentId,
    revision: Revision,
}

/// Why a counted undo or redo ended before its count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReplayStop {
    /// Nothing left to undo or redo: a normal end.
    HistoryEnd,
    /// Esc, another key, a background step cancelled or discarded.
    Cancelled,
    /// Another tab, another document, an edit or a moved caret.
    Interrupted,
    /// The editor refused the step (read-only, a composition, another large edit).
    Refused,
}

impl ViState {
    pub(super) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            ..Self::default()
        }
    }

    /// Drops everything that belongs to one moment of editing (never persisted, never
    /// carried to another tab): mode, pending keys, VISUAL ends, kept column.
    fn reset_transient(&mut self) {
        self.mode = ViMode::Normal;
        self.yank = None;
        self.block_edit = None;
        self.parser.reset();
        self.shown = None;
        self.want_column = None;
    }

    /// gui-test: a running counted undo or redo (done, total).
    #[cfg(feature = "gui-test")]
    pub(super) fn probe_replay(&self) -> Option<(usize, usize)> {
        self.replay.as_ref().map(|job| (job.done, job.total))
    }

    /// gui-test: whether a background block yank is pending.
    #[cfg(feature = "gui-test")]
    pub(super) fn probe_yank_pending(&self) -> bool {
        self.yank.is_some()
    }

    /// gui-test: the mode and the pending keys, for the harness.
    #[cfg(feature = "gui-test")]
    pub(super) fn probe(&self) -> (ViMode, bool, Option<&Register>) {
        (self.mode, self.parser.is_pending(), self.register.as_ref())
    }

    /// gui-test (R2): everything of the Vi state a refused command must leave as it was.
    #[cfg(feature = "gui-test")]
    pub(super) fn probe_full(&self) -> String {
        format!(
            "mode={:?} cursor={:?} anchor={:?} want={:?} pending={} register={:?}",
            self.mode,
            self.cursor,
            self.anchor,
            self.want_column,
            self.parser.is_pending(),
            self.register
        )
    }
}

/// The GPUI keystroke as a Vi key, or `None` when Vi does not take it (it then goes on as
/// usual). `Some(None)`: taken and ignored (a key that would edit text in NORMAL).
/// R2 (R1-IA-01): the carets a VISUAL BLOCK insert, append or change will enter INSERT with,
/// planned on `snapshot` (the text the plan was made on) before anything is committed. `None`
/// for any other plan.
fn planned_block_carets(
    snapshot: &momiji_core::Snapshot,
    plan: &vi_plan::Plan,
    tab_width: usize,
) -> Option<Result<Vec<Selection>, momiji_core::EditError>> {
    let Effect::BlockInsert { rows, column } = &plan.effect else {
        return None;
    };
    #[allow(unused_mut)]
    let mut carets = vi_plan::block_carets(snapshot, &plan.edits, rows, *column, tab_width);
    #[cfg(feature = "gui-test")]
    if DROP_ONE_BLOCK_CARET.swap(false, std::sync::atomic::Ordering::SeqCst)
        && let Ok(carets) = &mut carets
        && !carets.is_empty()
    {
        carets.remove(0);
    }
    Some(carets)
}

/// gui-test (R2): counts a background block plan as ended when its task ends (also when its
/// result is dropped).
#[cfg(feature = "gui-test")]
struct LiveGuard;

#[cfg(feature = "gui-test")]
impl Drop for LiveGuard {
    fn drop(&mut self) {
        BLOCK_PLANS_LIVE.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

fn vi_key(keystroke: &gpui::Keystroke) -> Option<Option<ViKey>> {
    let m = keystroke.modifiers;
    if m.platform || m.function || m.alt {
        return None;
    }
    let key = keystroke.key.as_str();
    if m.control {
        if m.shift {
            return None;
        }
        return match key {
            "f" | "b" | "d" | "u" | "r" | "v" => key.chars().next().map(|c| Some(ViKey::Ctrl(c))),
            _ => None,
        };
    }
    Some(Some(match key {
        "escape" => ViKey::Escape,
        "enter" | "return" => ViKey::Enter,
        "backspace" => ViKey::Backspace,
        "delete" => ViKey::Char("x".into()),
        "tab" => return Some(None),
        "left" => ViKey::Left,
        "right" => ViKey::Right,
        "up" => ViKey::Up,
        "down" => ViKey::Down,
        "home" => ViKey::Home,
        "end" => ViKey::End,
        "pageup" => ViKey::PageUp,
        "pagedown" => ViKey::PageDown,
        _ => match keystroke.key_char.as_deref() {
            Some(text) if !text.is_empty() && !text.chars().any(char::is_control) => {
                ViKey::Char(text.to_owned())
            }
            _ => return None,
        },
    }))
}

impl Shell {
    pub(super) fn install_vi_interceptor(&mut self, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        self.vi.interceptor = Some(cx.intercept_keystrokes(
            move |event: &KeystrokeEvent, window: &mut Window, cx: &mut gpui::App| {
                let taken = weak
                    .update(cx, |shell, cx| {
                        let taken = shell.vi_keystroke(event, window, cx);
                        // The editor's text guard follows the mode at once, not at the next
                        // frame (text typed right after `i` must be accepted).
                        shell.vi_sync_editor(cx);
                        taken
                    })
                    .unwrap_or(false);
                if taken {
                    cx.stop_propagation();
                }
            },
        ));
    }

    /// Whether the active tab is one Vi works in (independent of the keyboard focus).
    fn vi_tab_applies(&self) -> bool {
        self.active_view_mode() == TabViewMode::Text
            && self.active_diff_tab_id().is_none()
            && self.tabs.get(self.active).is_some_and(|tab| {
                tab.large_file.is_none()
                    && tab.lazy_large_file.is_none()
                    && tab.folder_compare_tab.is_none()
            })
    }

    fn vi_applies(&self, event: &KeystrokeEvent, cx: &gpui::App) -> bool {
        let in_editor = event
            .context_stack
            .last()
            .and_then(|context| context.primary())
            .is_some_and(|entry| entry.key.as_ref() == EDITOR_CONTEXT);
        // The text fields of the LAN sharing panel are editors too, but not the document.
        let in_field = event
            .context_stack
            .iter()
            .any(|context| context.contains(super::TEXT_INPUT_CONTEXT));
        in_editor
            && !in_field
            && self.vi_tab_applies()
            && !self.any_ime_composing(cx)
            && self.panels.completion.is_none()
    }

    /// The view whose caret is a Vi command caret now (for the editor's text guard and box
    /// caret), refreshed every frame.
    pub(super) fn vi_command_view(&self, cx: &gpui::App) -> Option<ViewId> {
        (self.vi.enabled && self.vi.mode != ViMode::Insert && self.vi_tab_applies())
            .then(|| self.editor.read(cx).view)
    }

    pub(super) fn vi_sync_editor(&mut self, cx: &mut Context<Self>) {
        let view = self.vi_command_view(cx);
        // VISUAL / VISUAL LINE: the box goes on the Vi cursor (the caret Vi left is the
        // selection's exclusive end). VISUAL BLOCK keeps its own carets.
        let visual = match (self.vi.mode, self.vi.shown.as_deref()) {
            (ViMode::Visual | ViMode::VisualLine, Some([shown])) => {
                Some((shown.head, self.vi.cursor))
            }
            _ => None,
        };
        self.editor
            .update(cx, |editor, _| editor.set_vi_command_view(view, visual));
    }

    /// Phase 8-10-1: a Vi selection, a command typed halfway or a background step is under way;
    /// the text under it must not be replaced from outside.
    pub(super) fn vi_in_progress(&self) -> bool {
        self.vi.enabled
            && (matches!(
                self.vi.mode,
                ViMode::Visual | ViMode::VisualLine | ViMode::VisualBlock
            ) || self.vi.parser.is_pending()
                || self.vi.replay.is_some()
                || self.vi.yank.is_some()
                || self.vi.block_edit.is_some())
    }

    fn vi_new_view(&mut self, view: ViewId) {
        // Phase 10-4: INSERT entered while files named at start are opening goes on in them.
        if self.vi.mode != ViMode::Insert || self.startup_open.is_none() {
            self.vi.reset_transient();
        }
        self.vi.view = Some(view);
    }

    /// Phase 10-4: the held text was entered; INSERT goes on where it went.
    pub(super) fn vi_follow_held_input(&mut self, cx: &mut Context<Self>) {
        if self.vi.enabled && self.vi.mode == ViMode::Insert {
            self.vi.view = Some(self.editor.read(cx).view);
            self.vi_sync_editor(cx);
        }
    }

    /// Called every frame: pending keys do not outlive the editor's focus.
    pub(super) fn vi_frame(&mut self, window: &Window, cx: &mut Context<Self>) {
        // Another tab (or another view of a split) starts over in NORMAL: no mode, pending
        // keys or VISUAL selection carries over.
        let current = self.editor.read(cx).view;
        if self.vi.enabled && self.vi.view != Some(current) {
            self.vi_replay_stop(ReplayStop::Interrupted, cx);
            self.vi_new_view(current);
        }
        let focused = self.editor.read(cx).focus.is_focused(window);
        if self.vi.parser.is_pending() && !focused {
            self.vi.parser.reset();
        }
        self.vi_sync_editor(cx);
    }

    /// No other Esc handler wants this Esc (menus, the AI panel, completion), so Vi may use it.
    fn vi_escape_free(&self, window: &Window, cx: &mut Context<Self>) -> bool {
        let ai_busy = matches!(
            self.ai.controller.phase,
            crate::ai_features::AiPanelPhase::Running
                | crate::ai_features::AiPanelPhase::ResolvingEndpoint
        );
        self.editor_menu.is_none()
            && !ai_busy
            && !(self.ai.controller.panel_open && self.ai_focused_input(window, cx).is_none())
            && self.outline.context_menu.is_none()
            && self.outline.add_menu_open.is_none()
            && self.panels.completion.is_none()
    }

    fn vi_keystroke(
        &mut self,
        event: &KeystrokeEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.vi.enabled {
            return false;
        }
        if !self.vi_applies(event, cx) {
            if self.vi.parser.is_pending() {
                self.vi.parser.reset();
                cx.notify();
            }
            return false;
        }
        let view = self.editor.read(cx).view;
        if self.vi.view != Some(view) {
            self.vi_replay_stop(ReplayStop::Interrupted, cx);
            self.vi_new_view(view);
        }
        let Some(key) = vi_key(&event.keystroke) else {
            return false;
        };
        // IA-05: while a large block yank is copied, Esc cancels it and every other key is
        // refused (it would act on a register that is not there yet).
        if self.vi.yank.is_some() {
            if key == Some(ViKey::Escape) {
                if self.vi.block_edit.take().is_some() {
                    self.editor
                        .update(cx, |editor, cx| editor.cancel_bulk_edit(cx));
                }
                self.vi.yank = None;
                self.notice = Some(
                    self.t(
                        "Vi：矩形の操作を中止しました",
                        "Vi: block command cancelled",
                    )
                    .into(),
                );
            } else {
                self.notice = Some(
                    self.t(
                        "Vi：矩形を処理中です（Esc で中止）",
                        "Vi: working on the block (Esc cancels)",
                    )
                    .into(),
                );
            }
            cx.notify();
            return true;
        }
        // IA-02: a key while a counted undo or redo runs stops it (what has been done stays
        // done and is reported). Esc also cancels a large step running in the background and
        // ends there; any other key then runs as usual.
        if self.vi.replay.is_some() && self.vi.mode != ViMode::Insert {
            let escape = key == Some(ViKey::Escape);
            if escape {
                self.editor.update(cx, |editor, cx| {
                    editor.cancel_bulk_edit(cx);
                });
            }
            self.vi_replay_stop(ReplayStop::Cancelled, cx);
            if escape {
                return true;
            }
        }
        if self.vi.mode == ViMode::Insert {
            if key == Some(ViKey::Escape) && self.vi_escape_free(window, cx) {
                self.vi_leave_insert(cx);
                return true;
            }
            return false;
        }
        let Some(key) = key else {
            return true;
        };
        if key == ViKey::Escape {
            if !self.vi_escape_free(window, cx) {
                return false;
            }
            // Outside VISUAL, Esc first does what it does without Vi (cancel a bulk edit,
            // back to a single cursor).
            let editor = self.editor.read(cx);
            if !self.vi.mode.is_visual()
                && !self.vi.parser.is_pending()
                && (editor.bulk_running() || editor.has_multiple_cursors())
            {
                return false;
            }
        }
        match self.vi.parser.feed(&key, self.vi.mode) {
            Parsed::Pending => cx.notify(),
            Parsed::Ignored => {}
            Parsed::Cancelled(cancel) => {
                if let Some(text) = match cancel {
                    Cancel::CountTooLarge => Some(self.t(
                        "Vi：回数が大きすぎます（最大 99999）",
                        "Vi: count too large (at most 99999)",
                    )),
                    Cancel::TooLong => Some(self.t(
                        "Vi：入力が長すぎるため取り消しました",
                        "Vi: the command was too long and was cancelled",
                    )),
                    Cancel::Invalid => None,
                } {
                    self.notice = Some(text.into());
                }
                cx.notify();
            }
            Parsed::Command(command) => self.vi_execute(command, window, cx),
        }
        true
    }

    fn vi_leave_insert(&mut self, cx: &mut Context<Self>) {
        self.vi.mode = ViMode::Normal;
        self.vi.parser.reset();
        self.vi.want_column = None;
        let (single, head) = {
            let editor = self.editor.read(cx);
            let selections = editor
                .app
                .view_state(editor.view)
                .map(|state| state.selections)
                .unwrap_or_default();
            (selections.len() == 1, selections.first().map(|s| s.head))
        };
        // Back one character, as in Vi (not past the line start); several carets stay.
        if single && let Some(head) = head {
            let target = {
                let editor = self.editor.read(cx);
                editor.app.snapshot(editor.view).ok().and_then(|snapshot| {
                    let line = snapshot.byte_to_line(head).ok()?;
                    let start = snapshot.line_range(line, false).ok()?.start;
                    let back = if head > start {
                        momiji_core::vi::cluster_left(&snapshot, head, 1).ok()?
                    } else {
                        head
                    };
                    momiji_core::vi::clamp_normal(&snapshot, back).ok()
                })
            };
            if let Some(target) = target {
                // The Vi cursor follows the caret typed in INSERT; otherwise the next command
                // would start from where INSERT began (G-2).
                self.vi.cursor = target;
                self.vi.anchor = target;
                self.vi_show(vec![Selection::caret(target)], None, cx);
            }
        }
        cx.notify();
    }

    /// Shows `selections` (and a VISUAL BLOCK rectangle) and remembers them.
    fn vi_show(
        &mut self,
        selections: Vec<Selection>,
        rectangle: Option<momiji_core::Rectangle>,
        cx: &mut Context<Self>,
    ) -> bool {
        let result = self.editor.update(cx, |editor, cx| {
            editor.vi_select(selections, rectangle, cx)?;
            // What the editor holds now (a rectangle is kept as carets of its own), so the
            // next command can tell whether anything else moved the caret since.
            Ok(editor
                .app
                .view_state(editor.view)
                .map(|state| state.selections)
                .unwrap_or_default())
        });
        match result {
            Ok(shown) => {
                self.vi.shown = Some(shown);
                true
            }
            Err(error) => {
                self.report(error, cx);
                false
            }
        }
    }

    fn vi_notice(&mut self, notice: &Notice, cx: &mut Context<Self>) {
        let text = match notice {
            Notice::Ex => self.t(
                concat!(
                    "Vi：「:」コマンドは未対応です（保存は ",
                    crate::os_words::main_key!(),
                    "S、閉じるは ",
                    crate::os_words::main_key!(),
                    "W、行移動は「行番号G」）"
                ),
                concat!(
                    "Vi: \":\" commands are not supported (save ",
                    crate::os_words::main_key!(),
                    "S, close ",
                    crate::os_words::main_key!(),
                    "W, go to line: number G)"
                ),
            ),
            Notice::Unsupported(_) => self.t(
                "Vi：このコマンドは未対応です",
                "Vi: this command is not supported",
            ),
            Notice::ScanLimit => self.t(
                "Vi：移動量が上限に達したため途中で止めました",
                "Vi: the motion stopped at its scan limit",
            ),
            Notice::TooLarge => self.t(
                "Vi：対象が大きすぎるため実行しませんでした（最大 16 MiB）",
                "Vi: too large to run (at most 16 MiB); nothing was changed",
            ),
            Notice::RegisterEmpty => self.t(
                "Vi：貼り付ける内容がありません（Vi のレジスタは空です）",
                "Vi: nothing to put (the Vi register is empty)",
            ),
            Notice::PutPastEnd => self.t(
                "Vi：文書の末尾を越える矩形は貼り付けられません",
                "Vi: a block cannot be put past the end of the document",
            ),
            Notice::NoWord => self.t(
                "Vi：カーソル位置に単語がありません",
                "Vi: no word under the cursor",
            ),
        };
        self.notice = Some(text.into());
        cx.notify();
    }

    fn vi_execute(&mut self, command: ViCommand, window: &mut Window, cx: &mut Context<Self>) {
        // Phase 10-4: what is typed next is held, so only the mode changes.
        if matches!(command, ViCommand::Insert(_)) && self.editor.read(cx).held_input.is_some() {
            self.vi.mode = ViMode::Insert;
            self.vi_sync_editor(cx);
            cx.notify();
            return;
        }
        // In VISUAL BLOCK the rectangle (and its carets) is Vi's own selection.
        let multi = self.vi.mode != ViMode::VisualBlock && {
            let editor = self.editor.read(cx);
            editor.has_multiple_cursors() || editor.has_rectangle()
        };
        if multi {
            match command {
                ViCommand::Insert(InsertAt::Before) => {
                    if let Some(Some(reason)) = self.edit_refusal(window, cx) {
                        self.notice = Some(reason.into());
                    } else {
                        self.vi.mode = ViMode::Insert;
                    }
                    cx.notify();
                    return;
                }
                ViCommand::Undo { .. } | ViCommand::Redo { .. } | ViCommand::Escape => {}
                _ => {
                    self.notice = Some(
                        self.t(
                            "Vi：複数カーソル・矩形選択中はこのコマンドを使えません（Esc で単一カーソルに戻せます）",
                            "Vi: not available with several cursors or a rectangle (Esc returns to one cursor)",
                        )
                        .into(),
                    );
                    cx.notify();
                    return;
                }
            }
        }
        if command.modifies() {
            match self.edit_refusal(window, cx) {
                Some(Some(reason)) => {
                    self.notice = Some(reason.into());
                    cx.notify();
                    return;
                }
                Some(None) => return,
                None => {}
            }
            let undo = matches!(command, ViCommand::Undo { .. } | ViCommand::Redo { .. });
            if !undo && self.editor.read(cx).bulk_running() {
                self.notice = Some(
                    self.t(
                        "大きな編集の実行中は実行できません（Esc で取り消せます）",
                        "Not available while a large edit is running (Esc cancels it)",
                    )
                    .into(),
                );
                cx.notify();
                return;
            }
        }
        // The state the command starts from: a click or another command since the last Vi
        // command leaves VISUAL and moves the Vi cursor to the caret.
        let (snapshot, revision, selections, tab_width, page_rows, line_ending) = {
            let editor = self.editor.read(cx);
            let Ok(state) = editor.app.view_state(editor.view) else {
                return;
            };
            let Ok(snapshot) = editor.app.snapshot(editor.view) else {
                return;
            };
            (
                snapshot,
                state.revision,
                state.selections,
                editor.style.tab_width.max(1),
                editor.vi_page_rows(),
                editor.vi_line_ending(),
            )
        };
        if self.vi.shown.as_ref() != Some(&selections) {
            if self.vi.mode.is_visual() {
                self.vi.mode = ViMode::Normal;
                self.editor.update(cx, |editor, cx| {
                    let _ = editor.vi_select(selections.clone(), None, cx);
                });
            }
            let head = selections.first().map_or(BytePos(0), |s| s.head);
            self.vi.cursor = head;
            self.vi.anchor = head;
            self.vi.want_column = None;
        }
        let mut cursor = self.vi.cursor.min(BytePos(snapshot.byte_len()));
        if snapshot.validate_position(cursor).is_err() {
            cursor = BytePos(0);
        }
        if self.vi.mode == ViMode::Normal {
            cursor = momiji_core::vi::clamp_normal(&snapshot, cursor).unwrap_or(cursor);
        }
        let anchor = if self.vi.mode.is_visual() {
            self.vi.anchor
        } else {
            cursor
        };
        if self.vi.mode == ViMode::VisualBlock
            && let ViCommand::VisualOp(op) = &command
        {
            let rows = match (snapshot.byte_to_line(anchor), snapshot.byte_to_line(cursor)) {
                (Ok(a), Ok(b)) => a.0.abs_diff(b.0) + 1,
                _ => 0,
            };
            // IA-03: an insert or change on more rows than the cursor limit is refused before
            // the plan copies or scans the block.
            if matches!(op, VisualOp::Change | VisualOp::BlockInsert(_)) && rows > MAX_SELECTIONS {
                self.vi_block_limit_notice(cx);
                cx.notify();
                return;
            }
            // IA-05: a large block yank (and delete or change, which copy the block too) is
            // planned in the background.
            if matches!(op, VisualOp::Yank | VisualOp::Delete | VisualOp::Change)
                && rows >= BLOCK_YANK_BACKGROUND_ROWS
            {
                // R2 (R1-IA-02): one background block plan at a time, also when the previous
                // one was cancelled and is still ending.
                if self.vi.block_plans > 0 {
                    self.notice = Some(
                        self.t(
                            "Vi：前の矩形の処理がまだ終わっていません。少し待ってからやり直してください（何も変更していません）",
                            "Vi: the previous block command is still ending; try again in a moment (nothing was changed)",
                        )
                        .into(),
                    );
                    cx.notify();
                    return;
                }
                let op = op.clone();
                let view = self.editor.read(cx).view;
                let document = self
                    .editor
                    .read(cx)
                    .app
                    .view_state(view)
                    .ok()
                    .map(|s| s.document);
                if let Some(document) = document {
                    self.vi_block_yank_background(
                        BlockYankInput {
                            snapshot,
                            cursor,
                            anchor,
                            tab_width,
                            page_rows,
                            want_column: self.vi.want_column,
                            line_ending: line_ending.to_owned(),
                            op,
                        },
                        (view, document, revision),
                        window,
                        cx,
                    );
                }
                return;
            }
        }
        let plan = {
            let ctx = vi_plan::Context {
                snapshot: &snapshot,
                cursor,
                anchor,
                mode: self.vi.mode,
                tab_width,
                page_rows,
                want_column: self.vi.want_column,
                last_find: self.vi.last_find.as_ref(),
                register: self.vi.register.as_ref(),
                line_ending,
            };
            vi_plan::plan(&ctx, &command)
        };
        let plan = match plan {
            Ok(plan) => plan,
            Err(error) => {
                self.report(error.into(), cx);
                return;
            }
        };
        let carets = planned_block_carets(&snapshot, &plan, tab_width);
        self.vi_apply_plan(plan, carets, revision, tab_width, false, window, cx);
    }

    /// Carries out a plan computed against `revision` (on the GUI thread, or for a large block
    /// yank in the background).
    #[allow(clippy::too_many_arguments)]
    fn vi_apply_plan(
        &mut self,
        mut plan: vi_plan::Plan,
        carets: Option<Result<Vec<Selection>, momiji_core::EditError>>,
        revision: Revision,
        tab_width: usize,
        background: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // IA-03: carets for each row of a VISUAL BLOCK insert or change are bounded by the
        // editor's cursor limit. Checked before any edit, register or mode change, and before
        // any caret is collected: a refused command changes nothing.
        if let Effect::BlockInsert { rows, .. } = &plan.effect
            && rows.end.0.saturating_sub(rows.start.0) > MAX_SELECTIONS
        {
            self.vi_block_limit_notice(cx);
            cx.notify();
            return;
        }
        // R2 (R1-IA-01): a block insert, append or change enters INSERT with one caret per
        // row, planned before anything is committed. If they cannot all be planned, nothing
        // happens: no edit, no history step, no register, mode, cursor or selection change.
        let carets = match &plan.effect {
            Effect::BlockInsert { rows, .. } => {
                let carets = carets.and_then(Result::ok);
                #[cfg(feature = "gui-test")]
                let carets = carets.filter(|_| {
                    !FAIL_NEXT_BLOCK_PLACEMENT.swap(false, std::sync::atomic::Ordering::SeqCst)
                });
                // Every row has its caret, or the command is refused (never run on the rows
                // that have one).
                match carets.filter(|c| c.len() == rows.end.0.saturating_sub(rows.start.0)) {
                    Some(carets) => Some(carets),
                    None => {
                        self.vi_placement_notice(cx);
                        return;
                    }
                }
            }
            _ => None,
        };
        // IA-05: the edits of a large block delete or change are applied by the editor's
        // background bulk edit; the rest of the plan (register, mode, cursor, carets) follows
        // its commit (`vi_block_edit_done`), and nothing of it happens when it is not committed.
        if background && !plan.edits.is_empty() {
            let edits = std::mem::take(&mut plan.edits);
            // R2: the carets are committed with the edits (same transaction).
            let started = self.editor.update(cx, |editor, cx| {
                editor.start_bulk_ranges(revision, edits, carets, cx)
            });
            match started {
                Ok(()) => {
                    self.vi.yank_generation = self.vi.yank_generation.wrapping_add(1);
                    let (view, document) = {
                        let editor = self.editor.read(cx);
                        let view = editor.view;
                        (view, editor.app.view_state(view).ok().map(|s| s.document))
                    };
                    if let Some(document) = document {
                        self.vi.yank = Some(PendingYank {
                            generation: self.vi.yank_generation,
                            view,
                            document,
                            revision,
                        });
                        self.vi.block_edit = Some(PendingBlockEdit { plan, tab_width });
                    }
                }
                Err(error) => self.report(error, cx),
            }
            cx.notify();
            return;
        }
        self.vi_finish_plan(plan, revision, tab_width, None, carets, window, cx);
    }

    /// R2 (R1-IA-01): the document's selections were set by the committed transaction (a block
    /// change's carets): shown as they are, without a rectangle, and remembered.
    fn vi_adopt_selections(&mut self, cx: &mut Context<Self>) {
        let shown = self.editor.update(cx, |editor, cx| editor.vi_adopt(cx));
        self.vi.shown = Some(shown);
    }

    fn vi_placement_notice(&mut self, cx: &mut Context<Self>) {
        self.notice = Some(
            self.t(
                "Vi：矩形にカーソルを置けなかったため、何も変更していません",
                "Vi: the block's cursors could not be placed; nothing was changed",
            )
            .into(),
        );
        cx.notify();
    }

    /// The edits of a large block delete or change ended in the background (`applied`: they
    /// were committed).
    pub(super) fn vi_block_edit_done(
        &mut self,
        applied: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.vi.block_edit.take() else {
            return;
        };
        let target = self.vi.yank.take();
        if !applied {
            cx.notify();
            return;
        }
        let current = {
            let editor = self.editor.read(cx);
            editor
                .app
                .view_state(editor.view)
                .ok()
                .map(|s| (editor.view, s.document))
        };
        if target.is_none_or(|t| Some((t.view, t.document)) != current) {
            return;
        }
        self.panels.replace_coord.invalidate();
        self.panels.completion = None;
        if self.panels.show_find {
            self.schedule_search_highlights(window, cx);
        }
        let Some(revision) = self.vi_revision(cx) else {
            return;
        };
        let edited = Some(revision);
        self.vi_finish_plan(
            pending.plan,
            revision,
            pending.tab_width,
            Some(edited),
            None,
            window,
            cx,
        );
    }

    /// The part of a plan after its edits: `applied` is `Some(revision after the edits)` when
    /// they were already applied (by the background bulk edit, with a block change's carets).
    /// `carets`: a block insert's or change's carets, planned and checked (`vi_apply_plan`).
    #[allow(clippy::too_many_arguments)]
    fn vi_finish_plan(
        &mut self,
        plan: vi_plan::Plan,
        revision: Revision,
        tab_width: usize,
        applied: Option<Option<Revision>>,
        carets: Option<Vec<Selection>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let block_insert = matches!(plan.effect, Effect::BlockInsert { .. });
        // The edits are committed with the carets: here (sync), or already by the background
        // bulk edit (`applied`; its plan no longer holds them).
        let with_edits = applied.is_some() || !plan.edits.is_empty();
        if applied.is_none() && !plan.edits.is_empty() {
            // R2 (R1-IA-01): a block change's edits and its carets are one transaction.
            let result = self.editor.update(cx, |editor, _| {
                let view = editor.view;
                editor.app.replace_ranges_with_selections_at(
                    view,
                    revision,
                    &plan.edits,
                    carets.clone(),
                )
            });
            if let Err(error) = result {
                // Nothing changed (stale revision, read-only, undo capacity): the mode and
                // the register stay as they were.
                self.report(error, cx);
                return;
            }
            // As after any editor command: a prepared Replace All result and the completion
            // popup belong to the old text; search highlights follow the new one. (Autosave and
            // recovery follow the document revision on their own timer.)
            self.panels.replace_coord.invalidate();
            self.panels.completion = None;
            if self.panels.show_find {
                self.schedule_search_highlights(window, cx);
            }
        }
        if block_insert {
            // The carets: already the document's selections when the edits were committed
            // with them; for `I` / `A` (no edits) they are set here, before any Vi state
            // changes, and a refusal leaves everything as it was.
            let placed = if with_edits {
                self.vi_adopt_selections(cx);
                true
            } else {
                carets.is_some_and(|carets| self.vi_show(carets, None, cx))
            };
            if !placed {
                self.vi_placement_notice(cx);
                return;
            }
        }
        if let Some(register) = plan.register.clone() {
            self.vi.register = Some(register);
        }
        self.vi.want_column = plan.want_column;
        self.vi.last_find = plan.last_find.clone();
        self.vi.mode = plan.mode;
        if self.vi_effect(&plan.effect, window, cx) {
            cx.notify();
            return;
        }
        // The cursor (and VISUAL selection) on the document as it is now.
        let shown = {
            let editor = self.editor.read(cx);
            editor.app.snapshot(editor.view).ok().and_then(|after| {
                let cursor = resolve_cursor(&after, plan.cursor, plan.mode).ok()?;
                let anchor = plan.anchor.min(BytePos(after.byte_len()));
                let shown = match plan.mode {
                    ViMode::Visual | ViMode::VisualLine => {
                        let (a, h) = visual_selection(&after, plan.mode, anchor, cursor).ok()?;
                        (vec![Selection { anchor: a, head: h }], None)
                    }
                    ViMode::VisualBlock => (
                        vec![Selection::caret(cursor)],
                        block_rectangle(&after, anchor, cursor, tab_width).ok(),
                    ),
                    _ => (vec![Selection::caret(cursor)], None),
                };
                Some((cursor, anchor, shown))
            })
        };
        if let Some((cursor, anchor, (selections, rectangle))) = shown {
            self.vi.cursor = cursor;
            self.vi.anchor = anchor;
            self.vi_show(selections, rectangle, cx);
        }
        cx.notify();
    }

    /// Runs the part of a plan that reuses an editor feature. True when it also placed the
    /// cursor itself.
    fn vi_effect(&mut self, effect: &Effect, window: &mut Window, cx: &mut Context<Self>) -> bool {
        match effect {
            Effect::None => false,
            Effect::Notice(notice) => {
                self.vi_notice(notice, cx);
                false
            }
            Effect::Undo(count) | Effect::Redo(count) => {
                let forward = matches!(effect, Effect::Redo(_));
                self.vi_replay_start(forward, *count, window, cx);
                true
            }
            Effect::Indent { lines, unindent } => {
                let range = {
                    let editor = self.editor.read(cx);
                    editor.app.snapshot(editor.view).ok().and_then(|s| {
                        let start = s.line_range(lines.start, false).ok()?.start;
                        let last = LineIndex(lines.end.0.saturating_sub(1).max(lines.start.0));
                        let end = s.line_range(last, false).ok()?.end;
                        Some(start..end)
                    })
                };
                if let Some(range) = range {
                    self.vi_show(
                        vec![Selection {
                            anchor: range.start,
                            head: range.end,
                        }],
                        None,
                        cx,
                    );
                    if *unindent {
                        self.run_edit_command(
                            CommandId::Unindent,
                            CommandArgs::TabWidth(self.tab_width),
                            window,
                            cx,
                        );
                    } else {
                        let args = self.indent_args();
                        self.run_edit_command(CommandId::Indent, args, window, cx);
                    }
                }
                // A large indentation runs in the background (8-8-6); the caret is left to it.
                if !self.editor.read(cx).bulk_running() {
                    self.vi_place(CursorTarget::FirstNonBlank(lines.start), cx);
                }
                true
            }
            Effect::OpenLine { below } => {
                let target = {
                    let editor = self.editor.read(cx);
                    editor.app.snapshot(editor.view).ok().and_then(|s| {
                        let line = s.byte_to_line(self.vi.cursor).ok()?;
                        if *below {
                            Some((s.line_range(line, false).ok()?.end, false))
                        } else if line.0 == 0 {
                            Some((BytePos(0), true))
                        } else {
                            Some((s.line_range(LineIndex(line.0 - 1), false).ok()?.end, false))
                        }
                    })
                };
                if let Some((at, first_line)) = target {
                    self.vi_show(vec![Selection::caret(at)], None, cx);
                    self.route(EditorAction::Newline, window, cx);
                    if first_line {
                        // Above the first line: the new empty line is line 0.
                        self.vi_show(vec![Selection::caret(BytePos(0))], None, cx);
                    }
                }
                true
            }
            Effect::Search { backward } => {
                self.vi.search_backward = *backward;
                if self.panels.show_find {
                    self.panels
                        .find_input
                        .read(cx)
                        .focus_handle(cx)
                        .focus(window);
                } else {
                    self.toggle_find(window, cx);
                }
                true
            }
            Effect::SearchNext { reverse } => {
                let forward = self.vi.search_backward == *reverse;
                if forward {
                    self.vi_select_under_cursor(cx);
                }
                self.do_find(forward, window, cx);
                self.vi_collapse_to_caret(cx);
                true
            }
            Effect::SearchWord { word, backward } => {
                self.vi.search_backward = *backward;
                self.panels
                    .find_input
                    .update(cx, |input, cx| input.set_text(word, cx));
                if !*backward {
                    self.vi_select_under_cursor(cx);
                }
                self.do_find(!*backward, window, cx);
                self.vi_collapse_to_caret(cx);
                true
            }
            // R2 (R1-IA-01): the carets were planned, checked and placed before any Vi state
            // changed (`vi_apply_plan`, `vi_finish_plan`).
            Effect::BlockInsert { .. } => true,
        }
    }

    /// The editor's find starts a forward search at the end of its selection, which in NORMAL
    /// is an empty caret on the Vi cursor, so `n` and `*` would find the match under the
    /// cursor again. Selecting the character under the cursor first makes them start after it;
    /// when nothing is found, the cursor returns to the start of that selection (G-3).
    fn vi_select_under_cursor(&mut self, cx: &mut Context<Self>) {
        let cursor = self.vi.cursor;
        let range = {
            let editor = self.editor.read(cx);
            editor.app.snapshot(editor.view).ok().and_then(|snapshot| {
                let at = cursor.min(BytePos(snapshot.byte_len()));
                momiji_core::vi::cluster_right(&snapshot, at, 1, true)
                    .ok()
                    .map(|end| (at, end))
            })
        };
        if let Some((anchor, head)) = range.filter(|(a, h)| h > a) {
            self.editor.update(cx, |editor, cx| {
                let _ = editor.vi_select(vec![Selection { anchor, head }], None, cx);
            });
        }
    }

    fn vi_block_yank_background(
        &mut self,
        input: BlockYankInput,
        (view, document, revision): (ViewId, DocumentId, Revision),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.vi.yank_generation = self.vi.yank_generation.wrapping_add(1);
        let generation = self.vi.yank_generation;
        self.vi.yank = Some(PendingYank {
            generation,
            view,
            document,
            revision,
        });
        self.notice = Some(
            self.t(
                "Vi：矩形を処理中です（Esc で中止）",
                "Vi: working on the block (Esc cancels)",
            )
            .into(),
        );
        cx.notify();
        let tab_width = input.tab_width;
        self.vi.block_plans += 1;
        #[cfg(feature = "gui-test")]
        {
            use std::sync::atomic::Ordering::SeqCst;
            let live = BLOCK_PLANS_LIVE.fetch_add(1, SeqCst) + 1;
            BLOCK_PLANS_PEAK.fetch_max(live, SeqCst);
        }
        let task = cx.background_executor().spawn(async move {
            #[cfg(feature = "gui-test")]
            let _live = LiveGuard;
            #[cfg(feature = "gui-test")]
            {
                let delay = BLOCK_YANK_TEST_DELAY_MS.load(std::sync::atomic::Ordering::SeqCst);
                if delay > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(delay));
                }
            }
            let ctx = vi_plan::Context {
                snapshot: &input.snapshot,
                cursor: input.cursor,
                anchor: input.anchor,
                mode: ViMode::VisualBlock,
                tab_width: input.tab_width,
                page_rows: input.page_rows,
                want_column: input.want_column,
                last_find: None,
                register: None,
                line_ending: &input.line_ending,
            };
            let plan = vi_plan::plan(&ctx, &ViCommand::VisualOp(input.op.clone()));
            // R2 (R1-IA-01): a change's carets are planned here too, before any commit.
            let carets = plan
                .as_ref()
                .ok()
                .and_then(|plan| planned_block_carets(&input.snapshot, plan, input.tab_width));
            (plan, carets)
        });
        cx.spawn_in(window, async move |weak, cx| {
            let (plan, carets) = task.await;
            let _ = weak.update_in(cx, |shell, window, cx| {
                shell.vi.block_plans = shell.vi.block_plans.saturating_sub(1);
                shell.vi_block_yank_done(generation, plan, carets, tab_width, window, cx);
            });
        })
        .detach();
    }

    /// The background copy ended: the result is used only for the yank still pending, on the
    /// same view, document and revision, and still in VISUAL BLOCK; otherwise it is dropped and
    /// the register stays as it was.
    fn vi_block_yank_done(
        &mut self,
        generation: u64,
        plan: Result<vi_plan::Plan, momiji_core::EditError>,
        carets: Option<Result<Vec<Selection>, momiji_core::EditError>>,
        tab_width: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.vi.yank.as_ref().filter(|p| p.generation == generation) else {
            return;
        };
        let revision = pending.revision;
        let current = {
            let editor = self.editor.read(cx);
            editor
                .app
                .view_state(editor.view)
                .ok()
                .map(|s| (editor.view, s.document, s.revision))
        };
        let same = current == Some((pending.view, pending.document, pending.revision))
            && self.vi.enabled
            && self.vi.mode == ViMode::VisualBlock;
        self.vi.yank = None;
        if !same {
            self.notice = Some(
                self.t(
                    "Vi：文書が変わったため矩形の操作を取りやめました",
                    "Vi: block command dropped because the document changed",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        self.notice = None;
        match plan {
            Ok(plan) => {
                #[cfg(feature = "gui-test")]
                let started = std::time::Instant::now();
                self.vi_apply_plan(plan, carets, revision, tab_width, true, window, cx);
                #[cfg(feature = "gui-test")]
                LAST_BLOCK_APPLY_US.store(
                    started.elapsed().as_micros() as u64,
                    std::sync::atomic::Ordering::SeqCst,
                );
            }
            Err(error) => {
                self.report(error.into(), cx);
                cx.notify();
            }
        }
    }

    fn vi_block_limit_notice(&mut self, cx: &mut Context<Self>) {
        self.notice = Some(
            if self.language == crate::settings::Language::Japanese {
                format!(
                    "Vi：矩形の行が多すぎます（カーソルは最大 {MAX_SELECTIONS} 個）。何も変更していません"
                )
            } else {
                format!(
                    "Vi: the block has too many rows (at most {MAX_SELECTIONS} cursors). Nothing was changed"
                )
            }
            .into(),
        );
        cx.notify();
    }

    // ------------------------------------------------ IA-02: counted undo and redo

    fn vi_replay_start(
        &mut self,
        forward: bool,
        count: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (view, state) = {
            let editor = self.editor.read(cx);
            (editor.view, editor.app.view_state(editor.view).ok())
        };
        let Some(state) = state else {
            return;
        };
        self.vi.replay_generation = self.vi.replay_generation.wrapping_add(1);
        self.vi.replay_notice = None;
        self.vi.replay = Some(ViReplay {
            forward,
            total: count.max(1),
            done: 0,
            view,
            document: state.document,
            revision: state.revision,
            selections: state.selections,
            waiting: false,
        });
        self.vi_replay_continue(self.vi.replay_generation, window, cx);
    }

    /// Runs steps of the current counted undo or redo for at most [`REPLAY_SLICE`], then
    /// schedules the rest. `generation` is the job this call was scheduled for.
    fn vi_replay_continue(&mut self, generation: u64, window: &mut Window, cx: &mut Context<Self>) {
        if generation != self.vi.replay_generation {
            return;
        }
        let started = std::time::Instant::now();
        loop {
            let Some(job) = self.vi.replay.as_ref() else {
                return;
            };
            if job.waiting {
                return;
            }
            if job.done >= job.total {
                self.vi_replay_finish(None, cx);
                return;
            }
            // The same view, document, revision and selections as the last step left.
            let (view, state, bulk) = {
                let editor = self.editor.read(cx);
                (
                    editor.view,
                    editor.app.view_state(editor.view).ok(),
                    editor.bulk_running(),
                )
            };
            let Some(state) = state else {
                self.vi_replay_finish(Some(ReplayStop::Interrupted), cx);
                return;
            };
            if view != job.view
                || state.document != job.document
                || state.revision != job.revision
                || state.selections != job.selections
                || !self.vi.enabled
            {
                self.vi_replay_finish(Some(ReplayStop::Interrupted), cx);
                return;
            }
            if bulk || self.any_ime_composing(cx) {
                self.vi_replay_finish(Some(ReplayStop::Refused), cx);
                return;
            }
            let forward = job.forward;
            let left = if forward {
                state.redo_depth
            } else {
                state.undo_depth
            };
            if left == 0 {
                self.vi_replay_finish(Some(ReplayStop::HistoryEnd), cx);
                return;
            }
            let action = if forward {
                EditorAction::Redo
            } else {
                EditorAction::Undo
            };
            self.route(action, window, cx);
            let (after, bulk) = {
                let editor = self.editor.read(cx);
                (
                    editor.app.view_state(editor.view).ok(),
                    editor.bulk_running(),
                )
            };
            if bulk {
                // A large step: the editor prepares it in the background and its commit
                // comes back through `vi_replay_bulk_done`.
                if let Some(job) = self.vi.replay.as_mut() {
                    job.waiting = true;
                }
                cx.notify();
                return;
            }
            let Some(after) = after.filter(|after| after.revision != state.revision) else {
                // History left but nothing changed: the editor refused the step.
                self.vi_replay_finish(Some(ReplayStop::Refused), cx);
                return;
            };
            if let Some(job) = self.vi.replay.as_mut() {
                job.done += 1;
                job.revision = after.revision;
                job.selections = after.selections;
            }
            #[cfg(feature = "gui-test")]
            if ONE_STEP_SLICES.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            if started.elapsed() >= REPLAY_SLICE {
                break;
            }
        }
        // The window handles input and paints before the next slice.
        cx.notify();
        cx.spawn_in(window, async move |weak, cx| {
            let _ = weak.update_in(cx, |shell, window, cx| {
                shell.vi_replay_continue(generation, window, cx);
            });
        })
        .detach();
    }

    /// A background undo or redo step ended (`applied`: committed and the text changed). Goes
    /// on with the count, or ends it.
    pub(super) fn vi_replay_bulk_done(
        &mut self,
        stop: Option<ReplayStop>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(job) = self.vi.replay.as_mut().filter(|job| job.waiting) else {
            // The count ended while this step ran: its notice follows the editor's.
            if let Some(text) = self.vi.replay_notice.take() {
                let editor = self
                    .notice
                    .take()
                    .map(|n| n.to_string())
                    .unwrap_or_default();
                self.notice = Some(
                    if editor.is_empty() {
                        text
                    } else {
                        format!("{editor}　{text}")
                    }
                    .into(),
                );
                cx.notify();
            }
            return;
        };
        self.vi.replay_notice = None;
        if let Some(stop) = stop {
            // The step was not committed: the count ends here (after the editor's notice).
            job.waiting = false;
            self.vi_replay_finish(Some(stop), cx);
            return;
        }
        let (view, state) = {
            let editor = self.editor.read(cx);
            (editor.view, editor.app.view_state(editor.view).ok())
        };
        match state {
            Some(state) if view == job.view && state.document == job.document => {
                job.waiting = false;
                job.done += 1;
                job.revision = state.revision;
                job.selections = state.selections;
                let generation = self.vi.replay_generation;
                self.vi_replay_continue(generation, window, cx);
            }
            _ => self.vi_replay_finish(Some(ReplayStop::Interrupted), cx),
        }
    }

    /// Stops a running counted undo or redo (another key, Esc, another tab).
    fn vi_replay_stop(&mut self, why: ReplayStop, cx: &mut Context<Self>) {
        if self.vi.replay.is_some() {
            self.vi_replay_finish(Some(why), cx);
        }
    }

    /// Ends the counted undo or redo: `None` when every step ran. When it ended early the
    /// notice says how many of the requested steps ran; nothing is reported as done that was
    /// not.
    fn vi_replay_finish(&mut self, stop: Option<ReplayStop>, cx: &mut Context<Self>) {
        let Some(job) = self.vi.replay.take() else {
            return;
        };
        self.vi.replay_generation = self.vi.replay_generation.wrapping_add(1);
        let japanese = self.language == crate::settings::Language::Japanese;
        let (what_ja, what_en) = if job.forward {
            ("やり直し", "redo")
        } else {
            ("取り消し", "undo")
        };
        let (done, total) = (job.done, job.total);
        let text = match stop {
            None => None,
            Some(ReplayStop::HistoryEnd) if total > 1 => Some(if japanese {
                format!("Vi：履歴の終わりまで{what_ja}ました（{done} / {total} 回）")
            } else {
                format!("Vi: {what_en} reached the end of the history ({done} of {total})")
            }),
            Some(ReplayStop::HistoryEnd) => None,
            Some(ReplayStop::Cancelled) => Some(if japanese {
                format!("Vi：{what_ja}を中止しました（{done} / {total} 回を実行）")
            } else {
                format!("Vi: {what_en} cancelled ({done} of {total} done)")
            }),
            Some(ReplayStop::Interrupted) => Some(if japanese {
                format!(
                    "Vi：文書・タブ・カーソルが変わったため{what_ja}を中断しました（{done} / {total} 回を実行）"
                )
            } else {
                format!(
                    "Vi: {what_en} stopped because the document, tab or cursor changed ({done} of {total} done)"
                )
            }),
            Some(ReplayStop::Refused) => Some(if japanese {
                format!("Vi：{what_ja}を続けられませんでした（{done} / {total} 回を実行）")
            } else {
                format!("Vi: {what_en} could not go on ({done} of {total} done)")
            }),
        };
        if let Some(text) = text {
            if job.waiting {
                self.vi.replay_notice = Some(text);
            } else {
                self.notice = Some(text.into());
            }
        }
        // Place the Vi cursor on what the history restored, in the view the job ran in.
        if self.editor.read(cx).view == job.view && !self.editor.read(cx).bulk_running() {
            self.vi_after_history(cx);
        }
        cx.notify();
    }

    /// NORMAL after an undo or redo. IA-01: several restored cursors or selections stay as
    /// the history restored them (the first is the primary; Esc returns to one cursor); one
    /// selection becomes a caret at its start, as before.
    fn vi_after_history(&mut self, cx: &mut Context<Self>) {
        let (selections, rectangle) = {
            let editor = self.editor.read(cx);
            (
                editor
                    .app
                    .view_state(editor.view)
                    .map(|s| s.selections)
                    .unwrap_or_default(),
                editor.has_rectangle(),
            )
        };
        if selections.len() > 1 || rectangle {
            let head = selections.first().map_or(BytePos(0), |s| s.head);
            self.vi.cursor = head;
            self.vi.anchor = head;
            self.vi.shown = Some(selections);
            return;
        }
        self.vi_collapse_to_caret(cx);
    }

    fn vi_revision(&self, cx: &gpui::App) -> Option<Revision> {
        let editor = self.editor.read(cx);
        editor.app.view_state(editor.view).ok().map(|s| s.revision)
    }

    /// IA-06: in VISUAL modes the status bar's line and column follow the Vi cursor (the
    /// editor's caret is the selection's far end). `None` everywhere else: the status bar
    /// shows the editor's caret as before.
    pub(super) fn vi_status_position(&self, cx: &gpui::App) -> Option<BytePos> {
        if !self.vi.mode.is_visual() {
            return None;
        }
        let editor = self.editor.read(cx);
        if self.vi_command_view(cx) != Some(editor.view) {
            return None;
        }
        let selections = editor.app.view_state(editor.view).ok()?.selections;
        (self.vi.shown.as_ref() == Some(&selections)).then_some(self.vi.cursor)
    }

    /// NORMAL after undo, redo or a search: one caret at the start of what is selected.
    fn vi_collapse_to_caret(&mut self, cx: &mut Context<Self>) {
        let start = {
            let editor = self.editor.read(cx);
            editor
                .app
                .view_state(editor.view)
                .ok()
                .and_then(|s| s.selections.first().map(|sel| sel.range().start))
        };
        if let Some(start) = start {
            self.vi_place(CursorTarget::Clamped(start), cx);
        }
    }

    fn vi_place(&mut self, target: CursorTarget, cx: &mut Context<Self>) {
        let mode = self.vi.mode;
        let cursor = {
            let editor = self.editor.read(cx);
            editor
                .app
                .snapshot(editor.view)
                .ok()
                .and_then(|s| resolve_cursor(&s, target, mode).ok())
        };
        if let Some(cursor) = cursor {
            self.vi.cursor = cursor;
            self.vi.anchor = cursor;
            self.vi_show(vec![Selection::caret(cursor)], None, cx);
        }
    }

    /// The Vi on/off switch (status bar, menu, key binding). Text, history, caret, selection,
    /// scroll, encoding and file stay as they are; only the setting and the transient Vi
    /// state change.
    pub(super) fn toggle_vi_mode(&mut self, cx: &mut Context<Self>) {
        if self.any_ime_composing(cx) {
            self.notice = Some(
                self.t(
                    "日本語入力の変換中は切り替えられません（確定または取り消してから切り替えてください）",
                    "Cannot switch while text is being composed (commit or cancel it first)",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        // R1: a running counted undo or redo, and a large block command in the background, end
        // here; nothing of them is applied afterwards.
        self.vi_replay_stop(ReplayStop::Interrupted, cx);
        if self.vi.block_edit.take().is_some() {
            self.editor
                .update(cx, |editor, cx| editor.cancel_bulk_edit(cx));
        }
        self.vi.enabled = !self.vi.enabled;
        self.vi.reset_transient();
        self.vi.view = None;
        self.vi_sync_editor(cx);
        self.notice = Some(
            if self.vi.enabled {
                self.t("Vi モード: オン", "Vi mode: on")
            } else {
                self.t("Vi モード: オフ", "Vi mode: off")
            }
            .into(),
        );
        self.save_user_settings_to_disk();
        cx.notify();
    }

    /// The status bar text: `通常` / `Standard`, or the Vi mode (with pending keys).
    pub(super) fn vi_status_label(&self, narrow: bool) -> String {
        if !self.vi.enabled {
            return if narrow {
                self.t("通常", "Std").to_owned()
            } else {
                self.t("通常", "Standard").to_owned()
            };
        }
        if !self.vi_tab_applies() {
            return "Vi:—".to_owned();
        }
        let mode = match self.vi.mode {
            ViMode::Normal => "NORMAL",
            ViMode::Insert => "INSERT",
            ViMode::Visual => "VISUAL",
            ViMode::VisualLine if narrow => "V-LINE",
            ViMode::VisualLine => "VISUAL LINE",
            ViMode::VisualBlock if narrow => "V-BLOCK",
            ViMode::VisualBlock => "VISUAL BLOCK",
        };
        let pending = self.vi.parser.pending_label();
        if pending.is_empty() {
            format!("Vi: {mode}")
        } else {
            format!("Vi: {mode} {pending}")
        }
    }
}
