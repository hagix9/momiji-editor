// SPDX-License-Identifier: Apache-2.0

//! Phase 8-5-3-R1 GPUI AI side panel, inline AI settings section, and editor right-click
//! AI context menu.
//!
//! Safety contracts preserved & hardened in R1:
//! - H-01: Pre-extraction input bounds, UTF-8 boundary, and 8 MiB budget checks run BEFORE
//!   `Snapshot::text()` via `extract_target_text_and_binding_checked` (zero large-doc duplication).
//! - H-02: Single-source `Arc<...>` sharing + RAII `AiBudgetLease` for all AI UI-owned buffers
//!   (extracted target, approval display, sent messages, proposals, diff view, apply scratch).
//!   Zero unbudgeted clones during rendering, handoff, or channel transit.
//! - H-03: Zero raw `std::thread::spawn`; all prep & `/v1/models` auxiliary workers run via
//!   `AiProcessRuntime::global().spawn_tracked_aux_worker`. GPUI polling tasks are bounded to
//!   1 slot per category (`prep_task`, `models_task`, `chat_task`) and cancelled on drop.
//! - H-04: Live target binding (doc, view, revision, Save As gen, selection range, source SHA-256,
//!   instruction SHA-256, profile, URL, model) is reconstructed from live state on approval AND
//!   tracked via `AiLiveTargetTracker` through atomic send consumption (no stale fallback).
//! - M-01: Approval section displays full metadata (URL, IPs, model, stream, auth presence without
//!   exposing secret, scope, bytes/chars, expiry) and lets users expand/scroll the exact canonical
//!   messages (system prompt + custom instruction + full target text) from `AiApprovedRequestSnapshot`.
//! - M-02: Inline AI settings UI covers all `phase-8-5-ui.md` §3 fields including all 4 finite
//!   timeouts (3-30s / 5-180s / 5-60s / 15-600s) and max input/output bounds (≤64 KiB / ≤128 KiB),
//!   validated immediately and on save without mutating existing valid profiles on error.

use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui::{
    AnyElement, ClipboardItem, Context, ElementId, Entity, Focusable, InteractiveElement,
    IntoElement, ParentElement, SharedString, StatefulInteractiveElement, Styled, Subscription,
    Task, Window, div, prelude::*, px,
};
use momiji_core::diff::DiffLineKind;

use crate::ai_client::{AiClientError, AiProvider, OpenAiCompatProvider};
use crate::ai_credentials::{CredentialStore, SecretString, default_credential_store};
use crate::ai_features::{
    AiFeatureKind, AiInputScope, AiLiveApplySnapshot, AiLiveTargetTracker, AiPanelPhase,
    AiProfileFormInput, AiProposalDiffView, AiProposalRecord, AiProposalTab, AiRewriteTone,
    AiStreamPreviewSlot, AiTranslateTarget, AiUiLanguage, AiWindowController,
    apply_proposal_safely_with_budget, check_proposal_apply_fast_ui_gates,
    compute_ai_proposal_diff_with_lease, extract_target_text_and_binding_checked,
    format_ai_client_error, reconstruct_live_verification_context, validate_ai_profile_form,
};
use crate::ai_runtime::{
    AI_MAX_ACTIVE_PROCESS, AiBudgetLease, AiBudgetedStr, AiEndpointClass, AiProcessRuntime,
    AiRuntimeError, ModelsApplyOutcome,
};
use crate::ai_settings::{
    AI_MAX_PROFILES, AiSettings, new_profile_id, validate_and_normalize_base_url,
};
use crate::settings::Language;

use super::diff_panel::DiffPalette;
use super::text_input::{PanelInputEvent, PanelTextInput};
use super::{Palette, Shell, install_menus_with_ai};

/// Window-local GPUI state for the Phase 8-5-3-R1 AI panel and settings section.
pub(super) struct AiPanelState {
    pub controller: AiWindowController,
    pub settings: AiSettings,
    pub cred_store: Arc<dyn CredentialStore>,
    pub provider: Arc<OpenAiCompatProvider>,
    pub instruction_input: Entity<PanelTextInput>,
    pub profile_name_input: Entity<PanelTextInput>,
    pub base_url_input: Entity<PanelTextInput>,
    pub model_input: Entity<PanelTextInput>,
    pub connect_timeout_input: Entity<PanelTextInput>,
    pub first_byte_timeout_input: Entity<PanelTextInput>,
    pub idle_chunk_timeout_input: Entity<PanelTextInput>,
    pub total_timeout_input: Entity<PanelTextInput>,
    pub max_input_bytes_input: Entity<PanelTextInput>,
    pub max_output_bytes_input: Entity<PanelTextInput>,
    pub api_key_input: Entity<PanelTextInput>,
    pub url_syntax_error: Option<String>,
    pub settings_validation_error: Option<String>,
    pub cached_has_api_key: Option<bool>,
    pub connection_test_status: Option<String>,
    /// Tracks `(doc_id, view_id, revision, sel_start, sel_end)` for H-04 live invalidation.
    pub last_observed_target: Option<(u64, u64, u64, usize, usize)>,
    pub prep_seq: u64,
    /// Bounded GPUI polling tasks (at most 1 per category; dropping cancels the old poller, H-03).
    pub prep_task: Option<Task<()>>,
    pub models_task: Option<Task<()>>,
    pub chat_task: Option<Task<()>>,
    _subs: Vec<Subscription>,
}

impl AiPanelState {
    /// Every text field of the panel.
    pub(super) fn inputs(&self) -> [&Entity<PanelTextInput>; 11] {
        [
            &self.instruction_input,
            &self.profile_name_input,
            &self.base_url_input,
            &self.model_input,
            &self.connect_timeout_input,
            &self.first_byte_timeout_input,
            &self.idle_chunk_timeout_input,
            &self.total_timeout_input,
            &self.max_input_bytes_input,
            &self.max_output_bytes_input,
            &self.api_key_input,
        ]
    }

    pub(super) fn composing(&self, cx: &gpui::App) -> bool {
        self.inputs().iter().any(|i| i.read(cx).composing())
    }

    pub fn new(window_id: u64, initial_settings: AiSettings, cx: &mut Context<Shell>) -> Self {
        let instruction_input = cx.new(|cx| {
            PanelTextInput::new(
                "任意指示を入力（任意・最大 4 KiB） / Custom instruction…",
                cx,
            )
        });
        let profile_name_input =
            cx.new(|cx| PanelTextInput::new("プロファイル名 / Profile name", cx));
        let base_url_input = cx.new(|cx| PanelTextInput::new("http://127.0.0.1:11434/v1", cx));
        let model_input = cx.new(|cx| PanelTextInput::new("モデル名 / Model name", cx));
        let connect_timeout_input = cx.new(|cx| PanelTextInput::new("10 (3-30s)", cx));
        let first_byte_timeout_input = cx.new(|cx| PanelTextInput::new("30 (5-180s)", cx));
        let idle_chunk_timeout_input = cx.new(|cx| PanelTextInput::new("15 (5-60s)", cx));
        let total_timeout_input = cx.new(|cx| PanelTextInput::new("120 (15-600s)", cx));
        let max_input_bytes_input = cx.new(|cx| PanelTextInput::new("65536 (1024-65536)", cx));
        let max_output_bytes_input = cx.new(|cx| PanelTextInput::new("131072 (1024-131072)", cx));
        let api_key_input = cx.new(|cx| {
            let mut input =
                PanelTextInput::new("API キーを入力（平文再表示なし） / Enter API key", cx);
            input.set_masked(true);
            input
        });

        let mut subs = Vec::with_capacity(8);
        subs.push(cx.subscribe(&base_url_input, |shell, _, ev, cx| {
            if matches!(ev, PanelInputEvent::Changed) {
                shell.ai_validate_settings_form_live(cx);
                cx.notify();
            }
        }));
        for input in [
            &connect_timeout_input,
            &first_byte_timeout_input,
            &idle_chunk_timeout_input,
            &total_timeout_input,
            &max_input_bytes_input,
            &max_output_bytes_input,
        ] {
            subs.push(cx.subscribe(input, |shell, _, ev, cx| {
                if matches!(ev, PanelInputEvent::Changed) {
                    shell.ai_validate_settings_form_live(cx);
                    cx.notify();
                }
            }));
        }
        // H-04: Editing custom instruction invalidates any staged approval or pre-send request.
        subs.push(cx.subscribe(&instruction_input, |shell, _, ev, cx| {
            if matches!(ev, PanelInputEvent::Changed) && shell.ai.settings.enabled {
                shell.ai.prep_seq = shell.ai.prep_seq.saturating_add(1);
                shell.ai.prep_task = None;
                shell
                    .ai
                    .controller
                    .invalidate_pending_and_inflight_target(AiProcessRuntime::global());
                cx.notify();
            }
        }));

        // Note: Do NOT touch Keychain, DNS, or network at startup (REQ-AI-01).
        let state = Self {
            controller: AiWindowController::new(window_id),
            settings: initial_settings,
            cred_store: Arc::from(default_credential_store()),
            provider: Arc::new(OpenAiCompatProvider::new()),
            instruction_input,
            profile_name_input,
            base_url_input,
            model_input,
            connect_timeout_input,
            first_byte_timeout_input,
            idle_chunk_timeout_input,
            total_timeout_input,
            max_input_bytes_input,
            max_output_bytes_input,
            api_key_input,
            url_syntax_error: None,
            settings_validation_error: None,
            cached_has_api_key: None,
            connection_test_status: None,
            last_observed_target: None,
            prep_seq: 0,
            prep_task: None,
            models_task: None,
            chat_task: None,
            _subs: subs,
        };
        if let Some(active) = state.settings.active_profile() {
            let form = AiProfileFormInput::from_profile(active);
            state
                .profile_name_input
                .update(cx, |i, cx| i.set_text(&form.name, cx));
            state
                .base_url_input
                .update(cx, |i, cx| i.set_text(&form.base_url, cx));
            state
                .model_input
                .update(cx, |i, cx| i.set_text(&form.model, cx));
            state
                .connect_timeout_input
                .update(cx, |i, cx| i.set_text(&form.connect_timeout_secs, cx));
            state
                .first_byte_timeout_input
                .update(cx, |i, cx| i.set_text(&form.first_byte_timeout_secs, cx));
            state
                .idle_chunk_timeout_input
                .update(cx, |i, cx| i.set_text(&form.idle_chunk_timeout_secs, cx));
            state
                .total_timeout_input
                .update(cx, |i, cx| i.set_text(&form.total_timeout_secs, cx));
            state
                .max_input_bytes_input
                .update(cx, |i, cx| i.set_text(&form.max_input_bytes, cx));
            state
                .max_output_bytes_input
                .update(cx, |i, cx| i.set_text(&form.max_output_bytes, cx));
        }
        state
    }
}

fn ai_btn(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    colors: Palette,
    disabled: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    let base = div()
        .id(id)
        .px_2()
        .py(px(3.))
        .rounded(px(4.))
        .border_1()
        .border_color(colors.border)
        .bg(if disabled {
            colors.chrome
        } else {
            colors.paper
        })
        .text_xs()
        .text_color(if disabled {
            colors.secondary
        } else {
            colors.text
        })
        .child(label.into());
    if disabled {
        base
    } else {
        base.cursor_pointer()
            .hover(move |s| s.bg(colors.selected))
            .on_click(on_click)
    }
}

fn ai_primary_btn(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    colors: Palette,
    disabled: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    let base = div()
        .id(id)
        .px_2()
        .py(px(4.))
        .rounded(px(4.))
        .border_1()
        .border_color(if disabled {
            colors.border
        } else {
            colors.tokens.accent
        })
        .bg(if disabled {
            colors.chrome
        } else {
            colors.tokens.accent
        })
        .text_xs()
        .text_color(if disabled {
            colors.secondary
        } else {
            colors.tokens.paper
        })
        .child(label.into());
    if disabled {
        base
    } else {
        base.cursor_pointer().on_click(on_click)
    }
}

impl Shell {
    pub(super) fn ai_lang(&self) -> AiUiLanguage {
        match self.language {
            Language::Japanese => AiUiLanguage::Japanese,
            Language::English => AiUiLanguage::English,
        }
    }

    pub(super) fn ai_focused_input(
        &self,
        window: &Window,
        cx: &gpui::App,
    ) -> Option<Entity<PanelTextInput>> {
        for input in self.ai.inputs() {
            if input.read(cx).focus_handle(cx).is_focused(window) {
                return Some(input.clone());
            }
        }
        None
    }

    pub(super) fn ai_sync_runtime_enabled_on_start(&self) {
        if self.ai.settings.enabled {
            let mut rt = AiProcessRuntime::global()
                .runtime()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            rt.set_ai_enabled(true);
        }
    }

    pub(super) fn ai_toggle_enabled(
        &mut self,
        enabled: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.ai.settings.enabled == enabled {
            return;
        }
        self.ai.settings.enabled = enabled;
        self.editor_menu = None;
        if !enabled {
            self.ai.prep_seq = self.ai.prep_seq.saturating_add(1);
            self.ai.prep_task = None;
            self.ai.models_task = None;
            self.ai.chat_task = None;
            self.ai.last_observed_target = None;
            self.ai
                .controller
                .on_ai_disabled(AiProcessRuntime::global());
            self.ai.connection_test_status = None;
        } else {
            {
                let mut rt = AiProcessRuntime::global()
                    .runtime()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                rt.set_ai_enabled(true);
            }
            if self.ai.settings.profiles.is_empty() {
                self.ai_add_local_profile_internal(cx);
            }
            self.ai_record_observed_target(cx);
        }
        self.save_user_settings_to_disk();
        install_menus_with_ai(cx, self.language, self.ai.settings.enabled);
        cx.notify();
    }

    /// Seeds `last_observed_target` from the current editor view so the very next
    /// selection/revision/tab change is deterministically detected (H-04).
    fn ai_record_observed_target(&mut self, cx: &gpui::App) {
        let ed = self.editor.read(cx);
        if let Ok(vs) = ed.app.view_state(ed.view) {
            let (s0, s1) = vs
                .selections
                .first()
                .map(|s| {
                    let r = s.range();
                    (r.start.0, r.end.0)
                })
                .unwrap_or((0, 0));
            self.ai.last_observed_target = Some((
                vs.document.as_u64(),
                ed.view.as_u64(),
                vs.revision.generation(),
                s0,
                s1,
            ));
        }
    }

    fn ai_add_local_profile_internal(&mut self, cx: &mut Context<Self>) {
        if self.ai.settings.profiles.len() >= AI_MAX_PROFILES {
            return;
        }
        let name = self.t("ローカル LLM", "Local LLM");
        match self.ai.settings.add_local_profile(name) {
            Ok(()) => self.ai_sync_profile_inputs(cx),
            Err(_) => {
                self.notice = Some(SharedString::from(self.t(
                    "プロファイルを追加できませんでした。",
                    "The profile could not be added.",
                )));
            }
        }
    }

    pub(super) fn ai_sync_profile_inputs(&mut self, cx: &mut Context<Self>) {
        if let Some(active) = self.ai.settings.active_profile() {
            let form = AiProfileFormInput::from_profile(active);
            self.ai
                .profile_name_input
                .update(cx, |i, cx| i.set_text(&form.name, cx));
            self.ai
                .base_url_input
                .update(cx, |i, cx| i.set_text(&form.base_url, cx));
            self.ai
                .model_input
                .update(cx, |i, cx| i.set_text(&form.model, cx));
            self.ai
                .connect_timeout_input
                .update(cx, |i, cx| i.set_text(&form.connect_timeout_secs, cx));
            self.ai
                .first_byte_timeout_input
                .update(cx, |i, cx| i.set_text(&form.first_byte_timeout_secs, cx));
            self.ai
                .idle_chunk_timeout_input
                .update(cx, |i, cx| i.set_text(&form.idle_chunk_timeout_secs, cx));
            self.ai
                .total_timeout_input
                .update(cx, |i, cx| i.set_text(&form.total_timeout_secs, cx));
            self.ai
                .max_input_bytes_input
                .update(cx, |i, cx| i.set_text(&form.max_input_bytes, cx));
            self.ai
                .max_output_bytes_input
                .update(cx, |i, cx| i.set_text(&form.max_output_bytes, cx));
        } else {
            for input in [
                &self.ai.profile_name_input,
                &self.ai.base_url_input,
                &self.ai.model_input,
                &self.ai.connect_timeout_input,
                &self.ai.first_byte_timeout_input,
                &self.ai.idle_chunk_timeout_input,
                &self.ai.total_timeout_input,
                &self.ai.max_input_bytes_input,
                &self.ai.max_output_bytes_input,
            ] {
                input.update(cx, |i, cx| i.set_text("", cx));
            }
        }
        // Never re-display API keys in plaintext.
        self.ai.api_key_input.update(cx, |i, cx| i.set_text("", cx));
        self.ai.url_syntax_error = None;
        self.ai.settings_validation_error = None;
        self.ai.cached_has_api_key = None;
    }

    fn read_settings_form(&self, cx: &gpui::App) -> AiProfileFormInput {
        let (use_auth, stream) = self
            .ai
            .settings
            .active_profile()
            .map(|p| (p.use_auth, p.stream))
            .unwrap_or((false, true));
        AiProfileFormInput {
            name: self.ai.profile_name_input.read(cx).text(),
            base_url: self.ai.base_url_input.read(cx).text(),
            model: self.ai.model_input.read(cx).text(),
            connect_timeout_secs: self.ai.connect_timeout_input.read(cx).text(),
            first_byte_timeout_secs: self.ai.first_byte_timeout_input.read(cx).text(),
            idle_chunk_timeout_secs: self.ai.idle_chunk_timeout_input.read(cx).text(),
            total_timeout_secs: self.ai.total_timeout_input.read(cx).text(),
            max_input_bytes: self.ai.max_input_bytes_input.read(cx).text(),
            max_output_bytes: self.ai.max_output_bytes_input.read(cx).text(),
            use_auth,
            stream,
        }
    }

    /// Immediate syntax & range validation for settings inputs (M-02). Never runs DNS or HTTP.
    pub(super) fn ai_validate_settings_form_live(&mut self, cx: &mut Context<Self>) {
        let raw_url = self.ai.base_url_input.read(cx).text();
        let trimmed_url = raw_url.trim();
        if trimmed_url.is_empty() {
            self.ai.url_syntax_error = None;
        } else {
            self.ai.url_syntax_error =
                validate_and_normalize_base_url(trimmed_url)
                    .err()
                    .map(|err| {
                        if self.language == Language::Japanese {
                            format!("URL 構文エラー（DNS 未実行）: {err}")
                        } else {
                            format!("URL syntax error (no DNS lookup): {err}")
                        }
                    });
        }

        // Only for the check of the other fields; the id of a new profile is made when saving.
        let active_id = self
            .ai
            .settings
            .active_profile_id
            .clone()
            .unwrap_or_else(|| "new".to_owned());
        let form = self.read_settings_form(cx);
        self.ai.settings_validation_error =
            validate_ai_profile_form(&active_id, &form, self.ai_lang()).err();
    }

    /// Re-validates all settings fields on save (M-02). Rejects invalid input without mutating
    /// any existing valid profile and without performing DNS or HTTP requests.
    pub(super) fn ai_save_profile_edits(&mut self, cx: &mut Context<Self>) {
        let active_id = match self.ai.settings.active_profile_id.clone() {
            Some(id) => Ok(id),
            None => new_profile_id(),
        };
        let Ok(active_id) = active_id else {
            self.notice = Some(SharedString::from(self.t(
                "プロファイルを追加できませんでした。",
                "The profile could not be added.",
            )));
            cx.notify();
            return;
        };
        let form = self.read_settings_form(cx);
        let validated = match validate_ai_profile_form(&active_id, &form, self.ai_lang()) {
            Ok(p) => p,
            Err(err) => {
                self.ai.settings_validation_error = Some(err);
                cx.notify();
                return;
            }
        };
        self.ai.url_syntax_error = None;
        self.ai.settings_validation_error = None;

        if let Some(existing) = self
            .ai
            .settings
            .profiles
            .iter_mut()
            .find(|p| p.id == active_id)
        {
            *existing = validated;
        } else if self.ai.settings.add_profile(validated).is_err() {
            self.notice = Some(SharedString::from(self.t(
                "プロファイル上限（8 件）に達しています。",
                "Profile limit (8) reached.",
            )));
            cx.notify();
            return;
        }
        self.ai.settings.active_profile_id = Some(active_id);
        self.ai_sync_profile_inputs(cx);
        self.ai.prep_seq = self.ai.prep_seq.saturating_add(1);
        self.ai.prep_task = None;
        self.ai.chat_task = None;
        self.ai
            .controller
            .on_profile_changed(AiProcessRuntime::global());
        self.save_user_settings_to_disk();
        self.notice = Some(SharedString::from(
            self.t("AI プロファイルを保存しました。", "Saved AI profile."),
        ));
        cx.notify();
    }

    pub(super) fn ai_toggle_profile_auth(&mut self, cx: &mut Context<Self>) {
        if let Some(active_id) = self.ai.settings.active_profile_id.clone()
            && let Some(p) = self
                .ai
                .settings
                .profiles
                .iter_mut()
                .find(|p| p.id == active_id)
        {
            p.use_auth = !p.use_auth;
            self.ai.prep_seq = self.ai.prep_seq.saturating_add(1);
            self.ai.prep_task = None;
            self.ai.chat_task = None;
            self.ai
                .controller
                .on_profile_changed(AiProcessRuntime::global());
            self.save_user_settings_to_disk();
            cx.notify();
        }
    }

    pub(super) fn ai_toggle_profile_stream(&mut self, cx: &mut Context<Self>) {
        if let Some(active_id) = self.ai.settings.active_profile_id.clone()
            && let Some(p) = self
                .ai
                .settings
                .profiles
                .iter_mut()
                .find(|p| p.id == active_id)
        {
            p.stream = !p.stream;
            self.ai.prep_seq = self.ai.prep_seq.saturating_add(1);
            self.ai.prep_task = None;
            self.ai.chat_task = None;
            self.ai
                .controller
                .on_profile_changed(AiProcessRuntime::global());
            self.save_user_settings_to_disk();
            cx.notify();
        }
    }

    pub(super) fn ai_select_profile(&mut self, profile_id: String, cx: &mut Context<Self>) {
        if self.ai.settings.profiles.iter().any(|p| p.id == profile_id) {
            self.ai.settings.active_profile_id = Some(profile_id);
            self.ai_sync_profile_inputs(cx);
            self.ai.prep_seq = self.ai.prep_seq.saturating_add(1);
            self.ai.prep_task = None;
            self.ai.chat_task = None;
            self.ai
                .controller
                .on_profile_changed(AiProcessRuntime::global());
            self.save_user_settings_to_disk();
            cx.notify();
        }
    }

    pub(super) fn ai_delete_active_profile(&mut self, cx: &mut Context<Self>) {
        let Some(active_id) = self.ai.settings.active_profile_id.clone() else {
            return;
        };
        // The profile stays until its key can be removed: without it the user could no longer
        // reach the key. (No other profile would get it, see `new_profile_id`.)
        let store = Arc::clone(&self.ai.cred_store);
        if self
            .ai
            .settings
            .remove_profile(&active_id, &*store)
            .is_err()
        {
            self.notice = Some(SharedString::from(self.t(
                "API キーを資格情報ストアから削除できないため、プロファイルを削除しませんでした。",
                "The profile was not deleted: its API key could not be removed from the credential store.",
            )));
            cx.notify();
            return;
        }
        self.ai_sync_profile_inputs(cx);
        self.ai.prep_seq = self.ai.prep_seq.saturating_add(1);
        self.ai.prep_task = None;
        self.ai.chat_task = None;
        self.ai
            .controller
            .on_profile_changed(AiProcessRuntime::global());
        self.ai
            .controller
            .on_credential_changed(AiProcessRuntime::global());
        self.save_user_settings_to_disk();
        cx.notify();
    }

    pub(super) fn ai_save_api_key(&mut self, cx: &mut Context<Self>) {
        let Some(active_id) = self.ai.settings.active_profile_id.clone() else {
            return;
        };
        let raw_key = self.ai.api_key_input.read(cx).text();
        // Clear input field immediately regardless of outcome.
        self.ai.api_key_input.update(cx, |i, cx| i.set_text("", cx));
        let secret = match SecretString::new(raw_key) {
            Ok(s) => s,
            Err(_) => {
                self.notice = Some(SharedString::from(self.t(
                    "API キーが空または上限（1,024 B）を超えています。",
                    "API key is empty or exceeds 1,024 B limit.",
                )));
                cx.notify();
                return;
            }
        };
        match self.ai.cred_store.set_secret(&active_id, &secret) {
            Ok(()) => {
                self.ai.cached_has_api_key = Some(true);
                self.ai.prep_seq = self.ai.prep_seq.saturating_add(1);
                self.ai.prep_task = None;
                self.ai.chat_task = None;
                self.ai
                    .controller
                    .on_credential_changed(AiProcessRuntime::global());
                self.notice = Some(SharedString::from(self.t(
                    "API キーを OS 資格情報ストアへ登録しました（設定ファイルには保存されません）。",
                    "Stored API key in OS credential store (not written to settings file).",
                )));
            }
            Err(_) => {
                self.notice = Some(SharedString::from(self.t(
                    "資格情報ストアへの登録に失敗しました。",
                    "Failed to store API key in credential store.",
                )));
            }
        }
        cx.notify();
    }

    pub(super) fn ai_delete_api_key(&mut self, cx: &mut Context<Self>) {
        let Some(active_id) = self.ai.settings.active_profile_id.clone() else {
            return;
        };
        self.ai.api_key_input.update(cx, |i, cx| i.set_text("", cx));
        match self.ai.cred_store.delete_secret(&active_id) {
            Ok(()) => {
                self.ai.cached_has_api_key = Some(false);
                self.ai.prep_seq = self.ai.prep_seq.saturating_add(1);
                self.ai.prep_task = None;
                self.ai.chat_task = None;
                self.ai
                    .controller
                    .on_credential_changed(AiProcessRuntime::global());
                self.notice = Some(SharedString::from(
                    self.t("API キーを削除しました。", "Deleted API key."),
                ));
            }
            Err(_) => {
                self.notice = Some(SharedString::from(self.t(
                    "API キーの削除に失敗しました。",
                    "Failed to delete API key.",
                )));
            }
        }
        cx.notify();
    }

    /// Explicit `/v1/models` fetch or connection test. Never sends document text.
    /// Runs strictly inside `AiProcessRuntime::global().spawn_tracked_aux_worker` (H-03) and
    /// bounds the GPUI polling task to 1 slot (`self.ai.models_task`).
    pub(super) fn ai_fetch_models(
        &mut self,
        is_connection_test: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.ai.settings.enabled {
            self.notice = Some(SharedString::from(self.t(
                "AI 機能が無効です。先に AI を有効にしてください。",
                "AI is disabled. Enable AI first.",
            )));
            cx.notify();
            return;
        }
        let Some(profile) = self.ai.settings.active_profile().cloned() else {
            self.notice = Some(SharedString::from(self.t(
                "接続プロファイルを設定してください。",
                "Configure an AI connection profile first.",
            )));
            cx.notify();
            return;
        };
        if self.ai.controller.models_fetch_in_flight {
            return;
        }

        let provider = Arc::clone(&self.ai.provider);
        let cred_store = Arc::clone(&self.ai.cred_store);
        let lang = self.ai_lang();
        let (tx, rx) = std::sync::mpsc::channel();
        let proc_rt = Arc::clone(AiProcessRuntime::global());

        // H-03: All auxiliary threads must be tracked and bounded by AiProcessRuntime.
        let proc_rt_worker = Arc::clone(&proc_rt);
        if let Err(err) = proc_rt.spawn_tracked_aux_worker("momiji-ai-models", move || {
            let res = provider.fetch_models_managed(&proc_rt_worker, &profile, cred_store.as_ref());
            let _ = tx.send(res);
        }) {
            let status = format_ai_client_error(&AiClientError::Runtime(err), lang);
            self.ai.controller.models_status = Some(status.clone());
            if is_connection_test {
                self.ai.connection_test_status = Some(status);
            }
            cx.notify();
            return;
        }

        self.ai.controller.models_fetch_in_flight = true;
        let msg = if is_connection_test {
            self.t("接続テストを実行中…", "Testing connection…")
        } else {
            self.t("モデル一覧を取得中…", "Fetching models…")
        };
        self.ai.controller.models_status = Some(msg.to_owned());
        if is_connection_test {
            self.ai.connection_test_status = Some(msg.to_owned());
        }
        cx.notify();

        self.ai.models_task = Some(cx.spawn_in(window, async move |weak, cx| {
            loop {
                match rx.try_recv() {
                    Ok(res) => {
                        let _ = weak.update_in(cx, |shell, _w, cx| {
                            shell.ai.controller.models_fetch_in_flight = false;
                            match res {
                                Ok(ModelsApplyOutcome::Applied) => {
                                    let count = AiProcessRuntime::global()
                                        .runtime()
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .cached_models()
                                        .len();
                                    let status = match lang {
                                        AiUiLanguage::Japanese => {
                                            if is_connection_test {
                                                format!(
                                                    "接続成功（モデル {count} 件確認・本文未送信）"
                                                )
                                            } else {
                                                format!("モデル一覧取得完了（{count} 件）")
                                            }
                                        }
                                        AiUiLanguage::English => {
                                            if is_connection_test {
                                                format!(
                                                    "Connection OK ({count} models; no doc text sent)"
                                                )
                                            } else {
                                                format!("Fetched {count} models")
                                            }
                                        }
                                    };
                                    shell.ai.controller.models_status = Some(status.clone());
                                    if is_connection_test {
                                        shell.ai.connection_test_status = Some(status);
                                    }
                                }
                                Ok(ModelsApplyOutcome::StaleDiscarded) => {
                                    let status = match lang {
                                        AiUiLanguage::Japanese => {
                                            "古いモデル一覧結果を破棄しました。".to_owned()
                                        }
                                        AiUiLanguage::English => {
                                            "Discarded stale model list result.".to_owned()
                                        }
                                    };
                                    shell.ai.controller.models_status = Some(status);
                                }
                                Ok(ModelsApplyOutcome::FailedCleared) => {
                                    let status = match lang {
                                        AiUiLanguage::Japanese => {
                                            "モデル一覧取得に失敗しました。".to_owned()
                                        }
                                        AiUiLanguage::English => {
                                            "Failed to fetch model list.".to_owned()
                                        }
                                    };
                                    shell.ai.controller.models_status = Some(status.clone());
                                    if is_connection_test {
                                        shell.ai.connection_test_status = Some(status);
                                    }
                                }
                                Ok(ModelsApplyOutcome::BudgetRejected) => {
                                    let status = match lang {
                                        AiUiLanguage::Japanese => {
                                            "8 MiB 容量制限のためモデル一覧を保持できませんでした。"
                                                .to_owned()
                                        }
                                        AiUiLanguage::English => {
                                            "Model list rejected by 8 MiB budget limit.".to_owned()
                                        }
                                    };
                                    shell.ai.controller.models_status = Some(status);
                                }
                                Err(err) => {
                                    let status = format_ai_client_error(&err, lang);
                                    shell.ai.controller.models_status = Some(status.clone());
                                    if is_connection_test {
                                        shell.ai.connection_test_status = Some(status);
                                    }
                                }
                            }
                            cx.notify();
                        });
                        break;
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        cx.background_executor()
                            .timer(Duration::from_millis(20))
                            .await;
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        let _ = weak.update_in(cx, |shell, _w, cx| {
                            shell.ai.controller.models_fetch_in_flight = false;
                            cx.notify();
                        });
                        break;
                    }
                }
            }
        }));
    }

    /// Opens the AI side panel for one of the 8 approved features:
    /// 1. Validates input bounds, UTF-8 boundaries, and reserves 8 MiB budget BEFORE extracting text (H-01).
    /// 2. Runs background DNS verification via `spawn_tracked_aux_worker` (H-03).
    /// 3. Stages the pre-send approval screen with full canonical messages (M-01) and zero HTTP body sent.
    pub(super) fn ai_open_feature(
        &mut self,
        feature: AiFeatureKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor_menu = None;
        if !self.ai.settings.enabled {
            self.panels.show_settings = true;
            self.notice = Some(SharedString::from(self.t(
                "AI 機能は既定で OFF です。設定パネルの「AI（任意）」から有効化してください。",
                "AI features are OFF by default. Enable them in Settings -> AI (Optional).",
            )));
            cx.notify();
            return;
        }
        let Some(profile) = self.ai.settings.active_profile().cloned() else {
            self.panels.show_settings = true;
            self.notice = Some(SharedString::from(self.t(
                "AI 接続プロファイルが未設定です。設定パネルで追加してください。",
                "No AI connection profile configured. Add one in Settings.",
            )));
            cx.notify();
            return;
        };

        self.ai.controller.panel_open = true;
        self.ai.controller.selected_feature = feature;
        if !feature.allows_explicit_full_document() {
            self.ai.controller.options.scope = AiInputScope::Selection;
        }
        self.ai.controller.options.custom_instruction = self.ai.instruction_input.read(cx).text();

        // Cancel any previous pending/in-flight request and drop old GPUI poller tasks BEFORE extracting (H-03).
        self.ai.prep_task = None;
        self.ai.chat_task = None;
        self.ai
            .controller
            .cancel_current(AiProcessRuntime::global());
        self.ai_record_observed_target(cx);
        self.ai.prep_seq = self.ai.prep_seq.saturating_add(1);
        let my_prep_seq = self.ai.prep_seq;

        let lang = self.ai_lang();
        // H-01 / H-02: Validate range, UTF-8 boundaries, 64 KiB / profile max, 4 KiB instruction,
        // and pre-reserve 8 MiB budget BEFORE `Snapshot::text()` is ever invoked.
        let extracted = {
            let ed = self.editor.read(cx);
            match extract_target_text_and_binding_checked(
                &ed.app,
                ed.view,
                feature,
                &self.ai.controller.options,
                profile.max_input_bytes,
                lang,
                AiProcessRuntime::global().runtime(),
            ) {
                Ok(v) => v,
                Err(err) => {
                    self.ai.controller.error_message = Some(err.message(lang));
                    self.ai.controller.phase = AiPanelPhase::Failed;
                    cx.notify();
                    return;
                }
            }
        };

        // Background endpoint DNS verification via tracked auxiliary worker (H-03).
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_flag_check = Arc::clone(&cancel_flag);
        let provider = Arc::clone(&self.ai.provider);
        let proc_rt = Arc::clone(AiProcessRuntime::global());
        let proc_rt_worker = Arc::clone(&proc_rt);
        let base_url = profile.base_url.clone();
        let timeouts = profile.timeouts;
        let opts_snapshot = self.ai.controller.options.clone();
        let (tx, rx) = std::sync::mpsc::channel();

        if let Err(err) = proc_rt.spawn_tracked_aux_worker("momiji-ai-prep", move || {
            let res = provider.resolve_and_classify_endpoint(
                &proc_rt_worker,
                &base_url,
                timeouts,
                &cancel_flag,
            );
            let _ = tx.send(res);
        }) {
            drop(extracted);
            self.ai.controller.phase = AiPanelPhase::Failed;
            self.ai.controller.error_message =
                Some(format_ai_client_error(&AiClientError::Runtime(err), lang));
            cx.notify();
            return;
        }

        self.ai.controller.phase = AiPanelPhase::ResolvingEndpoint;
        self.ai.controller.error_message = None;
        self.ai.controller.status_notice = Some(
            self.t(
                "接続先の DNS 検証を実行中（本文はまだ送信されません）…",
                "Verifying endpoint DNS (no text sent yet)…",
            )
            .to_owned(),
        );
        self.ai.controller.active_cancel_flag = Some(Arc::clone(&cancel_flag_check));
        cx.notify();

        // Hold `extracted` (with its RAII `AiBudgetLease`) inside the bounded poller task so its
        // memory stays accounted for until staged or cancelled/dropped.
        self.ai.prep_task = Some(cx.spawn_in(window, async move |weak, cx| {
            let extracted_opt = Some(extracted);
            loop {
                match rx.try_recv() {
                    Ok(res) => {
                        let _ = weak.update_in(cx, |shell, _w, cx| {
                            let Some(ext) = extracted_opt else {
                                return;
                            };
                            if shell.ai.prep_seq != my_prep_seq
                                || cancel_flag_check.load(Ordering::SeqCst)
                                || !shell.ai.settings.enabled
                            {
                                drop(ext);
                                return;
                            }
                            shell.ai.controller.active_cancel_flag = None;
                            // H-04: Verify live target did not change during DNS preparation.
                            let live_still_matches = {
                                let ed = shell.editor.read(cx);
                                let current_instr = shell.ai.instruction_input.read(cx).text();
                                let expected_instr_sha = crate::ai_features::sha256_bytes(
                                    opts_snapshot.custom_instruction.trim().as_bytes(),
                                );
                                reconstruct_live_verification_context(
                                    &ed.app,
                                    ed.view,
                                    opts_snapshot.scope,
                                    expected_instr_sha,
                                    &current_instr,
                                    &shell.ai.settings,
                                    AiProcessRuntime::global().runtime(),
                                )
                                .is_ok_and(|live| live.target_binding == ext.binding)
                            };
                            if !live_still_matches {
                                drop(ext);
                                shell.ai.controller.phase = AiPanelPhase::Failed;
                                shell.ai.controller.error_message = Some(
                                    shell
                                        .t(
                                            "DNS 準備中に対象範囲・文書または設定が変更されたため中止しました。再実行してください。",
                                            "Target selection, document, or settings changed during DNS prep. Please retry.",
                                        )
                                        .to_owned(),
                                );
                                cx.notify();
                                return;
                            }

                            match res {
                                Ok((verified_ips, endpoint_class)) => {
                                    // Zero-copy, zero-gap transfer from extraction lease into staged approval lease (H-02).
                                    match shell.ai.controller.stage_pending_approval_from_extracted(
                                        AiProcessRuntime::global(),
                                        &profile,
                                        feature,
                                        &opts_snapshot,
                                        ext,
                                        verified_ips,
                                        endpoint_class,
                                        lang,
                                    ) {
                                        Ok(_) => {}
                                        Err(err) => {
                                            shell.ai.controller.phase = AiPanelPhase::Failed;
                                            shell.ai.controller.error_message =
                                                Some(format_ai_client_error(
                                                    &AiClientError::Runtime(err),
                                                    lang,
                                                ));
                                        }
                                    }
                                }
                                Err(err) => {
                                    drop(ext);
                                    shell.ai.controller.phase = AiPanelPhase::Failed;
                                    shell.ai.controller.error_message =
                                        Some(format_ai_client_error(&err, lang));
                                }
                            }
                            cx.notify();
                        });
                        break;
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        cx.background_executor()
                            .timer(Duration::from_millis(20))
                            .await;
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        let _ = weak.update_in(cx, |shell, _w, cx| {
                            if shell.ai.prep_seq == my_prep_seq {
                                shell.ai.controller.active_cancel_flag = None;
                                if shell.ai.controller.phase == AiPanelPhase::ResolvingEndpoint {
                                    shell.ai.controller.phase = AiPanelPhase::Idle;
                                }
                                cx.notify();
                            }
                        });
                        break;
                    }
                }
            }
        }));
    }

    /// Explicitly approves the staged snapshot and dispatches the chat request on a tracked
    /// background worker via `AiProcessRuntime::global()`.
    /// - H-02: Shares `Arc<AiApprovalDisplayInfo>` and `Arc<str>` with 0 B text cloning.
    /// - H-04: Reconstructs live verification context from current editor state (fail-closed)
    ///   and shares `AiLiveTargetTracker` with the worker so post-approval changes invalidate
    ///   before atomic send consumption.
    pub(super) fn ai_approve_and_send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.ai.settings.enabled || self.ai.controller.submit_in_flight {
            return;
        }
        let Some(approval) = self.ai.controller.pending_approval.as_ref().map(Arc::clone) else {
            return;
        };
        let lang = self.ai_lang();
        self.ai.controller.submit_in_flight = true;

        // H-04: Strictly reconstruct live target state (NO fallback to stale approval binding).
        let current_instruction = self.ai.instruction_input.read(cx).text();
        let live_ctx_res = {
            let ed = self.editor.read(cx);
            reconstruct_live_verification_context(
                &ed.app,
                ed.view,
                approval.scope,
                approval.instruction_sha256,
                &current_instruction,
                &self.ai.settings,
                AiProcessRuntime::global().runtime(),
            )
        };
        let live_ctx_initial = match live_ctx_res {
            Ok(ctx) if ctx.target_binding == approval.target_binding => ctx,
            Ok(_) | Err(_) => {
                let req_id = approval.request_id;
                drop(approval);
                drop(self.ai.controller.pending_approval.take());
                {
                    let mut rt = AiProcessRuntime::global()
                        .runtime()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    rt.cancel_request(req_id);
                }
                self.ai.controller.submit_in_flight = false;
                self.ai.controller.phase = AiPanelPhase::Failed;
                self.ai.controller.error_message = Some(
                    self.t(
                        "承認後に対象範囲・文書・指示または設定が変更されたため送信を中止しました。再承認してください。",
                        "Selection, document, instruction, or settings changed since approval. Re-approve to send.",
                    )
                    .to_owned(),
                );
                cx.notify();
                return;
            }
        };

        let proc_rt = Arc::clone(AiProcessRuntime::global());
        let cancel_flag = {
            let mut rt = proc_rt.runtime().lock().unwrap_or_else(|e| e.into_inner());
            if rt.active_count() >= AI_MAX_ACTIVE_PROCESS || rt.queued_count() > 0 {
                self.ai.controller.submit_in_flight = false;
                self.ai.controller.phase = AiPanelPhase::Failed;
                self.ai.controller.error_message = Some(format_ai_client_error(
                    &AiClientError::Runtime(AiRuntimeError::ActiveCapacityFull),
                    lang,
                ));
                cx.notify();
                return;
            }
            if let Err(err) = rt.approve_and_enqueue(
                approval.request_id,
                approval.snapshot_digest,
                std::time::Instant::now(),
            ) {
                drop(rt);
                drop(approval);
                drop(self.ai.controller.pending_approval.take());
                self.ai.controller.submit_in_flight = false;
                self.ai.controller.phase = AiPanelPhase::Failed;
                self.ai.controller.error_message =
                    Some(format_ai_client_error(&AiClientError::Runtime(err), lang));
                cx.notify();
                return;
            }
            match rt.start_next_queued(std::time::Instant::now()) {
                Ok(Some((req_id, flag))) if req_id == approval.request_id => flag,
                Ok(Some((other_id, _))) => {
                    rt.cancel_request(approval.request_id);
                    rt.cancel_request(other_id);
                    rt.release_finished(other_id);
                    drop(rt);
                    drop(approval);
                    drop(self.ai.controller.pending_approval.take());
                    self.ai.controller.submit_in_flight = false;
                    self.ai.controller.phase = AiPanelPhase::Failed;
                    self.ai.controller.error_message = Some(format_ai_client_error(
                        &AiClientError::Runtime(AiRuntimeError::ActiveCapacityFull),
                        lang,
                    ));
                    cx.notify();
                    return;
                }
                Ok(None) => {
                    rt.cancel_request(approval.request_id);
                    drop(rt);
                    drop(approval);
                    drop(self.ai.controller.pending_approval.take());
                    self.ai.controller.submit_in_flight = false;
                    self.ai.controller.phase = AiPanelPhase::Failed;
                    self.ai.controller.error_message = Some(format_ai_client_error(
                        &AiClientError::Runtime(AiRuntimeError::ActiveCapacityFull),
                        lang,
                    ));
                    cx.notify();
                    return;
                }
                Err(err) => {
                    rt.cancel_request(approval.request_id);
                    drop(rt);
                    drop(approval);
                    drop(self.ai.controller.pending_approval.take());
                    self.ai.controller.submit_in_flight = false;
                    self.ai.controller.phase = AiPanelPhase::Failed;
                    self.ai.controller.error_message =
                        Some(format_ai_client_error(&AiClientError::Runtime(err), lang));
                    cx.notify();
                    return;
                }
            }
        };

        let live_tracker = AiLiveTargetTracker::new_valid(live_ctx_initial);
        let live_tracker_worker = live_tracker.clone();
        self.ai_record_observed_target(cx);

        // Clear UI pending slot (the local `approval: Arc<_>` keeps its AiBudgetLease alive until
        // the chat worker and poller complete, H-02).
        drop(self.ai.controller.pending_approval.take());
        self.ai.controller.active_request_id = Some(approval.request_id);
        self.ai.controller.active_cancel_flag = Some(Arc::clone(&cancel_flag));
        self.ai.controller.active_live_tracker = Some(live_tracker);
        self.ai.controller.phase = AiPanelPhase::Running;
        self.ai.controller.error_message = None;
        self.ai.controller.status_notice = Some(
            self.t("AI 応答を受信中…", "Receiving AI response…")
                .to_owned(),
        );
        cx.notify();

        let provider = Arc::clone(&self.ai.provider);
        let cred_store = Arc::clone(&self.ai.cred_store);
        let req_id = approval.request_id;
        // R2-H01: Budget-bound shared handle (`AiBudgetedStr`). Its underlying `AiBudgetLease`
        // cannot be released until the very last owner (worker, approval, or proposal) drops it.
        let source_text_budgeted = approval.source_text.clone();
        // B-02: Single-slot latest-coalesced SSE streaming preview (8 MiB budgeted, 0 queue growth).
        let stream_slot = AiStreamPreviewSlot::new();
        let stream_slot_w = stream_slot.clone();
        drop(self.ai.controller.streaming_text.take());
        let (tx, rx) = std::sync::mpsc::channel();
        let proc_rt_worker = Arc::clone(&proc_rt);
        let proc_rt_for_ctx = Arc::clone(&proc_rt);
        let proc_rt_for_stream = Arc::clone(&proc_rt);

        let spawn_res = proc_rt.spawn_tracked_worker(req_id, move |_rt_arc, lease| {
            let stream_cb_slot = stream_slot_w.clone();
            let res = provider.execute_approved_chat_completion_with_progress(
                &proc_rt_worker,
                req_id,
                &move || live_tracker_worker.snapshot_for_worker(proc_rt_for_ctx.runtime()),
                cred_store.as_ref(),
                &cancel_flag,
                Some(&move |partial: &str| {
                    stream_cb_slot.update(proc_rt_for_stream.runtime(), partial);
                }),
            );
            stream_slot_w.clear();
            let outcome = match res {
                Ok(parsed) => {
                    let completed_normally = parsed.finish_reason == "stop";
                    if completed_normally {
                        lease.mark_completed_ok();
                    }
                    // Compute bounded diff on this background thread with zero-gap lease transfer (H-02 / V-04).
                    let diff_view = if completed_normally {
                        compute_ai_proposal_diff_with_lease(
                            proc_rt_worker.runtime(),
                            source_text_budgeted.as_str(),
                            &parsed.content,
                            Some(&cancel_flag),
                        )
                        .ok()
                    } else {
                        None
                    };
                    // V-04: Pre-reserve and zero-copy move `parsed.content` into `AiBudgetedStr`
                    // (eliminates String -> Arc<str> copy/coexistence overhead).
                    let proposed_res = AiBudgetedStr::from_string_checked(
                        proc_rt_worker.runtime(),
                        parsed.content,
                    )
                    .map_err(AiClientError::Runtime);
                    let meta_res = AiBudgetLease::acquire(
                        proc_rt_worker.runtime(),
                        AiProposalRecord::metadata_budget_bytes(),
                    )
                    .map_err(AiClientError::Runtime);
                    match (proposed_res, meta_res) {
                        (Ok(proposed_budgeted), Ok(meta_lease)) => {
                            Ok((proposed_budgeted, completed_normally, diff_view, meta_lease))
                        }
                        (Err(err), _) | (_, Err(err)) => {
                            drop(diff_view);
                            Err(err)
                        }
                    }
                }
                Err(err) => Err(err),
            };
            let _ = tx.send(outcome);
            // Explicitly hold `source_text_budgeted` until worker logic completes so its lease
            // never drops prematurely while worker uses it (R2-H01).
            drop(source_text_budgeted);
        });

        if let Err(err) = spawn_res {
            {
                let mut rt = proc_rt.runtime().lock().unwrap_or_else(|e| e.into_inner());
                rt.cancel_request(req_id);
                rt.release_finished(req_id);
            }
            drop(approval);
            self.ai.controller.submit_in_flight = false;
            self.ai.controller.active_request_id = None;
            self.ai.controller.active_cancel_flag = None;
            self.ai.controller.active_live_tracker = None;
            self.ai.controller.phase = AiPanelPhase::Failed;
            self.ai.controller.error_message =
                Some(format_ai_client_error(&AiClientError::Runtime(err), lang));
            cx.notify();
            return;
        }

        // Bounded chat poller task (H-03); holds `approval: Arc<_>` until completion/drop.
        self.ai.chat_task = Some(cx.spawn_in(window, async move |weak, cx| {
            let mut last_stream_rev: u64 = 0;
            loop {
                match rx.try_recv() {
                    Ok(res) => {
                        stream_slot.clear();
                        let _ = weak.update_in(cx, |shell, _w, cx| {
                            if shell.ai.controller.active_request_id != Some(req_id) {
                                // Cancelled or superseded while running; drop result & lease.
                                drop(res);
                                return;
                            }
                            shell.ai.controller.submit_in_flight = false;
                            shell.ai.controller.active_request_id = None;
                            shell.ai.controller.active_cancel_flag = None;
                            shell.ai.controller.active_live_tracker = None;
                            drop(shell.ai.controller.streaming_text.take());
                            if !shell.ai.settings.enabled {
                                drop(res);
                                return;
                            }
                            match res {
                                Ok((
                                    proposed_budgeted,
                                    completed_normally,
                                    diff_view,
                                    meta_lease,
                                )) => {
                                    let diff_complete = diff_view
                                        .as_deref()
                                        .is_some_and(AiProposalDiffView::is_complete);
                                    // Record proposal in process-wide 8 MiB runtime budget
                                    // (checks `can_admit_bytes` BEFORE cloning strings, H-02).
                                    let stored = {
                                        let mut rt = AiProcessRuntime::global()
                                            .runtime()
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner());
                                        rt.store_proposal(
                                            req_id,
                                            approval.target_binding.doc_id,
                                            approval.target_binding.view_id,
                                            approval.source_text.as_str(),
                                            proposed_budgeted.as_str(),
                                            diff_complete,
                                        )
                                    };
                                    match stored {
                                        Ok(proposal_id) => {
                                            // Drop previous UI proposal BEFORE installing the new one.
                                            if let Some(old) =
                                                shell.ai.controller.latest_proposal.take()
                                            {
                                                let old_id = old.proposal_id;
                                                drop(old);
                                                let mut rt = AiProcessRuntime::global()
                                                    .runtime()
                                                    .lock()
                                                    .unwrap_or_else(|e| e.into_inner());
                                                rt.remove_proposal(old_id);
                                            }
                                            shell.ai.controller.latest_proposal =
                                                Some(Arc::new(AiProposalRecord {
                                                    request_id: req_id,
                                                    proposal_id,
                                                    feature: approval.feature,
                                                    profile_id: approval.profile_id.clone(),
                                                    ai_enable_generation: approval
                                                        .ai_enable_generation,
                                                    profile_generation: approval.profile_generation,
                                                    save_path_generation: approval
                                                        .save_path_generation,
                                                    target_binding: approval.target_binding.clone(),
                                                    source_text: approval.source_text.clone(),
                                                    proposed_text: proposed_budgeted,
                                                    completed_normally,
                                                    superseded: false,
                                                    diff_view,
                                                    applied: false,
                                                    _budget_lease: Some(meta_lease),
                                                }));
                                            shell.ai.controller.phase = AiPanelPhase::Completed;
                                            shell.ai.controller.status_notice = None;
                                        }
                                        Err(err) => {
                                            drop(proposed_budgeted);
                                            drop(diff_view);
                                            drop(meta_lease);
                                            shell.ai.controller.phase = AiPanelPhase::Failed;
                                            shell.ai.controller.error_message =
                                                Some(format_ai_client_error(
                                                    &AiClientError::Runtime(err),
                                                    lang,
                                                ));
                                            shell.ai.controller.status_notice = None;
                                        }
                                    }
                                }
                                Err(err) => {
                                    shell.ai.controller.phase = AiPanelPhase::Failed;
                                    shell.ai.controller.error_message =
                                        Some(format_ai_client_error(&err, lang));
                                    shell.ai.controller.status_notice = None;
                                }
                            }
                            cx.notify();
                        });
                        break;
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        // B-02: Poll latest-coalesced SSE streaming preview (0 queue accumulation).
                        if let Some((next_rev, partial)) =
                            stream_slot.latest_if_newer(last_stream_rev)
                        {
                            last_stream_rev = next_rev;
                            let _ = weak.update_in(cx, |shell, _w, cx| {
                                if shell.ai.controller.active_request_id == Some(req_id)
                                    && shell.ai.settings.enabled
                                {
                                    shell.ai.controller.streaming_text = Some(partial);
                                    cx.notify();
                                } else {
                                    drop(partial);
                                }
                            });
                        }
                        cx.background_executor()
                            .timer(Duration::from_millis(20))
                            .await;
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        stream_slot.clear();
                        let _ = weak.update_in(cx, |shell, _w, cx| {
                            if shell.ai.controller.active_request_id == Some(req_id) {
                                shell.ai.controller.submit_in_flight = false;
                                shell.ai.controller.active_request_id = None;
                                shell.ai.controller.active_cancel_flag = None;
                                shell.ai.controller.active_live_tracker = None;
                                drop(shell.ai.controller.streaming_text.take());
                                shell.ai.controller.phase = AiPanelPhase::Idle;
                            }
                            cx.notify();
                        });
                        break;
                    }
                }
            }
            drop(approval);
        }));
    }

    fn current_live_apply_snapshot(&self, cx: &gpui::App) -> AiLiveApplySnapshot {
        let (ai_gen, prof_gen) = {
            let rt = AiProcessRuntime::global()
                .runtime()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            (rt.ai_enable_generation(), rt.profile_generation())
        };
        let ed = self.editor.read(cx);
        let ime_composing = ed
            .app
            .ime_state(ed.view)
            .is_ok_and(|ime| ime.marked.is_some());
        AiLiveApplySnapshot {
            ai_enabled: self.ai.settings.enabled,
            ai_enable_generation: ai_gen,
            profile_generation: prof_gen,
            has_external_conflict: self.phase7.external_conflict.is_some()
                || ed
                    .app
                    .view(ed.view)
                    .is_ok_and(|view| self.external.attention(view.document).is_some()),
            ime_composing,
        }
    }

    pub(super) fn ai_apply_latest_proposal(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // H-02: Zero-copy Arc::clone (no proposal text duplication).
        let Some(proposal) = self.ai.controller.latest_proposal.as_ref().map(Arc::clone) else {
            return;
        };
        let live = self.current_live_apply_snapshot(cx);
        let lang = self.ai_lang();
        let res = self.editor.update(cx, |ed, cx| {
            let r = apply_proposal_safely_with_budget(
                &mut ed.app,
                ed.view,
                &proposal,
                live,
                AiProcessRuntime::global().runtime(),
            );
            if r.is_ok() {
                cx.notify();
            }
            r
        });
        drop(proposal);
        match res {
            Ok(()) => {
                if let Some(p) = self.ai.controller.latest_proposal.as_mut()
                    && let Some(p_mut) = Arc::get_mut(p)
                {
                    p_mut.applied = true;
                    p_mut.superseded = true;
                }
                let japanese = self.language == Language::Japanese;
                let undo = super::function_keys::undo_hint(japanese, cx);
                self.notice = Some(SharedString::from(if japanese {
                    format!("AI 提案を本文へ適用しました（{undo} で 1 回で元に戻せます）。")
                } else {
                    format!("Applied AI proposal to document (one step to undo: {undo}).")
                }));
            }
            Err(reason) => {
                self.ai.controller.error_message = Some(reason.message(lang));
            }
        }
        cx.notify();
    }

    pub(super) fn ai_copy_latest_proposal(&mut self, cx: &mut Context<Self>) {
        if let Some(p) = &self.ai.controller.latest_proposal {
            crate::native::clipboard::write(
                cx,
                ClipboardItem::new_string(p.proposed_text.to_string()),
            );
            self.notice = Some(SharedString::from(self.t(
                "AI 提案をクリップボードへコピーしました。",
                "Copied AI proposal to clipboard.",
            )));
            cx.notify();
        }
    }

    pub(super) fn ai_discard_latest_proposal(&mut self, cx: &mut Context<Self>) {
        if let Some(prop) = self.ai.controller.latest_proposal.take() {
            let prop_id = prop.proposal_id;
            drop(prop);
            let mut rt = AiProcessRuntime::global()
                .runtime()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            rt.remove_proposal(prop_id);
        }
        self.ai.controller.phase = AiPanelPhase::Idle;
        self.ai.controller.error_message = None;
        cx.notify();
    }

    pub(super) fn ai_cancel_active(&mut self, cx: &mut Context<Self>) {
        self.ai.prep_seq = self.ai.prep_seq.saturating_add(1);
        self.ai.prep_task = None;
        self.ai.chat_task = None;
        self.ai
            .controller
            .cancel_current(AiProcessRuntime::global());
        self.ai.controller.status_notice = Some(
            self.t("AI 要求を中止しました。", "Cancelled AI request.")
                .to_owned(),
        );
        cx.notify();
    }

    /// Renders the right-hand AI side panel (width 360px, strictly within 280-460px).
    /// Returns `None` whenever AI is OFF or the panel is closed (0 px layout impact).
    /// H-02: Uses references / `Arc` only—zero full-payload clones during rendering.
    pub(super) fn render_ai_side_panel(
        &mut self,
        colors: Palette,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.ai.settings.enabled || !self.ai.controller.panel_open {
            return None;
        }
        let lang = self.ai_lang();
        let diff_palette = DiffPalette::from_tokens(colors.tokens);

        let mut panel = div()
            .id("ai-side-panel")
            .w(px(360.))
            .flex_shrink_0()
            .h_full()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .bg(colors.chrome)
            .border_l_1()
            .border_color(colors.border)
            .overflow_y_scroll();

        // Header bar
        panel = panel.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_sm()
                        .text_color(colors.text)
                        .child(self.t("AI アシスタント（任意）", "AI Assistant (Optional)")),
                )
                .child(ai_btn(
                    "ai-panel-close",
                    "×",
                    colors,
                    false,
                    cx.listener(|s, _, w, cx| {
                        s.ai.controller.panel_open = false;
                        s.focus_editor(w, cx);
                        cx.notify();
                    }),
                )),
        );

        // 8-feature selector chips
        let mut feature_row = div().flex().flex_wrap().gap_1();
        for feature in AiFeatureKind::ALL {
            let selected = self.ai.controller.selected_feature == feature;
            feature_row = feature_row.child(
                div()
                    .id(SharedString::from(format!("ai-feat-{feature:?}")))
                    .px_2()
                    .py(px(2.))
                    .rounded(px(4.))
                    .border_1()
                    .border_color(if selected {
                        colors.tokens.accent
                    } else {
                        colors.border
                    })
                    .bg(if selected {
                        colors.tokens.selected
                    } else {
                        colors.paper
                    })
                    .text_xs()
                    .text_color(colors.text)
                    .cursor_pointer()
                    .child(feature.label(lang))
                    .on_click(cx.listener(move |s, _, w, cx| {
                        s.ai_open_feature(feature, w, cx);
                    })),
            );
        }
        panel = panel.child(feature_row);

        // Scope & feature options row
        let scope = self.ai.controller.options.scope;
        let allow_full = self
            .ai
            .controller
            .selected_feature
            .allows_explicit_full_document();
        let mut opt_row = div().flex().flex_wrap().items_center().gap_1();
        opt_row = opt_row.child(ai_btn(
            "ai-scope-toggle",
            scope.label(lang),
            colors,
            !allow_full,
            cx.listener(|s, _, w, cx| {
                s.ai.controller.options.scope = match s.ai.controller.options.scope {
                    AiInputScope::Selection => AiInputScope::ExplicitFullDocument,
                    AiInputScope::ExplicitFullDocument => AiInputScope::Selection,
                };
                let feat = s.ai.controller.selected_feature;
                s.ai_open_feature(feat, w, cx);
            }),
        ));

        if self.ai.controller.selected_feature == AiFeatureKind::Translate {
            let tgt = self.ai.controller.options.translate_target;
            opt_row = opt_row.child(ai_btn(
                "ai-translate-target",
                tgt.label(lang),
                colors,
                false,
                cx.listener(|s, _, w, cx| {
                    s.ai.controller.options.translate_target =
                        match s.ai.controller.options.translate_target {
                            AiTranslateTarget::English => AiTranslateTarget::Japanese,
                            AiTranslateTarget::Japanese => AiTranslateTarget::English,
                        };
                    let feat = s.ai.controller.selected_feature;
                    s.ai_open_feature(feat, w, cx);
                }),
            ));
        }
        if self.ai.controller.selected_feature == AiFeatureKind::Rewrite {
            let tone = self.ai.controller.options.rewrite_tone;
            opt_row = opt_row.child(ai_btn(
                "ai-rewrite-tone",
                tone.label(lang),
                colors,
                false,
                cx.listener(|s, _, w, cx| {
                    s.ai.controller.options.rewrite_tone =
                        match s.ai.controller.options.rewrite_tone {
                            AiRewriteTone::Polite => AiRewriteTone::Concise,
                            AiRewriteTone::Concise => AiRewriteTone::Natural,
                            AiRewriteTone::Natural => AiRewriteTone::Formal,
                            AiRewriteTone::Formal => AiRewriteTone::Polite,
                        };
                    let feat = s.ai.controller.selected_feature;
                    s.ai_open_feature(feat, w, cx);
                }),
            ));
        }
        panel = panel.child(opt_row);

        // Custom instruction input (existing IME-safe PanelTextInput)
        panel = panel.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .text_color(colors.secondary)
                        .child(self.t("任意指示（最大 4 KiB）", "Custom Instruction (max 4 KiB)")),
                )
                .child(self.ai.instruction_input.clone()),
        );

        // Error or status notice
        if let Some(err) = &self.ai.controller.error_message {
            panel = panel.child(
                div()
                    .p_2()
                    .rounded(px(4.))
                    .bg(colors.tokens.error_bg)
                    .border_1()
                    .border_color(colors.tokens.error)
                    .text_xs()
                    .text_color(colors.tokens.error)
                    .child(err.clone()),
            );
        }
        if let Some(status) = &self.ai.controller.status_notice {
            panel = panel.child(
                div()
                    .p_2()
                    .rounded(px(4.))
                    .bg(colors.tokens.info_bg)
                    .text_xs()
                    .text_color(colors.text)
                    .child(status.clone()),
            );
        }

        // Pre-send Approval Section (M-01 full payload inspection + H-02 zero-clone Arc)
        if let Some(approval) = self.ai.controller.pending_approval.as_ref().map(Arc::clone) {
            let class_badge = match (approval.endpoint_class, lang) {
                (AiEndpointClass::Loopback, AiUiLanguage::Japanese) => "ローカル (Loopback)",
                (AiEndpointClass::Loopback, AiUiLanguage::English) => "Local (Loopback)",
                (AiEndpointClass::LanHttps, AiUiLanguage::Japanese) => "LAN (HTTPS・外部準拠警告)",
                (AiEndpointClass::LanHttps, AiUiLanguage::English) => "LAN (HTTPS · Caution)",
                (AiEndpointClass::ExternalHttps, AiUiLanguage::Japanese) => "外部 API（外部送信）",
                (AiEndpointClass::ExternalHttps, AiUiLanguage::English) => "External API (Remote)",
            };
            let ips_str = approval
                .verified_ips
                .iter()
                .map(IpAddr::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            let remaining_secs = approval
                .expires_at
                .saturating_duration_since(std::time::Instant::now())
                .as_secs();
            let range_str = match lang {
                AiUiLanguage::Japanese => format!(
                    "{}: L{}–L{} ({} B / 約 {} 文字) ・ 承認期限 残り {} 秒",
                    approval.scope.label(lang),
                    approval.target_line_start,
                    approval.target_line_end,
                    approval.target_byte_len,
                    approval.target_char_count,
                    remaining_secs
                ),
                AiUiLanguage::English => format!(
                    "{}: L{}–L{} ({} B / ~{} chars) · Expires in {}s",
                    approval.scope.label(lang),
                    approval.target_line_start,
                    approval.target_line_end,
                    approval.target_byte_len,
                    approval.target_char_count,
                    remaining_secs
                ),
            };
            let stream_auth_str = match lang {
                AiUiLanguage::Japanese => format!(
                    "ストリーム: {} | 認証ヘッダ送信: {}（API キー実値は非表示）",
                    if approval.stream { "ON" } else { "OFF" },
                    if approval.has_auth {
                        "あり"
                    } else {
                        "なし"
                    }
                ),
                AiUiLanguage::English => format!(
                    "Stream: {} | Send Auth Header: {} (API key hidden)",
                    if approval.stream { "ON" } else { "OFF" },
                    if approval.has_auth { "Yes" } else { "No" }
                ),
            };
            let preview_btn_label = if self.ai.controller.show_payload_preview {
                self.t("送信内容全体を折りたたむ", "Hide Full Payload")
            } else if approval.preview_truncated {
                self.t(
                    "送信内容全体を展開（省略あり・システム指示／本文全文を確認）",
                    "Expand Full Payload (Truncated · Inspect System Prompt & Full Text)",
                )
            } else {
                self.t(
                    "送信内容全体を展開（システム指示・任意指示・本文を確認）",
                    "Expand Full Payload (Inspect System Prompt, Instruction & Text)",
                )
            };

            let mut approval_box = div()
                .flex()
                .flex_col()
                .gap_1()
                .p_2()
                .rounded(px(4.))
                .bg(colors.tokens.paper)
                .border_1()
                .border_color(colors.tokens.warning)
                .child(
                    div()
                        .text_xs()
                        .text_color(colors.text)
                        .child(self.t("送信内容の確認と承認", "Review & Approve AI Request")),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(colors.tokens.warning)
                        .child(format!("{} [{}]", approval.profile_name, class_badge)),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(colors.secondary)
                        .child(format!("URL: {}", approval.normalized_url)),
                )
                .child(div().text_xs().text_color(colors.secondary).child(
                    if self.language == crate::settings::Language::Japanese {
                        format!("IP: {ips_str} | モデル: {}", approval.model)
                    } else {
                        format!("IP: {ips_str} | Model: {}", approval.model)
                    },
                ))
                .child(
                    div()
                        .text_xs()
                        .text_color(colors.secondary)
                        .child(stream_auth_str),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(colors.secondary)
                        .child(range_str),
                )
                .child(ai_btn(
                    "ai-toggle-preview",
                    preview_btn_label,
                    colors,
                    false,
                    cx.listener(|s, _, _, cx| {
                        s.ai.controller.show_payload_preview =
                            !s.ai.controller.show_payload_preview;
                        cx.notify();
                    }),
                ));

            // M-01: Render exact canonical messages from `AiApprovedRequestSnapshot` in a
            // scrollable inspection box (zero re-generation, zero secret exposure).
            if self.ai.controller.show_payload_preview {
                let mut full_box = div()
                    .id("ai-full-payload-scroll")
                    .max_h(px(220.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_1()
                    .rounded(px(4.))
                    .bg(colors.chrome)
                    .border_1()
                    .border_color(colors.border);
                for (idx, msg) in approval.sent_messages.iter().enumerate() {
                    let role_header =
                        format!("[#{} role={} ({} B)]", idx + 1, msg.role, msg.content.len());
                    full_box = full_box
                        .child(
                            div()
                                .text_xs()
                                .text_color(colors.tokens.accent)
                                .child(role_header),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(colors.text)
                                .child(msg.content.clone()),
                        );
                }
                approval_box = approval_box.child(full_box);
            } else if approval.preview_truncated {
                approval_box = approval_box
                    .child(
                        div()
                            .p_1()
                            .rounded(px(4.))
                            .bg(colors.chrome)
                            .text_xs()
                            .text_color(colors.text)
                            .child(approval.preview_text.as_str().to_owned()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(colors.tokens.warning)
                            .child(match lang {
                                AiUiLanguage::Japanese => format!(
                                    "※ 本文プレビューは先頭のみ表示（全 {} B）。上のボタンでシステム指示・任意指示・本文全文を確認できます。",
                                    approval.target_byte_len
                                ),
                                AiUiLanguage::English => format!(
                                    "Note: Preview truncated ({} B total). Expand above to inspect system prompt, instruction, and full text.",
                                    approval.target_byte_len
                                ),
                            }),
                    );
            }

            if approval.endpoint_class == AiEndpointClass::ExternalHttps {
                approval_box = approval_box.child(
                    div()
                        .text_xs()
                        .text_color(colors.tokens.warning)
                        .child(self.t("概算費用: 不明", "Estimated cost: Unknown")),
                );
            } else if approval.endpoint_class == AiEndpointClass::Loopback {
                approval_box = approval_box.child(div().text_xs().text_color(colors.secondary).child(
                    self.t(
                        "※ ローカルサーバー自身の外部通信は Momiji Editor では保証できません",
                        "Note: Momiji Editor cannot guarantee whether a local LLM server forwards data externally.",
                    ),
                ));
            }

            approval_box = approval_box
                .child(div().text_xs().text_color(colors.secondary).child(self.t(
                    "※ 送信開始後の取り消しでは、サーバー側へ既に送信されたデータ・推論・課金の停止は保証できません",
                    "Note: Cancelling after send cannot guarantee stopping remote inference or billing.",
                )))
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .pt_1()
                        .child(ai_primary_btn(
                            "ai-approve-send",
                            self.t("承認して送信", "Approve & Send"),
                            colors,
                            self.ai.controller.submit_in_flight,
                            cx.listener(|s, _, w, cx| s.ai_approve_and_send(w, cx)),
                        ))
                        .child(ai_btn(
                            "ai-cancel-approval",
                            self.t("中止", "Cancel"),
                            colors,
                            false,
                            cx.listener(|s, _, _, cx| s.ai_cancel_active(cx)),
                        )),
                );
            panel = panel.child(approval_box);
        }

        // Running cancel bar + live SSE streaming preview (B-02, apply forbidden until complete)
        if self.ai.controller.phase == AiPanelPhase::Running
            || self.ai.controller.phase == AiPanelPhase::ResolvingEndpoint
        {
            panel = panel.child(div().flex().gap_2().child(ai_btn(
                "ai-cancel-running",
                self.t("中止 (Esc)", "Cancel (Esc)"),
                colors,
                false,
                cx.listener(|s, _, _, cx| s.ai_cancel_active(cx)),
            )));
            if self.ai.controller.phase == AiPanelPhase::Running
                && let Some(streaming) = &self.ai.controller.streaming_text
            {
                panel = panel.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .p_2()
                        .rounded(px(4.))
                        .bg(colors.tokens.paper)
                        .border_1()
                        .border_color(colors.border)
                        .child(div().text_xs().text_color(colors.secondary).child(self.t(
                            "受信中プレビュー（完了前・本文適用不可）",
                            "Streaming preview (incomplete · apply disabled)",
                        )))
                        .child(
                            div()
                                .id("ai-streaming-preview-scroll")
                                .max_h(px(200.))
                                .overflow_y_scroll()
                                .p_1()
                                .rounded(px(4.))
                                .bg(colors.chrome)
                                .text_xs()
                                .text_color(colors.text)
                                .child(streaming.as_str().to_owned()),
                        ),
                );
            }
        }

        // Proposal / Diff Section (H-02: Arc::clone zero-copy, zero-allocation fast UI gate check)
        if let Some(proposal) = self.ai.controller.latest_proposal.as_ref().map(Arc::clone) {
            let live = self.current_live_apply_snapshot(cx);
            let apply_check = {
                let ed = self.editor.read(cx);
                check_proposal_apply_fast_ui_gates(&ed.app, ed.view, &proposal, live)
            };
            let can_apply = apply_check.is_ok();

            let mut prop_box = div()
                .flex()
                .flex_col()
                .gap_1()
                .p_2()
                .rounded(px(4.))
                .bg(colors.tokens.paper)
                .border_1()
                .border_color(colors.border);

            if !proposal.completed_normally {
                prop_box = prop_box.child(
                    div()
                        .p_1()
                        .rounded(px(4.))
                        .bg(colors.tokens.warning_bg)
                        .text_xs()
                        .text_color(colors.tokens.warning)
                        .child(self.t(
                            "応答が途中で終了しました（不完全な提案のため本文へ適用できません・コピーのみ可能）",
                            "Response ended early (incomplete; cannot apply to document, copy only)",
                        )),
                );
            } else if let Err(ref refusal) = apply_check {
                prop_box = prop_box.child(
                    div()
                        .p_1()
                        .rounded(px(4.))
                        .bg(colors.tokens.warning_bg)
                        .text_xs()
                        .text_color(colors.tokens.warning)
                        .child(refusal.message(lang)),
                );
            }

            // Tab toggle: Proposal / Diff
            prop_box = prop_box.child(
                div()
                    .flex()
                    .gap_1()
                    .child(ai_btn(
                        "ai-tab-proposal",
                        self.t("提案", "Proposal"),
                        colors,
                        self.ai.controller.active_tab == AiProposalTab::Proposal,
                        cx.listener(|s, _, _, cx| {
                            s.ai.controller.active_tab = AiProposalTab::Proposal;
                            cx.notify();
                        }),
                    ))
                    .child(ai_btn(
                        "ai-tab-diff",
                        self.t("差分", "Diff"),
                        colors,
                        self.ai.controller.active_tab == AiProposalTab::Diff,
                        cx.listener(|s, _, _, cx| {
                            s.ai.controller.active_tab = AiProposalTab::Diff;
                            cx.notify();
                        }),
                    )),
            );

            match self.ai.controller.active_tab {
                AiProposalTab::Proposal => {
                    prop_box = prop_box.child(
                        div()
                            .id("ai-proposal-text-scroll")
                            .max_h(px(260.))
                            .overflow_y_scroll()
                            .p_1()
                            .rounded(px(4.))
                            .bg(colors.chrome)
                            .text_xs()
                            .text_color(colors.text)
                            .child(proposal.proposed_text.as_str().to_owned()),
                    );
                }
                AiProposalTab::Diff => {
                    if let Some(diff) = &proposal.diff_view {
                        let mut diff_list = div()
                            .id("ai-proposal-diff-scroll")
                            .max_h(px(260.))
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .gap(px(1.))
                            .p_1();
                        for line in diff.lines.iter().take(200) {
                            let (bg, fg, prefix) = match line.kind {
                                DiffLineKind::Added => {
                                    (diff_palette.added_bg, diff_palette.added_fg, "+ ")
                                }
                                DiffLineKind::Removed => {
                                    (diff_palette.removed_bg, diff_palette.removed_fg, "- ")
                                }
                                DiffLineKind::Modified => {
                                    (diff_palette.modified_bg, diff_palette.modified_fg, "~ ")
                                }
                                DiffLineKind::Equal => (colors.chrome, colors.text, "  "),
                            };
                            diff_list = diff_list.child(
                                div()
                                    .bg(bg)
                                    .text_xs()
                                    .text_color(fg)
                                    .child(format!("{prefix}{}", line.text)),
                            );
                        }
                        prop_box = prop_box.child(diff_list);
                    } else {
                        prop_box = prop_box.child(
                            div().text_xs().text_color(colors.secondary).child(self.t(
                                "差分情報はありません（コピーのみ可能）",
                                "No diff available (copy only)",
                            )),
                        );
                    }
                }
            }

            // Action buttons
            prop_box = prop_box.child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .pt_1()
                    .child(ai_primary_btn(
                        "ai-apply-proposal",
                        self.t("本文へ適用（Undo 可能）", "Apply to Document (Undoable)"),
                        colors,
                        !can_apply,
                        cx.listener(|s, _, w, cx| s.ai_apply_latest_proposal(w, cx)),
                    ))
                    .child(ai_btn(
                        "ai-copy-proposal",
                        self.t("コピー", "Copy"),
                        colors,
                        false,
                        cx.listener(|s, _, _, cx| s.ai_copy_latest_proposal(cx)),
                    ))
                    .child(ai_btn(
                        "ai-regenerate-proposal",
                        self.t("再生成（要再承認）", "Regenerate (Re-approve)"),
                        colors,
                        false,
                        cx.listener(|s, _, w, cx| {
                            let feat = s.ai.controller.selected_feature;
                            s.ai_open_feature(feat, w, cx);
                        }),
                    ))
                    .child(ai_btn(
                        "ai-discard-proposal",
                        self.t("破棄", "Discard"),
                        colors,
                        false,
                        cx.listener(|s, _, _, cx| s.ai_discard_latest_proposal(cx)),
                    )),
            );

            panel = panel.child(prop_box);
        }

        Some(panel.into_any_element())
    }

    /// Renders the inline "AI (Optional)" section inside the existing Settings panel (`panels.rs`).
    /// M-02: Includes all 4 finite timeout inputs and max input/output bounds per `phase-8-5-ui.md` §3.
    pub(super) fn render_ai_settings_section(
        &self,
        colors: Palette,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let enabled = self.ai.settings.enabled;
        let mut section = div()
            .flex()
            .flex_col()
            .gap_1()
            .pt_2()
            .mt_1()
            .border_t_1()
            .border_color(colors.border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_xs()
                            .text_color(colors.text)
                            .child(self.t("AI（任意・既定 OFF）", "AI (Optional · Default OFF)")),
                    )
                    .child(ai_btn(
                        "ai-settings-toggle-enabled",
                        if enabled {
                            self.t("AI: 有効（OFF にする）", "AI: ON (Disable)")
                        } else {
                            self.t("AI: 無効（有効にする）", "AI: OFF (Enable)")
                        },
                        colors,
                        false,
                        cx.listener(move |s, _, w, cx| s.ai_toggle_enabled(!enabled, w, cx)),
                    )),
            );

        if !enabled {
            return section.child(div().text_xs().text_color(colors.secondary).child(self.t(
                "AI 無効時は通信・DNS・ローカルサーバー探索・資格情報アクセスを一切行いません。",
                "When OFF, zero network, DNS, local server discovery, or credential access occurs.",
            )));
        }

        // Profile selector row
        let mut prof_row = div().flex().flex_wrap().gap_1();
        for p in &self.ai.settings.profiles {
            let pid = p.id.clone();
            let is_active = self.ai.settings.active_profile_id.as_deref() == Some(p.id.as_str());
            prof_row = prof_row.child(ai_btn(
                SharedString::from(format!("ai-prof-sel-{}", p.id)),
                p.name.clone(),
                colors,
                is_active,
                cx.listener(move |s, _, _, cx| s.ai_select_profile(pid.clone(), cx)),
            ));
        }
        if self.ai.settings.profiles.len() < AI_MAX_PROFILES {
            prof_row = prof_row.child(ai_btn(
                "ai-prof-add",
                self.t("+ ローカル追加", "+ Add Local"),
                colors,
                false,
                cx.listener(|s, _, _, cx| {
                    s.ai_add_local_profile_internal(cx);
                    s.ai.prep_seq = s.ai.prep_seq.saturating_add(1);
                    s.ai.prep_task = None;
                    s.ai.controller
                        .on_profile_changed(AiProcessRuntime::global());
                    s.save_user_settings_to_disk();
                    cx.notify();
                }),
            ));
        }
        section = section.child(prof_row);

        // Profile basic fields
        let (use_auth, stream) = self
            .ai
            .settings
            .active_profile()
            .map(|p| (p.use_auth, p.stream))
            .unwrap_or((false, true));

        section = section
            .child(self.ai.profile_name_input.clone())
            .child(self.ai.base_url_input.clone());

        if let Some(err) = &self.ai.url_syntax_error {
            section = section.child(
                div()
                    .text_xs()
                    .text_color(colors.tokens.error)
                    .child(err.clone()),
            );
        }

        section = section.child(self.ai.model_input.clone());

        // M-02: 4 finite timeout inputs (seconds, unlimited forbidden)
        section = section
            .child(div().text_xs().text_color(colors.secondary).child(self.t(
                "タイムアウト設定（秒・無制限不可：接続 3-30 / 初回 5-180 / 無応答 5-60 / 全体 15-600）",
                "Timeouts (sec, finite only: Connect 3-30 / First 5-180 / Idle 5-60 / Total 15-600)",
            )))
            .child(
                div()
                    .flex()
                    .gap_1()
                    .child(div().flex_1().child(self.ai.connect_timeout_input.clone()))
                    .child(div().flex_1().child(self.ai.first_byte_timeout_input.clone())),
            )
            .child(
                div()
                    .flex()
                    .gap_1()
                    .child(div().flex_1().child(self.ai.idle_chunk_timeout_input.clone()))
                    .child(div().flex_1().child(self.ai.total_timeout_input.clone())),
            );

        // M-02: Max input / output byte bounds (≤64 KiB / ≤128 KiB, instruction fixed ≤4 KiB)
        section = section
            .child(div().text_xs().text_color(colors.secondary).child(self.t(
                "最大入力・出力（B：本文 1024-65536 / 出力 1024-131072 / 任意指示固定 4096 B）",
                "Max I/O (bytes: Input 1024-65536 / Output 1024-131072 / Instruction fixed 4096 B)",
            )))
            .child(
                div()
                    .flex()
                    .gap_1()
                    .child(div().flex_1().child(self.ai.max_input_bytes_input.clone()))
                    .child(div().flex_1().child(self.ai.max_output_bytes_input.clone())),
            );

        if let Some(err) = &self.ai.settings_validation_error {
            section = section.child(
                div()
                    .text_xs()
                    .text_color(colors.tokens.error)
                    .child(err.clone()),
            );
        }

        section = section.child(
            div()
                .flex()
                .flex_wrap()
                .gap_1()
                .child(ai_btn(
                    "ai-prof-save",
                    self.t("プロファイル保存", "Save Profile"),
                    colors,
                    false,
                    cx.listener(|s, _, _, cx| s.ai_save_profile_edits(cx)),
                ))
                .child(ai_btn(
                    "ai-prof-auth-toggle",
                    if use_auth {
                        self.t("認証: あり", "Auth: On")
                    } else {
                        self.t("認証: なし", "Auth: Off")
                    },
                    colors,
                    false,
                    cx.listener(|s, _, _, cx| s.ai_toggle_profile_auth(cx)),
                ))
                .child(ai_btn(
                    "ai-prof-stream-toggle",
                    if stream {
                        self.t("ストリーム: ON", "Stream: ON")
                    } else {
                        self.t("ストリーム: OFF", "Stream: OFF")
                    },
                    colors,
                    false,
                    cx.listener(|s, _, _, cx| s.ai_toggle_profile_stream(cx)),
                ))
                .child(ai_btn(
                    "ai-fetch-models",
                    self.t("モデル一覧取得", "Fetch Models"),
                    colors,
                    self.ai.controller.models_fetch_in_flight,
                    cx.listener(|s, _, w, cx| s.ai_fetch_models(false, w, cx)),
                ))
                .child(ai_btn(
                    "ai-test-conn",
                    self.t("接続テスト", "Test Connection"),
                    colors,
                    self.ai.controller.models_fetch_in_flight,
                    cx.listener(|s, _, w, cx| s.ai_fetch_models(true, w, cx)),
                ))
                .child(ai_btn(
                    "ai-prof-delete",
                    self.t("削除", "Delete"),
                    colors,
                    self.ai.settings.profiles.is_empty(),
                    cx.listener(|s, _, _, cx| s.ai_delete_active_profile(cx)),
                )),
        );

        // H-02: Zero-copy shared Arc<Vec<String>> from process-wide AiRuntime cache.
        let cached_models = {
            let rt = AiProcessRuntime::global()
                .runtime()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            rt.cached_models_shared()
        };
        if !cached_models.is_empty() {
            let mut mrow = div().flex().flex_wrap().gap_1();
            for m in cached_models.iter().take(8) {
                let model_name = m.clone();
                mrow = mrow.child(ai_btn(
                    SharedString::from(format!("ai-model-pick-{m}")),
                    m.clone(),
                    colors,
                    false,
                    cx.listener(move |s, _, _, cx| {
                        s.ai.model_input
                            .update(cx, |i, cx| i.set_text(&model_name, cx));
                        s.ai_save_profile_edits(cx);
                    }),
                ));
            }
            section = section.child(mrow);
        }

        if let Some(status) = &self.ai.controller.models_status {
            section = section.child(
                div()
                    .text_xs()
                    .text_color(colors.secondary)
                    .child(status.clone()),
            );
        }

        // Credential row (masked input, no plaintext re-display)
        let key_badge = match self.ai.cached_has_api_key {
            Some(true) => self.t("API キー: 登録済み", "API Key: Stored"),
            Some(false) => self.t("API キー: 未設定", "API Key: Not set"),
            None => self.t(
                "API キー（OS 資格情報ストア）",
                "API Key (OS Credential Store)",
            ),
        };
        section = section
            .child(
                div()
                    .text_xs()
                    .text_color(colors.secondary)
                    .child(key_badge),
            )
            .child(self.ai.api_key_input.clone())
            .child(
                div()
                    .flex()
                    .gap_1()
                    .child(ai_btn(
                        "ai-key-set",
                        self.t("API キー登録", "Set API Key"),
                        colors,
                        false,
                        cx.listener(|s, _, _, cx| s.ai_save_api_key(cx)),
                    ))
                    .child(ai_btn(
                        "ai-key-delete",
                        self.t("API キー削除", "Delete API Key"),
                        colors,
                        false,
                        cx.listener(|s, _, _, cx| s.ai_delete_api_key(cx)),
                    )),
            );

        section
    }
}
