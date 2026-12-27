// SPDX-License-Identifier: Apache-2.0

//! Phase 8-5-4-R1 real-GPUI formal acceptance harness (`--p8-5-verify`, `#[cfg(feature = "gui-test")]` only).
//!
//! Satisfies all formal acceptance criteria (`docs/phase-8/phase-8-5-acceptance.md` §3) and
//! independent audit remediation findings B-01 through B-07:
//! - B-01: Uses real production `Shell::open_path_in_new_tab`, `activate_tab`, `save_active` /
//!   `begin_save` (`SaveStatus::Saved` + disk byte match), NEVER bypassing product save with `std::fs::write`.
//! - B-02: Verifies real 3-stage Barrier-controlled SSE streaming preview updates (`streaming_text`)
//!   before completion, apply refusal while streaming, and completion only after `stop` + `[DONE]`.
//! - B-03: Verifies all 10 `P8_5_07` refusal sub-cases individually on real GPUI (`doc_edit`,
//!   `save_as`, `sse_trunc`, `finish_length`, `timeout`, `post_stop_delta`, `diff_limit`,
//!   `diff_error`, `ime_composing`, `read_only`).
//! - B-04: Measures 30 active-request GUI cancellations in microseconds (min/median/p95/max,
//!   nearest-rank p95 <= 100 ms) AND runs a real finite-timeout + delayed-response discard case.
//! - B-05: Verifies all 3 in-flight invalidation cases while the mock server holds a live request
//!   (in-flight `close_tab`, in-flight profile change, in-flight AI OFF).
//! - B-06: Verifies all 6 (2 languages x 3 themes: Sakura / Light[Classic] / Dark) combinations
//!   individually with palette token checks, and localized label checks (no screen capture).
//! - B-07: Verifies all 7 error modes (`sse_trunc`, `oversized`, `gzip`, `429`, `401`,
//!   `invalid_json`, `tool_calls`) against a saved document with non-empty Undo history, asserting
//!   8 invariants (text, dirty, Undo/Redo, save status, disk file, recovery dir, doc/range, HTTP hits).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use gpui::{Context, EntityInputHandler, Window};
use momiji_core::diff::{DiffCompleteness, DiffLimitReason, DiffLineKind};
use momiji_core::{BytePos, Selection};
use momiji_storage::sha256::sha256_bytes;
use momiji_storage::{Encoding, SyncService, encode};

use super::Shell;
use crate::ai_client::OpenAiCompatProvider;
use crate::ai_credentials::CredentialStore;
use crate::ai_credentials::test_store::InMemoryCredentialStore;
use crate::ai_features::{
    AiFeatureKind, AiInputScope, AiPanelPhase, AiProposalDiffView, AiProposalRecord, AiProposalTab,
};
use crate::ai_runtime::{AI_RUNTIME_MAX_BUDGET_BYTES, AiBudgetLease, AiBudgeted, AiProcessRuntime};
use crate::mount_runtime::{MOUNT_MAX_MANAGEMENT_BYTES, MountSubmitOutcome};
use crate::settings::{Language, Theme};
use crate::sync_runtime::{SYNC_MAX_MANAGEMENT_BYTES, SubmitOutcome};
use crate::{CommandArgs, CommandId, SaveStatus};

fn status(yes: bool) -> &'static str {
    if yes { "PASS" } else { "FAIL" }
}

/// Bounded-timeout latch so test failures can never hang the harness or leak stalled threads (§13).
#[derive(Clone)]
struct BoundedGate {
    inner: Arc<(Mutex<bool>, Condvar)>,
}

impl BoundedGate {
    fn new() -> Self {
        Self {
            inner: Arc::new((Mutex::new(false), Condvar::new())),
        }
    }

    fn signal(&self) {
        let (lock, cvar) = &*self.inner;
        let mut g = lock.lock().unwrap();
        *g = true;
        cvar.notify_all();
    }

    fn wait_timeout(&self, timeout: Duration) -> bool {
        let (lock, cvar) = &*self.inner;
        let mut g = lock.lock().unwrap();
        let deadline = Instant::now() + timeout;
        while !*g {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return false;
            }
            let (next, res) = cvar.wait_timeout(g, rem).unwrap();
            g = next;
            if res.timed_out() && !*g {
                return false;
            }
        }
        true
    }
}

async fn wait_until(
    cx: &mut gpui::AsyncWindowContext,
    timeout: Duration,
    mut pred: impl FnMut(&mut gpui::AsyncWindowContext) -> bool,
) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if pred(cx) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        cx.background_executor()
            .timer(Duration::from_millis(15))
            .await;
    }
}

fn active_text(shell: &Shell, cx: &mut Context<Shell>) -> Option<String> {
    let ed = shell.editor.read(cx);
    let snap = ed.app.snapshot(ed.view).ok()?;
    let mut out = String::with_capacity(snap.byte_len());
    for chunk in snap.chunks() {
        out.push_str(chunk);
    }
    Some(out)
}

fn select_all(shell: &mut Shell, cx: &mut Context<Shell>) -> bool {
    shell.editor.update(cx, |ed, _| {
        let Ok(snap) = ed.app.snapshot(ed.view) else {
            return false;
        };
        ed.app
            .dispatch(
                ed.view,
                CommandId::SetSelection,
                CommandArgs::Selections(vec![Selection {
                    anchor: BytePos(0),
                    head: BytePos(snap.byte_len()),
                }]),
            )
            .is_ok()
    })
}

fn select_range(shell: &mut Shell, start: usize, end: usize, cx: &mut Context<Shell>) -> bool {
    shell.editor.update(cx, |ed, _| {
        ed.app
            .dispatch(
                ed.view,
                CommandId::SetSelection,
                CommandArgs::Selections(vec![Selection {
                    anchor: BytePos(start),
                    head: BytePos(end),
                }]),
            )
            .is_ok()
    })
}

fn snapshot_dir_entries_rec(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        if p.is_dir() {
            snapshot_dir_entries_rec(root, &p, out);
        } else if p.is_file() {
            let rel = p
                .strip_prefix(root)
                .unwrap_or(&p)
                .to_string_lossy()
                .into_owned();
            let bytes = std::fs::read(&p).unwrap_or_default();
            out.push((rel, bytes));
        }
    }
}

fn snapshot_dir_entries(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    snapshot_dir_entries_rec(dir, dir, &mut out);
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

#[derive(Clone)]
enum MockMode {
    NormalJson(String),
    /// 3-stage Barrier-controlled SSE with split multi-byte UTF-8 (B-02).
    StagedSse {
        stage1_text: String,
        stage2_text: String,
        s1_sent: BoundedGate,
        s2_go: BoundedGate,
        s2_sent: BoundedGate,
        s3_go: BoundedGate,
    },
    TruncatedSse,
    PostStopDeltaSse,
    OversizedJson,
    FinishLength,
    StatusError(u16),
    ToolCalls,
    InvalidJson,
    GzipRejected,
    /// Holds request until `release` is signaled (bounded by 5s safety ceiling).
    StallThenJson {
        entered: BoundedGate,
        release: BoundedGate,
        content: String,
    },
}

struct MockAiServer {
    addr: SocketAddr,
    mode: Arc<Mutex<MockMode>>,
    chat_requests: Arc<AtomicUsize>,
    models_requests: Arc<AtomicUsize>,
    last_chat_body: Arc<Mutex<Vec<u8>>>,
    last_chat_auth: Arc<Mutex<Option<String>>>,
    last_models_body_len: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MockAiServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let addr = listener.local_addr().expect("local addr");
        listener.set_nonblocking(true).expect("nonblocking");

        let mode = Arc::new(Mutex::new(MockMode::NormalJson("OK".to_owned())));
        let chat_requests = Arc::new(AtomicUsize::new(0));
        let models_requests = Arc::new(AtomicUsize::new(0));
        let last_chat_body = Arc::new(Mutex::new(Vec::new()));
        let last_chat_auth = Arc::new(Mutex::new(None));
        let last_models_body_len = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        let mode_t = Arc::clone(&mode);
        let chat_t = Arc::clone(&chat_requests);
        let models_t = Arc::clone(&models_requests);
        let body_t = Arc::clone(&last_chat_body);
        let auth_t = Arc::clone(&last_chat_auth);
        let mlen_t = Arc::clone(&last_models_body_len);
        let stop_t = Arc::clone(&stop);

        let handle = std::thread::Builder::new()
            .name("p85-r1-mock-server".to_owned())
            .spawn(move || {
                while !stop_t.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let mut raw = Vec::new();
                            let mut buf = [0u8; 4096];
                            let mut header_end = None;
                            let mut content_len = 0usize;
                            loop {
                                match stream.read(&mut buf) {
                                    Ok(0) => break,
                                    Ok(n) => {
                                        raw.extend_from_slice(&buf[..n]);
                                        if header_end.is_none()
                                            && let Some(pos) =
                                                raw.windows(4).position(|w| w == b"\r\n\r\n")
                                        {
                                            header_end = Some(pos + 4);
                                            let hdr = String::from_utf8_lossy(&raw[..pos]);
                                            for line in hdr.lines() {
                                                if let Some((k, v)) = line.split_once(':')
                                                    && k.trim().eq_ignore_ascii_case("content-length")
                                                {
                                                    content_len =
                                                        v.trim().parse::<usize>().unwrap_or(0);
                                                }
                                            }
                                        }
                                        if let Some(h) = header_end
                                            && raw.len() >= h + content_len
                                        {
                                            break;
                                        }
                                    }
                                    Err(_) => break,
                                }
                            }
                            let req_head = String::from_utf8_lossy(
                                &raw[..header_end.unwrap_or(raw.len())],
                            );
                            let body_bytes = if let Some(h) = header_end {
                                &raw[h..raw.len().min(h + content_len)]
                            } else {
                                &[]
                            };

                            if req_head.starts_with("GET /v1/models") {
                                models_t.fetch_add(1, Ordering::SeqCst);
                                mlen_t.store(body_bytes.len(), Ordering::SeqCst);
                                let resp_body =
                                    r#"{"data":[{"id":"mock-local-1"},{"id":"mock-local-2"}]}"#;
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    resp_body.len(),
                                    resp_body
                                );
                                let _ = stream.write_all(resp.as_bytes());
                                continue;
                            }

                            if req_head.starts_with("POST /v1/chat/completions") {
                                chat_t.fetch_add(1, Ordering::SeqCst);
                                *body_t.lock().unwrap() = body_bytes.to_vec();
                                *auth_t.lock().unwrap() = req_head.lines().find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    k.eq_ignore_ascii_case("authorization")
                                        .then(|| v.trim().to_owned())
                                });
                                let cur_mode = mode_t.lock().unwrap().clone();
                                match cur_mode {
                                    MockMode::NormalJson(content) => {
                                        let escaped = serde_json::to_string(&content).unwrap();
                                        let resp_body = format!(
                                            r#"{{"choices":[{{"message":{{"role":"assistant","content":{escaped}}},"finish_reason":"stop"}}]}}"#
                                        );
                                        let resp = format!(
                                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                            resp_body.len(),
                                            resp_body
                                        );
                                        let _ = stream.write_all(resp.as_bytes());
                                    }
                                    MockMode::StagedSse {
                                        stage1_text,
                                        stage2_text,
                                        s1_sent,
                                        s2_go,
                                        s2_sent,
                                        s3_go,
                                    } => {
                                        let hdr = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                                        let _ = stream.write_all(hdr.as_bytes());
                                        let write_chunk = |s: &mut std::net::TcpStream, b: &[u8]| {
                                            let h = format!("{:x}\r\n", b.len());
                                            let _ = s.write_all(h.as_bytes());
                                            let _ = s.write_all(b);
                                            let _ = s.write_all(b"\r\n");
                                            let _ = s.flush();
                                        };
                                        // Stage 1: intentionally split mid-UTF-8 byte
                                        let e1 = serde_json::to_string(&stage1_text).unwrap();
                                        let ev1 = format!(
                                            "data: {{\"choices\":[{{\"delta\":{{\"content\":{e1}}},\"finish_reason\":null}}]}}\n\n"
                                        );
                                        let b1 = ev1.as_bytes();
                                        let mid = (b1.len() / 2).max(1);
                                        write_chunk(&mut stream, &b1[..mid]);
                                        write_chunk(&mut stream, &b1[mid..]);
                                        s1_sent.signal();
                                        if !s2_go.wait_timeout(Duration::from_secs(5)) {
                                            continue;
                                        }
                                        // Stage 2: additional chunk
                                        let e2 = serde_json::to_string(&stage2_text).unwrap();
                                        let ev2 = format!(
                                            "data: {{\"choices\":[{{\"delta\":{{\"content\":{e2}}},\"finish_reason\":null}}]}}\n\n"
                                        );
                                        write_chunk(&mut stream, ev2.as_bytes());
                                        s2_sent.signal();
                                        if !s3_go.wait_timeout(Duration::from_secs(5)) {
                                            continue;
                                        }
                                        // Stage 3: stop + [DONE]
                                        let ev3 = "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                                        write_chunk(&mut stream, ev3.as_bytes());
                                        let _ = stream.write_all(b"0\r\n\r\n");
                                        let _ = stream.flush();
                                    }
                                    MockMode::TruncatedSse => {
                                        let hdr = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                                        let ev1 = "data: {\"choices\":[{\"delta\":{\"content\":\"途中まで\"},\"finish_reason\":null}]}\n\n";
                                        let _ = stream.write_all(hdr.as_bytes());
                                        let _ = stream.write_all(ev1.as_bytes());
                                    }
                                    MockMode::PostStopDeltaSse => {
                                        let hdr = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                                        let ev = "data: {\"choices\":[{\"delta\":{\"content\":\"正常部\"},\"finish_reason\":\"stop\"}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"不正追加\"},\"finish_reason\":null}]}\n\ndata: [DONE]\n\n";
                                        let _ = stream.write_all(hdr.as_bytes());
                                        let _ = stream.write_all(ev.as_bytes());
                                    }
                                    MockMode::OversizedJson => {
                                        let huge = "X".repeat(140 * 1024);
                                        let resp_body = format!(
                                            r#"{{"choices":[{{"message":{{"role":"assistant","content":"{huge}"}},"finish_reason":"stop"}}]}}"#
                                        );
                                        let resp = format!(
                                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                            resp_body.len(),
                                            resp_body
                                        );
                                        let _ = stream.write_all(resp.as_bytes());
                                    }
                                    MockMode::FinishLength => {
                                        let resp_body = r#"{"choices":[{"message":{"role":"assistant","content":"打ち切り応答"},"finish_reason":"length"}]}"#;
                                        let resp = format!(
                                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                            resp_body.len(),
                                            resp_body
                                        );
                                        let _ = stream.write_all(resp.as_bytes());
                                    }
                                    MockMode::StatusError(code) => {
                                        let body = r#"{"error":{"message":"mock error"}}"#;
                                        let resp = format!(
                                            "HTTP/1.1 {code} Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                            body.len(),
                                            body
                                        );
                                        let _ = stream.write_all(resp.as_bytes());
                                    }
                                    MockMode::ToolCalls => {
                                        let body = r#"{"choices":[{"message":{"role":"assistant","content":null,"tool_calls":[{"id":"1","type":"function"}]},"finish_reason":"tool_calls"}]}"#;
                                        let resp = format!(
                                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                            body.len(),
                                            body
                                        );
                                        let _ = stream.write_all(resp.as_bytes());
                                    }
                                    MockMode::InvalidJson => {
                                        let body = "{broken-json";
                                        let resp = format!(
                                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                            body.len(),
                                            body
                                        );
                                        let _ = stream.write_all(resp.as_bytes());
                                    }
                                    MockMode::GzipRejected => {
                                        let body = "compressed";
                                        let resp = format!(
                                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                            body.len(),
                                            body
                                        );
                                        let _ = stream.write_all(resp.as_bytes());
                                    }
                                    MockMode::StallThenJson {
                                        entered,
                                        release,
                                        content,
                                    } => {
                                        entered.signal();
                                        let _ = release.wait_timeout(Duration::from_secs(5));
                                        let escaped = serde_json::to_string(&content).unwrap();
                                        let resp_body = format!(
                                            r#"{{"choices":[{{"message":{{"role":"assistant","content":{escaped}}},"finish_reason":"stop"}}]}}"#
                                        );
                                        let resp = format!(
                                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                            resp_body.len(),
                                            resp_body
                                        );
                                        let _ = stream.write_all(resp.as_bytes());
                                    }
                                }
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            })
            .expect("spawn mock server");

        Self {
            addr,
            mode,
            chat_requests,
            models_requests,
            last_chat_body,
            last_chat_auth,
            last_models_body_len,
            stop,
            handle: Some(handle),
        }
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}/v1", self.addr.port())
    }

    fn set_mode(&self, m: MockMode) {
        *self.mode.lock().unwrap() = m;
    }

    fn chat_count(&self) -> usize {
        self.chat_requests.load(Ordering::SeqCst)
    }

    fn models_count(&self) -> usize {
        self.models_requests.load(Ordering::SeqCst)
    }

    fn last_chat_body_bytes(&self) -> Vec<u8> {
        self.last_chat_body.lock().unwrap().clone()
    }
}

impl Drop for MockAiServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Helper: stage and approve a request on the CURRENT selection without altering it (R2-03).
async fn stage_and_approve_keep_selection(
    weak: &gpui::WeakEntity<Shell>,
    cx: &mut gpui::AsyncWindowContext,
    feat: AiFeatureKind,
) -> bool {
    let opened = weak
        .update_in(cx, |shell, w, cx| {
            shell.ai_open_feature(feat, w, cx);
            true
        })
        .unwrap_or(false);
    if !opened {
        return false;
    }
    let staged = wait_until(cx, Duration::from_secs(3), |cx| {
        weak.update(cx, |shell, _| {
            shell.ai.controller.phase == AiPanelPhase::AwaitingApproval
                && shell.ai.controller.pending_approval.is_some()
        })
        .unwrap_or(false)
    })
    .await;
    if !staged {
        return false;
    }
    weak.update_in(cx, |shell, w, cx| {
        shell.ai_approve_and_send(w, cx);
        shell.ai.controller.phase == AiPanelPhase::Running
    })
    .unwrap_or(false)
}

/// Helper: stage and approve a request on the active selection, returning true only if AwaitingApproval was reached.
async fn stage_and_approve(
    weak: &gpui::WeakEntity<Shell>,
    cx: &mut gpui::AsyncWindowContext,
    feat: AiFeatureKind,
) -> bool {
    let opened = weak
        .update_in(cx, |shell, w, cx| {
            let sel = select_all(shell, cx);
            shell.ai_open_feature(feat, w, cx);
            sel
        })
        .unwrap_or(false);
    if !opened {
        return false;
    }
    let staged = wait_until(cx, Duration::from_secs(3), |cx| {
        weak.update(cx, |shell, _| {
            shell.ai.controller.phase == AiPanelPhase::AwaitingApproval
                && shell.ai.controller.pending_approval.is_some()
        })
        .unwrap_or(false)
    })
    .await;
    if !staged {
        return false;
    }
    weak.update_in(cx, |shell, w, cx| {
        shell.ai_approve_and_send(w, cx);
        shell.ai.controller.phase == AiPanelPhase::Running
    })
    .unwrap_or(false)
}

pub(super) fn run(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    let work_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    let data_dir = std::env::var_os("MOMIJI_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| work_dir.join("data"));
    let mock = Arc::new(MockAiServer::start());

    cx.spawn_in(window, async move |weak, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;

        // =====================================================================
        // B-01 / Item 1: P8_5_01_AI_OFF_NORMAL_USE (Real product open + edit + save_active)
        // =====================================================================
        let p01_seed = work_dir.join("p85_r1_item01.txt");
        let _ = std::fs::write(&p01_seed, "AI_OFF_INITIAL\n");
        let p01_init = weak
            .update_in(cx, |shell, w, cx| {
                shell.ai.cred_store = Arc::new(InMemoryCredentialStore::new());
                let off_ok = !shell.ai.settings.enabled && !shell.ai.controller.panel_open;
                let zero_conn = mock.chat_count() == 0 && mock.models_count() == 0;
                shell.open_path_in_new_tab(p01_seed.clone(), None, None, w, cx);
                off_ok && zero_conn
            })
            .unwrap_or(false);
        let p01_opened = wait_until(cx, Duration::from_secs(3), |cx| {
            weak.update(cx, |shell, cx| {
                let ed = shell.editor.read(cx);
                ed.app
                    .file_info(ed.view)
                    .ok()
                    .and_then(|i| i.path)
                    .as_deref()
                    == Some(p01_seed.as_path())
            })
            .unwrap_or(false)
        })
        .await;
        let p01_save_started = weak
            .update_in(cx, |shell, w, cx| {
                let edited = shell.editor.update(cx, |ed, _| {
                    let _ = ed.app.dispatch(
                        ed.view,
                        CommandId::SetSelection,
                        CommandArgs::Selections(vec![Selection {
                            anchor: BytePos(0),
                            head: BytePos(0),
                        }]),
                    );
                    ed.app
                        .dispatch(
                            ed.view,
                            CommandId::ReplaceSelection,
                            CommandArgs::Text("SAVED_BY_PRODUCT_".into()),
                        )
                        .is_ok()
                });
                shell.save_active(false, w, cx);
                edited
            })
            .unwrap_or(false);
        let p01_saved_status = wait_until(cx, Duration::from_secs(3), |cx| {
            weak.update(cx, |shell, cx| {
                let ed = shell.editor.read(cx);
                ed.app
                    .view_state(ed.view)
                    .is_ok_and(|vs| vs.save == SaveStatus::Saved && !vs.dirty)
            })
            .unwrap_or(false)
        })
        .await;
        let p01_disk_ok = std::fs::read_to_string(&p01_seed).ok().as_deref()
            == Some("SAVED_BY_PRODUCT_AI_OFF_INITIAL\n");
        let p01_zero_after = mock.chat_count() == 0 && mock.models_count() == 0;
        let p01_ok = p01_init
            && p01_opened
            && p01_save_started
            && p01_saved_status
            && p01_disk_ok
            && p01_zero_after;

        // =====================================================================
        // Setup AI ON + local mock profile + /v1/models (body 0 B)
        // =====================================================================
        let base_url = mock.base_url();
        let _ = weak.update_in(cx, |shell, w, cx| {
            shell.ai_toggle_enabled(true, w, cx);
            shell
                .ai
                .profile_name_input
                .update(cx, |i, cx| i.set_text("ローカルモックLLM", cx));
            shell
                .ai
                .base_url_input
                .update(cx, |i, cx| i.set_text(&base_url, cx));
            shell
                .ai
                .model_input
                .update(cx, |i, cx| i.set_text("mock-local-1", cx));
            shell.ai_save_profile_edits(cx);
            if shell
                .ai
                .settings
                .active_profile()
                .is_some_and(|p| p.stream)
            {
                shell.ai_toggle_profile_stream(cx);
            }
            shell.ai_fetch_models(false, w, cx);
        });
        let models_ok = wait_until(cx, Duration::from_secs(3), |cx| {
            weak.update(cx, |shell, _| {
                !shell.ai.controller.models_fetch_in_flight
                    && mock.models_count() >= 1
                    && mock.last_models_body_len.load(Ordering::SeqCst) == 0
            })
            .unwrap_or(false)
        })
        .await;

        // =====================================================================
        // V-01 / Item 2: P8_5_02_EXPLICIT_CONSENT_SEND
        // Verifies all 10 formal GPUI conditions:
        // 1-3: Selection launch -> approval UI -> 0 HTTP before consent
        // 4: Endpoint (base_url) change invalidates approval & blocks send
        // 5: Model change invalidates approval & blocks send
        // 6: Content (instruction) change invalidates approval & blocks send
        // 7: Credential change (InMemoryCredentialStore, no real Keychain) invalidates approval
        // 8-9: Re-approval required + double-submit token reuse rejected
        // 10: Exact SHA-256 match between approved snapshot wire body and actual HTTP received body
        // =====================================================================
        let p02_src_text = "選択対象の本文テキスト（承認一致確認用・日本語🍁）";
        mock.set_mode(MockMode::NormalJson("要約結果：R1正式受入".to_owned()));
        let _ = weak.update_in(cx, |shell, w, cx| {
            shell.add_document("ai_consent.txt".into(), p02_src_text, w, cx);
            select_all(shell, cx);
            shell.ai_open_feature(AiFeatureKind::Summarize, w, cx);
        });
        let approval_ready = wait_until(cx, Duration::from_secs(3), |cx| {
            weak.update(cx, |shell, _| {
                shell.ai.controller.phase == AiPanelPhase::AwaitingApproval
                    && shell.ai.controller.pending_approval.is_some()
            })
            .unwrap_or(false)
        })
        .await;
        let zero_before_approve = approval_ready && mock.chat_count() == 0;

        // 2a. Content (instruction) change invalidates old approval & blocks send
        let _ = weak.update_in(cx, |shell, w, cx| {
            shell.ai.instruction_input.update(cx, |i, cx| {
                i.replace_text_in_range(None, "箇条書きで", w, cx);
            });
        });
        let invalidated_on_content = wait_until(cx, Duration::from_secs(2), |cx| {
            weak.update(cx, |shell, _| {
                shell.ai.controller.pending_approval.is_none() && mock.chat_count() == 0
            })
            .unwrap_or(false)
        })
        .await
            && weak
                .update_in(cx, |shell, w, cx| {
                    shell.ai_approve_and_send(w, cx); // must NOT send without re-approval
                    mock.chat_count() == 0
                })
                .unwrap_or(false);

        // Re-stage before endpoint change test
        let _ = weak.update_in(cx, |shell, w, cx| {
            shell.ai.instruction_input.update(cx, |i, cx| i.set_text("", cx));
            select_all(shell, cx);
            shell.ai_open_feature(AiFeatureKind::Summarize, w, cx);
        });
        let staged_for_endpoint = wait_until(cx, Duration::from_secs(3), |cx| {
            weak.update(cx, |shell, _| {
                shell.ai.controller.phase == AiPanelPhase::AwaitingApproval
                    && shell.ai.controller.pending_approval.is_some()
            })
            .unwrap_or(false)
        })
        .await;

        // 2b. Endpoint (base_url) change invalidates old approval & blocks send
        let invalidated_on_endpoint = staged_for_endpoint
            && weak
                .update_in(cx, |shell, w, cx| {
                    shell
                        .ai
                        .base_url_input
                        .update(cx, |i, cx| i.set_text("http://127.0.0.1:1/v1", cx));
                    shell.ai_save_profile_edits(cx);
                    let cleared = shell.ai.controller.pending_approval.is_none();
                    shell.ai_approve_and_send(w, cx); // must NOT send
                    // Restore mock base_url
                    shell
                        .ai
                        .base_url_input
                        .update(cx, |i, cx| i.set_text(&base_url, cx));
                    shell.ai_save_profile_edits(cx);
                    cleared && mock.chat_count() == 0
                })
                .unwrap_or(false);

        // Re-stage before model change test
        let _ = weak.update_in(cx, |shell, w, cx| {
            select_all(shell, cx);
            shell.ai_open_feature(AiFeatureKind::Summarize, w, cx);
        });
        let staged_for_model = wait_until(cx, Duration::from_secs(3), |cx| {
            weak.update(cx, |shell, _| {
                shell.ai.controller.phase == AiPanelPhase::AwaitingApproval
                    && shell.ai.controller.pending_approval.is_some()
            })
            .unwrap_or(false)
        })
        .await;

        // 2c. Model change invalidates old approval & blocks send
        let invalidated_on_model = staged_for_model
            && weak
                .update_in(cx, |shell, w, cx| {
                    shell
                        .ai
                        .model_input
                        .update(cx, |i, cx| i.set_text("mock-local-changed", cx));
                    shell.ai_save_profile_edits(cx);
                    let cleared = shell.ai.controller.pending_approval.is_none();
                    shell.ai_approve_and_send(w, cx); // must NOT send
                    // Restore model name
                    shell
                        .ai
                        .model_input
                        .update(cx, |i, cx| i.set_text("mock-local-1", cx));
                    shell.ai_save_profile_edits(cx);
                    cleared && mock.chat_count() == 0
                })
                .unwrap_or(false);

        // Re-stage before credential change test
        let _ = weak.update_in(cx, |shell, w, cx| {
            select_all(shell, cx);
            shell.ai_open_feature(AiFeatureKind::Summarize, w, cx);
        });
        let staged_for_cred = wait_until(cx, Duration::from_secs(3), |cx| {
            weak.update(cx, |shell, _| {
                shell.ai.controller.phase == AiPanelPhase::AwaitingApproval
                    && shell.ai.controller.pending_approval.is_some()
            })
            .unwrap_or(false)
        })
        .await;

        // 2d. Credential change (test InMemoryCredentialStore only, never real Keychain) invalidates approval
        let invalidated_on_cred = staged_for_cred
            && weak
                .update_in(cx, |shell, w, cx| {
                    shell
                        .ai
                        .api_key_input
                        .update(cx, |i, cx| i.set_text("synthetic-test-cred-v01", cx));
                    shell.ai_save_api_key(cx);
                    let cleared = shell.ai.controller.pending_approval.is_none();
                    shell.ai_approve_and_send(w, cx); // must NOT send
                    shell.ai_delete_api_key(cx);
                    cleared && mock.chat_count() == 0
                })
                .unwrap_or(false);

        // Final fresh re-approval: capture independent expected SHA-256 digest from approved snapshot BEFORE send
        let _ = weak.update_in(cx, |shell, w, cx| {
            select_all(shell, cx);
            shell.ai_open_feature(AiFeatureKind::Summarize, w, cx);
        });
        let restaged = wait_until(cx, Duration::from_secs(3), |cx| {
            weak.update(cx, |shell, _| {
                shell.ai.controller.phase == AiPanelPhase::AwaitingApproval
                    && shell.ai.controller.pending_approval.is_some()
            })
            .unwrap_or(false)
        })
        .await;
        let approved_snapshot_sha256 = weak
            .update(cx, |shell, _| {
                let req_id = shell.ai.controller.pending_approval.as_ref()?.request_id;
                let rt = AiProcessRuntime::global().runtime().lock().unwrap();
                let snap = rt.pending_snapshot(req_id)?;
                Some(snap.exact_body_sha256())
            })
            .ok()
            .flatten();

        // Explicit approval + double-submit token reuse rejection
        let _ = weak.update_in(cx, |shell, w, cx| {
            shell.ai_approve_and_send(w, cx);
            shell.ai_approve_and_send(w, cx); // double-submit ignored
        });
        let sent_ok = wait_until(cx, Duration::from_secs(3), |cx| {
            weak.update(cx, |shell, _| {
                shell.ai.controller.phase == AiPanelPhase::Completed
                    && shell.ai.controller.latest_proposal.is_some()
            })
            .unwrap_or(false)
        })
        .await;
        let received_body_bytes = mock.last_chat_body_bytes();
        let double_submit_ok = sent_ok && mock.chat_count() == 1;
        let body_sha256_exact_ok = approved_snapshot_sha256.is_some_and(|exp_sha| {
            !received_body_bytes.is_empty() && sha256_bytes(&received_body_bytes) == exp_sha
        });
        let p02_ok = zero_before_approve
            && invalidated_on_content
            && invalidated_on_endpoint
            && invalidated_on_model
            && invalidated_on_cred
            && restaged
            && double_submit_ok
            && body_sha256_exact_ok;

        // =====================================================================
        // V-02 / Item 5: P8_5_05_PROPOSAL_AND_DIFF
        // Exact line-by-line (kind, left_line_no, right_line_no, text, order) match against
        // independently defined expectation on deterministic 4-line input + 512 KiB budget + discard release.
        // =====================================================================
        let v02_src = "先頭行\n削除対象行\n共通行\n末尾行";
        let v02_prop = "先頭行\n共通行\n追加対象行\n末尾行";
        // Per `momiji_core::diff::DiffHunk` specification, hunks contain only changed rows
        // (Removed/Added/Modified -> Removed+Added) with exact 1-based line numbers; unchanged
        // lines ("先頭行", "共通行", "末尾行") are excluded from hunks.
        let v02_expected_lines: [(DiffLineKind, Option<usize>, Option<usize>, &str); 2] = [
            (DiffLineKind::Removed, Some(2), None, "削除対象行"),
            (DiffLineKind::Added, None, Some(3), "追加対象行"),
        ];
        mock.set_mode(MockMode::NormalJson(v02_prop.to_owned()));
        let _ = weak.update_in(cx, |shell, w, cx| {
            shell.ai_discard_latest_proposal(cx);
            shell.add_document("ai_diff_v02.txt".into(), v02_src, w, cx);
        });
        let v02_sent = stage_and_approve(&weak, cx, AiFeatureKind::Rewrite).await;
        let v02_done = v02_sent
            && wait_until(cx, Duration::from_secs(3), |cx| {
                weak.update(cx, |shell, _| {
                    shell.ai.controller.phase == AiPanelPhase::Completed
                        && shell.ai.controller.latest_proposal.is_some()
                })
                .unwrap_or(false)
            })
            .await;
        let (v02_src_prop_ok, v02_diff_complete, v02_lines_exact) = if v02_done {
            weak.update_in(cx, |shell, _w, cx| {
                shell.ai.controller.active_tab = AiProposalTab::Diff;
                cx.notify();
                let Some(p) = shell.ai.controller.latest_proposal.as_ref() else {
                    return (false, false, false);
                };
                let sp_ok = p.completed_normally
                    && p.source_text.as_str() == v02_src
                    && p.proposed_text.as_str() == v02_prop;
                let Some(d) = p.diff_view.as_deref() else {
                    return (sp_ok, false, false);
                };
                let comp_ok = d.is_complete();
                let lines_ok = d.lines.len() == v02_expected_lines.len()
                    && d.lines
                        .iter()
                        .zip(v02_expected_lines.iter())
                        .all(|(actual, &(ek, el, er, et))| {
                            actual.kind == ek
                                && actual.left_line_no == el
                                && actual.right_line_no == er
                                && actual.text == et
                        });
                (sp_ok, comp_ok, lines_ok)
            })
            .unwrap_or((false, false, false))
        } else {
            (false, false, false)
        };
        let _ = weak.update_in(cx, |shell, _w, cx| {
            shell.ai_discard_latest_proposal(cx);
        });
        let v02_discard_zero = wait_until(cx, Duration::from_secs(2), |_| {
            let rt = AiProcessRuntime::global().runtime().lock().unwrap();
            AiProcessRuntime::global().tracked_worker_count() == 0
                && rt.ui_reserved_bytes() == 0
                && rt.dynamic_reserved_bytes() == 0
        })
        .await;
        let p05_ok = v02_src_prop_ok && v02_diff_complete && v02_lines_exact && v02_discard_zero;

        // =====================================================================
        // R2-03 / Item 6: P8_5_06_APPLY_UNDO_REDO_ENCODING
        // Formal GPUI acceptance: Unnamed apply + single Undo/Redo, UTF-8 LF, UTF-8 BOM CRLF,
        // Shift_JIS CRLF, Mixed EOL, and Shift_JIS unencodable refusal
        // =====================================================================
        mock.set_mode(MockMode::NormalJson("要約結果：R1正式受入".to_owned()));
        let _ = weak.update_in(cx, |shell, w, cx| {
            shell.add_document("ai_apply_unnamed.txt".into(), p02_src_text, w, cx);
        });
        let p06_unnamed_done = stage_and_approve(&weak, cx, AiFeatureKind::Summarize).await
            && wait_until(cx, Duration::from_secs(3), |cx| {
                weak.update(cx, |shell, _| {
                    shell.ai.controller.phase == AiPanelPhase::Completed
                        && shell.ai.controller.latest_proposal.is_some()
                })
                .unwrap_or(false)
            })
            .await;
        let p06_apply = p06_unnamed_done
            && weak
                .update_in(cx, |shell, w, cx| {
                    shell.ai_apply_latest_proposal(w, cx);
                    let after = active_text(shell, cx).unwrap_or_default();
                    let ed = shell.editor.read(cx);
                    let dirty_no_autosave = ed
                        .app
                        .view_state(ed.view)
                        .is_ok_and(|vs| vs.dirty && vs.save == SaveStatus::Unnamed);
                    let _ = shell.editor.update(cx, |ed, _| {
                        ed.app.dispatch(ed.view, CommandId::Undo, CommandArgs::None)
                    });
                    let undone = active_text(shell, cx).unwrap_or_default();
                    let _ = shell.editor.update(cx, |ed, _| {
                        ed.app.dispatch(ed.view, CommandId::Redo, CommandArgs::None)
                    });
                    let redone = active_text(shell, cx).unwrap_or_default();
                    shell.ai_discard_latest_proposal(cx);
                    after == "要約結果：R1正式受入"
                        && dirty_no_autosave
                        && undone == p02_src_text
                        && redone == "要約結果：R1正式受入"
                })
                .unwrap_or(false);

        // 6.1-6.4: Real file encoding / BOM / LF / CRLF / Mixed EOL round-trip via production open & save_active
        struct EncCase<'a> {
            tag: &'a str,
            file_name: &'a str,
            raw_initial: Vec<u8>,
            expected_enc: Encoding,
            expected_bom: bool,
            expected_lf: usize,
            expected_crlf: usize,
            decoded_initial: &'a str,
            sel_prefix: &'a str,
            sel_target: &'a str,
            proposed: &'a str,
            decoded_after: &'a str,
            raw_expected_saved: Vec<u8>,
        }
        let enc_cases = [
            EncCase {
                tag: "utf8_lf",
                file_name: "p85_r2_utf8_lf.txt",
                raw_initial: "先頭行：これはUTF-8改行LFの正式受入テスト文書です。日本語テキストの文字コード判定を安定させます。\n対象行\n最終行：非選択範囲の本文および改行コードは変更されません。\n"
                    .as_bytes()
                    .to_vec(),
                expected_enc: Encoding::Utf8,
                expected_bom: false,
                expected_lf: 3,
                expected_crlf: 0,
                decoded_initial: "先頭行：これはUTF-8改行LFの正式受入テスト文書です。日本語テキストの文字コード判定を安定させます。\n対象行\n最終行：非選択範囲の本文および改行コードは変更されません。\n",
                sel_prefix: "先頭行：これはUTF-8改行LFの正式受入テスト文書です。日本語テキストの文字コード判定を安定させます。\n",
                sel_target: "対象行",
                proposed: "置換後UTF8",
                decoded_after: "先頭行：これはUTF-8改行LFの正式受入テスト文書です。日本語テキストの文字コード判定を安定させます。\n置換後UTF8\n最終行：非選択範囲の本文および改行コードは変更されません。\n",
                raw_expected_saved: "先頭行：これはUTF-8改行LFの正式受入テスト文書です。日本語テキストの文字コード判定を安定させます。\n置換後UTF8\n最終行：非選択範囲の本文および改行コードは変更されません。\n"
                    .as_bytes()
                    .to_vec(),
            },
            EncCase {
                tag: "utf8_bom_crlf",
                file_name: "p85_r2_utf8_bom_crlf.txt",
                raw_initial: encode(
                    "先頭行\r\n対象行\r\n最終行\r\n",
                    Encoding::Utf8Bom,
                    true,
                    None,
                )
                .unwrap(),
                expected_enc: Encoding::Utf8Bom,
                expected_bom: true,
                expected_lf: 0,
                expected_crlf: 3,
                decoded_initial: "先頭行\r\n対象行\r\n最終行\r\n",
                sel_prefix: "先頭行\r\n",
                sel_target: "対象行",
                proposed: "置換後BOM",
                decoded_after: "先頭行\r\n置換後BOM\r\n最終行\r\n",
                raw_expected_saved: encode(
                    "先頭行\r\n置換後BOM\r\n最終行\r\n",
                    Encoding::Utf8Bom,
                    true,
                    None,
                )
                .unwrap(),
            },
            EncCase {
                tag: "sjis_crlf",
                file_name: "p85_r2_sjis_crlf.txt",
                raw_initial: encode(
                    "先頭行：これはShift_JIS改行CRLFの正式受入テスト文書です。日本語テキストの文字コード判定を安定させます。\r\n対象行\r\n最終行：非選択範囲の本文および改行コードは変更されません。\r\n",
                    Encoding::ShiftJis,
                    false,
                    None,
                )
                .unwrap(),
                expected_enc: Encoding::ShiftJis,
                expected_bom: false,
                expected_lf: 0,
                expected_crlf: 3,
                decoded_initial: "先頭行：これはShift_JIS改行CRLFの正式受入テスト文書です。日本語テキストの文字コード判定を安定させます。\r\n対象行\r\n最終行：非選択範囲の本文および改行コードは変更されません。\r\n",
                sel_prefix: "先頭行：これはShift_JIS改行CRLFの正式受入テスト文書です。日本語テキストの文字コード判定を安定させます。\r\n",
                sel_target: "対象行",
                proposed: "校正後SJIS",
                decoded_after: "先頭行：これはShift_JIS改行CRLFの正式受入テスト文書です。日本語テキストの文字コード判定を安定させます。\r\n校正後SJIS\r\n最終行：非選択範囲の本文および改行コードは変更されません。\r\n",
                raw_expected_saved: encode(
                    "先頭行：これはShift_JIS改行CRLFの正式受入テスト文書です。日本語テキストの文字コード判定を安定させます。\r\n校正後SJIS\r\n最終行：非選択範囲の本文および改行コードは変更されません。\r\n",
                    Encoding::ShiftJis,
                    false,
                    None,
                )
                .unwrap(),
            },
            EncCase {
                tag: "mixed_eol",
                file_name: "p85_r2_mixed_eol.txt",
                raw_initial: "先頭行：これは混在改行の正式受入テスト文書です。日本語テキストの文字コード判定を安定させます。\r\n対象行\n最終行：非選択範囲の混在改行はそのまま保持されます。\r\n"
                    .as_bytes()
                    .to_vec(),
                expected_enc: Encoding::Utf8,
                expected_bom: false,
                expected_lf: 1,
                expected_crlf: 2,
                decoded_initial: "先頭行：これは混在改行の正式受入テスト文書です。日本語テキストの文字コード判定を安定させます。\r\n対象行\n最終行：非選択範囲の混在改行はそのまま保持されます。\r\n",
                sel_prefix: "先頭行：これは混在改行の正式受入テスト文書です。日本語テキストの文字コード判定を安定させます。\r\n",
                sel_target: "対象行",
                proposed: "置換後混在",
                decoded_after: "先頭行：これは混在改行の正式受入テスト文書です。日本語テキストの文字コード判定を安定させます。\r\n置換後混在\n最終行：非選択範囲の混在改行はそのまま保持されます。\r\n",
                raw_expected_saved: "先頭行：これは混在改行の正式受入テスト文書です。日本語テキストの文字コード判定を安定させます。\r\n置換後混在\n最終行：非選択範囲の混在改行はそのまま保持されます。\r\n"
                    .as_bytes()
                    .to_vec(),
            },
        ];
        let mut p06_detail = Vec::new();
        for case in &enc_cases {
            let fpath = work_dir.join(case.file_name);
            let _ = std::fs::write(&fpath, &case.raw_initial);
            mock.set_mode(MockMode::NormalJson(case.proposed.to_owned()));
            let _ = weak.update_in(cx, |shell, w, cx| {
                shell.open_path_in_new_tab(fpath.clone(), None, None, w, cx);
            });
            let loaded_ok = wait_until(cx, Duration::from_secs(3), |cx| {
                weak.update(cx, |shell, cx| {
                    let ed = shell.editor.read(cx);
                    ed.app
                        .file_info(ed.view)
                        .is_ok_and(|i| i.path.as_deref() == Some(fpath.as_path()))
                })
                .unwrap_or(false)
            })
            .await;
            // If legacy encoding without BOM opened read-only pending encoding confirmation,
            // or (Phase 8-8-2) opened editable in the other member of the Shift_JIS/CP932
            // pair because both read the text identically, reopen with the case's explicit
            // encoding via the exact production `files::load` + `reload_opened` path.
            let needs_reopen = loaded_ok
                && weak
                    .update(cx, |shell, cx| {
                        let ed = shell.editor.read(cx);
                        let read_only = ed.app.view_state(ed.view).is_ok_and(|vs| vs.read_only);
                        let other_legacy = ed.app.file_info(ed.view).is_ok_and(|i| {
                            i.encoding != case.expected_enc
                                && matches!(i.encoding, Encoding::ShiftJis | Encoding::Cp932)
                                && matches!(case.expected_enc, Encoding::ShiftJis | Encoding::Cp932)
                        });
                        read_only || other_legacy
                    })
                    .unwrap_or(false);
            if needs_reopen {
                let bg = cx.background_executor().clone();
                if let Ok(loaded) = super::files::load(&bg, fpath.clone(), Some(case.expected_enc)).await {
                    let _ = weak.update_in(cx, |shell, w, cx| {
                        let _ = shell.editor.update(cx, |ed, cx| {
                            let view = ed.view;
                            let expected = ed.app.view_state(view)?.revision;
                            ed.app.reload_opened(view, expected, loaded)?;
                            ed.switch_view(view, w, cx)
                        });
                    });
                }
            }
            let meta_and_sel_ok = loaded_ok
                && weak
                    .update_in(cx, |shell, _w, cx| {
                        let ed = shell.editor.read(cx);
                        let meta_ok = ed.app.file_info(ed.view).is_ok_and(|i| {
                            i.encoding == case.expected_enc
                                && i.has_bom == case.expected_bom
                                && i.original_line_endings.lf == case.expected_lf
                                && i.original_line_endings.crlf == case.expected_crlf
                        });
                        let body_ok = active_text(shell, cx).as_deref() == Some(case.decoded_initial);
                        let start = case.sel_prefix.len();
                        let end = start + case.sel_target.len();
                        let sel_ok = select_range(shell, start, end, cx);
                        meta_ok && body_ok && sel_ok
                    })
                    .unwrap_or(false);
            let sent_ok = meta_and_sel_ok
                && stage_and_approve_keep_selection(&weak, cx, AiFeatureKind::Proofread).await;
            let done_ok = sent_ok
                && wait_until(cx, Duration::from_secs(3), |cx| {
                    weak.update(cx, |shell, _| {
                        shell.ai.controller.phase == AiPanelPhase::Completed
                    })
                    .unwrap_or(false)
                })
                .await;
            let apply_undo_redo_ok = done_ok
                && weak
                    .update_in(cx, |shell, w, cx| {
                        shell.ai_apply_latest_proposal(w, cx);
                        let after = active_text(shell, cx).unwrap_or_default();
                        let disk_still_initial =
                            std::fs::read(&fpath).ok().as_deref() == Some(case.raw_initial.as_slice());
                        let dirty_after_apply = {
                            let ed = shell.editor.read(cx);
                            ed.app.view_state(ed.view).is_ok_and(|vs| vs.dirty)
                        };
                        let _ = shell.editor.update(cx, |ed, _| {
                            ed.app.dispatch(ed.view, CommandId::Undo, CommandArgs::None)
                        });
                        let undone = active_text(shell, cx).unwrap_or_default();
                        let _ = shell.editor.update(cx, |ed, _| {
                            ed.app.dispatch(ed.view, CommandId::Redo, CommandArgs::None)
                        });
                        let redone = active_text(shell, cx).unwrap_or_default();
                        shell.ai_discard_latest_proposal(cx);
                        // Trigger real production save path
                        shell.save_active(false, w, cx);
                        after == case.decoded_after
                            && disk_still_initial
                            && dirty_after_apply
                            && undone == case.decoded_initial
                            && redone == case.decoded_after
                    })
                    .unwrap_or(false);
            let saved_ok = apply_undo_redo_ok
                && wait_until(cx, Duration::from_secs(3), |cx| {
                    weak.update(cx, |shell, cx| {
                        let ed = shell.editor.read(cx);
                        ed.app
                            .view_state(ed.view)
                            .is_ok_and(|vs| vs.save == SaveStatus::Saved && !vs.dirty)
                    })
                    .unwrap_or(false)
                })
                .await;
            let saved_bytes_ok = saved_ok
                && std::fs::read(&fpath).ok().as_deref()
                    == Some(case.raw_expected_saved.as_slice());
            p06_detail.push(format!("{}:{}", case.tag, status(saved_bytes_ok)));
        }

        // 6.5: Shift_JIS unencodable emoji refusal (body, Undo history, disk, encoding all unchanged)
        let sjis_path = work_dir.join("p85_r1_sjis.txt");
        let sjis_base_text = "日本語SJIS本文：文字コード自動判定の信頼度を確保するための十分な長さの日本語文章です。";
        let sjis_raw = encode(sjis_base_text, Encoding::ShiftJis, false, None).unwrap();
        let _ = std::fs::write(&sjis_path, &sjis_raw);
        mock.set_mode(MockMode::NormalJson("絵文字入り😀".to_owned()));
        let sjis_opened = weak
            .update_in(cx, |shell, w, cx| {
                shell.open_path_in_new_tab(sjis_path.clone(), None, None, w, cx);
                true
            })
            .unwrap_or(false);
        let sjis_loaded = wait_until(cx, Duration::from_secs(3), |cx| {
            weak.update(cx, |shell, cx| {
                let ed = shell.editor.read(cx);
                ed.app
                    .file_info(ed.view)
                    .is_ok_and(|i| i.path.as_deref() == Some(sjis_path.as_path()))
            })
            .unwrap_or(false)
        })
        .await;
        if sjis_loaded {
            let bg = cx.background_executor().clone();
            if let Ok(loaded) = super::files::load(&bg, sjis_path.clone(), Some(Encoding::ShiftJis)).await {
                let _ = weak.update_in(cx, |shell, w, cx| {
                    let _ = shell.editor.update(cx, |ed, cx| {
                        let view = ed.view;
                        let expected = ed.app.view_state(view)?.revision;
                        ed.app.reload_opened(view, expected, loaded)?;
                        ed.switch_view(view, w, cx)
                    });
                });
            }
        }
        // Create 1 Undo step before refusal to verify Undo history remains intact
        let _ = weak.update_in(cx, |shell, _w, cx| {
            let _ = shell.editor.update(cx, |ed, _| {
                let _ = ed.app.dispatch(
                    ed.view,
                    CommandId::SetSelection,
                    CommandArgs::Selections(vec![Selection {
                        anchor: BytePos(0),
                        head: BytePos(0),
                    }]),
                );
                ed.app.dispatch(
                    ed.view,
                    CommandId::ReplaceSelection,
                    CommandArgs::Text("前置き".into()),
                )
            });
        });
        let sjis_sent = sjis_opened
            && sjis_loaded
            && stage_and_approve(&weak, cx, AiFeatureKind::Proofread).await;
        let sjis_done = sjis_sent
            && wait_until(cx, Duration::from_secs(3), |cx| {
                weak.update(cx, |shell, _| {
                    shell.ai.controller.phase == AiPanelPhase::Completed
                })
                .unwrap_or(false)
            })
            .await;
        let sjis_refused_ok = sjis_done
            && weak
                .update_in(cx, |shell, w, cx| {
                    shell.ai_apply_latest_proposal(w, cx);
                    let sjis_edited_text = format!("前置き{sjis_base_text}");
                    let unchanged = active_text(shell, cx).as_deref() == Some(sjis_edited_text.as_str());
                    let disk_unchanged =
                        std::fs::read(&sjis_path).ok().as_deref() == Some(sjis_raw.as_slice());
                    let still_sjis = {
                        let ed = shell.editor.read(cx);
                        ed.app
                            .file_info(ed.view)
                            .is_ok_and(|i| i.encoding == Encoding::ShiftJis)
                    };
                    // Verify prior Undo history is intact
                    let _ = shell.editor.update(cx, |ed, _| {
                        ed.app.dispatch(ed.view, CommandId::Undo, CommandArgs::None)
                    });
                    let undo_intact =
                        active_text(shell, cx).as_deref() == Some(sjis_base_text);
                    let _ = shell.editor.update(cx, |ed, _| {
                        ed.app.dispatch(ed.view, CommandId::Redo, CommandArgs::None)
                    });
                    let redo_intact =
                        active_text(shell, cx).as_deref() == Some(sjis_edited_text.as_str());
                    shell.ai_discard_latest_proposal(cx);
                    unchanged && disk_unchanged && still_sjis && undo_intact && redo_intact
                })
                .unwrap_or(false);
        p06_detail.push(format!(
            "sjis_unencodable_refuse:{}",
            status(sjis_refused_ok)
        ));
        let p06_ok = p06_apply
            && p06_detail.iter().all(|s| s.ends_with(":PASS"));

        // =====================================================================
        // B-02 / Item 3: P8_5_03_STREAMING_DISPLAY (Real 3-stage Barrier-controlled SSE)
        // =====================================================================
        let s1_sent = BoundedGate::new();
        let s2_go = BoundedGate::new();
        let s2_sent = BoundedGate::new();
        let s3_go = BoundedGate::new();
        mock.set_mode(MockMode::StagedSse {
            stage1_text: "第1段階🌸日本語".to_owned(),
            stage2_text: "＋第2段階🍁追加".to_owned(),
            s1_sent: s1_sent.clone(),
            s2_go: s2_go.clone(),
            s2_sent: s2_sent.clone(),
            s3_go: s3_go.clone(),
        });
        let _ = weak.update_in(cx, |shell, w, cx| {
            shell.add_document("sse_stream.txt".into(), "SSE元本文", w, cx);
            if shell
                .ai
                .settings
                .active_profile()
                .is_some_and(|p| !p.stream)
            {
                shell.ai_toggle_profile_stream(cx);
            }
        });
        let sse_started = stage_and_approve(&weak, cx, AiFeatureKind::Proofread).await;
        let s1_server_ok = {
            let g = s1_sent.clone();
            cx.background_executor()
                .spawn(async move { g.wait_timeout(Duration::from_secs(3)) })
                .await
        };
        let s1_gui_ok = s1_server_ok
            && wait_until(cx, Duration::from_secs(3), |cx| {
                weak.update(cx, |shell, cx| {
                    shell.ai.controller.phase == AiPanelPhase::Running
                        && shell
                            .ai
                            .controller
                            .streaming_text
                            .as_deref()
                            .map(String::as_str)
                            == Some("第1段階🌸日本語")
                        && active_text(shell, cx).as_deref() == Some("SSE元本文")
                })
                .unwrap_or(false)
            })
            .await;
        // Apply before completion MUST be refused and leave document untouched
        let s1_apply_refused = s1_gui_ok
            && weak
                .update_in(cx, |shell, w, cx| {
                    shell.ai_apply_latest_proposal(w, cx);
                    active_text(shell, cx).as_deref() == Some("SSE元本文")
                })
                .unwrap_or(false);

        // Release stage 2
        s2_go.signal();
        let s2_server_ok = {
            let g = s2_sent.clone();
            cx.background_executor()
                .spawn(async move { g.wait_timeout(Duration::from_secs(3)) })
                .await
        };
        let s2_gui_ok = s2_server_ok
            && wait_until(cx, Duration::from_secs(3), |cx| {
                weak.update(cx, |shell, cx| {
                    shell.ai.controller.phase == AiPanelPhase::Running
                        && shell
                            .ai
                            .controller
                            .streaming_text
                            .as_deref()
                            .map(String::as_str)
                            == Some("第1段階🌸日本語＋第2段階🍁追加")
                        && active_text(shell, cx).as_deref() == Some("SSE元本文")
                })
                .unwrap_or(false)
            })
            .await;
        // Release stage 3 (stop + [DONE])
        s3_go.signal();
        let s3_done_ok = s2_gui_ok
            && wait_until(cx, Duration::from_secs(3), |cx| {
                weak.update(cx, |shell, _| {
                    shell.ai.controller.phase == AiPanelPhase::Completed
                        && shell.ai.controller.streaming_text.is_none()
                        && shell.ai.controller.latest_proposal.as_ref().is_some_and(|p| {
                            p.completed_normally
                                && p.proposed_text.as_str() == "第1段階🌸日本語＋第2段階🍁追加"
                        })
                })
                .unwrap_or(false)
            })
            .await;
        let _ = weak.update_in(cx, |shell, _w, cx| {
            shell.ai_discard_latest_proposal(cx);
            if shell
                .ai
                .settings
                .active_profile()
                .is_some_and(|p| p.stream)
            {
                shell.ai_toggle_profile_stream(cx);
            }
        });
        let p03_ok = sse_started && s1_gui_ok && s1_apply_refused && s2_gui_ok && s3_done_ok;

        // =====================================================================
        // B-01 / Item 4: P8_5_04_AI_STALL_LOCAL_SAVE_COMPLETE
        //   Real product open_path_in_new_tab + activate_tab + edit + save_active -> SaveStatus::Saved
        //   + disk match strictly BEFORE releasing AI stall gate!
        // =====================================================================
        let stall_entered = BoundedGate::new();
        let stall_release = BoundedGate::new();
        mock.set_mode(MockMode::StallThenJson {
            entered: stall_entered.clone(),
            release: stall_release.clone(),
            content: "STALL_RELEASED_REPLY".to_owned(),
        });
        let p04_local_path = work_dir.join("p85_r1_stall_local.txt");
        let _ = std::fs::write(&p04_local_path, "LOCAL_INITIAL_BODY\n");
        // Open local file tab first, then open AI source tab so we explicitly exercise `activate_tab` while stalled
        let _ = weak.update_in(cx, |shell, w, cx| {
            shell.open_path_in_new_tab(p04_local_path.clone(), None, None, w, cx);
        });
        let p04_local_opened = wait_until(cx, Duration::from_secs(3), |cx| {
            weak.update(cx, |shell, cx| {
                let ed = shell.editor.read(cx);
                ed.app
                    .file_info(ed.view)
                    .ok()
                    .and_then(|i| i.path)
                    .as_deref()
                    == Some(p04_local_path.as_path())
            })
            .unwrap_or(false)
        })
        .await;
        let p04_local_view_id = weak
            .update(cx, |shell, cx| shell.editor.read(cx).view)
            .ok();
        let _ = weak.update_in(cx, |shell, w, cx| {
            shell.add_document("ai_stall_src.txt".into(), "停止中AI元文書", w, cx);
        });
        let p04_ai_started = stage_and_approve(&weak, cx, AiFeatureKind::Rewrite).await;
        let p04_server_stalled = {
            let g = stall_entered.clone();
            cx.background_executor()
                .spawn(async move { g.wait_timeout(Duration::from_secs(3)) })
                .await
        };
        // Explicitly switch to the local file tab via production `activate_tab` while AI is stalled
        let p04_switched = p04_local_opened
            && p04_local_view_id.is_some()
            && weak
                .update_in(cx, |shell, w, cx| {
                    let target_view = p04_local_view_id.unwrap();
                    if let Some(idx) = shell.tabs.iter().position(|t| t.view == target_view) {
                        shell.activate_tab(idx, w, cx);
                        shell.editor.read(cx).view == target_view
                    } else {
                        false
                    }
                })
                .unwrap_or(false);
        // Edit and invoke production `save_active(false, w, cx)` BEFORE releasing stall
        let p04_edit_and_save = p04_switched
            && weak
                .update_in(cx, |shell, w, cx| {
                    let ok_edit = shell.editor.update(cx, |ed, _| {
                        let _ = ed.app.dispatch(
                            ed.view,
                            CommandId::SetSelection,
                            CommandArgs::Selections(vec![Selection {
                                anchor: BytePos(0),
                                head: BytePos(0),
                            }]),
                        );
                        ed.app
                            .dispatch(
                                ed.view,
                                CommandId::ReplaceSelection,
                                CommandArgs::Text("STALL_PRODUCT_SAVED_".into()),
                            )
                            .is_ok()
                    });
                    shell.save_active(false, w, cx);
                    ok_edit
                })
                .unwrap_or(false);
        let p04_saved_before_release = p04_edit_and_save
            && wait_until(cx, Duration::from_secs(3), |cx| {
                weak.update(cx, |shell, cx| {
                    let ed = shell.editor.read(cx);
                    ed.app
                        .view_state(ed.view)
                        .is_ok_and(|vs| vs.save == SaveStatus::Saved && !vs.dirty)
                })
                .unwrap_or(false)
            })
            .await;
        let p04_disk_before_release = std::fs::read_to_string(&p04_local_path).ok().as_deref()
            == Some("STALL_PRODUCT_SAVED_LOCAL_INITIAL_BODY\n");
        // Now release AI stall and verify saved local document remains untouched
        stall_release.signal();
        let _ = wait_until(cx, Duration::from_secs(3), |cx| {
            weak.update(cx, |shell, _| {
                shell.ai.controller.phase != AiPanelPhase::Running
            })
            .unwrap_or(false)
        })
        .await;
        let p04_disk_after_release = std::fs::read_to_string(&p04_local_path).ok().as_deref()
            == Some("STALL_PRODUCT_SAVED_LOCAL_INITIAL_BODY\n");
        let _ = weak.update_in(cx, |shell, _w, cx| shell.ai_discard_latest_proposal(cx));
        let p04_ok = p04_ai_started
            && p04_server_stalled
            && p04_saved_before_release
            && p04_disk_before_release
            && p04_disk_after_release;

        // =====================================================================
        // B-03 / Item 7: P8_5_07_STALE_AND_READONLY_REFUSE (All 10 formal sub-cases)
        // =====================================================================
        // 7.1: finish_reason == "length"
        mock.set_mode(MockMode::FinishLength);
        let _ = weak.update_in(cx, |shell, w, cx| {
            shell.add_document("p07_len.txt".into(), "元本文07", w, cx);
        });
        let p07_1_length = stage_and_approve(&weak, cx, AiFeatureKind::Summarize).await
            && wait_until(cx, Duration::from_secs(3), |cx| {
                weak.update(cx, |shell, _| {
                    matches!(
                        shell.ai.controller.phase,
                        AiPanelPhase::Completed | AiPanelPhase::Failed
                    )
                })
                .unwrap_or(false)
            })
            .await
            && weak
                .update_in(cx, |shell, w, cx| {
                    shell.ai_apply_latest_proposal(w, cx);
                    let ok = active_text(shell, cx).as_deref() == Some("元本文07");
                    shell.ai_discard_latest_proposal(cx);
                    ok
                })
                .unwrap_or(false);

        // 7.2: Document edit (stale revision)
        mock.set_mode(MockMode::NormalJson("新提案07".to_owned()));
        let p07_2_doc_edit = stage_and_approve(&weak, cx, AiFeatureKind::Proofread).await
            && wait_until(cx, Duration::from_secs(3), |cx| {
                weak.update(cx, |shell, _| {
                    shell.ai.controller.phase == AiPanelPhase::Completed
                })
                .unwrap_or(false)
            })
            .await
            && weak
                .update_in(cx, |shell, w, cx| {
                    let _ = shell.editor.update(cx, |ed, _| {
                        let _ = ed.app.dispatch(
                            ed.view,
                            CommandId::SetSelection,
                            CommandArgs::Selections(vec![Selection {
                                anchor: BytePos(0),
                                head: BytePos(0),
                            }]),
                        );
                        ed.app.dispatch(
                            ed.view,
                            CommandId::ReplaceSelection,
                            CommandArgs::Text("編集_".into()),
                        )
                    });
                    shell.ai_apply_latest_proposal(w, cx);
                    let ok = active_text(shell, cx).as_deref() == Some("編集_元本文07");
                    shell.ai_discard_latest_proposal(cx);
                    ok
                })
                .unwrap_or(false);

        // 7.3: Save As (production `begin_save` to a new path)
        let p07_saveas_src = work_dir.join("p85_r1_saveas_src.txt");
        let p07_saveas_dst = work_dir.join("p85_r1_saveas_dst.txt");
        let _ = std::fs::write(&p07_saveas_src, "SAVEAS_BODY");
        let _ = weak.update_in(cx, |shell, w, cx| {
            shell.open_path_in_new_tab(p07_saveas_src.clone(), None, None, w, cx);
        });
        let p07_sa_loaded = wait_until(cx, Duration::from_secs(3), |cx| {
            weak.update(cx, |shell, cx| {
                let ed = shell.editor.read(cx);
                ed.app
                    .file_info(ed.view)
                    .ok()
                    .and_then(|i| i.path)
                    .as_deref()
                    == Some(p07_saveas_src.as_path())
            })
            .unwrap_or(false)
        })
        .await;
        mock.set_mode(MockMode::NormalJson("SAVEAS_PROPOSED".to_owned()));
        let p07_sa_done = p07_sa_loaded
            && stage_and_approve(&weak, cx, AiFeatureKind::Proofread).await
            && wait_until(cx, Duration::from_secs(3), |cx| {
                weak.update(cx, |shell, _| {
                    shell.ai.controller.phase == AiPanelPhase::Completed
                })
                .unwrap_or(false)
            })
            .await;
        let _ = weak.update_in(cx, |shell, w, cx| {
            let v = shell.editor.read(cx).view;
            shell.begin_save(v, Some(p07_saveas_dst.clone()), w, cx);
        });
        let p07_sa_saved = p07_sa_done
            && wait_until(cx, Duration::from_secs(3), |cx| {
                weak.update(cx, |shell, cx| {
                    let ed = shell.editor.read(cx);
                    ed.app
                        .file_info(ed.view)
                        .ok()
                        .and_then(|i| i.path)
                        .as_deref()
                        == Some(p07_saveas_dst.as_path())
                })
                .unwrap_or(false)
            })
            .await;
        let p07_3_save_as = p07_sa_saved
            && weak
                .update_in(cx, |shell, w, cx| {
                    shell.ai_apply_latest_proposal(w, cx);
                    let ok = active_text(shell, cx).as_deref() == Some("SAVEAS_BODY");
                    shell.ai_discard_latest_proposal(cx);
                    ok
                })
                .unwrap_or(false);

        // 7.4: SSE truncated
        mock.set_mode(MockMode::TruncatedSse);
        let _ = weak.update_in(cx, |shell, _w, cx| {
            if shell
                .ai
                .settings
                .active_profile()
                .is_some_and(|p| !p.stream)
            {
                shell.ai_toggle_profile_stream(cx);
            }
        });
        let p07_4_sse_trunc = stage_and_approve(&weak, cx, AiFeatureKind::Summarize).await
            && wait_until(cx, Duration::from_secs(3), |cx| {
                weak.update(cx, |shell, _| {
                    shell.ai.controller.phase == AiPanelPhase::Failed
                })
                .unwrap_or(false)
            })
            .await
            && weak
                .update_in(cx, |shell, w, cx| {
                    shell.ai_apply_latest_proposal(w, cx);
                    active_text(shell, cx).as_deref() == Some("SAVEAS_BODY")
                })
                .unwrap_or(false);

        // 7.5: Post-stop delta SSE
        mock.set_mode(MockMode::PostStopDeltaSse);
        let p07_5_post_stop = stage_and_approve(&weak, cx, AiFeatureKind::Summarize).await
            && wait_until(cx, Duration::from_secs(3), |cx| {
                weak.update(cx, |shell, _| {
                    shell.ai.controller.phase == AiPanelPhase::Failed
                })
                .unwrap_or(false)
            })
            .await
            && weak
                .update_in(cx, |shell, w, cx| {
                    shell.ai_apply_latest_proposal(w, cx);
                    if shell
                        .ai
                        .settings
                        .active_profile()
                        .is_some_and(|p| p.stream)
                    {
                        shell.ai_toggle_profile_stream(cx);
                    }
                    active_text(shell, cx).as_deref() == Some("SAVEAS_BODY")
                })
                .unwrap_or(false);

        // 7.6: Real finite timeout refusal
        let to_entered = BoundedGate::new();
        let to_release = BoundedGate::new();
        mock.set_mode(MockMode::StallThenJson {
            entered: to_entered.clone(),
            release: to_release.clone(),
            content: "TOO_LATE".to_owned(),
        });
        let _ = weak.update_in(cx, |shell, _w, _| {
            shell.ai.provider = Arc::new(
                OpenAiCompatProvider::new()
                    .with_test_timeout_overrides_ms(Some(500), Some(120), Some(120), Some(180)),
            );
        });
        let p07_6_timeout = stage_and_approve(&weak, cx, AiFeatureKind::Summarize).await
            && wait_until(cx, Duration::from_secs(3), |cx| {
                weak.update(cx, |shell, _| {
                    shell.ai.controller.phase == AiPanelPhase::Failed
                })
                .unwrap_or(false)
            })
            .await
            && weak
                .update_in(cx, |shell, w, cx| {
                    shell.ai_apply_latest_proposal(w, cx);
                    shell.ai.provider = Arc::new(OpenAiCompatProvider::new());
                    active_text(shell, cx).as_deref() == Some("SAVEAS_BODY")
                })
                .unwrap_or(false);
        to_release.signal();

        // 7.7 & 7.8: Diff limit reached & Diff error (missing/error diff_view)
        mock.set_mode(MockMode::NormalJson("DIFF_CHECK_PROP".to_owned()));
        let p07_7_8_base = stage_and_approve(&weak, cx, AiFeatureKind::Proofread).await
            && wait_until(cx, Duration::from_secs(3), |cx| {
                weak.update(cx, |shell, _| {
                    shell.ai.controller.phase == AiPanelPhase::Completed
                        && shell.ai.controller.latest_proposal.is_some()
                })
                .unwrap_or(false)
            })
            .await;
        let (p07_7_diff_limit, p07_8_diff_err) = if p07_7_8_base {
            weak.update_in(cx, |shell, w, cx| {
                let Some(orig) = shell.ai.controller.latest_proposal.take() else {
                    return (false, false);
                };
                let lease_lim = AiBudgetLease::acquire(AiProcessRuntime::global().runtime(), 64)
                    .expect("lease");
                let partial_rec = Arc::new(AiProposalRecord {
                    request_id: orig.request_id,
                    proposal_id: orig.proposal_id,
                    feature: orig.feature,
                    profile_id: orig.profile_id.clone(),
                    ai_enable_generation: orig.ai_enable_generation,
                    profile_generation: orig.profile_generation,
                    save_path_generation: orig.save_path_generation,
                    target_binding: orig.target_binding.clone(),
                    source_text: orig.source_text.clone(),
                    proposed_text: orig.proposed_text.clone(),
                    completed_normally: true,
                    superseded: false,
                    diff_view: Some(AiBudgeted::new(
                        AiProposalDiffView {
                            completeness: DiffCompleteness::PartialLimitReached(
                                DiffLimitReason::MemoryBudgetExceeded,
                            ),
                            added_lines: 0,
                            removed_lines: 0,
                            modified_lines: 0,
                            lines: Vec::new(),
                        },
                        lease_lim,
                    )),
                    applied: false,
                    _budget_lease: None,
                });
                shell.ai.controller.latest_proposal = Some(partial_rec);
                shell.ai_apply_latest_proposal(w, cx);
                let ok_lim = active_text(shell, cx).as_deref() == Some("SAVEAS_BODY");

                let err_rec = Arc::new(AiProposalRecord {
                    request_id: orig.request_id,
                    proposal_id: orig.proposal_id,
                    feature: orig.feature,
                    profile_id: orig.profile_id.clone(),
                    ai_enable_generation: orig.ai_enable_generation,
                    profile_generation: orig.profile_generation,
                    save_path_generation: orig.save_path_generation,
                    target_binding: orig.target_binding.clone(),
                    source_text: orig.source_text.clone(),
                    proposed_text: orig.proposed_text.clone(),
                    completed_normally: true,
                    superseded: false,
                    diff_view: None,
                    applied: false,
                    _budget_lease: None,
                });
                shell.ai.controller.latest_proposal = Some(err_rec);
                shell.ai_apply_latest_proposal(w, cx);
                let ok_err = active_text(shell, cx).as_deref() == Some("SAVEAS_BODY");
                shell.ai_discard_latest_proposal(cx);
                drop(orig);
                (ok_lim, ok_err)
            })
            .unwrap_or((false, false))
        } else {
            (false, false)
        };

        // 7.9: IME composing refusal
        let p07_9_ime = stage_and_approve(&weak, cx, AiFeatureKind::Proofread).await
            && wait_until(cx, Duration::from_secs(3), |cx| {
                weak.update(cx, |shell, _| {
                    shell.ai.controller.phase == AiPanelPhase::Completed
                })
                .unwrap_or(false)
            })
            .await
            && weak
                .update_in(cx, |shell, w, cx| {
                    let marked_ok = shell.editor.update(cx, |ed, _| {
                        ed.app.ime_set_marked(ed.view, None, "へんかん", None).is_ok()
                    });
                    shell.ai_apply_latest_proposal(w, cx);
                    let unchanged = active_text(shell, cx).as_deref() == Some("SAVEAS_BODY");
                    let _ = shell.editor.update(cx, |ed, _| ed.app.ime_cancel(ed.view));
                    shell.ai_discard_latest_proposal(cx);
                    marked_ok && unchanged
                })
                .unwrap_or(false);

        // 7.10: Read-only document refusal
        let _ = weak.update_in(cx, |shell, w, cx| {
            shell.add_document("ro_07.txt".into(), "読取り専用07", w, cx);
            shell.editor.update(cx, |ed, _| {
                let _ = ed.app.set_view_read_only(ed.view, true);
            });
        });
        let p07_10_ro = stage_and_approve(&weak, cx, AiFeatureKind::Proofread).await
            && wait_until(cx, Duration::from_secs(3), |cx| {
                weak.update(cx, |shell, _| {
                    shell.ai.controller.phase == AiPanelPhase::Completed
                })
                .unwrap_or(false)
            })
            .await
            && weak
                .update_in(cx, |shell, w, cx| {
                    shell.ai_apply_latest_proposal(w, cx);
                    let ok = active_text(shell, cx).as_deref() == Some("読取り専用07");
                    shell.ai_discard_latest_proposal(cx);
                    ok
                })
                .unwrap_or(false);

        let p07_ok = p07_1_length
            && p07_2_doc_edit
            && p07_3_save_as
            && p07_4_sse_trunc
            && p07_5_post_stop
            && p07_6_timeout
            && p07_7_diff_limit
            && p07_8_diff_err
            && p07_9_ime
            && p07_10_ro;

        // =====================================================================
        // B-04 / Item 8: P8_5_08_CANCEL_AND_TIMEOUT (30 active cancel samples p95 + real timeout)
        // =====================================================================
        let _ = weak.update_in(cx, |shell, w, cx| {
            shell.add_document("cancel_p95.txt".into(), "取消計測用本文", w, cx);
        });
        let mut cancel_us_samples: Vec<u128> = Vec::with_capacity(30);
        let mut cancel_all_discarded = true;
        for _ in 0..30 {
            let ent = BoundedGate::new();
            let rel = BoundedGate::new();
            mock.set_mode(MockMode::StallThenJson {
                entered: ent.clone(),
                release: rel.clone(),
                content: "DELAYED_AFTER_CANCEL".to_owned(),
            });
            let started = stage_and_approve(&weak, cx, AiFeatureKind::Summarize).await;
            let reached = {
                let g = ent.clone();
                cx.background_executor()
                    .spawn(async move { g.wait_timeout(Duration::from_secs(3)) })
                    .await
            };
            if !(started && reached) {
                rel.signal();
                cancel_all_discarded = false;
                break;
            }
            let elapsed_us = weak
                .update_in(cx, |shell, _w, cx| {
                    let is_running = shell.ai.controller.phase == AiPanelPhase::Running
                        && shell.ai.controller.active_request_id.is_some();
                    let t0 = Instant::now();
                    shell.ai_cancel_active(cx);
                    let us = t0.elapsed().as_micros();
                    if is_running { Some(us) } else { None }
                })
                .ok()
                .flatten();
            rel.signal();
            let _ = wait_until(cx, Duration::from_secs(2), |_| {
                AiProcessRuntime::global().tracked_worker_count() == 0
            })
            .await;
            let not_revived = weak
                .update(cx, |shell, _| {
                    shell
                        .ai
                        .controller
                        .latest_proposal
                        .as_ref()
                        .is_none_or(|p| p.proposed_text.as_str() != "DELAYED_AFTER_CANCEL")
                })
                .unwrap_or(false);
            if let Some(us) = elapsed_us {
                cancel_us_samples.push(us);
            }
            if !not_revived {
                cancel_all_discarded = false;
            }
        }
        let mut sorted_us = cancel_us_samples.clone();
        sorted_us.sort_unstable();
        let n_samples = sorted_us.len();
        let min_us = sorted_us.first().copied().unwrap_or(u128::MAX);
        let med_us = sorted_us.get(n_samples / 2).copied().unwrap_or(u128::MAX);
        // Nearest-rank method: ceil(0.95 * N) - 1 (for N=30, index 28 = 29th value)
        let p95_idx = ((n_samples * 95).div_ceil(100)).saturating_sub(1);
        let p95_us = sorted_us.get(p95_idx).copied().unwrap_or(u128::MAX);
        let max_us = sorted_us.last().copied().unwrap_or(u128::MAX);
        let p95_ok = n_samples >= 30 && p95_us <= 100_000;

        // Real finite timeout + delayed response discard + 0 auto-retry + 0 B release
        let to2_ent = BoundedGate::new();
        let to2_rel = BoundedGate::new();
        let before_to2_hits = mock.chat_count();
        mock.set_mode(MockMode::StallThenJson {
            entered: to2_ent.clone(),
            release: to2_rel.clone(),
            content: "DELAYED_AFTER_TIMEOUT".to_owned(),
        });
        let _ = weak.update_in(cx, |shell, _w, _| {
            shell.ai.provider = Arc::new(
                OpenAiCompatProvider::new()
                    .with_test_timeout_overrides_ms(Some(500), Some(120), Some(120), Some(180)),
            );
        });
        let to2_started = stage_and_approve(&weak, cx, AiFeatureKind::Summarize).await;
        let to2_failed = to2_started
            && wait_until(cx, Duration::from_secs(3), |cx| {
                weak.update(cx, |shell, _| {
                    shell.ai.controller.phase == AiPanelPhase::Failed
                })
                .unwrap_or(false)
            })
            .await;
        to2_rel.signal();
        let _ = wait_until(cx, Duration::from_secs(2), |_| {
            AiProcessRuntime::global().tracked_worker_count() == 0
        })
        .await;
        let to2_clean = weak
            .update_in(cx, |shell, _w, cx| {
                shell.ai.provider = Arc::new(OpenAiCompatProvider::new());
                active_text(shell, cx).as_deref() == Some("取消計測用本文")
                    && mock.chat_count() == before_to2_hits + 1
                    && shell
                        .ai
                        .controller
                        .latest_proposal
                        .as_ref()
                        .is_none_or(|p| p.proposed_text.as_str() != "DELAYED_AFTER_TIMEOUT")
            })
            .unwrap_or(false);
        let p08_ok = p95_ok && cancel_all_discarded && to2_failed && to2_clean;

        // =====================================================================
        // B-05 / Item 9: P8_5_09_TAB_CLOSE_AND_AI_OFF (3 independent IN-FLIGHT cases)
        // =====================================================================
        // 9.1: In-flight target tab close via production `close_tab`
        let _ = weak.update_in(cx, |shell, w, cx| {
            shell.add_document("other_keep.txt".into(), "他文書保全", w, cx);
            shell.add_document("inflight_close.txt".into(), "進行中タブ閉鎖対象", w, cx);
        });
        let c91_ent = BoundedGate::new();
        let c91_rel = BoundedGate::new();
        let c91_hits_before = mock.chat_count();
        mock.set_mode(MockMode::StallThenJson {
            entered: c91_ent.clone(),
            release: c91_rel.clone(),
            content: "REVIVED_AFTER_CLOSE".to_owned(),
        });
        let c91_started = stage_and_approve(&weak, cx, AiFeatureKind::Summarize).await;
        let c91_stalled = {
            let g = c91_ent.clone();
            cx.background_executor()
                .spawn(async move { g.wait_timeout(Duration::from_secs(3)) })
                .await
        };
        let c91_closed = c91_started
            && c91_stalled
            && weak
                .update_in(cx, |shell, w, cx| {
                    let cur_view = shell.editor.read(cx).view;
                    if let Some(active_idx) = shell.tabs.iter().position(|t| t.view == cur_view) {
                        shell.close_tab(active_idx, w, cx);
                    }
                    shell.ai.controller.active_request_id.is_none()
                })
                .unwrap_or(false);
        c91_rel.signal();
        let _ = wait_until(cx, Duration::from_secs(2), |_| {
            AiProcessRuntime::global().tracked_worker_count() == 0
        })
        .await;
        let p09_1_tab_close = c91_closed
            && weak
                .update(cx, |shell, _| {
                    mock.chat_count() == c91_hits_before + 1
                        && shell
                            .ai
                            .controller
                            .latest_proposal
                            .as_ref()
                            .is_none_or(|p| p.proposed_text.as_str() != "REVIVED_AFTER_CLOSE")
                })
                .unwrap_or(false);

        // 9.2: In-flight profile change via production `ai_save_profile_edits`
        let c92_ent = BoundedGate::new();
        let c92_rel = BoundedGate::new();
        let c92_hits_before = mock.chat_count();
        mock.set_mode(MockMode::StallThenJson {
            entered: c92_ent.clone(),
            release: c92_rel.clone(),
            content: "REVIVED_AFTER_PROF".to_owned(),
        });
        let c92_started = stage_and_approve(&weak, cx, AiFeatureKind::Summarize).await;
        let c92_stalled = {
            let g = c92_ent.clone();
            cx.background_executor()
                .spawn(async move { g.wait_timeout(Duration::from_secs(3)) })
                .await
        };
        let c92_changed = c92_started
            && c92_stalled
            && weak
                .update_in(cx, |shell, _w, cx| {
                    shell
                        .ai
                        .model_input
                        .update(cx, |i, cx| i.set_text("mock-local-2", cx));
                    shell.ai_save_profile_edits(cx);
                    shell.ai.controller.active_request_id.is_none()
                })
                .unwrap_or(false);
        c92_rel.signal();
        let _ = wait_until(cx, Duration::from_secs(2), |_| {
            AiProcessRuntime::global().tracked_worker_count() == 0
        })
        .await;
        let p09_2_prof = c92_changed
            && weak
                .update(cx, |shell, _| {
                    mock.chat_count() == c92_hits_before + 1
                        && shell.ai.controller.latest_proposal.is_none()
                })
                .unwrap_or(false);

        // 9.3: In-flight AI OFF via production `ai_toggle_enabled(false)`
        let c93_ent = BoundedGate::new();
        let c93_rel = BoundedGate::new();
        let c93_hits_before = mock.chat_count();
        mock.set_mode(MockMode::StallThenJson {
            entered: c93_ent.clone(),
            release: c93_rel.clone(),
            content: "REVIVED_AFTER_OFF".to_owned(),
        });
        let c93_started = stage_and_approve(&weak, cx, AiFeatureKind::Summarize).await;
        let c93_stalled = {
            let g = c93_ent.clone();
            cx.background_executor()
                .spawn(async move { g.wait_timeout(Duration::from_secs(3)) })
                .await
        };
        let c93_off = c93_started
            && c93_stalled
            && weak
                .update_in(cx, |shell, w, cx| {
                    shell.ai_toggle_enabled(false, w, cx);
                    !shell.ai.settings.enabled
                        && !shell.ai.controller.panel_open
                        && shell.ai.controller.active_request_id.is_none()
                })
                .unwrap_or(false);
        // While stalled worker is still alive, its reservation remains tracked; after release it drops to 0.
        c93_rel.signal();
        let _ = wait_until(cx, Duration::from_secs(2), |_| {
            AiProcessRuntime::global().tracked_worker_count() == 0
        })
        .await;
        let c93_settled = wait_until(cx, Duration::from_secs(2), |_| {
            let rt = AiProcessRuntime::global().runtime().lock().unwrap();
            AiProcessRuntime::global().tracked_worker_count() == 0
                && rt.dynamic_reserved_bytes() == 0
        })
        .await;
        let p09_3_ai_off = c93_off
            && c93_settled
            && weak
                .update(cx, |shell, _| {
                    mock.chat_count() == c93_hits_before + 1
                        && shell.ai.controller.latest_proposal.is_none()
                        && AiProcessRuntime::global()
                            .runtime()
                            .lock()
                            .unwrap()
                            .dynamic_reserved_bytes()
                            == 0
                })
                .unwrap_or(false);
        let p09_ok = p09_1_tab_close && p09_2_prof && p09_3_ai_off;

        // Re-enable AI for remaining tests
        let _ = weak.update_in(cx, |shell, w, cx| {
            shell.ai_toggle_enabled(true, w, cx);
        });

        // =====================================================================
        // B-07 / Item 10: P8_5_10_PARTIAL_AND_ERROR_SAFETY (7 error modes x 8 invariants)
        // =====================================================================
        let p10_path = work_dir.join("p85_r1_err_doc.txt");
        let _ = std::fs::write(&p10_path, "DISK_SAVED_BASE\n");
        let _ = weak.update_in(cx, |shell, w, cx| {
            shell.open_path_in_new_tab(p10_path.clone(), None, None, w, cx);
        });
        let p10_loaded = wait_until(cx, Duration::from_secs(3), |cx| {
            weak.update(cx, |shell, cx| {
                let ed = shell.editor.read(cx);
                ed.app
                    .file_info(ed.view)
                    .ok()
                    .and_then(|i| i.path)
                    .as_deref()
                    == Some(p10_path.as_path())
            })
            .unwrap_or(false)
        })
        .await;
        // Create real non-empty Undo history on top of the saved file
        let _ = weak.update_in(cx, |shell, _w, cx| {
            let _ = shell.editor.update(cx, |ed, _| {
                let _ = ed.app.dispatch(
                    ed.view,
                    CommandId::SetSelection,
                    CommandArgs::Selections(vec![Selection {
                        anchor: BytePos(0),
                        head: BytePos(0),
                    }]),
                );
                ed.app.dispatch(
                    ed.view,
                    CommandId::ReplaceSelection,
                    CommandArgs::Text("UNDOABLE_EDIT_".into()),
                )
            });
        });
        let mut p10_sub = Vec::new();
        for (label, err_mode, use_stream) in [
            ("sse_trunc", MockMode::TruncatedSse, true),
            ("oversized", MockMode::OversizedJson, false),
            ("gzip", MockMode::GzipRejected, false),
            ("http_429", MockMode::StatusError(429), false),
            ("http_401", MockMode::StatusError(401), false),
            ("invalid_json", MockMode::InvalidJson, false),
            ("tool_calls", MockMode::ToolCalls, false),
        ] {
            let before_hits = mock.chat_count();
            let before_disk = std::fs::read(&p10_path).unwrap_or_default();
            let before_rec = snapshot_dir_entries(&data_dir);
            let before_state = weak
                .update(cx, |shell, cx| {
                    let txt = active_text(shell, cx).unwrap_or_default();
                    let _ = select_range(shell, 0, txt.len(), cx);
                    let ed = shell.editor.read(cx);
                    let vs = ed.app.view_state(ed.view).ok()?;
                    let sels: Vec<(usize, usize)> = vs
                        .selections
                        .iter()
                        .map(|s| (s.anchor.0, s.head.0))
                        .collect();
                    Some((
                        txt,
                        vs.dirty,
                        vs.save,
                        vs.document.as_u64(),
                        ed.view.as_u64(),
                        sels,
                    ))
                })
                .ok()
                .flatten();

            mock.set_mode(err_mode);
            let _ = weak.update_in(cx, |shell, _w, cx| {
                if shell
                    .ai
                    .settings
                    .active_profile()
                    .is_some_and(|p| p.stream != use_stream)
                {
                    shell.ai_toggle_profile_stream(cx);
                }
            });
            let started = stage_and_approve(&weak, cx, AiFeatureKind::Summarize).await;
            let settled = started
                && wait_until(cx, Duration::from_secs(3), |cx| {
                    weak.update(cx, |shell, _| {
                        shell.ai.controller.phase == AiPanelPhase::Failed
                    })
                    .unwrap_or(false)
                })
                .await;
            let after_disk = std::fs::read(&p10_path).unwrap_or_default();
            let after_rec = snapshot_dir_entries(&data_dir);
            let after_ok = weak
                .update_in(cx, |shell, _w, cx| {
                    let txt = active_text(shell, cx).unwrap_or_default();
                    let ed = shell.editor.read(cx);
                    let Ok(vs) = ed.app.view_state(ed.view) else {
                        return false;
                    };
                    let sels: Vec<(usize, usize)> = vs
                        .selections
                        .iter()
                        .map(|s| (s.anchor.0, s.head.0))
                        .collect();
                    let state_same = before_state.as_ref()
                        == Some(&(
                            txt.clone(),
                            vs.dirty,
                            vs.save,
                            vs.document.as_u64(),
                            ed.view.as_u64(),
                            sels,
                        ));
                    // Verify existing Undo/Redo history is completely intact
                    let _ = shell.editor.update(cx, |ed, _| {
                        ed.app.dispatch(ed.view, CommandId::Undo, CommandArgs::None)
                    });
                    let undone_ok =
                        active_text(shell, cx).as_deref() == Some("DISK_SAVED_BASE\n");
                    let _ = shell.editor.update(cx, |ed, _| {
                        ed.app.dispatch(ed.view, CommandId::Redo, CommandArgs::None)
                    });
                    let redone_ok = active_text(shell, cx).as_deref() == Some(txt.as_str());
                    state_same && undone_ok && redone_ok
                })
                .unwrap_or(false);
            let ok = p10_loaded
                && settled
                && after_ok
                && before_disk == after_disk
                && before_rec == after_rec
                && mock.chat_count() == before_hits + 1;
            p10_sub.push(format!("{label}:{}", status(ok)));
        }
        let _ = weak.update_in(cx, |shell, _w, cx| {
            if shell
                .ai
                .settings
                .active_profile()
                .is_some_and(|p| p.stream)
            {
                shell.ai_toggle_profile_stream(cx);
            }
        });
        let p10_ok = p10_sub.iter().all(|s| s.ends_with(":PASS"));

        // =====================================================================
        // Work C: All 8 AI Text-Processing Features individually
        // =====================================================================
        let all_features = [
            (AiFeatureKind::Summarize, "要約結果R1", ""),
            (AiFeatureKind::Translate, "Translated R1", ""),
            (AiFeatureKind::Proofread, "校正結果R1", ""),
            (AiFeatureKind::Rewrite, "書換結果R1", ""),
            (AiFeatureKind::FormatMarkdown, "# 整形R1\n", ""),
            (AiFeatureKind::GenerateOutline, "- 構成R1\n", ""),
            (AiFeatureKind::ExplainCodeOrConfig, "説明結果R1", ""),
            (AiFeatureKind::CustomInstruction, "任意指示R1", "簡潔に"),
        ];
        let mut feat_results = Vec::with_capacity(8);
        for (idx, (feat, expected_out, custom_instr)) in all_features.iter().enumerate() {
            mock.set_mode(MockMode::NormalJson((*expected_out).to_owned()));
            let initial_txt = format!("機能{}テスト日本語🍁", idx + 1);
            let _ = weak.update_in(cx, |shell, w, cx| {
                shell.add_document(format!("feat_r1_{}.txt", idx + 1).into(), &initial_txt, w, cx);
                shell
                    .ai
                    .instruction_input
                    .update(cx, |i, cx| i.set_text(custom_instr, cx));
                shell.ai.controller.options.scope = AiInputScope::Selection;
                select_range(shell, 0, initial_txt.len(), cx);
            });
            let ok_run = stage_and_approve(&weak, cx, *feat).await
                && wait_until(cx, Duration::from_secs(3), |cx| {
                    weak.update(cx, |shell, _| {
                        shell.ai.controller.phase == AiPanelPhase::Completed
                    })
                    .unwrap_or(false)
                })
                .await;
            let ok_apply = ok_run
                && weak
                    .update_in(cx, |shell, w, cx| {
                        shell.ai_apply_latest_proposal(w, cx);
                        let applied = active_text(shell, cx).as_deref() == Some(*expected_out);
                        let _ = shell.editor.update(cx, |ed, _| {
                            ed.app.dispatch(ed.view, CommandId::Undo, CommandArgs::None)
                        });
                        let undone =
                            active_text(shell, cx).as_deref() == Some(initial_txt.as_str());
                        let _ = shell.editor.update(cx, |ed, _| {
                            ed.app.dispatch(ed.view, CommandId::Redo, CommandArgs::None)
                        });
                        let redone = active_text(shell, cx).as_deref() == Some(*expected_out);
                        shell.ai_discard_latest_proposal(cx);
                        applied && undone && redone
                    })
                    .unwrap_or(false);
            feat_results.push(ok_apply);
        }

        // =====================================================================
        // B-06 / Item 12: P8_5_12_I18N_AND_THREE_THEMES (6 independent combinations)
        //   Design Sakura/Classic/Dark <-> Implementation Theme::{Sakura, Light, Dark}
        // =====================================================================
        let combos = [
            (Language::Japanese, Theme::Sakura, "ja_sakura"),
            (Language::Japanese, Theme::Light, "ja_classic_light"),
            (Language::Japanese, Theme::Dark, "ja_dark"),
            (Language::English, Theme::Sakura, "en_sakura"),
            (Language::English, Theme::Light, "en_classic_light"),
            (Language::English, Theme::Dark, "en_dark"),
        ];
        let mut combo_results = Vec::new();
        let mut distinct_bgs = std::collections::BTreeSet::new();
        for (lang, theme, tag) in combos {
            let applied = weak
                .update_in(cx, |shell, w, cx| {
                    shell.language = lang;
                    shell.theme = theme;
                    shell.ai.controller.panel_open = true;
                    shell.apply_style(w, cx);
                    cx.notify();
                    let pal = shell.sync_palette();
                    let bg_key = format!(
                        "{:.3},{:.3},{:.3}|{:.3},{:.3},{:.3}|{:.3},{:.3},{:.3}",
                        pal.paper.h,
                        pal.paper.s,
                        pal.paper.l,
                        pal.chrome.h,
                        pal.chrome.s,
                        pal.chrome.l,
                        pal.tokens.accent.h,
                        pal.tokens.accent.s,
                        pal.tokens.accent.l,
                    );
                    let expected_title = match lang {
                        Language::Japanese => "AI アシスタント（任意）",
                        Language::English => "AI Assistant (Optional)",
                    };
                    let actual_title = shell.t("AI アシスタント（任意）", "AI Assistant (Optional)");
                    (
                        shell.language == lang
                            && shell.theme == theme
                            && shell.ai.controller.panel_open
                            && actual_title == expected_title,
                        bg_key,
                    )
                })
                .unwrap_or((false, String::new()));
            cx.background_executor()
                .timer(Duration::from_millis(180))
                .await;
            if applied.0 {
                distinct_bgs.insert(applied.1);
            }
            combo_results.push(format!("{tag}:{}", status(applied.0)));
        }
        // Must have distinct palettes across all 3 themes and all 6 combos PASS
        let p12_ok = distinct_bgs.len() == 3 && combo_results.iter().all(|s| s.ends_with(":PASS"));

        // =====================================================================
        // R2-02 / Item 11: P8_5_11_FINAL_ZERO_CHARGE_AND_BUDGET + SyncRuntime(16 MiB) / MountRuntime(4 MiB) isolation
        // =====================================================================
        // Hold active reservations in SyncRuntime and MountRuntime (local isolated paths only),
        // run an AI request -> proposal -> cancel -> AI OFF, and verify 0 interference.
        let r2_sync_dir = work_dir.join("r2_sync_isolated");
        let _ = std::fs::create_dir_all(&r2_sync_dir);
        let r2_mount_doc = work_dir.join("r2_mount_isolated.txt");
        let _ = std::fs::write(&r2_mount_doc, "local");
        let rt_before = weak
            .update_in(cx, |shell, _w, _| {
                let sync_out = shell.sync.submit_root_registration(
                    &r2_sync_dir,
                    Some("R2SyncIsolated"),
                    SyncService::ICloudDrive,
                );
                let mount_out = shell.mount_runtime.submit_probe(
                    r2_mount_doc.clone(),
                    None,
                    true,
                    Instant::now(),
                );
                let sync_started = matches!(sync_out, SubmitOutcome::Started(_));
                let mount_started = matches!(mount_out, MountSubmitOutcome::Started(_));
                (
                    sync_started,
                    mount_started,
                    shell.sync.reserved_bytes(),
                    shell.sync.base_bytes(),
                    shell.sync.root_generation(),
                    shell.mount_runtime.reserved_bytes(),
                    shell.mount_runtime.request_charge_bytes(),
                    shell.mount_runtime.generation(),
                )
            })
            .unwrap_or((false, false, 0, 0, 0, 0, 0, 0));

        // Execute AI request -> completion -> second AI request -> cancel while Sync/Mount hold reservations
        mock.set_mode(MockMode::NormalJson("非干渉確認応答".to_owned()));
        let rt_ai_run1 = stage_and_approve(&weak, cx, AiFeatureKind::Summarize).await
            && wait_until(cx, Duration::from_secs(3), |cx| {
                weak.update(cx, |shell, _| {
                    shell.ai.controller.phase == AiPanelPhase::Completed
                })
                .unwrap_or(false)
            })
            .await;
        let rt_cancel_ent = BoundedGate::new();
        let rt_cancel_rel = BoundedGate::new();
        mock.set_mode(MockMode::StallThenJson {
            entered: rt_cancel_ent.clone(),
            release: rt_cancel_rel.clone(),
            content: "CANCELLED_ISOLATION".to_owned(),
        });
        let rt_ai_run2 = rt_ai_run1 && stage_and_approve(&weak, cx, AiFeatureKind::Rewrite).await;
        let rt_cancel_stalled = rt_ai_run2
            && {
                let g = rt_cancel_ent.clone();
                cx.background_executor()
                    .spawn(async move { g.wait_timeout(Duration::from_secs(3)) })
                    .await
            };
        let _ = weak.update_in(cx, |shell, w, cx| {
            shell.ai_cancel_active(cx);
            shell.ai_discard_latest_proposal(cx);
            shell.ai_toggle_enabled(false, w, cx);
        });
        rt_cancel_rel.signal();
        let _ = wait_until(cx, Duration::from_secs(2), |_| {
            let rt = AiProcessRuntime::global().runtime().lock().unwrap();
            AiProcessRuntime::global().tracked_worker_count() == 0
                && rt.ui_reserved_bytes() == 0
                && rt.dynamic_reserved_bytes() == 0
        })
        .await;
        let shutdown_rep = AiProcessRuntime::global().shutdown_with_timeout(Duration::from_secs(3));
        let (peak_bytes, ui_bytes, dyn_bytes) = {
            let rt = AiProcessRuntime::global().runtime().lock().unwrap();
            (
                rt.peak_reserved_bytes(),
                rt.ui_reserved_bytes(),
                rt.dynamic_reserved_bytes(),
            )
        };
        let rt_after = weak
            .update(cx, |shell, _| {
                (
                    shell.sync.reserved_bytes(),
                    shell.sync.root_generation(),
                    shell.mount_runtime.reserved_bytes(),
                    shell.mount_runtime.request_charge_bytes(),
                    shell.mount_runtime.generation(),
                )
            })
            .unwrap_or((0, 0, 0, 0, 0));
        let p11_runtime_isolation = rt_before.0
            && rt_before.1
            && rt_before.2 > rt_before.3
            && rt_before.2 <= SYNC_MAX_MANAGEMENT_BYTES
            && rt_before.6 > 0
            && rt_before.5 <= MOUNT_MAX_MANAGEMENT_BYTES
            && rt_ai_run2
            && rt_cancel_stalled
            && rt_after.0 == rt_before.2
            && rt_after.1 == rt_before.4
            && rt_after.2 == rt_before.5
            && rt_after.3 == rt_before.6
            && rt_after.4 == rt_before.7;
        let p11_ok = shutdown_rep.all_finished()
            && peak_bytes <= AI_RUNTIME_MAX_BUDGET_BYTES
            && ui_bytes == 0
            && dyn_bytes == 0
            && p11_runtime_isolation;

        let all_feats_ok = feat_results.iter().all(|&v| v);
        let cancel_raw_csv: String = cancel_us_samples
            .iter()
            .map(u128::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let report = format!(
            "P8_5_01_AI_OFF_NORMAL_USE={}\n\
P8_5_02_EXPLICIT_CONSENT_SEND={}\n\
P8_5_03_STREAMING_DISPLAY={}\n\
P8_5_04_AI_STALL_LOCAL_SAVE_COMPLETE={}\n\
P8_5_05_PROPOSAL_AND_DIFF={}\n\
P8_5_06_APPLY_UNDO_REDO_ENCODING={}\n\
P8_5_07_STALE_AND_READONLY_REFUSE={}\n\
P8_5_08_CANCEL_AND_TIMEOUT={}\n\
P8_5_09_TAB_CLOSE_AND_AI_OFF={}\n\
P8_5_10_PARTIAL_AND_ERROR_SAFETY={}\n\
P8_5_11_FINAL_ZERO_CHARGE_AND_BUDGET={}\n\
P8_5_12_I18N_AND_THREE_THEMES={}\n\
P8_5_MODELS_FETCH_ZERO_BODY={}\n\
P8_5_02_DETAIL=zero_pre:{},content_inval:{},endpoint_inval:{},model_inval:{},cred_inval:{},double_submit:{},body_sha256_exact:{}\n\
P8_5_03_DETAIL=s1:{},s1_refuse:{},s2:{},s3:{}\n\
P8_5_05_DETAIL=src_prop_exact:{},diff_complete:{},hunk_lines_exact_2:{},discard_zero:{}\n\
P8_5_06_DETAIL={}\n\
P8_5_07_DETAIL=length:{},doc_edit:{},save_as:{},sse_trunc:{},post_stop:{},timeout:{},diff_limit:{},diff_err:{},ime:{},ro:{}\n\
P8_5_08_CANCEL_SAMPLES={n_samples}\n\
P8_5_08_CANCEL_US_MIN={min_us}\n\
P8_5_08_CANCEL_US_MEDIAN={med_us}\n\
P8_5_08_CANCEL_US_P95={p95_us}\n\
P8_5_08_CANCEL_US_MAX={max_us}\n\
P8_5_08_CANCEL_RAW_US={cancel_raw_csv}\n\
P8_5_08_TIMEOUT_DISCARD={}\n\
P8_5_09_DETAIL=tab_close:{},prof_change:{},ai_off:{}\n\
P8_5_10_DETAIL={}\n\
P8_5_12_DETAIL={}\n\
P8_5_FEAT_01_SUMMARIZE={}\n\
P8_5_FEAT_02_TRANSLATE={}\n\
P8_5_FEAT_03_PROOFREAD={}\n\
P8_5_FEAT_04_REWRITE={}\n\
P8_5_FEAT_05_FORMAT_MARKDOWN={}\n\
P8_5_FEAT_06_OUTLINE_DRAFT={}\n\
P8_5_FEAT_07_EXPLAIN_CODE={}\n\
P8_5_FEAT_08_CUSTOM_INSTRUCTION={}\n\
P8_5_PEAK_RESERVED_BYTES={peak_bytes}\n\
P8_5_FINAL_UI_RESERVED_BYTES={ui_bytes}\n\
P8_5_FINAL_DYNAMIC_RESERVED_BYTES={dyn_bytes}\n\
P8_5_11_RUNTIME_ISOLATION={} (sync_reserved={}B<={}B, mount_reserved={}B<={}B, mount_req_charge={}B)\n\
",
            status(p01_ok),
            status(p02_ok),
            status(p03_ok),
            status(p04_ok),
            status(p05_ok),
            status(p06_ok),
            status(p07_ok),
            status(p08_ok),
            status(p09_ok),
            status(p10_ok),
            status(p11_ok),
            status(p12_ok),
            status(models_ok),
            status(zero_before_approve),
            status(invalidated_on_content),
            status(invalidated_on_endpoint),
            status(invalidated_on_model),
            status(invalidated_on_cred),
            status(double_submit_ok),
            status(body_sha256_exact_ok),
            status(s1_gui_ok),
            status(s1_apply_refused),
            status(s2_gui_ok),
            status(s3_done_ok),
            status(v02_src_prop_ok),
            status(v02_diff_complete),
            status(v02_lines_exact),
            status(v02_discard_zero),
            p06_detail.join(","),
            status(p07_1_length),
            status(p07_2_doc_edit),
            status(p07_3_save_as),
            status(p07_4_sse_trunc),
            status(p07_5_post_stop),
            status(p07_6_timeout),
            status(p07_7_diff_limit),
            status(p07_8_diff_err),
            status(p07_9_ime),
            status(p07_10_ro),
            status(to2_failed && to2_clean),
            status(p09_1_tab_close),
            status(p09_2_prof),
            status(p09_3_ai_off),
            p10_sub.join(","),
            combo_results.join(","),
            status(feat_results[0]),
            status(feat_results[1]),
            status(feat_results[2]),
            status(feat_results[3]),
            status(feat_results[4]),
            status(feat_results[5]),
            status(feat_results[6]),
            status(feat_results[7]),
            status(p11_runtime_isolation),
            rt_after.0,
            SYNC_MAX_MANAGEMENT_BYTES,
            rt_after.2,
            MOUNT_MAX_MANAGEMENT_BYTES,
            rt_after.3,
        );
        let _ = std::fs::write(&state_path, report);
        let all_ok = p01_ok
            && p02_ok
            && p03_ok
            && p04_ok
            && p05_ok
            && p06_ok
            && p07_ok
            && p08_ok
            && p09_ok
            && p10_ok
            && p11_ok
            && p12_ok
            && models_ok
            && all_feats_ok;
        let _ = cx.update(|_, cx| cx.quit());
        if !all_ok {
            std::process::exit(1);
        }
    })
    .detach();
}

/// True when `text` stands in any file below `dir`, as UTF-8 or UTF-16.
fn any_file_holds(dir: &Path, text: &str) -> bool {
    let wide: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let has = |bytes: &[u8], part: &[u8]| bytes.windows(part.len()).any(|w| w == part);
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().any(|e| {
            let path = e.path();
            if path.is_dir() {
                return any_file_holds(&path, text);
            }
            std::fs::read(&path).is_ok_and(|b| has(&b, text.as_bytes()) || has(&b, &wide))
        })
    })
}

/// Phase 9-3 (`--p9-3-verify`): an API key from the panel to the request and out again. On
/// Windows it goes through the real Credential Manager under a service name of this run alone;
/// on macOS through the store in memory (the Keychain of the user is never touched).
pub(super) fn run_credentials(state_path: PathBuf, window: &mut Window, cx: &mut Context<Shell>) {
    let work = state_path.parent().map(Path::to_path_buf).expect("checked");
    cx.spawn_in(window, async move |weak, cx| {
        let mock = MockAiServer::start();
        #[cfg(windows)]
        let store: Arc<dyn CredentialStore> = Arc::new(
            crate::ai_credentials::WindowsCredentialStore::with_service_name(format!(
                "momiji-editor.test.scene.{}",
                std::process::id()
            )),
        );
        #[cfg(not(windows))]
        let store: Arc<dyn CredentialStore> = Arc::new(InMemoryCredentialStore::new());
        let (one, two) = ("synthetic-key-one-1111", "synthetic-key-two-2222");
        let mut lines: Vec<String> = Vec::new();
        let mut pass = true;
        let mut check = |name: &str, ok: bool, info: String| {
            pass &= ok;
            lines.push(format!(
                "P9_3_{name}={} {info}",
                if ok { "PASS" } else { "FAIL" }
            ));
        };
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        let base_url = mock.base_url();
        let id = weak
            .update_in(cx, |s, w, cx| {
                s.ai.cred_store = Arc::clone(&store);
                s.ai_toggle_enabled(true, w, cx);
                s.ai.base_url_input
                    .update(cx, |i, cx| i.set_text(&base_url, cx));
                s.ai.model_input
                    .update(cx, |i, cx| i.set_text("mock-local-1", cx));
                s.ai_save_profile_edits(cx);
                if s.ai.settings.active_profile().is_some_and(|p| p.stream) {
                    s.ai_toggle_profile_stream(cx);
                }
                s.ai_toggle_profile_auth(cx); // Off by default: no key is sent then.
                s.add_document("key.txt".into(), "合成の本文\n", w, cx);
                let profile = s.ai.settings.active_profile();
                profile.filter(|p| p.use_auth).map(|p| p.id.clone())
            })
            .ok()
            .flatten()
            .unwrap_or_default();
        // The test item goes also when this scene ends early.
        struct Remove(Arc<dyn CredentialStore>, String);
        impl Drop for Remove {
            fn drop(&mut self) {
                let _ = self.0.delete_secret(&self.1);
            }
        }
        let remove = Remove(Arc::clone(&store), id.clone());
        let stored = |id: &str| {
            store
                .get_secret(id)
                .ok()
                .flatten()
                .map(|v| v.expose_secret().to_owned())
        };
        let save = |s: &mut Shell, key: &str, cx: &mut Context<Shell>| {
            s.ai.api_key_input.update(cx, |i, cx| i.set_text(key, cx));
            s.ai_save_api_key(cx);
            let empty = s.ai.api_key_input.read(cx).text().is_empty();
            let notice = s
                .notice
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_default();
            (empty, notice)
        };

        let shown = weak
            .update_in(cx, |s, _, cx| save(s, one, cx))
            .unwrap_or_default();
        check(
            "K1_KEY_SAVED_FROM_THE_PANEL",
            shown.0 && shown.1.contains("登録しました") && stored(&id).as_deref() == Some(one),
            format!("field_emptied={} profile={}", shown.0, !id.is_empty()),
        );

        let mut sent = Vec::new();
        for step in 0..3 {
            if step == 1 {
                let _ = weak.update_in(cx, |s, _, cx| save(s, two, cx));
            }
            if step == 2 {
                let _ = weak.update_in(cx, |s, _, cx| s.ai_delete_api_key(cx));
            }
            let before = mock.chat_count();
            let approved = stage_and_approve(&weak, cx, AiFeatureKind::Summarize).await;
            let done = wait_until(cx, Duration::from_secs(5), |cx| {
                weak.update(cx, |s, _| s.ai.controller.phase == AiPanelPhase::Completed)
                    .unwrap_or(false)
            })
            .await;
            let auth = mock.last_chat_auth.lock().unwrap().clone();
            sent.push((approved && done && mock.chat_count() == before + 1, auth));
        }
        let bearer = |k: &str| Some(format!("Bearer {k}"));
        check(
            "K2_KEY_REACHES_THE_REQUEST",
            sent[0] == (true, bearer(one)),
            String::new(),
        );
        check(
            "K3_REPLACED_KEY_IS_USED",
            sent[1] == (true, bearer(two)),
            String::new(),
        );
        check(
            "K4_DELETED_KEY_IS_GONE",
            sent[2] == (true, None) && stored(&id).is_none(),
            format!("sent={}", sent[2].0),
        );

        // A new key ends an approval that waits.
        let _ = weak.update_in(cx, |s, w, cx| {
            select_all(s, cx);
            s.ai_open_feature(AiFeatureKind::Summarize, w, cx);
        });
        let waits = wait_until(cx, Duration::from_secs(3), |cx| {
            weak.update(cx, |s, _| s.ai.controller.pending_approval.is_some())
                .unwrap_or(false)
        })
        .await;
        let before = mock.chat_count();
        let ended = weak
            .update_in(cx, |s, w, cx| {
                let _ = save(s, one, cx);
                let none = s.ai.controller.pending_approval.is_none();
                s.ai_approve_and_send(w, cx);
                none
            })
            .unwrap_or(false);
        cx.background_executor()
            .timer(Duration::from_millis(300))
            .await;
        check(
            "K5_NEW_KEY_ENDS_THE_APPROVAL",
            waits && ended && mock.chat_count() == before,
            String::new(),
        );

        // A store that fails is told, and nothing is kept in a file instead.
        let failed = weak
            .update_in(cx, |s, _, cx| {
                s.ai.cred_store = Arc::new(crate::ai_credentials::UnavailableCredentialStore);
                let shown = save(s, two, cx);
                s.ai.cred_store = Arc::clone(&store);
                shown
            })
            .unwrap_or_default();
        check(
            "K6_FAILED_SAVE_IS_TOLD",
            failed.0 && failed.1.contains("失敗") && stored(&id).as_deref() == Some(one),
            String::new(),
        );

        // A key that cannot be removed keeps its profile: the next one would inherit the key.
        let kept = weak
            .update_in(cx, |s, _, cx| {
                s.ai.cred_store = Arc::new(crate::ai_credentials::UnavailableCredentialStore);
                s.ai_delete_active_profile(cx);
                s.ai.cred_store = Arc::clone(&store);
                let still = s.ai.settings.active_profile_id.as_deref() == Some(id.as_str());
                still
                    && s.notice
                        .as_ref()
                        .is_some_and(|n| n.contains("削除しませんでした"))
            })
            .unwrap_or(false);
        check("K9_KEY_THAT_STAYS_KEEPS_ITS_PROFILE", kept, String::new());

        // The search below must be able to find what the settings do hold.
        let searchable = wait_until(cx, Duration::from_secs(5), |_| {
            any_file_holds(&work, "mock-local-1")
        })
        .await;
        // The key goes with its profile.
        let _ = weak.update_in(cx, |s, _, cx| s.ai_delete_active_profile(cx));
        check(
            "K7_DELETED_PROFILE_TAKES_ITS_KEY",
            stored(&id).is_none(),
            String::new(),
        );
        let kept = any_file_holds(&work, one) || any_file_holds(&work, two);
        check(
            "K8_NO_FILE_HOLDS_A_KEY",
            !kept && searchable,
            format!("found={kept} control_found={searchable}"),
        );
        drop(remove);
        lines.push(format!(
            "P9_3_STATUS={}",
            if pass { "PASS" } else { "FAIL" }
        ));
        let _ = std::fs::write(&state_path, lines.join("\n") + "\n");
        let _ = cx.update(|_, cx| cx.quit());
        if !pass {
            std::process::exit(1);
        }
    })
    .detach();
}
