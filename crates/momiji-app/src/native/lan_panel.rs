// SPDX-License-Identifier: Apache-2.0

//! Phase 8-10-2: the LAN sharing panel: one text and one list of files, shared by all Momiji
//! editors with the same code on one network.
//!
//! The text goes to the others by itself a moment after the last key; the last edit wins. While
//! a composition is open in the field nothing is sent and nothing is replaced. The list names
//! files only: the content of one is fetched when it is dropped somewhere or saved.
//!
//! The panel exists only after it was opened once; nothing listens or is announced before
//! "Start". All network and disk work is in `momiji-lan` and on its threads; this view reads a
//! snapshot a few times a second while sharing is on.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App as Gpui, ClickEvent, ClipboardItem, Context, Entity, EventEmitter,
    ExternalPaths, FocusHandle, Focusable, KeyDownEvent, MouseButton, MouseMoveEvent, Pixels,
    Point, Render, SharedString, Subscription, Task, Window, div, prelude::*, px, uniform_list,
};
use momiji_lan::{
    Brought, Config, Destination, Incoming, LanShare, PeerId, RejectReason, RemoteFile, ShareCode,
    StartError, Status, StopReason, TextVersion, TransferError, TransferState, TransferView, View,
};
use momiji_storage::received::{ReceivedFile, check_folder, is_unsafe_folder, take_left_behind};

use super::editor::{Editor, EditorAction, EditorStyle};
use super::text_input::{PanelInputEvent, PanelTextInput};
use super::{Copy, Cut, Language, Palette, Paste, Redo, SelectAll, TEXT_INPUT_CONTEXT, Undo, tr};
use crate::{App, Mode, ViewId};
use momiji_core::Revision;

const POLL: Duration = Duration::from_millis(120);
/// How long a stopped share is asked for its last files.
const ENDING_AT_MOST: Duration = Duration::from_secs(60);
const DRAG_DISTANCE: f32 = 5.;
/// The text goes out after this pause in typing, and at the latest after [`SEND_AT_LATEST`].
const SEND_AFTER: Duration = Duration::from_millis(250);
const SEND_AT_LATEST: Duration = Duration::from_millis(1000);

pub(super) enum LanPanelEvent {
    Close,
    /// Escape: back to the document.
    Leave,
}

pub(super) struct Sharing {
    pub(super) share: LanShare,
    code: ShareCode,
}

/// An edit of the field that the others do not have yet.
struct Unsent {
    revision: Revision,
    since: Instant,
    last: Instant,
    /// Reported as too large; not tried again before the next edit.
    too_large: bool,
}

/// The shared text as it was when sharing ended here.
struct Left {
    code: ShareCode,
    version: TextVersion,
    text: Arc<str>,
    /// What the field showed, if that was an older text.
    shown: Option<String>,
}

pub(super) struct LanPanel {
    pub(super) language: Language,
    pub(super) code_input: Entity<PanelTextInput>,
    pub(super) text: Entity<Editor>,
    /// The state of the field that equals the shared text number `text_serial`.
    text_revision: Option<Revision>,
    text_serial: u64,
    unsent: Option<Unsent>,
    /// The message about a text that is too large is shown.
    too_large: bool,
    /// The field was shared with somebody, or may hold their words. Only then does it stay with
    /// its code; a text nobody else had is the user's own.
    met: bool,
    left: Option<Left>,
    /// The common list, as last drawn.
    rows: Vec<Listed>,
    pub(super) sharing: Option<Sharing>,
    /// A stopped share, and when it was stopped; kept until its last file is dealt with, so that
    /// its end and a file left behind are shown.
    ending: Option<(LanShare, Instant)>,
    /// Temporary files that could not be removed, counted since this sharing started (also those
    /// of an earlier one that a slow disk ended only now).
    left_behind: usize,
    pub(super) view: Option<View>,
    pub(super) folder: Option<SaveFolder>,
    /// Counts the shares, so files examined for one share are never offered by the next.
    share_number: u64,
    /// Another panel needs the room: this one lies over it at the right edge.
    floating: bool,
    pub(super) message: Option<SharedString>,
    add_serial: u64,
    press: Option<(PeerId, RemoteFile, Point<Pixels>)>,
    dragging: Arc<AtomicBool>,
    poll: Option<Task<()>>,
    _code_events: [Subscription; 2],
}

impl EventEmitter<LanPanelEvent> for LanPanel {}

/// gui-test only: the harness meets its peers through a folder on the loopback interface.
#[cfg(feature = "gui-test")]
pub(super) static TEST_PEERS: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

fn config() -> Config {
    #[cfg(feature = "gui-test")]
    if let Some(folder) = TEST_PEERS.lock().ok().and_then(|p| p.clone()) {
        return momiji_lan::test_support::loopback(folder);
    }
    Config::local_network()
}

fn new_view(app: &mut App, text: &str) -> ViewId {
    let document = app.create_document(text).expect("a small new document");
    app.add_view(document, Mode::Text).expect("its view")
}

/// Where a position in `old` is in `new`: kept before and after the part that changed, else at
/// the start of that part.
fn moved(old: &str, new: &str) -> impl Fn(usize) -> usize + use<> {
    let same = |a: &u8, b: &u8| a == b;
    let (a, b) = (old.as_bytes(), new.as_bytes());
    let mut before = a.iter().zip(b).take_while(|(a, b)| same(a, b)).count();
    while !old.is_char_boundary(before) || !new.is_char_boundary(before) {
        before -= 1;
    }
    let (a, b) = (&a[before..], &b[before..]);
    let rest = a.iter().rev().zip(b.iter().rev());
    let mut after = rest.take_while(|(a, b)| same(a, b)).count();
    while !old.is_char_boundary(old.len() - after) || !new.is_char_boundary(new.len() - after) {
        after -= 1;
    }
    let (old_len, new_len) = (old.len(), new.len());
    move |at| match at {
        at if at <= before => at,
        at if at >= old_len - after => new_len - (old_len - at.min(old_len)),
        _ => before,
    }
}

/// The folder the user chose, and which folder that was: a link or another folder that takes
/// its place later is refused.
#[derive(Clone)]
pub(super) struct SaveFolder {
    pub(super) path: PathBuf,
    identity: (u64, u64),
    /// Set when a file could not be saved because this folder is gone or no safe place.
    gone: Arc<AtomicBool>,
}

impl SaveFolder {
    /// Disk work; not for the GUI thread. `None` if it is no folder on a local volume.
    pub(super) fn of(path: &Path) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        let path = momiji_storage::mount::plain_path(path.canonicalize().ok()?);
        if super::network_guard::is_known_network_path(&path) {
            return None;
        }
        let meta = momiji_storage::os_meta::metadata(&path)
            .ok()
            .filter(|m| m.is_dir())?;
        let identity = (meta.dev(), meta.ino());
        Some(Self {
            path,
            identity,
            gone: Arc::default(),
        })
    }
}

impl SaveFolder {
    /// The next file asks for a folder again if this one is gone or cannot be used safely.
    fn look_at<T>(&self, end: &std::io::Result<T>) {
        if end
            .as_ref()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound || is_unsafe_folder(e))
        {
            self.gone.store(true, Ordering::SeqCst);
        }
    }
}

/// Where a file really is, through folders that are links. The file itself is not followed.
fn real_place(path: &Path) -> Option<PathBuf> {
    let folder = momiji_storage::mount::plain_path(path.parent()?.canonicalize().ok()?);
    Some(folder.join(path.file_name()?))
}

/// A file saved into the folder the user chose.
struct Saved(ReceivedFile, SaveFolder);

impl Incoming for Saved {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.0.write(bytes)
    }
    fn publish(
        self: Box<Self>,
        name: &str,
        may_appear: &dyn Fn() -> bool,
    ) -> std::io::Result<PathBuf> {
        let end = self.0.publish_when(name, true, may_appear);
        self.1.look_at(&end);
        end
    }
}

/// A file dragged out: the other program chose the exact path.
#[cfg(target_os = "macos")]
struct Promised(ReceivedFile, String);

#[cfg(target_os = "macos")]
impl Incoming for Promised {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.0.write(bytes)
    }
    fn publish(
        self: Box<Self>,
        _: &str,
        may_appear: &dyn Fn() -> bool,
    ) -> std::io::Result<PathBuf> {
        self.0.publish_when(&self.1, false, may_appear)
    }
}

fn into_folder(folder: SaveFolder) -> Destination {
    Arc::new(move |size| {
        let file = ReceivedFile::create_in(&folder.path, Some(folder.identity), size);
        folder.look_at(&file);
        let file = file?;
        Ok(Box::new(Saved(file, folder.clone())) as Box<dyn Incoming>)
    })
}

/// A file dragged out: the other program takes the checked bytes and saves them itself.
#[cfg(windows)]
struct Handed(ReceivedFile, Arc<std::sync::Mutex<Option<std::fs::File>>>);

#[cfg(windows)]
impl Incoming for Handed {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.0.write(bytes)
    }
    fn publish(
        self: Box<Self>,
        name: &str,
        may_appear: &dyn Fn() -> bool,
    ) -> std::io::Result<PathBuf> {
        let file = self.0.into_unnamed(may_appear)?;
        *self.1.lock().unwrap_or_else(|e| e.into_inner()) = Some(file);
        Ok(name.into())
    }
}

#[cfg(target_os = "macos")]
fn to_exact_path(path: &Path) -> Option<Destination> {
    let folder = path.parent()?.to_path_buf();
    let name = path.file_name()?.to_str()?.to_owned();
    Some(Arc::new(move |size| {
        let file = ReceivedFile::create(&folder, size)?;
        Ok(Box::new(Promised(file, name.clone())) as Box<dyn Incoming>)
    }))
}

fn size_text(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1000.;
    let mut unit = 0;
    while value >= 999.95 && unit + 1 < UNITS.len() {
        value /= 1000.;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

fn error_text(error: TransferError, language: Language) -> &'static str {
    let (ja, en) = match error {
        TransferError::Cancelled => ("中止しました", "Cancelled"),
        TransferError::Stopped => ("共有の停止で中止", "Ended with sharing"),
        TransferError::Disconnected => ("接続が切れました", "Connection lost"),
        TransferError::Timeout => ("応答がありません", "No response"),
        TransferError::NotShared => ("もう共有されていません", "No longer shared"),
        TransferError::SourceChanged => ("元のファイルが変わりました", "The source file changed"),
        TransferError::SourceUnreadable => ("元のファイルを読めません", "The source is unreadable"),
        TransferError::Damaged => ("内容を確認できず破棄", "Discarded: content mismatch"),
        TransferError::NoSpace => ("空き容量が足りません", "Not enough space"),
        TransferError::NameExists => ("同じ名前があります", "The name exists"),
        TransferError::CannotWrite => ("保存できません", "Cannot write"),
        TransferError::FolderChanged => ("保存先が変わりました", "The folder changed"),
        TransferError::NetworkVolume => ("ネットワーク上です", "On a network volume"),
        TransferError::UnsafeFolder => (
            "ここには安全に保存できません。内蔵ディスクなどを選んでください",
            "Cannot save safely here. Choose a folder on the internal disk",
        ),
        TransferError::Busy => ("相手が混み合っています", "The other side is busy"),
    };
    tr(language, ja, en)
}

/// What the other program is told about a dragged file: only a file that is there is a success.
fn promise_end(state: TransferState, language: Language) -> Result<(), String> {
    let error = match state {
        TransferState::Done(Some(_)) => return Ok(()),
        TransferState::Failed(error) => error,
        TransferState::Done(None) | TransferState::Queued | TransferState::Running => {
            TransferError::CannotWrite
        }
    };
    Err(error_text(error, language).to_owned())
}

/// Has its own place in the panel: what comes next must not hide it.
fn left_text(count: usize, language: Language) -> String {
    match language {
        Language::Japanese => {
            format!(
                "一時ファイル（.momiji-lan-….part、隠しファイル）を {count} 件削除できず、保存先か一時フォルダーに残っています"
            )
        }
        Language::English => {
            format!(
                "{count} temporary file(s) (.momiji-lan-….part, hidden) could not be removed from the save folder or the temporary folder"
            )
        }
    }
}

fn reject_text(reason: RejectReason, language: Language) -> &'static str {
    let (ja, en) = match reason {
        RejectReason::Folder => ("フォルダーは共有できません", "Folders cannot be shared"),
        RejectReason::Link => ("リンクは共有できません", "Links cannot be shared"),
        RejectReason::Hidden => (
            "隠しファイルは共有できません",
            "Hidden files cannot be shared",
        ),
        RejectReason::OnlineOnly => (
            "本体がクラウドにあるファイルは共有できません",
            "The file is only in the cloud",
        ),
        RejectReason::Special => ("通常のファイルではありません", "Not a regular file"),
        RejectReason::TooLarge => ("64 GiB を超えています", "Larger than 64 GiB"),
        RejectReason::TooMany => ("共有できるのは 100 件までです", "At most 100 files"),
        RejectReason::Unreadable => ("読めないファイルです", "Unreadable file"),
    };
    tr(language, ja, en)
}

impl LanPanel {
    pub(super) fn new(language: Language, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let code_input = cx.new(|cx| PanelTextInput::new("A1B2", cx));
        let text = {
            let mut app = App::new();
            let view = new_view(&mut app, "");
            let _ = app.focus(view);
            cx.new(|cx| Editor::new(app, view, cx))
        };
        let events = cx.subscribe_in(&code_input, window, |s, _, event, window, cx| match event {
            PanelInputEvent::Changed => s.code_changed(cx),
            PanelInputEvent::Submit => {
                if s.sharing.is_none() {
                    s.start(cx);
                }
            }
            PanelInputEvent::Cancel => cx.emit(LanPanelEvent::Leave),
            PanelInputEvent::Tab { .. } => s.text.read(cx).focus.clone().focus(window),
        });
        // A composition left behind in the code field would hold up the document's commands.
        let code_focus = code_input.read(cx).focus_handle(cx);
        let code_blur = cx.on_blur(&code_focus, window, |s, window, cx| {
            if !window.is_window_active() {
                return; // Only another application is in front; the composition goes on later.
            }
            s.code_input
                .update(cx, |input, cx| input.finish_composition(cx));
        });
        Self {
            language,
            text,
            text_revision: None,
            text_serial: 0,
            unsent: None,
            too_large: false,
            met: false,
            left: None,
            rows: Vec::new(),
            code_input,
            sharing: None,
            ending: None,
            left_behind: 0,
            view: None,
            folder: None,
            share_number: 0,
            floating: false,
            message: None,
            add_serial: 0,
            press: None,
            dragging: Arc::default(),
            poll: None,
            _code_events: [events, code_blur],
        }
    }

    fn t(&self, ja: &'static str, en: &'static str) -> &'static str {
        tr(self.language, ja, en)
    }

    fn say(&mut self, ja: &'static str, en: &'static str, cx: &mut Context<Self>) {
        self.message = Some(self.t(ja, en).into());
        cx.notify();
    }

    /// Follows the language and the look of the document editor.
    pub(super) fn configure(
        &mut self,
        language: Language,
        style: &EditorStyle,
        floating: bool,
        cx: &mut Context<Self>,
    ) {
        self.language = language;
        self.floating = floating;
        let style = EditorStyle {
            wrap: true,
            show_ruler: false,
            show_line_numbers: false,
            show_eof: false,
            highlight_current_line: false,
            syntax_highlight: false,
            auto_indent: false,
            font_size: px(13.),
            ..style.clone()
        };
        self.text.update(cx, |ed, cx| ed.set_style(style, cx));
    }

    pub(super) fn is_sharing(&self) -> bool {
        self.sharing.is_some()
    }

    pub(super) fn connected(&self) -> usize {
        self.view.as_ref().map_or(0, |v| v.peers.len())
    }

    pub(super) fn composing(&self, cx: &Gpui) -> bool {
        self.code_input.read(cx).composing() || self.text.read(cx).composing()
    }

    pub(super) fn start(&mut self, cx: &mut Context<Self>) {
        if self.sharing.is_some() {
            return;
        }
        if self.code_input.read(cx).composing() {
            return self.say(
                "コードの入力を確定してください",
                "Finish typing the code",
                cx,
            );
        }
        let Ok(code) = ShareCode::parse(&self.code_input.read(cx).text()) else {
            return self.say(
                "コードは英数字 4 文字です",
                "The code is 4 letters or digits",
                cx,
            );
        };
        if self.text.read(cx).composing() {
            return self.say(
                "共有テキストの入力を確定してください",
                "Finish typing in the shared text",
                cx,
            );
        }
        let Some(text) = self.text_to_bring(&code, cx) else {
            return self.say(
                "編集した前の共有のテキストがあります。「消去」するか、前のコードで開始してください",
                "An edited text of the last sharing is here. Clear it or use the last code",
                cx,
            );
        };
        match LanShare::start_with(code.clone(), config(), text) {
            Ok(share) => {
                self.code_input
                    .update(cx, |input, cx| input.set_text(code.reveal(), cx));
                self.add_serial = 0;
                self.message = None;
                self.too_large = false;
                self.met &= self
                    .left
                    .as_ref()
                    .is_some_and(|left| left.code.reveal() == code.reveal());
                self.show_brought_text(&share, cx);
                self.view = Some(share.view());
                self.sharing = Some(Sharing { share, code });
                self.ending = None;
                self.left_behind = 0;
                self.share_number += 1;
                self.poll = Some(cx.spawn(async move |weak, cx| {
                    loop {
                        cx.background_executor().timer(POLL).await;
                        if !weak.update(cx, |s, cx| s.refresh(cx)).unwrap_or(false) {
                            break;
                        }
                    }
                }));
                cx.notify();
            }
            Err(StartError::StillEnding) => self.say(
                "前の共有がまだ終わっていません。少し待ってください",
                "The previous sharing is still ending. Wait a moment",
                cx,
            ),
            Err(StartError::System) => {
                self.say("共有を開始できませんでした", "Sharing could not start", cx)
            }
        }
    }

    /// Ends sharing at once. Never waits: what still runs ends on its own thread, and its
    /// results have no way back here.
    pub(super) fn stop(&mut self, cx: &mut Context<Self>) {
        if let Some(sharing) = self.sharing.take() {
            sharing.share.stop();
            let view = sharing.share.view();
            let shown = self.whole_text(cx);
            self.met |= view.text_serial > self.text_serial || *shown != *view.text;
            let older = self.unsent.is_none() && self.text_is_shown(cx) && *shown != *view.text;
            self.left = Some(Left {
                code: sharing.code,
                version: sharing.share.text_version(),
                text: view.text.clone(),
                shown: older.then_some(shown),
            });
            self.unsent = None;
            self.view = Some(view);
            // The polling goes on for what is still ending, and for that alone.
            self.ending = Some((sharing.share, Instant::now()));
        }
        self.press = None;
        cx.notify();
    }

    fn code_changed(&mut self, cx: &mut Context<Self>) {
        let Some(sharing) = &self.sharing else {
            return;
        };
        let same = ShareCode::parse(&self.code_input.read(cx).text())
            .is_ok_and(|code| code.reveal() == sharing.code.reveal());
        if !same {
            self.stop(cx);
            self.say(
                "コードを変えたので共有を停止しました",
                "Sharing stopped because the code changed",
                cx,
            );
        }
    }

    /// Takes over what changed. `false` ends the polling.
    fn refresh(&mut self, cx: &mut Context<Self>) -> bool {
        let more = self.take_over(cx);
        // Also of transfers that ended before.
        let left = take_left_behind();
        if left > 0 {
            self.left_behind += left;
            cx.notify();
        }
        more
    }

    fn take_over(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(sharing) = &self.sharing else {
            let Some((ending, since)) = &self.ending else {
                return false;
            };
            // A disk that does not answer is not waited for without an end.
            let over = ending.settled() || since.elapsed() > ENDING_AT_MOST;
            if over || self.view.as_ref().map(|v| v.revision) != Some(ending.revision()) {
                self.view = Some(ending.view());
                cx.notify();
            }
            if over {
                self.ending = None;
            }
            return true; // Once more after the end, for what was counted last.
        };
        let old = self.view.as_ref();
        if old.is_some_and(|v| v.revision == sharing.share.revision() && v.paused_for.is_none()) {
            self.sync_text(cx);
            return true;
        }
        let view = sharing.share.view();
        self.met |= !view.peers.is_empty();
        let mut ended = view.transfers.iter().filter(|t| {
            let was = |o: &&TransferView| o.id == t.id && o.state.finished();
            let known = old.is_some_and(|v| v.transfers.iter().any(|o| was(&o)));
            t.receiving && t.state.finished() && !known
        });
        if let Some(t) = ended.next_back() {
            self.message = Some(format!("{}: {}", self.end_text(&t.state), t.name).into());
        }
        // Ask for the folder again, but only if it is the one that failed.
        self.folder
            .take_if(|folder| folder.gone.load(Ordering::SeqCst));
        if view.add_report.serial > self.add_serial {
            self.add_serial = view.add_report.serial;
            if let Some(reason) = view.add_report.rejected.first() {
                let more = view.add_report.rejected.len();
                let text = reject_text(*reason, self.language);
                self.message = Some(if more > 1 {
                    format!("{text} ({more})").into()
                } else {
                    text.into()
                });
            }
        }
        let status = view.status;
        self.view = Some(view);
        if let Status::Stopped(reason) = status {
            self.stop(cx);
            if reason == StopReason::TooManyFailures {
                self.say(
                    "違うコードでの接続が多すぎるため停止しました。コードを変えてください",
                    "Stopped: too many attempts with a wrong code. Change the code",
                    cx,
                );
            } else {
                self.say("共有が止まりました", "Sharing ended", cx);
            }
            return self.ending.is_some();
        }
        self.sync_text(cx);
        cx.notify();
        true
    }

    /// The committed state of the field; an open composition is not part of it.
    fn revision(&self, cx: &Gpui) -> Option<Revision> {
        let editor = self.text.read(cx);
        let snapshot = editor.app.snapshot(editor.view).ok()?;
        Some(snapshot.revision())
    }

    fn text_length(&self, cx: &Gpui) -> usize {
        let editor = self.text.read(cx);
        editor.app.snapshot(editor.view).map_or(0, |s| s.byte_len())
    }

    fn whole_text(&self, cx: &Gpui) -> String {
        let editor = self.text.read(cx);
        let snapshot = editor.app.snapshot(editor.view).ok();
        snapshot
            .and_then(|s| {
                let end = momiji_core::BytePos(s.byte_len());
                s.text(momiji_core::BytePos(0)..end).ok()
            })
            .unwrap_or_default()
    }

    fn replace_text(&self, text: &str, cx: &mut Context<Self>) {
        let place = moved(&self.whole_text(cx), text);
        self.text.update(cx, |ed, cx| {
            let view = new_view(&mut ed.app, text);
            let _ = ed.show_newer_text(view, place, cx);
        });
    }

    /// Whether the field shows the shared text number `text_serial`, without an edit. Undoing an
    /// edit leads back to it.
    fn text_is_shown(&self, cx: &Gpui) -> bool {
        let content = |r: Revision| (r.document_id(), r.content_state());
        self.text_revision.is_some()
            && self.text_revision.map(content) == self.revision(cx).map(content)
    }

    /// What this machine brings to a share. `None` if the field holds an edited text of people
    /// with another code: neither theirs nor the edit may be lost or given away by itself.
    fn text_to_bring(&self, code: &ShareCode, cx: &Gpui) -> Option<Brought> {
        let text = self.whole_text(cx);
        // One that is too large stays here and is reported by `sync_text`.
        let fits = text.len() <= momiji_lan::limits::MAX_TEXT_BYTES;
        let unchanged = |left: &Left| *left.text == *text || left.shown.as_ref() == Some(&text);
        match &self.left {
            Some(left) if left.code.reveal() == code.reveal() => {
                Some(if unchanged(left) || !fits {
                    Brought::Same(left.text.to_string(), left.version)
                } else {
                    Brought::Edited(text, left.version)
                })
            }
            Some(left) if self.met => {
                (unchanged(left) || text.is_empty()).then(|| Brought::New(String::new()))
            }
            _ => Some(Brought::New(if fits { text } else { String::new() })),
        }
    }

    /// The field shows the text of the new share, unless it holds one that is too large.
    fn show_brought_text(&mut self, share: &LanShare, cx: &mut Context<Self>) {
        self.left = None;
        self.unsent = None;
        self.text_serial = 0;
        self.text_revision = None;
        if self.text_length(cx) <= momiji_lan::limits::MAX_TEXT_BYTES {
            let view = share.view();
            if *view.text != *self.whole_text(cx) {
                self.replace_text(&view.text, cx);
            }
            self.text_serial = view.text_serial;
            self.text_revision = self.revision(cx);
        }
    }

    /// Sends the field when it was edited, else shows what the others wrote. A few times a
    /// second, from the polling; a key costs nothing here.
    fn sync_text(&mut self, cx: &mut Context<Self>) {
        // Nothing is sent or replaced in the middle of a composition.
        let (Some(sharing), false) = (&self.sharing, self.text.read(cx).composing()) else {
            return;
        };
        let Some(revision) = self.revision(cx) else {
            return;
        };
        if self.text_is_shown(cx) {
            self.unsent = None;
            if std::mem::take(&mut self.too_large) {
                self.message = None;
                cx.notify();
            }
            let newer = self.view.as_ref().map(|v| (v.text_serial, v.text.clone()));
            if let Some((serial, text)) = newer.filter(|(serial, _)| *serial > self.text_serial) {
                self.met = true;
                self.replace_text(&text, cx);
                self.text_revision = self.revision(cx);
                self.text_serial = serial;
                cx.notify();
            }
            return;
        }
        let now = Instant::now();
        let unsent = self.unsent.get_or_insert(Unsent {
            revision,
            since: now,
            last: now,
            too_large: false,
        });
        if unsent.revision != revision {
            (unsent.revision, unsent.last, unsent.too_large) = (revision, now, false);
        }
        let due = now - unsent.last >= SEND_AFTER || now - unsent.since >= SEND_AT_LATEST;
        if unsent.too_large || !due {
            return;
        }
        let sent = if self.text_length(cx) > momiji_lan::limits::MAX_TEXT_BYTES {
            None
        } else {
            let text = self.whole_text(cx);
            match &self.view {
                // Back to what the others have, for example after an undo.
                Some(view) if *view.text == *text => Some(view.text_serial),
                _ => sharing.share.set_text(&text),
            }
        };
        if let Some(serial) = sent {
            if std::mem::take(&mut self.too_large) {
                self.message = None;
            }
            self.text_serial = serial;
            self.text_revision = Some(revision);
            self.unsent = None;
            cx.notify();
        } else {
            if let Some(unsent) = &mut self.unsent {
                unsent.too_large = true;
            }
            self.too_large = true;
            self.say(
                "テキストは 1 MiB までです。短くするか、ファイルで共有してください",
                "Text is limited to 1 MiB. Shorten it or share a file",
                cx,
            );
        }
    }

    /// Empties the text for everybody.
    pub(super) fn clear_text(&mut self, cx: &mut Context<Self>) {
        if self.text.read(cx).composing() {
            return self.say(
                "変換を確定してから消去してください",
                "Finish the composition first",
                cx,
            );
        }
        self.replace_text("", cx);
        if let Some(serial) = self.sharing.as_ref().and_then(|s| s.share.set_text("")) {
            self.text_serial = serial;
            self.text_revision = self.revision(cx);
            self.unsent = None;
        } else {
            // What is written from now on is the user's own. With the same code it is an edit.
            self.met = false;
            if let Some(left) = &mut self.left {
                left.shown = None;
            }
        }
        self.too_large = false;
        self.message = None;
        cx.notify();
    }

    /// Copies the text. Only this button and the copy command do; nothing is copied by itself.
    pub(super) fn copy_text(&mut self, cx: &mut Context<Self>) {
        let text = self.whole_text(cx);
        if !text.is_empty() {
            super::clipboard::write(cx, ClipboardItem::new_string(text));
            self.say("コピーしました", "Copied", cx);
        }
    }

    pub(super) fn add_files(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        if self.sharing.is_none() {
            return self.say("先に共有を開始してください", "Start sharing first", cx);
        }
        self.message = None;
        cx.notify();
        let number = self.share_number;
        // One more than allowed is enough to report that there were too many.
        let mut paths = paths.to_vec();
        paths.truncate(momiji_lan::limits::MAX_FILES + 1);
        let network = super::network_guard::is_known_network_path;
        let examine = cx.background_executor().spawn(async move {
            let (mut local, mut remote) = (Vec::new(), false);
            for path in paths {
                // The path itself first: nothing on a known network volume is touched.
                if network(&path) {
                    remote = true;
                    continue;
                }
                match real_place(&path) {
                    Some(real) if network(&real) => remote = true,
                    Some(real) => local.push(real),
                    None => local.push(path),
                }
            }
            (local, remote)
        });
        cx.spawn(async move |weak, cx| {
            let (local, remote) = examine.await;
            let _ = weak.update(cx, |s, cx| {
                // Chosen for that share only, never for one with another code.
                let Some(sharing) = s.sharing.as_ref().filter(|_| s.share_number == number) else {
                    return;
                };
                if !local.is_empty() {
                    sharing.share.add_files(local);
                }
                if remote {
                    s.say(
                        "ネットワーク上のファイルは共有できません",
                        "Files on a network volume cannot be shared",
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    fn choose_files(&mut self, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(self.t("追加", "Add").into()),
        });
        cx.spawn(async move |weak, cx| {
            if let Ok(Ok(Some(paths))) = chosen.await {
                let _ = weak.update(cx, |s, cx| s.add_files(&paths, cx));
            }
        })
        .detach();
    }

    /// Asks for the folder, then saves `then` there.
    fn choose_folder(&mut self, then: Option<(PeerId, u64)>, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(self.t("ここに保存", "Save Here").into()),
        });
        let number = self.share_number;
        cx.spawn(async move |weak, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let known = super::network_guard::is_known_network_path(&path);
            let (folder, unsafe_there) = if known {
                (None, false)
            } else {
                let look = async move {
                    let unsafe_there = check_folder(&path).is_err_and(|e| is_unsafe_folder(&e));
                    (SaveFolder::of(&path), unsafe_there)
                };
                cx.background_executor().spawn(look).await
            };
            let _ = weak.update(cx, |s, cx| {
                if unsafe_there {
                    s.message = Some(error_text(TransferError::UnsafeFolder, s.language).into());
                    return cx.notify();
                }
                let Some(folder) = folder else {
                    return s.say(
                        concat!(
                            crate::os_words::this_machine!(ja),
                            " のディスクのフォルダーを選んでください"
                        ),
                        concat!(
                            "Choose a folder on a disk of ",
                            crate::os_words::this_machine!(en)
                        ),
                        cx,
                    );
                };
                s.folder = Some(folder);
                if let Some((peer, file)) = then {
                    if s.share_number == number {
                        s.save(peer, file, cx);
                    } else {
                        s.not_saved(cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn save(&mut self, peer: PeerId, file: u64, cx: &mut Context<Self>) {
        let Some(folder) = self.folder.clone() else {
            return self.choose_folder(Some((peer, file)), cx);
        };
        if super::network_guard::is_known_network_path(&folder.path) {
            self.folder = None;
            return self.say(
                "ネットワーク上のフォルダーには保存できません",
                "Cannot save to a network volume",
                cx,
            );
        }
        let share = self.sharing.as_ref().map(|s| &s.share);
        let started = share.and_then(|s| s.receive(peer, file, into_folder(folder)));
        if started.is_none() {
            self.not_saved(cx);
        }
        self.refresh(cx);
    }

    fn not_saved(&mut self, cx: &mut Context<Self>) {
        self.say(
            "保存できません。共有が終わったか、すでに受信中です",
            "Not saved: no longer shared, or already on its way",
            cx,
        );
    }

    pub(super) fn cancel(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(sharing) = &self.sharing {
            sharing.share.cancel(id);
            cx.notify();
        }
    }

    pub(super) fn remove_file(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(sharing) = &self.sharing {
            sharing.share.remove_file(id);
            self.refresh(cx);
        }
    }

    /// What fetches a dragged file once it was dropped somewhere.
    #[cfg(windows)]
    pub(super) fn promise(
        &self,
        peer: PeerId,
        file: &RemoteFile,
    ) -> Option<super::file_promise::Promise> {
        let fetcher = self.sharing.as_ref()?.share.fetcher();
        let (language, id) = (self.language, file.id);
        let fetch = move || {
            let file = Arc::new(std::sync::Mutex::new(None));
            let slot = file.clone();
            let destination: Destination = Arc::new(move |size| {
                let received = ReceivedFile::create(&std::env::temp_dir(), size)?;
                Ok(Box::new(Handed(received, slot.clone())) as Box<dyn Incoming>)
            });
            promise_end(fetcher.fetch(peer, id, destination), language)?;
            let taken = file.lock().unwrap_or_else(|e| e.into_inner()).take();
            taken.ok_or_else(|| error_text(TransferError::CannotWrite, language).to_owned())
        };
        Some(super::file_promise::Promise {
            name: file.name.clone(),
            size: file.size,
            fetch: Arc::new(fetch),
        })
    }

    /// What writes a dragged file once it was dropped somewhere.
    #[cfg(target_os = "macos")]
    pub(super) fn promise_writer(
        &self,
        peer: PeerId,
        file: u64,
    ) -> Option<super::file_promise::Writer> {
        let fetcher = self.sharing.as_ref()?.share.fetcher();
        let language = self.language;
        Some(Arc::new(move |path: &Path| {
            let refused = |ja, en| Err(tr(language, ja, en).to_owned());
            if super::network_guard::is_known_network_path(path) {
                return refused(
                    "ネットワーク上のフォルダーには保存できません",
                    "Cannot save to a network volume",
                );
            }
            let Some(destination) = to_exact_path(path) else {
                return refused("保存できません", "Cannot write");
            };
            promise_end(fetcher.fetch(peer, file, destination), language)
        }))
    }

    fn pointer_moved(&mut self, event: &MouseMoveEvent, window: &Window, _cx: &Gpui) {
        if event.pressed_button != Some(MouseButton::Left) {
            self.press = None;
            return;
        }
        if self.dragging.load(Ordering::SeqCst) {
            return;
        }
        let Some((peer, file, at)) = &self.press else {
            return;
        };
        let moved = (f32::from(event.position.x - at.x)).hypot(f32::from(event.position.y - at.y));
        if moved < DRAG_DISTANCE {
            return;
        }
        let dragging = self.dragging.clone();
        let ended = move || dragging.store(false, Ordering::SeqCst);
        #[cfg(target_os = "macos")]
        let begun = self
            .promise_writer(*peer, file.id)
            .is_some_and(|writer| super::file_promise::begin(window, &file.name, writer, ended));
        #[cfg(windows)]
        let begun = self
            .promise(*peer, file)
            .is_some_and(|promise| super::file_promise::begin(window, promise, ended, _cx));
        if begun {
            self.dragging.store(true, Ordering::SeqCst);
            self.press = None;
        }
    }

    /// Cut, copy, paste, undo, redo and select all stay in the field that has the focus.
    fn edit(&mut self, action: EditorAction, window: &mut Window, cx: &mut Context<Self>) {
        if self.code_input.read(cx).focus_handle(cx).is_focused(window) {
            self.code_input.update(cx, |input, cx| match action {
                EditorAction::Undo => input.undo_action(cx),
                EditorAction::Redo => input.redo_action(cx),
                EditorAction::Cut => input.cut_action(cx),
                EditorAction::Copy => input.copy_action(cx),
                EditorAction::Paste => input.paste_action(cx),
                EditorAction::SelectAll => input.select_all_action(cx),
                _ => {}
            });
            return;
        }
        let text = self.text.read(cx);
        if text.focus.is_focused(window) && !text.composing() {
            self.text.update(cx, |ed, cx| ed.action(action, window, cx));
        }
    }

    fn status_text(&self) -> (String, bool) {
        let Some(view) = self.view.as_ref().filter(|_| self.sharing.is_some()) else {
            // Four characters are no strong password, and nobody is asked before a peer joins.
            let off = self.t(
                "停止中（コードを知る人は誰でも接続できます）",
                "Off (anyone who knows the code can join)",
            );
            return (off.into(), false);
        };
        if let Some(left) = view.paused_for {
            let seconds = left.as_secs() + 1;
            return (
                match self.language {
                    Language::Japanese => {
                        format!("違うコードの接続が続いたため一時停止（あと {seconds} 秒）")
                    }
                    Language::English => {
                        format!("Paused after wrong codes ({seconds} s left)")
                    }
                },
                false,
            );
        }
        match view.status {
            Status::NoNetwork => (
                self.t("使えるネットワークがありません", "No usable network")
                    .into(),
                false,
            ),
            // Two PCs that nobody may reach cannot find each other. Momiji never changes the
            // firewall itself.
            #[cfg(windows)]
            _ if view.peers.is_empty() => (
                self.t(
                    "相手を探しています（Windows の通信の許可が要ることもあります）",
                    "Searching (Windows may have to allow Momiji)",
                )
                .into(),
                false,
            ),
            #[cfg(not(windows))]
            _ if view.peers.is_empty() => (
                self.t(
                    "同じコードの相手を探しています",
                    "Looking for the same code",
                )
                .into(),
                false,
            ),
            _ => {
                let others = view.peers.len();
                let text = match (self.language, others) {
                    (Language::Japanese, _) => format!("接続中：ほかに {others} 台"),
                    (Language::English, 1) => "Connected: 1 other device".into(),
                    (Language::English, _) => format!("Connected: {others} other devices"),
                };
                (text, true)
            }
        }
    }
}

type Click = Box<dyn Fn(&ClickEvent, &mut Window, &mut Gpui)>;

fn button(
    id: impl Into<SharedString>,
    label: &'static str,
    width: f32,
    colors: Palette,
    enabled: bool,
    click: impl Fn(&ClickEvent, &mut Window, &mut Gpui) + 'static,
) -> AnyElement {
    let click: Click = Box::new(click);
    div()
        .id(id.into())
        // A fixed width: the button stays where it is whatever its label or state.
        .w(px(width))
        .flex_shrink_0()
        .h(px(22.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(4.))
        .border_1()
        .border_color(colors.border)
        .bg(colors.paper)
        .text_xs()
        .text_color(if enabled {
            colors.text
        } else {
            colors.tokens.disabled
        })
        .child(label)
        .when(enabled, |d| {
            d.cursor_pointer()
                .hover(|s| s.bg(colors.selected))
                .on_click(click)
        })
        .into_any_element()
}

fn heading(text: &'static str, colors: Palette) -> gpui::Div {
    div().text_xs().text_color(colors.secondary).child(text)
}

/// One line of the common list.
pub(super) struct Listed {
    pub(super) owner: PeerId,
    pub(super) own: bool,
    pub(super) file: RemoteFile,
}

const FILE_BUTTON: f32 = 56.;

impl LanPanel {
    fn end_text(&self, state: &TransferState) -> &'static str {
        match state {
            TransferState::Queued | TransferState::Running => "",
            // A bare name: the drop target saves the file and tells how that ended.
            TransferState::Done(Some(at))
                if at.parent().is_none_or(|p| p.as_os_str().is_empty()) =>
            {
                self.t("ドロップ先へ渡しました", "Handed to the drop target")
            }
            TransferState::Done(_) => self.t("保存しました", "Saved"),
            TransferState::Failed(error) => error_text(*error, self.language),
        }
    }

    /// Everything that is shared now, in the same order on every machine.
    pub(super) fn list(&self) -> Vec<Listed> {
        let Some(view) = self.view.as_ref().filter(|_| self.sharing.is_some()) else {
            return Vec::new();
        };
        let own = view.files.iter().map(|f| Listed {
            owner: view.me,
            own: true,
            file: RemoteFile {
                id: f.id,
                name: f.name.clone(),
                size: f.size,
                order: f.order,
            },
        });
        let others = view.peers.iter().flat_map(|p| {
            p.files.iter().map(|f| Listed {
                owner: p.id,
                own: false,
                file: f.clone(),
            })
        });
        let mut list: Vec<_> = own.chain(others).collect();
        list.sort_by_key(|f| (f.file.order, f.owner, f.file.id));
        list
    }

    /// The button is at the same place in every row and in every state, and a row has the same
    /// height with and without progress.
    fn render_file(
        &self,
        listed: &Listed,
        transfers: &[TransferView],
        colors: Palette,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let (owner, own, file) = (listed.owner, listed.own, listed.file.clone());
        let id = file.id;
        // Own files: those on their way to others. Others' files: the last one fetched here.
        let of_file =
            |t: &&TransferView| t.file == id && t.receiving != own && (own || t.peer == owner);
        let running: Vec<_> = transfers
            .iter()
            .filter(of_file)
            .filter(|t| !t.state.finished())
            .collect();
        let part = running.iter().min_by_key(|t| t.done).map(|t| match t.size {
            0 => 0.,
            size => t.done as f32 / size as f32,
        });
        let last = transfers.iter().rfind(of_file);
        let failed = part.is_none()
            && !own
            && last.is_some_and(|t| matches!(t.state, TransferState::Failed(_)));
        let mut detail = if own {
            self.t(
                crate::os_words::this_machine!(ja),
                crate::os_words::this_machine!(En),
            )
            .to_owned()
        } else {
            owner.label()
        };
        detail.push_str(&format!(" · {}", size_text(file.size)));
        if let Some(part) = part {
            let percent = (part * 100.) as u32;
            let word = match (
                own,
                running.iter().all(|t| t.state == TransferState::Queued),
            ) {
                (_, true) => self.t("順番待ち", "Waiting"),
                (true, _) => self.t("送信中", "Sending"),
                (false, _) => self.t("受信中", "Receiving"),
            };
            detail.push_str(&format!(" · {word} {percent}%"));
        } else if let (false, Some(last)) = (own, last) {
            detail.push_str(&format!(" · {}", self.end_text(&last.state)));
        }
        let name = format!("lan-file-{}-{id}", owner.label());
        let action = if own {
            button(
                name,
                self.t("解除", "Unshare"),
                FILE_BUTTON,
                colors,
                true,
                cx.listener(move |s, _, _, cx| s.remove_file(id, cx)),
            )
        } else if let Some(row) = running.first().map(|t| t.id) {
            button(
                name,
                self.t("中止", "Cancel"),
                FILE_BUTTON,
                colors,
                true,
                cx.listener(move |s, _, _, cx| s.cancel(row, cx)),
            )
        } else {
            button(
                name,
                self.t("保存", "Save"),
                FILE_BUTTON,
                colors,
                true,
                cx.listener(move |s, _, _, cx| s.save(owner, id, cx)),
            )
        };
        let label = file.name.clone();
        let row = div()
            .flex()
            .items_center()
            .gap_1()
            .h(px(36.))
            .when(!own, |d| {
                d.cursor_grab().on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |s, ev: &gpui::MouseDownEvent, _, _| {
                        s.press = Some((owner, file.clone(), ev.position));
                    }),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(div().text_xs().truncate().child(label))
                    .child(
                        div()
                            .text_size(px(10.))
                            .text_color(if failed {
                                colors.tokens.error
                            } else {
                                colors.secondary
                            })
                            .truncate()
                            .child(detail),
                    ),
            )
            .child(action);
        div().w_full().px_1().flex().flex_col().child(row).child(
            div().h(px(2.)).w_full().children(
                part.map(|part| div().h_full().w(gpui::relative(part)).bg(colors.accent)),
            ),
        )
    }
}

impl Render for LanPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = Palette::from_tokens(super::theme::active());
        let on = self.sharing.is_some();
        let width = (f32::from(window.viewport_size().width) * 0.5).clamp(230., 340.);
        let (status, connected) = self.status_text();
        let code_row = div()
            .flex()
            .items_center()
            .gap_1()
            .child(heading(self.t("コード", "Code"), colors).flex_shrink_0())
            .child(
                div()
                    .id("lan-code")
                    .w(px(64.))
                    .flex_shrink_0()
                    .child(self.code_input.clone()),
            )
            .child(button(
                "lan-random",
                self.t("自動", "Auto"),
                46.,
                colors,
                !on,
                cx.listener(|s, _, _, cx| {
                    if let Ok(code) = ShareCode::random() {
                        s.code_input
                            .update(cx, |input, cx| input.set_text(code.reveal(), cx));
                        s.message = None;
                        cx.notify();
                    }
                }),
            ))
            .child(button(
                "lan-start-stop",
                if on {
                    self.t("停止", "Stop")
                } else {
                    self.t("開始", "Start")
                },
                56.,
                colors,
                true,
                cx.listener(|s, _, _, cx| {
                    if s.is_sharing() {
                        s.message = None;
                        s.stop(cx);
                    } else {
                        s.start(cx);
                    }
                }),
            ));

        self.rows = self.list();
        let count = self.rows.len();
        let folder_name = match &self.folder {
            Some(folder) => folder
                .path
                .file_name()
                .unwrap_or(folder.path.as_os_str())
                .to_string_lossy()
                .into_owned(),
            None => self.t("保存するときに選びます", "Asked when saving").into(),
        };
        let text_state = match &self.unsent {
            _ if !on => "",
            Some(unsent) if unsent.too_large => self.t("1 MiB を超過", "Over 1 MiB"),
            Some(_) => self.t("反映中", "Updating"),
            None => "",
        };

        div()
            .id("lan-panel")
            // The fields below are text fields of the panel: no command of the document runs
            // while one of them has the focus.
            .key_context(TEXT_INPUT_CONTEXT)
            .w(px(width))
            .flex_shrink_0()
            .h_full()
            .when(self.floating, |d| d.absolute().top_0().right_0().occlude())
            .flex()
            .flex_col()
            .gap_1()
            .p_2()
            .bg(colors.chrome)
            .text_color(colors.text)
            .border_l_1()
            .border_color(colors.border)
            .overflow_y_scroll()
            .on_action(cx.listener(|s, _: &Undo, w, cx| s.edit(EditorAction::Undo, w, cx)))
            .on_action(cx.listener(|s, _: &Redo, w, cx| s.edit(EditorAction::Redo, w, cx)))
            .on_action(cx.listener(|s, _: &Cut, w, cx| s.edit(EditorAction::Cut, w, cx)))
            .on_action(cx.listener(|s, _: &Copy, w, cx| s.edit(EditorAction::Copy, w, cx)))
            .on_action(cx.listener(|s, _: &Paste, w, cx| s.edit(EditorAction::Paste, w, cx)))
            .on_action(
                cx.listener(|s, _: &SelectAll, w, cx| s.edit(EditorAction::SelectAll, w, cx)),
            )
            .on_key_down(cx.listener(|s, ev: &KeyDownEvent, _, cx| {
                if ev.keystroke.key == "escape" && !s.composing(cx) {
                    cx.stop_propagation();
                    cx.emit(LanPanelEvent::Leave);
                }
            }))
            .on_mouse_move(cx.listener(|s, ev: &MouseMoveEvent, w, cx| s.pointer_moved(ev, w, cx)))
            .on_mouse_up(MouseButton::Left, cx.listener(|s, _, _, _| s.press = None))
            .on_drop(cx.listener(|s, paths: &ExternalPaths, _, cx| {
                s.add_files(paths.paths(), cx);
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_sm().child(self.t("LAN 共有", "LAN Sharing")))
                    .child(button(
                        "lan-close",
                        "×",
                        24.,
                        colors,
                        true,
                        cx.listener(|_, _, _, cx| cx.emit(LanPanelEvent::Close)),
                    )),
            )
            .child(code_row)
            .child(
                div()
                    .id("lan-status")
                    .h(px(18.))
                    .flex_shrink_0()
                    .text_xs()
                    .truncate()
                    .text_color(if connected {
                        colors.tokens.success
                    } else {
                        colors.secondary
                    })
                    .child(status),
            )
            .when(self.left_behind > 0, |panel| {
                panel.child(
                    div()
                        .id("lan-left-behind")
                        .flex_shrink_0()
                        .text_xs()
                        .line_height(px(15.))
                        .child(left_text(self.left_behind, self.language)),
                )
            })
            // Always there, so that a message does not move what is below.
            .child(
                div()
                    .id("lan-message")
                    .h(px(32.))
                    .flex_shrink_0()
                    .overflow_hidden()
                    .text_xs()
                    // Two whole lines fit.
                    .line_height(px(15.))
                    .child(self.message.clone().unwrap_or_default()),
            )
            .child(
                div()
                    .flex()
                    .justify_between()
                    .child(heading(self.t("共有テキスト", "Shared text"), colors))
                    .child(heading(text_state, colors)),
            )
            .child(
                div()
                    .h(px(150.))
                    .flex_shrink_0()
                    .border_1()
                    .border_color(colors.border)
                    .rounded(px(4.))
                    .overflow_hidden()
                    .child(self.text.clone()),
            )
            .child(
                div()
                    .flex()
                    .gap_1()
                    .child(button(
                        "lan-copy-text",
                        self.t("コピー", "Copy"),
                        56.,
                        colors,
                        true,
                        cx.listener(|s, _, _, cx| s.copy_text(cx)),
                    ))
                    .child(button(
                        "lan-clear-text",
                        self.t("消去", "Clear"),
                        56.,
                        colors,
                        true,
                        cx.listener(|s, _, _, cx| s.clear_text(cx)),
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(heading(self.t("共有ファイル", "Shared files"), colors))
                    .child(button(
                        "lan-add-files",
                        self.t("追加…", "Add…"),
                        58.,
                        colors,
                        on,
                        cx.listener(|s, _, _, cx| s.choose_files(cx)),
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(colors.secondary)
                            .truncate()
                            .child(format!("{}: {folder_name}", self.t("保存先", "Save to"))),
                    )
                    .child(button(
                        "lan-folder",
                        self.t("変更…", "Change…"),
                        58.,
                        colors,
                        true,
                        cx.listener(|s, _, _, cx| s.choose_folder(None, cx)),
                    )),
            )
            // The list is the last thing in the panel, so its length moves nothing. Only the rows
            // on the screen are built.
            .child(
                div()
                    .id("lan-files")
                    .flex_1()
                    .flex_shrink_0()
                    .min_h(px(120.))
                    .flex()
                    .flex_col()
                    .border_1()
                    .border_dashed()
                    .border_color(colors.border)
                    .rounded(px(4.))
                    .map(|d| {
                        if count == 0 {
                            return d.justify_center().px_1().child(
                                div()
                                    .text_xs()
                                    .text_center()
                                    .text_color(colors.secondary)
                                    .child(self.t(
                                        concat!(
                                            crate::os_words::file_manager!(ja),
                                            " からドロップして共有。一覧から ",
                                            crate::os_words::file_manager!(ja),
                                            " へドラッグして取得"
                                        ),
                                        concat!(
                                            "Drop files here to share. Drag them to the ",
                                            crate::os_words::file_manager!(en),
                                            " to get them"
                                        ),
                                    )),
                            );
                        }
                        let rows = cx.processor(move |s, range: std::ops::Range<usize>, _, cx| {
                            let transfers = s.view.as_ref().map(|v| v.transfers.clone());
                            let transfers = transfers.unwrap_or_default();
                            let shown = s.rows.get(range).unwrap_or_default();
                            shown
                                .iter()
                                .map(|listed| s.render_file(listed, &transfers, colors, cx))
                                .collect::<Vec<_>>()
                        });
                        d.child(
                            uniform_list("lan-file-rows", count, rows)
                                .flex_1()
                                .min_h_0(),
                        )
                    }),
            )
    }
}

impl super::Shell {
    /// Opens or closes the panel. The focus stays in the document; closing does not stop
    /// sharing, which the status bar keeps showing.
    pub(super) fn toggle_lan_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.lan_open {
            return self.close_lan_panel(window, cx);
        }
        if self.lan.is_none() {
            let language = self.language;
            let panel = cx.new(|cx| LanPanel::new(language, window, cx));
            self.lan_events =
                Some(
                    cx.subscribe_in(&panel, window, |s, _, event, window, cx| match event {
                        LanPanelEvent::Close => s.close_lan_panel(window, cx),
                        LanPanelEvent::Leave => s.focus_editor(window, cx),
                    }),
                );
            self.lan = Some(panel);
        }
        self.lan_open = true;
        cx.notify();
    }

    fn close_lan_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.lan_open = false;
        if self.lan_has_focus(window, cx) {
            self.focus_editor(window, cx);
        }
        cx.notify();
    }

    /// The commands that insert into the document from anywhere stay out while the caret is in
    /// the panel; the user would expect the text there.
    pub(super) fn lan_refuses_document_command(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let refused = self.lan_has_focus(window, cx);
        if refused {
            self.notice = Some(
                self.t(
                    "LAN 共有の入力中は実行できません（文書をクリックしてから実行してください）",
                    "Not available in the LAN panel (click the document first)",
                )
                .into(),
            );
            cx.notify();
        }
        refused
    }

    fn lan_has_focus(&self, window: &Window, cx: &Gpui) -> bool {
        self.lan.as_ref().is_some_and(|panel| {
            let panel = panel.read(cx);
            let handles: [FocusHandle; 2] = [
                panel.code_input.read(cx).focus_handle(cx),
                panel.text.read(cx).focus.clone(),
            ];
            handles.iter().any(|h| h.is_focused(window))
        })
    }

    pub(super) fn lan_composing(&self, cx: &Gpui) -> bool {
        self.lan.as_ref().is_some_and(|p| p.read(cx).composing(cx))
    }

    /// For the quit paths; does not wait.
    pub(super) fn stop_lan_sharing(&mut self, cx: &mut Context<Self>) {
        if let Some(panel) = &self.lan {
            panel.update(cx, |panel, cx| panel.stop(cx));
        }
    }

    pub(super) fn render_lan_panel(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<LanPanel>> {
        let panel = self.lan.as_ref().filter(|_| self.lan_open)?;
        let (language, style) = (self.language, self.editor.read(cx).style.clone());
        let ai_open = self.ai.settings.enabled && self.ai.controller.panel_open;
        let floating = ai_open && window.viewport_size().width < px(900.);
        panel.update(cx, |panel, cx| {
            panel.configure(language, &style, floating, cx)
        });
        Some(panel.clone())
    }

    /// Shown while sharing is on, also when the panel is closed.
    pub(super) fn render_lan_status(
        &self,
        colors: Palette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let panel = self.lan.as_ref()?.read(cx);
        if !panel.is_sharing() {
            return None;
        }
        let label = match panel.connected() {
            0 => self.t("LAN 共有中", "LAN sharing").to_owned(),
            n => format!("{} ({n})", self.t("LAN 共有中", "LAN sharing")),
        };
        Some(
            div()
                .id("status-lan")
                .flex_shrink_0()
                .mr_2()
                .cursor_pointer()
                .text_color(colors.accent)
                .on_click(cx.listener(|s, _, w, cx| {
                    if !s.lan_open {
                        s.toggle_lan_panel(w, cx);
                    }
                }))
                .child(label)
                .into_any_element(),
        )
    }
}

/// After the window closed: gives connections and temporary files a moment to end cleanly.
/// Without sharing it returns at once.
pub(super) fn wait_for_sharing_to_end() {
    let end = std::time::Instant::now() + Duration::from_millis(1500);
    while momiji_lan::active_shares() > 0 && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_position_stays_where_it_was_around_a_change() {
        let place = |old: &str, new: &str, at: usize| moved(old, new)(at);
        assert_eq!(place("abc def", "abX def", 2), 2);
        assert_eq!(place("abc def", "abXYZ def", 4), 6);
        assert_eq!(place("abc def", "", 5), 0);
        assert_eq!(place("", "abc", 0), 0);
        assert_eq!(place("same", "same", 3), 3);
        // Repeated parts and characters that share bytes.
        assert_eq!(place("aaaa", "aa", 4), 2);
        assert_eq!(place("日本", "日木", 6), 6);
        for (old, new) in [
            ("あい", "あう"),
            ("👍🏽x", "👍x"),
            ("é", "è"),
            ("ab\r\n", "ab\n"),
        ] {
            for at in (0..=old.len()).filter(|at| old.is_char_boundary(*at)) {
                assert!(
                    new.is_char_boundary(place(old, new, at)),
                    "{old} {new} {at}"
                );
            }
        }
    }

    #[test]
    fn a_promise_is_kept_only_by_a_file_that_is_there() {
        let end = |state| promise_end(state, Language::English);
        assert_eq!(end(TransferState::Done(Some("/a".into()))), Ok(()));
        for state in [
            TransferState::Queued,
            TransferState::Running,
            TransferState::Done(None),
            TransferState::Failed(TransferError::Cancelled),
            TransferState::Failed(TransferError::Stopped),
            TransferState::Failed(TransferError::Disconnected),
            TransferState::Failed(TransferError::UnsafeFolder),
        ] {
            assert!(
                end(state.clone()).is_err_and(|e| !e.is_empty()),
                "{state:?}"
            );
        }
    }

    #[test]
    fn a_temporary_file_that_stays_is_said_in_both_languages() {
        let ja = left_text(2, Language::Japanese);
        let en = left_text(2, Language::English);
        assert!(ja.contains("2 件") && ja.contains(".part") && ja.contains("残って"));
        assert!(en.starts_with("2 temporary") && en.contains(".part"));
    }

    #[test]
    fn sizes_are_short() {
        for (bytes, text) in [
            (0, "0 B"),
            (999, "999 B"),
            (1000, "1.0 KB"),
            (999_949, "999.9 KB"),
            (999_950, "1.0 MB"),
            (5_000_000_000, "5.0 GB"),
            (u64::MAX, "18446744.1 TB"),
        ] {
            assert_eq!(size_text(bytes), text);
        }
    }
}
